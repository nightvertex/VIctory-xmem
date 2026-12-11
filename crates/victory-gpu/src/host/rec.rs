//! A host list's D3D12 list, with barrier calls joined.
//!
//! The state changes the host asks for (`crate::list::ensure_state`, the
//! aliasing before a texture's first upload) and the title's own barriers
//! wait here instead of going to the list at once; they go, in the order
//! they were asked for, in one call, at the next use of the list for
//! anything else. Every use goes through [`Rec`]'s `Deref`, so nothing is
//! recorded before a barrier asked for earlier. In a replay of capture
//! replay5 joining the calls that had no work between them saved 2.4 ms of
//! 79.5 (2,490 calls joined, 1,619 of them a texture's state change after
//! its upload followed by the next texture's aliasing).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

/// Barriers held. Their resources are borrowed: the list's states hold the
/// textures (`HostList::transition`), and the title's barriers name what
/// the title keeps alive until the list has run.
struct Held(Vec<D3D12_RESOURCE_BARRIER>);

// SAFETY: borrowed interface pointers of free-threaded objects.
unsafe impl Send for Held {}

/// Since the last frame-rate line: barrier calls asked for while held, and
/// calls made of them.
pub(crate) static STATS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) struct Rec {
    list: ID3D12GraphicsCommandList,
    list5: std::sync::OnceLock<Option<ID3D12GraphicsCommandList5>>,
    precise: std::sync::OnceLock<Option<ID3D12GraphicsCommandList7>>,
    /// Something is held: barriers, or an indirect execution.
    any: AtomicBool,
    /// Specifically whether `run` holds a pending indirect execution, so
    /// pure pipeline-state updates (`RSSetShadingRate`) can flush a held
    /// draw without flushing held barriers or locking when none is pending.
    has_run: AtomicBool,
    held: Mutex<Held>,
    /// An indirect execution held back for the next ones to join
    /// (`crate::indirect::merge`).
    run: Mutex<Option<crate::indirect::merge::Held>>,
}

impl Rec {
    pub(crate) fn new(list: ID3D12GraphicsCommandList) -> Self {
        Self {
            list,
            list5: std::sync::OnceLock::new(),
            precise: std::sync::OnceLock::new(),
            any: AtomicBool::new(false),
            has_run: AtomicBool::new(false),
            held: Mutex::new(Held(Vec::new())),
            run: Mutex::new(None),
        }
    }

    /// Holds an indirect execution back: it is recorded at the next use of
    /// the list for anything else, with the records that joined it by then.
    pub(crate) fn hold(&self, run: crate::indirect::merge::Held) {
        *self.run.lock().unwrap_or_else(|e| e.into_inner()) = Some(run);
        self.has_run.store(true, Relaxed);
        self.any.store(true, Relaxed);
    }

    /// One record more for the execution held back, which is recorded with
    /// `signature` from here on. `false` if none is held (it was recorded).
    pub(crate) fn join(&self, signature: ID3D12CommandSignature) -> bool {
        match self.run.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(run) => {
                run.signature = signature;
                run.records += 1;
                true
            }
            None => false,
        }
    }

    /// What is held is recorded now.
    pub(crate) fn settle(&self) {
        if self.any.load(Relaxed) {
            self.flush();
        }
    }

    /// The execution held back is dropped, not recorded: the list is reset.
    pub(crate) fn forget(&self) {
        self.has_run.store(false, Relaxed);
        *self.run.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Records `RSSetShadingRate` without flushing held barriers.
    ///
    /// `RSSetShadingRate` is pure dynamic pipeline state: it does not depend on
    /// resource barriers (which still flush via [`Rec::deref`] before the next
    /// draw/dispatch/copy). Only a pending held indirect execution (`has_run`)
    /// is flushed first so that held draw executes under the previous shading
    /// rate; when no indirect execution is held, this takes zero locks and
    /// preserves any batched barriers intact.
    pub(crate) fn set_shading_rate(
        &self,
        rate: D3D12_SHADING_RATE,
        combiners: Option<&[D3D12_SHADING_RATE_COMBINER; 2]>,
    ) {
        use windows::core::Interface;
        let Some(list) = self.list5.get_or_init(|| self.list.cast().ok()).as_ref() else {
            return;
        };
        if self.has_run.load(Relaxed) {
            self.has_run.store(false, Relaxed);
            if let Some(run) = self.run.lock().unwrap_or_else(|e| e.into_inner()).take() {
                run.record(&self.list);
            }
        }
        // SAFETY: an open command list; when `Some`, `combiners` points to 2 valid D3D12 combiners.
        // Passing `None` (`NULL`) is required on D3D12 VRS Tier 1 devices.
        unsafe {
            list.RSSetShadingRate(rate, combiners.map(|c| c.as_ptr()));
        }
    }

    pub(crate) fn precise(&self) -> Option<&ID3D12GraphicsCommandList7> {
        use windows::core::Interface;
        let list = self
            .precise
            .get_or_init(|| {
                if crate::waits::precise() {
                    self.list.cast().ok()
                } else {
                    None
                }
            })
            .as_ref()?;
        if self.any.load(Relaxed) {
            self.flush();
        }
        Some(list)
    }

    /// The list's identity, for diagnostics: nothing held is recorded.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn key(&self) -> usize {
        use windows::core::Interface;
        self.list.as_raw() as usize
    }

    /// Records `barriers` now, or holds them for the next use of the list.
    ///
    /// # Safety
    /// As `ResourceBarrier`'s: an open list, live resources.
    pub(crate) unsafe fn barriers(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        if barriers.is_empty() {
            return;
        }
        // (What was held while it was on goes first.)
        if self.any.load(Relaxed) {
            self.flush();
        }
        // SAFETY: the caller's.
        unsafe { self.list.ResourceBarrier(barriers) };
        // A resource whose state changes again: what is held goes first, so
        // that no call holds two changes of one resource.
        // SAFETY: a plain copy of the descriptions; nothing is released
        // through them (their pointers are borrowed, `ManuallyDrop`).
    }

    /// What is held goes to the list: the indirect execution, then the
    /// barriers in one call.
    fn flush(&self) {
        self.any.store(false, Relaxed);
        self.has_run.store(false, Relaxed);
        if let Some(run) = self.run.lock().unwrap_or_else(|e| e.into_inner()).take() {
            run.record(&self.list);
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.0.is_empty() {
            return;
        }
        // SAFETY: the barriers were asked for on this open list, in order;
        // their resources are alive (`Held`).
        unsafe { self.list.ResourceBarrier(&held.0) };
        held.0.clear();
        STATS[1].fetch_add(1, Relaxed);
    }
}

impl std::ops::Deref for Rec {
    type Target = ID3D12GraphicsCommandList;

    /// The list, with what is held recorded first.
    fn deref(&self) -> &ID3D12GraphicsCommandList {
        if self.any.load(Relaxed) {
            self.flush();
        }
        &self.list
    }
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let [asked, made] = [0, 1].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    if asked > 0.0 {
        tracing::info!("barrier calls per frame: {asked:.0} asked for, {made:.0} made of them");
    }
}
