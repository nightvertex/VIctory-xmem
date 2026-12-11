//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders pick by
//! index (`draw.rs` `heap_textures`) got through 350-500 of the 24,000 queued
//! when the world loads in each of its 250 ms turns, some forty seconds of a
//! world without its textures.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`AHEAD`]: of more than one).
pub(crate) const BLOCK: u64 = 64 << 20;
/// Blocks with nothing in them that are kept even under high VRAM pressure
/// (overflow blocks are retired asynchronously via host::retire()).
const SPARE: usize = 2;
const SPARE_WITH_ROOM: usize = 2;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 2;
/// How long an emptied block of staging buffers stays before it is given
/// back (ms), and how many may wait so. A piece rests 5 s before it is used
/// again ([`REST`]), so the blocks in use follow what was uploaded in the
/// last 5 s: 704 to 1,920 MB within a drive, with 53 to 81 MB held. With
/// only [`STAGING_KEPT`] kept, a block went as soon as it was empty and was
/// made again seconds later, 0.7 times a second on the drive, and a block
/// is made under the reservation that all unified memory shares: 10 of 53
/// such makings took 20 to 31 ms, and every `GEM_VA` call and every fault
/// on a driver page waited for them (trace of 2026-12-03, run
/// `play-20261203-180645`).
/// (At 20 s the 1.5 GB of a walk's end went and was made again as the drive
/// began, 20 blocks in 9 s: run `play-20261203-181929`.)
// Keep pooled 16 MiB staging blocks alive for 10 min on >= 18 GiB RAM hosts so
// looping around the map does not destroy and re-allocate 16 MiB GTT BOs (which
// hit 37-104 ms `amdgpu_bo_create` / `dma_resv` freezes in Stage 25).
const STAGING_LINGER: u64 = 600_000;
const STAGING_LINGERING: usize = 160;
/// Hosts at or below this total physical RAM disable the 2-minute staging
/// linger by default (releasing emptied staging blocks past [`STAGING_KEPT`]
/// after [`REST`]) so 16 GB systems do not hold ~1-1.6 GiB of empty pinned
/// staging memory across world load and play. `VICTORY_STAGING_LINGER_MB`
/// overrides this on any host.
const STAGING_LOW_RAM_BYTES: u64 = 18 << 30;
/// Bytes of a block of staging buffers; a piece may be a whole one. A block
/// is made with the reservation of the title's address space on the card
/// held, for as long as its bytes take: 13 blocks of 64 MB, made in 2.4 s as
/// a drive needed more than loading ever had, took 20 to 33 ms each, and
/// every `GEM_VA` call, every buffer made and every fault on a driver page
/// waited that long (trace of 2026-12-03, run `play-20261203-201026`). A
/// quarter of the bytes is a quarter of the wait, four times.
const STAGING_BLOCK: u64 = 16 << 20;
/// Default texture pool pre-warm target (MiB) on GPUs with >= 16 GiB VRAM
/// budget: pre-allocates up to 120 x 64 MiB texture blocks (7,680 MiB) once on
/// the background `pool-ahead` thread during loading so gameplay avoids
/// synchronous 64 MiB `CreateHeap` / `RADEON_FLAG_VM_UPDATE_WAIT` stalls that
/// block GFX and COMPUTE submits. Override with `VICTORY_TEXTURE_PREWARM_MB`
/// (`0` disables).
const PREWARM_DEFAULT_MB: u64 = 8192;
const PREWARM_MIN_BUDGET: u64 = 16 << 30;
const PREWARM_MAX_BLOCKS: usize = 128;
/// Default 16 MiB staging blocks pre-warmed during loading on >18 GiB RAM
/// hosts (36 x 16 MiB = 576 MiB), matching the initial-load + steady-state
/// working set once `STAGING_REST` recycles completed staging pieces in 500 ms
/// instead of 5 s.
const STAGING_PREWARM_BLOCKS: usize = 36;
const STAGING_AHEAD: usize = 2;
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);
static PREWARM_TARGET: AtomicUsize = AtomicUsize::new(0);
static STAGING_PREWARM_TARGET: AtomicUsize = AtomicUsize::new(0);

fn prewarm_blocks(budget: u64) -> usize {
    if cfg!(test) || budget == 0 {
        return 0;
    }
    static ENV_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let configured = *ENV_MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_PREWARM_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    });
    prewarm_blocks_for(budget, configured, crate::hwrt::rt_active())
}

fn prewarm_blocks_for(budget: u64, configured: Option<u64>, hwrt: bool) -> usize {
    if budget == 0 {
        return 0;
    }
    const PREWARM_HWRT_MB: u64 = 4096;
    let default_mb = if hwrt {
        PREWARM_HWRT_MB
    } else {
        PREWARM_DEFAULT_MB
    };
    let mb = match configured {
        Some(0) => return 0,
        Some(mb) => mb,
        None if budget >= PREWARM_MIN_BUDGET => default_mb,
        None => return 0,
    };
    let cap_pct = if configured.is_some() || !hwrt { 48 } else { 28 };
    let cap_blocks = (budget.saturating_mul(cap_pct) / 100 / BLOCK) as usize;
    ((mb / (BLOCK >> 20)) as usize)
        .min(cap_blocks)
        .min(PREWARM_MAX_BLOCKS)
}

fn prewarm_staging_blocks() -> usize {
    if cfg!(test) {
        return 0;
    }
    let env = std::env::var("VICTORY_STAGING_LINGER_MB").ok();
    let (_, lingering, _) = staging_linger_config(env.as_deref(), crate::host::total_physical_ram());
    STAGING_PREWARM_BLOCKS.min(lingering)
}

/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
/// Last observed local VRAM budget and usage from [`room`] (bytes; `0` before first tick).
static CARD_BUDGET: AtomicU64 = AtomicU64::new(0);
static CARD_USED: AtomicU64 = AtomicU64::new(0);

/// Returns the last observed `(local_budget, local_used)` in bytes (`(0, 0)` before first update).
pub(crate) fn card_budget_used() -> (u64, u64) {
    (
        CARD_BUDGET.load(Ordering::Relaxed),
        CARD_USED.load(Ordering::Relaxed),
    )
}

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// `SPARE_WITH_ROOM.max(prewarm_blocks(budget))` below 86 %, else [`SPARE`].
/// Always reclaims idle empty blocks once a second, retiring GPU heaps
/// asynchronously via `host::retire`.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    if let Some([budget, used, ..]) = memory {
        CARD_BUDGET.store(budget, Ordering::Relaxed);
        CARD_USED.store(used, Ordering::Relaxed);
    }
    let limit = spares(memory);
    SPARES.store(limit, Ordering::Relaxed);
    if let Some([budget, ..]) = memory
        && !PREWARM_STARTED.swap(true, Ordering::Relaxed)
    {
        let target = prewarm_blocks(budget);
        let stg_target = prewarm_staging_blocks();
        if target > 0 || stg_target > 0 {
            PREWARM_TARGET.store(target, Ordering::Relaxed);
            STAGING_PREWARM_TARGET.store(stg_target, Ordering::Relaxed);
            wake_ahead(target > 0, stg_target > 0);
        }
    }
    let tick = now();
    let dropped_tex = if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true)
    } else {
        Vec::new()
    };
    for block in dropped_tex {
        let_go(block);
    }
    let allow_linger = !crate::host::shared_memory_pressed_at(memory);
    let dropped_stg = if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if allow_linger {
            limit.min(STAGING_KEPT)
        } else {
            0
        };
        pool.reclaim_with_linger(tick, staging_limit, true, allow_linger)
    } else {
        Vec::new()
    };
    for block in dropped_stg {
        crate::host::retire(block);
    }
}

fn spares(memory: Option<[u64; 4]>) -> usize {
    spares_for(memory, crate::hwrt::rt_active())
}

fn spares_for(memory: Option<[u64; 4]>, hwrt: bool) -> usize {
    if crate::host::shared_memory_pressed_at(memory) {
        return 0;
    }
    let keep_pct: u128 = if hwrt { 82 } else { 86 };
    match memory {
        Some([budget, used, ..])
            if budget != 0 && u128::from(used) * 100 >= u128::from(budget) * 92 =>
        {
            0
        }
        // Check actual card memory `used` (not `used + targets_room_kept()`):
        // pre-warmed texture blocks are allocated during loading while
        // `targets_room_kept()` still reserves ~2 GiB for unsettled targets,
        // and counting that phantom reserve caused `room()` to destroy ~44
        // pre-warmed blocks right before play started only to re-allocate them
        // during play. Keep strictly below `resource.rs`'s sparse-drain line.
        Some([budget, used, ..]) if u128::from(used) * 100 < u128::from(budget) * keep_pct => {
            SPARE_WITH_ROOM.max(prewarm_blocks(budget))
        }
        _ => SPARE,
    }
}

/// Milliseconds until a texture heap piece given back is used again (5 s gives
/// multi-frame in-flight bindless shader reads ample time to drain before a
/// texture heap piece is reused or a 64 MiB heap block is retired).
const REST: u64 = 5000;
/// Milliseconds until a staging buffer piece given back is used again. Every
/// `Staging` is kept alive by `Arc<Staging>` on `HostList` (reset only after
/// GPU completion + `BURY_LAG`), on `texture::ahead` (dropped only after
/// fence completion), and via `host::retire` on idle/replacement eviction, so
/// 500 ms provides >15 extra frames of margin past GPU completion while
/// keeping the staging pool at ~250-384 MiB instead of growing to 2,000 MiB
/// with mid-run 16 MiB `VM_ALWAYS_VALID` GTT `bo_create` stalls.
const STAGING_REST: u64 = 500;

fn now() -> u64 {
    crate::host::now_ms()
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken.
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
const AHEAD: usize = 2;

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe {
        started: 0,
        finished: 0,
        ahead: 0,
    };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe {
            started,
            finished,
            ahead: AHEAD.min(SPARES.load(Ordering::Relaxed)),
        }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>, Option<(u64, u64)>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]), None)
    }

    /// The tightest place for `len` bytes at a multiple of `align`: the free
    /// range with the least left over, the lowest such on a tie; an exact
    /// fit ends the look. The lowest place that fit cut small pieces from a
    /// block's big ranges while its small holes stayed, so big textures
    /// found no range and a block's holes seldom joined into a whole block
    /// to give back (foxhound b90bb90: 1.1 to 1.9 GB free in blocks while
    /// new textures went without).
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let mut best: Option<(u64, u64, u64, u64)> = None;
        for (&start, &size) in &self.0 {
            let at = start.next_multiple_of(align);
            if at + len > start + size {
                continue;
            }
            let left = start + size - at - len;
            // Ascending starts: a strict less keeps the lowest on a tie.
            if best.is_none_or(|(least, ..)| left < least) {
                best = Some((left, start, size, at));
            }
            if left == 0 {
                break;
            }
        }
        let (_, start, size, at) = best?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        if let Some((align, max)) = &mut self.1 {
            *max = (*max).max((start + len).saturating_sub(start.next_multiple_of(*align)));
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

impl Piece {
    pub(crate) fn block(&self) -> usize {
        self.block
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.len
    }
}

/// Pieces of this many bytes and less are small: with [`Pool::fullest`] they
/// go to dedicated small-piece blocks first so tiny textures do not fragment
/// and pin large-texture 64 MiB heaps.
const SMALL: u64 = 256 << 10;

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    out: u64,
    leaving: u64,
    draining: bool,
    /// When this block was marked draining (ms; 0 when not draining), and
    /// `out` when progress was last observed.
    draining_since: u64,
    draining_out: u64,
    /// Earliest time (ms) this block may be picked for draining again after
    /// stalling with pinned/unmovable pieces.
    cooldown_until: u64,
    /// Bytes moved out since this structure block was marked draining.
    moved: u64,
    /// When it was found empty (ms; 0: it holds pieces, or was not looked
    /// at since its last one came back).
    empty_since: u64,
    /// Whether this block currently holds small pieces ([`SMALL`]), set when
    /// the first piece is cut from an empty block and cleared when emptied.
    small: Option<bool>,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, with their wall-clock fallback (`ready_ms`) and
    /// optional `(submitted, frame)` fence stamp for early bury-lag reuse.
    resting: VecDeque<(u64, Option<(u64, u64)>, Piece)>,
    /// Bytes of those pieces: free in their blocks only once rested.
    resting_bytes: u64,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// Empty blocks past those stay until they have been empty this long
    /// (ms), at most so many of them.
    linger: u64,
    lingering: usize,
    /// Bytes of a block, and of the largest piece cut from one that was
    /// not made ahead.
    block: u64,
    piece_most: u64,
    /// Milliseconds a returned piece rests before reuse.
    rest: u64,
    /// No new block is asked for before this time after one was refused
    /// ([`Pool::grow`]).
    retry_growth_at: u64,
    /// Draining blocks reused for want of space elsewhere.
    refilled: u64,
    /// Prefer fullest matching-size-class non-empty block first so sparse
    /// blocks naturally drain and return to the driver.
    fullest: bool,
}

impl<B: Clone> Pool<B> {
    #[allow(dead_code)]
    const fn new(most: usize) -> Pool<B> {
        let mut pool = Pool::lingering(most, 0, 0, BLOCK);
        pool.piece_most = BLOCK / 2;
        pool
    }

    const fn new_fullest(most: usize) -> Pool<B> {
        let mut pool = Pool::new(most);
        pool.fullest = true;
        pool
    }

    /// A pool of blocks of `block` bytes, a piece up to a whole one, with
    /// `lingering` more empty blocks kept for `linger` ms.
    const fn lingering(most: usize, linger: u64, lingering: usize, block: u64) -> Pool<B> {
        Pool::lingering_with_rest(most, linger, lingering, block, REST)
    }

    const fn lingering_with_rest(
        most: usize,
        linger: u64,
        lingering: usize,
        block: u64,
        rest: u64,
    ) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            resting_bytes: 0,
            spare: 0,
            most,
            linger,
            lingering,
            block,
            piece_most: block,
            rest,
            retry_growth_at: 0,
            refilled: 0,
            fullest: false,
        }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    #[allow(dead_code)]
    fn take(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[allow(dead_code)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        let mut dropped = Vec::new();
        self.take_piece(len, align, now, ripe, true, &mut dropped, &mut make)
    }

    fn can_fit(&self, len: u64, ripe: Ripe) -> bool {
        len != 0 && len <= if ripe.ahead > 0 { self.block } else { self.piece_most }
    }

    fn empty_blocks(&self) -> usize {
        self.blocks
            .iter()
            .flatten()
            .filter(|b| b.free.whole(self.block))
            .count()
    }

    fn can_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn note_grow_failed(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(500);
    }

    fn finish_take(
        &mut self,
        i: usize,
        start: u64,
        len: u64,
        ripe: Ripe,
        grow: bool,
    ) -> Option<(Piece, B, bool)> {
        if grow && ripe.ahead > 0 && !ripe.is(self.blocks[i].as_ref()?) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    "textures cut from blocks made while lists ran that still run: {n}"
                );
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        if block.out == 0 {
            block.small = Some(len <= SMALL);
        }
        block.used_to = block.used_to.max(start + len);
        block.out += len;
        block.empty_since = 0;
        let memory = block.memory.clone();
        if std::mem::take(&mut block.draining) {
            block.draining_since = 0;
            block.draining_out = 0;
            self.refilled += 1;
        }
        Some((
            Piece {
                block: i,
                start,
                len,
            },
            memory,
            again,
        ))
    }

    /// Tries to allocate `(len, align)` from already-allocated blocks without
    /// ever invoking D3D12 heap/buffer creation under the pool mutex.
    fn try_take_existing(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        grow: bool,
        dropped: &mut Vec<B>,
    ) -> Option<(Piece, B, bool)> {
        if !self.can_fit(len, ripe) {
            return None;
        }
        dropped.extend(self.rested(now));
        let ready = |block: &Block<B>| ripe.is(block) && (grow || block.made <= ripe.finished);
        let mut found = if self.fullest {
            let small = len <= SMALL;
            let mut order: Vec<(u8, std::cmp::Reverse<u64>, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    let b = b.as_ref().filter(|b| !b.draining && ready(b))?;
                    let tier = if b.small == Some(small) {
                        0
                    } else if b.out == 0 {
                        1
                    } else {
                        2
                    };
                    Some((tier, std::cmp::Reverse(b.out), i))
                })
                .collect();
            order.sort_unstable();
            order
                .into_iter()
                .find_map(|(.., i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)))
        } else {
            self.blocks.iter_mut().enumerate().find_map(|(i, block)| {
                let block = block.as_mut().filter(|b| !b.draining && ready(b))?;
                Some((i, block.free.take(len, align)?))
            })
        };
        if found.is_none() {
            let mut draining: Vec<(std::cmp::Reverse<u64>, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    let b = b.as_ref().filter(|b| b.draining && ready(b))?;
                    Some((std::cmp::Reverse(b.out.saturating_sub(b.leaving)), i))
                })
                .collect();
            draining.sort_unstable();
            found = draining
                .into_iter()
                .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        if grow && found.is_none() {
            let mut unripe: Vec<(u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| Some((b.as_ref()?.made, i)))
                .collect();
            unripe.sort_unstable();
            found = unripe
                .into_iter()
                .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        let (i, start) = found?;
        self.finish_take(i, start, len, ripe, grow)
    }

    fn take_piece(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        grow: bool,
        dropped: &mut Vec<B>,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        if !self.can_fit(len, ripe) {
            return None;
        }
        let res = if let Some(existing) = self.try_take_existing(len, align, now, ripe, grow, dropped)
        {
            existing
        } else if !grow {
            return None;
        } else {
            let memory = self.grow(now, &mut make)?;
            let i = self.add(memory, ripe.started);
            let start = self.blocks[i].as_mut()?.free.take(len, align)?;
            self.finish_take(i, start, len, ripe, grow)?
        };
        if grow && ripe.ahead > 0 && self.empty_blocks() < ripe.ahead
            && let Some(memory) = self.grow(now, &mut make)
        {
            self.add(memory, ripe.started);
        }
        Some(res)
    }

    /// A piece of `len` bytes for what is moved out of a block being
    /// emptied ([`Pool::mark_draining`]): in the fullest block not being
    /// emptied that has a range for it. Never a new block, and never a
    /// block being emptied: `None` when the others have no range for it.
    fn take_packed(&mut self, len: u64, align: u64) -> Option<(Piece, B)> {
        if len == 0 || len > self.piece_most {
            return None;
        }
        let mut fullest: Vec<(std::cmp::Reverse<u64>, usize)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((std::cmp::Reverse(b.as_ref().filter(|b| !b.draining)?.out), i)))
            .collect();
        fullest.sort_unstable();
        let (i, start) = fullest
            .into_iter()
            .find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)))?;
        let block = self.blocks[i].as_mut()?;
        if block.out == 0 {
            block.small = Some(len <= SMALL);
        }
        block.used_to = block.used_to.max(start + len);
        block.out += len;
        block.empty_since = 0;
        Some((
            Piece {
                block: i,
                start,
                len,
            },
            block.memory.clone(),
        ))
    }

    /// Marks the emptiest blocks to be emptied ([`drain_pick`], with
    /// `reserve` bytes left free in the others): no piece is cut from them
    /// while another block has room ([`Pool::take_piece`]), and what they
    /// hold may be moved out ([`Pool::take_packed`]). A block stays marked
    /// until it is empty or a piece is cut from it for want of room. How
    /// many were marked now.
    fn mark_draining(&mut self, reserve: u64) -> usize {
        let blocks: Vec<(usize, u64, bool)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.as_ref().map(|b| (i, b.out, b.draining)))
            .collect();
        let picked = drain_pick(&blocks, reserve);
        for &i in &picked {
            if let Some(b) = self.blocks[i].as_mut() {
                b.draining = true;
                b.moved = 0;
            }
        }
        picked.len()
    }

    /// The blocks being emptied: their place and the bytes pieces hold in
    /// each.
    fn draining(&self) -> Vec<(usize, u64)> {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((i, b.as_ref().filter(|b| b.draining)?.out)))
            .collect()
    }

    /// [`Pool::give_now`], and whether `piece` was the last of a block being
    /// emptied: `Some(moved)` then, `moved` if any of its content was moved
    /// out since it was marked ([`Block::moved`]) rather than all of it let
    /// go by its owners.
    fn give_marked(&mut self, piece: Piece, now: u64) -> (Vec<B>, Option<bool>) {
        let marked = self.blocks[piece.block]
            .as_ref()
            .filter(|b| b.draining && b.out == piece.len)
            .map(|b| b.moved > 0);
        (self.give_now(piece, now), marked)
    }

    /// A new block from `make`, unless one was refused less than 500 ms ago
    /// (codec-d/cool_fox 08e4574d: a refused 64 MiB block is not asked for
    /// again for each small texture; the blocks there are still used).
    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block {
            memory,
            free: Ranges::new(self.block),
            used_to: 0,
            made,
            since: crate::host::now_ms(),
            out: 0,
            leaving: 0,
            draining: false,
            draining_since: 0,
            draining_out: 0,
            cooldown_until: 0,
            moved: 0,
            empty_since: 0,
            small: None,
        });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.give_inner(piece, now, None);
    }

    /// Returns a piece whose owner already retired its GPU resource via
    /// [`crate::host::retire`]: reusable as soon as `(submitted, frame)` clears
    /// [`crate::host::bury_ready`] (~3 frames / >=16 completed submits) or when
    /// the wall-clock `REST` fallback elapses during 0-fps pauses.
    fn give_fenced(&mut self, piece: Piece, now: u64, submitted: u64, frame: u64) {
        let fence = (submitted > 0).then_some((submitted, frame));
        self.give_inner(piece, now, fence);
    }

    fn give_inner(&mut self, piece: Piece, now: u64, fence: Option<(u64, u64)>) {
        if let Some(block) = self.blocks[piece.block].as_mut() {
            block.out = block.out.saturating_sub(piece.len);
            if block.draining && block.out < block.draining_out {
                block.draining_out = block.out;
                block.draining_since = now.max(1);
            }
        }
        self.resting_bytes += piece.len;
        self.resting.push_back((now + self.rest, fence, piece));
    }

    /// `piece` given back by an owner that kept it until nothing the card
    /// was told names it any more: free at once, with no [`REST`]. Returns
    /// the empty blocks past the kept ones, as [`Pool::rested`] does, when
    /// this emptied its block.
    fn give_now(&mut self, piece: Piece, now: u64) -> Vec<B> {
        let Some(block) = self.blocks[piece.block].as_mut() else {
            return Vec::new();
        };
        block.out = block.out.saturating_sub(piece.len);
        block.free.give(piece.start, piece.len);
        if block.free.whole(self.block) {
            self.reclaim(now, SPARES.load(Ordering::Relaxed), true)
        } else {
            Vec::new()
        }
    }

    /// For the report: the bytes free in its blocks' ranges (resting pieces
    /// are not) and the largest of those ranges.
    fn free(&self) -> (u64, u64) {
        let ranges = || self.blocks.iter().flatten().flat_map(|b| b.free.0.values().copied());
        (ranges().sum(), ranges().max().unwrap_or(0))
    }

    /// For the reports: its blocks by the tenth of them that pieces hold
    /// (0 to 10 % first; a full block counts in the last).
    fn deciles(&self) -> [u64; 10] {
        let mut out = [0; 10];
        for block in self.blocks.iter().flatten() {
            out[(block.out.min(BLOCK) * 10 / BLOCK).min(9) as usize] += 1;
        }
        out
    }

    /// Makes the pieces that rested long enough free, and returns empty
    /// blocks past [`SPARES`] so the caller can retire them after unlocking.
    fn rested(&mut self, now: u64) -> Vec<B> {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false)
    }

    /// [`Pool::rested`] with at most `limit` empty blocks kept; `sweep`: the
    /// empty blocks are looked at even if no piece came back. Returns overflow
    /// blocks so GPU heaps are retired asynchronously rather than unmapped live.
    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) -> Vec<B> {
        let (_, finished) = crate::host::submissions();
        self.reclaim_full(now, limit, sweep, true, finished, crate::frame::current())
    }

    fn reclaim_with_linger(
        &mut self,
        now: u64,
        limit: usize,
        sweep: bool,
        allow_linger: bool,
    ) -> Vec<B> {
        let (_, finished) = crate::host::submissions();
        self.reclaim_full(
            now,
            limit,
            sweep,
            allow_linger,
            finished,
            crate::frame::current(),
        )
    }

    fn reclaim_full(
        &mut self,
        now: u64,
        limit: usize,
        sweep: bool,
        allow_linger: bool,
        finished: u64,
        current_frame: u64,
    ) -> Vec<B> {
        let mut any = false;
        while let Some(&(ready, fence, piece)) = self.resting.front()
            && (ready <= now
                || fence.is_some_and(|(at, frame)| {
                    at > 0 && crate::host::bury_ready(at, frame, finished, current_frame)
                }))
        {
            self.resting.pop_front();
            self.resting_bytes = self.resting_bytes.saturating_sub(piece.len);
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(self.block);
            }
        }
        let mut dropped = Vec::new();
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        if sweep || any || most < self.spare {
            self.spare = most;
            let mut spare = 0;
            for block in &mut self.blocks {
                if let Some(b) = block.as_mut().filter(|b| b.free.whole(self.block)) {
                    let was_draining = b.draining;
                    b.draining = false;
                    b.draining_since = 0;
                    b.draining_out = 0;
                    b.cooldown_until = 0;
                    b.leaving = 0;
                    b.small = None;
                    if b.empty_since == 0 {
                        b.empty_since = now.max(1);
                    }
                    // A block explicitly drained to free VRAM returns to the
                    // driver immediately instead of sitting behind `spares()`.
                    let stays = if was_draining {
                        false
                    } else {
                        spare += 1;
                        spare <= most
                            || (allow_linger
                                && spare <= most + self.lingering
                                && now.saturating_sub(b.empty_since) < self.linger)
                    };
                    if !stays
                        && let Some(old) = block.take()
                    {
                        dropped.push(old.memory);
                    }
                }
            }
        }
        dropped
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

/// Resolves `(linger_ms, lingering_blocks, source)` for the texture staging
/// pool from `VICTORY_STAGING_LINGER_MB` (MiB, `0..=2560`) and total host RAM.
///
/// Unset (or empty): full 2-minute lingering (`STAGING_LINGERING` = 160 blocks
/// = 2,560 MiB) on >18 GiB RAM hosts; `0` on <=18 GiB RAM hosts so emptied
/// blocks past `STAGING_KEPT` are reclaimed once their pieces finish `REST`.
fn staging_linger_config(env: Option<&str>, total_ram: Option<u64>) -> (u64, usize, &'static str) {
    let block_mb = STAGING_BLOCK >> 20;
    let max_mb = STAGING_LINGERING as u64 * block_mb;
    if let Some(raw) = env.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.parse::<u64>() {
            Ok(0) => return (0, 0, "VICTORY_STAGING_LINGER_MB"),
            Ok(mb) => {
                let blocks = mb.min(max_mb).div_ceil(block_mb) as usize;
                return (STAGING_LINGER, blocks, "VICTORY_STAGING_LINGER_MB");
            }
            Err(_) => {
                tracing::warn!(
                    value = raw,
                    max_mb,
                    "staging pool: ignoring invalid VICTORY_STAGING_LINGER_MB (expected MiB from 0 to {max_mb})"
                );
            }
        }
    }
    if total_ram.is_some_and(|bytes| bytes <= STAGING_LOW_RAM_BYTES) {
        (0, 0, "auto (<=18 GiB RAM)")
    } else {
        (STAGING_LINGER, STAGING_LINGERING, "default")
    }
}

fn staging_pool() -> Mutex<Pool<Upload>> {
    let env = std::env::var("VICTORY_STAGING_LINGER_MB").ok();
    let total_ram = crate::host::total_physical_ram();
    let (linger, lingering, source) = staging_linger_config(env.as_deref(), total_ram);
    tracing::info!(
        linger_mb = lingering as u64 * (STAGING_BLOCK >> 20),
        blocks = lingering,
        linger_ms = linger,
        total_ram_mb = total_ram.map(|b| b >> 20),
        source,
        "staging pool: emptied blocks linger policy"
    );
    Mutex::new(Pool::lingering_with_rest(
        STAGING_KEPT,
        linger,
        lingering,
        STAGING_BLOCK,
        STAGING_REST,
    ))
}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new_fullest(PREWARM_MAX_BLOCKS));
static STAGING: std::sync::LazyLock<Mutex<Pool<Upload>>> =
    std::sync::LazyLock::new(staging_pool);

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds and no piece lies resting
/// in: the card's memory in use by us that new textures take first. A
/// resting piece is free only once it has rested ([`REST`]); counted as room,
/// it let `resource::room` say yes for textures its hole could not take yet.
pub(crate) fn texture_room() -> u64 {
    let pool = lock(&TEXTURES);
    (pool.blocks() as u64 * BLOCK)
        .saturating_sub(HELD.load(Ordering::Relaxed))
        .saturating_sub(pool.resting_bytes)
}

/// Textures the card had no room for, put in free space of blocks already
/// made (`texture_with_growth` without growth, `resource::in_existing_heap`),
/// and those that found none, since the start.
static IN_HOLES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`IN_HOLES`] for the memory line: placed, and found no place.
pub(crate) fn in_holes() -> [u64; 2] {
    IN_HOLES.each_ref().map(|n| n.load(Ordering::Relaxed))
}

static GOING: AtomicU64 = AtomicU64::new(0);
static GONE: AtomicU64 = AtomicU64::new(0);

struct Going(#[allow(dead_code)] ID3D12Heap);

impl Drop for Going {
    fn drop(&mut self) {
        GOING.fetch_sub(BLOCK, Ordering::Relaxed);
        GONE.fetch_add(1, Ordering::Relaxed);
    }
}

fn let_go(block: ID3D12Heap) {
    GOING.fetch_add(BLOCK, Ordering::Relaxed);
    crate::host::retire(Going(block));
}

const DRAIN_STUCK_MS: u64 = 10_000;
const DRAIN_COOLDOWN_MS: u64 = 60_000;

fn block_is_stuck<B>(b: &Block<B>, now: u64) -> bool {
    now < b.cooldown_until
        || (b.draining
            && b.out > b.leaving
            && b.out == b.draining_out
            && b.draining_since != 0
            && now.saturating_sub(b.draining_since) >= DRAIN_STUCK_MS)
}

#[derive(Clone, Copy)]
pub(crate) struct Standing {
    pub(crate) out: u64,
    pub(crate) leaving: u64,
    pub(crate) draining: bool,
    pub(crate) stuck: bool,
}

impl Standing {
    pub(crate) fn staying(&self) -> u64 {
        self.out.saturating_sub(self.leaving)
    }
}

pub(crate) fn texture_blocks() -> (Vec<Option<Standing>>, u64) {
    let now = now();
    let each = lock(&TEXTURES)
        .blocks
        .iter()
        .map(|block| {
            block.as_ref().map(|b| Standing {
                out: b.out,
                leaving: b.leaving,
                draining: b.draining,
                stuck: block_is_stuck(b, now),
            })
        })
        .collect();
    (each, GOING.load(Ordering::Relaxed))
}

pub(crate) fn drain(only: &[usize]) {
    let now = now();
    let mut pool = lock(&TEXTURES);
    for (i, block) in pool.blocks.iter_mut().enumerate() {
        if let Some(b) = block {
            let want = only.contains(&i) || (b.draining && b.out == b.leaving);
            if want {
                if !b.draining {
                    b.draining = true;
                    b.draining_since = now.max(1);
                    b.draining_out = b.out;
                } else if b.out < b.draining_out {
                    b.draining_since = now.max(1);
                    b.draining_out = b.out;
                }
            } else if b.draining {
                if b.out > b.leaving
                    && b.out == b.draining_out
                    && b.draining_since != 0
                    && now.saturating_sub(b.draining_since) >= DRAIN_STUCK_MS
                {
                    b.cooldown_until = now.saturating_add(DRAIN_COOLDOWN_MS);
                }
                b.draining = false;
                b.draining_since = 0;
                b.draining_out = 0;
            }
        }
    }
}

pub(crate) fn drains() -> [u64; 5] {
    let (each, _) = texture_blocks();
    let count = |of: fn(&Standing) -> bool| each.iter().flatten().filter(|b| of(b)).count() as u64;
    // (Only textures' blocks were ever marked in this pool: its count is
    // what the one counter of all pools was.)
    let refilled = lock(&TEXTURES).refilled;
    [
        count(|_| true),
        count(|b| b.draining),
        count(|b| b.draining && b.out == b.leaving),
        GONE.load(Ordering::Relaxed),
        refilled,
    ]
}

/// A block of host ray-tracing structures (`crate::hwrt`): a buffer of
/// [`BLOCK`] bytes in the structures' state, and its GPU address.
///
/// Ours. Each bottom-level structure had a buffer of its own: 73,703 made
/// in a three-minute drive (6.9 s of it, the longest 73 ms), 7,800 alive
/// losing 364 MB to the 64 KiB their placement is rounded to
/// (play-20261203-052917).
#[derive(Clone)]
pub(crate) struct Structures(pub(crate) ID3D12Resource, pub(crate) u64);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Structures {}

/// Empty blocks of structures kept.
const STRUCTURES_KEPT: usize = 1;
/// A structure's piece starts at a multiple of this and is as many bytes:
/// the layer under us makes one object for each place in a block a structure
/// was ever built at and keeps it while the block lives, and at 256 bytes
/// (what a structure needs) a block has 262,144 places.
pub(crate) const STRUCTURE_GRAIN: u64 = 4096;

/// Which blocks a structure is cut from, by how long it is expected to
/// live. A structure that soon goes (one built and then compacted into
/// another, or freed) left, among those that stay, a hole no block was ever
/// empty around: 26 blocks held 888 MB of structures at the end of a run,
/// 431 MB of them free in holes, and none was given back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Lived {
    Short = 0,
    Long = 1,
    /// Updatable ones, when sparse blocks are emptied (`crate::hwrt`'s
    /// `VICTORY_HW_RT_PACK`; with the long-lived otherwise): they are never
    /// moved, and one of them in a block of the long-lived keeps it from
    /// ever being empty.
    Updatable = 2,
}

/// How many [`Lived`] there are.
const LIVED: usize = 3;

/// The blocks of structures, by [`Lived`]: no block holds pieces of two.
static STRUCTURES: [Mutex<Pool<Structures>>; LIVED] =
    [const { Mutex::new(Pool::new(STRUCTURES_KEPT)) }; LIVED];
/// By [`Lived`]: bytes of the pieces structures hold now; blocks made and
/// given back since the start.
static STRUCTURES_HELD: [AtomicU64; LIVED] = [const { AtomicU64::new(0) }; LIVED];
static STRUCTURE_BLOCKS: [[AtomicU64; 2]; LIVED] = [const { [const { AtomicU64::new(0) }; 2] }; LIVED];

/// Blocks of the long-lived are marked to be emptied only while more than
/// a quarter of their bytes is free, this many blocks' worth at least
/// ([`drain_pick`]).
const DRAIN_FREE_BLOCKS: u64 = 4;

/// The blocks to mark for emptying now, of `blocks` (each one's place, the
/// bytes pieces hold in it, and whether it is marked already): the emptiest
/// first, while what all the marked ones hold fits the free bytes of the
/// others with `reserve` to spare (the room new pieces take meanwhile, so
/// that the emptying makes no new block). None while a quarter or less of
/// the blocks' bytes is free, or less than [`DRAIN_FREE_BLOCKS`] blocks'
/// worth; an empty block is not marked (it is the one kept, or goes).
fn drain_pick(blocks: &[(usize, u64, bool)], reserve: u64) -> Vec<usize> {
    let alive = blocks.len() as u64 * BLOCK;
    let free = alive.saturating_sub(blocks.iter().map(|b| b.1).sum());
    if free < DRAIN_FREE_BLOCKS * BLOCK || free * 4 <= alive {
        return Vec::new();
    }
    let room = |out: u64| BLOCK.saturating_sub(out);
    let mut leaving: u64 = blocks.iter().filter(|b| b.2).map(|b| b.1).sum();
    let mut rest: u64 = blocks.iter().filter(|b| !b.2).map(|b| room(b.1)).sum();
    let mut open: Vec<(u64, usize)> = blocks.iter().filter(|b| !b.2 && b.1 > 0).map(|b| (b.1, b.0)).collect();
    open.sort_unstable();
    let mut picked = Vec::new();
    for (out, i) in open {
        if leaving + out + reserve + room(out) > rest {
            break;
        }
        leaving += out;
        rest -= room(out);
        picked.push(i);
    }
    picked
}

/// Emptying sparse blocks of the long-lived, since the start: 0 blocks
/// marked, 1 marked blocks whose last piece its owner let go with none of
/// their content moved out, 2 with some moved out, 3 and 4 the blocks given
/// back to the card at those two moments.
static DRAINED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Bytes of the pieces whose content was moved to another block and that
/// are not free yet (the card may still read them), and the most that was.
static MOVED_HELD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A piece of a block of structures: given back when dropped and free at
/// once, with no [`REST`] (a texture's piece comes back the moment the
/// title lets its texture go; this one does not). Whoever may still name its
/// bytes on the card holds it (or an `Arc` of it) until the card is past
/// them: the structure's owner retires it (`crate::host::retire`), a list
/// that names it holds it until its reset (`HostList::hold`). The last of
/// them to let go drops it, as it would the buffer of a structure that has
/// one of its own.
///
/// The flag: its content was moved to another block ([`structure_moved`]).
pub(crate) struct StructurePiece(Piece, Lived, AtomicBool);

impl StructurePiece {
    pub(crate) fn bytes(&self) -> u64 {
        self.0.len
    }

    /// Its block's place among those of its [`Lived`].
    pub(crate) fn block(&self) -> usize {
        self.0.block
    }

    pub(crate) fn lived(&self) -> Lived {
        self.1
    }
}

impl Drop for StructurePiece {
    fn drop(&mut self) {
        let set = self.1 as usize;
        STRUCTURES_HELD[set].fetch_sub(self.0.len, Ordering::Relaxed);
        if self.2.load(Ordering::Relaxed) {
            MOVED_HELD[0].fetch_sub(self.0.len, Ordering::Relaxed);
        }
        let (dropped, marked) = lock(&STRUCTURES[set]).give_marked(self.0, now());
        if let Some(moved) = marked {
            DRAINED[1 + usize::from(moved)].fetch_add(1, Ordering::Relaxed);
            DRAINED[3 + usize::from(moved)].fetch_add(dropped.len() as u64, Ordering::Relaxed);
        }
        let_structures_go(set, dropped);
    }
}

/// The structure in `piece` was copied to a piece of another block
/// ([`structure_packed`]) that stands in its place from now on: `piece`
/// goes when the card is past it, and its block is one whose content was
/// moved out ([`Block::moved`]).
pub(crate) fn structure_moved(piece: &StructurePiece) {
    if piece.2.swap(true, Ordering::Relaxed) {
        return;
    }
    let held = MOVED_HELD[0].fetch_add(piece.0.len, Ordering::Relaxed) + piece.0.len;
    MOVED_HELD[1].fetch_max(held, Ordering::Relaxed);
    if let Some(block) = lock(&STRUCTURES[piece.1 as usize]).blocks[piece.0.block].as_mut() {
        block.moved += piece.0.len;
    }
}

/// Marks sparse blocks of the long-lived to be emptied
/// ([`Pool::mark_draining`], `reserve` bytes left free in the others), and
/// tells the ones being emptied now: each one's place and the bytes
/// structures hold in it.
pub(crate) fn structures_mark(reserve: u64) -> Vec<(usize, u64)> {
    let mut pool = lock(&STRUCTURES[Lived::Long as usize]);
    let marked = pool.mark_draining(reserve);
    DRAINED[0].fetch_add(marked as u64, Ordering::Relaxed);
    pool.draining()
}

/// A piece for a long-lived structure of `bytes` moved out of a block being
/// emptied ([`Pool::take_packed`]), the block's buffer and the piece's GPU
/// address. `None`: no block that stays has room for it (never a new one).
pub(crate) fn structure_packed(bytes: u64) -> Option<(StructurePiece, ID3D12Resource, u64)> {
    let set = Lived::Long as usize;
    let len = bytes.max(1).next_multiple_of(STRUCTURE_GRAIN);
    let (piece, Structures(buffer, base)) = lock(&STRUCTURES[set]).take_packed(len, STRUCTURE_GRAIN)?;
    STRUCTURES_HELD[set].fetch_add(piece.len, Ordering::Relaxed);
    Some((StructurePiece(piece, Lived::Long, AtomicBool::new(false)), buffer, base + piece.start))
}

/// Blocks of the long-lived alive (made less given back; no lock).
pub(crate) fn long_structure_blocks() -> u64 {
    let [made, back] = &STRUCTURE_BLOCKS[Lived::Long as usize];
    made.load(Ordering::Relaxed).saturating_sub(back.load(Ordering::Relaxed))
}

/// For the report: the emptying of sparse blocks of the long-lived.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StructurePack {
    /// Blocks marked since the start, and marked now.
    pub(crate) marked: u64,
    pub(crate) draining: u64,
    /// Marked blocks that became empty, since the start: by their owners
    /// letting every piece go, and with some of their content moved out;
    /// and the blocks given back to the card at those moments.
    pub(crate) emptied: [u64; 2],
    pub(crate) back: [u64; 2],
    /// Marked blocks a piece was cut from for want of room in the others.
    pub(crate) refilled: u64,
    /// Bytes of pieces moved out and not free yet, and the most that was.
    pub(crate) moved_held: [u64; 2],
    /// The blocks by the tenth of them that structures hold.
    pub(crate) tenths: [u64; 10],
}

pub(crate) fn structure_pack() -> StructurePack {
    let pool = lock(&STRUCTURES[Lived::Long as usize]);
    let d = |i: usize| DRAINED[i].load(Ordering::Relaxed);
    StructurePack {
        marked: d(0),
        draining: pool.draining().len() as u64,
        emptied: [d(1), d(2)],
        back: [d(3), d(4)],
        refilled: pool.refilled,
        moved_held: MOVED_HELD.each_ref().map(|n| n.load(Ordering::Relaxed)),
        tenths: pool.deciles(),
    }
}

/// Blocks of structures with nothing in them, past the kept ones: every
/// piece of them was given back past the submissions that named it, and the
/// buffer goes as any other.
fn let_structures_go(set: usize, dropped: Vec<Structures>) {
    STRUCTURE_BLOCKS[set][1].fetch_add(dropped.len() as u64, Ordering::Relaxed);
    for Structures(buffer, _) in dropped {
        crate::host::retire_resource(buffer);
    }
}

/// A piece for a structure of `bytes` (rounded up to [`STRUCTURE_GRAIN`])
/// in the blocks of those that live as long (`lived`), the block's buffer
/// and the piece's GPU address; `make` makes a block when none has room.
/// `None` for one of more than half a block, or when `make` made none: the
/// structure then has a buffer of its own.
pub(crate) fn structure(
    bytes: u64,
    lived: Lived,
    make: impl FnMut() -> Option<Structures>,
) -> Option<(StructurePiece, ID3D12Resource, u64)> {
    let set = lived as usize;
    let len = bytes.max(1).next_multiple_of(STRUCTURE_GRAIN);
    let mut dropped = Vec::new();
    let mut made = 0;
    let mut make = make;
    let taken = lock(&STRUCTURES[set]).take_piece(len, STRUCTURE_GRAIN, now(), Ripe::ALL, true, &mut dropped, || {
        let block = make();
        made += u64::from(block.is_some());
        block
    });
    STRUCTURE_BLOCKS[set][0].fetch_add(made, Ordering::Relaxed);
    let_structures_go(set, dropped);
    let (piece, Structures(buffer, base), _) = taken?;
    STRUCTURES_HELD[set].fetch_add(piece.len, Ordering::Relaxed);
    Some((StructurePiece(piece, lived, AtomicBool::new(false)), buffer, base + piece.start))
}

/// The blocks of structures of one [`Lived`], for the report.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct StructureBlocks {
    /// Blocks alive.
    pub(crate) blocks: u64,
    /// Bytes structures hold in them.
    pub(crate) held: u64,
    /// Bytes of pieces given back that rest: none, a structure's piece is
    /// free at once ([`Pool::give_now`]). Read from the pool, to show it.
    pub(crate) resting: u64,
    /// Bytes free in them, and the largest free range of any.
    pub(crate) free: u64,
    pub(crate) largest: u64,
    /// Blocks made and given back since the start.
    pub(crate) made: u64,
    pub(crate) back: u64,
}

/// For the report: the blocks of structures, by [`Lived`] (short first).
pub(crate) fn structures() -> [StructureBlocks; LIVED] {
    std::array::from_fn(|set| {
        let pool = lock(&STRUCTURES[set]);
        let (free, largest) = pool.free();
        StructureBlocks {
            blocks: pool.blocks() as u64,
            held: STRUCTURES_HELD[set].load(Ordering::Relaxed),
            resting: pool.resting_bytes,
            free,
            largest,
            made: STRUCTURE_BLOCKS[set][0].load(Ordering::Relaxed),
            back: STRUCTURE_BLOCKS[set][1].load(Ordering::Relaxed),
        }
    })
}

static STAGED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn staged() -> u64 {
    STAGED.load(Ordering::Relaxed)
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
pub(crate) fn memory() -> [u64; 2] {
    [
        lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20),
        lock(&STAGING).blocks() as u64 * (STAGING_BLOCK >> 20),
    ]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        STAGED.fetch_sub(self.0.len, Ordering::Relaxed);
        lock(&STAGING).give(self.0, now());
    }
}

fn make_texture_heap(device: &ID3D12Device) -> Option<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        crate::residency::allocation_error(&e);
        tracing::warn!(error = %e, "no block of texture memory");
    }
    if let Some(h) = &heap
        && let Err(e) = crate::host::resident(h)
    {
        tracing::warn!(error = %e, "a block of texture memory is not resident");
        return None;
    }
    heap
}

fn make_staging_block(host: &crate::host::Host) -> Option<Upload> {
    let (buffer, data) = host.texture_staging(STAGING_BLOCK)?;
    crate::host::name(&buffer, || "staging of textures (a block)".into());
    Some(Upload(buffer, data))
}

/// Background worker keeping `AHEAD` empty texture heaps and 1 empty staging
/// block pre-allocated off the command-recording threads (and outside pool
/// mutexes), so `CreateHeap(64 MiB)` / `RADEON_FLAG_VM_UPDATE_WAIT` never
/// stalls `victory-list-N`.
fn wake_ahead(tex: bool, stg: bool) {
    use std::sync::{Arc, Condvar, OnceLock};
    static SIGNAL: OnceLock<Arc<(Mutex<(bool, bool)>, Condvar)>> = OnceLock::new();
    let signal = SIGNAL.get_or_init(|| {
        let pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let bg = Arc::clone(&pair);
        let _ = std::thread::Builder::new()
            .name("pool-ahead".into())
            .spawn(move || {
                loop {
                    let (want_tex, want_stg) = {
                        let mut g = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !g.0 && !g.1 {
                            g = bg.1.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                        std::mem::replace(&mut *g, (false, false))
                    };
                    let Some(host) = crate::host::host() else {
                        continue;
                    };
                    if want_tex {
                        let prewarm = PREWARM_TARGET.load(Ordering::Relaxed);
                        if prewarm > 0 {
                            let mut made = 0usize;
                            loop {
                                let need = {
                                    let pool = lock(&TEXTURES);
                                    pool.blocks() < prewarm && pool.can_grow(now())
                                };
                                if !need {
                                    break;
                                }
                                if let Some([budget, used, ..]) = host.video_memory()
                                    && budget > 0
                                    && u128::from(used) * 100 >= u128::from(budget) * 75
                                {
                                    break;
                                }
                                let heap = make_texture_heap(&host.device);
                                let made_at = crate::host::submissions().0;
                                let mut pool = lock(&TEXTURES);
                                if let Some(heap) = heap {
                                    pool.add(heap, made_at);
                                    made += 1;
                                } else {
                                    pool.note_grow_failed(now());
                                    break;
                                }
                            }
                            PREWARM_TARGET.store(0, Ordering::Relaxed);
                            let total = lock(&TEXTURES).blocks();
                            tracing::info!(
                                made,
                                total_blocks = total,
                                target_blocks = prewarm,
                                total_mb = total as u64 * (BLOCK >> 20),
                                "pool: texture blocks pre-warmed"
                            );
                        }
                        loop {
                            let target = AHEAD.min(SPARES.load(Ordering::Relaxed));
                            let memory = host.video_memory();
                            let tight = crate::host::shared_memory_pressed_at(memory)
                                || memory.is_some_and(|[budget, used, ..]| {
                                    budget > 0 && u128::from(used) * 100 >= u128::from(budget) * 88
                                });
                            if tight || target == 0 {
                                break;
                            }
                            let need = {
                                let pool = lock(&TEXTURES);
                                pool.empty_blocks() < target && pool.can_grow(now())
                            };
                            if !need {
                                break;
                            }
                            let heap = make_texture_heap(&host.device);
                            let made_at = crate::host::submissions().0;
                            let mut pool = lock(&TEXTURES);
                            if let Some(heap) = heap {
                                pool.add(heap, made_at);
                            } else {
                                pool.note_grow_failed(now());
                                break;
                            }
                        }
                    }
                    if want_stg {
                        let stg_prewarm = STAGING_PREWARM_TARGET.load(Ordering::Relaxed);
                        if stg_prewarm > 0 {
                            let mut made = 0usize;
                            loop {
                                if crate::host::shared_memory_pressed_at(host.video_memory()) {
                                    break;
                                }
                                let need = {
                                    let pool = lock(&STAGING);
                                    pool.blocks() < stg_prewarm && pool.can_grow(now())
                                };
                                if !need {
                                    break;
                                }
                                let block = make_staging_block(host);
                                let mut pool = lock(&STAGING);
                                if let Some(block) = block {
                                    pool.add(block, 0);
                                    made += 1;
                                } else {
                                    pool.note_grow_failed(now());
                                    break;
                                }
                            }
                            STAGING_PREWARM_TARGET.store(0, Ordering::Relaxed);
                            let total = lock(&STAGING).blocks();
                            tracing::info!(
                                made,
                                total_blocks = total,
                                target_blocks = stg_prewarm,
                                total_mb = total as u64 * (STAGING_BLOCK >> 20),
                                "pool: staging blocks pre-warmed"
                            );
                        }
                        loop {
                            if crate::host::shared_memory_pressed_at(host.video_memory()) {
                                break;
                            }
                            let need = {
                                let pool = lock(&STAGING);
                                pool.empty_blocks() < STAGING_AHEAD && pool.can_grow(now())
                            };
                            if !need {
                                break;
                            }
                            let block = make_staging_block(host);
                            let mut pool = lock(&STAGING);
                            if let Some(block) = block {
                                pool.add(block, 0);
                            } else {
                                pool.note_grow_failed(now());
                                break;
                            }
                        }
                    }
                }
            });
        pair
    });
    let mut g = signal.0.lock().unwrap_or_else(|e| e.into_inner());
    let prev = *g;
    g.0 |= tex;
    g.1 |= stg;
    if *g != prev {
        signal.1.notify_one();
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(
    host: &crate::host::Host,
    bytes: u64,
) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let mut dropped = Vec::new();
    let tick = now();
    let (mut taken, mut need_ahead, should_grow) = {
        let mut pool = lock(&STAGING);
        if !pool.can_fit(bytes, Ripe::ALL) {
            return None;
        }
        let taken = pool.try_take_existing(bytes, 512, tick, Ripe::ALL, true, &mut dropped);
        let need_ahead = pool.empty_blocks() < STAGING_AHEAD;
        let should_grow = taken.is_none() && pool.can_grow(tick);
        (taken, need_ahead, should_grow)
    };
    if taken.is_none() && should_grow {
        // Allocate outside `STAGING` mutex so other threads never block behind it.
        let made = make_staging_block(host);
        let mut pool = lock(&STAGING);
        if let Some(block) = made {
            pool.add(block, 0);
            taken = pool.try_take_existing(bytes, 512, now(), Ripe::ALL, true, &mut dropped);
            need_ahead = pool.empty_blocks() < STAGING_AHEAD;
        } else {
            pool.note_grow_failed(now());
            need_ahead = false;
        }
    }
    if need_ahead {
        wake_ahead(false, true);
    }
    for old in dropped {
        crate::host::retire(old);
    }
    let (piece, memory, again) = taken?;
    STAGED.fetch_add(piece.len, Ordering::Relaxed);
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    leaving: AtomicBool,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([
    query as *const (),
    add_ref as *const (),
    release as *const (),
]);

unsafe extern "system" fn query(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe {
        (*this.cast::<Reclaim>())
            .references
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>())
            .references
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            let now = now();
            let (submitted, _) = crate::host::submissions();
            let frame = crate::frame::current();
            let mut pool = lock(&TEXTURES);
            if gone.leaving.load(Ordering::Relaxed)
                && let Some(block) = pool.blocks[gone.piece.block].as_mut()
            {
                block.leaving = block.leaving.saturating_sub(gone.piece.len);
            }
            pool.give_fenced(gone.piece, now, submitted, frame);
        }
        left
    }
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly.
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else {
        return;
    };
    let Some(seen) = base.checked_sub(piece.start) else {
        return;
    };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe {
            host.device.GetCopyableFootprints(
                &desc,
                0,
                1,
                0,
                None,
                None,
                None,
                Some(&raw mut level),
            )
        };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            // (Debug only: it assumes a texture's address is its block's
            // start and its piece's offset, which this driver does not
            // keep: 56 false alarms in run pool-1.)
            tracing::debug!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .take_while(|r| r.1 >= since)
        .any(|r| r.0 == raw)
}

pub(crate) fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> =
    std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
pub(crate) fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index.
/// Every device loss with the pool in the report (runs n08, n11, n15,
/// steps-ab2, start-3 and the user's play-1125-2107) was a page fault at the
/// first byte of a texture made that very millisecond, its title slot
/// changed "at once" while lists sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

#[cfg(test)]
pub(crate) fn note_unseen_for_test(texture: &ID3D12Resource, begun: u64) {
    let raw = texture.as_raw() as usize;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    UNSEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(raw, begun);
}

#[cfg(test)]
pub(crate) fn clear_unseen_for_test(texture: &ID3D12Resource) {
    let raw = texture.as_raw() as usize;
    UNSEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&raw);
}

const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

fn with_reclaim<T>(texture: &ID3D12Resource, read: impl FnOnce(&Reclaim) -> T) -> Option<T> {
    let mut object: *mut c_void = std::ptr::null_mut();
    let mut size = size_of::<*mut c_void>() as u32;
    unsafe {
        texture
            .GetPrivateData(&KEY, &mut size, Some((&raw mut object).cast()))
            .ok()?;
        if object.is_null() {
            return None;
        }
        let read = read(&*object.cast::<Reclaim>());
        release(object);
        Some(read)
    }
}

pub(crate) fn piece_of(texture: &ID3D12Resource) -> Option<Piece> {
    with_reclaim(texture, |reclaim| reclaim.piece)
}

pub(crate) fn leaving(texture: &ID3D12Resource) {
    with_reclaim(texture, |reclaim| {
        if !reclaim.leaving.swap(true, Ordering::Relaxed)
            && let Some(block) = lock(&TEXTURES).blocks[reclaim.piece.block].as_mut()
        {
            block.leaving += reclaim.piece.len;
        }
    });
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    let made = Box::into_raw(Box::new(Reclaim {
        methods: &RECLAIM.0,
        references: AtomicU32::new(1),
        piece,
        leaving: AtomicBool::new(false),
    }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

pub(crate) fn allocation_info(
    device: &ID3D12Device,
    desc: D3D12_RESOURCE_DESC,
) -> D3D12_RESOURCE_ALLOCATION_INFO {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ask = || unsafe { device.GetResourceAllocationInfo(0, &[desc]) };
    if !*ENABLED.get_or_init(|| {
        std::env::var_os("VICTORY_TEXTURE_ALLOCATION_INFO").is_some_and(|v| v == "1")
    }) {
        return ask();
    }
    type Cache = std::collections::HashMap<[u64; 8], D3D12_RESOURCE_ALLOCATION_INFO>;
    static CACHE: std::sync::LazyLock<std::sync::RwLock<Cache>> =
        std::sync::LazyLock::new(Default::default);
    let key = [
        device.as_raw() as u64,
        desc.Alignment,
        desc.Width,
        u64::from(desc.Height)
            | u64::from(desc.DepthOrArraySize) << 32
            | u64::from(desc.MipLevels) << 48,
        u64::from(desc.Dimension.0 as u32) | u64::from(desc.Format.0 as u32) << 32,
        u64::from(desc.SampleDesc.Count) | u64::from(desc.SampleDesc.Quality) << 32,
        u64::from(desc.Layout.0 as u32),
        u64::from(desc.Flags.0 as u32),
    ];
    if let Some(info) = CACHE.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return *info;
    }
    let info = ask();
    if info.SizeInBytes != u64::MAX {
        let mut cache = CACHE.write().unwrap_or_else(|e| e.into_inner());
        if cache.len() < 8192 {
            cache.insert(key, info);
        }
    }
    info
}

/// `D3D12_RESOURCE_FLAG_USE_TIGHT_ALIGNMENT`.
const TIGHT: D3D12_RESOURCE_FLAGS = D3D12_RESOURCE_FLAGS(0x400);

/// Whether `device` places resources with tight alignment
/// (`D3D12_FEATURE_D3D12_TIGHT_ALIGNMENT`, a tier of 1 or more).
fn tight(device: &ID3D12Device) -> bool {
    static TIER: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *TIER.get_or_init(|| {
        let mut tier = 0i32;
        // SAFETY: the feature's data is one tier, written in place.
        let asked = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE(54), (&raw mut tier).cast(), size_of::<i32>() as u32)
        };
        let tier = if asked.is_ok() { tier } else { 0 };
        tracing::info!(tier, "pool: the host's tight alignment tier");
        tier
    }) >= 1
}

pub(crate) unsafe fn texture_with_growth(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    grow: bool,
) -> Option<ID3D12Resource> {
    // Asked with tight alignment where the host has it: the piece is then
    // what the host says the texture takes at the alignment it says, less
    // than 64 KiB for a small one (at 64 KiB each, 1.1 GB of 2.7 GB of
    // pieces was rounding), and as before for a large one. The host is asked
    // once and never refuses a texture for the flag, so the description the
    // size was asked for is the one the texture is made with
    // (`small_textures_placed_back_to_back_keep_their_own_bytes`).
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = 0;
    if tight(device) {
        d.Flags |= TIGHT;
    }
    let info = allocation_info(device, d);
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    // A block is a heap aligned to 64 KiB, and a piece's place in it is only
    // as aligned as that: a texture wanting more (a multisampled one wants
    // 4 MiB) would be misplaced. None comes here (the one caller sends only
    // single-sampled ones, and the heaps take no render targets); if one
    // ever does, this says so in a debug build.
    debug_assert!(info.Alignment <= 64 << 10, "a texture aligned past a block's 64 KiB: {}", info.Alignment);
    let mut dropped = Vec::new();
    let tick = now();
    let ripe = Ripe::now();
    let align = info.Alignment.max(1);
    let (mut taken, mut need_ahead, should_grow) = {
        let mut pool = lock(&TEXTURES);
        if !pool.can_fit(info.SizeInBytes, ripe) {
            return None;
        }
        let taken = pool.try_take_existing(info.SizeInBytes, align, tick, ripe, grow, &mut dropped);
        let need_ahead = grow && ripe.ahead > 0 && pool.empty_blocks() < ripe.ahead;
        let should_grow = taken.is_none() && grow && pool.can_grow(tick);
        (taken, need_ahead, should_grow)
    };
    if taken.is_none() && should_grow {
        // Allocate outside `TEXTURES` mutex so concurrent threads never block
        // behind `CreateHeap(64 MiB)` / `RADEON_FLAG_VM_UPDATE_WAIT`.
        let made = make_texture_heap(device);
        let made_at = crate::host::submissions().0;
        let mut pool = lock(&TEXTURES);
        if let Some(heap) = made {
            pool.add(heap, made_at);
            taken = pool.try_take_existing(info.SizeInBytes, align, now(), ripe, grow, &mut dropped);
            need_ahead = ripe.ahead > 0 && pool.empty_blocks() < ripe.ahead;
        } else {
            pool.note_grow_failed(now());
            need_ahead = false;
        }
    }
    if need_ahead {
        wake_ahead(true, false);
    }
    for old in dropped {
        let_go(old);
    }
    if !grow {
        IN_HOLES[usize::from(taken.is_none())].fetch_add(1, Ordering::Relaxed);
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = taken?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result =
        unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            crate::host::image_fence::placed_from(&made, &heap);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES)
                        .blocks
                        .get(piece.block)
                        .and_then(Option::as_ref)
                        .map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            let (submitted, _) = crate::host::submissions();
            lock(&TEXTURES).give_fenced(piece, now(), submitted, crate::frame::current());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || {
            calls.set(calls.get() + 1);
            None
        };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    /// A small piece takes the tightest hole, not the lowest range that fits:
    /// the big ranges stay whole for big pieces (foxhound b90bb90's test).
    #[test]
    fn a_small_piece_takes_the_tightest_hole() {
        let mut r = Ranges::new(4096);
        assert_eq!(r.take(2048, 1), Some(0));
        assert_eq!(r.take(256, 1), Some(2048));
        assert_eq!(r.take(1536, 1), Some(2304));
        r.give(0, 2048);
        // Free: the big [0, 2048) and the exact hole [3840, 4096).
        assert_eq!(r.take(256, 1), Some(3840));
        assert_eq!(r.take(2048, 1), Some(0));
        // A tie goes to the lowest.
        let mut t = Ranges::new(1024);
        for _ in 0..3 {
            t.take(256, 1);
        }
        t.give(0, 256);
        t.give(512, 256);
        assert_eq!(t.take(128, 1), Some(0));
        // Free now: the hole [128, 256) and [512, 1024). Aligned to 256 the
        // hole has no place for 128 bytes; the big range does.
        assert_eq!(t.take(128, 256), Some(512));
    }

    /// Pieces resting are not room until they have rested.
    #[test]
    fn resting_pieces_are_counted_until_they_have_rested() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let (p, _, _) = pool.take(BLOCK / 4, 1, 0, || Some(1)).unwrap();
        assert_eq!(pool.resting_bytes, 0);
        pool.give(p, 0);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        pool.reclaim(REST - 1, SPARE, false);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        pool.reclaim(REST, SPARE, false);
        assert_eq!(pool.resting_bytes, 0);
    }

    /// An emptied block past those kept stays for a while, and goes when it
    /// has been empty that long; one taken from again starts anew.
    #[test]
    fn an_emptied_block_lingers_before_it_goes() {
        let mut pool: Pool<u32> = Pool::lingering(0, 1000, 1, BLOCK);
        let whole = BLOCK / 2;
        let (a, _, _) = pool.take(whole, 1, 0, || Some(1)).unwrap();
        let (b, _, _) = pool.take(whole, 1, 0, || Some(1)).unwrap();
        let (c, _, _) = pool.take(whole, 1, 0, || Some(2)).unwrap();
        assert_eq!((a.block, b.block, c.block, pool.blocks()), (0, 0, 1, 2));
        for piece in [a, b, c] {
            pool.give(piece, 0);
        }
        // Both empty at REST: one lingers, the second is past the count.
        assert_eq!(pool.reclaim(REST, usize::MAX, false), vec![2]);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.reclaim(REST + 999, usize::MAX, true).is_empty());
        // Taken from again, and empty again later: its time starts anew.
        let (d, _, _) = pool.take(whole, 1, REST + 999, || None).unwrap();
        assert_eq!(d.block, 0);
        pool.give(d, REST + 999);
        assert!(pool.reclaim(2 * REST + 999, usize::MAX, true).is_empty());
        assert!(pool.reclaim(2 * REST + 1998, usize::MAX, true).is_empty());
        assert_eq!(pool.reclaim(2 * REST + 1999, usize::MAX, true), vec![1]);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn staging_linger_config_scales_for_low_ram_and_honours_override() {
        let gib = 1u64 << 30;
        // Default: >18 GiB keeps full 2,560 MiB linger; <=18 GiB disables it.
        assert_eq!(
            staging_linger_config(None, Some(32 * gib)),
            (STAGING_LINGER, STAGING_LINGERING, "default")
        );
        assert_eq!(
            staging_linger_config(None, Some(24 * gib)),
            (STAGING_LINGER, STAGING_LINGERING, "default")
        );
        assert_eq!(
            staging_linger_config(None, Some(16 * gib)),
            (0, 0, "auto (<=18 GiB RAM)")
        );
        assert_eq!(
            staging_linger_config(None, Some(15 * gib)),
            (0, 0, "auto (<=18 GiB RAM)")
        );
        assert_eq!(
            staging_linger_config(None, None),
            (STAGING_LINGER, STAGING_LINGERING, "default")
        );
        // Empty string behaves like unset.
        assert_eq!(
            staging_linger_config(Some("  "), Some(16 * gib)),
            (0, 0, "auto (<=18 GiB RAM)")
        );
        // Explicit overrides work on any host RAM and clamp to STAGING_LINGERING.
        assert_eq!(
            staging_linger_config(Some("0"), Some(32 * gib)),
            (0, 0, "VICTORY_STAGING_LINGER_MB")
        );
        assert_eq!(
            staging_linger_config(Some("1"), Some(16 * gib)),
            (STAGING_LINGER, 1, "VICTORY_STAGING_LINGER_MB")
        );
        assert_eq!(
            staging_linger_config(Some("256"), Some(16 * gib)),
            (STAGING_LINGER, 16, "VICTORY_STAGING_LINGER_MB")
        );
        assert_eq!(
            staging_linger_config(Some("999999"), Some(16 * gib)),
            (STAGING_LINGER, STAGING_LINGERING, "VICTORY_STAGING_LINGER_MB")
        );
        // Invalid value falls back to automatic.
        assert_eq!(
            staging_linger_config(Some("bogus"), Some(16 * gib)),
            (0, 0, "auto (<=18 GiB RAM)")
        );
    }

    #[test]
    fn disabled_staging_linger_reclaims_past_kept_after_rest() {
        let mut pool: Pool<u32> = Pool::lingering(STAGING_KEPT, 0, 0, STAGING_BLOCK);
        let mut next = 0u32;
        let mut pieces = Vec::new();
        for _ in 0..5 {
            let (p, _, _) = pool
                .take(STAGING_BLOCK, 512, 0, || {
                    next += 1;
                    Some(next)
                })
                .unwrap();
            pieces.push(p);
        }
        assert_eq!(pool.blocks(), 5);
        for p in pieces {
            pool.give(p, 0);
        }
        // Before REST expires, nothing is reclaimed.
        assert!(pool.reclaim(REST - 1, SPARE_WITH_ROOM, true).is_empty());
        assert_eq!(pool.blocks(), 5);
        // At REST, everything past STAGING_KEPT (2) is reclaimed immediately.
        let dropped = pool.reclaim(REST, SPARE_WITH_ROOM, true);
        assert_eq!(dropped.len(), 5 - STAGING_KEPT);
        assert_eq!(pool.blocks(), STAGING_KEPT);
    }

    #[test]
    fn staging_rest_recycles_pieces_after_shorter_interval() {
        let mut pool: Pool<u32> = Pool::lingering_with_rest(
            STAGING_KEPT,
            STAGING_LINGER,
            STAGING_LINGERING,
            STAGING_BLOCK,
            STAGING_REST,
        );
        let (p, _, _) = pool.take(STAGING_BLOCK, 512, 0, || Some(1)).unwrap();
        pool.give(p, 100);
        assert_eq!(pool.resting_bytes, STAGING_BLOCK);
        // Still resting just before STAGING_REST elapses.
        assert!(pool.reclaim(100 + STAGING_REST - 1, STAGING_KEPT, false).is_empty());
        assert_eq!(pool.resting_bytes, STAGING_BLOCK);
        // Free again at 100 + STAGING_REST, reusing the single block without growing.
        assert!(pool.reclaim(100 + STAGING_REST, STAGING_KEPT, false).is_empty());
        assert_eq!(pool.resting_bytes, 0);
        let (p2, b2, again) = pool
            .take(STAGING_BLOCK, 512, 100 + STAGING_REST, || panic!("must reuse"))
            .unwrap();
        assert_eq!((p2.block, b2, again), (0, 1, true));
    }

    /// A pool of smaller blocks cuts a piece of a whole block from one of
    /// its own, and turns a larger piece down.
    #[test]
    fn a_pool_of_smaller_blocks_holds_a_piece_of_a_whole_one() {
        let small = BLOCK / 4;
        let mut pool: Pool<u32> = Pool::lingering(0, 0, 0, small);
        let mut made = 0;
        let mut make = || {
            made += 1;
            Some(made)
        };
        let (a, first, _) = pool.take(small, 512, 0, &mut make).unwrap();
        let (b, second, _) = pool.take(small / 2, 512, 0, &mut make).unwrap();
        assert_eq!((a.start, a.len, first), (0, small, 1));
        assert_eq!((b.block, second), (1, 2));
        assert!(pool.take(small + 512, 512, 0, &mut make).is_none());
        assert_eq!(pool.blocks(), 2);
        pool.give(a, 0);
        pool.give(b, 0);
        assert_eq!(pool.reclaim(REST, usize::MAX, false).len(), 2);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block
                || p.start + p.len <= q.start
                || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    /// A texture placed in a heap holds no reference to it that its count
    /// shows (this host, 2026-11-25: 1 before placing, 1 with the texture):
    /// the pool must not count on one, and does not (a block goes only with
    /// every piece back and rested, [`Pool::rested`]). Said here, and the
    /// count is the same again once the texture went.
    #[test]
    fn a_placed_texture_holds_its_heap() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: 1 << 20,
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        unsafe { host.device.CreateHeap(&desc, &mut heap) }.unwrap();
        let heap = heap.unwrap();
        let before = crate::host::references(&heap);
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: a live heap, a valid description.
        unsafe {
            host.device.CreatePlacedResource(
                &heap,
                0,
                &texture_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
        }
        .unwrap();
        let made = made.unwrap();
        let held = crate::host::references(&heap);
        println!("heap references: {before} before placing, {held} with a texture in it");
        assert!(held >= before);
        drop(made);
        assert_eq!(crate::host::references(&heap), before);
    }

    /// Small textures placed back to back in one heap, each at the size and
    /// alignment the device reports for the way it was asked (alignment 0,
    /// alignment 4 KiB, the tight flag), keep their own bytes: every level
    /// of each is written with bytes of its own and read back by a copy,
    /// then read by a shader through a view of the whole chain and through
    /// one of each level, which must see what it sees of the same texture
    /// on a 64 KiB multiple. A texture the card lays out outside the bytes
    /// it reported lands on a neighbour. The first piece starts 0x6000 into
    /// its heap and is a 256x256 block-compressed texture of 7 levels: the
    /// kind and the place of the two device losses of 2026-11-25 with small
    /// textures at 4 KiB, whose cause was not proven (they do not happen
    /// here).
    #[test]
    fn small_textures_placed_back_to_back_keep_their_own_bytes() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let Some(host) = crate::host::host() else {
            return;
        };
        let device = &host.device;
        let tex = |format, side: u32, levels: u16, layers: u16| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(side),
            Height: side,
            DepthOrArraySize: layers,
            MipLevels: levels,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let kinds = [
            ("BC1 256 7 levels", tex(DXGI_FORMAT_BC1_UNORM, 256, 7, 1)),
            ("BC3 256 7 levels", tex(DXGI_FORMAT_BC3_UNORM, 256, 7, 1)),
            ("BC7 256 9 levels", tex(DXGI_FORMAT_BC7_UNORM, 256, 9, 1)),
            ("BC7 128 8 levels", tex(DXGI_FORMAT_BC7_UNORM, 128, 8, 1)),
            ("BC1 64 7 levels", tex(DXGI_FORMAT_BC1_UNORM, 64, 7, 1)),
            ("BC3 4 1 level", tex(DXGI_FORMAT_BC3_UNORM, 4, 1, 1)),
            ("RGBA8 64 1 level", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 1, 1)),
            ("RGBA8 64 7 levels", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 64, 7, 1)),
            ("RGBA8 128 1 level", tex(DXGI_FORMAT_R8G8B8A8_UNORM, 128, 1, 1)),
            ("BC1 256 1 level, 4 layers", tex(DXGI_FORMAT_BC1_UNORM, 256, 1, 4)),
            ("BC7 512 10 levels", tex(DXGI_FORMAT_BC7_UNORM, 512, 10, 1)),
        ];
        let modes = [
            ("alignment 0", 0u64, D3D12_RESOURCE_FLAG_NONE),
            ("alignment 4 KiB", 4096, D3D12_RESOURCE_FLAG_NONE),
            ("the tight flag", 0, TIGHT),
        ];
        // Two texels of one level through one view, to `seen`.
        const READ: &str = r#"
#define RS "DescriptorTable(SRV(t0)), RootConstants(num32BitConstants=4, b0), UAV(u0)"
Texture2DArray<float4> tex : register(t0);
cbuffer C : register(b0) { uint level; uint layer; uint slot; uint side; };
RWStructuredBuffer<float4> seen : register(u0);
[RootSignature(RS)] [numthreads(1, 1, 1)]
void main() {
    seen[slot * 2] = tex.Load(int4(0, 0, layer, level));
    seen[slot * 2 + 1] = tex.Load(int4(side / 2, side / 2, layer, level));
}
"#;
        // What the shader saw of (kind and round, whole chain or one level,
        // subresource) with the texture on a 64 KiB multiple.
        let mut reference: std::collections::HashMap<(usize, bool, usize), [u32; 8]> = std::collections::HashMap::new();
        let mut compared = 0usize;
        // The byte of texture `t`, subresource `s`, row `r`, column `b`.
        let byte = |t: usize, s: usize, r: usize, b: usize| {
            (t.wrapping_mul(131) ^ s.wrapping_mul(31) ^ r.wrapping_mul(7) ^ b.wrapping_mul(3)).wrapping_add(t + s) as u8
        };
        // SAFETY: plain creations and calls on a live device throughout; the
        // mappings are of buffers this test owns and are written and read
        // inside their sizes.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut signalled = 0u64;
            let (root, pso) = {
                use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
                let mut code = None;
                let mut errors: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
                let compiled = D3DCompile(
                    READ.as_ptr().cast(),
                    READ.len(),
                    windows::core::s!("read"),
                    None,
                    None,
                    windows::core::s!("main"),
                    windows::core::s!("cs_5_1"),
                    0,
                    0,
                    &mut code,
                    Some(&mut errors),
                );
                if let Some(errors) = errors {
                    let text = std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize());
                    println!("{}", String::from_utf8_lossy(text));
                }
                compiled.unwrap();
                let code = code.unwrap();
                let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
                let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
                let pso: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                        ..Default::default()
                    })
                    .unwrap();
                (root, pso)
            };
            let turn = |resource: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(resource),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: before,
                        StateAfter: after,
                    }),
                },
            };
            let buffer = |bytes: u64, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, flags: D3D12_RESOURCE_FLAGS| {
                let mut made: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: bytes,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            Flags: flags,
                            ..Default::default()
                        },
                        state,
                        None,
                        &mut made,
                    )
                    .unwrap();
                made.unwrap()
            };
            let mut failures: Vec<String> = Vec::new();
            for (mode, alignment, flags) in modes {
                let heap = {
                    let mut heap: Option<ID3D12Heap> = None;
                    device
                        .CreateHeap(
                            &D3D12_HEAP_DESC {
                                SizeInBytes: 16 << 20,
                                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                                Alignment: 0,
                                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                            },
                            &mut heap,
                        )
                        .unwrap();
                    heap.unwrap()
                };
                // Each kind three times over, so that every kind has every
                // other as a neighbour on some side.
                struct Placed {
                    name: &'static str,
                    /// The kind and the round: the same bytes go into it
                    /// however it is placed.
                    key: usize,
                    desc: D3D12_RESOURCE_DESC,
                    texture: ID3D12Resource,
                    layouts: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
                    rows: Vec<u32>,
                    row_bytes: Vec<u64>,
                    base: u64,
                    at: u64,
                    len: u64,
                }
                let mut placed: Vec<Placed> = Vec::new();
                // Not on a 64 KiB multiple, where the alignment allows it.
                let mut cursor = 0x6000u64;
                let mut total = 0u64;
                for round in 0..3 {
                    for (i, (name, desc)) in kinds.iter().enumerate() {
                        let (name, mut d) = (*name, *desc);
                        // Other neighbours each round.
                        if (i + round) % 3 == 2 && round != 0 {
                            continue;
                        }
                        d.Alignment = alignment;
                        d.Flags = flags;
                        let info = device.GetResourceAllocationInfo(0, &[d]);
                        if info.SizeInBytes == u64::MAX {
                            if round == 0 {
                                println!("{mode}: {name}: refused by the device");
                            }
                            continue;
                        }
                        if round == 0 {
                            println!("{mode}: {name}: {} bytes at {}", info.SizeInBytes, info.Alignment);
                        }
                        let at = cursor.next_multiple_of(info.Alignment.max(1));
                        let mut made: Option<ID3D12Resource> = None;
                        if let Err(e) = device.CreatePlacedResource(&heap, at, &d, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made) {
                            println!("{mode}: {name}: not placed at {at:#x}: {e}");
                            continue;
                        }
                        cursor = at + info.SizeInBytes;
                        let subs = usize::from(d.MipLevels) * usize::from(d.DepthOrArraySize);
                        let mut layouts = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); subs];
                        let (mut rows, mut row_bytes, mut bytes) = (vec![0u32; subs], vec![0u64; subs], 0u64);
                        device.GetCopyableFootprints(
                            &d,
                            0,
                            subs as u32,
                            0,
                            Some(layouts.as_mut_ptr()),
                            Some(rows.as_mut_ptr()),
                            Some(row_bytes.as_mut_ptr()),
                            Some(&raw mut bytes),
                        );
                        placed.push(Placed { name, key: i * 3 + round, desc: d, texture: made.unwrap(), layouts, rows, row_bytes, base: total, at, len: info.SizeInBytes });
                        total += bytes.next_multiple_of(512);
                    }
                }
                println!("{mode}: {} textures in {} KiB of the heap", placed.len(), (cursor - 0x6000) >> 10);
                let none = D3D12_RESOURCE_FLAG_NONE;
                let up = buffer(total, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, none);
                let back = buffer(total, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, none);
                let reads: usize = placed.iter().map(|p| p.layouts.len() * 2).sum();
                let seen = buffer(
                    reads as u64 * 32,
                    D3D12_HEAP_TYPE_DEFAULT,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                );
                let seen_back = buffer(reads as u64 * 32, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, none);
                let views: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: reads as u32,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                    .unwrap();
                let mut data = std::ptr::null_mut();
                up.Map(0, None, Some(&raw mut data)).unwrap();
                let bytes = std::slice::from_raw_parts_mut(data.cast::<u8>(), total as usize);
                for p in &placed {
                    let t = p.key;
                    for (s, layout) in p.layouts.iter().enumerate() {
                        for r in 0..p.rows[s] as usize {
                            let row = (p.base + layout.Offset) as usize + r * layout.Footprint.RowPitch as usize;
                            for b in 0..p.row_bytes[s] as usize {
                                bytes[row + b] = byte(t, s, r, b);
                            }
                        }
                    }
                }
                up.Unmap(0, None);
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: index as u32 },
                };
                let rows_of = |buffer: &ID3D12Resource, p: &Placed, s: usize| {
                    let mut footprint = p.layouts[s];
                    footprint.Offset += p.base;
                    D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                    }
                };
                // All written first, then all read: a texture written over
                // by a later neighbour shows.
                for p in &placed {
                    for s in 0..p.layouts.len() {
                        list.CopyTextureRegion(&part(&p.texture, s), 0, 0, 0, &rows_of(&up, p, s), None);
                    }
                }
                for p in &placed {
                    list.ResourceBarrier(&[turn(&p.texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                }
                for p in &placed {
                    for s in 0..p.layouts.len() {
                        list.CopyTextureRegion(&rows_of(&back, p, s), 0, 0, 0, &part(&p.texture, s), None);
                    }
                }
                // Then every level of each is read by a shader, through a
                // view of the whole chain and through one of that level.
                for p in &placed {
                    list.ResourceBarrier(&[turn(
                        &p.texture,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    )]);
                }
                list.SetDescriptorHeaps(&[Some(views.clone())]);
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetComputeRootUnorderedAccessView(2, seen.GetGPUVirtualAddress());
                let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
                let (cpu, gpu) = (views.GetCPUDescriptorHandleForHeapStart(), views.GetGPUDescriptorHandleForHeapStart());
                let mut slots: Vec<(usize, bool, usize)> = Vec::new();
                for p in &placed {
                    let (levels, layers) = (u32::from(p.desc.MipLevels), u32::from(p.desc.DepthOrArraySize));
                    for s in 0..p.layouts.len() {
                        let (level, layer) = (s as u32 % levels, s as u32 / levels);
                        let side = (p.desc.Width as u32 >> level).max(1);
                        for whole in [true, false] {
                            let slot = slots.len();
                            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                Format: p.desc.Format,
                                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                                        MostDetailedMip: if whole { 0 } else { level },
                                        MipLevels: if whole { levels } else { 1 },
                                        FirstArraySlice: 0,
                                        ArraySize: layers,
                                        PlaneSlice: 0,
                                        ResourceMinLODClamp: 0.0,
                                    },
                                },
                            };
                            device.CreateShaderResourceView(
                                &p.texture,
                                Some(&view),
                                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu.ptr + slot * step },
                            );
                            list.SetComputeRootDescriptorTable(0, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu.ptr + (slot * step) as u64 });
                            let constants = [if whole { level } else { 0 }, layer, slot as u32, side];
                            list.SetComputeRoot32BitConstants(1, 4, constants.as_ptr().cast(), 0);
                            list.Dispatch(1, 1, 1);
                            slots.push((p.key, whole, s));
                        }
                    }
                }
                list.ResourceBarrier(&[turn(&seen, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyResource(&seen_back, &seen);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                signalled += 1;
                queue.Signal(&fence, signalled).unwrap();
                // (A null event: the call returns when the fence is there.)
                fence.SetEventOnCompletion(signalled, windows::Win32::Foundation::HANDLE::default()).unwrap();
                if let Err(e) = device.GetDeviceRemovedReason() {
                    failures.push(format!("{mode}: the device was removed: {e}"));
                    break;
                }
                let mut data = std::ptr::null_mut();
                back.Map(0, None, Some(&raw mut data)).unwrap();
                let bytes = std::slice::from_raw_parts(data.cast::<u8>(), total as usize);
                for (t, p) in placed.iter().enumerate() {
                    let wrong = p.layouts.iter().enumerate().find(|&(s, layout)| {
                        (0..p.rows[s] as usize).any(|r| {
                            let row = (p.base + layout.Offset) as usize + r * layout.Footprint.RowPitch as usize;
                            (0..p.row_bytes[s] as usize).any(|b| bytes[row + b] != byte(p.key, s, r, b))
                        })
                    });
                    if let Some((s, _)) = wrong {
                        failures.push(format!(
                            "{mode}: texture {t} ({}) at {:#x}, {} bytes: subresource {s} does not hold its bytes",
                            p.name, p.at, p.len
                        ));
                    }
                }
                back.Unmap(0, None);
                let mut data = std::ptr::null_mut();
                seen_back.Map(0, None, Some(&raw mut data)).unwrap();
                let texels = std::slice::from_raw_parts(data.cast::<[u32; 8]>(), reads);
                let first = reference.is_empty();
                let mut differ = 0usize;
                for (slot, at) in slots.iter().enumerate() {
                    if first {
                        reference.insert(*at, texels[slot]);
                    } else if let Some(there) = reference.get(at) {
                        compared += 1;
                        if *there != texels[slot] {
                            differ += 1;
                            if differ <= 8 {
                                let name = placed.iter().find(|p| p.key == at.0).map_or("", |p| p.name);
                                failures.push(format!(
                                    "{mode}: {name} (key {}), {} view, subresource {}: the shader read {:x?}, on a 64 KiB multiple {:x?}",
                                    at.0,
                                    if at.1 { "whole" } else { "one level" },
                                    at.2,
                                    texels[slot],
                                    there
                                ));
                            }
                        }
                    }
                }
                println!("{mode}: {} shader reads, {differ} differ from those on a 64 KiB multiple", slots.len());
                seen_back.Unmap(0, None);
            }
            // The reads say something: the shader wrote, and what it read
            // differs from texture to texture.
            let distinct: std::collections::HashSet<[u32; 8]> = reference.values().copied().collect();
            println!("{} reference reads, {} distinct, {compared} compared", reference.len(), distinct.len());
            assert!(distinct.len() > reference.len() / 4, "the shader's reads say nothing");
            assert!(compared > 100);
            assert!(failures.is_empty(), "{failures:#?}");
        }
    }

    #[test]
    fn fullest_first_segregates_small_and_packs_fullest_block() {
        let mut pool: Pool<u32> = Pool::new_fullest(8);
        let mut next = 0u32;
        let mut make = || {
            next += 1;
            Some(next)
        };
        // First big piece opens block 0 (large class).
        let (b0_a, _, _) = pool.take(1 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(b0_a.block, 0);
        // Second big piece packs into block 0 rather than opening a new block.
        let (b0_b, _, _) = pool.take(1 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(b0_b.block, 0);
        // Force a second large block (block 1) by taking a 32 MiB piece twice.
        let (b0_big, _, _) = pool.take(32 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(b0_big.block, 0);
        let (b1_big, _, _) = pool.take(32 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(b1_big.block, 1);
        // Block 0 has 34 MiB out, block 1 has 32 MiB out: next 1 MiB big piece
        // goes into fuller block 0.
        let (b0_c, _, _) = pool.take(1 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(b0_c.block, 0);
        // Free b1_big so block 1 becomes empty after REST and clears its size class.
        pool.give(b1_big, 0);
        let _ = pool.reclaim(REST, 8, true);
        assert_eq!(pool.blocks[1].as_ref().unwrap().small, None);
        // A small piece takes empty block 1 (starting a dedicated small-piece block)
        // instead of fragmenting large block 0, and subsequent small pieces pack
        // into block 1 while large pieces continue packing into block 0.
        let (s1, _, _) = pool.take(64 << 10, 64 << 10, REST, &mut make).unwrap();
        assert_eq!(s1.block, 1, "small piece claims empty block instead of fragmenting large block");
        assert_eq!(pool.blocks[1].as_ref().unwrap().small, Some(true));
        let (s2, _, _) = pool.take(128 << 10, 64 << 10, REST, &mut make).unwrap();
        assert_eq!(s2.block, 1, "subsequent small pieces pack into small block");
        let (b0_d, _, _) = pool.take(1 << 20, 64 << 10, REST, &mut make).unwrap();
        assert_eq!(b0_d.block, 0, "large pieces keep packing into fullest large block");
    }

    #[test]
    fn ripe_prefers_finished_blocks_even_when_ahead_is_zero() {
        let mut pool: Pool<u32> = Pool::new_fullest(4);
        // Block 0: unripe (made at submission 10), empty.
        let unripe_idx = pool.add(100, 10);
        // Block 1: ripe (made at submission 2), empty.
        let ripe_idx = pool.add(200, 2);
        let ripe_zero_ahead = Ripe {
            started: 10,
            finished: 5,
            ahead: 0,
        };
        assert!(!ripe_zero_ahead.is(pool.blocks[unripe_idx].as_ref().unwrap()));
        assert!(ripe_zero_ahead.is(pool.blocks[ripe_idx].as_ref().unwrap()));

        let mut dropped = Vec::new();
        // With `ahead == 0`, primary allocation must still pick the ripe block,
        // never mixing in unripe blocks ahead of ripe ones.
        let (p1, _, _) = pool
            .try_take_existing(32 << 20, 64 << 10, 0, ripe_zero_ahead, true, &mut dropped)
            .expect("should take from ripe block");
        assert_eq!(p1.block, ripe_idx);
        let (p2, _, _) = pool
            .try_take_existing(32 << 20, 64 << 10, 0, ripe_zero_ahead, true, &mut dropped)
            .expect("should finish filling ripe block");
        assert_eq!(p2.block, ripe_idx);

        // Once ripe blocks are full: `grow == false` refuses the unripe block,
        // while `grow == true` falls back to it cleanly.
        assert!(
            pool.try_take_existing(1 << 20, 64 << 10, 0, ripe_zero_ahead, false, &mut dropped)
                .is_none()
        );
        let (p3, _, _) = pool
            .try_take_existing(1 << 20, 64 << 10, 0, ripe_zero_ahead, true, &mut dropped)
            .expect("grow == true falls back to unripe block when no ripe block fits");
        assert_eq!(p3.block, unripe_idx);
    }

    #[cfg(windows)]
    #[test]
    fn made_now_records_fresh_and_unseen_tracking() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        unsafe {
            host.device
                .CreateCommittedResource(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut tex,
                )
                .expect("committed texture");
        }
        let tex = tex.unwrap();
        let raw = tex.as_raw() as usize;
        made_now(&tex);
        assert!(fresh(&tex));
        assert!(
            UNSEEN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&raw),
            "made_now must record texture in UNSEEN"
        );
        let finished = crate::host::submissions().1;
        let future = finished.saturating_add(4);
        note_unseen_for_test(&tex, future);
        assert_eq!(begun_before(&tex), Some(future));
        clear_unseen_for_test(&tex);
        assert_eq!(begun_before(&tex), None);
    }

    #[test]
    fn reclaim_retires_emptied_draining_block_past_spare_cap() {
        let mut pool: Pool<u32> = Pool::new_fullest(8);
        let (p, _, _) = pool.take(1 << 20, 64 << 10, 0, || Some(42)).unwrap();
        pool.blocks[p.block].as_mut().unwrap().draining = true;
        pool.give(p, 0);
        // Even with limit = 8 empty spares allowed, a block explicitly marked
        // draining must return to the driver as soon as it empties.
        assert_eq!(pool.reclaim(REST, 8, true), vec![42]);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn fenced_texture_piece_reuses_after_bury_lag_before_wall_clock_rest() {
        let mut pool: Pool<u32> = Pool::new_fullest(4);
        let (p, _, _) = pool.take(1 << 20, 64 << 10, 0, || Some(7)).unwrap();
        pool.give_fenced(p, 100, 50, 10);
        assert_eq!(pool.resting_bytes, 1 << 20);
        // Before bury lag clears and before REST elapses: still resting.
        assert!(pool.reclaim_full(200, 4, false, true, 65, 13).is_empty());
        assert_eq!(pool.resting_bytes, 1 << 20);
        // Once bury lag clears (finished >= 50 + 16, frame >= 10 + 3): freed
        // immediately without waiting 5,000 ms for REST.
        assert!(pool.reclaim_full(200, 4, false, true, 66, 13).is_empty());
        assert_eq!(pool.resting_bytes, 0);
        // Zero submission stamp falls back safely to wall-clock REST.
        let (p2, _, _) = pool.take(1 << 20, 64 << 10, 200, || panic!("reuse")).unwrap();
        pool.give_fenced(p2, 200, 0, 13);
        assert!(pool.reclaim_full(200 + REST - 1, 4, false, true, 100, 20).is_empty());
        assert_eq!(pool.resting_bytes, 1 << 20);
        assert!(pool.reclaim_full(200 + REST, 4, false, true, 100, 20).is_empty());
        assert_eq!(pool.resting_bytes, 0);
    }

    #[test]
    fn reclaim_drops_lingering_staging_blocks_under_gtt_pressure() {
        let mut pool: Pool<u32> = Pool::lingering_with_rest(
            STAGING_KEPT,
            STAGING_LINGER,
            STAGING_LINGERING,
            STAGING_BLOCK,
            STAGING_REST,
        );
        let mut next = 0u32;
        let mut pieces = Vec::new();
        for _ in 0..4 {
            let (p, _, _) = pool
                .take(STAGING_BLOCK, 512, 0, || {
                    next += 1;
                    Some(next)
                })
                .unwrap();
            pieces.push(p);
        }
        for p in pieces {
            pool.give(p, 0);
        }
        // Without GTT pressure, emptied blocks linger for 10 min.
        assert!(pool.reclaim_full(STAGING_REST, STAGING_KEPT, true, true, 0, 0).is_empty());
        assert_eq!(pool.blocks(), 4);
        // Under GTT pressure (`allow_linger = false`, `limit = 0`), all empty
        // blocks are retired immediately.
        let dropped = pool.reclaim_full(STAGING_REST + 10, 0, true, false, 0, 0);
        assert_eq!(dropped.len(), 4);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn prewarm_and_spares_tighten_under_hwrt_and_gtt_pressure() {
        let gib = 1u64 << 30;
        let budget_20g = 18_814 << 20;
        // Under HWRT without override: 4 GiB (64 blocks), vs 8 GiB (128 blocks) without HWRT.
        assert_eq!(prewarm_blocks_for(budget_20g, None, false), 128);
        assert_eq!(prewarm_blocks_for(budget_20g, None, true), 64);
        // Explicit env override still honours requested MiB up to 48% cap.
        assert_eq!(prewarm_blocks_for(budget_20g, Some(6144), true), 96);
        // GTT >= 80% or VRAM >= 92% drops spares to 0.
        assert_eq!(spares_for(Some([20 * gib, 10 * gib, 15 * gib, 12 * gib]), true), 0);
        assert_eq!(spares_for(Some([20 * gib, 19 * gib, 15 * gib, 5 * gib]), false), 0);
        assert_eq!(spares_for(Some([20 * gib, 17 * gib, 15 * gib, 5 * gib]), true), SPARE);
    }
}
