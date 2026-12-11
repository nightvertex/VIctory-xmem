//! Query heaps, and the title's occlusion queries on the host GPU.
//!
//! A title heap keeps one answer per query ([`Answers`]). The title's
//! occlusion queries run as host queries in segments ([`OnList`]): at every
//! title Begin or End the host query open on the host list is ended, and if
//! title queries are still open a new one is begun, so at most one host
//! occlusion query is active at a time although the title nests them
//! (Vulkan forbids two active queries of one type). Each segment's count is
//! added to every title query that was open for it when the list has run;
//! the title's `ResolveQueryData` stores the answers into its buffer when
//! the resolving list has run (`crate::list` `resolve_queries`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUERY_HEAP, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x0d9658ae,
        0xed45,
        0x469e,
        [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// D3D12 query types.
pub(crate) const OCCLUSION: u32 = 0;
pub(crate) const BINARY_OCCLUSION: u32 = 1;
pub(crate) const TIMESTAMP: u32 = 2;
pub(crate) const PIPELINE_STATISTICS: u32 = 3;
/// D3D12's occlusion heap type.
const HEAP_OCCLUSION: u32 = 0;

/// The answer of an occlusion query the host did not count: a million
/// samples, visible to every test.
pub(crate) const OLD: u64 = 1 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Desc {
    kind: u32,
    count: u32,
    nodes: u32,
}

/// A heap's answers, one per query. Held by the heap and by every host list
/// whose deferred steps name them, until reset.
pub(crate) struct Answers {
    words: Box<[AtomicU64]>,
}

impl Answers {
    fn answer(&self, index: u32) -> usize {
        std::ptr::from_ref(&self.words[index as usize]) as usize
    }
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: Desc,
    answers: Arc<Answers>,
}

/// Our query heap behind `this`, if it is one.
fn heap<'a>(this: This) -> Option<&'a Heap> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes an object of ours; its table says which.
    let ours = unsafe { &*this }.table() == FUNCTIONS.0.as_ptr();
    // SAFETY: a heap of ours.
    ours.then(|| unsafe { &*this.cast::<Heap>() })
}

/// The occlusion heap behind `this` and query `index` in it, if the layer
/// answers it (an occlusion heap, `index` in it).
#[cfg(windows)]
fn occlusion<'a>(this: This, index: u32) -> Option<&'a Heap> {
    let heap = heap(this).filter(|h| h.desc.kind == HEAP_OCCLUSION)?;
    if index >= heap.desc.count {
        return None;
    }
    Some(heap)
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    desc: *const Desc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "query heap");
    let words = (0..desc.count).map(|_| AtomicU64::new(OLD)).collect();
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
        answers: Arc::new(Answers { words }),
    });
    object::hand_out(QUERY_HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUERY_HEAP,
        iid,
        object::is(iid, &HEAP_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<QUERY_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

/// The title's `ResolveQueryData(heap, OCCLUSION, first, n)` with the
/// queries answered: the heap's answers (to be held by the resolving list)
/// and the address of each answer of `first..first + n` that lies in the heap.
/// `None` if not an occlusion resolve on one of our occlusion heaps.
pub(crate) fn resolved(
    this: This,
    kind: u32,
    first: u32,
    n: u32,
) -> Option<(Arc<Answers>, Vec<usize>)> {
    if kind != OCCLUSION {
        return None;
    }
    let heap = heap(this).filter(|h| h.desc.kind == HEAP_OCCLUSION)?;
    let end = first.saturating_add(n);
    let inside = end.min(heap.desc.count);
    let at = (first..inside).map(|i| heap.answers.answer(i)).collect();
    Some((heap.answers.clone(), at))
}

/// The answer at `at` (one of [`Answers`]), as the resolving list's landing
/// stores it into the title's buffer (`crate::queue::Written::Answer`).
pub(crate) fn landed(at: usize) -> u64 {
    // SAFETY: an answer of a heap the resolving list holds.
    unsafe { &*(at as *const AtomicU64) }.load(Ordering::Acquire)
}

#[cfg(windows)]
mod host {
    use super::*;

    /// Host queries a chunk of a list's slots holds.
    const CHUNK: u32 = 512;

    /// Pooled idle query chunks kept across host-list resets so the hundreds
    /// of recycled `HostList`s share a small working set instead of each
    /// allocating and hoarding its own `ID3D12QueryHeap` + readback buffer.
    const SPARE_CHUNKS_MOST: usize = 64;
    static SPARE_CHUNKS: std::sync::Mutex<Vec<Chunk>> = std::sync::Mutex::new(Vec::new());

    fn take_chunk() -> Option<Chunk> {
        if let Some(c) = SPARE_CHUNKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
        {
            return Some(c);
        }
        chunk()
    }

    fn give_chunks(chunks: &mut Vec<Chunk>) {
        if chunks.is_empty() {
            return;
        }
        let mut spare = SPARE_CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
        let room = SPARE_CHUNKS_MOST.saturating_sub(spare.len());
        if room > 0 {
            let take = room.min(chunks.len());
            spare.extend(chunks.drain(..take));
        }
        chunks.clear();
    }

    /// The most title queries open on one host list at once; a Begin beyond is
    /// not counted (the old answer).
    const OPEN_MOST: usize = 64;

    /// A host list's occlusion queries (`crate::host::HostList::queries`).
    #[derive(Default)]
    pub(crate) struct OnList {
        state: std::sync::Mutex<Queries>,
        /// A title query is open on the list: draws notify [`drawn`].
        open: std::sync::atomic::AtomicBool,
        /// Any query or resolved answer touched this list since its last reset:
        /// skips the mutex on [`close`] and [`reset`] for query-free lists.
        touched: std::sync::atomic::AtomicBool,
    }

    impl OnList {
        pub(crate) fn open(&self) -> bool {
            self.open.load(Ordering::Relaxed)
        }
        /// The list's steps name `answers` (a resolve's): held until its reset.
        pub(crate) fn hold(&self, answers: Arc<Answers>) {
            self.touched.store(true, Ordering::Relaxed);
            self.state().hold(&answers);
        }
        fn state(&self) -> std::sync::MutexGuard<'_, Queries> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[derive(Default)]
    struct Queries {
        /// Host query heaps and their mapped read-back buffers, kept over
        /// resets.
        chunks: Vec<Chunk>,
        /// Slots taken since the reset, from the first chunk's first on.
        used: u32,
        /// The title queries open on the list.
        open: Vec<Open>,
        /// The host slot of the segment open now.
        segment: Option<u32>,
        /// Answers the list's steps name, each once.
        held: Vec<Arc<Answers>>,
    }

    struct Chunk {
        heap: windows::Win32::Graphics::Direct3D12::ID3D12QueryHeap,
        back: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        data: *const u64,
    }

    // SAFETY: D3D12 objects are free-threaded; `data` is a persistent mapping
    // read once the list has run.
    unsafe impl Send for Chunk {}

    /// A title query open on a host list.
    pub(crate) struct Open {
        answers: Arc<Answers>,
        index: u32,
        /// The title's draws while it was open, and those that reached the
        /// host.
        draws: u64,
        recorded: u64,
        /// The host slots of its segments on this list whose steps are not
        /// recorded yet ([`Queries::flush`]).
        slots: Vec<u32>,
        /// Begun on this list, its step from zero not recorded yet.
        fresh: bool,
        /// A segment could not be had for it (no host slot).
        lost: bool,
    }

    impl Queries {
        fn hold(&mut self, answers: &Arc<Answers>) {
            if !self.held.iter().any(|a| Arc::ptr_eq(a, answers)) {
                self.held.push(answers.clone());
            }
        }

        /// Records the deferred writes that accumulate this list's segment
        /// counts into `o`'s answer once the list completes on the GPU.
        fn flush(&self, list: &crate::host::HostList, o: &mut Open) {
            let at = o.answers.answer(o.index) as *mut u8;
            if std::mem::take(&mut o.fresh) {
                list.defer_write(at, crate::queue::Written::Own(0), 8);
            }
            for slot in o.slots.drain(..) {
                let chunk = &self.chunks[(slot / CHUNK) as usize];
                // SAFETY: inside the chunk's mapping.
                let from = unsafe { chunk.data.add((slot % CHUNK) as usize) } as usize;
                list.defer_write(at, crate::queue::Written::Add(from), 8);
            }
        }

        /// Ends the open segment, if any: its count goes to every open query.
        fn end_segment(&mut self, list: &crate::host::HostList) {
            let Some(slot) = self.segment.take() else {
                return;
            };
            let chunk = &self.chunks[(slot / CHUNK) as usize];
            // SAFETY: an open list; our heap, the slot begun on it.
            unsafe {
                list.list.EndQuery(
                    &chunk.heap,
                    windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION,
                    slot % CHUNK,
                )
            };
            for q in &mut self.open {
                q.slots.push(slot);
            }
        }

        /// Begins a segment for the open queries, if there are any.
        fn begin_segment(&mut self, list: &crate::host::HostList) {
            if self.open.is_empty() {
                return;
            }
            let slot = self.used;
            if (slot / CHUNK) as usize >= self.chunks.len() {
                match take_chunk() {
                    Some(c) => self.chunks.push(c),
                    None => {
                        for q in &mut self.open {
                            q.lost = true;
                        }
                        return;
                    }
                }
            }
            self.used += 1;
            let chunk = &self.chunks[(slot / CHUNK) as usize];
            // SAFETY: an open list and our heap; no other host occlusion query
            // is active on it.
            unsafe {
                list.list.BeginQuery(
                    &chunk.heap,
                    windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION,
                    slot % CHUNK,
                )
            };
            self.segment = Some(slot);
        }
    }

    /// Query `q`, no longer open on `list`, falls back to [`OLD`] if the host
    /// could not count it or if every draw inside it was dropped.
    fn finish(list: &crate::host::HostList, q: &Open) {
        if q.lost || (q.draws > 0 && q.recorded == 0) {
            list.defer_write(
                q.answers.answer(q.index) as *mut u8,
                crate::queue::Written::Own(OLD),
                8,
            );
        }
    }

    /// A chunk of host slots: an occlusion heap and a mapped read-back buffer.
    fn chunk() -> Option<Chunk> {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        let device = &crate::host::host()?.device;
        let mut heap: Option<ID3D12QueryHeap> = None;
        let mut back: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        let readback = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(CHUNK) * 8,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: plain object creation; a read-back buffer stays mapped (it
        // is read only after the lists that resolve into it have run).
        let made = unsafe {
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
                        Count: CHUNK,
                        NodeMask: 0,
                    },
                    &mut heap,
                )
                .and_then(|()| {
                    device.CreateCommittedResource(
                        &readback,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut back,
                    )
                })
                .and_then(|()| {
                    back.as_ref()
                        .ok_or_else(windows::core::Error::empty)?
                        .Map(0, None, Some(&mut data))
                })
        };
        if let Err(e) = made {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    error = %e,
                    "occlusion queries: no host query heap, queries fall back to visible"
                )
            });
            return None;
        }
        crate::host::name(back.as_ref()?, || "host occlusion query results".into());
        Some(Chunk {
            heap: heap?,
            back: back?,
            data: data.cast(),
        })
    }

    /// The title's `BeginQuery(heap, kind, index)` on host list `list`.
    pub(crate) fn begin(list: &crate::host::HostList, heap: This, kind: u32, index: u32) {
        if kind != OCCLUSION {
            return;
        }
        let Some(heap) = occlusion(heap, index) else {
            return;
        };
        list.queries().touched.store(true, Ordering::Relaxed);
        let mut q = list.queries().state();
        q.hold(&heap.answers);
        q.end_segment(list);
        // Begun again while open: what it counted so far is discarded.
        if let Some(at) = q
            .open
            .iter()
            .position(|o| Arc::ptr_eq(&o.answers, &heap.answers) && o.index == index)
        {
            q.open.remove(at);
        }
        if q.open.len() >= OPEN_MOST {
            list.defer_write(
                heap.answers.answer(index) as *mut u8,
                crate::queue::Written::Own(OLD),
                8,
            );
            q.begin_segment(list);
            return;
        }
        q.open.push(Open {
            answers: heap.answers.clone(),
            index,
            draws: 0,
            recorded: 0,
            slots: Vec::new(),
            fresh: true,
            lost: false,
        });
        q.begin_segment(list);
        list.queries().open.store(true, Ordering::Relaxed);
    }

    /// The title's `EndQuery(heap, kind, index)` on host list `list`.
    pub(crate) fn end(list: &crate::host::HostList, heap: This, kind: u32, index: u32) {
        if kind != OCCLUSION {
            return;
        }
        let Some(heap) = occlusion(heap, index) else {
            return;
        };
        list.queries().touched.store(true, Ordering::Relaxed);
        let mut q = list.queries().state();
        q.hold(&heap.answers);
        match q
            .open
            .iter()
            .position(|o| Arc::ptr_eq(&o.answers, &heap.answers) && o.index == index)
        {
            None => {
                // Begun on another list, or not at all: not counted here.
                list.defer_write(
                    heap.answers.answer(index) as *mut u8,
                    crate::queue::Written::Own(OLD),
                    8,
                );
            }
            Some(at) => {
                q.end_segment(list);
                let mut o = q.open.remove(at);
                q.flush(list, &mut o);
                finish(list, &o);
                q.begin_segment(list);
            }
        }
        list.queries()
            .open
            .store(!q.open.is_empty(), Ordering::Relaxed);
    }

    /// A title draw on `list` (`ran`: recorded on the host), with title
    /// queries open there: they note it.
    pub(crate) fn drawn(list: &crate::host::HostList, ran: bool) {
        if !list.queries().open() {
            return;
        }
        let mut q = list.queries().state();
        for o in &mut q.open {
            o.draws += 1;
            o.recorded += u64::from(ran);
        }
    }

    /// Records `work`, a draw of the layer's own, into `list` outside the
    /// title's queries: the open segment ends before it and another begins
    /// after, so no query counts its samples.
    pub(crate) fn outside(list: &crate::host::HostList, work: impl FnOnce()) {
        if !list.queries().open() {
            return work();
        }
        list.queries().state().end_segment(list);
        work();
        list.queries().state().begin_segment(list);
    }

    /// `list` is closed where its title list waits for a memory value
    /// (`crate::list` `cut`): the open segment ends there, and the open
    /// queries go on in the next part ([`take_over`]).
    pub(crate) fn hand_over(list: &crate::host::HostList) -> Vec<Open> {
        if !list.queries().open() {
            return Vec::new();
        }
        let mut q = list.queries().state();
        q.end_segment(list);
        list.queries().open.store(false, Ordering::Relaxed);
        let mut open = std::mem::take(&mut q.open);
        for o in &mut open {
            q.flush(list, o);
        }
        open
    }

    /// The queries `open` of the part before `list` go on in it.
    pub(crate) fn take_over(list: &crate::host::HostList, open: Vec<Open>) {
        if open.is_empty() {
            return;
        }
        list.queries().touched.store(true, Ordering::Relaxed);
        let mut q = list.queries().state();
        for o in &open {
            q.hold(&o.answers);
        }
        q.open = open;
        q.begin_segment(list);
        list.queries().open.store(true, Ordering::Relaxed);
    }

    /// Before `list` closes: its open segment ends, queries still open get the
    /// old answer, and the counts are resolved into the chunks' buffers.
    pub(crate) fn close(list: &crate::host::HostList) {
        use windows::Win32::Graphics::Direct3D12::D3D12_QUERY_TYPE_OCCLUSION;
        if !list.queries().touched.load(Ordering::Relaxed) {
            return;
        }
        let mut q = list.queries().state();
        if q.used == 0 && q.open.is_empty() {
            return;
        }
        q.end_segment(list);
        list.queries().open.store(false, Ordering::Relaxed);
        for o in std::mem::take(&mut q.open) {
            list.defer_write(
                o.answers.answer(o.index) as *mut u8,
                crate::queue::Written::Own(OLD),
                8,
            );
        }
        let used = q.used;
        for (i, chunk) in q.chunks.iter().enumerate() {
            let from = i as u32 * CHUNK;
            if from >= used {
                break;
            }
            // SAFETY: an open list; our heap and read-back buffer, the slots
            // begun and ended on this list.
            unsafe {
                list.list.ResolveQueryData(
                    &chunk.heap,
                    D3D12_QUERY_TYPE_OCCLUSION,
                    0,
                    (used - from).min(CHUNK),
                    &chunk.back,
                    0,
                )
            };
        }
    }

    /// `list` is reset: its slots are free, the answers it held let go.
    pub(crate) fn reset(list: &crate::host::HostList) {
        if !list.queries().touched.swap(false, Ordering::Relaxed) {
            return;
        }
        let mut q = list.queries().state();
        q.used = 0;
        q.segment = None;
        q.open.clear();
        q.held.clear();
        give_chunks(&mut q.chunks);
        list.queries().open.store(false, Ordering::Relaxed);
    }
}

#[cfg(windows)]
pub(crate) use host::{OnList, begin, close, drawn, end, hand_over, outside, reset, take_over};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, E_POINTER, S_FALSE, S_OK, slot};

    #[test]
    fn null_descriptions_are_rejected() {
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), std::ptr::null(), &HEAP_IIDS[0], &mut heap),
            E_INVALIDARG
        );
        assert!(heap.is_null());
        // The description is checked first: a probe with no room for the
        // heap fails on it rather than answering S_FALSE.
        assert_eq!(
            create(
                std::ptr::null(),
                std::ptr::null(),
                &HEAP_IIDS[0],
                std::ptr::null_mut()
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn creation_without_an_out_pointer_only_probes() {
        let desc = Desc {
            kind: 1, // timestamps
            count: 64,
            nodes: 0,
        };
        // A known interface with no out pointer asks whether creation would
        // succeed; the heap is dropped instead of handed out.
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], std::ptr::null_mut()),
            S_FALSE
        );
        // A null interface id is tolerated: no interface, no heap.
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &desc, std::ptr::null(), &mut heap),
            E_NOINTERFACE
        );
        assert!(heap.is_null());
    }

    #[test]
    fn heaps_answer_their_interfaces_and_count_references() {
        let desc = Desc {
            kind: 0, // occlusion
            count: 8,
            nodes: 0,
        };
        let null = std::ptr::null();
        let mut heap = null;
        assert_eq!(create(null, &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        assert!(!heap.is_null());
        let query = slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(heap, 0x0);
        // Every interface the heap answers to hands out the same object.
        for iid in &HEAP_IIDS {
            let mut out = null;
            assert_eq!(query(heap, iid, &mut out), S_OK);
            assert_eq!(out as usize, heap as usize);
        }
        // An unknown interface writes null behind and reports it missing.
        let unknown = [0u8; 16];
        let mut out = heap;
        assert_eq!(query(heap, &unknown, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // A null interface id is tolerated rather than matched.
        let mut out = heap;
        assert_eq!(query(heap, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // No room for the answer is a pointer error.
        assert_eq!(query(heap, &unknown, std::ptr::null_mut()), E_POINTER);
        // References: one from creation, four from the queries, one added;
        // each release hands back what is left, the last frees the heap.
        assert_eq!(slot::<extern "system" fn(This) -> u32>(heap, 0x8)(heap), 6);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        for left in [5, 4, 3, 2, 1, 0] {
            assert_eq!(release(heap), left);
        }
    }

    #[test]
    fn occlusion_resolve_answers_and_clamps_to_heap_count() {
        let desc = Desc {
            kind: HEAP_OCCLUSION,
            count: 4,
            nodes: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(create(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        // Non-occlusion kind returns None.
        assert!(resolved(heap, TIMESTAMP, 0, 2).is_none());
        // Occlusion resolves clamp to heap count and initialize to OLD.
        let (answers, at) = resolved(heap, OCCLUSION, 2, 5).expect("occlusion heap");
        assert_eq!(at.len(), 2);
        assert_eq!(landed(at[0]), OLD);
        assert_eq!(landed(at[1]), OLD);
        // Own/Add/Answer writes land through crate::queue::Written.
        crate::queue::Written::Own(0).write(at[0] as *mut u8, 8);
        let seg1: u64 = 17;
        let seg2: u64 = 25;
        crate::queue::Written::Add(&raw const seg1 as usize).write(at[0] as *mut u8, 8);
        crate::queue::Written::Add(&raw const seg2 as usize).write(at[0] as *mut u8, 8);
        let mut out = 0u64;
        crate::queue::Written::Answer(at[0]).write((&raw mut out).cast(), 8);
        assert_eq!(out, 42);
        drop(answers);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        assert_eq!(release(heap), 0);
    }

    #[cfg(windows)]
    #[test]
    fn host_nested_and_unclosed_occlusion_queries_land_cleanly() {
        let Some(gpu) = crate::host::host() else {
            return;
        };
        let desc = Desc {
            kind: HEAP_OCCLUSION,
            count: 8,
            nodes: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(create(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        let list = gpu.new_list().expect("host list");
        // Nested queries 0 and 1 with zero draws between them -> 0 samples passed.
        begin(&list, heap, OCCLUSION, 0);
        begin(&list, heap, OCCLUSION, 1);
        end(&list, heap, OCCLUSION, 1);
        end(&list, heap, OCCLUSION, 0);
        // Query 2 sees a dropped draw -> falls back to OLD.
        begin(&list, heap, OCCLUSION, 2);
        drawn(&list, false);
        end(&list, heap, OCCLUSION, 2);
        // Query 3 left open at close -> falls back to OLD.
        begin(&list, heap, OCCLUSION, 3);
        // Query 4 ended without begin -> falls back to OLD.
        end(&list, heap, OCCLUSION, 4);
        list.close();
        gpu.execute(&[&list]);
        let (_answers, at) = resolved(heap, OCCLUSION, 0, 5).expect("resolved");
        assert_eq!(landed(at[0]), 0);
        assert_eq!(landed(at[1]), 0);
        assert_eq!(landed(at[2]), OLD);
        assert_eq!(landed(at[3]), OLD);
        assert_eq!(landed(at[4]), OLD);
        list.reset();
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        assert_eq!(release(heap), 0);
    }

    #[cfg(windows)]
    #[test]
    fn batch5_native_query_boundary() {
        let gpu=crate::host::host().expect("WARP host");
        let null=std::ptr::null();
        let mut heap=null;
        assert_eq!(create(null,&Desc{kind:HEAP_OCCLUSION,count:4,nodes:0},&HEAP_IIDS[0],&mut heap),S_OK);
        let mut allocator=null;
        assert_eq!(crate::list::create_allocator(null,0,&crate::object::IUNKNOWN,&mut allocator),S_OK);
        let mut list=null;
        assert_eq!(crate::list::create_list(null,0,0,allocator,null,&crate::object::IUNKNOWN,&mut list),S_OK);
        assert!(crate::list::host_list(list).is_none());
        let buffer=crate::resource::test_buffer(4096);
        let (data,size)=crate::resource::buffer_bytes(buffer).unwrap();
        assert!(size>=4096);
        unsafe{data.write_bytes(0xa5,4096);}
        let begin=slot::<extern "system" fn(This,This,u32,u32)>(list,0xe0);
        let end=slot::<extern "system" fn(This,This,u32,u32)>(list,0xe8);
        let resolve=slot::<extern "system" fn(This,This,u32,u32,u32,This,u64)>(list,0xf0);
        let close=slot::<extern "system" fn(This)->HRESULT>(list,0x48);
        begin(list,heap,OCCLUSION,0);
        end(list,heap,OCCLUSION,0);
        for i in 0..65 {
            let at=(i%8)*32;
            resolve(list,null,OCCLUSION,0,2,buffer,at);
            resolve(list,heap,OCCLUSION,0,1,buffer,at+8);
            resolve(list,null,BINARY_OCCLUSION,0,1,buffer,at+16);
            resolve(list,heap,OCCLUSION,3,8,buffer,at+24);
        }
        assert_eq!(close(list),S_OK);
        let translated=crate::list::thin::submitted(&[list]);
        assert_eq!(translated.len(),1);
        translated[0].wait();
        assert!(unsafe{std::slice::from_raw_parts(data,4096)}.iter().all(|&b|b==0xa5));
        gpu.execute(&[crate::list::host_list(translated[0].back()).expect("translated list")]);
        for at in (0..256).step_by(32) {
            for (i,want) in [OLD,0,1,OLD].into_iter().enumerate() {
                assert_eq!(unsafe{data.add(at+i*8).cast::<u64>().read_unaligned()},want);
            }
        }
        assert!(unsafe{std::slice::from_raw_parts(data.add(256),4096-256)}.iter().all(|&b|b==0xa5));
        drop(translated);
        let release=|o:This|slot::<extern "system" fn(This)->u32>(o,0x10)(o);
        for o in [list,buffer,allocator,heap] {assert_eq!(release(o),0);}
        println!("BATCH5_NATIVE_QUERY_BOUNDARY exact");
    }

}
