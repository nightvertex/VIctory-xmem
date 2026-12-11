use super::*;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

const BOUND: u64 = 1;
const REAL: u64 = 1 << 1;
const BUSY: u64 = 1 << 2;
const HELD: u64 = 1 << 3;
const EAGER: u64 = 1 << 4;
const SEEN: u64 = 1 << 5;
const KEPT: u64 = 1 << 6;
const ZAPPED: u64 = 1 << 7;
/// A move of the page's frame is under way ([`moving_begin`]): the CPU
/// keeps off the page until it ends.
const MOVING: u64 = 1 << 63;
const POOL: u32 = 8;
const POOLS: usize = 1 << 16;
const INDEX: u32 = 24;

static TABLE: [AtomicU64; PAGES] = [const { AtomicU64::new(0) }; PAGES];
static CELLS: [AtomicU64; SPACE.1 / CELL / 64] = [const { AtomicU64::new(0) }; SPACE.1 / CELL / 64];
static WINDOWS: [AtomicUsize; POOLS] = [const { AtomicUsize::new(0) }; POOLS];
static MEMORIES: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static PAGED: [AtomicBool; POOLS] = [const { AtomicBool::new(false) }; POOLS];
static SIZES: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static GRAINS: [AtomicUsize; POOLS] = [const { AtomicUsize::new(K64) }; POOLS];
static WARMED: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static WARMING: RwLock<()> = RwLock::new(());
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WANT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static ONWARD: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static ONWARD_WRITABLE: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
/// Bumped before `ONWARD` invalidations in [`span_added`] and [`released`] so
/// a concurrent [`want_onward`] that read a stale [`super::reach`] never
/// permanently poisons `ONWARD`.
static SPAN_EPOCH: AtomicU64 = AtomicU64::new(0);

const BINDS: usize = 0;
const UNBINDS: usize = 1;
const BY_TITLE: usize = 2;
const BY_US: usize = 3;
const FOR_KERNEL: usize = 4;
const READ: usize = 5;
const WRITTEN: usize = 6;
const REFUSED: usize = 7;
const NOW_BOUND: usize = 8;
const NOW_REAL: usize = 9;
const NOT_MADE: usize = 10;
const WARM: usize = 11;
const AHEAD: usize = 12;
const NOW_SEEN: usize = 13;
const SEEN_AT_ONCE: usize = 14;
const NOT_SEEN: usize = 15;
const SEEN_LATER: usize = 16;
const NOT_REVEALED: usize = 17;
const RETIRED: usize = 18;
static COUNTS: [AtomicU64; 19] = [const { AtomicU64::new(0) }; 19];

/// Who says that the card reads an address ([`want`]).
#[derive(Clone, Copy)]
pub(crate) enum Who {
    Root = 1,
    Table,
    Buffer,
    CardWrite,
    Directory,
    Record,
    LookupOnward,
    Lookup,
    Geometry,
    Mirror,
}

const WHO: [&str; 11] = [
    "nobody",
    "a root buffer onward",
    "a descriptor table",
    "an in-place buffer refreshed",
    "a write of the card",
    "the directory",
    "a view record",
    "a lookup onward",
    "a lookup",
    "geometry",
    "a mirror asked for",
];

// For one question, how many of the pages shown to the card are read by it
// before the title unmaps them (section 15 of the record): measuring only.
/// Pages some [`want`] named while they were mapped: set for the range of
/// every call (of [`want_onward`], for its first cell), cleared at a bind.
static ASKED: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
/// Who first wanted a page's address ([`Who`]; 0: nobody yet).
static FIRST: [std::sync::atomic::AtomicU8; PAGES] =
    [const { std::sync::atomic::AtomicU8::new(0) }; PAGES];
/// When a page was bound (ms, cut to 32 bits).
static BOUND_AT: [std::sync::atomic::AtomicU32; PAGES] =
    [const { std::sync::atomic::AtomicU32::new(0) }; PAGES];
/// Pages shown at once, by who first wanted their address.
static AT_ONCE_BY: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
/// Per-64 KiB-page refcount of live placed texture spans covering the whole page.
static TEX_PAGES: [std::sync::atomic::AtomicU16; PAGES] =
    [const { std::sync::atomic::AtomicU16::new(0) }; PAGES];
/// Per-64 KiB-page ownership bitmap: 1 while a live placed texture (`Spans`)
/// covers the whole page and no explicit GPU buffer/reader `want()` has
/// reclaimed it. `WANT` stays sticky underneath so removing the texture
/// restores eager visibility immediately without invalidating `ONWARD`.
static LIVE_TEX: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
/// Per-64 KiB-page bitmap for pages bound via `CopyPageMappingsBatchX` (the
/// title's tiled texture heap). Set synchronously on the title thread before
/// queuing `behind::map` (so any subsequent explicit buffer `want()` clears it
/// even before `behind` runs `lazy::bind`), cleared on `from == 0` unmaps,
/// non-tiled `lazy::bind`/`lazy::unbind`, or explicit buffer `want()`.
static TILED_TEX: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
thread_local! {
    /// True while `behind` is applying a `CopyPageMappingsBatchX` batch.
    static IN_TILED_MAPPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Pages kept hidden at `lazy::bind` because they lie strictly inside a live
/// placed texture (never read by GPU shaders through the UM mirror).
static SKIPPED_TEX_BINDS: AtomicU64 = AtomicU64::new(0);
/// Pages kept hidden at `lazy::bind` because they were mapped via
/// `CopyPageMappingsBatchX` into the tiled texture heap.
static SKIPPED_TILED_BINDS: AtomicU64 = AtomicU64::new(0);
/// Pages previously marked `LIVE_TEX` that were later reclaimed by an explicit
/// GPU buffer/reader `want()` call.
static REVEALED_AFTER_TEX: AtomicU64 = AtomicU64::new(0);
/// Pages previously marked `TILED_TEX` that were later reclaimed by an explicit
/// GPU buffer/reader `want()` call.
static REVEALED_AFTER_TILED: AtomicU64 = AtomicU64::new(0);
/// Pages revealed immediately when their placed texture left `Spans` while
/// `WANT` remained set underneath.
static REVEALED_ON_TEX_END: AtomicU64 = AtomicU64::new(0);

/// Whether whole 64 KiB interior pages of live placed textures (`Spans`) and
/// `CopyPageMappingsBatchX` tiled-texture mappings are kept `HIDDEN` from the
/// GPU VM at `lazy::bind` (`VICTORY_HIDE_TEX_PAGES=0` disables; on by default).
/// Placed/tiled textures are Xbox-swizzled and uploaded into Vulkan `VkImage`s
/// rather than read through the UM mirror; skipping their
/// `AMDGPU_VA_OP_REPLACE` mappings relieves kernel `AMDGPU_IB_POOL_DELAYED`
/// contention on `cs_submit`.
fn hide_tex_pages() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HIDE_TEX_PAGES").is_none_or(|v| v != "0"))
}

fn is_live_tex(page: usize) -> bool {
    LIVE_TEX[page / 64].load(Ordering::SeqCst) & (1u64 << (page % 64)) != 0
}

fn is_tiled_tex(page: usize) -> bool {
    TILED_TEX[page / 64].load(Ordering::SeqCst) & (1u64 << (page % 64)) != 0
}

fn is_hidden_tex(page: usize) -> bool {
    let (word, bit) = (page / 64, 1u64 << (page % 64));
    (LIVE_TEX[word].load(Ordering::SeqCst) | TILED_TEX[word].load(Ordering::SeqCst)) & bit != 0
}

/// Whether the 64 KiB page containing `at` is currently hidden from the GPU VM
/// as a live placed texture (`LIVE_TEX`) or tiled-mapping page (`TILED_TEX`).
pub(crate) fn is_hidden_page(at: usize) -> bool {
    at < SPACE.1 && hide_tex_pages() && is_hidden_tex(at >> 16)
}

/// Marks or clears `TILED_TEX` for `[at, at + len)` synchronously on the title
/// thread when `CopyPageMappingsBatchX` is recorded.
pub(crate) fn tiled_pages(at: usize, len: usize, tiled: bool) {
    if len == 0 || at >= SPACE.1 || (tiled && !hide_tex_pages()) {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if tiled {
            TILED_TEX[word].fetch_or(mask, Ordering::SeqCst);
        } else if TILED_TEX[word].load(Ordering::Relaxed) & mask != 0 {
            TILED_TEX[word].fetch_and(!mask, Ordering::SeqCst);
        }
    }
}

/// Runs `f` marked as a `CopyPageMappingsBatchX` apply so `lazy::bind` and
/// `lazy::unbind` preserve `TILED_TEX` bits set synchronously on the title
/// thread instead of clearing them as general `XMemMapPhysicalPages` calls.
pub(crate) fn with_tiled_mapping<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            IN_TILED_MAPPING.with(|c| c.set(self.0));
        }
    }
    let prev = IN_TILED_MAPPING.with(|c| {
        let p = c.get();
        c.set(true);
        p
    });
    let _reset = Reset(prev);
    f()
}

/// Whether `lazy::bind` on `[at, at + len)` would currently expose at least one
/// page to the GPU VM (`SEEN`).
pub(crate) fn will_show(at: usize, len: usize) -> bool {
    if len == 0 || at >= SPACE.1 {
        return false;
    }
    let hide_tex = hide_tex_pages();
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for page in first..=last {
        if wanted(page) && !(hide_tex && is_hidden_tex(page)) {
            return true;
        }
    }
    false
}

pub(crate) fn tex_span(start: u64, end: u64, add: bool) {
    let end = (end as usize).min(SPACE.1);
    let Some(first_at) = (start as usize).checked_next_multiple_of(K64) else {
        return;
    };
    let first = first_at >> 16;
    let last = end >> 16;
    if first >= last {
        return;
    }
    let hide = hide_tex_pages();
    for page in first..last {
        let (word, bit) = (page / 64, 1u64 << (page % 64));
        if add {
            TEX_PAGES[page].fetch_add(1, Ordering::AcqRel);
            if hide {
                LIVE_TEX[word].fetch_or(bit, Ordering::Release);
            }
        } else {
            let prev = TEX_PAGES[page]
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    Some(v.saturating_sub(1))
                })
                .unwrap_or(0);
            if prev <= 1 && LIVE_TEX[word].load(Ordering::Relaxed) & bit != 0 {
                let cleared = LIVE_TEX[word].fetch_and(!bit, Ordering::SeqCst) & bit;
                if cleared != 0
                    && TILED_TEX[word].load(Ordering::SeqCst) & bit == 0
                    && WANT[word].load(Ordering::SeqCst) & bit != 0
                {
                    let seen = TABLE[page].load(Ordering::SeqCst);
                    if seen & BUSY != 0 || seen & (BOUND | EAGER | SEEN) == BOUND {
                        reveal(page);
                        REVEALED_ON_TEX_END.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}
/// Pages shown to the card, at their unmap: asked for while mapped, only
/// touched by the processor, neither; then mapped for under 15 ms, under a
/// second, longer.
static UNMAPPED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn asked(at: usize, len: usize) {
    if len == 0 || at >= SPACE.1 {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if ASKED[word].load(Ordering::Relaxed) & mask != mask {
            ASKED[word].fetch_or(mask, Ordering::Relaxed);
        }
    }
}

const SITES: usize = 64;
static SITE: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_HITS: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn uncount(what: usize) {
    COUNTS[what].fetch_sub(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Plain,
    Hole,
    Pending,
    Real,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Piece {
    Plain,
    Through(usize),
    Hole,
}

pub(super) fn probe(um: &Um) -> bool {
    const MARK: u64 = 0x6c61_7a79_7061_6765;
    if !crate::safecopy::on() {
        tracing::info!("lazy pages: off, copies of title memory go through the kernel");
        return false;
    }
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return false;
    }
    unsafe { at.cast::<u64>().write_volatile(MARK) };
    let mut seen = 0u64;
    let kept = um.show_card(um.anchor, K64, at as usize)
        && unsafe { crate::safecopy::copy((&raw mut seen).cast(), at.cast(), 8) }
        && seen == MARK;
    um.hide(at as usize, K64);
    unsafe { mem::VirtualFree(at, 0, mem::MEM_RELEASE) };
    if kept {
        tracing::info!(
            "lazy pages: a mapping of the title's is a line in a table; its address is mapped when the title touches it"
        );
    } else {
        tracing::warn!(
            "lazy pages: off, the driver maps title addresses for the processor whatever it is asked"
        );
    }
    kept
}

pub(super) fn probe_card(um: &Um) -> bool {
    const MARK: u64 = 0x6c61_7a79_6361_7264;
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return false;
    }
    unsafe { at.cast::<u64>().write_volatile(MARK) };
    let mut seen = 0u64;
    let kept = um.show_as((um.anchor, 0), 0, K64, at as usize, HIDDEN)
        && unsafe { crate::safecopy::copy((&raw mut seen).cast(), at.cast(), 8) }
        && seen == MARK
        && um.reveal(at as usize, K64);
    um.hide(at as usize, K64);
    unsafe { mem::VirtualFree(at, 0, mem::MEM_RELEASE) };
    if kept {
        tracing::info!(
            "lazy pages: the card is shown a mapping of the title's when something it runs reads the memory by address"
        );
    } else {
        tracing::warn!("lazy pages: the driver shows the card every mapping at once; as before");
    }
    kept
}

fn wanted(page: usize) -> bool {
    WANT[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0
}

fn reveal(page: usize) {
    let seen = TABLE[page].load(Ordering::SeqCst);
    if seen & BUSY == 0 && seen & (BOUND | EAGER | SEEN) != BOUND {
        return;
    }
    let entry = lock(page);
    if entry & (BOUND | EAGER | SEEN) != BOUND {
        unlock(page, entry);
        return;
    }
    let shown = get().is_some_and(|um| um.reveal(page << 16, K64));
    unlock(page, if shown { entry | SEEN } else { entry });
    if shown {
        count(SEEN_LATER, 1);
        count(NOW_SEEN, 1);
    } else if COUNTS[NOT_REVEALED].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{:#x}", page << 16),
            "lazy pages: a page the card is to read could not be shown to it"
        );
    }
}

pub(crate) fn want(at: usize, len: usize, who: Who) {
    asked(at, len);
    super::demand::want(at, len);
    want_as(at, len, who, false);
}

fn want_as(at: usize, len: usize, who: Who, skip_live_tex: bool) {
    if len == 0 || at >= SPACE.1 {
        return;
    }
    let skip_tex = skip_live_tex && hide_tex_pages();
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        let mut reclaimed_live = 0u64;
        let mut reclaimed_tiled = 0u64;
        if !skip_tex {
            if LIVE_TEX[word].load(Ordering::Relaxed) & mask != 0 {
                reclaimed_live = LIVE_TEX[word].fetch_and(!mask, Ordering::SeqCst) & mask;
            }
            if TILED_TEX[word].load(Ordering::Relaxed) & mask != 0 {
                reclaimed_tiled = TILED_TEX[word].fetch_and(!mask, Ordering::SeqCst) & mask;
            }
        }
        let reclaimed = reclaimed_live | reclaimed_tiled;
        if WANT[word].load(Ordering::Relaxed) & mask == mask && reclaimed == 0 {
            continue;
        }
        let mut new = mask & !WANT[word].fetch_or(mask, Ordering::SeqCst);
        if skip_tex {
            // Keep `WANT` sticky on live placed-texture and tiled-texture pages
            // so removing the texture restores eager visibility without
            // invalidating `ONWARD`, while skipping `reveal` while hidden.
            let hidden =
                LIVE_TEX[word].load(Ordering::SeqCst) | TILED_TEX[word].load(Ordering::SeqCst);
            new &= !hidden;
        } else if reclaimed != 0 {
            if reclaimed_live != 0 {
                REVEALED_AFTER_TEX.fetch_add(reclaimed_live.count_ones() as u64, Ordering::Relaxed);
            }
            if reclaimed_tiled != 0 {
                REVEALED_AFTER_TILED
                    .fetch_add(reclaimed_tiled.count_ones() as u64, Ordering::Relaxed);
            }
            new |= reclaimed;
        }
        while new != 0 {
            let page = word * 64 + new.trailing_zeros() as usize;
            if FIRST[page].load(Ordering::Relaxed) == 0 {
                FIRST[page].store(who as u8, Ordering::Relaxed);
            }
            reveal(page);
            new &= new - 1;
        }
    }
}

/// How far onward of a root view's address the card is taken to read, in
/// bytes: `VICTORY_ONWARD_MB`, 64 without it (1024 is what it was). With 64
/// the user saw all of a walk and a drive but the text of some signs, which
/// may have been missing before (run `play-20261203-210227`); with 16 more
/// flicker and wrong textures, and no figure better than with 64 (run
/// `play-20261203-211406`). Nine in
/// ten pages shown to the card at once lay in such a stretch, and half of
/// the shown pages of a drive, 1,578 a second, were unmapped again without
/// any reader having named them (run `play-20261203-205207`); each is a
/// `GEM_VA` call. The card reads zeros or what was there before in what
/// lies past the stretch and no one else wants.
fn onward() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("VICTORY_ONWARD_MB")
            .ok()
            .and_then(|mb| mb.trim().parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(CELL >> 20, 1024);
        tracing::info!(mb, "lazy pages: the card is taken to read this far onward of a root view's address");
        mb << 20
    })
}

pub(crate) fn want_onward(at: usize, who: Who) {
    want_onward_with(at, who, false, super::reach);
}

/// Like [`want_onward`], for a writable root UAV view: reclaims any hidden
/// texture pages (`LIVE_TEX`/`TILED_TEX`) across the full onward reach so a
/// shader write never lands on read-only `um->zero_bo` (`PERMISSION_FAULTS: 0x4`).
pub(crate) fn want_onward_writable(at: usize, who: Who) {
    want_onward_with(at, who, true, super::reach);
}

fn want_onward_with(at: usize, who: Who, writable: bool, reach_of: impl FnOnce(u64) -> u64) {
    if at >= SPACE.1 {
        return;
    }
    asked(at, CELL - at % CELL);
    super::demand::want_bounded(at);
    let cache = if writable { &ONWARD_WRITABLE } else { &ONWARD };
    let (word, bit) = ((at >> 16) / 64, 1u64 << ((at >> 16) % 64));
    if cache[word].load(Ordering::Acquire) & bit != 0 {
        return;
    }
    let epoch = SPAN_EPOCH.load(Ordering::SeqCst);
    let reached = reach_of(at as u64) as usize;
    // Cover the whole 64 KiB page's onward reach so a later unaligned address
    // in the same 64 KiB page (which shares this ONWARD bit) cannot miss the
    // trailing boundary page.
    let page_end = (at & !(K64 - 1)).saturating_add(K64);
    let limit = page_end.saturating_add(onward());
    let end = reached.min(limit);
    let total_len = end.saturating_sub(at).max(CELL - at % CELL);
    if writable {
        want_as(at, total_len, who, false);
    } else if hide_tex_pages() && is_hidden_tex(at >> 16) {
        // Root view literally begins inside a placed- or tiled-texture span:
        // reclaim its first cell explicitly, then skip hidden textures past it.
        let head = (CELL - at % CELL).min(total_len);
        want_as(at, head, who, false);
        if total_len > head {
            want_as(at + head, total_len - head, who, true);
        }
    } else {
        want_as(at, total_len, who, true);
    }
    // Never memoize when `reach` returned 0 (mirrors empty or span not yet
    // registered) or if spans changed concurrently.
    if reached > at && SPAN_EPOCH.load(Ordering::SeqCst) == epoch {
        cache[word].fetch_or(bit, Ordering::SeqCst);
        if SPAN_EPOCH.load(Ordering::SeqCst) != epoch {
            cache[word].fetch_and(!bit, Ordering::SeqCst);
        }
    }
}

fn clear_onward_range(start: usize, end: usize) {
    let start = start.min(SPACE.1);
    let end = end.min(SPACE.1);
    if start >= end {
        return;
    }
    let first = (start >> 16) / 64;
    let last = ((end - 1) >> 16) / 64;
    for word in first..=last.min(ONWARD.len() - 1) {
        if ONWARD[word].load(Ordering::Relaxed) != 0 {
            ONWARD[word].store(0, Ordering::SeqCst);
        }
        if ONWARD_WRITABLE[word].load(Ordering::Relaxed) != 0 {
            ONWARD_WRITABLE[word].store(0, Ordering::SeqCst);
        }
    }
}

/// Clears `ONWARD` memoization bits within `onward()` bytes before and across
/// a newly registered span `[at, at + len)`, so root views whose prior
/// `want_onward` stopped at the old span boundary will reveal the newly
/// adjacent span on next use.
pub(crate) fn span_added(at: usize, len: usize) {
    SPAN_EPOCH.fetch_add(1, Ordering::SeqCst);
    let start = at.min(SPACE.1).saturating_sub(onward());
    let end = at.saturating_add(len).min(SPACE.1);
    clear_onward_range(start, end);
}

fn marked(at: usize) -> bool {
    let cell = at / CELL;
    CELLS[cell / 64].load(Ordering::Acquire) & 1 << (cell % 64) != 0
}

fn mark(at: usize, len: usize) {
    for cell in at / CELL..(at + len).div_ceil(CELL) {
        let bit = 1 << (cell % 64);
        if CELLS[cell / 64].load(Ordering::Relaxed) & bit == 0 {
            CELLS[cell / 64].fetch_or(bit, Ordering::Release);
        }
    }
    ACTIVE.store(true, Ordering::Release);
}

fn lock(page: usize) -> u64 {
    let mut spins = 0u32;
    loop {
        let entry = TABLE[page].fetch_or(BUSY, Ordering::SeqCst);
        if entry & BUSY == 0 {
            return entry;
        }
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

fn unlock(page: usize, entry: u64) {
    TABLE[page].store(entry & !BUSY, Ordering::Release);
}

/// [`lock`] if nobody holds the page now. The mover and the retirer take
/// this: they hold other locks (the retirer the write watch's guards) that a
/// holder of the page may wait for.
fn try_lock(page: usize) -> Option<u64> {
    let entry = TABLE[page].fetch_or(BUSY, Ordering::AcqRel);
    (entry & BUSY == 0).then_some(entry)
}

fn kind(entry: u64) -> Kind {
    if entry & EAGER != 0 {
        Kind::Plain
    } else if entry & BOUND != 0 {
        if entry & REAL != 0 {
            Kind::Real
        } else {
            Kind::Pending
        }
    } else if entry & HELD != 0 {
        Kind::Hole
    } else {
        Kind::Plain
    }
}

fn index(entry: u64) -> u64 {
    (entry & !MOVING) >> INDEX
}

fn through(entry: u64, at: usize) -> Option<usize> {
    if entry & (BOUND | EAGER) != BOUND {
        return None;
    }
    let window = WINDOWS[(entry >> POOL) as usize & (POOLS - 1)].load(Ordering::Acquire);
    (window != 0).then(|| window + index(entry) as usize * K64 + (at & (K64 - 1)))
}

/// Waits until no move of the page is under way, for that page alone.
fn wait_moving(page: usize) {
    let waited = crate::clock::Instant::now();
    loop {
        let entry = TABLE[page].load(Ordering::Acquire);
        if entry & MOVING == 0 {
            break;
        }
        super::residency::wait_word(&TABLE[page], entry, "a first touch of title memory");
    }
    let us = waited.elapsed().as_micros() as u64;
    MOVING_WAIT_LONGEST_US.fetch_max(us, Ordering::Relaxed);
}

fn entry(at: usize) -> u64 {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return 0;
    }
    TABLE[at >> 16].load(Ordering::Acquire)
}

pub fn state(at: usize) -> Kind {
    kind(entry(at))
}

pub(crate) fn pending(at: usize) -> bool {
    state(at) == Kind::Pending
}

/// Whether any 64 KiB page in `[at, at + len)` is currently marked `MOVING`
/// in the lazy page table (lock-free atomic check so non-urgent passes can
/// defer rather than blocking on `wait_moving`).
pub(super) fn any_moving(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return false;
    }
    let first = at >> 16;
    let end = at.saturating_add(len).min(SPACE.1).div_ceil(K64);
    (first..end).any(|page| TABLE[page].load(Ordering::Relaxed) & MOVING != 0)
}

/// For a page never touched by the CPU at this address (pending and not
/// retired), whether the card has already been shown it (`SEEN`); `None` if
/// the CPU touched or retired it, or it is not lazily bound.
pub(super) fn untouched_seen(at: usize) -> Option<bool> {
    let e = entry(at);
    (e & (BOUND | EAGER | REAL | KEPT | ZAPPED) == BOUND).then_some(e & SEEN != 0)
}

pub(crate) fn touches(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return false;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    (at / CELL..end.div_ceil(CELL))
        .any(|cell| CELLS[cell / 64].load(Ordering::Relaxed) & 1 << (cell % 64) != 0)
}

pub(crate) fn run(at: usize, most: usize) -> (Piece, usize) {
    if most == 0 || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return (Piece::Plain, most);
    }
    let last = at.saturating_add(most).min(SPACE.1);
    if !marked(at) {
        let mut end = (at / CELL + 1) * CELL;
        while end < last && !marked(end) {
            end += CELL;
        }
        return (
            Piece::Plain,
            if end >= SPACE.1 {
                most
            } else {
                most.min(end - at)
            },
        );
    }
    let first = TABLE[at >> 16].load(Ordering::Acquire);
    let mut end = (at | (K64 - 1)) + 1;
    let next = |end: usize| TABLE[end >> 16].load(Ordering::Acquire);
    let piece = match (kind(first), through(first, at)) {
        (Kind::Pending | Kind::Real, Some(window)) => {
            while end < last && through(next(end), end) == Some(window + (end - at)) {
                end += K64;
            }
            Piece::Through(window)
        }
        (Kind::Hole, _) => {
            while end < last && kind(next(end)) == Kind::Hole {
                end += K64;
            }
            Piece::Hole
        }
        _ => {
            while end < last && marked(end) && {
                let e = next(end);
                kind(e) != Kind::Hole && through(e, end).is_none()
            } {
                end += K64;
            }
            Piece::Plain
        }
    };
    (piece, most.min(end - at))
}

pub fn linear(at: usize, len: usize) -> Option<usize> {
    match run(at, len) {
        (Piece::Through(window), n) if n == len && len != 0 => Some(window),
        _ => None,
    }
}

pub(crate) fn there(at: usize, len: usize) -> Option<bool> {
    if !touches(at, len) {
        return None;
    }
    let mut done = 0;
    while done < len {
        match run(at + done, len - done) {
            (Piece::Through(_), n) => done += n,
            (Piece::Hole, _) => return Some(false),
            (Piece::Plain, _) => return None,
        }
    }
    Some(true)
}

pub(crate) fn contiguous(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => n,
        _ => 0,
    }
}

pub(crate) fn touched_ahead(pages: u64) {
    count(AHEAD, pages);
}

pub fn bound(at: usize, len: usize) -> bool {
    there(at, len) == Some(true)
}

pub fn bound_run(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => {
            let mut done = n;
            while done < most {
                match run(at + done, most - done) {
                    (Piece::Through(_), n) => done += n,
                    _ => break,
                }
            }
            done
        }
        _ => 0,
    }
}

pub fn put(at: usize, data: &[u8]) -> bool {
    data.is_empty() || unsafe { crate::safecopy::copy(at as *mut u8, data.as_ptr(), data.len()) }
}

pub(crate) fn read_through(n: usize) {
    count(READ, n as u64);
}

pub(crate) fn wrote_through(n: usize) {
    count(WRITTEN, n as u64);
}

pub(crate) fn refused() {
    count(REFUSED, 1);
}

fn aligned(at: usize, len: usize) -> bool {
    (at | len) & (K64 - 1) == 0 && len != 0 && inside(at, len)
}

pub fn reserved(at: usize, len: usize) {
    if !aligned(at, len) {
        return;
    }
    mark(at, len);
    for page in at >> 16..(at + len) >> 16 {
        TABLE[page].fetch_or(HELD, Ordering::AcqRel);
    }
}

pub(super) fn released(at: usize, len: usize) {
    if len != 0 && at < SPACE.1 {
        SPAN_EPOCH.fetch_add(1, Ordering::SeqCst);
        clear_onward_range(at.saturating_sub(onward()), at.saturating_add(len));
    }
    if !ACTIVE.load(Ordering::Relaxed) || !aligned(at, len) || !touches(at, len) {
        return;
    }
    let mut left = 0u64;
    for page in at >> 16..(at + len) >> 16 {
        if TABLE[page].load(Ordering::Acquire) & BOUND != 0 {
            left += 1;
            unbind(page << 16, K64);
        }
        TABLE[page].fetch_and(BUSY, Ordering::AcqRel);
        WANT[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        ONWARD[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        ONWARD_WRITABLE[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        LIVE_TEX[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        TILED_TEX[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
    }
    if left != 0 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            len,
            pages = left,
            "lazy pages: a reservation freed with pages still mapped in it; they were unmapped"
        );
    }
}

pub fn eager(at: usize, len: usize, set: bool) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || !inside(at, len) || !touches(at, len) {
        return;
    }
    for page in at >> 16..(at + len).div_ceil(K64) {
        let entry = TABLE[page].load(Ordering::Acquire);
        if set && entry & HELD != 0 && entry & EAGER == 0 {
            TABLE[page].fetch_or(EAGER, Ordering::AcqRel);
        } else if !set && entry & EAGER != 0 {
            TABLE[page].fetch_and(!EAGER, Ordering::AcqRel);
        }
    }
}

/// Stack-backed page-lock buffer for runs up to 64 pages (4 MiB), avoiding a
/// heap allocation per 1-page tiled bind/unbind while preserving exact behavior
/// for larger runs.
enum LockedPages {
    Inline([u64; 64], usize),
    Heap(Vec<u64>),
}

impl LockedPages {
    fn from_iter(n: usize, mut f: impl FnMut(usize) -> u64) -> Self {
        if n <= 64 {
            let mut buf = [0u64; 64];
            for (k, slot) in buf[..n].iter_mut().enumerate() {
                *slot = f(k);
            }
            Self::Inline(buf, n)
        } else {
            Self::Heap((0..n).map(f).collect())
        }
    }

    fn lock_range(first: usize, pages: usize) -> Self {
        Self::from_iter(pages, |k| lock(first + k))
    }

    fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline(buf, n) => &buf[..*n],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

impl std::ops::Deref for LockedPages {
    type Target = [u64];

    fn deref(&self) -> &[u64] {
        self.as_slice()
    }
}

pub fn bind(id: u32, offset: u64, len: usize, at: usize) -> Option<bool> {
    if !aligned(at, len) || offset as usize & (K64 - 1) != 0 || id as usize >= POOLS {
        return None;
    }
    let first = at >> 16;
    let was = LockedPages::lock_range(first, len >> 16);
    if was.iter().any(|e| e & EAGER != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    mark(at, len);
    for (k, &e) in was.iter().enumerate() {
        if e & KEPT != 0 {
            unsafe {
                mem::VirtualFree(
                    (at + k * K64) as *mut c_void,
                    K64,
                    mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                )
            };
        }
    }
    let in_tiled = IN_TILED_MAPPING.with(|c| c.get());
    if !in_tiled {
        for page in first..first + was.len() {
            let (word, bit) = (page / 64, 1u64 << (page % 64));
            if TILED_TEX[word].load(Ordering::Relaxed) & bit != 0 {
                TILED_TEX[word].fetch_and(!bit, Ordering::SeqCst);
            }
        }
    }
    let hide_tex = hide_tex_pages();
    let kind = |k: usize| {
        let page = first + k;
        (
            was[k] & (BOUND | REAL) == BOUND | REAL,
            wanted(page) && !(hide_tex && is_hidden_tex(page)),
        )
    };
    let mut ok = true;
    let mut k = 0;
    while k < was.len() {
        let (touched, seen) = kind(k);
        let n = (k..was.len())
            .take_while(|&i| kind(i) == (touched, seen))
            .count();
        let (base, from) = (at + k * K64, offset + (k * K64) as u64);
        let protection = if touched { READ_WRITE } else { 0 } | if seen { 0 } else { HIDDEN };
        let shown = super::map(id, from, n * K64, base, protection);
        if shown {
            count(if seen { SEEN_AT_ONCE } else { NOT_SEEN }, n as u64);
            let now = crate::host::now_ms() as u32;
            for page in first + k..first + k + n {
                ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
                BOUND_AT[page].store(now, Ordering::Relaxed);
                if seen {
                    let who = FIRST[page].load(Ordering::Relaxed) as usize;
                    AT_ONCE_BY[who.min(WHO.len() - 1)].fetch_add(1, Ordering::Relaxed);
                } else if hide_tex && is_tiled_tex(page) {
                    SKIPPED_TILED_BINDS.fetch_add(1, Ordering::Relaxed);
                } else if hide_tex && is_live_tex(page) {
                    SKIPPED_TEX_BINDS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if !shown {
            super::unalias(base, n * K64);
        }
        if touched && shown {
            let mut old = 0;
            unsafe {
                mem::VirtualProtect(base as *const c_void, n * K64, mem::PAGE_READWRITE, &mut old);
            }
        }
        for i in 0..n {
            let e = was[k + i];
            let page_at = base + i * K64;
            if touched && !shown {
                unsafe {
                    mem::VirtualFree(
                        page_at as *mut c_void,
                        K64,
                        mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                    );
                }
            }
            if e & (BOUND | SEEN) == BOUND | SEEN {
                uncount(NOW_SEEN);
            }
            let now = if shown {
                if e & BOUND == 0 {
                    count(NOW_BOUND, 1);
                }
                if seen {
                    count(NOW_SEEN, 1);
                }
                e & (HELD | REAL | MOVING)
                    | BOUND
                    | if seen { SEEN } else { 0 }
                    | (id as u64) << POOL
                    | ((from >> 16) + i as u64) << INDEX
            } else {
                if e & BOUND != 0 {
                    uncount(NOW_BOUND);
                }
                if touched {
                    uncount(NOW_REAL);
                }
                e & HELD
            };
            unlock(first + k + i, now);
        }
        ok &= shown;
        k += n;
    }
    count(BINDS, was.len() as u64);
    Some(ok)
}

/// Binds a committed non-placeholder region `[at, at + len)` (e.g. pool `1w`
/// from `xmem::back`) eagerly on the GPU (`SEEN = 1`, zero risk of missing a
/// GPU mirror mapping) while keeping CPU mappings lazy via `PAGE_NOACCESS` +
/// VEH so individual 2 MiB chunks can be promoted from GTT to 2 MiB VRAM
/// atomically on demand.
pub fn bind_committed(id: u32, offset: u64, len: usize, at: usize) -> Option<bool> {
    if !aligned(at, len) || offset as usize & (K64 - 1) != 0 || id as usize >= POOLS {
        return None;
    }
    crate::watch::install();
    let first = at >> 16;
    let pages = len >> 16;
    let was: Vec<u64> = (first..first + pages).map(lock).collect();
    if was.iter().any(|&e| e & (HELD | BOUND | EAGER) != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    let mut old = 0;
    let guarded = unsafe {
        mem::VirtualProtect(at as *const c_void, len, mem::PAGE_NOACCESS, &mut old) != 0
    };
    if !guarded {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return Some(false);
    }
    // Map eagerly into GPU mirrors (protection = 0: no CPU map, no HIDDEN).
    let shown = super::map(id, offset, len, at, 0);
    if !shown {
        unsafe {
            mem::VirtualProtect(at as *const c_void, len, old, &mut old);
        }
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return Some(false);
    }
    mark(at, len);
    let now_ms = crate::host::now_ms() as u32;
    for (k, &e) in was.iter().enumerate() {
        let page = first + k;
        BOUND_AT[page].store(now_ms, Ordering::Relaxed);
        let entry = (e & MOVING)
            | BOUND
            | SEEN
            | (id as u64) << POOL
            | ((offset >> 16) + k as u64) << INDEX;
        unlock(page, entry);
    }
    count(BINDS, pages as u64);
    count(NOW_BOUND, pages as u64);
    count(NOW_SEEN, pages as u64);
    count(SEEN_AT_ONCE, pages as u64);
    Some(true)
}

pub fn unbind(at: usize, len: usize) -> Option<bool> {
    if !aligned(at, len) {
        return None;
    }
    let first = at >> 16;
    let was = LockedPages::lock_range(first, len >> 16);
    if !was.iter().any(|e| e & BOUND != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    let mut ok = super::unalias(at, len);
    let in_tiled = IN_TILED_MAPPING.with(|c| c.get());
    for (k, &e) in was.iter().enumerate() {
        let page = first + k;
        if !in_tiled {
            let (word, bit) = (page / 64, 1u64 << (page % 64));
            if TILED_TEX[word].load(Ordering::Relaxed) & bit != 0 {
                TILED_TEX[word].fetch_and(!bit, Ordering::SeqCst);
            }
        }
        if e & BOUND != 0 {
            uncount(NOW_BOUND);
            count(UNBINDS, 1);
        }
        if e & (BOUND | SEEN) == BOUND | SEEN {
            uncount(NOW_SEEN);
            let how = if ASKED[page / 64].load(Ordering::Relaxed) & 1 << (page % 64) != 0 {
                0
            } else if e & (REAL | KEPT) != 0 {
                1
            } else {
                2
            };
            UNMAPPED[how].fetch_add(1, Ordering::Relaxed);
            let age = (crate::host::now_ms() as u32).wrapping_sub(BOUND_AT[page].load(Ordering::Relaxed));
            let band = if age < 15 { 3 } else if age < 1000 { 4 } else { 5 };
            UNMAPPED[band].fetch_add(1, Ordering::Relaxed);
        }
        if e & (BOUND | REAL) == BOUND | REAL {
            uncount(NOW_REAL);
        }
        if e & BOUND != 0 && e & (REAL | KEPT) != 0 {
            let flags = if e & HELD != 0 {
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER
            } else {
                mem::MEM_DECOMMIT
            };
            ok &= unsafe { mem::VirtualFree((at + k * K64) as *mut c_void, K64, flags) } != 0;
        }
        unlock(first + k, e & (HELD | EAGER | MOVING));
    }
    Some(ok)
}

fn reserve(base: usize) -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let commit = || unsafe {
        mem::VirtualAlloc2(
            GetCurrentProcess(),
            base as *const c_void,
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER,
            mem::PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize
            == base
    };
    commit() || {
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                K64,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        commit()
    }
}

/// Since the last line: pages made ([`make`]), nanoseconds waiting for the
/// memory's lock (`Um::state`, which the residency holds across a batch's
/// call of the driver) and the longest such wait, nanoseconds in the
/// driver's mapping call and the longest.
static MAKE_TIMES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// [`MAKE_TIMES`], taken.
pub(crate) fn make_times() -> [u64; 5] {
    std::array::from_fn(|i| MAKE_TIMES[i].swap(0, Ordering::Relaxed))
}

fn reserve_committed(base: usize) -> bool {
    unsafe {
        !mem::VirtualAlloc(
            base as *const c_void,
            K64,
            mem::MEM_COMMIT,
            mem::PAGE_NOACCESS,
        )
        .is_null()
    }
}

fn pool_handle(id: usize) -> Option<(u64, usize)> {
    if id >= POOLS {
        return None;
    }
    let memory = MEMORIES[id].load(Ordering::Acquire);
    let window = WINDOWS[id].load(Ordering::Acquire);
    let paged = PAGED[id].load(Ordering::Acquire);
    if paged {
        (window != 0).then_some((memory, window))
    } else {
        (memory != 0).then_some((memory, 0))
    }
}

fn make(entry: u64, base: usize) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let id = (entry >> POOL) as usize & (POOLS - 1);
    let began = crate::clock::Instant::now();
    // Hold WARMING shared so `pool_closing` cannot free the pool's Vulkan memory
    // or window while `show_as` runs, without blocking behind `um.state()` during
    // residency page moves.
    let _live = WARMING.read().unwrap_or_else(|e| e.into_inner());
    let waited = began.elapsed().as_nanos() as u64;
    MAKE_TIMES[0].fetch_add(1, Ordering::Relaxed);
    MAKE_TIMES[1].fetch_add(waited, Ordering::Relaxed);
    MAKE_TIMES[2].fetch_max(waited, Ordering::Relaxed);
    let Some(memory) = pool_handle(id) else {
        return false;
    };
    let placeholder = entry & HELD != 0;
    if !(if placeholder {
        reserve(base)
    } else {
        reserve_committed(base)
    }) {
        return false;
    }
    let protection = READ_WRITE | if entry & SEEN == 0 { HIDDEN } else { 0 };
    let began = crate::clock::Instant::now();
    let shown = um.show_as(memory, index(entry) * K64 as u64, K64, base, protection);
    let took = began.elapsed().as_nanos() as u64;
    MAKE_TIMES[3].fetch_add(took, Ordering::Relaxed);
    MAKE_TIMES[4].fetch_max(took, Ordering::Relaxed);
    drop(_live);
    if !shown {
        unsafe {
            if placeholder {
                mem::VirtualFree(
                    base as *mut c_void,
                    K64,
                    mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                );
            } else {
                let mut old = 0;
                mem::VirtualProtect(base as *const c_void, K64, mem::PAGE_NOACCESS, &mut old);
            }
        }
        return false;
    }
    let mut old = 0;
    unsafe { mem::VirtualProtect(base as *const c_void, K64, mem::PAGE_READWRITE, &mut old) };
    true
}

/// Outcome of [`moving_begin_for`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Begin {
    Begun,
    NotBound,
    Busy,
}

/// Atomically transitions every 64 KiB page of a contiguous committed 2 MiB
/// chunk (`[first_at, first_at + pages * 64 KiB)`) into `MOVING`, decommitting
/// the whole chunk once if any page was CPU-mapped (`KEPT`). All-or-nothing:
/// if any page is busy or still `REAL`, zero pages are modified or decommitted.
pub(super) fn moving_begin_chunk(first_at: usize, pages: usize, pool_id: usize) -> Begin {
    if pages == 0 || first_at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return Begin::NotBound;
    }
    let first = first_at >> 16;
    if first + pages > PAGES {
        return Begin::NotBound;
    }
    let mut entries = Vec::with_capacity(pages);
    for k in 0..pages {
        let Some(entry) = try_lock(first + k) else {
            for (j, &e) in entries.iter().enumerate() {
                unlock(first + j, e);
            }
            return Begin::Busy;
        };
        entries.push(entry);
    }
    for &e in &entries {
        if e & BOUND == 0 || ((e >> POOL) as usize & (POOLS - 1)) != pool_id {
            for (j, &entry) in entries.iter().enumerate() {
                unlock(first + j, entry);
            }
            return Begin::NotBound;
        }
        if e & (EAGER | REAL) != 0 {
            for (j, &entry) in entries.iter().enumerate() {
                unlock(first + j, entry);
            }
            return Begin::Busy;
        }
    }
    let any_kept = entries.iter().any(|&e| e & KEPT != 0);
    if any_kept
        && unsafe {
            mem::VirtualFree(
                first_at as *mut c_void,
                pages * K64,
                mem::MEM_DECOMMIT,
            )
        } == 0
    {
        for (j, &entry) in entries.iter().enumerate() {
            unlock(first + j, entry);
        }
        return Begin::Busy;
    }
    for (j, &e) in entries.iter().enumerate() {
        let next = if any_kept {
            (e & !KEPT) | ZAPPED
        } else {
            e
        };
        unlock(first + j, next | MOVING);
    }
    Begin::Begun
}

/// Like [`moving_begin`], checking that `at` is still bound to `pool_id` and
/// supporting both placeholder (`HELD != 0`) and committed (`HELD == 0`) lazy
/// bindings.
pub(super) fn moving_begin_for(at: usize, pool_id: usize) -> Begin {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return Begin::NotBound;
    }
    let page = at >> 16;
    let Some(entry) = try_lock(page) else {
        return Begin::Busy;
    };
    if entry & BOUND == 0 || ((entry >> POOL) as usize & (POOLS - 1)) != pool_id {
        unlock(page, entry);
        return Begin::NotBound;
    }
    if entry & (EAGER | REAL) != 0 {
        unlock(page, entry);
        return Begin::Busy;
    }
    if entry & KEPT != 0 {
        let flags = if entry & HELD != 0 {
            mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER
        } else {
            mem::MEM_DECOMMIT
        };
        if unsafe { mem::VirtualFree((page << 16) as *mut c_void, K64, flags) } == 0 {
            unlock(page, entry);
            return Begin::Busy;
        }
    }
    let entry = if entry & KEPT != 0 {
        (entry & !KEPT) | ZAPPED
    } else {
        entry
    };
    unlock(page, entry | MOVING);
    Begin::Begun
}

/// Marks the view of a pool page at title address `at` for a move of the
/// page: whether it is lazily bound and kept off the CPU (never touched, or
/// retired). A first touch then waits until [`moving_end`]. A retired view
/// loses its mapping here, which shows the frame the page leaves: the frame
/// is given back after the move, and nothing of the title's may still reach
/// it; the view is made again at its next touch (`ZAPPED`), on the page's
/// frame of then.
pub(super) fn moving_begin(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let Some(entry) = try_lock(page) else {
        return false;
    };
    if entry & (BOUND | EAGER | REAL) != BOUND {
        unlock(page, entry);
        return false;
    }
    if entry & KEPT != 0
        && unsafe {
            mem::VirtualFree(
                (page << 16) as *mut c_void,
                K64,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        } == 0
    {
        unlock(page, entry);
        return false;
    }
    let entry = if entry & KEPT != 0 {
        (entry & !KEPT) | ZAPPED
    } else {
        entry
    };
    unlock(page, entry | MOVING);
    true
}

/// Whether the view at `at` is marked for a move ([`moving_begin`]).
pub(super) fn is_moving(at: usize) -> bool {
    entry(at) & MOVING != 0
}

/// Ends the move of the view at `at`, and wakes what waits for it.
pub(super) fn moving_end(at: usize) {
    use windows_sys::Win32::System::Threading::WakeByAddressAll;
    if at >= SPACE.1 {
        return;
    }
    let page = at >> 16;
    let entry = lock(page);
    unlock(page, entry & !MOVING);
    // SAFETY: the address of a static.
    unsafe { WakeByAddressAll(TABLE[page].as_ptr().cast()) };
}

/// Since the last frame line, the longest the CPU waited for the move of a
/// page it touched ([`moving_begin`]), in microseconds.
pub(crate) static MOVING_WAIT_LONGEST_US: AtomicU64 = AtomicU64::new(0);

/// Materializes a contiguous multi-page chunk (e.g. a 2 MiB `1w` demand chunk)
/// in one exact-offset `mmap(..., PROT_NONE)` call, unlocking only the faulting
/// 64 KiB page (`REAL`) while marking its sibling pages `KEPT` (`PAGE_NOACCESS`)
/// so subsequent faults in the chunk take the 1-syscall `VirtualProtect` fast
/// path with zero race window on write-watch guards.
fn materialize_chunk(page: usize, id: usize, grain: usize, hint_idx: usize) -> bool {
    let grain_pages = grain >> 16;
    let within = hint_idx % grain_pages;
    if page < within {
        return false;
    }
    let first_page = page - within;
    let pool_pages = (SIZES[id].load(Ordering::Acquire) >> 16) as usize;
    let chunk_first_idx = hint_idx - within;
    let chunk_pages = grain_pages.min(pool_pages.saturating_sub(chunk_first_idx));
    if chunk_pages == 0 || first_page + chunk_pages > PAGES {
        return false;
    }
    let mut entries = Vec::with_capacity(chunk_pages);
    loop {
        entries.clear();
        for k in 0..chunk_pages {
            entries.push(lock(first_page + k));
        }
        if let Some(k) = entries.iter().position(|&e| e & MOVING != 0) {
            for (j, &e) in entries.iter().enumerate() {
                unlock(first_page + j, e);
            }
            wait_moving(first_page + k);
            continue;
        }
        let ep = entries[within];
        if ep & (BOUND | EAGER) != BOUND || ((ep >> POOL) as usize & (POOLS - 1)) != id {
            for (j, &e) in entries.iter().enumerate() {
                unlock(first_page + j, e);
            }
            return false;
        }
        if ep & REAL != 0 {
            for (j, &e) in entries.iter().enumerate() {
                unlock(first_page + j, e);
            }
            return true;
        }
        if ep & KEPT != 0 {
            let mut old = 0;
            let made = unsafe {
                mem::VirtualProtect(
                    (page << 16) as *const c_void,
                    K64,
                    mem::PAGE_READWRITE,
                    &mut old,
                ) != 0
            };
            for (j, &e) in entries.iter().enumerate() {
                let next = if j == within && made {
                    (e | REAL) & !(KEPT | ZAPPED)
                } else {
                    e
                };
                unlock(first_page + j, next);
            }
            if made {
                count(NOW_REAL, 1);
                super::residency::touched(page << 16);
            }
            return made;
        }
        let Some(um) = get() else {
            for (j, &e) in entries.iter().enumerate() {
                unlock(first_page + j, e);
            }
            return false;
        };
        let chunk_base = first_page << 16;
        let chunk_bytes = chunk_pages * K64;
        let chunk_offset = (chunk_first_idx as u64) * K64 as u64;
        let committed = if entries.iter().any(|&e| e & ZAPPED != 0) {
            unsafe {
                !mem::VirtualAlloc(
                    chunk_base as *const c_void,
                    chunk_bytes,
                    mem::MEM_COMMIT,
                    mem::PAGE_NOACCESS,
                )
                .is_null()
            }
        } else {
            true
        };
        let mut made = false;
        if committed {
            let began = crate::clock::Instant::now();
            let _live = WARMING.read().unwrap_or_else(|e| e.into_inner());
            let waited = began.elapsed().as_nanos() as u64;
            MAKE_TIMES[0].fetch_add(1, Ordering::Relaxed);
            MAKE_TIMES[1].fetch_add(waited, Ordering::Relaxed);
            MAKE_TIMES[2].fetch_max(waited, Ordering::Relaxed);
            if let Some(memory) = pool_handle(id) {
                let protection = NOACCESS | if ep & SEEN == 0 { HIDDEN } else { 0 };
                let began = crate::clock::Instant::now();
                let shown = um.show_as(memory, chunk_offset, chunk_bytes, chunk_base, protection);
                let took = began.elapsed().as_nanos() as u64;
                MAKE_TIMES[3].fetch_add(took, Ordering::Relaxed);
                MAKE_TIMES[4].fetch_max(took, Ordering::Relaxed);
                drop(_live);
                if shown {
                    let mut old = 0;
                    made = unsafe {
                        mem::VirtualProtect(
                            (page << 16) as *const c_void,
                            K64,
                            mem::PAGE_READWRITE,
                            &mut old,
                        ) != 0
                    };
                }
            }
        }
        for (j, &e) in entries.iter().enumerate() {
            let next = if made {
                if j == within {
                    (e | REAL) & !(KEPT | ZAPPED)
                } else if e & BOUND != 0 && ((e >> POOL) as usize & (POOLS - 1)) == id {
                    (e | KEPT) & !(REAL | ZAPPED)
                } else {
                    e
                }
            } else {
                e
            };
            unlock(first_page + j, next);
        }
        if made {
            count(NOW_REAL, 1);
            super::residency::touched(page << 16);
        } else if COUNTS[NOT_MADE].fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                at = format_args!("{:#x}", page << 16),
                error = %std::io::Error::last_os_error(),
                "lazy pages: a 2 MiB demand chunk the title touched could not be mapped at its address"
            );
        }
        return made;
    }
}

pub(crate) fn materialize(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let entry = loop {
        let entry = lock(page);
        if entry & (BOUND | EAGER) != BOUND {
            unlock(page, entry);
            return false;
        }
        if entry & REAL != 0 {
            unlock(page, entry);
            return true;
        }
        if entry & MOVING == 0 {
            break entry;
        }
        unlock(page, entry);
        wait_moving(page);
    };
    if entry & (KEPT | HELD) == 0 {
        let id = (entry >> POOL) as usize & (POOLS - 1);
        let grain = GRAINS[id].load(Ordering::Acquire);
        if grain > K64 {
            let idx = index(entry) as usize;
            unlock(page, entry);
            return materialize_chunk(page, id, grain, idx);
        }
    }
    super::residency::reaching(at);
    // A retired view gets its access back; one whose mapping a move took
    // ([`moving_begin`]) is made again, as one never touched.
    let made = if entry & KEPT != 0 {
        let mut old = 0;
        unsafe {
            mem::VirtualProtect((page << 16) as *const c_void, K64, mem::PAGE_READWRITE, &mut old)
                != 0
        }
    } else {
        make(entry, page << 16)
    };
    unlock(
        page,
        if made {
            (entry | REAL) & !(KEPT | ZAPPED)
        } else {
            entry
        },
    );
    if made {
        count(NOW_REAL, 1);
        super::residency::touched(at);
    } else if COUNTS[NOT_MADE].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            error = %std::io::Error::last_os_error(),
            "lazy pages: a page the title touched could not be mapped at its address"
        );
    }
    made
}

pub(crate) fn retire(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let Some(entry) = try_lock(page) else {
        return false;
    };
    if entry & (BOUND | REAL | EAGER) != BOUND | REAL {
        unlock(page, entry);
        return false;
    }
    TABLE[page].store((entry & !REAL) | KEPT | BUSY, Ordering::Release);
    let mut old = 0;
    let kept = unsafe {
        mem::VirtualProtect((page << 16) as *const c_void, K64, mem::PAGE_NOACCESS, &mut old)
    } != 0;
    unlock(page, if kept { (entry & !REAL) | KEPT } else { entry });
    if kept {
        uncount(NOW_REAL);
        count(RETIRED, 1);
    }
    kept
}

pub(crate) fn each_pending(at: usize, len: usize, mut f: impl FnMut(usize)) {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut page = at & !(K64 - 1);
    while page < end {
        if !marked(page) {
            page = (page / CELL + 1) * CELL;
            continue;
        }
        if kind(TABLE[page >> 16].load(Ordering::Acquire)) == Kind::Pending {
            f(page);
        }
        page += K64;
    }
}

pub(crate) fn for_kernel(n: u64) {
    count(FOR_KERNEL, n);
}

fn image() -> (usize, usize) {
    static RANGE: OnceLock<(usize, usize)> = OnceLock::new();
    *RANGE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        if base == 0 {
            return (0, 0);
        }
        let size = unsafe {
            let header = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
            ((header + 0x50) as *const u32).read_unaligned() as usize
        };
        (base, base + size)
    })
}

pub(crate) fn touched(rip: usize) {
    let (base, end) = image();
    let ours = (base..end).contains(&rip);
    count(if ours { BY_US } else { BY_TITLE }, 1);
    if rip == 0 {
        return;
    }
    let key = if ours { rip - base } else { rip | 1 << 63 };
    for probe in 0..SITES {
        let slot = ((key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) + probe) % SITES;
        let held = SITE[slot]
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .unwrap_or_else(|held| held);
        if held == 0 || held == key {
            SITE_HITS[slot].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

pub(super) fn pool_opened(id: usize, memory: u64, paged: bool, window: usize, bytes: u64) {
    pool_opened_grain(id, memory, paged, window, bytes, K64);
}

pub(super) fn pool_opened_grain(
    id: usize,
    memory: u64,
    paged: bool,
    window: usize,
    bytes: u64,
    grain: usize,
) {
    if id < POOLS {
        PAGED[id].store(paged, Ordering::Relaxed);
        GRAINS[id].store(grain.max(K64), Ordering::Release);
        SIZES[id].store(bytes, Ordering::Release);
        WINDOWS[id].store(window, Ordering::Release);
        MEMORIES[id].store(memory, Ordering::Release);
    }
}

pub(super) struct Closed(#[allow(dead_code)] Option<std::sync::RwLockWriteGuard<'static, ()>>);

pub(super) fn warming_read() -> std::sync::RwLockReadGuard<'static, ()> {
    WARMING.read().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn pool_closing(id: usize) -> Closed {
    if id >= POOLS {
        return Closed(None);
    }
    MEMORIES[id].store(0, Ordering::Release);
    WINDOWS[id].store(0, Ordering::Release);
    SIZES[id].store(0, Ordering::Release);
    GRAINS[id].store(K64, Ordering::Release);
    PAGED[id].store(false, Ordering::Release);
    WARMED[id].swap(0, Ordering::AcqRel);
    Closed(Some(WARMING.write().unwrap_or_else(|e| e.into_inner())))
}

pub fn warm_pool(id: u32) {
    const STEP: usize = 256;
    static TURN: AtomicU64 = AtomicU64::new(1);
    let id = id as usize;
    if id >= POOLS {
        return;
    }
    let (window, bytes) = (
        WINDOWS[id].load(Ordering::Acquire),
        SIZES[id].load(Ordering::Acquire) as usize,
    );
    if window == 0 || bytes == 0 {
        return;
    }
    let turn = TURN.fetch_add(1, Ordering::Relaxed);
    WARMED[id].store(turn, Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("pool warm".into())
        .spawn(move || {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            };
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            let started = crate::clock::Instant::now();
            let mut at = 0;
            while at < bytes {
                let warming = WARMING.read().unwrap_or_else(|e| e.into_inner());
                if WARMED[id].load(Ordering::Acquire) != turn {
                    return;
                }
                let end = (at + STEP * K64).min(bytes);
                while at < end {
                    unsafe { ((window + at) as *const u8).read_volatile() };
                    at += K64;
                }
                drop(warming);
            }
            count(WARM, (bytes >> 20) as u64);
            tracing::info!(
                id,
                mb = bytes >> 20,
                ms = started.elapsed().as_millis() as u64,
                "lazy pages: a pool's window touched whole, ahead of its first use"
            );
        });
    if spawned.is_err() {
        WARMED[id].store(0, Ordering::Release);
    }
}

pub(super) fn line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let mut sites: Vec<(u64, usize)> = SITE
        .iter()
        .zip(&SITE_HITS)
        .map(|(site, hits)| (hits.load(Ordering::Relaxed), site.load(Ordering::Relaxed)))
        .filter(|&(hits, site)| hits != 0 && site != 0)
        .collect();
    sites.sort_unstable_by(|a, b| b.cmp(a));
    let mut from = String::new();
    for (hits, site) in sites.into_iter().take(12) {
        if site >> 63 != 0 {
            let _ = write!(from, " title {:#x}={hits}", site & !(1 << 63));
        } else {
            let _ = write!(from, " exe+{site:#x}={hits}");
        }
    }
    let u: Vec<u64> = UNMAPPED.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let mut by = String::new();
    for (who, pages) in WHO.iter().zip(&AT_ONCE_BY) {
        let pages = pages.load(Ordering::Relaxed);
        if pages != 0 {
            let _ = write!(by, " {who}={pages}");
        }
    }
    let skipped_tex = SKIPPED_TEX_BINDS.load(Ordering::Relaxed);
    let skipped_tiled = SKIPPED_TILED_BINDS.load(Ordering::Relaxed);
    let reclaimed_tex = REVEALED_AFTER_TEX.load(Ordering::Relaxed);
    let reclaimed_tiled = REVEALED_AFTER_TILED.load(Ordering::Relaxed);
    let ended_tex = REVEALED_ON_TEX_END.load(Ordering::Relaxed);
    let card = format!(
        "; {} of the mapped shown to the card, since the start {} at once, {} not ({skipped_tex} live placed textures, {skipped_tiled} tiled mappings, {reclaimed_tex} placed + {reclaimed_tiled} tiled reclaimed by buffers, {ended_tex} revealed on tex end), {} of those when first read; of the shown ones unmapped since the start {} were asked for while mapped, {} only touched by the processor, {} neither, and {} were mapped under 15 ms, {} under a second, {} longer; shown at once by who first wanted the address:{by}",
        n[NOW_SEEN], n[SEEN_AT_ONCE], n[NOT_SEEN], n[SEEN_LATER], u[0], u[1], u[2], u[3], u[4], u[5]
    );
    Some(format!(
        "lazy pages: {} mapped in the table, {} of them at the title's address{card}; since the start {} mappings and {} unmappings, {} pages touched by the title, {} by us, {} beside those, {} for the kernel ({} failed); {} MiB read and {} MiB written through pool windows, {} copies stopped at an unmapped page; {} MiB of windows touched ahead; touched from:{from}",
        n[NOW_BOUND],
        n[NOW_REAL],
        n[BINDS],
        n[UNBINDS],
        n[BY_TITLE],
        n[BY_US],
        n[AHEAD],
        n[FOR_KERNEL],
        n[NOT_MADE],
        n[READ] >> 20,
        n[WRITTEN] >> 20,
        n[REFUSED],
        n[WARM]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clear_test_bits(start: usize, len: usize) {
        let first = start >> 16;
        let last = (start + len - 1) >> 16;
        for page in first..=last {
            let mask = !(1u64 << (page % 64));
            WANT[page / 64].fetch_and(mask, Ordering::SeqCst);
            ONWARD[page / 64].fetch_and(mask, Ordering::SeqCst);
            ONWARD_WRITABLE[page / 64].fetch_and(mask, Ordering::SeqCst);
            LIVE_TEX[page / 64].fetch_and(mask, Ordering::SeqCst);
            TILED_TEX[page / 64].fetch_and(mask, Ordering::SeqCst);
            TEX_PAGES[page].store(0, Ordering::SeqCst);
        }
    }

    fn wanted(addr: usize) -> bool {
        let page = addr >> 16;
        WANT[page / 64].load(Ordering::Acquire) & (1u64 << (page % 64)) != 0
    }

    fn onward_cached(addr: usize) -> bool {
        let page = addr >> 16;
        ONWARD[page / 64].load(Ordering::Acquire) & (1u64 << (page % 64)) != 0
    }

    #[test]
    fn want_onward_does_not_memoize_when_reach_is_zero() {
        let base = SPACE.1 - (384 << 20);
        let span = onward() + 2 * CELL;
        clear_test_bits(base, span);
        want_onward_with(base, Who::Root, false, |_| 0);
        assert!(!onward_cached(base));
        assert!(wanted(base));
        // Once reach reports the span, the whole onward range is marked and memoized.
        want_onward_with(base, Who::Root, false, |_| (base + span) as u64);
        assert!(onward_cached(base));
        assert!(wanted(base + onward()));
        clear_test_bits(base, span);
    }

    #[test]
    fn want_onward_covers_trailing_boundary_page_for_same_64k_page() {
        let base = SPACE.1 - (320 << 20);
        let span = onward() + 2 * K64;
        clear_test_bits(base, span);
        // Unaligned call at base + 0 covers through (base + K64) + onward(),
        // including the boundary page that base + 0xF000 + onward() lands in.
        want_onward_with(base, Who::Root, false, |_| (base + span) as u64);
        assert!(onward_cached(base));
        assert!(wanted(base + onward()));
        assert!(wanted(base + 0xF000 + onward() - 1));
        clear_test_bits(base, span);
    }

    #[test]
    fn want_onward_does_not_poison_on_concurrent_span_added() {
        let base = SPACE.1 - (256 << 20);
        let span = onward() + 2 * CELL;
        clear_test_bits(base, span);
        // Simulate a span arriving between reading `reach` and memoizing `ONWARD`.
        want_onward_with(base, Who::Root, false, |_| {
            let old_end = (base + CELL) as u64;
            span_added(base + CELL, CELL);
            old_end
        });
        assert!(!onward_cached(base));
        // Next call sees the expanded span and reveals it.
        want_onward_with(base, Who::Root, false, |_| (base + 2 * CELL) as u64);
        assert!(onward_cached(base));
        assert!(wanted(base + CELL));
        clear_test_bits(base, span);
    }

    #[test]
    fn released_and_span_added_invalidate_prior_onward_bits() {
        let base = SPACE.1 - (192 << 20);
        let gap = base + CELL;
        let span = 3 * CELL;
        clear_test_bits(base, span);
        want_onward_with(base, Who::Root, false, |_| (base + 2 * CELL) as u64);
        assert!(onward_cached(base));
        // Releasing a later span within `onward()` clears the earlier page's ONWARD bit.
        released(gap, CELL);
        assert!(!onward_cached(base));
        // Re-memoize, then verify `span_added` covering `[base - CELL, gap + CELL)` also clears it.
        want_onward_with(base, Who::Root, false, |_| (base + CELL) as u64);
        assert!(onward_cached(base));
        span_added(base - CELL, 3 * CELL);
        assert!(!onward_cached(base));
        clear_test_bits(base, span);
    }

    #[test]
    fn live_placed_texture_pages_keep_sticky_want_and_reclaim_on_explicit_want() {
        let base = SPACE.1 - (128 << 20);
        let span = 2 * CELL;
        clear_test_bits(base, span);
        // Placed texture spanning partial boundary pages + two whole interior 64 KiB pages.
        let tex_start = (base + 2 * K64 + 0x1000) as u64;
        let tex_end = (base + 5 * K64 + 0x2000) as u64;
        // Pre-existing sticky WANT on the interior pages stays set when the texture arrives.
        want(base, 6 * K64, Who::Buffer);
        assert!(wanted(base + 3 * K64));
        tex_span(tex_start, tex_end, true);
        // Boundary pages stay untouched; whole interior pages [3*K64, 5*K64) are LIVE_TEX
        // while keeping sticky WANT=1 so removing the texture restores visibility cleanly.
        assert!(wanted(base + 2 * K64));
        assert!(!is_live_tex((base + 2 * K64) >> 16));
        assert!(is_live_tex((base + 3 * K64) >> 16));
        assert!(is_live_tex((base + 4 * K64) >> 16));
        assert!(wanted(base + 3 * K64));
        assert!(wanted(base + 4 * K64));
        assert!(!is_live_tex((base + 5 * K64) >> 16));
        // Clear WANT and verify speculative want_onward stamps sticky WANT without clearing LIVE_TEX.
        clear_test_bits(base, span);
        tex_span(tex_start, tex_end, true);
        want_onward_with(base, Who::Root, false, |_| (base + span) as u64);
        assert!(wanted(base));
        assert!(wanted(base + 3 * K64));
        assert!(wanted(base + 4 * K64));
        assert!(wanted(base + 5 * K64));
        assert!(is_live_tex((base + 3 * K64) >> 16));
        assert!(is_live_tex((base + 4 * K64) >> 16));
        // An explicit buffer want reclaims LIVE_TEX even though WANT is already 1!
        let before_reclaimed = REVEALED_AFTER_TEX.load(Ordering::Relaxed);
        want(base + 3 * K64, K64, Who::Record);
        assert!(!is_live_tex((base + 3 * K64) >> 16));
        assert!(REVEALED_AFTER_TEX.load(Ordering::Relaxed) > before_reclaimed);
        assert!(wanted(base + 3 * K64));
        assert!(is_live_tex((base + 4 * K64) >> 16));
        // Removing the placed texture clears the remaining interior page while WANT stays 1.
        tex_span(tex_start, tex_end, false);
        assert!(!is_live_tex((base + 4 * K64) >> 16));
        assert!(wanted(base + 4 * K64));
        clear_test_bits(base, span);
    }

    #[test]
    fn tiled_mapping_pages_hide_from_want_onward_and_reclaim_on_explicit_want() {
        let base = SPACE.1 - (64 << 20);
        let span = 4 * K64;
        clear_test_bits(base, span);
        // Pre-existing sticky WANT across the tiled heap range.
        want(base, span, Who::Buffer);
        assert!(will_show(base, span));
        // Synchronous CopyPageMappingsBatchX(from != 0) marks TILED_TEX so will_show becomes false.
        tiled_pages(base, span, true);
        assert!(!will_show(base, span));
        assert!(is_tiled_tex(base >> 16));
        // An explicit buffer want on page 1 reclaims it immediately even before bind runs.
        let before = REVEALED_AFTER_TILED.load(Ordering::Relaxed);
        want(base + K64, K64, Who::Record);
        assert!(!is_tiled_tex((base + K64) >> 16));
        assert!(REVEALED_AFTER_TILED.load(Ordering::Relaxed) > before);
        assert!(will_show(base, span));
        assert!(!will_show(base, K64));
        assert!(will_show(base + K64, K64));
        // Speculative want_onward starting at page 2 reclaims page 2 (its head) while leaving page 3 hidden?
        // Note: head is a full CELL (2 MiB >= span), so test want_onward starting before the tiled range.
        let pre = base - CELL;
        clear_test_bits(pre, CELL + span);
        tiled_pages(base, span, true);
        want_onward_with(pre, Who::Root, false, |_| (base + span) as u64);
        assert!(wanted(base));
        assert!(is_tiled_tex(base >> 16));
        assert!(!will_show(base, span));
        // Writable root view starting at the same page bypasses read-only ONWARD
        // cache and reclaims hidden texture pages across its onward reach (#957).
        want_onward_with(pre, Who::Root, true, |_| (base + span) as u64);
        assert!(!is_tiled_tex(base >> 16));
        assert!(will_show(base, span));
        // Unmap (from == 0) clears TILED_TEX cleanly.
        tiled_pages(base, span, false);
        assert!(!is_tiled_tex(base >> 16));
        assert!(will_show(base, span));
        clear_test_bits(pre, CELL + span);
    }
}

#[cfg(test)]
mod locked_pages_tests {
    use super::LockedPages;

    #[test]
    fn locked_pages_inline_and_heap_match_exact_elements() {
        let small = LockedPages::from_iter(1, |k| (k as u64) + 7);
        assert!(matches!(small, LockedPages::Inline(_, 1)));
        assert_eq!(&*small, &[7]);

        let edge = LockedPages::from_iter(64, |k| k as u64 * 3);
        assert!(matches!(edge, LockedPages::Inline(_, 64)));
        assert_eq!(edge.len(), 64);
        assert_eq!(edge[63], 189);

        let large = LockedPages::from_iter(65, |k| k as u64 * 5);
        assert!(matches!(large, LockedPages::Heap(_)));
        assert_eq!(large.len(), 65);
        assert_eq!(large[64], 320);
    }
}
