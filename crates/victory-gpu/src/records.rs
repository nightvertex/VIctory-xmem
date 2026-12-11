use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
};
use std::sync::{Condvar, LazyLock, Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::descriptor::host::HostHeap;
use crate::descriptor::{Heap, VIEW_TAG, View};

pub(crate) const SLOTS: u32 = 1 << 20;
pub(crate) const RESERVED: u32 = victory_shader::emit::RECORDS_RESERVED;
pub(crate) const BUFFER: u32 = 1 << 31;
pub(crate) const UNCOVERED: u32 = 1 << 30;
pub(crate) const SLOT: u32 = victory_shader::emit::RECORD_SLOTS;
const ROW: usize = 16;
const ROWS: usize =
    (victory_shader::emit::RECORDS_ENTRIES + victory_shader::emit::RECORDS_SHAPES) as usize;
const SHARDS: usize = 64;
const PLACED_SHARDS: usize = 16;
const AUDIT: u32 = 2048;
const AUDIT_CROWDED: u32 = 8192;
const LONG: u32 = 2;
const BUSY: u32 = 1 << 30;
const SIDE: usize = 64 << 20;
const UAV_SIDE: usize = 16 << 20;
const PLACES: usize = victory_shader::emit::RECORD_PLACES as usize;
const PLACE: usize = 16;
const KICKS: usize = 64;
const MOST: u64 = 64 << 10;

type Shard = Mutex<HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>>;
type PlacedShard =
    Mutex<HashMap<u64, Vec<u32>, std::hash::BuildHasherDefault<crate::host::AddressHash>>>;

pub(crate) struct Canon {
    heap: &'static Heap,
    pub(crate) host: &'static HostHeap,
    start: u64,
    keys: Box<[AtomicU64]>,
    refs: Box<[AtomicU32]>,
    named: Box<[AtomicU32]>,
    shards: Box<[Shard]>,
    /// Reverse index from inline `PLACED` texture base address to canonical
    /// slots holding it, eliminating the O(SLOTS) scan in `refresh_texture`.
    placed_by_start: Box<[PlacedShard]>,
    free: Mutex<VecDeque<u32>>,
    free_len: AtomicUsize,
    next: AtomicU32,
    cursor: AtomicU32,
}

unsafe impl Send for Canon {}
unsafe impl Sync for Canon {}

static STATS: [AtomicU64; 25] = [const { AtomicU64::new(0) }; 25];
static STEP: AtomicU32 = AtomicU32::new(1);
static REST: AtomicU32 = AtomicU32::new(u32::MAX);

fn step() -> u32 {
    STEP.load(Relaxed)
}
const MADE: usize = 0;
const FREED: usize = 1;
const TOLD: usize = 2;
const MOVED: usize = 3;
const STALE: usize = 4;
const RESTED: usize = 16;
pub(crate) const SCANNED: usize = 5;
pub(crate) const SLOW: usize = 6;
const COPIED: usize = 7;
const COPIED_BYTES: usize = 8;
const LEFT: usize = 9;
const STOOD: usize = 10;
const FULL: usize = 11;
pub(crate) const FRESH: usize = 12;
pub(crate) const WRITTEN: usize = 13;
pub(crate) const AGAIN: usize = 14;
pub(crate) const FIRST: usize = 15;
pub(crate) const UNPLANNED: usize = 17;
pub(crate) const APART: usize = 20;
const UNMADE: usize = 21;
const UNPLACED: usize = 22;
pub(crate) const UAV_SNAP: usize = 23;
pub(crate) const UAV_SNAP_BYTES: usize = 24;

pub(crate) fn count(what: usize, n: u64) {
    STATS[what].fetch_add(n, Relaxed);
}

pub(crate) fn apart(address: u64, len: u64, format: u32, unordered: bool) {
    if STATS[APART].fetch_add(1, Relaxed) < 24 {
        tracing::warn!(
            address = format_args!("{address:#x}"),
            len,
            format,
            unordered,
            covered = covered(address, len),
            "records: a buffer view read by number is made on a copy apart from title memory"
        );
    }
}

pub(crate) fn unmade(view: &View) -> bool {
    let Some((start, len)) = range(view).filter(|&(start, len)| start != 0 && len != 0) else {
        return false;
    };
    static SAID: AtomicU32 = AtomicU32::new(0);
    STATS[UNMADE].fetch_add(1, Relaxed);
    if SAID.fetch_add(1, Relaxed) < 16 {
        tracing::warn!(
            start = format_args!("{start:#x}"),
            len,
            covered = covered(start, len),
            word = format_args!("{:#x}", crate::descriptor::host::slot_word(view)),
            "records: a buffer view read by number could not be made yet; it is tried again when it is next named"
        );
    }
    true
}

pub(crate) fn canon() -> &'static Canon {
    static CANON: OnceLock<Canon> = OnceLock::new();
    let mut fresh = false;
    let c = CANON.get_or_init(|| {
        fresh = true;
        Canon::new()
    });
    if fresh {
        READY.store(std::ptr::from_ref(c) as usize, Release);
        for (chunk, buffer, bytes) in crate::um::mirrors() {
            c.show(chunk, &buffer, bytes);
        }
        match table() {
            Some(t) => c.host.raw_at(
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS,
                &t.buffer,
                t.offset,
                ((ROWS + 1) * ROW) as u64,
            ),
            None => tracing::error!(
                "records: no table of the views' places; buffers read by their records read nothing"
            ),
        }
        match places() {
            Some(p) => c.host.raw_at(
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS + 1,
                &p.card.buffer,
                p.card.offset,
                (PLACES * PLACE) as u64,
            ),
            None => tracing::error!(
                "records: no table of the views' slots; textures read by their records read nothing"
            ),
        }
        tracing::info!(
            slots = SLOTS,
            first = victory_shader::emit::records(),
            "records: the card reads the title's view records and its memory by address"
        );
    }
    c
}

/// Per-chunk `(gpu_va_48, chunk_bytes)` of every mirrored `um` chunk, populated
/// by [`Canon::show`] and consumed lock-free by [`encode_card_slot`] when
/// `records_vsharp()` writes direct hardware raw buffer `V#` descriptors.
static MIRROR_CHUNK_VA: [AtomicU64; victory_shader::emit::RECORDS_CHUNKS as usize] =
    [const { AtomicU64::new(0) }; victory_shader::emit::RECORDS_CHUNKS as usize];
static MIRROR_CHUNK_BYTES: [AtomicU64; victory_shader::emit::RECORDS_CHUNKS as usize] =
    [const { AtomicU64::new(0) }; victory_shader::emit::RECORDS_CHUNKS as usize];
/// Bitmask of chunks referenced by an encoded card slot before [`Canon::show`]
/// mirrored them; when any bit arrives, [`RESYNC_HEAP_COPY`] triggers one
/// full re-encode pass in [`round`].
static MISSING_CHUNKS: AtomicU64 = AtomicU64::new(0);
static RESYNC_HEAP_COPY: AtomicBool = AtomicBool::new(false);

#[inline]
fn vsharp_encode_ctx() -> Option<(u32, u32)> {
    if !victory_shader::emit::records_vsharp() {
        return None;
    }
    crate::descriptor::host::vsharp_template()
}

/// Safe null descriptor-table locator: `VSHARP_NULL * 32` when `records_vsharp()`
/// is active (pointing at the permanent all-zero null `V#` / null texture slot
/// at the top of `HostHeap`), or `0` otherwise.
#[inline]
pub(crate) fn null_locator() -> u32 {
    if victory_shader::emit::records_vsharp() {
        victory_shader::emit::VSHARP_NULL * 32
    } else {
        0
    }
}

static READY: AtomicUsize = AtomicUsize::new(0);
static CANON_HOST_CPU: AtomicUsize = AtomicUsize::new(0);

/// Maximum inline `heap_copy` slot hints stored directly inside the 64-byte
/// `CanonTsharpSlot` cache line before falling back to the `HEAP_COPY_HAS_TEX`
/// sparse block scan in `propagate_dirty_tsharps`.
const TSHARP_MAX_HINTS: usize = 6;
const TSHARP_HINTS_OVERFLOW: u32 = (TSHARP_MAX_HINTS as u32) + 1;

/// 64-byte cache-line-isolated lock-free seqlocked RAM mirror of one canonical
/// `HostHeap` 32-byte `T#` descriptor (`0..SLOTS`), plus 6 lock-free inline
/// `heap_copy` `hslot + 1` hints packed into the remaining 28 bytes of the
/// same cache line.
/// - `seq == 0`: never written yet (reads as `tsharp_null_desc()`)
/// - odd `seq`: writer in `on_canon_descriptor_write` holds the slot
/// - even `seq != 0`: consistent snapshot in `words[0..8]`
/// - `hint_len < TSHARP_HINTS_OVERFLOW`: `hints[..hint_len]` holds every
///   `heap_copy` slot bound to this canonical slot (`hslot + 1`, `0` = empty);
///   `propagate_dirty_tsharps` updates them directly in O(1) without scanning
///   the 6.29 MiB `cells` array.
/// - `hint_len >= TSHARP_HINTS_OVERFLOW`: hot shared texture (`>= 7` bindings);
///   `record_tsharp_hint` performs zero atomic writes forever (1 L1 read) and
///   any rare descriptor update falls back to scanning only active 64-slot
///   blocks marked in `HEAP_COPY_HAS_TEX`.
#[repr(C, align(64))]
struct CanonTsharpSlot {
    seq: AtomicU32,
    hint_len: AtomicU32,
    words: [AtomicU32; 8],
    hints: [AtomicU32; TSHARP_MAX_HINTS],
}

const _: () = assert!(std::mem::size_of::<CanonTsharpSlot>() == 64);

fn tsharp_slots() -> &'static [CanonTsharpSlot] {
    static SLOTS_ARR: OnceLock<Box<[CanonTsharpSlot]>> = OnceLock::new();
    SLOTS_ARR.get_or_init(|| {
        (0..SLOTS)
            .map(|_| CanonTsharpSlot {
                seq: AtomicU32::new(0),
                hint_len: AtomicU32::new(0),
                words: [const { AtomicU32::new(0) }; 8],
                hints: [const { AtomicU32::new(0) }; TSHARP_MAX_HINTS],
            })
            .collect()
    })
}

/// 3 KiB L1-resident bitmap (1 bit per 64-slot block of `heap_copy`, covering
/// `VSHARP_HEAP_SLOTS = 1,572,864` slots in 384 `u64` words) marking blocks
/// that have ever held a live texture/typed-buffer `cslot`. Used only on the
/// rare overflow fallback in `propagate_dirty_tsharps` to skip empty and
/// buffer-only regions of `heap_copy`.
const HEAP_COPY_TEX_BLOCKS: usize =
    (victory_shader::emit::VSHARP_HEAP_SLOTS as usize).div_ceil(64);
const HEAP_COPY_TEX_WORDS: usize = HEAP_COPY_TEX_BLOCKS.div_ceil(64);
static HEAP_COPY_HAS_TEX: [AtomicU64; HEAP_COPY_TEX_WORDS] =
    [const { AtomicU64::new(0) }; HEAP_COPY_TEX_WORDS];

#[inline]
fn mark_heap_copy_has_tex(hslot: usize) {
    let block = hslot >> 6;
    let w = block >> 6;
    if let Some(word) = HEAP_COPY_HAS_TEX.get(w) {
        let bit = 1u64 << (block & 63);
        if word.load(Relaxed) & bit == 0 {
            word.fetch_or(bit, Release);
        }
    }
}

#[inline]
fn record_tsharp_hint(cslot: u32, hslot: u32) {
    if cslot == 0 || cslot >= SLOTS {
        return;
    }
    let slot = &tsharp_slots()[cslot as usize];
    let len = slot.hint_len.load(Acquire);
    if len >= TSHARP_HINTS_OVERFLOW {
        return;
    }
    let encoded = hslot.wrapping_add(1);
    let n = (len as usize).min(TSHARP_MAX_HINTS);
    for i in 0..n {
        if slot.hints[i].load(Relaxed) == encoded {
            return;
        }
    }
    loop {
        let cur = slot.hint_len.load(Acquire);
        if cur >= TSHARP_HINTS_OVERFLOW {
            return;
        }
        let n = (cur as usize).min(TSHARP_MAX_HINTS);
        for i in 0..n {
            if slot.hints[i].load(Relaxed) == encoded {
                return;
            }
        }
        if cur as usize >= TSHARP_MAX_HINTS {
            slot.hint_len.store(TSHARP_HINTS_OVERFLOW, Release);
            return;
        }
        if slot
            .hint_len
            .compare_exchange_weak(cur, cur + 1, AcqRel, Acquire)
            .is_ok()
        {
            slot.hints[cur as usize].store(encoded, Release);
            return;
        }
    }
}

/// Clears inline `hslot` hints when `Canon::reclaim_at_least` frees `cslot`
/// while holding `BUSY` (no `cells` entry or active `hold` references `cslot`).
#[inline]
fn reset_tsharp_hints(cslot: u32) {
    if cslot == 0 || cslot >= SLOTS {
        return;
    }
    let slot = &tsharp_slots()[cslot as usize];
    if slot.hint_len.load(Relaxed) != 0 {
        for h in &slot.hints {
            h.store(0, Relaxed);
        }
        slot.hint_len.store(0, Release);
    }
}

/// 128 KiB dirty bitset (`1 bit` per canonical slot `0..SLOTS`) + 2 KiB L1
/// summary bitmap (1 bit per 64-slot word) marked by `on_canon_descriptor_write`
/// and drained in ~15-40 us by `propagate_dirty_tsharps` at the end of `round_dirty`.
static TSHARP_DIRTY_CSLOTS: [AtomicU64; SLOTS as usize / 64] =
    [const { AtomicU64::new(0) }; SLOTS as usize / 64];
static TSHARP_DIRTY_L1: [AtomicU64; (SLOTS as usize / 64) / 64] =
    [const { AtomicU64::new(0) }; (SLOTS as usize / 64) / 64];
static TSHARP_ANY_DIRTY: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Canonical slot currently being mirrored inside `told_at_words` for a
    /// solo reference (`refs == 1`) whose `hslot` is immediately written via
    /// `tbuf` in `process_runs`, avoiding an unnecessary full-heap propagation.
    static IN_TOLD_SOLO_SLOT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline]
unsafe fn write_slot_32(dst: usize, words: &[u32; 8]) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};
    // SAFETY: caller guarantees `dst` is a valid 32-byte slot; AVX is enabled.
    unsafe {
        let v = _mm256_loadu_si256(words.as_ptr() as *const __m256i);
        _mm256_storeu_si256(dst as *mut __m256i, v);
    }
}

/// Fills `bytes` (a multiple of 32) at `dst` with the probed 32-byte null `T#`.
///
/// # Safety
/// `dst` must span `bytes` valid writable bytes, a multiple of 32.
pub(crate) unsafe fn fill_tsharp_null(dst: usize, bytes: usize) {
    let null = crate::descriptor::host::tsharp_null_desc();
    for off in (0..bytes).step_by(32) {
        // SAFETY: caller's bounds.
        unsafe { write_slot_32(dst + off, &null) };
    }
}

/// Called from `HostHeap::copy_to` on `Canon::host` whenever canonical slot
/// `cslot < SLOTS` is updated: writes `desc` into the seqlocked RAM mirror and
/// marks `cslot` in `TSHARP_DIRTY_CSLOTS` so `round_dirty` propagates it to
/// every referencing `heap_copy` `T#` slot before the next GPU submission.
pub(crate) fn on_canon_descriptor_write(cslot: u32, desc: [u32; 8]) {
    if cslot >= SLOTS {
        return;
    }
    let slot = &tsharp_slots()[cslot as usize];
    let s0 = loop {
        let cur = slot.seq.load(Relaxed);
        if cur & 1 == 0
            && slot
                .seq
                .compare_exchange_weak(cur, cur.wrapping_add(1), Acquire, Relaxed)
                .is_ok()
        {
            break cur;
        }
        std::hint::spin_loop();
    };
    for i in 0..8 {
        slot.words[i].store(desc[i], Relaxed);
    }
    let mut s2 = s0.wrapping_add(2);
    if s2 == 0 {
        s2 = 2;
    }
    // SeqCst forms a Dekker pair with `Canon::hold` (`fetch_add(SeqCst)`) +
    // `read_canon_desc` (`Acquire`), ensuring `refs == 0` can never skip dirty
    // marking while a concurrent binder reads stale descriptor words.
    slot.seq.store(s2, SeqCst);
    let refs = canon_ref_count(cslot);
    if (READY.load(Relaxed) != 0 && refs == 0)
        || (refs == 1 && IN_TOLD_SOLO_SLOT.get() == cslot)
    {
        return;
    }
    let w = (cslot >> 6) as usize;
    TSHARP_DIRTY_CSLOTS[w].fetch_or(1u64 << (cslot & 63), AcqRel);
    TSHARP_DIRTY_L1[w >> 6].fetch_or(1u64 << (w & 63), AcqRel);
    TSHARP_ANY_DIRTY.store(true, Release);
}

#[inline]
fn read_canon_desc(cslot: u32, null_desc: [u32; 8]) -> [u32; 8] {
    if cslot == 0 || cslot >= SLOTS {
        return null_desc;
    }
    let slot = &tsharp_slots()[cslot as usize];
    loop {
        let s1 = slot.seq.load(Acquire);
        if s1 == 0 {
            return null_desc;
        }
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let mut w = [0u32; 8];
        for i in 0..8 {
            w[i] = slot.words[i].load(Relaxed);
        }
        std::sync::atomic::fence(Acquire);
        if slot.seq.load(Relaxed) == s1 {
            return w;
        }
    }
}

#[inline]
pub(crate) fn read_canon_desc_locked(cslot: u32, null_desc: [u32; 8]) -> [u32; 8] {
    read_canon_desc(cslot, null_desc)
}

/// Serializes `propagate_dirty_tsharps` (exclusive write guard) against all
/// `heap_copy` `T#` mirror writers (`process_runs`, `heap_copy` initial fill,
/// and `told`, each taking a shared read guard per 64-slot chunk).
///
/// Closes three GPUVM UAF races on `heap_copy + TSHARP_DELTA`:
/// - `process_runs` cannot overwrite `tdst[hslot]` with a pre-update `tbuf[k]`
///   snapshot after `propagate_dirty_tsharps` cleared `TSHARP_DIRTY_CSLOTS[cslot]`.
/// - `propagate_dirty_tsharps` cannot clobber a slot reassigned from `cslot_A`
///   to `cslot_B` by a concurrent `told_at_words` + `process_runs`.
/// - `record_tsharp_hint` (`hints[cur]` store / `OVERFLOW` transition) and
///   `mark_heap_copy_has_tex` are completely published before
///   `propagate_dirty_tsharps` observes `hint_len` or drains dirty bits.
static TSHARP_SYNC: RwLock<()> = RwLock::new(());

/// Propagates any canonical `T#` descriptors updated via `on_canon_descriptor_write`
/// (texture upload flips, `refresh_texture`, `rest`, `unmake`, `stand_in`) into
/// every live `heap_copy` `T#` mirror slot.
///
/// Fast path (99%+ of streaming texture mip updates): resolves the dirty
/// canonical slot's `<= 6` inline `CanonTsharpSlot::hints` directly in O(1)
/// without waking worker threads or scanning the 6.29 MiB `cells` array.
/// Overflow fallback (only if a hot shared texture bound in `>= 7` view slots
/// changed): scans only active 64-slot blocks marked in `HEAP_COPY_HAS_TEX`
/// inline on the calling thread. Must NEVER call `jobs::each_view(true, ...)`
/// while holding `TSHARP_SYNC.write()`, because `process_runs` holds
/// `POOLS[1].turn` across `each_view` while acquiring `TSHARP_SYNC.read()`
/// per chunk (#924 AB-BA deadlock).
fn propagate_dirty_tsharps(at: usize, count: u32, cells: &[AtomicU32]) {
    let _lock = TSHARP_SYNC.write().unwrap_or_else(|e| e.into_inner());
    if !TSHARP_ANY_DIRTY.swap(false, AcqRel) {
        return;
    }
    let len = (count as usize).min(cells.len());
    if len == 0 {
        // Still drain the dirty bits so they don't linger.
        for (l1_idx, l1_word) in TSHARP_DIRTY_L1.iter().enumerate() {
            if l1_word.load(Relaxed) == 0 {
                continue;
            }
            let mut l1_bits = l1_word.swap(0, AcqRel);
            while l1_bits != 0 {
                let b = l1_bits.trailing_zeros() as usize;
                l1_bits &= l1_bits - 1;
                TSHARP_DIRTY_CSLOTS[(l1_idx << 6) | b].swap(0, AcqRel);
            }
        }
        return;
    }
    let slots = tsharp_slots();
    let null_tsharp = crate::descriptor::host::tsharp_null_desc();
    let tdst_base = at + victory_shader::emit::TSHARP_DELTA as usize * 32;
    let mut overflow_small = [0u32; 8];
    let mut overflow_n = 0usize;
    let mut overflow_extra: Vec<u32> = Vec::new();
    let mut min_slot = u32::MAX;
    let mut max_slot = 0u32;
    for (l1_idx, l1_word) in TSHARP_DIRTY_L1.iter().enumerate() {
        if l1_word.load(Relaxed) == 0 {
            continue;
        }
        let mut l1_bits = l1_word.swap(0, AcqRel);
        while l1_bits != 0 {
            let b = l1_bits.trailing_zeros() as usize;
            l1_bits &= l1_bits - 1;
            let w_idx = (l1_idx << 6) | b;
            let mut bits = TSHARP_DIRTY_CSLOTS[w_idx].swap(0, AcqRel);
            let base = (w_idx as u32) << 6;
            while bits != 0 {
                let cslot = base + bits.trailing_zeros();
                bits &= bits - 1;
                let slot = &slots[cslot as usize];
                let hlen = slot.hint_len.load(Acquire);
                if hlen < TSHARP_HINTS_OVERFLOW {
                    if hlen != 0 {
                        let desc = read_canon_desc(cslot, null_tsharp);
                        for i in 0..(hlen as usize) {
                            let enc = slot.hints[i].load(Acquire);
                            if enc != 0 {
                                let idx = (enc - 1) as usize;
                                if idx < len && cells[idx].load(Relaxed) == cslot {
                                    // SAFETY: `tdst_base + idx * 32` is mapped in `HostHeap`'s `T#` mirror.
                                    unsafe { write_slot_32(tdst_base + idx * 32, &desc) };
                                }
                            }
                        }
                    }
                } else {
                    min_slot = min_slot.min(cslot);
                    max_slot = max_slot.max(cslot);
                    if overflow_n < overflow_small.len() {
                        overflow_small[overflow_n] = cslot;
                    } else {
                        overflow_extra.push(cslot);
                    }
                    overflow_n += 1;
                }
            }
        }
    }
    if overflow_n == 0 {
        return;
    }
    let tex_words = len.div_ceil(64).div_ceil(64).min(HEAP_COPY_TEX_WORDS);
    if overflow_n <= overflow_small.len() {
        let mut descs = [[0u32; 8]; 8];
        for i in 0..overflow_n {
            descs[i] = read_canon_desc(overflow_small[i], null_tsharp);
        }
        let small_slice = &overflow_small[..overflow_n];
        for w_idx in 0..tex_words {
            let mut mask = HEAP_COPY_HAS_TEX[w_idx].load(Acquire);
            while mask != 0 {
                let b = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let lo = ((w_idx << 6) | b) << 6;
                let hi = (lo + 64).min(len);
                for index in lo..hi {
                    let cslot = cells[index].load(Relaxed);
                    if cslot >= min_slot && cslot <= max_slot {
                        for (i, &target) in small_slice.iter().enumerate() {
                            if cslot == target {
                                // SAFETY: `tdst_base + index * 32` is mapped in `HostHeap`'s `T#` mirror.
                                unsafe { write_slot_32(tdst_base + index * 32, &descs[i]) };
                                break;
                            }
                        }
                    }
                }
            }
        }
    } else {
        const WORDS: usize = SLOTS as usize / 64;
        static SCRATCH: OnceLock<Mutex<Box<[u64]>>> = OnceLock::new();
        let mut dirty = SCRATCH
            .get_or_init(|| Mutex::new(vec![0u64; WORDS].into_boxed_slice()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut dirty_words: Vec<usize> = Vec::with_capacity(overflow_n);
        for &cslot in overflow_small.iter().chain(overflow_extra.iter()) {
            let w = (cslot >> 6) as usize;
            if dirty[w] == 0 {
                dirty_words.push(w);
            }
            dirty[w] |= 1u64 << (cslot & 63);
        }
        for w_idx in 0..tex_words {
            let mut mask = HEAP_COPY_HAS_TEX[w_idx].load(Acquire);
            while mask != 0 {
                let b = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let lo = ((w_idx << 6) | b) << 6;
                let hi = (lo + 64).min(len);
                for index in lo..hi {
                    let cslot = cells[index].load(Relaxed);
                    if cslot >= min_slot && cslot <= max_slot {
                        // SAFETY: `cslot <= max_slot < SLOTS`, so `(cslot >> 6) < WORDS`.
                        let w = unsafe { *dirty.get_unchecked((cslot >> 6) as usize) };
                        if (w >> (cslot & 63)) & 1 != 0 {
                            let desc = read_canon_desc(cslot, null_tsharp);
                            // SAFETY: `tdst_base + index * 32` is mapped in `HostHeap`'s `T#` mirror.
                            unsafe { write_slot_32(tdst_base + index * 32, &desc) };
                        }
                    }
                }
            }
        }
        for w_idx in dirty_words {
            dirty[w_idx] = 0;
        }
    }
}

#[inline]
fn in_vsharp_region(ptr: usize) -> bool {
    let base = CANON_HOST_CPU.load(Relaxed);
    if base == 0 {
        return false;
    }
    let lo = base + victory_shader::emit::VSHARP_BASE as usize * 32;
    let hi = base + victory_shader::emit::VSHARP_NULL as usize * 32;
    ptr >= lo && ptr < hi
}

pub(crate) fn mirrored(chunk: usize, buffer: &ID3D12Resource, bytes: u64) {
    let at = READY.load(Acquire);
    if at != 0 {
        unsafe { &*(at as *const Canon) }.show(chunk, buffer, bytes);
    }
}

/// Flushes any canonical `T#` updates written after `round_dirty` (such as
/// `descriptor::make_waiting()` texture uploads/evictions or async stream flips)
/// into `heap_copy` before `ExecuteCommandLists`.
pub(crate) fn flush_dirty_tsharps() {
    if !victory_shader::emit::records_tsharp() || !TSHARP_ANY_DIRTY.load(Acquire) {
        return;
    }
    crate::descriptor::title_view_heaps(|heap| {
        let (start, count) = (heap.start, heap.count());
        if count == 0 {
            return;
        }
        if let Some(at) = existing_heap_copy(start, count) {
            propagate_dirty_tsharps(at, count, &heap.named);
        }
    });
}

pub(crate) fn before_send() {
    crate::um::mirror_wanted();
    flush_dirty_tsharps();
}

fn shard_of(key: u64) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % SHARDS
}

fn placed_shard(start: u64) -> usize {
    (start.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 60) as usize % PLACED_SHARDS
}

fn key_of(i: u32, generation: u32) -> u64 {
    u64::from(generation) << 32 | u64::from(i)
}

fn read(handle: u64) -> [u32; 4] {
    crate::descriptor::read_head(handle)
}

struct Table {
    buffer: ID3D12Resource,
    offset: u64,
    data: usize,
}

unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    fn new(bytes: usize, name: &'static str, said: &'static str) -> Option<Table> {
        let card = Some(crate::um::own(bytes, true)).flatten().and_then(|at| {
            let (buffer, offset) = crate::um::mirror_at(at as u64, bytes as u64)?;
            Some(Table {
                buffer,
                offset,
                data: at,
            })
        });
        let table = match card {
            Some(table) => table,
            None => {
                let (buffer, data) = crate::host::host()?.upload_buffer(bytes as u64)?;
                crate::host::name(&buffer, || name.to_owned());
                Table {
                    buffer,
                    offset: 0,
                    data: data as usize,
                }
            }
        };
        unsafe { std::ptr::write_bytes(table.data as *mut u8, 0, bytes) };
        tracing::info!(
            at = format_args!("{:#x}", table.data),
            mb = bytes >> 20,
            card = crate::um::dedicated_vram(table.data, bytes),
            "records: {said}"
        );
        Some(table)
    }
}

fn table() -> Option<&'static Table> {
    static TABLE: OnceLock<Option<Table>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            Table::new(
                // And the row of the heap's copy (`heap_copy`).
                (ROWS + 1) * ROW,
                "where the views of title memory lie, by record",
                "the table of the views' places",
            )
        })
        .as_ref()
}

struct Places {
    card: Table,
    held: Box<[AtomicU32]>,
    moving: Mutex<()>,
}

fn places() -> Option<&'static Places> {
    static PLACES_TABLE: OnceLock<Option<Places>> = OnceLock::new();
    PLACES_TABLE
        .get_or_init(|| {
            Some(Places {
                card: Table::new(
                    PLACES * PLACE,
                    "the views' slots, by record",
                    "the table of the views' slots",
                )?,
                held: (0..PLACES).map(|_| AtomicU32::new(0)).collect(),
                moving: Mutex::new(()),
            })
        })
        .as_ref()
}

fn places_of(key: u64) -> [usize; 2] {
    victory_shader::emit::record_places(key as u32, (key >> 32) as u32)
        .map(|place| place as usize % PLACES)
}

impl Places {
    fn put(&self, at: usize, key: u64, slot: u32) {
        let to = (self.card.data + at * PLACE) as *mut u32;
        unsafe {
            to.add(2).write_volatile(0);
            to.write_volatile(key as u32);
            to.add(1).write_volatile((key >> 32) as u32);
            to.add(2).write_volatile(slot);
        }
        self.held[at].store(slot, Release);
    }

    fn find(&self, keys: &[AtomicU64], key: u64) -> u32 {
        for at in places_of(key) {
            let slot = self.held[at].load(Acquire);
            if slot != 0
                && keys
                    .get(slot as usize)
                    .is_some_and(|k| k.load(Acquire) == key)
            {
                return slot;
            }
        }
        0
    }

    fn way(&self, keys: &[AtomicU64], first: usize) -> Option<Vec<usize>> {
        let mut way = vec![first];
        while let Some(&at) = way.last() {
            let slot = self.held[at].load(Acquire);
            if slot == 0 {
                return Some(way);
            }
            if way.len() > KICKS {
                return None;
            }
            let [a, b] = places_of(keys.get(slot as usize)?.load(Acquire));
            let next = if a == at { b } else { a };
            if way.contains(&next) {
                return None;
            }
            way.push(next);
        }
        None
    }

    fn insert(&self, keys: &[AtomicU64], key: u64, slot: u32) -> bool {
        let _moving = self.moving.lock().unwrap_or_else(|e| e.into_inner());
        let [a, b] = places_of(key);
        let Some(way) = self.way(keys, a).or_else(|| self.way(keys, b)) else {
            return false;
        };
        for pair in way.windows(2).rev() {
            let moved = self.held[pair[0]].load(Acquire);
            let Some(moved_key) = keys.get(moved as usize).map(|k| k.load(Acquire)) else {
                return false;
            };
            self.put(pair[1], moved_key, moved);
        }
        self.put(way[0], key, slot);
        true
    }

    fn remove(&self, key: u64, slot: u32) {
        let _moving = self.moving.lock().unwrap_or_else(|e| e.into_inner());
        for at in places_of(key) {
            if self.held[at].load(Acquire) == slot {
                self.put(at, 0, 0);
            }
        }
    }
}

fn row(at: usize, view: Option<&View>) {
    let Some(t) = table() else {
        return;
    };
    if at >= ROWS {
        return;
    }
    let words = match view.map(|view| (kind(view), view)) {
        Some((Kind::Buffer, view)) => match range(view) {
            Some((start, len)) => {
                crate::um::lazy::want(start as usize, len as usize, crate::um::lazy::Who::Record);
                crate::um::cpu_pointer(start, len, "raw address in record");
                [
                    start as u32,
                    (start >> 32) as u32,
                    len.min(u64::from(u32::MAX)) as u32,
                    crate::descriptor::host::slot_word(view),
                ]
            }
            None => [0; 4],
        },
        Some((Kind::Structure, view)) => {
            let at = crate::descriptor::host::view_address(view).unwrap_or(0);
            if at != 0 {
                crate::um::lazy::want(at as usize, 64 << 10, crate::um::lazy::Who::Record);
            }
            crate::um::cpu_pointer(at, 1, "acceleration structure");
            [at as u32, (at >> 32) as u32, u32::MAX, 0]
        }
        _ => [0; 4],
    };
    let to = (t.data + at * ROW) as *mut u32;
    for (n, word) in words.into_iter().enumerate() {
        unsafe { to.add(n).write_volatile(word) };
    }
}

#[cfg(feature = "diagnostics")]
pub(crate) fn seen(words: &[u32; 4]) -> Option<(u64, u32, u32)> {
    use victory_shader::emit::{RECORD_TAG, RECORDS_ENTRIES};
    let t = table()?;
    let [tag, first, second, _] = *words;
    let kind = second >> 30;
    let row = match kind {
        0 => first.min(RECORDS_ENTRIES - 2),
        2 => RECORDS_ENTRIES + (second >> 8 & 0x3F_FFFF),
        _ => RECORDS_ENTRIES - 1,
    };
    let at = (t.data + row as usize * ROW) as *const [u32; 4];
    let [off_lo, off_hi, table_len, word] = unsafe { at.read_volatile() };
    let at_lo = if kind == 0 { 0 } else { first };
    let at_hi = match kind {
        2 => second & 0xFF,
        1 => second & 0x7FFF,
        _ => 0,
    };
    let (lo, carry) = at_lo.overflowing_add(off_lo);
    let hi = at_hi.wrapping_add(off_hi).wrapping_add(u32::from(carry));
    let code = second >> 15 & 0x7FFF;
    let constant_len = if code < 0x4000 {
        code
    } else {
        (code & 0x3FFF) << 8
    };
    let len = if kind == 1 { constant_len } else { table_len };
    let len = if tag == RECORD_TAG { len } else { 0 };
    Some((u64::from(hi) << 32 | u64::from(lo), len, word))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn expected(view: &View) -> Option<(u64, u64, u32, bool, bool)> {
    let (start, len) = range(view)?;
    Some((
        start,
        len,
        crate::descriptor::host::slot_word(view),
        typed(view),
        start == 0 || len == 0 || covered(start, len),
    ))
}

/// The range a program reading `view` as raw bytes finds for its record in
/// the table ([`row`]: the first byte's title address and the length), for
/// the record to carry it pre-decoded (`victory_shader::emit::records_carry_ranges`).
/// Covers constant buffer views as well as raw/structured SRVs, UAVs, and
/// acceleration structures so shaders resolve every buffer view branch-free.
pub(crate) fn carried_range(view: &View) -> Option<(u64, u32)> {
    match kind(view) {
        Kind::Buffer => {
            range(view).map(|(start, len)| (start, len.min(u64::from(u32::MAX)) as u32))
        }
        Kind::Structure => Some((
            crate::descriptor::host::view_address(view).unwrap_or(0),
            u32::MAX,
        )),
        Kind::Texture | Kind::Other => None,
    }
}

pub(crate) fn entry_made(i: u32, view: Option<&View>) {
    if i < victory_shader::emit::RECORDS_ENTRIES - 1 {
        row(i as usize, view);
    }
}

pub(crate) fn shape_made(n: u32, view: &View) {
    row(
        victory_shader::emit::RECORDS_ENTRIES as usize + n as usize,
        Some(view),
    );
}

impl Canon {
    fn new() -> Canon {
        crate::descriptor::host::probe_view_limit();
        let made = (victory_shader::emit::records() != 0)
            .then(|| crate::descriptor::canon_heap(SLOTS))
            .flatten()
            .and_then(|heap| heap.host().map(|host| (heap, host)));
        let Some((heap, host)) = made else {
            crate::host::fail(format_args!(
                "records: the heap of views by record could not be made, and shaders read their views through it"
            ));
        };
        let host: &'static HostHeap = unsafe { &*std::ptr::from_ref(host) };
        CANON_HOST_CPU.store(host.slot_cpu_ptr(0), Release);
        host.enable_canon_tsharp();
        let cells = |n: u32| (0..n).map(|_| AtomicU32::new(0)).collect::<Box<[_]>>();
        Canon {
            heap,
            host,
            start: heap.start,
            keys: (0..SLOTS).map(|_| AtomicU64::new(0)).collect(),
            refs: cells(SLOTS),
            named: cells(SLOTS),
            shards: (0..SHARDS).map(|_| Shard::default()).collect(),
            placed_by_start: (0..PLACED_SHARDS).map(|_| PlacedShard::default()).collect(),
            free: Mutex::new(VecDeque::new()),
            free_len: AtomicUsize::new(0),
            next: AtomicU32::new(1),
            cursor: AtomicU32::new(1),
        }
    }

    fn show(&self, chunk: usize, buffer: &ID3D12Resource, bytes: u64) {
        let first = victory_shader::emit::records();
        let chunk_u32 = chunk as u32;
        if first == 0 || chunk_u32 >= victory_shader::emit::RECORDS_CHUNKS {
            return;
        }
        self.host.raw_at(first + chunk_u32, buffer, 0, bytes);
        self.host.raw_uav_at(
            first + victory_shader::emit::RECORDS_CHUNKS + chunk_u32,
            buffer,
            0,
            bytes,
        );
        // Record the 48-bit GPU VA and byte extent for direct `V#` encoding.
        // Prefer the exact `V#` RADV just wrote, falling back to GetGPUVirtualAddress.
        let va = self
            .host
            .read_raw_vsharp(first + chunk_u32)
            .map(|w| u64::from(w[0]) | (u64::from(w[1] & 0xFFFF) << 32))
            .filter(|&va| va != 0)
            .unwrap_or_else(|| {
                // SAFETY: a live D3D12 buffer resource.
                unsafe { buffer.GetGPUVirtualAddress() & 0xFFFF_FFFF_FFFF }
            });
        if va != 0 && chunk < MIRROR_CHUNK_VA.len() {
            MIRROR_CHUNK_BYTES[chunk].store(bytes, Relaxed);
            MIRROR_CHUNK_VA[chunk].store(va, Release);
            let bit = 1u64 << chunk;
            if MISSING_CHUNKS.fetch_and(!bit, AcqRel) & bit != 0 {
                RESYNC_HEAP_COPY.store(true, Release);
            }
        }
    }

    pub(crate) fn heap(&self) -> &'static Heap {
        self.heap
    }

    pub(crate) fn handle(&self, slot: u32) -> u64 {
        self.start + u64::from(slot) * 32
    }

    pub(crate) fn holds(&self, slot: u32, key: u64) -> bool {
        slot != 0
            && self
                .keys
                .get(slot as usize)
                .is_some_and(|k| k.load(Acquire) == key)
    }

    pub(crate) fn touch(&self, slot: u32) {
        let now = step();
        if let Some(named) = self.named.get(slot as usize)
            && named.load(Relaxed) != now
        {
            named.store(now, Relaxed);
        }
    }

    fn take(&self) -> u32 {
        if let Some(slot) = self
            .free
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
        {
            self.free_len.fetch_sub(1, Relaxed);
            return slot;
        }
        let slot = self.next.fetch_add(1, AcqRel);
        if slot < SLOTS {
            return slot;
        }
        self.next.store(SLOTS, Release);
        0
    }

    pub(crate) fn slot(&self, key: u64, view: &View, now: bool) -> u32 {
        let frame = step();
        let shard = &self.shards[shard_of(key)];
        let slot = {
            let mut map = shard.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&slot) = map.get(&key) {
                self.named[slot as usize].store(frame, Relaxed);
                return slot;
            }
            let mut slot = self.take();
            if slot == 0 {
                drop(map);
                let rest = REST.load(Relaxed);
                self.reclaim_at_least(1024, SLOTS, rest, rest);
                map = shard.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&slot) = map.get(&key) {
                    return slot;
                }
                slot = self.take();
                if slot == 0 {
                    if STATS[FULL].fetch_add(1, Relaxed) == 0 {
                        tracing::error!("records: every view slot is held; new views read nothing");
                    }
                    return 0;
                }
            }
            self.named[slot as usize].store(frame, Relaxed);
            self.keys[slot as usize].store(key, Release);
            if let Some(start) = crate::descriptor::placed_key_start(key) {
                self.placed_by_start[placed_shard(start)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(start)
                    .or_default()
                    .push(slot);
            }
            let words = [VIEW_TAG, key as u32, (key >> 32) as u32, slot];
            unsafe { (self.handle(slot) as *mut [u32; 4]).write_volatile(words) };
            if !places().is_some_and(|p| p.insert(&self.keys, key, slot))
                && STATS[UNPLACED].fetch_add(1, Relaxed) == 0
            {
                tracing::error!(
                    key = format_args!("{key:#x}"),
                    slot,
                    "records: no place in the table of the views' slots; the view reads nothing"
                );
            }
            map.insert(key, slot);
            slot
        };
        STATS[MADE].fetch_add(1, Relaxed);
        let _ = view;
        if now {
            self.host.mirror(slot, self.handle(slot), true);
        }
        slot
    }

    fn hold(&self, slot: u32, key: u64) -> bool {
        let Some(refs) = self.refs.get(slot as usize) else {
            return false;
        };
        if refs.fetch_add(1, SeqCst) < BUSY && self.keys[slot as usize].load(Acquire) == key {
            return true;
        }
        refs.fetch_sub(1, AcqRel);
        false
    }

    fn release(&self, slot: u32) {
        if let Some(refs) = self.refs.get(slot as usize) {
            self.named[slot as usize].store(step(), Relaxed);
            refs.fetch_sub(1, AcqRel);
        }
    }

    /// Ends the claim `reclaim` made on a slot it frees. The count is BUSY, plus any
    /// `hold` that read it before the claim ended, and those take themselves back:
    /// subtracting BUSY keeps their count, where storing 0 would let their undo wrap
    /// it to `u32::MAX` (the slot would then never be freed, nor held again).
    fn unclaim(&self, slot: u32) {
        self.refs[slot as usize].fetch_sub(BUSY, Release);
    }

    fn reclaim(&self, most: u32, rest: u32, long: u32) {
        let _ = self.reclaim_at_least(u32::MAX, most, rest, long);
    }

    fn reclaim_at_least(&self, goal: u32, most: u32, rest: u32, long: u32) -> u32 {
        let end = self.next.load(Acquire).min(SLOTS);
        if end <= 1 || rest == u32::MAX || goal == 0 {
            return 0;
        }
        let aged = |slot: u32| step().saturating_sub(self.named[slot as usize].load(Relaxed));
        let mut freed = 0u32;
        for _ in 0..most.min(end - 1) {
            if freed >= goal {
                break;
            }
            let mut slot = self.cursor.fetch_add(1, Relaxed);
            if slot >= end {
                self.cursor.store(2, Relaxed);
                slot = 1;
            }
            let key = self.keys[slot as usize].load(Acquire);
            if key == 0 || self.refs[slot as usize].load(Acquire) != 0 || aged(slot) < rest {
                continue;
            }
            if aged(slot) < long {
                if self.host.rests(slot) {
                    continue;
                }
                if let Some(view) = crate::descriptor::view_of(key as u32, (key >> 32) as u32) {
                    self.host.rest(slot);
                    STATS[RESTED].fetch_add(1, Relaxed);
                    // Dekker pair with `Canon::hold` (`fetch_add(SeqCst)`) +
                    // `quick_key` (`Acquire`): `rest` already cleared `quick[slot]`
                    // with `Release`, so a `SeqCst` fence + `SeqCst` load here
                    // guarantees any binder that skipped `mirror` after seeing
                    // the old `quick` key is observed and re-mirrored below.
                    std::sync::atomic::fence(SeqCst);
                    if self.refs[slot as usize].load(SeqCst) != 0 || aged(slot) < rest {
                        self.host.mirror(
                            slot,
                            self.handle(slot),
                            matches!(kind(&view), Kind::Buffer),
                        );
                    }
                    continue;
                }
            }
            {
                let mut map = self.shards[shard_of(key)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if aged(slot) < rest
                    || self.refs[slot as usize]
                        .compare_exchange(0, BUSY, AcqRel, Acquire)
                        .is_err()
                {
                    continue;
                }
                map.remove(&key);
                if let Some(p) = places() {
                    p.remove(key, slot);
                }
                self.keys[slot as usize].store(0, Release);
                if let Some(start) = crate::descriptor::placed_key_start(key) {
                    let mut by = self.placed_by_start[placed_shard(start)]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(slots) = by.get_mut(&start) {
                        slots.retain(|&s| s != slot);
                        if slots.is_empty() {
                            by.remove(&start);
                        }
                    }
                }
                unsafe { (self.handle(slot) as *mut [u32; 4]).write_volatile([0; 4]) };
            }
            self.host.mirror(slot, self.handle(slot), false);
            reset_tsharp_hints(slot);
            self.unclaim(slot);
            self.free
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(slot);
            self.free_len.fetch_add(1, Relaxed);
            STATS[FREED].fetch_add(1, Relaxed);
            freed += 1;
        }
        freed
    }

    fn is_crowded(&self) -> bool {
        self.next.load(Relaxed) > SLOTS / 2
            && self.free_len.load(Relaxed) < (SLOTS / 8) as usize
    }

    fn long(&self, rest: u32) -> u32 {
        if self.is_crowded() {
            rest.saturating_mul(LONG)
        } else {
            u32::MAX
        }
    }
}

/// Lock-free check for whether `Canon` is past half capacity with fewer than
/// `SLOTS / 8` recycled slots free so `victory-heap-sync` steps up background
/// reclamation before `next` can ever hit `SLOTS`.
pub(crate) fn crowded() -> bool {
    let at = READY.load(Acquire);
    if at == 0 {
        return false;
    }
    // SAFETY: `READY` stores `&'static Canon` with `Release` once initialized.
    unsafe { &*(at as *const Canon) }.is_crowded()
}

fn typed(view: &View) -> bool {
    matches!(
        crate::descriptor::host::view_elements(view),
        Some((0, false, _))
    )
}

fn range(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Constant(address, size) => Some((*address, u64::from(*size))),
        View::Shader(r, None) | View::Unordered(r, _, None) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        _ => crate::descriptor::host::buffer_range(view),
    }
}

fn covered(start: u64, len: u64) -> bool {
    const PAGE: u64 = 1 << 16;
    let len = len.max(1);
    if len <= 64 * PAGE {
        return crate::um::covers(start, len);
    }
    let last = start + len - 1;
    (0..=(last - start) / (16 * PAGE)).all(|step| crate::um::covers(start + step * 16 * PAGE, 1))
        && crate::um::covers(last, 1)
}

enum Kind {
    Buffer,
    Structure,
    Texture,
    Other,
}

fn kind(view: &View) -> Kind {
    const STRUCTURE: u32 =
        windows::Win32::Graphics::Direct3D12::D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE
            .0 as u32;
    let object = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    match view {
        View::Constant(..) => Kind::Buffer,
        View::Placed(_, resource, _) if resource[0] == 1 => Kind::Buffer,
        View::Placed(..) => Kind::Texture,
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => Kind::Structure,
        View::Shader(r, _) | View::Unordered(r, _, _) if object(r) => Kind::Buffer,
        View::Shader(..) | View::Unordered(..) => Kind::Texture,
        View::Sampler(_) | View::ConsoleSampler(_) => Kind::Other,
    }
}

pub(crate) fn describe(view: &View, i: u32, generation: u32) -> u32 {
    match kind(view) {
        Kind::Buffer => {
            let mut word = BUFFER;
            if let Some((start, bytes)) = range(view)
                && start != 0
                && bytes != 0
            {
                crate::um::lazy::want(start as usize, bytes as usize, crate::um::lazy::Who::Record);
                if !covered(start, bytes) {
                    word |= UNCOVERED;
                }
            }
            if typed(view) {
                word |= canon().slot(key_of(i, generation), view, true);
            }
            word
        }
        Kind::Structure => BUFFER,
        Kind::Texture => canon().slot(key_of(i, generation), view, false),
        Kind::Other => 0,
    }
}

pub(crate) fn viewed(words: &[u32; 4]) -> bool {
    words[0] == VIEW_TAG && (words[3] & BUFFER == 0 || words[3] & SLOT != 0)
}

fn made(c: &Canon, key: u64, words: &[u32; 4]) -> u32 {
    let buffer = words[3] & BUFFER != 0;
    match crate::descriptor::view_of(words[1], words[2]) {
        Some(view)
            if match kind(&view) {
                Kind::Texture => !buffer,
                Kind::Buffer => buffer && typed(&view),
                Kind::Structure | Kind::Other => false,
            } =>
        {
            c.slot(key, &view, buffer)
        }
        _ => 0,
    }
}

pub(crate) fn resolve(c: &Canon, words: &[u32; 4]) -> u32 {
    let key = key_of(words[1], words[2]);
    let named = words[3] & SLOT;
    if c.holds(named, key) {
        return named;
    }
    let found = places().map_or(0, |p| p.find(&c.keys, key));
    if found != 0 {
        return found;
    }
    STATS[STALE].fetch_add(1, Relaxed);
    made(c, key, words)
}

pub(crate) fn slot_at(handle: u64) -> Option<u32> {
    let c = canon();
    let words = read(handle);
    if !viewed(&words) {
        return None;
    }
    Some(resolve(c, &words)).filter(|&slot| slot != 0)
}

pub(crate) fn place(handle: u64) -> Option<(u64, u64)> {
    range(&crate::descriptor::view(handle)?)
}

pub(crate) fn reached(handle: u64) -> bool {
    place(handle).is_none_or(|(start, len)| start == 0 || len == 0 || covered(start, len))
}

pub(crate) fn told(heap: &Heap, index: u32, handle: u64) {
    if let Some(cell) = heap.named.get(index as usize) {
        let _tsharp = victory_shader::emit::records_tsharp()
            .then(|| TSHARP_SYNC.read().unwrap_or_else(|e| e.into_inner()));
        let (moved, stood) = told_at(canon(), cell, handle);
        if moved != 0 {
            STATS[MOVED].fetch_add(moved, Relaxed);
        }
        if stood != 0 {
            STATS[STOOD].fetch_add(stood, Relaxed);
        }
    }
}

fn told_at(c: &Canon, cell: &AtomicU32, handle: u64) -> (u64, u64) {
    let words = read(handle);
    let (_, moved, stood) = told_at_words(c, cell, &words);
    (moved, stood)
}

fn told_at_words(c: &Canon, cell: &AtomicU32, words: &[u32; 4]) -> (u32, u64, u64) {
    let viewed = viewed(words);
    let cur = cell.load(Relaxed);
    if !viewed && cur == 0 {
        return (0, 0, 0);
    }
    let mut slot = 0;
    if viewed {
        let key = key_of(words[1], words[2]);
        // Fast path: `cell` already holds a live refcount on `cur` (`refs[cur] >= 1`),
        // so `reclaim` cannot free or reuse `cur`; matching `keys[cur] == key` proves
        // `resolve(c, words) == cur` without Acquire/places/shard lookups.
        if cur != 0 && c.keys.get(cur as usize).is_some_and(|k| k.load(Relaxed) == key) {
            return (cur, 0, 0);
        }
        slot = resolve(c, words);
        if slot == cur {
            return (slot, 0, 0);
        }
        let mut tries = 0;
        while slot != 0 && !c.hold(slot, key) {
            tries += 1;
            slot = if tries < 4 { made(c, key, words) } else { 0 };
        }
    }
    let old = cell.swap(slot, AcqRel);
    if old != 0 {
        c.release(old);
    }
    let solo = slot != 0 && c.refs[slot as usize].load(Acquire) == 1;
    if solo {
        IN_TOLD_SOLO_SLOT.set(slot);
    }
    if slot != 0 && c.host.quick_key(slot) != key_of(words[1], words[2]) {
        c.host.mirror(slot, c.handle(slot), words[3] & BUFFER != 0);
    }
    let stood = u64::from(
        slot != 0
            && old != 0
            && slot != old
            && words[3] & BUFFER == 0
            && c.host.stand_in(slot, old),
    );
    if solo {
        IN_TOLD_SOLO_SLOT.set(0);
    }
    (slot, 1, stood)
}

pub(crate) fn forgotten(i: u32, generation: u32) {
    let c = canon();
    let key = key_of(i, generation);
    let slot = c.shards[shard_of(key)]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    if let Some(slot) = slot {
        c.host.mirror(slot, c.handle(slot), false);
    }
}

/// Rebuilds (`remake == true`) or unmakes (`remake == false`) every live
/// canonical descriptor slot mirroring one of `entries` or a placed texture
/// starting at `start`.
pub(crate) fn refresh_texture(entries: &[(u32, u32)], start: u64, remake: bool) {
    let at = READY.load(Acquire);
    if at == 0 {
        return;
    }
    // SAFETY: `READY` stores `&'static Canon` with `Release` once initialized.
    let c = unsafe { &*(at as *const Canon) };
    for &(i, generation) in entries {
        let key = key_of(i, generation);
        let slot = c.shards[shard_of(key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied();
        if let Some(slot) = slot {
            c.host.refresh_slot(slot, key, remake);
        }
    }
    if start != 0 {
        c.host.refresh_placed_at(start, remake);
        // Also cover tabled `View::Placed` slots skipped by `HostHeap::placed`
        // (`tabled_lately`): inline placed keys encode `PLACED` and `start`.
        let slots: Vec<u32> = {
            let by = c.placed_by_start[placed_shard(start)]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            by.get(&start).cloned().unwrap_or_default()
        };
        for slot in slots {
            let key = c.keys[slot as usize].load(Acquire);
            if crate::descriptor::is_placed_key_at(key, start) {
                c.host.refresh_slot(slot, key, remake);
            }
        }
    }
}

pub(crate) fn canon_ref_count(slot: u32) -> u32 {
    let at = READY.load(Acquire);
    if at == 0 {
        return 0;
    }
    // SAFETY: `READY` stores `&'static Canon` with `Release` once initialized.
    let c = unsafe { &*(at as *const Canon) };
    c.refs
        .get(slot as usize)
        .map_or(0, |r| r.load(SeqCst) & !BUSY)
}

fn process_runs(
    c: &Canon,
    start: u64,
    count: u32,
    cells: &[AtomicU32],
    copy: Option<usize>,
    runs: &[(u32, u32)],
    max_run: u32,
    target_job: u32,
) -> u64 {
    let told: u64 = runs.iter().map(|&(_, n)| u64::from(n)).sum();
    if told == 0 {
        return 0;
    }
    let records_base = victory_shader::emit::records();
    let slot_limit = victory_shader::emit::view_heap_limit();
    let carry_ranges = victory_shader::emit::records_carry_ranges();
    let vsharp = vsharp_encode_ctx();
    let tsharp = vsharp.is_some() && victory_shader::emit::records_tsharp();
    let null_tsharp = if tsharp {
        crate::descriptor::host::tsharp_null_desc()
    } else {
        [0; 8]
    };
    let tsharp_byte_delta = victory_shader::emit::TSHARP_DELTA as usize * 32;
    let mirror = vsharp.is_some().then(MirrorSnapshot::capture);
    let (split, jobs) = partition_runs(runs, count, max_run, target_job);
    const CHUNK: usize = 64;
    crate::jobs::each_view(true, jobs.len(), &|n| {
        let (mut moved, mut stood) = (0u64, 0u64);
        let mut buf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
        let mut tbuf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
        let buf_ptr = buf.as_mut_ptr().cast::<[u32; 8]>();
        let tbuf_ptr = tbuf.as_mut_ptr().cast::<[u32; 8]>();
        let (j_start, j_end) = jobs[n];
        for &(first, len) in &split[j_start..j_end] {
            let end = (first + len).min(count);
            if let Some(at) = copy {
                // Hold `TSHARP_SYNC` shared once per sub-run (<= max_run slots)
                // instead of bouncing the global RwLock cache line every 64 slots
                // across parallel workers while preserving all three UAF invariants.
                let _tsharp_guard =
                    tsharp.then(|| TSHARP_SYNC.read().unwrap_or_else(|e| e.into_inner()));
                let mut pos = first;
                while pos < end {
                    let batch = (end - pos).min(CHUNK as u32) as usize;
                    let off = pos as usize * 32;
                    let bytes = batch * 32;
                    // 1. Copy title slots into L1-resident stack buffer (single read of title RAM).
                    // SAFETY: title heap holds `count` 32-byte slots; `buf_ptr` holds `CHUNK`.
                    unsafe { copy_slots((start as usize) + off, buf_ptr as usize, bytes) };
                    // SAFETY: `copy_slots` just initialized `buf_ptr[..batch]`.
                    let slice = unsafe { std::slice::from_raw_parts_mut(buf_ptr, batch) };
                    // 2. Resolve, refcount & pre-validate card slots in L1 RAM
                    //    (zero WC ReBAR writes interleaved with atomics).
                    //    Changed `T#` slots (`m != 0`) record their inline hint
                    //    before reading `CanonTsharpSlot` and flush in step 3.
                    let mut tmask = 0u64;
                    for (k, slot_words) in slice.iter_mut().enumerate() {
                        let index = pos as usize + k;
                        let (resolved, changed) = if let Some(cell) = cells.get(index) {
                            if slot_words[0] != VIEW_TAG {
                                if cell.load(Relaxed) != 0 {
                                    let head = [
                                        slot_words[0],
                                        slot_words[1],
                                        slot_words[2],
                                        slot_words[3],
                                    ];
                                    let (_, m, s) = told_at_words(c, cell, &head);
                                    moved += m;
                                    stood += s;
                                    (0, m != 0)
                                } else {
                                    (0, false)
                                }
                            } else {
                                let head = [
                                    slot_words[0],
                                    slot_words[1],
                                    slot_words[2],
                                    slot_words[3],
                                ];
                                let (resolved, m, s) = told_at_words(c, cell, &head);
                                moved += m;
                                stood += s;
                                (resolved, m != 0)
                            }
                        } else {
                            (0, false)
                        };
                        encode_card_slot_with(
                            slot_words,
                            resolved,
                            records_base,
                            slot_limit,
                            carry_ranges,
                            vsharp,
                            mirror.as_ref(),
                        );
                        if tsharp && changed {
                            let cslot = slot_words[3];
                            if cslot != 0 {
                                record_tsharp_hint(cslot, index as u32);
                                mark_heap_copy_has_tex(index);
                            }
                            // SAFETY: `k < batch <= CHUNK`.
                            unsafe { tbuf_ptr.add(k).write(read_canon_desc(cslot, null_tsharp)) };
                            tmask |= 1u64 << k;
                        }
                    }
                    // 3. Flush encoded chunks to ReBAR VRAM in uninterrupted sequential WC bursts.
                    // SAFETY: `at + off` spans `bytes` inside `heap_copy` and does not overlap `buf_ptr`.
                    unsafe { copy_slots(buf_ptr as usize, at + off, bytes) };
                    if tmask != 0 {
                        let tdst = at + tsharp_byte_delta + off;
                        let mut m = tmask;
                        while m != 0 {
                            let k = m.trailing_zeros() as usize;
                            m &= m - 1;
                            // SAFETY: `tbuf_ptr[k]` was written when bit `k` was set in `tmask`,
                            // and `tdst + k * 32` is mapped in `HostHeap`'s `T#` mirror.
                            unsafe { write_slot_32(tdst + k * 32, &*tbuf_ptr.add(k)) };
                        }
                    }
                    pos += batch as u32;
                }
            } else {
                for index in first..end {
                    if let Some(cell) = cells.get(index as usize) {
                        let (m, s) = told_at(c, cell, start + u64::from(index) * 32);
                        moved += m;
                        stood += s;
                    }
                }
            }
        }
        if moved != 0 {
            STATS[MOVED].fetch_add(moved, Relaxed);
        }
        if stood != 0 {
            STATS[STOOD].fetch_add(stood, Relaxed);
        }
    });
    told
}

fn existing_heap_copy(start: u64, count: u32) -> Option<usize> {
    if !copy_wanted() {
        return None;
    }
    let bytes = count as usize * 32;
    let copy = HEAP_COPY.lock().unwrap_or_else(|e| e.into_inner());
    copy.as_ref()
        .filter(|hc| hc.start == start && hc.bytes == bytes)
        .map(|hc| hc.at)
}

/// Syncs only the dirty descriptor runs marked since the last round (plus any
/// full `RESYNC_HEAP_COPY` after a newly mirrored `um` chunk). Runs on the
/// submission critical path before waking the submitting lane.
pub(crate) fn round_dirty() {
    let c = canon();
    c.host.invalidate_reused(crate::frame::current());
    let mut all = 0u64;
    crate::descriptor::title_view_heaps(|heap| {
        let (start, count) = (heap.start, heap.count());
        let taken = crate::port_descriptors::take(start);
        let cells: &[AtomicU32] = &heap.named;
        let copy = taken
            .is_some()
            .then(|| heap_copy(c, start, count, cells))
            .flatten();
        let mut runs = taken.unwrap_or_default();
        if copy.is_some() && count != 0 && RESYNC_HEAP_COPY.swap(false, AcqRel) {
            runs.clear();
            runs.push((0, count));
        }
        let total: u32 = runs
            .iter()
            .fold(0u32, |acc, &(_, n)| acc.saturating_add(n));
        let target = (total / 6).clamp(512, 4096);
        all += process_runs(c, start, count, cells, copy, &runs, target, target);
        if victory_shader::emit::records_tsharp()
            && TSHARP_ANY_DIRTY.load(Acquire)
            && let Some(at) = copy.or_else(|| existing_heap_copy(start, count))
        {
            propagate_dirty_tsharps(at, count, cells);
        }
    });
    if all != 0 {
        STATS[TOLD].fetch_add(all, Relaxed);
    }
}

/// Background periodic `AUDIT` sweep and canonical slot reclamation, run after
/// waking the submitting lane so it never stalls `drop(heaps_synced)`.
pub(crate) fn audit_and_reclaim() {
    let c = canon();
    let crowded = c.is_crowded();
    let batch = if crowded { AUDIT_CROWDED } else { AUDIT };
    let mut all = 0u64;
    let mut sweep = 0u32;
    crate::descriptor::title_view_heaps(|heap| {
        let (start, count) = (heap.start, heap.count());
        if count == 0 {
            return;
        }
        let cells: &[AtomicU32] = &heap.named;
        let copy = existing_heap_copy(start, count);
        let first = heap.audited.load(Relaxed) % count;
        let len = batch.min(count - first);
        heap.audited.store((first + len) % count, Relaxed);
        sweep += count.div_ceil(batch) + 1;
        all += process_runs(c, start, count, cells, copy, &[(first, len)], 512, 1024);
    });
    if all != 0 {
        STATS[TOLD].fetch_add(all, Relaxed);
    }
    if sweep != 0 {
        let rest = (2 * sweep + 2).min(256);
        REST.store(rest, Relaxed);
        STEP.fetch_add(1, Relaxed);
        c.reclaim(batch, rest, c.long(rest));
    }
}

/// Appends the parts of `[first, first + len)` that do not overlap the sorted,
/// disjoint dirty runs already in `runs`, so parallel workers in `round()`
/// never race on the same slot index.
#[cfg(test)]
fn push_non_overlapping(runs: &mut Vec<(u32, u32)>, first: u32, len: u32) {
    let end = first.saturating_add(len);
    if first >= end {
        return;
    }
    let mut cur = first;
    let orig = runs.len();
    for i in 0..orig {
        let (r_start, r_len) = runs[i];
        let r_end = r_start.saturating_add(r_len);
        if r_end <= cur {
            continue;
        }
        if r_start >= end {
            break;
        }
        if cur < r_start {
            runs.push((cur, r_start - cur));
        }
        cur = r_end;
        if cur >= end {
            return;
        }
    }
    if cur < end {
        runs.push((cur, end - cur));
    }
}

/// Splits long runs (such as the 8,192-slot periodic audit) into sub-runs of at
/// most `max_run` slots and packs them into worker jobs of roughly `target_job`
/// slots so small dirty rounds run inline on 1 thread while audit rounds fan out
/// across CPU cores.
fn partition_runs(
    runs: &[(u32, u32)],
    count: u32,
    max_run: u32,
    target_job: u32,
) -> (Vec<(u32, u32)>, Vec<(usize, usize)>) {
    let mut split = Vec::with_capacity(runs.len() + 16);
    for &(first, len) in runs {
        let end = first.saturating_add(len).min(count);
        let mut pos = first;
        while pos < end {
            let step = (end - pos).min(max_run);
            split.push((pos, step));
            pos += step;
        }
    }
    let mut jobs = Vec::new();
    let mut i = 0;
    while i < split.len() {
        let start = i;
        let mut slots = 0u32;
        while i < split.len() && (i == start || slots + split[i].1 <= target_job) {
            slots = slots.saturating_add(split[i].1);
            i += 1;
        }
        jobs.push((start, i));
    }
    (split, jobs)
}

/// Stack snapshot of immutable `MIRROR_CHUNK_VA`/`BYTES` entries captured once
/// per descriptor batch so inner loops avoid per-slot atomic `Acquire` loads.
struct MirrorSnapshot {
    va: [u64; victory_shader::emit::RECORDS_CHUNKS as usize],
    bytes: [u64; victory_shader::emit::RECORDS_CHUNKS as usize],
}

impl MirrorSnapshot {
    fn capture() -> Self {
        let mut va = [0u64; victory_shader::emit::RECORDS_CHUNKS as usize];
        let mut bytes = [0u64; victory_shader::emit::RECORDS_CHUNKS as usize];
        for i in 0..va.len() {
            let v = MIRROR_CHUNK_VA[i].load(Acquire);
            if v != 0 {
                va[i] = v;
                bytes[i] = MIRROR_CHUNK_BYTES[i].load(Relaxed);
            }
        }
        Self { va, bytes }
    }

    #[inline]
    fn get(&self, chunk: usize) -> (u64, u64) {
        let v = self.va[chunk];
        if v != 0 {
            return (v, self.bytes[chunk]);
        }
        let v = MIRROR_CHUNK_VA[chunk].load(Acquire);
        if v != 0 {
            (v, MIRROR_CHUNK_BYTES[chunk].load(Relaxed))
        } else {
            (0, 0)
        }
    }
}

/// Encodes a 32-byte title record slot in-place for GPU consumption when
/// `copy_wanted()` is active:
/// - `words[0..3]` stay untouched (`VIEW_TAG`, `first`, `second`) so
///   `record_range` (`view_address`, `slot_word`, RT TLAS) works unchanged.
/// - `words[3]` holds the pre-validated, pre-clamped live canonical view slot
///   (`0` if invalid or not a texture/typed-buffer view), allowing shaders to
///   resolve `record_slot` in ONE `s_buffer_load_dword` with zero SALU.
/// - When `vsharp` is `Some((chunks, dw1_hi, dw3))` (`records_vsharp()`),
///   `words[4..8]` hold the actual 16-byte GFX11 raw buffer hardware `V#`
///   `[va_lo, va_hi | dw1_hi, len, dw3]` (or `[0, 0, 0, 0]` null `V#` when
///   invalid / `len == 0` / chunk not mirrored yet), letting shaders index
///   `HostHeap[locator >> 5]` directly with zero `record_carried` indirection
///   and zero software bounds checks.
/// - Otherwise, `words[4..7]` (when `carry_ranges` is true) hold the
///   pre-validated `[base, len, records_base + chunk]` (`[0, 0, records_base]`
///   if invalid).
#[inline]
pub(crate) fn encode_card_slot(
    words: &mut [u32; 8],
    resolved: u32,
    records_base: u32,
    slot_limit: u32,
    carry_ranges: bool,
    vsharp: Option<(u32, u32)>,
) {
    encode_card_slot_with(
        words,
        resolved,
        records_base,
        slot_limit,
        carry_ranges,
        vsharp,
        None,
    );
}

#[inline]
fn encode_card_slot_with(
    words: &mut [u32; 8],
    resolved: u32,
    records_base: u32,
    slot_limit: u32,
    carry_ranges: bool,
    vsharp: Option<(u32, u32)>,
    mirror: Option<&MirrorSnapshot>,
) {
    use victory_shader::emit::{RECORD_RANGE_MARK, RECORDS_CHUNKS};
    let head_ok = words[0] == VIEW_TAG;
    let is_viewed = head_ok && (words[3] & BUFFER == 0 || words[3] & SLOT != 0);
    let slot = if is_viewed {
        let s = resolved & SLOT;
        if slot_limit != 0 { s.min(slot_limit) } else { s }
    } else {
        0
    };
    words[3] = slot;
    if carry_ranges {
        let check_mask = !(RECORDS_CHUNKS - 1);
        let range_ok = head_ok
            && ((words[6] ^ words[1]) & check_mask) == 0
            && (words[7] ^ words[2]) == RECORD_RANGE_MARK;
        if let Some((dw1_hi, dw3)) = vsharp {
            if range_ok {
                let base = words[4];
                let len = words[5];
                let chunk = (words[6] & (RECORDS_CHUNKS - 1)) as usize;
                let (chunk_va, chunk_bytes) = if let Some(m) = mirror {
                    m.get(chunk)
                } else {
                    let v = MIRROR_CHUNK_VA[chunk].load(Acquire);
                    if v != 0 {
                        (v, MIRROR_CHUNK_BYTES[chunk].load(Relaxed))
                    } else {
                        (0, 0)
                    }
                };
                if len != 0 && chunk_va != 0 && u64::from(base) < chunk_bytes {
                    let va = chunk_va + u64::from(base);
                    let max_len = (chunk_bytes - u64::from(base)).min(u64::from(u32::MAX)) as u32;
                    words[4] = va as u32;
                    words[5] = ((va >> 32) as u32 & 0xFFFF) | dw1_hi;
                    words[6] = len.min(max_len);
                    words[7] = dw3;
                } else {
                    if len != 0 && chunk_va == 0 {
                        MISSING_CHUNKS.fetch_or(1u64 << chunk, Release);
                    }
                    words[4] = 0;
                    words[5] = 0;
                    words[6] = 0;
                    words[7] = 0;
                }
            } else {
                words[4] = 0;
                words[5] = 0;
                words[6] = 0;
                words[7] = 0;
            }
        } else if range_ok {
            words[6] = records_base + (words[6] & (RECORDS_CHUNKS - 1));
        } else {
            words[4] = 0;
            words[5] = 0;
            words[6] = records_base;
        }
    }
}

/// Encodes one standalone card slot (e.g. an uncovered buffer copied by `beside`)
/// when `copy_wanted()` is active.
#[inline]
pub(crate) fn encode_slot(words: &mut [u32; 8], resolved: u32) {
    if copy_wanted() {
        encode_card_slot(
            words,
            resolved,
            victory_shader::emit::records(),
            victory_shader::emit::view_heap_limit(),
            victory_shader::emit::records_carry_ranges(),
            vsharp_encode_ctx(),
        );
    }
}

/// Copies `bytes` of view records (32-byte slots) from `from` to `to`, resolving
/// and pre-validating every slot into the card layout via an L1-resident chunk
/// buffer before blasting to `to` (preserving ReBAR write-combining).
///
/// Retains every canonical `T#` backing `ID3D12Resource` on `list` and touches
/// each resolved canonical slot so `Canon::reclaim` and `HostHeap::keep` cannot
/// retire a resource whose raw `T#` was snapshotted into the aside ring.
///
/// # Safety
/// Both ranges are `bytes` long, a multiple of 32, and do not overlap.
pub(crate) unsafe fn copy_resolved_slots(
    list: &crate::host::HostList,
    from: usize,
    to: usize,
    bytes: usize,
) {
    use windows::core::Interface;
    const CHUNK: usize = 64;
    let c = canon();
    let prevalidate = copy_wanted();
    let records_base = victory_shader::emit::records();
    let slot_limit = victory_shader::emit::view_heap_limit();
    let carry_ranges = victory_shader::emit::records_carry_ranges();
    let vsharp = vsharp_encode_ctx();
    let tsharp = prevalidate
        && vsharp.is_some()
        && victory_shader::emit::records_tsharp()
        && in_vsharp_region(to);
    let null_tsharp = if tsharp {
        crate::descriptor::host::tsharp_null_desc()
    } else {
        [0; 8]
    };
    let tsharp_byte_delta = victory_shader::emit::TSHARP_DELTA as usize * 32;
    let total = bytes / 32;
    let mirror = (prevalidate && vsharp.is_some() && total > 8).then(MirrorSnapshot::capture);
    let mut buf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
    let mut tbuf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
    let buf_ptr = buf.as_mut_ptr().cast::<[u32; 8]>();
    let tbuf_ptr = tbuf.as_mut_ptr().cast::<[u32; 8]>();
    let mut last_kept = 0usize;
    let mut pos = 0usize;
    while pos < total {
        let batch = (total - pos).min(CHUNK);
        let off = pos * 32;
        let chunk_bytes = batch * 32;
        // SAFETY: caller's bounds; `buf_ptr` holds `CHUNK` 32-byte slots.
        unsafe { copy_slots(from + off, buf_ptr as usize, chunk_bytes) };
        // SAFETY: `copy_slots` just initialized `buf_ptr[..batch]`.
        let slice = unsafe { std::slice::from_raw_parts_mut(buf_ptr, batch) };
        for (k, slot_words) in slice.iter_mut().enumerate() {
            let head = [slot_words[0], slot_words[1], slot_words[2], slot_words[3]];
            let is_pure_buf =
                head[0] == VIEW_TAG && (head[3] & BUFFER != 0) && (head[3] & SLOT == 0);
            let resolved = if !is_pure_buf && viewed(&head) {
                resolve(c, &head)
            } else {
                0
            };
            if resolved != 0 {
                c.touch(resolved);
            }
            if tsharp
                && resolved != 0
                && c.host.quick_key(resolved) != key_of(head[1], head[2])
            {
                c.host.mirror(resolved, c.handle(resolved), true);
            }
            if prevalidate {
                encode_card_slot_with(
                    slot_words,
                    resolved,
                    records_base,
                    slot_limit,
                    carry_ranges,
                    vsharp,
                    mirror.as_ref(),
                );
            } else if resolved != 0 {
                slot_words[3] = (slot_words[3] & !SLOT) | (resolved & SLOT);
            }
            if tsharp {
                let cslot = if is_pure_buf { 0 } else { slot_words[3] };
                let tdesc = if cslot != 0 {
                    let (desc, kept, tlas) = c.host.read_tsharp_and_kept(cslot, null_tsharp);
                    if let Some(res) = kept {
                        let raw = res.as_raw() as usize;
                        if raw != last_kept {
                            list.keep(&res);
                            last_kept = raw;
                        }
                    }
                    if let Some(tlas) = tlas {
                        list.hold(Box::new(tlas));
                    }
                    desc
                } else {
                    null_tsharp
                };
                // SAFETY: `k < batch <= CHUNK`.
                unsafe { tbuf_ptr.add(k).write(tdesc) };
            }
        }
        // SAFETY: caller's bounds; `buf_ptr` does not overlap `to`.
        unsafe { copy_slots(buf_ptr as usize, to + off, chunk_bytes) };
        if tsharp {
            let tdst = to + tsharp_byte_delta + off;
            // SAFETY: every `0..batch` entry of `tbuf_ptr` was written above.
            unsafe { copy_slots(tbuf_ptr as usize, tdst, chunk_bytes) };
        }
        pos += batch;
    }
}

/// Snapshots only the sorted, deduplicated slot indices in `slots` (`k < n`)
/// from `from` to `to`, hoisting context setup once per table and batching
/// contiguous runs into single AVX write-combining bursts.
///
/// Retains every canonical `T#` backing `ID3D12Resource` on `list` and touches
/// each resolved canonical slot so snapshots in the UAV ring never outlive
/// their backing resources.
///
/// # Safety
/// Both `from` and `to` span `n * 32` valid bytes and do not overlap.
pub(crate) unsafe fn copy_resolved_sparse_slots(
    list: &crate::host::HostList,
    from: usize,
    to: usize,
    n: u32,
    slots: &[(u32, usize)],
) {
    use windows::core::Interface;
    const CHUNK: usize = 64;
    let c = canon();
    let prevalidate = copy_wanted();
    let records_base = victory_shader::emit::records();
    let slot_limit = victory_shader::emit::view_heap_limit();
    let carry_ranges = victory_shader::emit::records_carry_ranges();
    let vsharp = vsharp_encode_ctx();
    let tsharp = prevalidate
        && vsharp.is_some()
        && victory_shader::emit::records_tsharp()
        && in_vsharp_region(to);
    let null_tsharp = if tsharp {
        crate::descriptor::host::tsharp_null_desc()
    } else {
        [0; 8]
    };
    let tsharp_byte_delta = victory_shader::emit::TSHARP_DELTA as usize * 32;
    let mirror =
        (prevalidate && vsharp.is_some() && slots.len() > 8).then(MirrorSnapshot::capture);
    let mut buf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
    let mut tbuf = std::mem::MaybeUninit::<[[u32; 8]; CHUNK]>::uninit();
    let buf_ptr = buf.as_mut_ptr().cast::<[u32; 8]>();
    let tbuf_ptr = tbuf.as_mut_ptr().cast::<[u32; 8]>();
    let mut last_kept = 0usize;
    let mut i = 0usize;
    while i < slots.len() {
        let first = slots[i].0;
        if first >= n {
            break;
        }
        let mut run = 1usize;
        while i + run < slots.len()
            && run < CHUNK
            && slots[i + run].0 == first + run as u32
            && slots[i + run].0 < n
        {
            run += 1;
        }
        let off = first as usize * 32;
        let chunk_bytes = run * 32;
        // SAFETY: `first + run <= n`, both ranges hold `n * 32` bytes and do not overlap.
        unsafe { copy_slots(from + off, buf_ptr as usize, chunk_bytes) };
        // SAFETY: `copy_slots` just initialized `buf_ptr[..run]`.
        let slice = unsafe { std::slice::from_raw_parts_mut(buf_ptr, run) };
        for (k, slot_words) in slice.iter_mut().enumerate() {
            let head = [slot_words[0], slot_words[1], slot_words[2], slot_words[3]];
            let is_pure_buf =
                head[0] == VIEW_TAG && (head[3] & BUFFER != 0) && (head[3] & SLOT == 0);
            let resolved = if !is_pure_buf && viewed(&head) {
                resolve(c, &head)
            } else {
                0
            };
            if resolved != 0 {
                c.touch(resolved);
            }
            if tsharp
                && resolved != 0
                && c.host.quick_key(resolved) != key_of(head[1], head[2])
            {
                c.host.mirror(resolved, c.handle(resolved), true);
            }
            if prevalidate {
                encode_card_slot_with(
                    slot_words,
                    resolved,
                    records_base,
                    slot_limit,
                    carry_ranges,
                    vsharp,
                    mirror.as_ref(),
                );
            } else if resolved != 0 {
                slot_words[3] = (slot_words[3] & !SLOT) | (resolved & SLOT);
            }
            if tsharp {
                let cslot = if is_pure_buf { 0 } else { slot_words[3] };
                let tdesc = if cslot != 0 {
                    let (desc, kept, tlas) = c.host.read_tsharp_and_kept(cslot, null_tsharp);
                    if let Some(res) = kept {
                        let raw = res.as_raw() as usize;
                        if raw != last_kept {
                            list.keep(&res);
                            last_kept = raw;
                        }
                    }
                    if let Some(tlas) = tlas {
                        list.hold(Box::new(tlas));
                    }
                    desc
                } else {
                    null_tsharp
                };
                // SAFETY: `k < run <= CHUNK`.
                unsafe { tbuf_ptr.add(k).write(tdesc) };
            }
        }
        // SAFETY: `first + run <= n`; `buf_ptr` does not overlap `to`.
        unsafe { copy_slots(buf_ptr as usize, to + off, chunk_bytes) };
        if tsharp {
            let tdst = to + tsharp_byte_delta + off;
            // SAFETY: every `0..run` entry of `tbuf_ptr` was written above.
            unsafe { copy_slots(tbuf_ptr as usize, tdst, chunk_bytes) };
        }
        i += run;
    }
}

/// Copies `bytes` of view records (32-byte slots) from `from` to `to`, a
/// slot in one 32-byte load and one 32-byte store: a record the title or
/// the host stores whole is never taken as the head of one record beside
/// what another carried in words 4 to 7. As fast as one copy of the run
/// (262,144 slots in 0.135 ms against 0.141, RAM to RAM, on the Ryzen 7
/// 7800X3D; `docs/RESEARCH-SHADERS-RDNA2-RDNA3.md`, section 4).
///
/// # Safety
/// Both ranges are `bytes` long, a multiple of 32, and do not overlap.
pub(crate) unsafe fn copy_slots(from: usize, to: usize, bytes: usize) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};
    for at in (0..bytes).step_by(32) {
        // SAFETY: the caller's; AVX is part of the build's target.
        unsafe {
            let slot = _mm256_loadu_si256((from + at) as *const __m256i);
            _mm256_storeu_si256((to + at) as *mut __m256i, slot);
        }
    }
}

/// The card reads the records of the title's view heap whose slots are
/// marked (`crate::port_descriptors`) in a copy of ours on the card, brought
/// up to date in each round with the slots marked and audited, instead of in
/// title memory, which stays in RAM while the title writes it (every view a
/// shader takes starts with that read). It saved 12 % of the time of the
/// title's dispatches behind a waiting barrier in one diagnostics run
/// (`docs/ARCHITECTURE-PERF.md`, section 9). On unless
/// `VICTORY_RECORDS_COPY=0`.
pub(crate) fn copy_wanted() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        let on = std::env::var_os("VICTORY_RECORDS_COPY").is_none_or(|v| v != "0");
        if on {
            tracing::info!("records: the card reads the view heap's records in a copy on the card");
        } else {
            tracing::info!(
                "records: VICTORY_RECORDS_COPY=0, the card reads the view heap's records in title memory"
            );
        }
        on
    });
    *ON
}

/// The copy of the marked view heap on the card ([`copy_wanted`]).
struct HeapCopy {
    at: usize,
    room: usize,
    start: u64,
    bytes: usize,
}

static HEAP_COPY: Mutex<Option<HeapCopy>> = Mutex::new(None);

/// The title's view heap the copy holds, for [`in_copy`] and [`remap_locator`]:
/// its start and its bytes (0: none), plus the copy's first 32-bit locator.
static COPY_OF: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];
static COPY_TO: AtomicU32 = AtomicU32::new(0);

/// Ensures the card copy of the adopted title view heap exists before the
/// first draw encodes a table or heap locator into shader root constants.
pub(crate) fn ensure_heap_copy() {
    if COPY_OF[1].load(Acquire) != 0 || !copy_wanted() {
        return;
    }
    let c = canon();
    crate::descriptor::title_view_heaps(|heap| {
        if crate::port_descriptors::is_adopted(heap.start) {
            let _ = heap_copy(c, heap.start, heap.count(), &heap.named);
        }
    });
}

/// Whether the card reads the records of `[at, at + len)` in the copy on the
/// card and not in title memory.
pub(crate) fn in_copy(at: u64, len: u64) -> bool {
    let bytes = COPY_OF[1].load(Acquire);
    if bytes == 0 {
        return false;
    }
    let start = COPY_OF[0].load(Relaxed);
    at >= start && at.saturating_add(len) <= start.saturating_add(bytes)
}

/// Remaps a title view-heap address into its `heap_copy` 32-bit locator on
/// the CPU so shaders can load descriptors directly with zero per-descriptor
/// remap SALU; returns `null_locator()` when `records_vsharp()` is active and
/// `at` is outside `heap_copy`, or `direct` unchanged otherwise.
#[inline]
pub(crate) fn remap_locator(at: u64, direct: u32) -> u32 {
    let bytes = COPY_OF[1].load(Acquire);
    if bytes != 0 {
        let start = COPY_OF[0].load(Relaxed);
        if at >= start && at < start.saturating_add(bytes) {
            return COPY_TO.load(Relaxed).wrapping_add((at - start) as u32);
        }
    }
    if victory_shader::emit::records_vsharp() {
        null_locator()
    } else {
        direct
    }
}

/// Where the copy of the heap at `start` of `count` records is: made, filled
/// whole and told to the shaders ([`victory_shader::emit::RECORDS_COPY_ROW`])
/// the first time. `None` if no copy is kept.
fn heap_copy(c: &Canon, start: u64, count: u32, cells: &[AtomicU32]) -> Option<usize> {
    if !copy_wanted() {
        return None;
    }
    let bytes = count as usize * 32;
    let mut copy = HEAP_COPY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hc) = copy.as_ref()
        && hc.start == start
        && hc.bytes == bytes
    {
        return Some(hc.at);
    }
    let row = table()?;
    // Records are found by 32-bit locators: title addresses less the space
    // below them.
    let locator = |at: u64| {
        at.checked_sub(u64::from(victory_shader::emit::RECORDS_SPACE))
            .and_then(|l| u32::try_from(l).ok())
    };
    let (from, size) = (locator(start)?, u32::try_from(bytes).ok()?);
    locator(start + bytes as u64)?;
    let (at, room, to, fallback, card) = if victory_shader::emit::records_vsharp() {
        let max_slots = victory_shader::emit::VSHARP_HEAP_SLOTS;
        if count > max_slots {
            tracing::error!(
                count,
                max_slots,
                "records: title view heap exceeds HostHeap V# region; cannot map heap_copy"
            );
            return None;
        }
        let base_slot = victory_shader::emit::VSHARP_HEAP_BASE;
        let at = c.host.slot_cpu_ptr(base_slot);
        let room = max_slots as usize * 32;
        let tsharp = victory_shader::emit::records_tsharp();
        if let Some(prev) = copy.as_ref()
            && prev.bytes > bytes
        {
            // Zero any shrunk tail so stale slots cannot survive.
            unsafe { std::ptr::write_bytes((at + bytes) as *mut u8, 0, prev.bytes - bytes) };
            if tsharp {
                let tdelta = victory_shader::emit::TSHARP_DELTA as usize * 32;
                unsafe { fill_tsharp_null(at + tdelta + bytes, prev.bytes - bytes) };
            }
        }
        (
            at,
            room,
            base_slot * 32,
            victory_shader::emit::VSHARP_NULL * 32,
            true,
        )
    } else {
        // A copy that is too small for another heap is not given back (a heap
        // goes rarely, and a list in flight may still read it).
        let (at, room) = match copy.take() {
            Some(c) if c.room >= bytes => (c.at, c.room),
            _ => match crate::um::own_records_reach(bytes) {
                Some(at) => (at, bytes),
                None => {
                    tracing::warn!(
                        mb = bytes >> 20,
                        "records: no room on the card for a copy of the view heap; records are read in title memory"
                    );
                    return None;
                }
            },
        };
        let to = locator(at as u64)?;
        crate::um::mirror_at(at as u64, bytes as u64)?;
        (at, room, to, 0, crate::um::dedicated_vram(at, bytes))
    };
    // Initial fill: resolve, refcount & pre-validate every slot in L1 64-slot
    // chunks so `heap_copy` holds exact card-encoded records from draw 0.
    let records_base = victory_shader::emit::records();
    let slot_limit = victory_shader::emit::view_heap_limit();
    let carry_ranges = victory_shader::emit::records_carry_ranges();
    let vsharp = vsharp_encode_ctx();
    let tsharp = vsharp.is_some() && victory_shader::emit::records_tsharp();
    let null_tsharp = if tsharp {
        crate::descriptor::host::tsharp_null_desc()
    } else {
        [0; 8]
    };
    let tsharp_byte_delta = victory_shader::emit::TSHARP_DELTA as usize * 32;
    let mirror = vsharp.is_some().then(MirrorSnapshot::capture);
    if tsharp {
        for w in &HEAP_COPY_HAS_TEX {
            w.store(0, Relaxed);
        }
    }
    const CHUNK: usize = 64;
    let mut buf = [[0u32; 8]; CHUNK];
    let mut tbuf = [[0u32; 8]; CHUNK];
    let mut pos = 0u32;
    while pos < count {
        let batch = (count - pos).min(CHUNK as u32) as usize;
        let off = pos as usize * 32;
        let chunk_bytes = batch * 32;
        let _tsharp_guard =
            tsharp.then(|| TSHARP_SYNC.read().unwrap_or_else(|e| e.into_inner()));
        // SAFETY: title heap and `heap_copy` both hold `count` 32-byte records.
        unsafe { copy_slots(start as usize + off, buf.as_mut_ptr() as usize, chunk_bytes) };
        for k in 0..batch {
            let index = pos as usize + k;
            let resolved = if buf[k][0] == VIEW_TAG
                && let Some(cell) = cells.get(index)
            {
                let head = [buf[k][0], buf[k][1], buf[k][2], buf[k][3]];
                if viewed(&head) {
                    told_at_words(c, cell, &head).0
                } else {
                    0
                }
            } else {
                0
            };
            encode_card_slot_with(
                &mut buf[k],
                resolved,
                records_base,
                slot_limit,
                carry_ranges,
                vsharp,
                mirror.as_ref(),
            );
            if tsharp {
                let cslot = buf[k][3];
                if cslot != 0 {
                    record_tsharp_hint(cslot, index as u32);
                    mark_heap_copy_has_tex(index);
                }
                tbuf[k] = read_canon_desc(cslot, null_tsharp);
            }
        }
        unsafe { copy_slots(buf.as_ptr() as usize, at + off, chunk_bytes) };
        if tsharp {
            unsafe { copy_slots(tbuf.as_ptr() as usize, at + tsharp_byte_delta + off, chunk_bytes) };
        }
        pos += batch as u32;
    }
    let words = [from, size, to, fallback];
    // SAFETY: the table's row past its entries and shapes.
    unsafe { ((row.data + ROWS * ROW) as *mut [u32; 4]).write_volatile(words) };
    tracing::info!(
        heap = format_args!("{start:#x}"),
        copy = format_args!("{at:#x}"),
        mb = bytes >> 20,
        card,
        vsharp = victory_shader::emit::records_vsharp(),
        tsharp,
        "records: the card reads the view heap's records in a copy on the card"
    );
    *copy = Some(HeapCopy {
        at,
        room,
        start,
        bytes,
    });
    COPY_OF[1].store(0, Release);
    COPY_OF[0].store(start, Relaxed);
    COPY_TO.store(to, Relaxed);
    COPY_OF[1].store(bytes as u64, Release);
    Some(at)
}

/// The marked heap at `start` went: its records are read in title memory
/// again.
pub(crate) fn heap_gone(start: u64) {
    let mut copy = HEAP_COPY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = copy.as_mut()
        && c.start == start
        && let Some(row) = table()
    {
        // SAFETY: the table's row past its entries and shapes.
        unsafe { ((row.data + ROWS * ROW) as *mut [u32; 4]).write_volatile([0, 0, 0, null_locator()]) };
        c.start = 0;
        COPY_OF[1].store(0, Release);
    }
}

struct Side {
    at: usize,
    next: AtomicUsize,
}

fn side() -> Option<&'static Side> {
    static SIDE_SPACE: OnceLock<Option<Side>> = OnceLock::new();
    SIDE_SPACE
        .get_or_init(|| {
            let at = crate::um::own(SIDE, false);
            if let Some(at) = at {
                let _ = crate::um::mirror_at(at as u64, SIDE as u64);
                tracing::info!(at = format_args!("{at:#x}"), mb = SIDE >> 20, "records: memory of ours among the title's, for what it keeps outside the card's reach");
            } else {
                tracing::warn!("records: no memory of ours among the title's; what it keeps outside the card's reach reads nothing");
            }
            at.map(|at| Side { at, next: AtomicUsize::new(0) })
        })
        .as_ref()
}

pub(crate) fn aside(bytes: usize) -> Option<usize> {
    let side = side()?;
    let bytes = bytes.next_multiple_of(32);
    if bytes > SIDE / 4 {
        return None;
    }
    loop {
        let at = side.next.load(Relaxed);
        let (from, to) = if at + bytes > SIDE {
            (0, bytes)
        } else {
            (at, at + bytes)
        };
        if side.next.compare_exchange(at, to, AcqRel, Relaxed).is_ok() {
            return Some(side.at + from);
        }
    }
}

const VSHARP_RING_SEGS: usize = 8;

#[derive(Clone, Copy)]
struct VsharpRingSeg {
    open_lap: u64,
    ever_used: bool,
    unsubmitted: u32,
    last_fence: u64,
    clearing: bool,
}

impl VsharpRingSeg {
    const EMPTY: Self = Self {
        open_lap: 0,
        ever_used: false,
        unsubmitted: 0,
        last_fence: 0,
        clearing: false,
    };
}

struct VsharpRingState {
    cursor: u32,
    lap: u64,
    segs: [VsharpRingSeg; VSHARP_RING_SEGS],
}

/// Fence-protected 8-segment ring allocator for `HostHeap`'s direct `V#`/`T#`
/// snapshot rings (`VSHARP_UAV` and `VSHARP_ASIDE`).
///
/// Guarantees:
/// - Never overwrites a segment still referenced by an unsubmitted command list
///   (returns `None` instead of blocking to stay deadlock-free across recording
///   threads).
/// - Waits on `Host::fence` before reusing any segment whose submitted work has
///   not yet completed on the GPU.
/// - Zeroes `V#` words and fills `+TSHARP_DELTA` with `tsharp_null_desc()` once
///   per wrapped segment so sparse snapshots (`copy_resolved_sparse_slots`) can
///   never expose stale wrapped descriptors.
struct VsharpRing {
    base: u32,
    cap: u32,
    state: Mutex<VsharpRingState>,
    cv: Condvar,
}

impl VsharpRing {
    const fn new(base: u32, cap: u32) -> Self {
        Self {
            base,
            cap,
            state: Mutex::new(VsharpRingState {
                cursor: 0,
                lap: 1,
                segs: [VsharpRingSeg::EMPTY; VSHARP_RING_SEGS],
            }),
            cv: Condvar::new(),
        }
    }

    fn alloc_with<FC, FW, FClr, FNote>(
        &self,
        slots: u32,
        completed: FC,
        wait: FW,
        clear_seg: FClr,
        mut note_list: FNote,
    ) -> Option<u32>
    where
        FC: Fn() -> u64,
        FW: Fn(u64) -> bool,
        FClr: Fn(u32, u32),
        FNote: FnMut(u8) -> u8,
    {
        if slots == 0 || slots > self.cap / 4 {
            return None;
        }
        let seg_slots = self.cap / VSHARP_RING_SEGS as u32;
        debug_assert!(seg_slots != 0 && self.cap.is_multiple_of(VSHARP_RING_SEGS as u32));
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let (target_lap, from, to) = if st.cursor + slots <= self.cap {
                (st.lap, st.cursor, st.cursor + slots)
            } else {
                (st.lap + 1, 0, slots)
            };
            let s_first = (from / seg_slots) as usize;
            let s_last = ((to - 1) / seg_slots) as usize;

            if (s_first..=s_last).any(|s| st.segs[s].open_lap < target_lap && st.segs[s].clearing) {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if (s_first..=s_last)
                .any(|s| st.segs[s].open_lap < target_lap && st.segs[s].unsubmitted > 0)
            {
                return None;
            }
            if let Some(s) = (s_first..=s_last).find(|&s| {
                st.segs[s].open_lap < target_lap
                    && (st.segs[s].last_fence > 0 || st.segs[s].ever_used)
            }) {
                let fence_seen = st.segs[s].last_fence;
                let need_clear = st.segs[s].ever_used;
                st.segs[s].clearing = true;
                drop(st);

                let ok = if fence_seen > 0 && completed() < fence_seen {
                    wait(fence_seen)
                } else {
                    true
                };
                if ok && need_clear {
                    clear_seg(self.base + s as u32 * seg_slots, seg_slots);
                }

                st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.segs[s].clearing = false;
                if ok {
                    if st.segs[s].last_fence == fence_seen {
                        st.segs[s].last_fence = 0;
                    }
                    st.segs[s].ever_used = false;
                }
                self.cv.notify_all();
                if !ok {
                    return None;
                }
                continue;
            }

            st.lap = target_lap;
            st.cursor = to;
            let mut seg_mask = 0u8;
            for s in s_first..=s_last {
                st.segs[s].open_lap = target_lap;
                st.segs[s].ever_used = true;
                seg_mask |= 1u8 << s;
            }
            let mut newly_unsub = note_list(seg_mask);
            while newly_unsub != 0 {
                let s = newly_unsub.trailing_zeros() as usize;
                newly_unsub &= newly_unsub - 1;
                st.segs[s].unsubmitted += 1;
            }
            return Some(self.base + from);
        }
    }

    fn mark_submitted(&self, all_mask: u8, unsub_mask: u8, fence: u64) {
        if (all_mask | unsub_mask) == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut m = all_mask;
        while m != 0 {
            let s = m.trailing_zeros() as usize;
            m &= m - 1;
            st.segs[s].last_fence = st.segs[s].last_fence.max(fence);
        }
        let mut u = unsub_mask;
        while u != 0 {
            let s = u.trailing_zeros() as usize;
            u &= u - 1;
            st.segs[s].unsubmitted = st.segs[s].unsubmitted.saturating_sub(1);
        }
    }

    fn release_unsubmitted(&self, unsub_mask: u8) {
        if unsub_mask == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut u = unsub_mask;
        while u != 0 {
            let s = u.trailing_zeros() as usize;
            u &= u - 1;
            st.segs[s].unsubmitted = st.segs[s].unsubmitted.saturating_sub(1);
        }
    }
}

static VSHARP_UAV_RING: VsharpRing = VsharpRing::new(
    victory_shader::emit::VSHARP_UAV_BASE,
    victory_shader::emit::VSHARP_UAV_SLOTS,
);
static VSHARP_ASIDE_RING: VsharpRing = VsharpRing::new(
    victory_shader::emit::VSHARP_ASIDE_BASE,
    victory_shader::emit::VSHARP_ASIDE_SLOTS,
);

/// Called by `host.rs` immediately after `queue.Signal(&host.fence, fence)`
/// succeeds for every submitted `HostList` holding `VsharpRing` segments.
pub(crate) fn on_list_vsharp_submitted(
    uav_all: u8,
    uav_unsub: u8,
    aside_all: u8,
    aside_unsub: u8,
    fence: u64,
) {
    VSHARP_UAV_RING.mark_submitted(uav_all, uav_unsub, fence);
    VSHARP_ASIDE_RING.mark_submitted(aside_all, aside_unsub, fence);
}

/// Called by `HostList::reset` / `Drop` when an unsubmitted command list is
/// abandoned so its ring segments become recyclable.
pub(crate) fn release_ring_unsubmitted(uav_unsub: u8, aside_unsub: u8) {
    VSHARP_UAV_RING.release_unsubmitted(uav_unsub);
    VSHARP_ASIDE_RING.release_unsubmitted(aside_unsub);
}

fn alloc_vsharp_ring(
    ring: &VsharpRing,
    is_uav: bool,
    list: &crate::host::HostList,
    bytes: usize,
) -> Option<(usize, u32)> {
    let slots = bytes.div_ceil(32) as u32;
    let c = canon();
    let tsharp = victory_shader::emit::records_tsharp();
    let tsharp_byte_delta = victory_shader::emit::TSHARP_DELTA as usize * 32;
    let slot = ring.alloc_with(
        slots,
        crate::host::fence_completed,
        crate::host::wait_fence,
        |seg_start, seg_len| {
            let ptr = c.host.slot_cpu_ptr(seg_start);
            let seg_bytes = seg_len as usize * 32;
            // SAFETY: `[seg_start .. seg_start + seg_len)` lies inside `HostHeap`'s
            // V# ring region and has zero GPU or unsubmitted readers.
            unsafe { std::ptr::write_bytes(ptr as *mut u8, 0, seg_bytes) };
            if tsharp {
                // SAFETY: parallel `+TSHARP_DELTA` mirror is mapped in `HostHeap`.
                unsafe { fill_tsharp_null(ptr + tsharp_byte_delta, seg_bytes) };
            }
        },
        |seg_mask| list.note_vsharp_ring(is_uav, seg_mask),
    )?;
    Some((c.host.slot_cpu_ptr(slot), slot * 32))
}

/// Allocates `bytes` of 32-byte descriptor table slots for `beside` (uncovered,
/// CPU-only, or secondary-heap tables), returning `(cpu_ptr, shader_locator)`.
pub(crate) fn aside_table(
    list: &crate::host::HostList,
    bytes: usize,
) -> Option<(usize, u32)> {
    if victory_shader::emit::records_vsharp() {
        return alloc_vsharp_ring(&VSHARP_ASIDE_RING, false, list, bytes);
    }
    let to = aside(bytes)?;
    Some((
        to,
        (to as u64 - u64::from(victory_shader::emit::RECORDS_SPACE)) as u32,
    ))
}

/// Allocates `bytes` of 32-byte descriptor table slots for compute UAV
/// snapshots (`beside_uav`), returning `(cpu_ptr, shader_locator)`.
pub(crate) fn uav_aside_table(
    list: &crate::host::HostList,
    bytes: usize,
) -> Option<(usize, u32)> {
    if victory_shader::emit::records_vsharp() {
        return alloc_vsharp_ring(&VSHARP_UAV_RING, true, list, bytes);
    }
    let to = uav_aside(bytes)?;
    Some((
        to,
        (to as u64 - u64::from(victory_shader::emit::RECORDS_SPACE)) as u32,
    ))
}

fn uav_side() -> Option<&'static Side> {
    static UAV_SIDE_SPACE: OnceLock<Option<Side>> = OnceLock::new();
    UAV_SIDE_SPACE
        .get_or_init(|| {
            let at = crate::um::own_records_reach(UAV_SIDE)?;
            let base = u64::from(victory_shader::emit::RECORDS_SPACE);
            let _ = (at as u64)
                .checked_sub(base)
                .and_then(|l| u32::try_from(l).ok())?;
            let _ = (at as u64 + UAV_SIDE as u64)
                .checked_sub(base)
                .and_then(|l| u32::try_from(l).ok())?;
            crate::um::mirror_at(at as u64, UAV_SIDE as u64)?;
            tracing::info!(
                at = format_args!("{at:#x}"),
                mb = UAV_SIDE >> 20,
                card = crate::um::dedicated_vram(at, UAV_SIDE),
                "records: ReBAR VRAM ring for compute UAV table snapshots"
            );
            Some(Side {
                at,
                next: AtomicUsize::new(0),
            })
        })
        .as_ref()
}

pub(crate) fn uav_aside(bytes: usize) -> Option<usize> {
    let side = uav_side()?;
    let bytes = bytes.next_multiple_of(32);
    if bytes > UAV_SIDE / 4 {
        return None;
    }
    loop {
        let at = side.next.load(Relaxed);
        let (from, to) = if at + bytes > UAV_SIDE {
            (0, bytes)
        } else {
            (at, at + bytes)
        };
        if side.next.compare_exchange(at, to, AcqRel, Relaxed).is_ok() {
            return Some(side.at + from);
        }
    }
}

pub(crate) fn copy_aside(list: &crate::host::HostList, from: u64, len: u64) -> Option<u64> {
    if len > MOST {
        if STATS[LEFT].fetch_add(1, Relaxed) < 16 {
            tracing::warn!(
                from = format_args!("{from:#x}"),
                len,
                "records: title memory outside the card's reach, too long to copy for a draw; it reads nothing"
            );
        }
        return None;
    }
    let len = len.max(4) as usize;
    let to = aside(len)?;
    STATS[COPIED].fetch_add(1, Relaxed);
    STATS[COPIED_BYTES].fetch_add(len as u64, Relaxed);
    list.defer_host(move || {
        let into = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, len) };
        crate::host::read_there(from as *const u8, into);
    });
    Some(to as u64)
}

pub(crate) fn line(frames: f64) {
    let s: Vec<f64> = STATS
        .iter()
        .map(|s| s.swap(0, Relaxed) as f64 / frames)
        .collect();
    let c = canon();
    let (held, free) = (
        c.next.load(Relaxed).min(SLOTS),
        c.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
    );
    tracing::info!(
        "records per frame: {:.0} title slots told, {:.0} changed what they name, {:.1} named a view slot given away; {:.1} view slots made, {:.1} put to rest, {:.1} freed ({held} taken so far, {free} free again), {:.1} stood in for by what their slot showed; {:.0} tables looked at by draws, {:.0} of their views brought up to date ({:.0} not made yet, {:.0} written by the shader, {:.0} after the list changed, {:.0} first in the list); outside the card's reach: {:.0} copied for a draw ({:.1} KB), {:.0} left; {:.0} UAV tables snapped ({:.1} KB); {:.2} buffer views by number made on a copy apart from title memory; {:.0} tables' bases given outside the tables looked at; {:.1} views by number not made for want of their memory",
        s[TOLD],
        s[MOVED],
        s[STALE],
        s[MADE],
        s[RESTED],
        s[FREED],
        s[STOOD],
        s[SCANNED],
        s[SLOW],
        s[FRESH],
        s[WRITTEN],
        s[AGAIN],
        s[FIRST],
        s[COPIED],
        s[COPIED_BYTES] / 1024.0,
        s[LEFT],
        s[UAV_SNAP],
        s[UAV_SNAP_BYTES] / 1024.0,
        s[APART],
        s[UNPLANNED],
        s[UNMADE]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_non_overlapping_splits_audit_around_dirty_runs() {
        let mut runs = vec![(5, 7), (15, 2), (25, 4)];
        push_non_overlapping(&mut runs, 10, 10);
        assert_eq!(runs, vec![(5, 7), (15, 2), (25, 4), (12, 3), (17, 3)]);
    }

    #[test]
    fn partition_runs_splits_audit_and_keeps_small_rounds_single_job() {
        let (split, jobs) = partition_runs(&[(10, 4), (50, 12)], 1000, 512, 1024);
        assert_eq!(split, vec![(10, 4), (50, 12)]);
        assert_eq!(jobs, vec![(0, 2)]);

        let (split, jobs) = partition_runs(&[(0, 8192)], 100_000, 512, 1024);
        assert_eq!(split.len(), 16);
        assert_eq!(jobs.len(), 8);
        assert_eq!(split.iter().map(|&(_, n)| n).sum::<u32>(), 8192);
    }

    #[test]
    fn encode_card_slot_prevalidates_textures_buffers_typed_and_invalid() {
        use victory_shader::emit::{RECORD_RANGE_MARK, record_range_words};
        let records_base = 2_097_021;
        let limit = 2_097_151;

        // 1. Valid texture: word3 = clamped resolved slot, words 4..6 zeroed to null range.
        let mut tex = [VIEW_TAG, 10, 20, 99, 0x111, 0x222, 0x333, 0x444];
        encode_card_slot(&mut tex, 42, records_base, limit, true, None);
        assert_eq!(&tex[..4], &[VIEW_TAG, 10, 20, 42]);
        assert_eq!(&tex[4..7], &[0, 0, records_base]);

        // 2. Valid untyped raw/CBV buffer: word3 = 0, words 4..6 = [base, len, records_base + chunk].
        let (first, second) = (0x1234_5600, 0xABCD_0001);
        let start = 0x2_1000_0080u64;
        let (tail, high) = record_range_words(first, second, start, 512);
        let mut buf = [
            VIEW_TAG,
            first,
            second,
            BUFFER | high,
            tail[0],
            tail[1],
            tail[2],
            tail[3],
        ];
        encode_card_slot(&mut buf, 777, records_base, limit, true, None);
        assert_eq!(buf[3], 0);
        assert_eq!(buf[4], tail[0]);
        assert_eq!(buf[5], 512);
        assert_eq!(buf[6], records_base + (tail[2] & 63));

        // 3. Valid typed buffer (both viewed AND carried range): keeps both!
        let mut typed = [
            VIEW_TAG,
            first,
            second,
            BUFFER | high | 55,
            tail[0],
            tail[1],
            tail[2],
            tail[3],
        ];
        encode_card_slot(&mut typed, 88, records_base, limit, true, None);
        assert_eq!(typed[3], 88);
        assert_eq!(typed[4], tail[0]);
        assert_eq!(typed[5], 512);
        assert_eq!(typed[6], records_base + (tail[2] & 63));

        // 4. Empty / zero / torn slot: word3 = 0, words 4..6 = [0, 0, records_base].
        let mut empty = [0u32; 8];
        encode_card_slot(&mut empty, 99, records_base, limit, true, None);
        assert_eq!(empty[3], 0);
        assert_eq!(&empty[4..7], &[0, 0, records_base]);

        let mut torn = [
            VIEW_TAG,
            first,
            second,
            BUFFER | high,
            tail[0],
            512,
            tail[2],
            second ^ RECORD_RANGE_MARK ^ 1,
        ];
        encode_card_slot(&mut torn, 0, records_base, limit, true, None);
        assert_eq!(torn[3], 0);
        assert_eq!(&torn[4..7], &[0, 0, records_base]);

        // 5. Direct V# encoding mode: writes 16-byte hardware V# in words[4..8]
        //    and all-zero null V# for textures / invalid / unmapped chunks.
        let chunk = (tail[2] & 63) as usize;
        let prev_va = MIRROR_CHUNK_VA[chunk].swap(0x8001_0000_0000, AcqRel);
        let prev_bytes = MIRROR_CHUNK_BYTES[chunk].swap(0xF000_0000, AcqRel);
        let dw3 = 0x3001_6FAC;
        let mut vbuf = [
            VIEW_TAG,
            first,
            second,
            BUFFER | high,
            tail[0],
            tail[1],
            tail[2],
            tail[3],
        ];
        encode_card_slot(&mut vbuf, 0, records_base, limit, true, Some((0, dw3)));
        let expected_va = 0x8001_0000_0000u64 + u64::from(tail[0]);
        assert_eq!(vbuf[3], 0);
        assert_eq!(vbuf[4], expected_va as u32);
        assert_eq!(vbuf[5], (expected_va >> 32) as u32 & 0xFFFF);
        assert_eq!(vbuf[6], 512);
        assert_eq!(vbuf[7], dw3);

        let mut vtex = [VIEW_TAG, 10, 20, 99, 0x111, 0x222, 0x333, 0x444];
        encode_card_slot(&mut vtex, 42, records_base, limit, true, Some((0, dw3)));
        assert_eq!(&vtex[..4], &[VIEW_TAG, 10, 20, 42]);
        assert_eq!(&vtex[4..8], &[0, 0, 0, 0]);
        MIRROR_CHUNK_BYTES[chunk].store(prev_bytes, Release);
        MIRROR_CHUNK_VA[chunk].store(prev_va, Release);
    }

    #[test]
    fn tsharp_lockfree_seqlock_and_dirty_bitset_propagation() {
        assert_eq!(std::mem::size_of::<CanonTsharpSlot>(), 64);
        let test_slot = SLOTS - 7;
        let null = [0xDEAD_0001; 8];
        let desc1 = [1, 2, 3, 4, 5, 6, 7, 8];
        let desc2 = [9, 8, 7, 6, 5, 4, 3, 2];
        let w = (test_slot >> 6) as usize;
        let bit = 1u64 << (test_slot & 63);
        let l1_bit = 1u64 << (w & 63);
        assert_eq!(read_canon_desc(0, null), null);

        // If Canon is already initialized by an earlier test in this process,
        // `on_canon_descriptor_write` intentionally skips dirty-bitset marking
        // when `refs == 0` (unreferenced slot). Verify that fast path, then
        // bump `refs` so we also verify dirty-bitset marking on live slots.
        let ready = READY.load(Acquire);
        if ready != 0 {
            // SAFETY: `READY` stores `&'static Canon` once initialized.
            let c = unsafe { &*(ready as *const Canon) };
            let prev_ref = c.refs[test_slot as usize].load(Acquire);
            assert_eq!(prev_ref & !BUSY, 0);
            TSHARP_DIRTY_CSLOTS[w].fetch_and(!bit, AcqRel);
            on_canon_descriptor_write(test_slot, desc1);
            assert_eq!(read_canon_desc(test_slot, null), desc1);
            assert_eq!(TSHARP_DIRTY_CSLOTS[w].load(Acquire) & bit, 0);

            c.refs[test_slot as usize].store(2, Release);
            on_canon_descriptor_write(test_slot, desc2);
            assert_eq!(read_canon_desc(test_slot, null), desc2);
            assert!(TSHARP_ANY_DIRTY.load(Acquire));
            assert_ne!(TSHARP_DIRTY_CSLOTS[w].load(Acquire) & bit, 0);
            assert_ne!(TSHARP_DIRTY_L1[w >> 6].load(Acquire) & l1_bit, 0);
            c.refs[test_slot as usize].store(prev_ref, Release);
        } else {
            on_canon_descriptor_write(test_slot, desc1);
            assert_eq!(read_canon_desc(test_slot, null), desc1);
            assert!(TSHARP_ANY_DIRTY.load(Acquire));
            assert_ne!(TSHARP_DIRTY_CSLOTS[w].load(Acquire) & bit, 0);
            on_canon_descriptor_write(test_slot, desc2);
            assert_eq!(read_canon_desc(test_slot, null), desc2);
        }
        // Drain bit so we leave global dirty bitset clean for other tests.
        TSHARP_DIRTY_CSLOTS[w].fetch_and(!bit, AcqRel);
        if TSHARP_DIRTY_CSLOTS[w].load(Acquire) == 0 {
            TSHARP_DIRTY_L1[w >> 6].fetch_and(!l1_bit, AcqRel);
        }
    }

    #[test]
    fn tsharp_inline_hints_overflow_and_reset_propagate_exact_slots() {
        // Synthetic `T#` mirror region allocated in RAM so we can invoke
        // `propagate_dirty_tsharps` directly with `at = tdst_base - TSHARP_DELTA * 32`.
        let n_cells = 512usize;
        let mut tdst = vec![[0xCAFE_BABEu32; 8]; n_cells];
        let cells: Vec<AtomicU32> = (0..n_cells).map(|_| AtomicU32::new(0)).collect();
        let tdelta_bytes = victory_shader::emit::TSHARP_DELTA as usize * 32;
        // Verify wrapping arithmetic stays clean when `tdst` address is below `tdelta_bytes`
        // (on 64-bit Windows/Wine user VA is high, or we guard with `tdst_base >= tdelta_bytes`).
        let tdst_addr = tdst.as_mut_ptr() as usize;
        if tdst_addr < tdelta_bytes {
            return;
        }
        let fake_at = tdst_addr - tdelta_bytes;

        let c_inline = SLOTS - 11;
        let c_over = SLOTS - 12;
        reset_tsharp_hints(c_inline);
        reset_tsharp_hints(c_over);

        // 1. Inline fast path (`<= 6` hints) + stale hint filtering (`cells[h] != c_inline`):
        cells[3].store(c_inline, Relaxed);
        cells[17].store(c_inline, Relaxed);
        cells[29].store(SLOTS - 13, Relaxed); // moved to another cslot -> must NOT be overwritten!
        record_tsharp_hint(c_inline, 3);
        record_tsharp_hint(c_inline, 17);
        record_tsharp_hint(c_inline, 17); // duplicate -> ignored
        record_tsharp_hint(c_inline, 29); // stale hint
        assert_eq!(tsharp_slots()[c_inline as usize].hint_len.load(Acquire), 3);

        // 2. Overflow path (`>= 7` distinct hslots) + `HEAP_COPY_HAS_TEX` block scan:
        let over_hslots = [1usize, 65, 130, 195, 260, 325, 390, 455];
        for &h in &over_hslots {
            cells[h].store(c_over, Relaxed);
            record_tsharp_hint(c_over, h as u32);
            mark_heap_copy_has_tex(h);
        }
        assert_eq!(
            tsharp_slots()[c_over as usize].hint_len.load(Acquire),
            TSHARP_HINTS_OVERFLOW
        );

        let d_inline = [11, 22, 33, 44, 55, 66, 77, 88];
        let d_over = [91, 92, 93, 94, 95, 96, 97, 98];

        // Force both slots dirty regardless of whether `Canon` is initialized.
        let ready = READY.load(Acquire);
        let saved_refs = if ready != 0 {
            let c = unsafe { &*(ready as *const Canon) };
            let r1 = c.refs[c_inline as usize].swap(2, AcqRel);
            let r2 = c.refs[c_over as usize].swap(8, AcqRel);
            Some((c, r1, r2))
        } else {
            None
        };
        on_canon_descriptor_write(c_inline, d_inline);
        on_canon_descriptor_write(c_over, d_over);
        propagate_dirty_tsharps(fake_at, n_cells as u32, &cells);
        if let Some((c, r1, r2)) = saved_refs {
            c.refs[c_inline as usize].store(r1, Release);
            c.refs[c_over as usize].store(r2, Release);
        }

        assert_eq!(tdst[3], d_inline);
        assert_eq!(tdst[17], d_inline);
        assert_eq!(tdst[29], [0xCAFE_BABE; 8]); // stale hint untouched!
        for &h in &over_hslots {
            assert_eq!(tdst[h], d_over);
        }
        assert_eq!(tdst[0], [0xCAFE_BABE; 8]);

        // 3. Reset clears inline hints and overflow state cleanly.
        reset_tsharp_hints(c_inline);
        reset_tsharp_hints(c_over);
        assert_eq!(tsharp_slots()[c_inline as usize].hint_len.load(Acquire), 0);
        assert_eq!(tsharp_slots()[c_over as usize].hint_len.load(Acquire), 0);
    }

    #[test]
    fn vsharp_ring_fences_wraparound_blocks_unsubmitted_and_clears_reused_segments() {
        use std::cell::RefCell;

        let ring = VsharpRing::new(1000, 64); // 8 segments × 8 slots
        let completed = AtomicU64::new(0);
        let waited: RefCell<Vec<u64>> = RefCell::new(Vec::new());
        let cleared: RefCell<Vec<(u32, u32)>> = RefCell::new(Vec::new());

        let mut list_a_unsub = 0u8;
        let mut list_a_all = 0u8;
        let mut list_b_unsub = 0u8;
        let mut list_b_all = 0u8;

        // 1. Multiple bumps inside the same open segment on lap 1 succeed with
        //    zero clears and zero fence waits, even while `list_a` is unsubmitted.
        let s0 = ring
            .alloc_with(
                4,
                || completed.load(Acquire),
                |f| {
                    waited.borrow_mut().push(f);
                    true
                },
                |b, n| cleared.borrow_mut().push((b, n)),
                |m| {
                    list_a_all |= m;
                    let newly = m & !list_a_unsub;
                    list_a_unsub |= m;
                    newly
                },
            )
            .unwrap();
        assert_eq!(s0, 1000);
        let s1 = ring
            .alloc_with(
                4,
                || completed.load(Acquire),
                |f| {
                    waited.borrow_mut().push(f);
                    true
                },
                |b, n| cleared.borrow_mut().push((b, n)),
                |m| {
                    list_a_all |= m;
                    let newly = m & !list_a_unsub;
                    list_a_unsub |= m;
                    newly
                },
            )
            .unwrap();
        assert_eq!(s1, 1004);
        assert_eq!(list_a_unsub, 0b0000_0001);
        assert!(waited.borrow().is_empty());
        assert!(cleared.borrow().is_empty());

        // 2. Fill segments 1..7 with `list_b`, then try wrapping to segment 0
        //    while `list_a` is still unsubmitted -> must refuse (`None`) cleanly.
        for seg in 1..8u32 {
            let got = ring
                .alloc_with(
                    8,
                    || completed.load(Acquire),
                    |_| true,
                    |b, n| cleared.borrow_mut().push((b, n)),
                    |m| {
                        list_b_all |= m;
                        let newly = m & !list_b_unsub;
                        list_b_unsub |= m;
                        newly
                    },
                )
                .unwrap();
            assert_eq!(got, 1000 + seg * 8);
        }
        assert!(cleared.borrow().is_empty());
        let refused = ring.alloc_with(
            4,
            || completed.load(Acquire),
            |f| {
                waited.borrow_mut().push(f);
                true
            },
            |b, n| cleared.borrow_mut().push((b, n)),
            |m| m,
        );
        assert_eq!(refused, None, "must not overwrite unsubmitted segment 0");
        assert!(waited.borrow().is_empty());

        // 3. Submit `list_a` at fence 10, then re-submit closed `list_a` at fence 12
        //    (`unsub_mask == 0` on second submit -> no underflow, fence advances to 12).
        ring.mark_submitted(list_a_all, list_a_unsub, 10);
        list_a_unsub = 0;
        ring.mark_submitted(list_a_all, list_a_unsub, 12);

        // 4. Wrapping into segment 0 now waits for fence 12, wipes segment 0, and succeeds.
        let wrapped = ring
            .alloc_with(
                4,
                || completed.load(Acquire),
                |f| {
                    waited.borrow_mut().push(f);
                    completed.store(f, Release);
                    true
                },
                |b, n| cleared.borrow_mut().push((b, n)),
                |m| m,
            )
            .unwrap();
        assert_eq!(wrapped, 1000);
        assert_eq!(&*waited.borrow(), &[12]);
        assert_eq!(&*cleared.borrow(), &[(1000, 8)]);

        // 5. Abandon `list_b` without submission (`release_unsubmitted`): segment 1
        //    has `last_fence == 0` but `ever_used == true`, so reusing segment 1
        //    still wipes stale slots without waiting on any fence.
        ring.release_unsubmitted(list_b_unsub);
        waited.borrow_mut().clear();
        cleared.borrow_mut().clear();
        let _ = ring.alloc_with(4, || 12, |_| true, |_, _| {}, |_| 0).unwrap();
        let reused_abandoned = ring
            .alloc_with(
                4,
                || 12,
                |f| {
                    waited.borrow_mut().push(f);
                    true
                },
                |b, n| cleared.borrow_mut().push((b, n)),
                |_| 0,
            )
            .unwrap();
        assert_eq!(reused_abandoned, 1008);
        assert!(waited.borrow().is_empty());
        assert_eq!(&*cleared.borrow(), &[(1008, 8)]);

        // 6. Device-removed failure during fence wait returns `None` and clears `clearing`.
        ring.mark_submitted(0b0000_0100, 0, 99);
        let failed = ring.alloc_with(
            8,
            || 12,
            |_| false,
            |_, _| panic!("must not clear when wait failed"),
            |_| 0,
        );
        // Cursor is at 12 (segment 1); an 8-slot alloc spans segments 1..2, hitting
        // segment 2's fence 99 where `wait` returns `false`.
        assert_eq!(failed, None);
        // Subsequent allocation when fence 99 completes succeeds (not wedged in `clearing`).
        let recovered = ring
            .alloc_with(8, || 99, |_| true, |b, n| cleared.borrow_mut().push((b, n)), |_| 0)
            .unwrap();
        assert_eq!(recovered, 1012);
        assert_eq!(&*cleared.borrow(), &[(1008, 8), (1016, 8)]);
    }

    #[test]
    fn copy_resolved_null_fills_pure_buf_tsharp_and_read_tsharp_and_kept_locks_cleanly() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let Ok(list) = host.new_list() else {
            return;
        };
        // Initialize `Canon` first so `probe_view_limit()` enables `records_vsharp`/`records_tsharp`.
        let c = canon();
        if !victory_shader::emit::records_vsharp() || !victory_shader::emit::records_tsharp() {
            return;
        }
        let null_tsharp = crate::descriptor::host::tsharp_null_desc();
        assert_eq!(c.host.read_tsharp_and_kept(0, null_tsharp).0, null_tsharp);
        assert!(c.host.read_tsharp_and_kept(0, null_tsharp).1.is_none());
        assert!(c.host.read_tsharp_and_kept(0, null_tsharp).2.is_none());
        let (to, _loc) = aside_table(&list, 64).expect("aside_table");
        let tdelta = victory_shader::emit::TSHARP_DELTA as usize * 32;
        // Poison the `T#` mirror slots first so we prove `copy_resolved_slots`
        // actively overwrites `is_pure_buf` slots with `null_tsharp`.
        let poison = [0xDEAD_BEEFu32; 8];
        unsafe {
            write_slot_32(to + tdelta, &poison);
            write_slot_32(to + tdelta + 32, &poison);
        }
        let src: [[u32; 8]; 2] = [
            // Slot 0: pure buffer record (`BUFFER` set, `SLOT` bits 0).
            [VIEW_TAG, 1, 1, BUFFER, 0, 0, 0, 0],
            // Slot 1: empty / zero record.
            [0; 8],
        ];
        unsafe { copy_resolved_slots(&list, src.as_ptr() as usize, to, 64) };
        let got0 = unsafe { ((to + tdelta) as *const [u32; 8]).read() };
        let got1 = unsafe { ((to + tdelta + 32) as *const [u32; 8]).read() };
        assert_eq!(got0, null_tsharp, "pure buffer slot must overwrite stale T# with null");
        assert_eq!(got1, null_tsharp, "empty slot must overwrite stale T# with null");
        // Verify sparse copy also overwrites `is_pure_buf` slots with `null_tsharp`.
        let (uav_to, _uav_loc) = uav_aside_table(&list, 64).expect("uav_aside_table");
        unsafe { write_slot_32(uav_to + tdelta, &poison) };
        unsafe { copy_resolved_sparse_slots(&list, src.as_ptr() as usize, uav_to, 2, &[(0, 0)]) };
        let got_uav = unsafe { ((uav_to + tdelta) as *const [u32; 8]).read() };
        assert_eq!(
            got_uav, null_tsharp,
            "sparse pure buffer slot must overwrite stale T# with null"
        );
        // Closing and resetting an unsubmitted list cleanly releases ring unsub counts.
        list.close();
        list.reset();
        // `before_send` flushes dirty `T#`s cleanly even with no active heap copy.
        before_send();
    }

    #[test]
    fn tsharp_mirror_never_strands_retired_descriptor_under_concurrent_propagation() {
        // Exercises the exact Bug 1A/1B/1C concurrency window between `process_runs`
        // (shared `TSHARP_SYNC` read guard), `on_canon_descriptor_write` (lock-free
        // canonical texture replacement / eviction), and `propagate_dirty_tsharps`
        // (exclusive `TSHARP_SYNC` write guard).
        const BASE_CSLOT: u32 = SLOTS - 64;
        const SLOTS_N: usize = 16;
        const ROUNDS: u32 = 2_000;

        // Back a synthetic `heap_copy + TSHARP_DELTA` buffer so `propagate_dirty_tsharps`
        // writes into `tdst = backing_ptr` via `at = backing_ptr - TSHARP_DELTA * 32`.
        let mut backing = vec![[0u32; 8]; SLOTS_N];
        let tdst_base = backing.as_mut_ptr() as usize;
        let tdelta = victory_shader::emit::TSHARP_DELTA as usize * 32;
        let at = tdst_base.wrapping_sub(tdelta);
        let cells: Vec<AtomicU32> = (0..SLOTS_N).map(|_| AtomicU32::new(0)).collect();
        let null_tsharp = [0xFFFF_0000u32; 8];
        let done = AtomicBool::new(false);

        // Seed canonical descriptors `BASE_CSLOT .. BASE_CSLOT + 8` and ensure
        // `on_canon_descriptor_write` marks them dirty (note `READY == 0` in unit
        // test or we directly mark them dirty when `refs == 0`).
        for i in 0..8u32 {
            let cslot = BASE_CSLOT + i;
            reset_tsharp_hints(cslot);
            on_canon_descriptor_write(cslot, [cslot, 1, 0, 0, 0, 0, 0, 0]);
        }

        std::thread::scope(|s| {
            // Thread 1: simulates `process_runs` workers binding `cells[h]` to
            // `cslot`, recording hints (including >6 overflow on `BASE_CSLOT`),
            // snapshotting `tbuf`, yielding, and flushing `tbuf` to `tdst[h]`.
            let cells_ref = &cells;
            let done_ref = &done;
            let writer = s.spawn(move || {
                for r in 0..ROUNDS {
                    let _guard = TSHARP_SYNC.read().unwrap_or_else(|e| e.into_inner());
                    let mut tbuf = [[0u32; 8]; SLOTS_N];
                    for h in 0..SLOTS_N {
                        // First 8 slots alternate onto `BASE_CSLOT` (triggering
                        // `TSHARP_HINTS_OVERFLOW`), second 8 rotate across
                        // `BASE_CSLOT + 1 .. BASE_CSLOT + 7` (inline hints +
                        // Bug 1B slot reassignment `cslot_A -> cslot_B`).
                        let cslot = if h < 8 {
                            if (r + h as u32) & 1 == 0 {
                                BASE_CSLOT
                            } else {
                                BASE_CSLOT + 1 + (h as u32 % 7)
                            }
                        } else {
                            BASE_CSLOT + ((r + h as u32) % 8)
                        };
                        cells_ref[h].store(cslot, Release);
                        record_tsharp_hint(cslot, h as u32);
                        mark_heap_copy_has_tex(h);
                        tbuf[h] = read_canon_desc(cslot, null_tsharp);
                    }
                    // Yield between snapshot and `tdst` write (the Bug 1A window).
                    if r & 7 == 0 {
                        std::thread::yield_now();
                    }
                    for h in 0..SLOTS_N {
                        unsafe { write_slot_32(tdst_base + h * 32, &tbuf[h]) };
                    }
                }
                done_ref.store(true, Release);
            });

            // Thread 2: simulates `on_canon_descriptor_write` (evicting / replacing
            // textures on `BASE_CSLOT..BASE_CSLOT+8`) + `before_send` calling
            // `propagate_dirty_tsharps`.
            let mut ver = 2u32;
            while !done.load(Acquire) {
                let cslot = BASE_CSLOT + (ver % 8);
                let live = [cslot, ver, 0xAAAA_5555, 0, 0, 0, 0, 0];
                on_canon_descriptor_write(cslot, live);
                // Force dirty bit in case `READY != 0` with `refs == 0` in this test binary.
                let w = (cslot >> 6) as usize;
                TSHARP_DIRTY_CSLOTS[w].fetch_or(1u64 << (cslot & 63), AcqRel);
                TSHARP_DIRTY_L1[w >> 6].fetch_or(1u64 << (w & 63), AcqRel);
                TSHARP_ANY_DIRTY.store(true, Release);
                propagate_dirty_tsharps(at, SLOTS_N as u32, &cells);
                ver = ver.wrapping_add(1);
            }
            writer.join().unwrap();
        });

        // Final `before_send` drain WITHOUT re-dirtying any slot: if any
        // concurrent `process_runs` chunk clobbered `tdst[h]` after its dirty
        // bit was cleared (Bug 1A), or `propagate_dirty_tsharps` clobbered a
        // reassigned slot (Bug 1B), or a hint/overflow was lost (Bug 1C),
        // `backing[h]` will remain stuck on the retired descriptor and fail!
        propagate_dirty_tsharps(at, SLOTS_N as u32, &cells);

        for h in 0..SLOTS_N {
            let cslot = cells[h].load(Acquire);
            let expected = read_canon_desc(cslot, null_tsharp);
            assert_eq!(
                backing[h], expected,
                "hslot {h} (cslot {cslot}) stranded a stale/retired T# descriptor"
            );
        }
        // Clean up global hints for synthetic test slots.
        for i in 0..8u32 {
            reset_tsharp_hints(BASE_CSLOT + i);
        }
    }

    #[test]
    fn tsharp_overflow_propagation_never_deadlocks_against_records_pool() {
        // Regression test for #924: `process_runs` holds `jobs::POOLS[1].turn`
        // across `each_view(true, jobs >= 2, ...)` while acquiring `TSHARP_SYNC.read()`
        // per chunk, so `propagate_dirty_tsharps` (holding `TSHARP_SYNC.write()`)
        // must never re-enter `jobs::each_view(true, ...)` on the overflow path
        // (`len >= 131_072` -> `tex_words >= 32` -> previously `jobs >= 2`).
        const OVERFLOW_CSLOT: u32 = SLOTS - 16;
        const HEAP_LEN: usize = 131_072;
        const ROUNDS: u32 = 200;

        let mut backing = vec![[0u32; 8]; HEAP_LEN];
        let tdst_base = backing.as_mut_ptr() as usize;
        let tdelta = victory_shader::emit::TSHARP_DELTA as usize * 32;
        let at = tdst_base.wrapping_sub(tdelta);
        let cells: Vec<AtomicU32> = (0..HEAP_LEN).map(|_| AtomicU32::new(0)).collect();

        reset_tsharp_hints(OVERFLOW_CSLOT);
        // Bind >6 slots to force `TSHARP_HINTS_OVERFLOW` and span multiple tex words.
        let targets = [0usize, 64, 4096, 8192, 16384, 32768, 65536, 131008];
        for &idx in &targets {
            cells[idx].store(OVERFLOW_CSLOT, Release);
            record_tsharp_hint(OVERFLOW_CSLOT, idx as u32);
            mark_heap_copy_has_tex(idx);
        }

        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            let done_ref = &done;
            let pool_worker = s.spawn(move || {
                while !done_ref.load(Acquire) {
                    crate::jobs::each_view(true, 4, &|_| {
                        for _ in 0..8 {
                            let _r = TSHARP_SYNC.read().unwrap_or_else(|e| e.into_inner());
                            std::thread::yield_now();
                        }
                    });
                }
            });

            for r in 1..=ROUNDS {
                let desc = [OVERFLOW_CSLOT, r, 0xCAFE_BABE, 0, 0, 0, 0, 0];
                on_canon_descriptor_write(OVERFLOW_CSLOT, desc);
                let w = (OVERFLOW_CSLOT >> 6) as usize;
                TSHARP_DIRTY_CSLOTS[w].fetch_or(1u64 << (OVERFLOW_CSLOT & 63), AcqRel);
                TSHARP_DIRTY_L1[w >> 6].fetch_or(1u64 << (w & 63), AcqRel);
                TSHARP_ANY_DIRTY.store(true, Release);
                propagate_dirty_tsharps(at, HEAP_LEN as u32, &cells);
            }
            done.store(true, Release);
            pool_worker.join().unwrap();
        });

        let expected = [OVERFLOW_CSLOT, ROUNDS, 0xCAFE_BABE, 0, 0, 0, 0, 0];
        for &idx in &targets {
            assert_eq!(
                backing[idx], expected,
                "overflow propagation missed slot {idx}"
            );
        }
        reset_tsharp_hints(OVERFLOW_CSLOT);
    }
}
