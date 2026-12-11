//! First uploads of textures picked by index on a copy queue of their own:
//! read, detiled and copied by threads of ours as
//! soon as the texture pass has made them, and the slots that wait for them
//! shown when the copy has run. Recorded into the pass's list, as every other
//! upload is, the copy ran with the frame that needs it, so a slot that shows
//! its texture only after its upload
//! was black or grey in that frame, and in the next.
//!
//! Only a texture that no list has used is taken: made in the last second,
//! in the common state, and never asked for an upload before
//! ([`crate::resource::HostTexture::ahead`]). It stays in the common state
//! (a copy queue's copies leave it there), from which the card's shaders read
//! it as any texture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Staging;
use crate::object::This;
use crate::resource::HostTexture;

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;

/// Bytes of title memory on their way at most: past it uploads fall back to
/// the direct list's prelude instead of stalling slots behind a backlog.
const MOST: u64 = 96 << 20;
/// Bytes and textures of one submission at most.
const BATCH: (u64, usize) = (16 << 20, 64);

/// [`Job::copy_state`]: still queued or CPU-detiling (stealable by a direct
/// list); committed to the copy worker for SDMA submit or abort; stolen by
/// `listed()`; successfully copied.
const COPY_OPEN: u8 = 0;
const COPY_COMMITTED: u8 = 1;
const COPY_STOLEN: u8 = 2;
const COPY_DONE: u8 = 3;

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
    asked: crate::clock::Instant,
    copy_state: AtomicU8,
    /// What to do when it has run; `None`: it has.
    then: Mutex<Option<Vec<Box<dyn FnOnce() + Send>>>>,
}

impl Job {
    /// Submissions begun before this upload's pool block was created, if any
    /// may still be running (`crate::pool::begun_before`), so async copy-queue
    /// flips wait for those graphics submissions too before publishing the slot.
    pub(crate) fn begun_before(&self) -> u64 {
        crate::pool::begun_before(&self.copy.texture).unwrap_or(0)
    }

    /// Calls `f` when the copy has run: now if it has (or re-queues the slot
    /// via `remapped` if aborted/stolen before `then` was attached).
    pub(crate) fn then(&self, f: impl FnOnce() + Send + 'static) {
        let mut then = self.then.lock().unwrap_or_else(|e| e.into_inner());
        match then.as_mut() {
            Some(then) => then.push(Box::new(f)),
            None => {
                drop(then);
                if self.copy_state.load(std::sync::atomic::Ordering::Acquire) == COPY_DONE {
                    f();
                } else {
                    crate::descriptor::host::remapped(
                        self.staging.memory as usize,
                        self.staging.read,
                    );
                }
            }
        }
    }
}

/// What a texture asked for here gets.
pub(crate) enum Taken {
    /// A job of its own, to be [`send`] once what follows it is added.
    New(Arc<Job>),
    /// One already on its way, or that has run.
    Known(Arc<Job>),
    /// An upload for this texture is already in flight on the copy queue for
    /// coarser mips: defer the slot one frame rather than falling back to a
    /// direct list prelude that would block on `listed()`.
    Busy,
}

static QUEUE: (Mutex<VecDeque<Arc<Job>>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
/// Those on their way, by host copy ([`HostTexture::serial`]).
static ON_THEIR_WAY: Mutex<Vec<(u64, Arc<Job>)>> = Mutex::new(Vec::new());
static LANDED: Condvar = Condvar::new();
static BYTES: AtomicU64 = AtomicU64::new(0);
/// Since the start: uploads, bytes, microseconds from the asking until the
/// copy had run, the longest; askings turned down; waits of lists.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Turned-down breakdown: listed, flags, state, host_wrote, alias, cas, no_stg, filt, cap.
static REJECTS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// Takes the first upload of `resource`'s levels from `first` on, `there` of
/// whose bytes are mapped (`u64::MAX`: not known), with `valid_first` as the
/// sharpest fully mapped mip level (for partly-mapped textures). Only accepts
/// a host copy that has never been uploaded yet so async SDMA never overwrites
/// a live texture being sampled on the graphics queue. `None`: fall back to
/// the direct list's prelude.
pub(crate) fn take(
    resource: This,
    first: u32,
    there: u64,
    valid_first: u32,
) -> Option<Taken> {
    claim(resource, first, there, valid_first)
}

fn claim(resource: This, first: u32, there: u64, valid_first: u32) -> Option<Taken> {
    workers()?;
    let turned_down = |why: usize| {
        STATS[4].fetch_add(1, Relaxed);
        REJECTS[why].fetch_add(1, Relaxed);
        None
    };
    let copy = crate::resource::host_copy(resource)?;
    let prev = copy.ahead.load(std::sync::atomic::Ordering::Acquire);
    if prev == PENDING {
        let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        return way
            .iter()
            .find(|(serial, job)| *serial == copy.serial && job.staging.first <= first)
            .map(|(_, job)| Taken::Known(job.clone()))
            .or(Some(Taken::Busy));
    }
    if prev != NONE || copy.landed_first_mip().is_some() {
        return turned_down(0);
    }
    if BYTES.load(Relaxed) >= MOST {
        return turned_down(8);
    }
    if copy.flags() & 0x7 != 0 {
        return turned_down(1);
    }
    if copy.state.load(Relaxed) != 0 {
        return turned_down(2);
    }
    if super::host_wrote(resource as usize) || copy.gpu_written.any_recorded() {
        return turned_down(3);
    }
    if crate::resource::alias_of(resource).is_some() {
        return turned_down(4);
    }
    if copy
        .ahead
        .compare_exchange(
            NONE,
            PENDING,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return turned_down(5);
    }
    super::PICKING.set(Some(there));
    let staging = super::staging(resource, &copy, first);
    super::PICKING.set(None);
    let Some(staging) = staging else {
        copy.ahead
            .store(NONE, std::sync::atomic::Ordering::Release);
        return turned_down(6);
    };
    let ok = (staging.first == staging.level0
        || staging.footprints.len() == (staging.mips - staging.first) as usize)
        && !staging.uploaded.load(Relaxed)
        && staging.once.load(Relaxed);
    if !ok {
        copy.ahead
            .store(NONE, std::sync::atomic::Ordering::Release);
        return turned_down(7);
    }
    let valid = valid_first.max(staging.first);
    staging
        .partly_first
        .store(valid, std::sync::atomic::Ordering::Release);
    staging
        .valid_first
        .store(valid, std::sync::atomic::Ordering::Release);
    staging.expected.store(
        if there == u64::MAX {
            super::mapped_bytes(staging.memory, staging.read)
        } else {
            there
        },
        Relaxed,
    );
    let job = Arc::new(Job {
        staging,
        copy,
        asked: crate::clock::Instant::now(),
        copy_state: AtomicU8::new(COPY_OPEN),
        then: Mutex::new(Some(Vec::new())),
    });
    BYTES.fetch_add(job.staging.read as u64, Relaxed);
    ON_THEIR_WAY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((job.copy.serial, job.clone()));
    Some(Taken::New(job))
}

/// Sends a job of [`take`] on its way.
pub(crate) fn send(job: &Arc<Job>) {
    if job.copy_state.load(std::sync::atomic::Ordering::Acquire) != COPY_OPEN {
        return;
    }
    let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
    if job.copy_state.load(std::sync::atomic::Ordering::Acquire) != COPY_OPEN {
        return;
    }
    queue.push_back(job.clone());
    QUEUE.1.notify_one();
}

/// Whether `view`'s host copy currently has an async upload in flight here.
pub(crate) fn is_pending_view(view: &crate::descriptor::View) -> bool {
    crate::descriptor::host::shown_copy(view)
        .is_some_and(|copy| copy.ahead.load(std::sync::atomic::Ordering::Acquire) == PENDING)
}

/// A list is about to record an upload into `copy`: one on its way here runs
/// first, and no other is taken after it.
pub(crate) fn listed(copy: &HostTexture) {
    loop {
        let cur = copy.ahead.load(std::sync::atomic::Ordering::Acquire);
        if cur == LISTED {
            return;
        }
        if cur == PENDING {
            // If the job is still queued OR popped by a copy worker that is
            // still CPU-detiling (not yet committed to SDMA submission), steal
            // it immediately even when it carries bindless slot-flip callbacks:
            // dropping `job.then` and re-marking the texture's memory range via
            // `descriptor::host::remapped` lets `picked_textures` flip the slot
            // once the direct list's own upload lands, avoiding 30-78 ms
            // worker-thread stalls behind the async copy-queue backlog.
            let queued = {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                queue
                    .iter()
                    .position(|job| job.copy.serial == copy.serial)
                    .and_then(|pos| queue.remove(pos))
            };
            let stolen = if let Some(job) = queued {
                if job
                    .copy_state
                    .compare_exchange(
                        COPY_OPEN,
                        COPY_STOLEN,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
                    way.retain(|(serial, _)| *serial != copy.serial);
                    copy.ahead
                        .store(LISTED, std::sync::atomic::Ordering::Release);
                    LANDED.notify_all();
                    Some(job)
                } else {
                    None
                }
            } else {
                let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
                let candidate = way
                    .iter()
                    .position(|(serial, _)| *serial == copy.serial)
                    .and_then(|pos| {
                        let job = &way[pos].1;
                        if job
                            .copy_state
                            .compare_exchange(
                                COPY_OPEN,
                                COPY_STOLEN,
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            Some(way.swap_remove(pos).1)
                        } else {
                            None
                        }
                    });
                if candidate.is_some() {
                    copy.ahead
                        .store(LISTED, std::sync::atomic::Ordering::Release);
                    LANDED.notify_all();
                }
                candidate
            };
            if let Some(job) = stolen {
                BYTES.fetch_sub(job.staging.read as u64, Relaxed);
                let had_then = job
                    .then
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .is_some_and(|v| !v.is_empty());
                if had_then {
                    crate::descriptor::host::remapped(job.staging.memory as usize, job.staging.read);
                }
                return;
            }
            STATS[5].fetch_add(1, Relaxed);
            let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
            let started = crate::clock::Instant::now();
            while copy.ahead.load(std::sync::atomic::Ordering::Acquire) == PENDING
                && started.elapsed().as_millis() < 1000
            {
                way = LANDED
                    .wait_timeout(way, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            continue;
        }
        if copy
            .ahead
            .compare_exchange(
                cur,
                LISTED,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return;
        }
    }
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
    /// Free-threaded.
    struct Queue(ID3D12CommandQueue);
    // SAFETY: a command queue is free-threaded.
    unsafe impl Send for Queue {}
    // SAFETY: as above.
    unsafe impl Sync for Queue {}
    static WORKERS: OnceLock<Option<Queue>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: plain object creation.
            let queue: ID3D12CommandQueue = unsafe {
                host.device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?
            };
            for n in 0..4 {
                let worker = Worker::new(&host.device, queue.clone()).ok()?;
                std::thread::Builder::new()
                    .name(format!("uploads ahead {n}"))
                    .spawn(move || {
                        crate::cores::pin_background_worker("uploads ahead");
                        worker.work();
                    })
                    .ok()?;
            }
            Some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

struct Worker {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
}

// SAFETY: a worker's objects are its thread's own; the queue is free-threaded.
unsafe impl Send for Worker {}

impl Worker {
    fn new(device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok(Worker {
                queue,
                allocator,
                list,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
            })
        }
    }

    fn work(self) {
        let mut value = 0;
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1 {
                    let Some(job) = queue.pop_front() else {
                        break;
                    };
                    bytes += job.staging.read as u64;
                    jobs.push(job);
                }
            }
            for job in &jobs {
                if job.copy_state.load(std::sync::atomic::Ordering::Acquire) == COPY_OPEN {
                    job.staging.refresh_background();
                }
            }
            let mut staged = Vec::new();
            let mut unstaged = Vec::new();
            for job in jobs {
                if job
                    .copy_state
                    .compare_exchange(
                        COPY_OPEN,
                        COPY_COMMITTED,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_err()
                {
                    // Stolen by a direct list before SDMA submission; the
                    // stealer already updated `copy.ahead`, `BYTES`, and
                    // `ON_THEIR_WAY`.
                    continue;
                }
                if job.staging.staged.load(std::sync::atomic::Ordering::Acquire)
                    && !job.copy.gpu_written.any_recorded()
                {
                    staged.push(job);
                } else {
                    unstaged.push(job);
                }
            }
            if !unstaged.is_empty() {
                abort_jobs(unstaged);
            }
            if staged.is_empty() {
                continue;
            }
            value += 1;
            match self.copy(&staged, value) {
                Ok(()) => finish(staged),
                Err(e) => {
                    tracing::warn!(error = %e, textures = staged.len(), "uploads ahead did not run");
                    abort_jobs(staged);
                }
            }
        }
    }

    fn copy(&self, jobs: &[Arc<Job>], value: u64) -> windows::core::Result<()> {
        // SAFETY: this worker's allocator and list, whose last submission has
        // run; the jobs hold what the list names until after the wait.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            for job in jobs {
                job.record(&self.list);
            }
            self.list.Close()?;
            let sent = crate::clock::Instant::now();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.queue.Signal(&self.fence, value)?;
            // (Without an event: this waits.)
            self.fence
                .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())?;
            if super::ledger::on() {
                super::ledger::batch(sent.elapsed().as_micros() as u64);
                for job in jobs {
                    super::ledger::recorded(
                        super::ledger::AHEAD,
                        job.staging.bytes,
                        job.staging.footprints.len() as u64,
                    );
                }
            }
        }
        Ok(())
    }
}

impl Job {
    /// # Safety
    /// `list` is an open copy list, and the job lives until it has run.
    unsafe fn record(&self, list: &ID3D12GraphicsCommandList) {
        let (s, texture) = (&self.staging, &self.copy.texture);
        let valid = s
            .valid_first
            .load(std::sync::atomic::Ordering::Acquire)
            .max(s.first);
        for (i, footprint) in s.footprints.iter().enumerate() {
            if s.part(i).0 < valid {
                continue;
            }
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: s.first - s.level0 + i as u32,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&s.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: s.base + footprint.Offset,
                        ..*footprint
                    },
                },
            };
            // SAFETY: the caller's.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// Drops failed or unstaged background upload jobs without publishing
/// uninitialized/recycled staging memory, and re-queues their texture slots.
fn abort_jobs(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
        let _ = job.then.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(_, candidate)| !jobs.iter().any(|job| Arc::ptr_eq(job, candidate)));
        // A retry can claim the copy as soon as it sees NONE. Retire the
        // failed jobs before allowing any such retry to register.
        for job in &jobs {
            job.copy
                .ahead
                .store(NONE, std::sync::atomic::Ordering::Release);
        }
        LANDED.notify_all();
    }
    for job in &jobs {
        crate::descriptor::host::remapped(job.staging.memory as usize, job.staging.read);
    }
}

/// The jobs' copies have run.
fn finish(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        let valid = job
            .staging
            .valid_first
            .load(std::sync::atomic::Ordering::Acquire)
            .max(job.staging.first);
        let sharpened = job.copy.note_ahead_upload(valid);
        job.staging.uploaded.store(true, Relaxed);
        job.staging.dirty.store(false, Relaxed);
        job.staging.note_held();
        job.copy
            .ahead
            .store(DONE, std::sync::atomic::Ordering::Release);
        job.copy_state
            .store(COPY_DONE, std::sync::atomic::Ordering::Release);
        if super::ledger::on() {
            super::ledger::filled(&job.staging);
        }
        // A host copy that replaced one with fewer levels or from an evicted
        // block, or sharpened its uploaded mip range: its SDMA copy has already
        // landed, so remake every other slot viewing it on the next pass.
        if sharpened
            || (job.staging.first == job.staging.level0 && job.copy.grown.swap(false, Relaxed))
        {
            let after = job.begun_before();
            if after != 0 {
                crate::descriptor::host::levels_changed_at(job.staging.memory as u64, after);
            } else {
                crate::descriptor::host::levels_changed(job.staging.memory as u64);
            }
        }
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(serial, _)| !jobs.iter().any(|job| job.copy.serial == *serial));
        LANDED.notify_all();
    }
    for job in &jobs {
        let us = job.asked.elapsed().as_micros() as u64;
        let n = STATS[0].fetch_add(1, Relaxed) + 1;
        let bytes = STATS[1].fetch_add(job.staging.read as u64, Relaxed) + job.staging.read as u64;
        let all = STATS[2].fetch_add(us, Relaxed) + us;
        let most = STATS[3].fetch_max(us, Relaxed).max(us);
        if n == 1 || n.is_multiple_of(5000) {
            tracing::info!(
                "textures uploaded ahead of the lists, since the start: {n}, {} MB, {:.1} ms from the asking until they were there, the longest {:.0}; {} turned down (listed={} flags={} state={} wrote={} alias={} cas={} no_stg={} filt={} cap={}), {} waited for by lists",
                bytes >> 20,
                all as f64 / n as f64 / 1e3,
                most as f64 / 1e3,
                STATS[4].load(Relaxed),
                REJECTS[0].load(Relaxed),
                REJECTS[1].load(Relaxed),
                REJECTS[2].load(Relaxed),
                REJECTS[3].load(Relaxed),
                REJECTS[4].load(Relaxed),
                REJECTS[5].load(Relaxed),
                REJECTS[6].load(Relaxed),
                REJECTS[7].load(Relaxed),
                REJECTS[8].load(Relaxed),
                STATS[5].load(Relaxed)
            );
        }
        let then = job.then.lock().unwrap_or_else(|e| e.into_inner()).take();
        for f in then.into_iter().flatten() {
            f();
        }
    }
    crate::descriptor::host::flip_now();
}

/// Whether `resource`'s host copy currently has a copy-queue upload in flight.
pub(crate) fn pending(resource: This) -> bool {
    crate::resource::made_copy(resource)
        .is_some_and(|copy| copy.ahead.load(std::sync::atomic::Ordering::Acquire) == PENDING)
}

/// Whether `resource`'s host copy was filled here: no list still brings what
/// it shows.
pub(crate) fn there(resource: This) -> bool {
    crate::resource::made_copy(resource)
        .is_some_and(|copy| copy.ahead.load(std::sync::atomic::Ordering::Acquire) == DONE)
}

/// The state of [`HostTexture::ahead`] of a new host copy.
pub(crate) fn fresh() -> AtomicU8 {
    AtomicU8::new(NONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texels of a placed texture arrive by the copy queue, all levels of
    /// them, and what waits for them is called then; a second asking finds the
    /// first on its way, and a later one is the list's.
    #[test]
    fn a_placed_texture_is_filled_ahead_of_the_lists() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        let Some(host) = crate::host::host() else {
            return;
        };
        // 256x256 BC7, nine levels.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                whole,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        }
        .cast::<u8>();
        // SAFETY: as above.
        unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509) as u8)) };
        let lease = crate::resource::texture_at(at as u64, &desc).unwrap();
        let texture = lease.this();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        assert!(!there(texture));
        assert_eq!(copy.landed_first_mip(), None);
        let Some(Taken::New(aborted)) = claim(texture, 0, u64::MAX, 0) else {
            panic!("initial upload was not taken");
        };
        aborted.copy_state.store(COPY_COMMITTED, Relaxed);
        let (stale, acknowledgement) = std::sync::mpsc::channel();
        aborted.then(move || stale.send(()).unwrap());
        abort_jobs(vec![aborted.clone()]);
        assert_eq!(
            acknowledgement.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX, 0) else {
            panic!("upload retry was not taken");
        };
        let (told, heard) = std::sync::mpsc::channel();
        let also = told.clone();
        let Some(Taken::Known(same)) = claim(texture, 0, u64::MAX, 0) else {
            panic!("not known")
        };
        assert!(Arc::ptr_eq(&job, &same));
        job.then(move || told.send(1).unwrap());
        same.then(move || also.send(2).unwrap());
        send(&job);
        let wait = std::time::Duration::from_secs(20);
        assert_eq!(
            (heard.recv_timeout(wait), heard.recv_timeout(wait)),
            (Ok(1), Ok(2))
        );
        // The retry finished on the same host copy. A late attachment to
        // the aborted job must never be treated as that retry's callback.
        let (stale, acknowledgement) = std::sync::mpsc::channel();
        aborted.then(move || stale.send(()).unwrap());
        assert_eq!(
            acknowledgement.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        );
        // Once the first upload has landed, async SDMA never re-uploads into
        // the live copy (even after `unstage`); later updates go through a
        // direct-queue prelude with proper graphics barriers.
        assert!(there(texture));
        assert_eq!(copy.landed_first_mip(), Some(0));
        assert!(claim(texture, 0, u64::MAX, 0).is_none());
        crate::texture::unstage(texture);
        assert!(claim(texture, 0, u64::MAX, 0).is_none());
        listed(&copy);
        assert!(claim(texture, 0, u64::MAX, 0).is_none());
        // Level 0 as the card has it, and as the layout says.
        let layout = crate::resource::texture_memory(texture)
            .and_then(|(_, d)| {
                crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone())
            })
            .unwrap();
        let (pitch, rows) = (1024usize, 64usize);
        let mut expected = vec![0u8; pitch * rows];
        // SAFETY: the memory above.
        let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
        layout
            .detile(tiled, 0, 0, &mut expected, pitch, pitch * rows)
            .unwrap();
        let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
                Width: 256,
                Height: 256,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        // SAFETY: an open list, live resources; the mapping spans the buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
            assert!(seen == expected.as_slice(), "level 0's blocks");
            back.Unmap(0, None);
        }
    }
}
