use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Memory as mem;

use crate::inplace::Placed;

mod cpu_reservation;
pub(crate) mod demand;
pub mod lazy;
pub(crate) mod residency;
pub use residency::window_written;
pub(crate) use cpu_reservation::{cpu_ask, cpu_pointer};
pub(crate) use residency::Reader;

pub struct WindowHold(
    #[allow(dead_code)] residency::WindowHold,
    #[allow(dead_code)] demand::WindowHold,
);

pub fn hold_window(at: usize, len: usize) -> WindowHold {
    WindowHold(residency::hold_window(at, len), demand::hold_window(at, len))
}

const K64: usize = 64 << 10;

pub const CELL: usize = 4 << 20;
pub const SPACE: (usize, usize) = (CELL, 1 << 37);
// Native BVH bounds add the start and length in 64-byte nodes as a dword.
const _: () = assert!(SPACE.1 >> 6 <= u32::MAX as usize);

const APPLICATION_INFO: u32 = 0;
const INSTANCE_CREATE_INFO: u32 = 1;
const DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const DEVICE_CREATE_INFO: u32 = 3;
const MEMORY_ALLOCATE_INFO: u32 = 5;
const EXPORT_MEMORY_ALLOCATE_INFO: u32 = 1_000_072_002;
const MEMORY_MAP_INFO: u32 = 1_000_271_000;
const MEMORY_UNMAP_INFO: u32 = 1_000_271_001;
const MEMORY_ALIAS_INFO_RADV: u32 = 1_000_999_001;
const API_1_4: u32 = (1 << 22) | (4 << 12);
const AMD_VENDOR_ID: u32 = 0x1002;
const INTEGRATED_GPU: u32 = 1;
const DISCRETE_GPU: u32 = 2;
const OPAQUE_WIN32: u32 = 2;
const DEVICE_LOCAL: u32 = 1;
const HOST_VISIBLE: u32 = 2;
const HOST_COHERENT: u32 = 4;
const HOST_CACHED: u32 = 8;
const READ_WRITE: u32 = 3;
const ALIAS_SPACE: u32 = 0x8000_0000;
const HIDDEN: u32 = 0x4000_0000;
const REVEAL: u32 = 0x2000_0000;
const NODE_TEST: u32 = 0x1000_0000;
const PAGED: u32 = 0x0800_0000;
const PLACE: u32 = 0x0400_0000;
const ON_CARD: u32 = 0x0200_0000;
const USAGE: u32 = 0x0100_0000;
const REPLICA: u32 = 0x0080_0000;
const NOACCESS: u32 = 0x0040_0000;
const IMAGE_WAIT: u32 = 0x0020_0000;
const STRIDE: usize = 2 << 30;
const CHUNK: usize = 0xf000_0000;

#[repr(C)]
struct ApplicationInfo {
    kind: u32,
    next: *const c_void,
    name: *const u8,
    version: u32,
    engine: *const u8,
    engine_version: u32,
    api: u32,
}

#[repr(C)]
struct InstanceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    application: *const ApplicationInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
}

#[repr(C)]
struct DeviceProperties {
    api: u32,
    driver: u32,
    vendor: u32,
    device: u32,
    kind: u32,
    name: [u8; 256],
    rest: [u64; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryType {
    flags: u32,
    heap: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct MemoryProperties {
    types: u32,
    kinds: [MemoryType; 32],
    heaps: u32,
    heap: [MemoryHeap; 16],
}

#[repr(C)]
struct QueueCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    family: u32,
    count: u32,
    priorities: *const f32,
}

#[repr(C)]
struct DeviceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    queues: u32,
    queue_infos: *const QueueCreateInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
    features: *const c_void,
}

#[repr(C)]
struct ExportInfo {
    kind: u32,
    next: *const c_void,
    handles: u32,
}

#[repr(C)]
struct AllocateInfo {
    kind: u32,
    next: *const c_void,
    size: u64,
    memory_type: u32,
}

#[repr(C)]
struct AliasInfo {
    kind: u32,
    next: *const c_void,
    address: *mut c_void,
    size: u64,
    protection: u32,
}

#[repr(C)]
struct MapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct UnmapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
}

type CreateInstance =
    unsafe extern "system" fn(*const InstanceCreateInfo, *const c_void, *mut usize) -> i32;
type EnumerateDevices = unsafe extern "system" fn(usize, *mut u32, *mut usize) -> i32;
type GetProperties = unsafe extern "system" fn(usize, *mut DeviceProperties);
type GetMemoryProperties = unsafe extern "system" fn(usize, *mut MemoryProperties);
type CreateDevice =
    unsafe extern "system" fn(usize, *const DeviceCreateInfo, *const c_void, *mut usize) -> i32;
type Allocate =
    unsafe extern "system" fn(usize, *const AllocateInfo, *const c_void, *mut u64) -> i32;
type Free = unsafe extern "system" fn(usize, u64, *const c_void);
type Map = unsafe extern "system" fn(usize, u64, u64, u64, u32, *mut *mut c_void) -> i32;
type Map2 = unsafe extern "system" fn(usize, *const MapInfo, *mut *mut c_void) -> i32;
type Unmap2 = unsafe extern "system" fn(usize, *const UnmapInfo) -> i32;

pub(crate) static VRAM_READ: AtomicU64 = AtomicU64::new(0);

static VRAM_LOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
static VRAM_HIGH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Pool {
    vram: bool,
    paged: bool,
    card: bool,
    demand: bool,
    memory: u64,
    window: usize,
    bytes: u64,
    views: u64,
    dead: bool,
    places: Vec<(usize, usize)>,
    /// A place of it, now or before, did not start and end on 64 KiB pages
    /// ([`ragged`]).
    ragged: bool,
}

struct State {
    pools: Vec<Option<Pool>>,
    /// Ids of pools taken out of `pools` whose close has not ended
    /// ([`close_pools`]): no new pool gets one of them ([`State::free_id`]).
    closing: Vec<usize>,
    views: BTreeMap<usize, (usize, u32, u64)>,
    spans: BTreeMap<usize, usize>,
    cpu_spans: BTreeMap<usize, usize>,
    mirrors: BTreeMap<usize, (ID3D12Heap, ID3D12Resource, u64)>,
    phases: BTreeMap<(usize, u64), ID3D12Resource>,
    refused: bool,
    seq: u64,
    changed: VecDeque<(u64, usize, usize)>,
}

const CHANGES: usize = 1 << 16;

impl State {
    fn touched(&mut self, at: usize, len: usize) {
        self.seq += 1;
        if self.changed.len() == CHANGES {
            self.changed.pop_front();
        }
        self.changed.push_back((self.seq, at, len));
    }

    /// Takes pool `id` out, to be closed once the lock is let go
    /// ([`close_pools`]); its id stays in `closing` until then.
    fn take_pool(&mut self, id: usize) -> Option<Pool> {
        let pool = self.pools.get_mut(id)?.take()?;
        self.closing.push(id);
        Some(pool)
    }

    /// The id for a new pool: the first slot with no pool in it and no
    /// close under way, or a slot more.
    fn free_id(&self) -> usize {
        self.pools
            .iter()
            .enumerate()
            .position(|(id, pool)| pool.is_none() && !self.closing.contains(&id))
            .unwrap_or(self.pools.len())
    }

    /// The close of `gone` has ended: their ids may go to new pools.
    fn closed(&mut self, gone: &[(usize, Pool)]) {
        self.closing
            .retain(|id| !gone.iter().any(|&(done, _)| done == *id));
    }
}

struct Um {
    device: usize,
    allocate: Allocate,
    free: Free,
    map: Map,
    map2: Map2,
    unmap2: Unmap2,
    ram: u32,
    vram: Option<(u32, u64)>,
    anchor: u64,
    image_vm_wait: bool,
    state: Mutex<State>,
}

unsafe impl Send for Um {}
unsafe impl Sync for Um {}

static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static LIVE_VRAM: AtomicU64 = AtomicU64::new(0);
/// CPU windows `[start, end)` of non-paged contiguous VRAM pools so
/// [`window_on_card`] sees them even though `residency` only tracks paged pools.
static STATIC_CARD_WINDOWS: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());
/// Mirror of `State::spans` so [`reach`] on command-list recording threads
/// reads registered spans without contending on `um.state()`.
static SPANS: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

/// VRAM headroom kept free for dynamic paged pools before static write-combined
/// pools are pinned as contiguous non-paged VRAM (2 MiB huge pages).
const STATIC_CARD_HEADROOM: u64 = 2 << 30;

/// Whether dynamic 64 KiB page residency migration is enabled (`VICTORY_PAGES=1`).
/// Off by default outside tests: static write-combined pools (`1w`/`5w`) stay on
/// contiguous 2 MiB VRAM via `VICTORY_STATIC_VRAM`, while keeping physical pools
/// contiguous eliminates `anchor_va` GPU stalls, CPU `touch_wait` stalls, and
/// 64 KiB page-table fragmentation.
pub(super) fn pages_requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_PAGES") {
        Some(v) => v != "0",
        None => cfg!(test),
    })
}

fn static_vram_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STATIC_VRAM").is_none_or(|v| v != "0"))
}

fn static_window_add(window: usize, bytes: usize) {
    if window == 0 || bytes == 0 {
        return;
    }
    STATIC_CARD_WINDOWS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push((window, window.saturating_add(bytes)));
}

fn static_window_remove(window: usize) {
    if window == 0 {
        return;
    }
    STATIC_CARD_WINDOWS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&(start, _)| start != window);
}

fn static_window_on_card(at: usize, len: usize) -> bool {
    let end = at.saturating_add(len.max(1));
    STATIC_CARD_WINDOWS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(start, stop)| at < stop && end > start)
}

/// Whether any page in `[at, at + len)` of a pool window currently resides on
/// the card (either in a static contiguous VRAM pool or in a paged pool).
pub fn window_on_card(at: usize, len: usize) -> bool {
    static_window_on_card(at, len)
        || residency::window_on_card(at, len)
        || demand::window_on_card(at, len)
}

const CARD_KEPT_FOR_HOST: u64 = 12 << 30;
const CARD_FOR_TITLE_AT_LEAST: u64 = 1 << 30;
/// What `VICTORY_TITLE_VRAM_MB` leaves the host at least, of what the CPU reaches.
const CARD_KEPT_FOR_HOST_AT_LEAST: u64 = 4 << 30;
/// Cards at or below this CPU-reachable VRAM size use a proportional default
/// title room instead of subtracting [`CARD_KEPT_FOR_HOST`], which floors
/// 8-12 GiB cards at 1 GiB and blocks both static and demand VRAM promotion.
/// Cards above 14 GiB (16, 20, 24 GiB) keep the exact `reached - 12 GiB` rule.
const CARD_PROPORTIONAL_CEIL: u64 = 14 << 30;
/// Exact `5 / 16` (`0.3125`) proportional share (~2,560 MiB on an 8 GiB card).
const CARD_PROPORTIONAL_NUM: u64 = 5;
const CARD_PROPORTIONAL_DEN: u64 = 16;

/// Card VRAM room reserved for title memory given CPU-reachable device-local
/// VRAM `reached` and an optional `VICTORY_TITLE_VRAM_MB` override.
fn title_vram_room(reached: u64, asked_mb: Option<u64>) -> u64 {
    let max_room = reached.saturating_sub(CARD_KEPT_FOR_HOST_AT_LEAST);
    match asked_mb {
        Some(mb) => mb
            .saturating_mul(1 << 20)
            .min(max_room)
            .max(CARD_FOR_TITLE_AT_LEAST),
        None if reached <= CARD_PROPORTIONAL_CEIL => (reached.saturating_mul(CARD_PROPORTIONAL_NUM)
            / CARD_PROPORTIONAL_DEN)
            .min(max_room)
            .max(CARD_FOR_TITLE_AT_LEAST),
        None => reached
            .saturating_sub(CARD_KEPT_FOR_HOST)
            .max(CARD_FOR_TITLE_AT_LEAST),
    }
}

/// Headroom kept free below `room` before static write-combined pools pin
/// contiguous VRAM. Equals [`STATIC_CARD_HEADROOM`] (2 GiB) whenever
/// `room >= 4 GiB` (all >=16 GiB cards); scales as `room / 2` on smaller rooms.
fn static_card_headroom(room: u64) -> u64 {
    (room / 2).min(STATIC_CARD_HEADROOM)
}

/// Whether pinning a static write-combined pool of `bytes` fits within `room`
/// while preserving [`static_card_headroom`].
fn static_card_fits(live: u64, bytes: u64, room: u64) -> bool {
    live.saturating_add(bytes)
        .saturating_add(static_card_headroom(room))
        <= room
}

const PAGES: usize = 1 << 21;
static COVER: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static WANTED: AtomicU64 = AtomicU64::new(0);
static MIRRORED: AtomicU64 = AtomicU64::new(0);
static MIRROR_GPU: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static MIRROR_BUFFER: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static MIRROR_HEAP: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static CARD_WORDS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static SHOWN: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static CARD: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
// The alias ABI installs 4 KiB pages, including partial console (64 KiB)
// pages. Counting the enclosing console page would misattribute its RAM
// neighbours to the BAR and would not prove a complete GPU mapping.
const PTE: usize = 4096;
static VRAM_PTES: [AtomicU64; SPACE.1 / (64 * PTE)] =
    [const { AtomicU64::new(0) }; SPACE.1 / (64 * PTE)];

fn pte_words(a: usize, b: usize) -> impl Iterator<Item = (usize, u64)> {
    let (first, end) = (a / PTE, b.div_ceil(PTE));
    (first / 64..end.div_ceil(64)).map(move |i| {
        let lo = first.saturating_sub(i * 64);
        let hi = (end - i * 64).min(64);
        (i, (u64::MAX << lo) & (u64::MAX >> (64 - hi)))
    })
}

fn mark_vram(at: usize, len: usize, set: bool) {
    let (a, b) = (at.max(SPACE.0), at.saturating_add(len).min(SPACE.1));
    if a >= b {
        return;
    }
    if set {
        VRAM_LOW.fetch_min(a, Ordering::Relaxed);
        VRAM_HIGH.fetch_max(b, Ordering::Relaxed);
    }
    for (i, mask) in pte_words(a, b) {
        if mask == u64::MAX {
            VRAM_PTES[i].store(if set { mask } else { 0 }, Ordering::Release);
        } else if set {
            VRAM_PTES[i].fetch_or(mask, Ordering::Release);
        } else {
            VRAM_PTES[i].fetch_and(!mask, Ordering::Release);
        }
    }
}

static REFUSED: AtomicBool = AtomicBool::new(false);

fn pages(at: usize, len: usize) -> std::ops::Range<usize> {
    (at >> 16)..(at.saturating_add(len).saturating_add(K64 - 1) >> 16).min(PAGES)
}

fn mark(map: &[AtomicU64], at: usize, len: usize, on: bool) {
    for page in pages(at, len) {
        let bit = 1u64 << (page % 64);
        if on {
            map[page / 64].fetch_or(bit, Ordering::Release);
        } else {
            map[page / 64].fetch_and(!bit, Ordering::Release);
        }
    }
}

fn marked(map: &[AtomicU64], at: usize, len: usize) -> impl Iterator<Item = bool> + '_ {
    pages(at, len.max(1)).map(|page| map[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0)
}

fn inside(at: usize, len: usize) -> bool {
    at >= SPACE.0 && at.checked_add(len.max(1)).is_some_and(|end| end <= SPACE.1)
}

/// Whether `pool` is the card's own memory, alive and shown at one place:
/// what [`card`] marks its places as on [`CARD`].
fn alone(pool: &Pool) -> bool {
    pool.vram && !pool.dead && pool.places.len() == 1
}

fn card(pool: &Pool) {
    let alone = alone(pool);
    for &(at, len) in &pool.places {
        mark(&CARD, at, len, alone);
    }
}

/// Whether a place does not start and end on 64 KiB pages: the first or
/// last page of its marks on [`CARD`] then holds bytes that are not its own.
fn ragged(at: usize, len: usize) -> bool {
    (at | len) & (K64 - 1) != 0
}

/// `map` showed a card pool at one more place.
fn place_added(pool: &mut Pool, at: usize, len: usize, quick: bool) {
    let was = alone(pool);
    pool.places.push((at, len));
    pool.ragged |= ragged(at, len);
    card_after(pool, was, Some((at, len)), quick);
}

/// `forget` took a card pool's view at `base` away, all but `left` of it,
/// and unmarked the part that went.
fn place_cut(pool: &mut Pool, base: usize, left: [Option<(usize, usize)>; 2], quick: bool) {
    let was = alone(pool);
    pool.places.retain(|&(place, _)| place != base);
    pool.places.extend(left.into_iter().flatten());
    pool.ragged |= left.iter().flatten().any(|&(at, len)| ragged(at, len));
    card_after(pool, was, None, quick);
}

/// The marks on [`CARD`] of a card pool's places after `map` or `forget`
/// changed them. `was` is what [`alone`] said before the change and `new`
/// the place it added; `forget` adds none, because what it leaves of a view
/// lies inside that view.
///
/// Not `quick`: all of them are marked again ([`card`]), as before.
///
/// `quick` ([`card_marks`], the default): the same marks,
/// without the ones that change nothing. A pool that is not alone and never
/// had a ragged place has all its places unmarked already:
///
/// - with no place there is nothing marked; when it stops being alone or
///   dies, all its places are unmarked (marked again, here or in
///   `pool_gone`); a place it takes while not alone is unmarked here, and
///   what `forget` leaves of a place lies inside it;
/// - nothing else marks its pages. Only the place of a pool that is alone
///   is ever marked; places are views, which do not overlap, and a place
///   that starts and ends on 64 KiB pages shares no page with a range it
///   does not overlap.
///
/// So when the pool was not alone and still is not, only `new` needs its
/// marks. In every other case all places are marked again: when being alone
/// starts or stops; while it lasts, the one place there is (`forget` unmarks
/// whole pages, so a cut off the 64 KiB grid takes a page of what it leaves
/// with it); and for a pool with a ragged place, whose first or last page
/// the place of a pool that is alone may share, and mark in between.
fn card_after(pool: &Pool, was: bool, new: Option<(usize, usize)>, quick: bool) {
    if !quick || was || pool.ragged || alone(pool) {
        card(pool);
        return;
    }
    if let Some((at, len)) = new {
        mark(&CARD, at, len, false);
    }
}

/// Whether the marks that change nothing are left out ([`card_after`]): by
/// default. `VICTORY_CARD_MARKS=0` (any value but 1): off, and every change
/// of a card pool's places marks all of them again, as before.
///
/// Why (a diagnostics run): during the load the title shows a 710 MB pool
/// of the card's memory at 36 K places, one 64 KiB page a call, and each
/// call marked every place the pool had by then, 650 million marks in all:
/// 3.2 s of the title's time in `map` outside the driver's call, in the
/// four seconds of one 3.8 s loading frame. (The title's pools of physical
/// pages have places and marks only where they are not paged:
/// `VICTORY_PAGES=0`, or a driver that moves no pages.)
fn card_marks() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_CARD_MARKS")
            .is_none_or(|v| v.to_str().is_some_and(|v| v.trim() == "1"));
        if on {
            tracing::info!(
                "unified memory: a change of a card pool's places marks only what it changes, not every place of the pool (VICTORY_CARD_MARKS=1)"
            );
        }
        on
    })
}

fn recover(state: &State, at: usize, len: usize) {
    let first = at >> 16;
    let last = (at.saturating_add(len).saturating_add(K64 - 1) >> 16).min(PAGES);
    for page in first..last {
        let bit = 1u64 << (page % 64);
        if covered(state, page << 16, (page + 1) << 16) {
            COVER[page / 64].fetch_or(bit, Ordering::Release);
        } else {
            COVER[page / 64].fetch_and(!bit, Ordering::Release);
        }
    }
}

fn want(at: usize, len: usize) {
    if at < SPACE.0 || len == 0 {
        return;
    }
    let first = (at - SPACE.0) / STRIDE;
    let last = (at + len - 1 - SPACE.0) / STRIDE;
    for chunk in first..=last.min(63) {
        WANTED.fetch_or(1 << chunk, Ordering::Release);
    }
}

pub(crate) fn covers(at: u64, len: u64) -> bool {
    let end = at.saturating_add(len.max(1));
    if at < SPACE.0 as u64 || end > SPACE.1 as u64 {
        return false;
    }
    let (first, last) = ((at >> 16) as usize, ((end - 1) >> 16) as usize);
    (first..=last).all(|page| COVER[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0)
}

pub(crate) fn gpu_at(at: u64, len: u64) -> Option<u64> {
    if !covers(at, len) {
        return None;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = (SPACE.0 + chunk * STRIDE) as u64;
    if at - base + len > CHUNK as u64 {
        return None;
    }
    match MIRROR_GPU.get(chunk)?.load(Ordering::Acquire) {
        0 => None,
        gpu => {
            lazy::want(at as usize, len as usize, lazy::Who::Geometry);
            residency::heat(at as usize, len as usize, Reader::Geometry);
            Some(gpu + (at - base))
        }
    }
}

pub(crate) fn mirror_at(at: u64, len: u64) -> Option<(ID3D12Resource, u64)> {
    if !covers(at, len) {
        return None;
    }
    let found = mirror_over(at, len)?;
    lazy::want(at as usize, len as usize, lazy::Who::Mirror);
    Some(found)
}

pub(crate) fn mirror_over(at: u64, len: u64) -> Option<(ID3D12Resource, u64)> {
    if at < SPACE.0 as u64 || at.saturating_add(len) > SPACE.1 as u64 {
        return None;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = SPACE.0 + chunk * STRIDE;
    let offset = at - base as u64;
    if offset + len > CHUNK.min(SPACE.1 - base) as u64 {
        return None;
    }
    if let Some((_, buffer, _)) = mirrored(chunk) {
        return Some((buffer, offset));
    }
    let um = get()?;
    let mut state = um.state();
    if !state.mirrors.contains_key(&chunk) {
        if state.refused {
            return None;
        }
        mirror(&mut state, chunk)?;
    }
    let (_, buffer, _) = state.mirrors.get(&chunk)?;
    Some((buffer.clone(), offset))
}

pub(crate) fn mirrors() -> Vec<(usize, ID3D12Resource, u64)> {
    let Some(um) = get() else {
        return Vec::new();
    };
    let state = um.state();
    state
        .mirrors
        .iter()
        .map(|(&chunk, (_, buffer, _))| {
            (
                chunk,
                buffer.clone(),
                CHUNK.min(SPACE.1 - SPACE.0 - chunk * STRIDE) as u64,
            )
        })
        .collect()
}

pub(crate) fn mirror_wanted() {
    let missing = WANTED.load(Ordering::Acquire) & !MIRRORED.load(Ordering::Acquire);
    if missing == 0 {
        return;
    }
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    if state.refused {
        return;
    }
    for chunk in 0..64 {
        if missing & 1 << chunk != 0 && mirror(&mut state, chunk).is_none() {
            return;
        }
    }
}

pub(crate) fn own(bytes: usize, card: bool) -> Option<usize> {
    const REACH: usize = 0xE000_0000;
    if card {
        own_in(bytes, true, (REACH, SPACE.1))
    } else {
        own_in(bytes, false, (SPACE.0, REACH))
    }
}

/// [`own`] on the card, where records' 32-bit locators reach it through the
/// first mirror (`victory_shader::emit::RECORDS_SPACE` and up, the first
/// mirror's stride).
pub(crate) fn own_records_reach(bytes: usize) -> Option<usize> {
    own_in(bytes, true, (SPACE.0, SPACE.0 + STRIDE))
}

/// [`own`] between `lowest` and `highest`.
fn own_in(bytes: usize, card: bool, (lowest, highest): (usize, usize)) -> Option<usize> {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    get()?;
    let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: (highest - 1) as *mut c_void,
        Alignment: CELL,
    };
    let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    let bytes = bytes.next_multiple_of(CELL);
    let at = unsafe {
        mem::VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            bytes,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    if at == 0 {
        return None;
    }
    let (id, _) = pool(bytes as u64, card, false)?;
    if !alias(id, 0, bytes, at) {
        pool_gone(id);
        return None;
    }
    span(at, bytes);
    Some(at)
}

fn symbol<T: Copy>(library: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
    assert_eq!(size_of::<T>(), size_of::<usize>());
    let at = unsafe { GetProcAddress(library, name.as_ptr().cast()) }?;
    Some(unsafe { std::mem::transmute_copy(&at) })
}

fn card_memory(memory: &MemoryProperties) -> Option<(u32, u64)> {
    let kinds = &memory.kinds[..memory.types as usize];
    let kind = kinds
        .iter()
        .position(|k| k.flags == DEVICE_LOCAL | HOST_VISIBLE | HOST_COHERENT)?;
    let reached = memory.heap[kinds[kind].heap as usize].size;
    if reached < 4 << 30 {
        tracing::warn!(
            mb = reached >> 20,
            "unified memory: the CPU reaches too little of the card's own memory (resizable BAR off); title memory stays in RAM"
        );
        return None;
    }
    // The formula gives a 20 GB card 8 GiB for the title, and scales
    // proportionally (`5 / 16`) on <=14 GiB cards so 8-12 GiB cards are not
    // floored at 1 GiB; `VICTORY_TITLE_VRAM_MB` names the room instead (read once: `load`).
    let asked_mb = std::env::var("VICTORY_TITLE_VRAM_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let room = title_vram_room(reached, asked_mb);
    if let Some(mb) = asked_mb {
        tracing::info!(
            asked_mb = mb,
            card_mb_for_title = room >> 20,
            "unified memory: the card's room for title memory set by VICTORY_TITLE_VRAM_MB"
        );
    } else if reached <= CARD_PROPORTIONAL_CEIL {
        tracing::info!(
            reached_mb = reached >> 20,
            card_mb_for_title = room >> 20,
            "unified memory: the card's room for title memory scaled proportionally for <=14 GiB card"
        );
    }
    Some((kind as u32, room))
}

fn load() -> Option<Um> {
    crate::port_heap::said();
    let library = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
    if library.is_null() {
        return None;
    }
    let create_instance: CreateInstance = symbol(library, c"vkCreateInstance")?;
    let enumerate: EnumerateDevices = symbol(library, c"vkEnumeratePhysicalDevices")?;
    let properties: GetProperties = symbol(library, c"vkGetPhysicalDeviceProperties")?;
    let memory_properties: GetMemoryProperties =
        symbol(library, c"vkGetPhysicalDeviceMemoryProperties")?;
    let create_device: CreateDevice = symbol(library, c"vkCreateDevice")?;
    let allocate: Allocate = symbol(library, c"vkAllocateMemory")?;
    let free: Free = symbol(library, c"vkFreeMemory")?;
    let map: Map = symbol(library, c"vkMapMemory")?;
    let map2: Map2 = symbol(library, c"vkMapMemory2")?;
    let unmap2: Unmap2 = symbol(library, c"vkUnmapMemory2")?;

    // The legacy lsfg-vk layer looks up presentation commands on every
    // device, even this one, which never creates a swapchain. Advertise them
    // only when the launcher explicitly selected a legacy LSFG profile.
    let legacy_lsfg = std::env::var("VICTORY_LSFG_V1_BRIDGE").is_ok_and(|value| value == "1");
    let surface = [
        c"VK_KHR_surface".as_ptr().cast::<u8>(),
        c"VK_KHR_win32_surface".as_ptr().cast::<u8>(),
    ];
    if legacy_lsfg {
        tracing::info!("unified memory: exposing WSI for the legacy frame generation layer");
    }
    let application = ApplicationInfo {
        kind: APPLICATION_INFO,
        next: std::ptr::null(),
        name: c"victory".as_ptr().cast(),
        version: 0,
        engine: c"victory".as_ptr().cast(),
        engine_version: 0,
        api: API_1_4,
    };
    let instance_info = InstanceCreateInfo {
        kind: INSTANCE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        application: &application,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: if legacy_lsfg { surface.len() as u32 } else { 0 },
        extension_names: if legacy_lsfg {
            surface.as_ptr()
        } else {
            std::ptr::null()
        },
    };
    let mut instance = 0usize;
    if unsafe { create_instance(&instance_info, std::ptr::null(), &mut instance) } != 0 {
        return None;
    }
    let mut count = 8u32;
    let mut devices = [0usize; 8];
    unsafe { enumerate(instance, &mut count, devices.as_mut_ptr()) };
    let mut discrete = None;
    let mut integrated = None;
    for &physical in devices.iter().take(count as usize) {
        let mut p: DeviceProperties = unsafe { std::mem::zeroed() };
        unsafe { properties(physical, &mut p) };
        if p.vendor != AMD_VENDOR_ID {
            continue;
        }
        match p.kind {
            DISCRETE_GPU => {
                discrete = Some(physical);
                break;
            }
            INTEGRATED_GPU if integrated.is_none() => integrated = Some(physical),
            _ => {}
        }
    }
    // Preserve the discrete Radeon preference, including on systems with an
    // eGPU, but allow the integrated Radeon when it is the only AMD adapter.
    let (physical, is_integrated) = match discrete {
        Some(physical) => (physical, false),
        None => (integrated?, true),
    };
    let mut memory: MemoryProperties = unsafe { std::mem::zeroed() };
    unsafe { memory_properties(physical, &mut memory) };
    let kinds = &memory.kinds[..memory.types as usize];
    let ram = kinds
        .iter()
        .position(|k| k.flags == HOST_VISIBLE | HOST_COHERENT | HOST_CACHED)? as u32;
    let vram = if is_integrated {
        // RADV exposes device-local heaps on APUs too, but they still draw
        // from system RAM. Avoid migrating title pages into the VRAM carveout.
        tracing::info!("unified memory: integrated Radeon, title pages stay in system RAM");
        None
    } else {
        card_memory(&memory)
    };

    let priority = 1.0f32;
    let queue = QueueCreateInfo {
        kind: DEVICE_QUEUE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        family: 0,
        count: 1,
        priorities: &priority,
    };
    let extensions = [
        c"VK_KHR_external_memory_win32".as_ptr().cast::<u8>(),
        c"VK_KHR_swapchain".as_ptr().cast::<u8>(),
    ];
    let device_info = DeviceCreateInfo {
        kind: DEVICE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        queues: 1,
        queue_infos: &queue,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: 1 + u32::from(legacy_lsfg),
        extension_names: extensions.as_ptr(),
        features: std::ptr::null(),
    };
    let mut device = 0usize;
    if unsafe { create_device(physical, &device_info, std::ptr::null(), &mut device) } != 0 {
        return None;
    }
    let mut um = Um {
        device,
        allocate,
        free,
        map,
        map2,
        unmap2,
        ram,
        vram,
        anchor: 0,
        image_vm_wait: false,
        state: Mutex::new(State {
            pools: Vec::new(),
            closing: Vec::new(),
            views: BTreeMap::new(),
            spans: BTreeMap::new(),
            cpu_spans: BTreeMap::new(),
            mirrors: BTreeMap::new(),
            phases: BTreeMap::new(),
            refused: false,
            seq: 0,
            changed: VecDeque::new(),
        }),
    };
    let (anchor, window, _) = um.memory(K64 as u64, false)?;
    um.anchor = anchor;
    let probe = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if probe.is_null() {
        return None;
    }
    let shown = um.show(anchor, 0, K64, probe as usize)
        && unsafe {
            (window as *mut u64).write_volatile(0x756e_6966_6965_6421);
            (probe as *const u64).read_volatile() == 0x756e_6966_6965_6421
        };
    um.hide(probe as usize, K64);
    unsafe { mem::VirtualFree(probe, 0, mem::MEM_RELEASE) };
    if !shown {
        tracing::info!(
            "unified memory: the driver does not show card memory at an address of ours"
        );
        return None;
    }
    if !um.declare(SPACE.0, SPACE.1 - SPACE.0) {
        tracing::info!("unified memory: the driver does not take the title's address space");
        return None;
    }
    um.image_vm_wait = um.probe_image_wait();
    if !um.image_vm_wait {
        tracing::warn!(
            "unified memory: RADV lacks inline image VM waits (rebuild Mesa with ./setup.sh mesa); keeping host image publication fence active"
        );
    }
    if !lazy::probe(&um) || !lazy::probe_card(&um) {
        tracing::error!(
            "unified memory: the driver does not map title pages on demand (not the RADV that setup.sh builds, or RADV_VUM_KEEP is not set)"
        );
        return None;
    }
    tracing::info!(
        ram,
        vram = ?vram.map(|(kind, _)| kind),
        card_mb_for_title = vram.map_or(0, |(_, room)| room >> 20),
        image_vm_wait = um.image_vm_wait,
        "unified memory: title graphics memory is the card driver's own, shown to the title where it asks"
    );
    Some(um)
}

fn get() -> Option<&'static Um> {
    static UM: OnceLock<Option<Um>> = OnceLock::new();
    UM.get_or_init(load).as_ref()
}

pub(crate) fn active() -> bool {
    get().is_some()
}

/// Whether the loaded RADV confirmed (`VK_MEMORY_ALIAS_IMAGE_WAIT_BIT_RADV`)
/// that it waits inline for immediate SDMA VM PTE updates on private GPU-only
/// VRAM image heaps/chunks and dedicated application VRAM images. Older or
/// un-rebuilt Mesa builds return `false`, keeping `image_fence` active for all
/// committed textures.
pub(crate) fn image_vm_wait() -> bool {
    get().is_some_and(|u| u.image_vm_wait)
}

/// Whether any 64 KiB page in `[at, at + len)` is currently undergoing a
/// residency whole move (`MOVING`): allows non-critical passes like
/// `heap_textures` to defer a slot for one frame rather than blocking a
/// command-recording thread on `touch_wait`.
pub(crate) fn is_moving(at: usize, len: usize) -> bool {
    lazy::any_moving(at, len) || residency::any_moving(at, len)
}

impl Um {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn memory(&self, bytes: u64, combined: bool) -> Option<(u64, usize, bool)> {
        if combined && let Some((memory, window)) = self.card_memory(bytes) {
            return Some((memory, window, true));
        }
        self.memory_of(bytes, self.ram)
            .map(|(memory, window)| (memory, window, false))
    }

    fn paged_memory(&self, bytes: u64, card: bool) -> Option<(usize, bool)> {
        if card
            && self.card_room(bytes)
            && let Some(window) = self.paged(bytes, true)
        {
            LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
            return Some((window, true));
        }
        self.paged(bytes, false).map(|window| (window, false))
    }

    fn paged(&self, bytes: u64, card: bool) -> Option<usize> {
        self.paged_grain(bytes, K64 as u64, card)
    }

    fn paged_grain(&self, bytes: u64, grain: u64, card: bool) -> Option<usize> {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: std::ptr::null_mut(),
            size: 0,
            protection: PAGED | if card { ON_CARD } else { 0 },
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: grain,
            size: bytes,
        };
        let mut out = std::ptr::null_mut();
        let made = unsafe { (self.map2)(self.device, &info, &mut out) };
        if made != 0 || out.is_null() {
            tracing::warn!(
                mb = bytes >> 20,
                grain,
                card,
                result = made,
                "unified memory: the driver gave no pool of pages"
            );
            return None;
        }
        Some(out as usize)
    }

    fn paged_gone(&self, window: usize) {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: window as *mut c_void,
            size: 0,
            protection: PAGED,
        };
        let info = UnmapInfo {
            kind: MEMORY_UNMAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
        };
        unsafe { (self.unmap2)(self.device, &info) };
    }

    /// A place call of the driver for `runs` (a pool's window, the offset
    /// in it, the length), with what `protection` adds to it.
    fn placing(&self, runs: &[[u64; 3]], protection: u32) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: runs.as_ptr().cast_mut().cast(),
            size: runs.len() as u64,
            protection: PLACE | protection,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: 0,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 }
    }

    /// Moves the pages of `runs` to the card or off it, their copies in one
    /// submit of the driver; no run ends the moves placed so far
    /// ([`Um::settle`]).
    fn place_runs(&self, runs: &[[u64; 3]], card: bool, later: bool) -> bool {
        self.placing(
            runs,
            if card { ON_CARD } else { 0 } | if later { HIDDEN } else { 0 },
        )
    }

    /// Gives the pages of `runs` a copy on the card, which the card reads
    /// from then on, in one submit of the driver ([`Um::settle`] waits for
    /// it). Each page keeps its own frame, in memory: the CPU and the pool
    /// window stay on it and wait for nothing. The copy is right only while
    /// nobody writes the page; whoever is about to takes it away first
    /// ([`Um::collapse_runs`]). Not for a page the card writes: the write
    /// would not reach the page's own frame.
    fn replicate_runs(&self, runs: &[[u64; 3]]) -> bool {
        self.placing(runs, ON_CARD | REPLICA | HIDDEN)
    }

    /// Takes the copies on the card from the pages of `runs` that have one
    /// ([`Um::replicate_runs`]): the card reads their own frames again, from
    /// its next submission on. Nothing is copied or waited for, and no other
    /// page moves.
    fn collapse_runs(&self, runs: &[[u64; 3]]) -> bool {
        self.placing(runs, REPLICA)
    }

    fn place(&self, window: usize, offset: u64, len: usize, card: bool, later: bool) -> bool {
        self.place_runs(&[[window as u64, offset, len as u64]], card, later)
    }

    /// Ends the page moves placed so far ([`Um::place`] with `later`): waits
    /// for their copies and gives the pool windows the pages' new frames.
    fn settle(&self) -> bool {
        self.place_runs(&[], false, false)
    }

    fn usage(&self) -> Option<(u64, u64)> {
        let mut usage = [0u64; 4];
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: usage.as_mut_ptr().cast(),
            size: 0,
            protection: USAGE,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: 0,
        };
        let mut out = std::ptr::null_mut();
        (unsafe { (self.map2)(self.device, &info, &mut out) } == 0).then_some((usage[0], usage[1]))
    }

    fn paging(&self) -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if !pages_requested() {
                tracing::info!("unified memory: VICTORY_PAGES=0, each pool stays where it starts");
                return false;
            }
            let moves = self.pages_move();
            if !moves {
                tracing::warn!(
                    "unified memory: the driver does not move single pages of title memory between the PC's memory and the card (an older RADV than setup.sh builds now): each pool stays where it starts"
                );
            }
            moves
        })
    }

    fn pages_move(&self) -> bool {
        let Some(window) = self.paged(K64 as u64, false) else {
            return false;
        };
        const MARK: u64 = 0x7061_6765_6d6f_7665;
        unsafe { (window as *mut u64).write_volatile(MARK) };
        let moved = self.place(window, 0, K64, true, false)
            && unsafe { (window as *const u64).read_volatile() } == MARK
            && self.place(window, 0, K64, false, true)
            && self.settle()
            && unsafe { (window as *const u64).read_volatile() } == MARK
            && self.usage().is_some();
        self.paged_gone(window);
        moved
    }

    fn free_pool(&self, pool: &Pool, id: usize) {
        if pool.demand {
            let card = demand::closed(id);
            LIVE_VRAM.fetch_sub(card, Ordering::Relaxed);
            self.paged_gone(pool.window);
        } else if pool.paged {
            let card =
                residency::closed(id).unwrap_or(if pool.card { pool.bytes } else { 0 });
            LIVE_VRAM.fetch_sub(card, Ordering::Relaxed);
            self.paged_gone(pool.window);
        } else {
            if pool.vram {
                LIVE_VRAM.fetch_sub(pool.bytes, Ordering::Relaxed);
                static_window_remove(pool.window);
            }
            unsafe { (self.free)(self.device, pool.memory, std::ptr::null()) };
        }
    }

    fn static_card_room(&self, bytes: u64) -> bool {
        let Some((_, room)) = self.vram else {
            return false;
        };
        static_card_fits(LIVE_VRAM.load(Ordering::Relaxed), bytes, room)
    }

    fn card_room(&self, bytes: u64) -> bool {
        let Some((_, room)) = self.vram else {
            return false;
        };
        if LIVE_VRAM.load(Ordering::Relaxed).saturating_add(bytes) > room {
            static LEFT: AtomicU64 = AtomicU64::new(0);
            let times = LEFT.fetch_add(1, Ordering::Relaxed) + 1;
            if times.is_power_of_two() {
                tracing::info!(
                    mb = bytes >> 20,
                    card_mb_for_title = room >> 20,
                    times,
                    "unified memory: write-combined title memory starts in RAM, the card's room for title memory is taken"
                );
            }
            return false;
        }
        true
    }

    fn card_memory(&self, bytes: u64) -> Option<(u64, usize)> {
        let (kind, room) = self.vram?;
        if LIVE_VRAM.load(Ordering::Relaxed).saturating_add(bytes) > room {
            static LEFT: AtomicU64 = AtomicU64::new(0);
            let times = LEFT.fetch_add(1, Ordering::Relaxed) + 1;
            if times.is_power_of_two() {
                tracing::info!(
                    mb = bytes >> 20,
                    card_mb_for_title = room >> 20,
                    times,
                    "unified memory: write-combined title memory left in RAM, the card's room for title memory is taken"
                );
            }
            return None;
        }
        let got = self.memory_of(bytes, kind)?;
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
        Some(got)
    }

    fn memory_of(&self, bytes: u64, memory_type: u32) -> Option<(u64, usize)> {
        let export = ExportInfo {
            kind: EXPORT_MEMORY_ALLOCATE_INFO,
            next: std::ptr::null(),
            handles: OPAQUE_WIN32,
        };
        let info = AllocateInfo {
            kind: MEMORY_ALLOCATE_INFO,
            next: (&raw const export).cast(),
            size: bytes,
            memory_type,
        };
        let mut memory = 0u64;
        let allocated =
            unsafe { (self.allocate)(self.device, &info, std::ptr::null(), &mut memory) };
        if allocated != 0 {
            tracing::warn!(
                mb = bytes >> 20,
                memory_type,
                result = allocated,
                "unified memory: the driver gave no memory"
            );
            return None;
        }
        let mut window = std::ptr::null_mut();
        let mapped = unsafe { (self.map)(self.device, memory, 0, u64::MAX, 0, &mut window) };
        if mapped != 0 || window.is_null() {
            tracing::warn!(
                mb = bytes >> 20,
                memory_type,
                result = mapped,
                "unified memory: the driver's memory not mapped"
            );
            unsafe { (self.free)(self.device, memory, std::ptr::null()) };
            return None;
        }
        Some((memory, window as usize))
    }

    fn show(&self, memory: u64, offset: u64, len: usize, at: usize) -> bool {
        self.show_as((memory, 0), offset, len, at, READ_WRITE)
    }

    fn show_card(&self, memory: u64, len: usize, at: usize) -> bool {
        self.show_as((memory, 0), 0, len, at, 0)
    }

    fn reveal(&self, at: usize, len: usize) -> bool {
        self.show_as((self.anchor, 0), 0, len, at, REVEAL)
    }

    fn show_as(
        &self,
        (memory, paged): (u64, usize),
        offset: u64,
        len: usize,
        at: usize,
        protection: u32,
    ) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: paged as u64,
            protection,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: if paged != 0 { self.anchor } else { memory },
            offset,
            size: len as u64,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 && out as usize == at }
    }

    fn tests_nodes(&self) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: std::ptr::null_mut(),
            size: 0,
            protection: NODE_TEST,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: 0,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 }
    }

    fn probe_image_wait(&self) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: std::ptr::null_mut(),
            size: 0,
            protection: IMAGE_WAIT,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: 0,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 }
    }

    fn declare(&self, at: usize, len: usize) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: 0,
            protection: ALIAS_SPACE,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: len as u64,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 }
    }

    fn hide(&self, at: usize, len: usize) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: len as u64,
            protection: 0,
        };
        let info = UnmapInfo {
            kind: MEMORY_UNMAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
        };
        unsafe { (self.unmap2)(self.device, &info) == 0 }
    }
}

/// Whether our patched RADV driver (unified-memory extension) is active.
pub(crate) fn available() -> bool {
    get().is_some()
}

/// Whether the driver says its card runs the console's ray-tracing node test
/// and its shader compiler makes the instruction of the translator's
/// operation for it (`victory_shader::emit::OP_BVH64_INTERSECT_RAY`). A
/// driver that does not know the question turns it down.
pub(crate) fn card_tests_nodes() -> bool {
    get().is_some_and(Um::tests_nodes)
}

/// Where the card holds title memory, for a shader that runs the node test
/// on it (`victory_shader::emit::USER_MEMORY_CARD`): a biased BVH64 base
/// (two dwords) from the GPU address of its first title byte, that byte's
/// title address in 64-byte nodes, and how many nodes follow it at the
/// addresses the title's follow at. All 0 until the first mirror is made.
pub(crate) fn card_words() -> [u32; 4] {
    std::array::from_fn(|k| CARD_WORDS[k].load(Ordering::Acquire))
}

fn card_reaches(state: &State) {
    let Some(&(_, _, first)) = state.mirrors.get(&0) else {
        return;
    };
    let chunks = (0..)
        .take_while(|&n| {
            state
                .mirrors
                .get(&n)
                .is_some_and(|&(_, _, gpu)| gpu == first + (n * STRIDE) as u64)
        })
        .count();
    if chunks < state.mirrors.len() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                chunks,
                mirrors = state.mirrors.len(),
                "unified memory: a mirror does not follow the others on the card; the card's node test does not reach past them"
            )
        });
    }
    let end = (SPACE.0 + (chunks - 1) * STRIDE + CHUNK).min(SPACE.1);
    let first_node = (SPACE.0 >> 6) as u32;
    let [lo, hi] = victory_shader::emit::bvh64_base_words(first, first_node);
    CARD_WORDS[0].store(lo, Ordering::Release);
    CARD_WORDS[1].store(hi, Ordering::Release);
    CARD_WORDS[2].store(first_node, Ordering::Release);
    CARD_WORDS[3].store(((end - SPACE.0) >> 6) as u32, Ordering::Release);
}

/// Title memory is the card's memory or the title does not run.
pub fn require() {
    if get().is_none() {
        tracing::error!(
            "unified memory is not there: this needs an AMD card with resizable BAR on and the RADV that setup.sh builds"
        );
        std::process::exit(1);
    }
}

/// Whether pool `id` uses demand-promoted 2 MiB VRAM chunks (starts in RAM
/// and promotes individual 2 MiB chunks to 2 MiB-aligned VRAM on GPU read).
pub fn is_demand_pool(id: u32) -> bool {
    let Some(um) = get() else {
        return false;
    };
    um.state()
        .pools
        .get(id as usize)
        .and_then(Option::as_ref)
        .is_some_and(|p| p.demand)
}

pub fn pool(bytes: u64, combined: bool, paged: bool) -> Option<(u32, usize)> {
    let um = get()?;
    let use_demand = combined
        && paged
        && demand::on()
        && bytes >= demand::MIN_POOL_BYTES
        && bytes.is_multiple_of(K64 as u64)
        && um.paging()
        && um.vram.is_some();
    let static_card =
        !use_demand && combined && paged && static_vram_on() && um.static_card_room(bytes);
    let (memory, window, vram, paged, is_demand) = if use_demand
        && let Some(window) = um.paged_grain(bytes, demand::CHUNK_2M as u64, false)
    {
        tracing::info!(
            mb = bytes >> 20,
            "unified memory: write-combined pool backed by demand-promoted 2 MiB VRAM chunks (starts in RAM)"
        );
        (0, window, false, true, true)
    } else if static_card && let Some((memory, window)) = um.card_memory(bytes) {
        tracing::info!(
            mb = bytes >> 20,
            "unified memory: write-combined pool backed by contiguous VRAM (2 MiB pages)"
        );
        (memory, window, true, false, false)
    } else if paged && um.paging() {
        let (window, card) = um.paged_memory(bytes, combined)?;
        (0, window, card, true, false)
    } else {
        let (memory, window, vram) = um.memory(bytes, combined)?;
        (memory, window, vram, false, false)
    };
    if vram && !paged {
        static_window_add(window, bytes as usize);
    }
    let mut state = um.state();
    let id = state.free_id();
    let pool = Some(Pool {
        memory,
        window,
        paged,
        demand: is_demand,
        bytes,
        vram: vram && !paged,
        card: vram && paged,
        views: 0,
        dead: false,
        places: Vec::new(),
        ragged: false,
    });
    if id == state.pools.len() {
        state.pools.push(pool);
    } else {
        state.pools[id] = pool;
    }
    STATS[if vram { 1 } else { 0 }].fetch_add(bytes, Ordering::Relaxed);
    if is_demand {
        demand::opened(id, window, bytes, demand::CHUNK_2M);
    } else if paged && residency::takes(id, bytes) {
        residency::opened(id, window, bytes, vram, combined);
    }
    lazy::pool_opened_grain(
        id,
        memory,
        paged,
        window,
        bytes,
        if is_demand { demand::CHUNK_2M } else { K64 },
    );
    tracing::debug!(
        id,
        kb = bytes >> 10,
        vram,
        demand = is_demand,
        "unified memory: a pool of title memory in the card driver's own"
    );
    Some((id as u32, window))
}

pub fn pool_to_card(id: u32) -> Option<usize> {
    let um = get()?;
    let mut state = um.state();
    let pool = state.pools.get_mut(id as usize)?.as_mut()?;
    if pool.vram || pool.demand || pool.dead || pool.views != 0 {
        return None;
    }
    let (paged, card, bytes) = (pool.paged, pool.card, pool.bytes);
    if paged {
        if !card
            && demand::on()
            && bytes >= demand::MIN_POOL_BYTES
            && bytes.is_multiple_of(K64 as u64)
            && um.vram.is_some()
        {
            let window = pool.window;
            pool.demand = true;
            drop(state);
            residency::closed(id as usize);
            demand::opened(id as usize, window, bytes, K64);
            tracing::info!(
                id,
                mb = bytes >> 20,
                "unified memory: a pool of physical pages uses demand-promoted 64 KiB VRAM pages (starts in RAM), the title maps it write-combined"
            );
            return Some(window);
        }
        if !card && static_vram_on() && um.static_card_room(bytes) {
            drop(state);
            if let Some((memory, window)) = um.card_memory(bytes) {
                let mut state = um.state();
                let Some(pool) = state
                    .pools
                    .get_mut(id as usize)
                    .and_then(Option::as_mut)
                    .filter(|pool| pool.paged && !pool.card && !pool.dead && pool.views == 0)
                else {
                    drop(state);
                    LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
                    unsafe { (um.free)(um.device, memory, std::ptr::null()) };
                    return None;
                };
                let old = std::mem::replace(&mut pool.window, window);
                pool.memory = memory;
                pool.paged = false;
                pool.card = false;
                pool.vram = true;
                drop(state);
                STATS[0].fetch_sub(bytes, Ordering::Relaxed);
                STATS[1].fetch_add(bytes, Ordering::Relaxed);
                let closed = lazy::pool_closing(id as usize);
                residency::closed(id as usize);
                um.paged_gone(old);
                drop(closed);
                static_window_add(window, bytes as usize);
                lazy::pool_opened(id as usize, memory, false, window, bytes);
                tracing::info!(
                    id,
                    mb = bytes >> 20,
                    "unified memory: a pool of physical pages starts on the card as contiguous VRAM (2 MiB pages), the title maps it write-combined"
                );
                return Some(window);
            }
            state = um.state();
            if !state
                .pools
                .get(id as usize)
                .and_then(Option::as_ref)
                .is_some_and(|pool| pool.paged && !pool.card && !pool.dead && pool.views == 0)
            {
                return None;
            }
        }
        residency::combined(id as usize);
        let pool = state.pools.get_mut(id as usize)?.as_mut()?;
        if pool.card || !um.card_room(bytes) {
            return None;
        }
        drop(state);
        let window = um.paged(bytes, true)?;
        let mut state = um.state();
        let Some(pool) = state
            .pools
            .get_mut(id as usize)
            .and_then(Option::as_mut)
            .filter(|pool| pool.paged && !pool.card && !pool.dead && pool.views == 0)
        else {
            drop(state);
            um.paged_gone(window);
            return None;
        };
        let old = std::mem::replace(&mut pool.window, window);
        let memory = pool.memory;
        pool.card = true;
        drop(state);
        STATS[0].fetch_sub(bytes, Ordering::Relaxed);
        STATS[1].fetch_add(bytes, Ordering::Relaxed);
        let closed = lazy::pool_closing(id as usize);
        let tracked = residency::closed(id as usize).is_some();
        um.paged_gone(old);
        drop(closed);
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
        if tracked {
            residency::opened(id as usize, window, bytes, true, true);
        }
        lazy::pool_opened(id as usize, memory, true, window, bytes);
        tracing::info!(
            id,
            mb = bytes >> 20,
            "unified memory: a pool of physical pages starts on the card, the title maps it write-combined"
        );
        return Some(window);
    }
    let (memory, window) = um.card_memory(bytes)?;
    let old = std::mem::replace(&mut pool.memory, memory);
    pool.window = window;
    pool.vram = true;
    drop(state);
    STATS[0].fetch_sub(bytes, Ordering::Relaxed);
    STATS[1].fetch_add(bytes, Ordering::Relaxed);
    let closed = lazy::pool_closing(id as usize);
    unsafe { (um.free)(um.device, old, std::ptr::null()) };
    drop(closed);
    static_window_add(window, bytes as usize);
    lazy::pool_opened(id as usize, memory, false, window, bytes);
    tracing::info!(
        id,
        mb = bytes >> 20,
        "unified memory: a pool of physical pages moved to the card before its first use, the title maps it write-combined"
    );
    Some(window)
}

pub fn pool_gone(id: u32) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    let Some(Some(pool)) = state.pools.get_mut(id as usize) else {
        return;
    };
    pool.dead = true;
    card(pool);
    if pool.views == 0
        && let Some(pool) = state.take_pool(id as usize)
    {
        drop(state);
        close_pools(um, vec![(id as usize, pool)]);
    }
}

pub fn alias(id: u32, offset: u64, len: usize, at: usize) -> bool {
    let shown = map(id, offset, len, at, READ_WRITE);
    if shown {
        crate::memory::whole(at, len);
    }
    shown
}

/// Closes pools that `forget` or `pool_gone` took out ([`State::take_pool`]),
/// once the state lock is let go: what `lazy`, `residency` and `demand` keep
/// of each by its id, then its memory. The ids go back to new pools only
/// after that ([`State::closed`]): a new pool given one earlier would have
/// what is kept of it by that id closed here.
fn close_pools(um: &Um, gone: Vec<(usize, Pool)>) {
    if gone.is_empty() {
        return;
    }
    for (id, pool) in &gone {
        let _closed = lazy::pool_closing(*id);
        um.free_pool(pool, *id);
    }
    // After the guards of `lazy::pool_closing` are let go: nothing holds
    // `WARMING` and the state lock together.
    um.state().closed(&gone);
}

fn map(id: u32, offset: u64, len: usize, at: usize, protection: u32) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let mut state = um.state();
    let Some(Some(pool)) = state.pools.get(id as usize) else {
        return false;
    };
    if offset + len as u64 > pool.bytes {
        return false;
    }
    let from = (pool.memory, if pool.paged { pool.window } else { 0 });
    let vram = pool.vram;
    let paged = pool.paged;
    let is_demand = pool.demand;
    // Per-page hold serialized against residency moves/replicas without
    // requiring residency to hold `um.state()` across slow driver calls.
    let _alias_hold = if paged && !is_demand {
        residency::alias_begin(id as usize, offset, len, protection & READ_WRITE != 0)
    } else {
        residency::WindowHold::empty()
    };
    let gone = forget(&mut state, at, len);
    state.touched(at, len);
    let shown = um.show_as(from, offset, len, at, protection);
    if !shown {
        drop(_alias_hold);
        drop(state);
        close_pools(um, gone);
        crate::texture::ledger::hidden(at, len);
        return false;
    }
    crate::texture::ledger::shown(at, len, id, offset);
    if vram {
        VRAM_LOW.fetch_min(at, Ordering::Relaxed);
        VRAM_HIGH.fetch_max(at + len, Ordering::Relaxed);
        // The winsys accepted this mapping with aligned address, offset and size.
        mark_vram(at, len, true);
        if crate::texture::action_memory::on() {
            tracing::info!(start = at, bytes = len, physical = id, "IBS card map");
        }
    }
    if is_demand {
        demand::shown(id as usize, offset, len, at);
    } else if paged {
        residency::shown(id as usize, offset, len, at);
    }
    want_visible(&state, at, len);
    let first = state.views.is_empty();
    state.views.insert(at, (len, id, offset));
    if first {
        let spans: Vec<(usize, usize)> = state.spans.iter().map(|(&at, &len)| (at, len)).collect();
        for (at, len) in spans {
            recover(&state, at, len);
        }
    }
    mark(&SHOWN, at, len, true);
    if let Some(Some(pool)) = state.pools.get_mut(id as usize) {
        pool.views += 1;
        if pool.vram {
            place_added(pool, at, len, card_marks());
        }
    }
    STATS[2].fetch_add(1, Ordering::Relaxed);
    drop(_alias_hold);
    drop(state);
    close_pools(um, gone);
    true
}

fn forget(state: &mut State, at: usize, len: usize) -> Vec<(usize, Pool)> {
    let mut closed = Vec::new();
    let end = at + len;
    let (single, hit) = {
        let first = state
            .views
            .range(..=at)
            .next_back()
            .filter(|(base, view)| *base + view.0 > at)
            .map(|(base, _)| *base);
        let mut rest = state.views.range(at + 1..end).map(|(base, _)| *base);
        let second = rest.next();
        let third = rest.next();
        match (first, second, third) {
            (None, None, _) => return closed,
            (Some(b), None, _) => (Some(b), Vec::new()),
            (None, Some(b), None) => (Some(b), Vec::new()),
            (f, s, t) => {
                let v: Vec<usize> = f.into_iter().chain(s).chain(t).chain(rest).collect();
                (None, v)
            }
        }
    };
    for base in single.into_iter().chain(hit) {
        let Some((bytes, id, offset)) = state.views.remove(&base) else {
            continue;
        };
        let mut pieces = 0;
        let mut left: [Option<(usize, usize)>; 2] = [None; 2];
        if base < at {
            state.views.insert(base, (at - base, id, offset));
            left[0] = Some((base, at - base));
            pieces += 1;
        }
        if base + bytes > end {
            state
                .views
                .insert(end, (base + bytes - end, id, offset + (end - base) as u64));
            left[1] = Some((end, base + bytes - end));
            pieces += 1;
        }
        let (from, to) = (base.max(at), (base + bytes).min(end));
        mark(&SHOWN, from, to - from, false);
        let Some(Some(pool)) = state.pools.get_mut(id as usize) else {
            continue;
        };
        if pool.demand {
            demand::hidden(id as usize, offset + (from - base) as u64, to - from, from);
        } else if pool.paged {
            residency::hidden(id as usize, offset + (from - base) as u64, to - from, from);
        }
        if pool.vram {
            mark(&CARD, from, to - from, false);
            mark_vram(from, to - from, false);
            if crate::texture::action_memory::on() {
                tracing::info!(start = from, bytes = to - from, "IBS card unmap");
            }
            place_cut(pool, base, left, card_marks());
        }
        pool.views = pool.views + pieces - 1;
        if pool.dead && pool.views == 0
            && let Some(pool) = state.take_pool(id as usize)
        {
            closed.push((id as usize, pool));
        }
    }
    closed
}

pub fn unalias(at: usize, len: usize) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let mut state = um.state();
    state.touched(at, len);
    let done = um.hide(at, len);
    let gone = forget(&mut state, at, len);
    drop(state);
    close_pools(um, gone);
    crate::texture::ledger::hidden(at, len);
    STATS[3].fetch_add(1, Ordering::Relaxed);
    done
}

fn want_visible(state: &State, at: usize, len: usize) {
    if state.cpu_spans.is_empty() {
        want(at, len);
        return;
    }
    let end = at.saturating_add(len);
    let mut p = at;
    if let Some((&base, &bytes)) = state.cpu_spans.range(..=at).next_back() {
        p = p.max(base.saturating_add(bytes).min(end));
    }
    if p >= end {
        return;
    }
    for (&base, &bytes) in state.cpu_spans.range(p..end) {
        if base > p {
            want(p, base - p);
        }
        p = p.max(base.saturating_add(bytes));
    }
    if p < end {
        want(p, end - p);
    }
}

pub fn span(at: usize, len: usize) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    state.spans.insert(at, len);
    SPANS.write().unwrap_or_else(|e| e.into_inner()).insert(at, len);
    recover(&state, at, len);
    drop(state);
    lazy::span_added(at, len);
    tracing::debug!(
        at = format_args!("{at:#x}"),
        kb = len >> 10,
        "unified memory: a stretch of title addresses"
    );
}

pub fn span_gone(at: usize) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    let mut gone = 0;
    if let Some(len) = state.cpu_spans.remove(&at) {
        cpu_reservation::registered(at, len);
        gone = len;
    }
    if let Some(len) = state.spans.remove(&at) {
        SPANS.write().unwrap_or_else(|e| e.into_inner()).remove(&at);
        recover(&state, at, len);
        gone = gone.max(len);
    }
    drop(state);
    lazy::released(at, gone);
    crate::memory::let_go(at, gone);
}

pub(crate) fn holds(at: usize, len: usize) -> bool {
    inside(at, len) && marked(&SHOWN, at, len).all(|shown| shown)
}

pub(crate) fn resident(at: usize, len: usize) -> bool {
    let end = at.saturating_add(len);
    len != 0
        && at >= VRAM_LOW.load(Ordering::Relaxed)
        && end <= VRAM_HIGH.load(Ordering::Relaxed)
        && inside(at, len)
        && pte_words(at, end).all(|(i, mask)| VRAM_PTES[i].load(Ordering::Acquire) & mask == mask)
}

/// Unlike `dedicated_vram`, includes pages shared through another title alias.
/// A span crossing pools can still be used directly when its whole GPU mirror exists.
pub fn touches_card(at: usize, len: usize) -> bool {
    let a = at.max(VRAM_LOW.load(Ordering::Relaxed)).max(SPACE.0);
    let b = at
        .saturating_add(len)
        .min(VRAM_HIGH.load(Ordering::Relaxed))
        .min(SPACE.1);
    a < b && pte_words(a, b).any(|(i, mask)| VRAM_PTES[i].load(Ordering::Acquire) & mask != 0)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn card_pages(at: usize, len: usize) -> usize {
    if len == 0 || !inside(at, len) {
        return 0;
    }
    marked(&CARD, at, len).filter(|&card| card).count()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn card_bytes(at: usize, len: usize) -> usize {
    let a = at.max(SPACE.0).max(VRAM_LOW.load(Ordering::Relaxed));
    let b = at
        .saturating_add(len)
        .min(SPACE.1)
        .min(VRAM_HIGH.load(Ordering::Relaxed));
    if a >= b {
        return 0;
    }
    let pages: usize = pte_words(a, b)
        .map(|(i, mask)| (VRAM_PTES[i].load(Ordering::Acquire) & mask).count_ones() as usize)
        .sum();
    (pages * PTE).min(len)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn mirrored_at(at: u64, len: u64) -> bool {
    if !covers(at, len) {
        return false;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = (SPACE.0 + chunk * STRIDE) as u64;
    at - base + len <= CHUNK as u64
        && MIRROR_GPU
            .get(chunk)
            .is_some_and(|gpu| gpu.load(Ordering::Acquire) != 0)
}

#[cfg(feature = "diagnostics")]
pub(crate) struct Home {
    pub(crate) pool: u32,
    pub(crate) vram: bool,
    pub(crate) span: (usize, usize),
}

#[cfg(feature = "diagnostics")]
pub(crate) fn home(at: usize) -> Option<Home> {
    let state = get()?.state();
    let (&base, &(len, pool, _)) = state.views.range(..=at).next_back()?;
    if at >= base + len {
        return None;
    }
    let vram = state.pools.get(pool as usize)?.as_ref()?.vram || resident(at & !(K64 - 1), K64);
    let span = state
        .spans
        .range(..=at)
        .next_back()
        .filter(|&(&base, &len)| at < base + len)
        .map_or((0, 0), |(&base, &len)| (base, len));
    Some(Home { pool, vram, span })
}

#[cfg(feature = "diagnostics")]
pub(crate) fn pools() -> Vec<(usize, u64, bool, bool, u64, u64)> {
    let Some(um) = get() else {
        return Vec::new();
    };
    let state = um.state();
    let mut shown = vec![(0u64, 0u64); state.pools.len()];
    for &(len, pool, _) in state.views.values() {
        if let Some(s) = shown.get_mut(pool as usize) {
            s.0 += 1;
            s.1 += len as u64;
        }
    }
    state
        .pools
        .iter()
        .enumerate()
        .filter_map(|(id, pool)| {
            let pool = pool.as_ref()?;
            Some((id, pool.bytes, pool.vram, pool.dead, shown[id].0, shown[id].1))
        })
        .collect()
}

pub(crate) fn dedicated_vram(at: usize, len: usize) -> bool {
    let Some(end) = at.checked_add(len) else {
        return false;
    };
    if at < VRAM_LOW.load(Ordering::Relaxed) || end > VRAM_HIGH.load(Ordering::Relaxed) || len == 0
    {
        return false;
    }
    inside(at, len) && marked(&CARD, at, len).all(|card| card)
}

pub(crate) fn blind(start: usize, end: usize) -> bool {
    let (start, end) = (start.max(SPACE.0), end.min(SPACE.1));
    start < end && marked(&SHOWN, start, end - start).any(|shown| shown)
}

/// Whether RADV's `RADV_VUM_AUDIT=1` mode is active. When false (the normal
/// `um->keep` path), `lazy::unbind` and `HIDDEN` binds perform zero GPUVM PTE
/// updates, leaving existing `um->shown` mappings untouched.
pub(crate) fn audit() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RADV_VUM_AUDIT").is_some_and(|v| v == "1"))
}

fn covered(state: &State, start: usize, end: usize) -> bool {
    if start < SPACE.0 || end > SPACE.1 || state.views.is_empty() {
        return false;
    }
    let mut at = start;
    while at < end {
        match state.spans.range(..=at).next_back() {
            Some((&base, &len)) if at < base + len => at = base + len,
            _ => return false,
        }
    }
    true
}

pub(crate) fn reach(at: u64) -> u64 {
    if MIRRORED.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let spans = SPANS.read().unwrap_or_else(|e| e.into_inner());
    let mut end = at as usize;
    while let Some((&base, &len)) = spans.range(..=end).next_back() {
        if end >= base + len {
            break;
        }
        end = base + len;
    }
    if end as u64 > at { end as u64 } else { 0 }
}

pub fn refuse() {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    REFUSED.store(true, Ordering::Release);
    if !state.refused {
        state.refused = true;
        tracing::warn!(
            "unified memory: title memory the driver could not back; what is asked for from here on is shown to the card as zeros"
        );
    }
}

pub(crate) fn piece_end(start: u64) -> u64 {
    let base = SPACE.0 + (start as usize).saturating_sub(SPACE.0) / STRIDE * STRIDE;
    (base + CHUNK).min(SPACE.1) as u64
}

fn mirror(state: &mut State, chunk: usize) -> Option<()> {
    let first = state.mirrors.last_key_value().map_or(0, |(&n, _)| n + 1);
    for n in first..=chunk {
        mirror_piece(state, n)?;
    }
    state.mirrors.contains_key(&chunk).then_some(())
}

fn mirror_piece(state: &mut State, chunk: usize) -> Option<()> {
    use windows::core::Interface;
    if state.mirrors.contains_key(&chunk) {
        return Some(());
    }
    let base = SPACE.0 + chunk * STRIDE;
    let bytes = CHUNK.min(SPACE.1 - base);
    let host = crate::host::host()?;
    let opened = crate::inplace::open(&host.device, base, bytes).and_then(|heap| {
        crate::inplace::place(&host.device, &heap, 0, bytes as u64).map(|buffer| (heap, buffer))
    });
    match opened {
        Ok((heap, buffer)) => {
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            crate::host::name(&buffer, || {
                format!("title memory unified {base:#x}+{bytes:#x}")
            });
            tracing::info!(
                base = format_args!("{base:#x}"),
                mb = bytes >> 20,
                gpu = format_args!("{gpu:#x}"),
                "unified memory: the card reads and writes title memory where the title has it"
            );
            STATS[4].fetch_add(1, Ordering::Relaxed);
            if let Some(shown) = MIRROR_GPU.get(chunk) {
                MIRROR_HEAP[chunk].store(heap.as_raw() as usize, Ordering::Release);
                MIRROR_BUFFER[chunk].store(buffer.as_raw() as usize, Ordering::Release);
                shown.store(gpu, Ordering::Release);
                MIRRORED.fetch_or(1 << chunk, Ordering::Release);
            }
            crate::records::mirrored(chunk, &buffer, bytes as u64);
            state.mirrors.insert(chunk, (heap, buffer, gpu));
            card_reaches(state);
            Some(())
        }
        Err(error) => {
            tracing::warn!(%error, base = format_args!("{base:#x}"), "unified memory: the title's addresses not opened on the card; it is shown zeros there");
            STATS[5].fetch_add(1, Ordering::Relaxed);
            state.refused = true;
            REFUSED.store(true, Ordering::Release);
            None
        }
    }
}

pub(crate) fn phase_buffer(heap: &ID3D12Heap, steps: u64) -> Option<ID3D12Resource> {
    use windows::core::Interface;
    let um = get()?;
    let mut state = um.state();
    let key = (heap.as_raw() as usize, steps);
    if let Some(buffer) = state.phases.get(&key) {
        return Some(buffer.clone());
    }
    let bytes = unsafe { heap.GetDesc() }.SizeInBytes;
    let offset = steps * K64 as u64;
    if offset >= bytes {
        return None;
    }
    let host = crate::host::host()?;
    match crate::inplace::place(&host.device, heap, offset, bytes - offset) {
        Ok(buffer) => {
            crate::host::name(&buffer, || {
                format!("title memory unified, {steps} steps in")
            });
            state.phases.insert(key, buffer.clone());
            Some(buffer)
        }
        Err(error) => {
            tracing::warn!(%error, steps, "unified memory: no buffer further into the title's addresses on the card; the view is refused");
            None
        }
    }
}

pub(crate) fn placeable(start: u64, len: u64) -> bool {
    !cpu_ask(start, len, "placed copy range")
        && !REFUSED.load(Ordering::Acquire)
        && covers(start, len)
}

fn mirrored(chunk: usize) -> Option<(ID3D12Heap, ID3D12Resource, u64)> {
    use windows::core::Interface;
    let gpu = MIRROR_GPU.get(chunk)?.load(Ordering::Acquire);
    let heap = MIRROR_HEAP[chunk].load(Ordering::Acquire) as *mut c_void;
    let buffer = MIRROR_BUFFER[chunk].load(Ordering::Acquire) as *mut c_void;
    if gpu == 0 || heap.is_null() || buffer.is_null() {
        return None;
    }
    let heap = unsafe { ID3D12Heap::from_raw_borrowed(&heap) }?.clone();
    let buffer = unsafe { ID3D12Resource::from_raw_borrowed(&buffer) }?.clone();
    Some((heap, buffer, gpu))
}

pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if cpu_ask(start, len, "placed buffer") {
        return None;
    }
    if !REFUSED.load(Ordering::Acquire) && covers(start, len) {
        let chunk = (start as usize - SPACE.0) / STRIDE;
        let base = SPACE.0 + chunk * STRIDE;
        if start + len.max(1) <= (base + CHUNK.min(SPACE.1 - base)) as u64
            && let Some((heap, buffer, gpu)) = mirrored(chunk)
        {
            let bias = start - base as u64;
            crate::inplace::counted(window, len);
            STATS[6].fetch_add(1, Ordering::Relaxed);
            return Some(Placed {
                buffer,
                heap,
                gpu: gpu + bias,
                bias,
            });
        }
    }
    let um = get()?;
    let mut state = um.state();
    if state.refused {
        return None;
    }
    if !covered(&state, start as usize, (start + len.max(1)) as usize) {
        if len >= K64 as u64 {
            let n = STATS[7].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                unsafe { mem::VirtualQuery(start as *const c_void, &mut info, size_of_val(&info)) };
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    allocation = format_args!("{:p}", info.AllocationBase),
                    region = format_args!("{:p}+{:#x}", info.BaseAddress, info.RegionSize),
                    kind = format_args!(
                        "{:#x}/{:#x}/{:#x}",
                        info.State, info.Type, info.AllocationProtect
                    ),
                    "unified memory: title memory outside the unified stretches"
                );
            }
        }
        return None;
    }
    let chunk = (start as usize - SPACE.0) / STRIDE;
    let base = SPACE.0 + chunk * STRIDE;
    let bytes = CHUNK.min(SPACE.1 - base);
    if start + len.max(1) > (base + bytes) as u64 {
        let n = STATS[7].fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() {
            tracing::info!(
                start = format_args!("{start:#x}"),
                len,
                window,
                "unified memory: a range longer than the card takes in one piece"
            );
        }
        return None;
    }
    mirror(&mut state, chunk)?;
    let (heap, buffer, gpu) = state.mirrors.get(&chunk)?;
    let bias = start - base as u64;
    crate::inplace::counted(window, len);
    STATS[6].fetch_add(1, Ordering::Relaxed);
    Some(Placed {
        buffer: buffer.clone(),
        heap: heap.clone(),
        gpu: gpu + bias,
        bias,
    })
}

pub(crate) fn heat(at: u64, len: u64, who: Reader) {
    demand::want(at as usize, len as usize);
    residency::heat(at as usize, len as usize, who);
}

pub(crate) fn heat_from(at: usize, len: usize, who: Reader) {
    demand::want(at, len.min(2 << 20));
    residency::heat(at, len.min(2 << 20), who);
}

pub(crate) fn panel_counts() -> (u64, u64, u64, u64) {
    (
        STATS[0].load(Ordering::Relaxed),
        STATS[1].load(Ordering::Relaxed),
        STATS[6].load(Ordering::Relaxed),
        STATS[7].load(Ordering::Relaxed),
    )
}

pub(crate) fn line() -> Option<String> {
    get()?;
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 10_000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return None;
    }
    cpu_reservation::report();
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let (pools, views) = {
        let state = get()?.state();
        (state.pools.iter().flatten().count(), state.views.len())
    };
    let [skipped, partial, misses, read] = crate::texture::version_counts();
    if let Some(line) = lazy::line() {
        tracing::info!("{line}");
    }
    if let Some(line) = residency::line() {
        tracing::info!("{line}");
    }
    if let Some(line) = residency::touches_line() {
        tracing::info!("{line}");
    }
    if let Some(line) = residency::reads_line() {
        tracing::info!("{line}");
    }
    if let Some(line) = demand::line() {
        tracing::info!("{line}");
    }
    Some(format!(
        "unified memory: {} MB in RAM, {} MB in VRAM in {pools} pools shown at {views} places; {} maps, {} unmaps; on the card {} ({} refused); {} title buffers and windows in place, {} of 64 KiB or more left to copies; {} MiB streamed from VRAM; texture versions: {} MiB skipped, {} MiB read, {partial} partial updates, {misses} audit misses",
        s[0] >> 20,
        s[1] >> 20,
        s[2],
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
        VRAM_READ.load(Ordering::Relaxed) >> 20,
        skipped >> 20,
        read >> 20
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::core::Interface;

    /// Pages moved each way (128 MiB), and pages beside them never moved.
    const MOVED: usize = 2048;
    const BESIDE: usize = 4;
    /// Pages moved in a copy of their own ahead of the rest.
    const FIRST: usize = 16;

    fn word(salt: u64, page: usize, i: usize) -> u64 {
        salt << 56 ^ (page as u64) << 32 ^ (i as u64).wrapping_mul(0x9e37_79b9)
    }

    /// Writes `salt`'s words into `pages` of the memory at `at`.
    fn fill(at: usize, pages: std::ops::Range<usize>, salt: u64) {
        for page in pages {
            let words = (at + page * K64) as *mut u64;
            for i in 0..K64 / 8 {
                // SAFETY: inside the pool's window.
                unsafe { words.add(i).write_volatile(word(salt, page, i)) };
            }
        }
    }

    /// Of `bytes`, the pages from `first` on, those that do not hold `salt`'s words.
    fn wrong(bytes: &[u8], first: usize, salt: u64) -> Vec<usize> {
        bytes
            .chunks_exact(K64)
            .enumerate()
            .filter(|(k, page)| {
                page.chunks_exact(8).enumerate().any(|(i, w)| {
                    u64::from_le_bytes(w.try_into().unwrap()) != word(salt, first + k, i)
                })
            })
            .map(|(k, _)| first + k)
            .collect()
    }

    /// `pages` of the memory at `at`, read by the CPU.
    fn cpu(at: usize, pages: std::ops::Range<usize>) -> Vec<u8> {
        let mut out = vec![0u8; pages.len() * K64];
        // SAFETY: mapped memory of the test's own, read only.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (at + pages.start * K64) as *const u8,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        out
    }

    /// `len` bytes of title memory at `at`, read by the card: copied from the
    /// mirror that shows them into a read-back buffer.
    fn card(at: usize, len: usize) -> Vec<u8> {
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        let host = crate::host::host().expect("the D3D12 host");
        let (mirror, offset) = mirror_at(at as u64, len as u64).expect("a mirror over the pages");
        let back = host
            .read_back_buffer(len as u64)
            .expect("a read-back buffer");
        // SAFETY: plain object creation and one copy between buffers that
        // outlive the wait for it.
        unsafe {
            let device = &host.device;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            list.CopyBufferRegion(&back, 0, &mirror, offset, len as u64);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), len).to_vec();
            back.Unmap(0, None);
            bytes
        }
    }

    /// Title addresses of our own, under the first mirror.
    fn title_range(bytes: usize) -> usize {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: SPACE.0 as *mut c_void,
            HighestEndingAddress: (0xE000_0000usize - 1) as *mut c_void,
            Alignment: CELL,
        };
        let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
        parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
        parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
        // SAFETY: a fresh reservation where the parameter asks.
        let at = unsafe {
            mem::VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null_mut(),
                bytes.next_multiple_of(CELL),
                mem::MEM_RESERVE | mem::MEM_COMMIT,
                mem::PAGE_READWRITE,
                &mut parameter,
                1,
            )
        } as usize;
        assert_ne!(at, 0, "title addresses");
        at
    }

    /// Pages of known bytes move from RAM to the card and back through the
    /// unified memory layer ([`Um::place`], [`Um::settle`]); the bytes are
    /// then the same seen by the CPU (pool window, title addresses) and read
    /// by the card. A first read of other pages while the copies run does
    /// not wait for them.
    #[test]
    #[ignore = "on the card: run it by name with --ignored --nocapture"]
    fn pages_move_between_ram_and_card_with_their_bytes() {
        let Some(um) = get() else {
            eprintln!("no unified memory: RADV of setup.sh (VK_DRIVER_FILES) and an AMD card");
            return;
        };
        assert!(um.paging(), "the driver does not move pages");
        let all = MOVED + BESIDE;
        let bytes = all * K64;
        let (id, window) = pool(bytes as u64, false, true).expect("a pool of pages in RAM");
        let at = title_range(bytes);
        assert!(alias(id, 0, bytes, at), "the pool shown at title addresses");
        span(at, bytes);
        fill(window, 0..all, 1);
        let vram = || um.usage().map_or(0, |(_, used)| used);

        // Up. The pages beside are mapped again first: reading them faults.
        let before = vram();
        let beside = at + MOVED * K64;
        assert!(alias(id, (MOVED * K64) as u64, BESIDE * K64, beside));
        // The first pages move in a copy of their own, the rest after them.
        let t = Instant::now();
        assert!(
            um.place(window, 0, FIRST * K64, true, true),
            "first pages moved up"
        );
        assert!(
            um.place(
                window,
                (FIRST * K64) as u64,
                (MOVED - FIRST) * K64,
                true,
                true
            ),
            "pages moved up"
        );
        let place_us = t.elapsed().as_micros();
        // A CPU map and read of the first pages: the map waits for their own
        // copy alone. The read is a first touch of new VRAM frames; it may
        // wait for the kernel's clears of the frames made for the rest
        // (KERNEL fences on the reservation all pages share) [inference].
        let t = Instant::now();
        assert!(alias(id, 0, FIRST * K64, at));
        let map_us = t.elapsed().as_micros();
        let first = cpu(at, 0..FIRST);
        let first_us = t.elapsed().as_micros() - map_us;
        let t = Instant::now();
        let read = cpu(at, MOVED..all);
        let read_us = t.elapsed().as_micros();
        let t = Instant::now();
        let moving = cpu(window, MOVED - 1..MOVED);
        let moving_us = t.elapsed().as_micros();
        let t = Instant::now();
        assert!(um.settle(), "moves settled");
        let settle_us = t.elapsed().as_micros();
        let up_mb = vram().saturating_sub(before) >> 20;
        println!(
            "up: {MOVED} pages placed in {place_us} us; the first {FIRST} pages mapped in {map_us} us and read in {first_us} us; {BESIDE} other pages read in {read_us} us and a moving page through the pool window in {moving_us} us during the copies; the copies then took {settle_us} us more; the card's memory used {up_mb} MiB more"
        );
        assert_eq!(
            wrong(&first, 0, 1),
            Vec::<usize>::new(),
            "the first pages, read after their copy"
        );
        assert!(
            settle_us > map_us,
            "the map of the first pages waited for the other pages' copies"
        );
        assert_eq!(
            wrong(&read, MOVED, 1),
            Vec::<usize>::new(),
            "other pages read during the move"
        );
        assert_eq!(
            wrong(&moving, MOVED - 1, 1),
            Vec::<usize>::new(),
            "a moving page read during its move"
        );
        assert!(
            settle_us > read_us,
            "the copies were done before the read of other pages ended: no evidence it did not wait"
        );
        assert!(
            up_mb >= (MOVED * K64 >> 20) as u64 * 3 / 4,
            "the pages are on the card"
        );
        let check = |salt_moved: u64, when: &str| {
            let window_bytes = cpu(window, 0..all);
            assert_eq!(
                wrong(&window_bytes[..MOVED * K64], 0, salt_moved),
                Vec::<usize>::new(),
                "{when}: pool window"
            );
            assert_eq!(
                wrong(&window_bytes[MOVED * K64..], MOVED, 1),
                Vec::<usize>::new(),
                "{when}: pool window beside"
            );
            // A map shows a page's frame of now.
            assert!(alias(id, 0, bytes, at));
            let title = cpu(at, 0..all);
            assert_eq!(
                wrong(&title[..MOVED * K64], 0, salt_moved),
                Vec::<usize>::new(),
                "{when}: title addresses"
            );
            let read = card(at, bytes);
            assert_eq!(
                wrong(&read[..MOVED * K64], 0, salt_moved),
                Vec::<usize>::new(),
                "{when}: read by the card"
            );
            assert_eq!(
                wrong(&read[MOVED * K64..], MOVED, 1),
                Vec::<usize>::new(),
                "{when}: read by the card beside"
            );
        };
        check(1, "up");

        // Down, with new bytes written while on the card.
        fill(window, 0..MOVED, 2);
        let before = vram();
        let t = Instant::now();
        assert!(
            um.place(window, 0, FIRST * K64, false, true),
            "first pages moved down"
        );
        assert!(
            um.place(
                window,
                (FIRST * K64) as u64,
                (MOVED - FIRST) * K64,
                false,
                true
            ),
            "pages moved down"
        );
        let place_us = t.elapsed().as_micros();
        // The first pages, mapped again and read by the CPU (first touches of
        // RAM frames): this waits for their own copy, not for the others'.
        let touched = Instant::now();
        assert!(alias(id, 0, FIRST * K64, at));
        let first = cpu(at, 0..FIRST);
        let first_us = touched.elapsed().as_micros();
        // Read by the card while the copies may still run: its submission
        // carries the last copy as a dependency.
        let read = Instant::now();
        let during = card(at, MOVED * K64);
        let during_us = read.elapsed().as_micros();
        assert!(um.settle(), "moves settled");
        let down_us = t.elapsed().as_micros();
        assert_eq!(
            wrong(&first, 0, 2),
            Vec::<usize>::new(),
            "down: the first pages, read after their copy"
        );
        assert_eq!(
            wrong(&during, 0, 2),
            Vec::<usize>::new(),
            "down: read by the card during the move"
        );
        // (After `check` maps the title addresses again: until then they map
        // the frames the pages left.)
        check(2, "down");
        let down_mb = before.saturating_sub(vram()) >> 20;
        println!(
            "down: {MOVED} pages placed in {place_us} us; the first {FIRST} pages mapped and read in {first_us} us; the card's read of all, waiting for the copies, {during_us} us; {down_us} us in all; the card's memory used {down_mb} MiB less"
        );
        assert!(
            first_us < 5000 && first_us < during_us,
            "down: the first pages waited for the other pages' copies"
        );

        // Scattered runs of two pools in one call: one copy submit for all,
        // up and down again.
        const OTHER: usize = 8;
        let (other_id, other) = pool((OTHER * K64) as u64, false, true).expect("a second pool");
        fill(other, 0..OTHER, 3);
        let k = K64 as u64;
        let runs = [
            [window as u64, k, k],
            [other as u64, 0, 2 * k],
            [window as u64, 3 * k, 2 * k],
            [other as u64, 5 * k, k],
        ];
        for (to_card, when) in [(true, "scattered up"), (false, "scattered down")] {
            assert!(um.place_runs(&runs, to_card, true), "{when}: placed");
            assert!(um.settle(), "{when}: settled");
            check(2, when);
            assert_eq!(
                wrong(&cpu(other, 0..OTHER), 0, 3),
                Vec::<usize>::new(),
                "{when}: the second pool's window"
            );
        }
        pool_gone(other_id);

        assert!(unalias(at, bytes));
        pool_gone(id);
    }

    /// Pages get a copy on the card and lose it ([`Um::replicate_runs`],
    /// [`Um::collapse_runs`]): the card reads the copy, the CPU and the pool
    /// window stay on the page's own frame without a wait, and what the CPU
    /// writes after a copy was taken away is what the card reads.
    #[test]
    #[ignore = "on the card: run it by name with --ignored --nocapture"]
    fn pages_get_a_copy_on_the_card_and_lose_it() {
        let Some(um) = get() else {
            eprintln!("no unified memory: RADV of setup.sh (VK_DRIVER_FILES) and an AMD card");
            return;
        };
        assert!(um.paging(), "the driver does not move pages");
        const PAGES: usize = 256;
        const PART: usize = 16;
        let bytes = PAGES * K64;
        let (id, window) = pool(bytes as u64, false, true).expect("a pool of pages in RAM");
        let at = title_range(bytes);
        assert!(alias(id, 0, bytes, at), "the pool shown at title addresses");
        span(at, bytes);
        fill(window, 0..PAGES, 1);
        let vram = || um.usage().map_or(0, |(_, used)| used);
        let whole = [[window as u64, 0, bytes as u64]];
        let part = |first: usize| [[window as u64, (first * K64) as u64, (PART * K64) as u64]];
        let expect = |read: &[u8], salts: &[(std::ops::Range<usize>, u64)], when: &str| {
            for (pages, salt) in salts {
                assert_eq!(
                    wrong(&read[pages.start * K64..pages.end * K64], pages.start, *salt),
                    Vec::<usize>::new(),
                    "{when}: pages {pages:?}"
                );
            }
        };

        // Up as copies. The window and the title addresses stay on the pages'
        // own frames: read at once, while the copies run.
        let before = vram();
        let t = Instant::now();
        assert!(um.replicate_runs(&whole), "pages given a copy on the card");
        let place_us = t.elapsed().as_micros();
        let t = Instant::now();
        let through_window = cpu(window, 0..PAGES);
        let read_us = t.elapsed().as_micros();
        expect(&through_window, &[(0..PAGES, 1)], "up: the pool window during the copies");
        // The first part is written through the window: its copies go first.
        let t = Instant::now();
        assert!(um.collapse_runs(&part(0)), "copies taken away");
        let collapse_us = t.elapsed().as_micros();
        fill(window, 0..PART, 2);
        // The second part is mapped for the CPU, which the driver takes as
        // about to be written, and written at its title addresses.
        assert!(alias(id, (PART * K64) as u64, PART * K64, at + PART * K64));
        fill(at, PART..2 * PART, 3);
        let now = [(0..PART, 2), (PART..2 * PART, 3), (2 * PART..PAGES, 1)];
        expect(&card(at, bytes), &now, "up: read by the card");
        let t = Instant::now();
        assert!(um.settle(), "copies settled");
        let settle_us = t.elapsed().as_micros();
        let up_mb = vram().saturating_sub(before) >> 20;
        println!(
            "copies: {PAGES} pages given one in {place_us} us; all read through the pool window in {read_us} us during the copies; {PART} copies taken away in {collapse_us} us; settle {settle_us} us; the card's memory used {up_mb} MiB more"
        );
        assert!(
            up_mb >= (PAGES * K64 >> 20) as u64 * 3 / 4,
            "the copies are on the card"
        );
        expect(&cpu(window, 0..PAGES), &now, "up: the pool window");

        // Again for the pages that lost theirs: the new copies hold what the
        // pages hold now, in frames the old copies left.
        assert!(um.replicate_runs(&whole), "copies given again");
        expect(&card(at, bytes), &now, "again: read by the card");
        assert!(um.settle(), "copies settled");
        // The card reads the copies, not the pages' own frames: a write for
        // which no copy was taken away is not what the card reads.
        fill(window, 2 * PART..3 * PART, 5);
        expect(&card(at, bytes), &now, "again: the card reads its copies");

        // Off the card as any page is asked off it: the copies go, nothing
        // is copied, and what is written after is what the card reads.
        assert!(um.place_runs(&whole, false, true), "pages asked off the card");
        assert!(um.settle(), "settled");
        fill(window, 2 * PART..3 * PART, 4);
        let now = [
            (0..PART, 2),
            (PART..2 * PART, 3),
            (2 * PART..3 * PART, 4),
            (3 * PART..PAGES, 1),
        ];
        expect(&card(at, bytes), &now, "down: read by the card");
        assert!(alias(id, 0, bytes, at));
        expect(&cpu(at, 0..PAGES), &now, "down: title addresses");

        assert!(unalias(at, bytes));
        pool_gone(id);
    }

    /// Static write-combined pools (`1w` 2,199 MiB and `5w` 710 MiB) back with
    /// contiguous VRAM allocations (2 MiB huge-page aligned) when card room has
    /// headroom, report `window_on_card == true`, and round-trip bytes through
    /// both the CPU alias and the GPU mirror.
    #[test]
    #[ignore = "on the card: run it by name with --ignored --nocapture"]
    fn static_write_combined_pools_use_contiguous_vram() {
        let Some(um) = get() else {
            eprintln!("no unified memory: RADV of setup.sh (VK_DRIVER_FILES) and an AMD card");
            return;
        };
        if !static_vram_on() || !um.static_card_room(2199 << 20) {
            eprintln!("skipping: insufficient static VRAM headroom");
            return;
        }
        // 1w-sized committed write-combined pool (2,199 MiB, odd MiB, 4 MiB VA aligned).
        let big = 2199usize << 20;
        let (id1, win1) = pool(big as u64, true, true).expect("2,199 MiB write-combined pool");
        if demand::on() {
            assert!(is_demand_pool(id1), "1w uses 2 MiB demand pool by default");
            assert!(!window_on_card(win1, K64), "demand pool starts in RAM");
        } else {
            assert!(window_on_card(win1, K64), "1w window reported on card");
        }
        let at1 = {
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: 0x8_0000_0000usize as *mut c_void,
                HighestEndingAddress: (SPACE.1 - 1) as *mut c_void,
                Alignment: CELL,
            };
            let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
            parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
            // SAFETY: fresh reservation inside SPACE with 4 MiB alignment, like `1w`.
            let at = unsafe {
                mem::VirtualAlloc2(
                    GetCurrentProcess(),
                    std::ptr::null_mut(),
                    big.next_multiple_of(CELL),
                    mem::MEM_RESERVE | mem::MEM_COMMIT,
                    mem::PAGE_READWRITE,
                    &mut parameter,
                    1,
                )
            } as usize;
            assert_ne!(at, 0, "1w high title addresses");
            at
        };
        if is_demand_pool(id1) {
            assert_eq!(lazy::bind_committed(id1, 0, big, at1), Some(true), "1w lazy committed bind");
        } else {
            assert!(alias(id1, 0, big, at1), "1w aliased at title addresses");
        }
        span(at1, big);
        // Verify first page and last page (crossing the 2 GiB mark and trailing 1 MiB).
        fill(at1, 0..2, 7);
        let tail = big / K64 - 2;
        fill(at1, tail..tail + 2, 9);
        if is_demand_pool(id1) {
            demand::want(at1, 2 * K64);
            demand::want(at1 + tail * K64, 2 * K64);
            demand::flush();
            assert!(window_on_card(win1, K64), "chunk 0 promoted to VRAM");
            assert!(resident(at1, K64), "chunk 0 resident in VRAM_PTES");
            assert!(!window_on_card(win1 + demand::CHUNK_2M, K64), "untouched chunk 1 stays in RAM");
            assert!(!resident(at1 + demand::CHUNK_2M, K64), "untouched chunk 1 not in VRAM_PTES");
        } else {
            assert!(resident(at1, K64), "1w resident in VRAM_PTES");
            assert!(dedicated_vram(at1, K64), "1w marked dedicated VRAM");
        }
        assert_eq!(wrong(&card(at1, 2 * K64), 0, 7), Vec::<usize>::new());
        assert_eq!(
            wrong(&card(at1 + tail * K64, 2 * K64), tail, 9),
            Vec::<usize>::new()
        );
        // 5w-sized physical-page pool converted before first use via pool_to_card.
        let phys = 710usize << 20;
        let (id2, win2_ram) = pool(phys as u64, false, true).expect("710 MiB RAM paged pool");
        assert!(!window_on_card(win2_ram, K64));
        let win2 = pool_to_card(id2).expect("710 MiB pool_to_card VRAM");
        if is_demand_pool(id2) {
            assert!(!window_on_card(win2, K64), "5w demand pool starts in RAM");
        } else {
            assert!(window_on_card(win2, K64), "5w window reported on card");
        }
        let at2 = title_range(4 << 20);
        assert!(alias(id2, 0, 4 << 20, at2), "5w aliased at title addresses");
        span(at2, 4 << 20);
        fill(win2, 0..2, 11);
        assert_eq!(wrong(&card(at2, 2 * K64), 0, 11), Vec::<usize>::new());
        assert!(unalias(at2, 4 << 20));
        pool_gone(id2);
        assert!(!window_on_card(win2, K64), "5w window removed after free");
        if is_demand_pool(id1) {
            assert_eq!(lazy::unbind(at1, big), Some(true));
        } else {
            assert!(unalias(at1, big));
        }
        pool_gone(id1);
        assert!(!window_on_card(win1, K64), "1w window removed after free");
    }

    #[test]
    #[ignore = "exercises 2 MiB demand-promoted UM pools live on the card"]
    fn demand_2mib_pools_promote_and_preserve_bytes() {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let Some(_um) = get() else {
            eprintln!("no unified memory; skipped");
            return;
        };
        assert!(demand::on(), "VICTORY_DEMAND_VRAM must be enabled");

        // 1. Committed 1w-style 6 MiB pool (3 x 2 MiB chunks, MEM_WRITE_WATCH like xmem.rs).
        let sz1 = 6usize << 20;
        let (id1, win1) = pool(sz1 as u64, true, true).expect("6 MiB demand pool");
        assert!(is_demand_pool(id1));
        assert!(!window_on_card(win1, demand::CHUNK_2M));
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let at1 = {
            let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: 0x9_0000_0000usize as *mut c_void,
                HighestEndingAddress: (SPACE.1 - 1) as *mut c_void,
                Alignment: CELL,
            };
            let mut param = mem::MEM_EXTENDED_PARAMETER::default();
            param.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            param.Anonymous2.Pointer = (&raw mut req).cast();
            let at = unsafe {
                mem::VirtualAlloc2(
                    GetCurrentProcess(),
                    std::ptr::null_mut(),
                    sz1.next_multiple_of(CELL),
                    mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH,
                    mem::PAGE_READWRITE,
                    &mut param,
                    1,
                )
            } as usize;
            assert_ne!(at, 0);
            at
        };
        assert_eq!(lazy::bind_committed(id1, 0, sz1, at1), Some(true));
        span(at1, sz1);
        // Materialize & write via CPU VEH into chunk 0 (pages 0..2) and chunk 2 (pages 64..66);
        // leave chunk 1 completely cold.
        fill(at1, 0..2, 21);
        fill(at1, 64..66, 23);
        // Promote chunks 0 and 2 to 2 MiB VRAM; chunk 1 stays in RAM.
        demand::want(at1, 2 * K64);
        demand::want(at1 + 64 * K64, 2 * K64);
        demand::flush();
        assert!(window_on_card(win1, demand::CHUNK_2M), "chunk 0 on card");
        assert!(!window_on_card(win1 + demand::CHUNK_2M, demand::CHUNK_2M), "chunk 1 stays in RAM");
        assert!(window_on_card(win1 + 2 * demand::CHUNK_2M, demand::CHUNK_2M), "chunk 2 on card");
        assert!(resident(at1, K64) && dedicated_vram(at1, K64));
        assert!(!resident(at1 + demand::CHUNK_2M, K64));
        assert!(resident(at1 + 64 * K64, K64));
        // Verify GPU reads exact CPU-written bytes after promotion.
        assert_eq!(wrong(&card(at1, 2 * K64), 0, 21), Vec::<usize>::new());
        assert_eq!(wrong(&card(at1 + 64 * K64, 2 * K64), 64, 23), Vec::<usize>::new());
        // Verify post-promotion CPU re-materialization + writes reach the new VRAM frame.
        fill(at1, 0..2, 29);
        assert_eq!(wrong(&card(at1, 2 * K64), 0, 29), Vec::<usize>::new());
        assert_eq!(lazy::unbind(at1, sz1), Some(true));
        pool_gone(id1);

        // 2. Physical-page 5w-style 4 MiB pool with 64 KiB demand promotion via placeholder + lazy::bind.
        let sz2 = 4usize << 20;
        let (id2, _) = pool(sz2 as u64, false, true).expect("4 MiB RAM pool");
        let win2 = pool_to_card(id2).expect("4 MiB demand pool_to_card");
        assert!(is_demand_pool(id2));
        let at2 = {
            let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: 0x9_4000_0000usize as *mut c_void,
                HighestEndingAddress: (SPACE.1 - 1) as *mut c_void,
                Alignment: CELL,
            };
            let mut param = mem::MEM_EXTENDED_PARAMETER::default();
            param.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            param.Anonymous2.Pointer = (&raw mut req).cast();
            let at = unsafe {
                mem::VirtualAlloc2(
                    GetCurrentProcess(),
                    std::ptr::null_mut(),
                    CELL,
                    mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER,
                    mem::PAGE_NOACCESS,
                    &mut param,
                    1,
                )
            } as usize;
            assert_ne!(at, 0);
            // Split two 64 KiB placeholder slots at at2 and at2 + 64 KiB.
            unsafe {
                assert_ne!(
                    mem::VirtualFree(at as *mut c_void, K64, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER),
                    0
                );
                assert_ne!(
                    mem::VirtualFree((at + K64) as *mut c_void, K64, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER),
                    0
                );
            }
            at
        };
        span(at2, CELL);
        lazy::reserved(at2, CELL);
        // Bind arbitrary 64 KiB offsets inside 5w (offset 64 KiB and offset 2 MiB + 128 KiB).
        assert_eq!(lazy::bind(id2, K64 as u64, K64, at2), Some(true));
        assert_eq!(lazy::bind(id2, (demand::CHUNK_2M + 2 * K64) as u64, K64, at2 + K64), Some(true));
        fill(at2, 0..1, 31);
        fill(at2, 1..2, 33);
        // Promote ONLY offset 64 KiB via lazy::want; neighbor offset 0 and offset 2 MiB+128K stay in RAM.
        lazy::want(at2, K64, lazy::Who::Record);
        demand::flush();
        assert!(!window_on_card(win2, K64), "5w neighbor page 0 stays in RAM");
        assert!(window_on_card(win2 + K64, K64), "5w page 1 promoted");
        assert!(!window_on_card(win2 + demand::CHUNK_2M + 2 * K64, K64), "5w unrequested page stays in RAM");
        assert_eq!(wrong(&card(at2, K64), 0, 31), Vec::<usize>::new());
        // Post-promotion CPU write to offset 64 KiB reaches the new VRAM frame.
        fill(at2, 0..1, 37);
        assert_eq!(wrong(&card(at2, K64), 0, 37), Vec::<usize>::new());
        // Reveal & verify second page in RAM still reads intact.
        lazy::want(at2 + K64, K64, lazy::Who::Record);
        assert_eq!(wrong(&card(at2 + K64, K64), 1, 33), Vec::<usize>::new());
        assert_eq!(lazy::unbind(at2, 2 * K64), Some(true));
        pool_gone(id2);
        assert!(!window_on_card(win2, K64));
    }

    /// Multi-threaded stress test for Wave 2 Item 2.3 (off-`um->lock` `PROT_NONE`
    /// CPU unmaps and 64-stripe `va_stripes` concurrent `mmap`): hammers disjoint
    /// 32 MiB stripes, an overlapping VA stripe, concurrent replica/collapse, and
    /// concurrent non-replica RAM<->VRAM moves + `settle`, then checks CPU and GPU bytes.
    #[test]
    #[ignore = "on the card: run it by name with --ignored --nocapture"]
    fn concurrent_striped_alias_map_unmap_and_moves() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        let Some(um) = get() else {
            eprintln!("no unified memory: RADV of setup.sh (VK_DRIVER_FILES) and an AMD card");
            return;
        };
        assert!(um.paging(), "the driver does not move pages");

        const PAGES: usize = 256; // 16 MiB pool: 0..128 replicated/collapsed, 128..256 moved
        const STRIPE: usize = 32 << 20; // 32 MiB = 1 << RADV_AMDGPU_UM_VA_STRIPE_SHIFT
        const WORKERS: usize = 4;
        const ITERS: usize = 120;

        let bytes = PAGES * K64;
        let (id, window) = pool(bytes as u64, false, true).expect("16 MiB paged RAM pool");
        // Reserve 5 x 32 MiB = 160 MiB: stripes 0..4 disjoint per worker, stripe 4 shared overlap.
        let arena = title_range(5 * STRIPE);
        span(arena, 5 * STRIPE);
        fill(window, 0..PAGES, 41);

        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        // 4 workers: each owns a distinct 32 MiB stripe for map -> read/verify -> unmap
        // on pages 0..128 (while mover replicates/collapses them), plus hammers a shared
        // overlapping VA in stripe 4 (exercising va_stripes serialization).
        for w in 0..WORKERS {
            let stop = Arc::clone(&stop);
            let ops = Arc::clone(&ops);
            handles.push(std::thread::spawn(move || {
                let my_base = arena + w * STRIPE;
                let shared_base = arena + 4 * STRIPE;
                for iter in 0..ITERS {
                    let page = (w * 32 + iter) % 128;
                    let va = my_base + (iter % 16) * K64;
                    assert!(alias(id, (page * K64) as u64, K64, va), "worker {w} disjoint alias");
                    let got = cpu(va, 0..1);
                    assert_eq!(
                        wrong(&got, page, 41),
                        Vec::<usize>::new(),
                        "worker {w} iter {iter} disjoint page {page}"
                    );
                    assert!(unalias(va, K64), "worker {w} disjoint unalias");

                    // Overlapping VA stripe contention across workers (unmapped cleanly after).
                    let overlap_va = shared_base + (iter % 2) * K64;
                    let _ = alias(id, (page * K64) as u64, K64, overlap_va);
                    let _ = unalias(overlap_va, K64);

                    ops.fetch_add(1, Ordering::Relaxed);
                }
                stop.load(Ordering::Relaxed);
            }));
        }

        // 5th thread: concurrently replicates/collapses pages 0..128 AND moves pages 128..256
        // RAM <-> VRAM + settle() to exercise page_move_gen race detection and settle's va_rwlock(wr).
        let mover_stop = Arc::clone(&stop);
        let mover = std::thread::spawn(move || {
            let mut rounds = 0usize;
            while !mover_stop.load(Ordering::Relaxed) || rounds < 6 {
                let rep_run = [[window as u64, 0, (128 * K64) as u64]];
                assert!(um.replicate_runs(&rep_run), "mover replicate_runs");
                assert!(
                    um.collapse_runs(&[[window as u64, ((rounds % 8) * 16 * K64) as u64, (16 * K64) as u64]]),
                    "mover collapse_runs"
                );
                let to_card = (rounds & 1) == 0;
                assert!(
                    um.place(window, (128 * K64) as u64, 128 * K64, to_card, true),
                    "mover place {to_card}"
                );
                assert!(um.settle(), "mover settle");
                rounds += 1;
                if rounds >= 24 && mover_stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            rounds
        });

        for h in handles {
            h.join().expect("worker panicked");
        }
        stop.store(true, Ordering::Relaxed);
        let mover_rounds = mover.join().expect("mover panicked");
        assert!(um.settle(), "final settle");
        let _ = unalias(arena + 4 * STRIPE, 2 * K64);

        // Final full-pool CPU + GPU byte verification after concurrent storm.
        assert!(alias(id, 0, bytes, arena), "final full alias");
        assert_eq!(wrong(&cpu(window, 0..PAGES), 0, 41), Vec::<usize>::new(), "final window");
        assert_eq!(wrong(&cpu(arena, 0..PAGES), 0, 41), Vec::<usize>::new(), "final title cpu");
        assert_eq!(wrong(&card(arena, bytes), 0, 41), Vec::<usize>::new(), "final card read");
        assert!(unalias(arena, bytes));
        pool_gone(id);
        println!(
            "concurrent stripe stress: {} worker map/verify/unmap ops across {} stripes + {} move/replicate/settle rounds: PASS",
            ops.load(Ordering::Relaxed),
            WORKERS + 1,
            mover_rounds
        );
    }

    #[test]
    fn title_vram_room_keeps_large_cards_identical() {
        const GIB: u64 = 1 << 30;
        // 16, 20 (RX 7900 XT), and 24 GiB cards keep the exact `reached - 12 GiB` rule.
        assert_eq!(title_vram_room(16 * GIB, None), 4 * GIB);
        assert_eq!(title_vram_room(20 * GIB, None), 8 * GIB);
        assert_eq!(title_vram_room(24 * GIB, None), 12 * GIB);
        assert_eq!(static_card_headroom(4 * GIB), STATIC_CARD_HEADROOM);
        assert_eq!(static_card_headroom(8 * GIB), STATIC_CARD_HEADROOM);
        assert_eq!(static_card_headroom(12 * GIB), STATIC_CARD_HEADROOM);
        // Explicit override on a 20 GiB card remains unchanged.
        assert_eq!(title_vram_room(20 * GIB, Some(10_240)), 10 * GIB);
        assert_eq!(title_vram_room(20 * GIB, Some(20_000)), 16 * GIB);
        assert_eq!(title_vram_room(20 * GIB, Some(512)), GIB);
    }

    #[test]
    fn title_vram_room_scales_proportionally_for_8gb_card() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        // RX 7600M XT reachable BAR is 8,176 MiB; exact 8 GiB is 8,192 MiB.
        let room_7600m = title_vram_room(8_176 * MIB, None);
        assert_eq!(room_7600m, 2_555 * MIB);
        assert_eq!(title_vram_room(8 * GIB, None), 2_560 * MIB);
        assert_eq!(title_vram_room(12 * GIB, None), 3_840 * MIB);
        // Bounded to [1 GiB, reached - 4 GiB].
        assert_eq!(title_vram_room(4 * GIB, None), GIB);
        // VICTORY_TITLE_VRAM_MB override still clamps to [1 GiB, reached - 4 GiB].
        assert_eq!(title_vram_room(8_176 * MIB, Some(2_048)), 2_048 * MIB);
        assert_eq!(title_vram_room(8_176 * MIB, Some(6_000)), 4_080 * MIB);
        assert_eq!(title_vram_room(8_176 * MIB, Some(256)), GIB);
        // Static headroom on 8 GB lets 5w (710 MiB) fit above 501 MiB live while
        // keeping 1w (2,199 MiB) out of monolithic static VRAM.
        assert!(static_card_fits(501 * MIB, 710 * MIB, room_7600m));
        assert!(!static_card_fits(501 * MIB, 2_199 * MIB, room_7600m));
    }
}

#[cfg(test)]
mod marks_model {
    //! [`place_added`] and [`place_cut`] under a model of what `map`,
    //! `forget`, `pool_gone` and `pool_to_card` keep of the views and the
    //! pools, without the driver: the marks with `VICTORY_CARD_MARKS` on are
    //! the marks with it off after every step.
    use super::*;

    /// The model's addresses: 128 pages of 64 KiB, two words of [`CARD`]
    /// that no other test marks (none maps), and these one at a time
    /// ([`turn`]).
    const BASE: usize = 1 << 30;
    const SIZE: usize = 128 * K64;
    const POOLS: usize = 6;

    fn turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Pool(bool),
        ToCard(usize),
        Gone(usize),
        Map(usize, usize, usize),
        Unmap(usize, usize),
    }

    struct Model {
        pools: Vec<Option<Pool>>,
        /// Base to length and pool, as `State::views`.
        views: BTreeMap<usize, (usize, usize)>,
        quick: bool,
    }

    impl Model {
        fn new(quick: bool) -> Model {
            for word in 0..SIZE / K64 / 64 {
                CARD[(BASE >> 22) + word].store(0, Ordering::Release);
            }
            Model {
                pools: Vec::new(),
                views: BTreeMap::new(),
                quick,
            }
        }

        /// `pool`: in the first free slot, of [`POOLS`].
        fn pool(&mut self, vram: bool) {
            let id = self
                .pools
                .iter()
                .position(Option::is_none)
                .unwrap_or(self.pools.len());
            if id == POOLS {
                return;
            }
            let pool = Some(Pool {
                vram,
                paged: false,
                card: false,
                demand: false,
                memory: 0,
                window: 0,
                bytes: SIZE as u64,
                views: 0,
                dead: false,
                places: Vec::new(),
                ragged: false,
            });
            if id == self.pools.len() {
                self.pools.push(pool);
            } else {
                self.pools[id] = pool;
            }
        }

        /// `pool_to_card`, of a pool that is not paged.
        fn pool_to_card(&mut self, id: usize) {
            if let Some(Some(pool)) = self.pools.get_mut(id)
                && !pool.vram
                && !pool.dead
                && pool.views == 0
            {
                pool.vram = true;
            }
        }

        /// `pool_gone`.
        fn pool_gone(&mut self, id: usize) {
            let Some(Some(pool)) = self.pools.get_mut(id) else {
                return;
            };
            pool.dead = true;
            card(pool);
            if pool.views == 0 {
                self.pools[id] = None;
            }
        }

        /// `map`, of a pool that is alive: its callers map no other.
        fn map(&mut self, id: usize, at: usize, len: usize) {
            if !matches!(self.pools.get(id), Some(Some(pool)) if !pool.dead) {
                return;
            }
            self.forget(at, len);
            self.views.insert(at, (len, id));
            if let Some(Some(pool)) = self.pools.get_mut(id) {
                pool.views += 1;
                if pool.vram {
                    place_added(pool, at, len, self.quick);
                }
            }
        }

        /// `forget`.
        fn forget(&mut self, at: usize, len: usize) {
            let end = at + len;
            let first = self
                .views
                .range(..=at)
                .next_back()
                .filter(|(base, view)| *base + view.0 > at)
                .map(|(base, _)| *base);
            let hit: Vec<usize> = first
                .into_iter()
                .chain(self.views.range(at + 1..end).map(|(base, _)| *base))
                .collect();
            for base in hit {
                let Some((bytes, id)) = self.views.remove(&base) else {
                    continue;
                };
                let mut pieces = 0;
                let mut left: [Option<(usize, usize)>; 2] = [None; 2];
                if base < at {
                    self.views.insert(base, (at - base, id));
                    left[0] = Some((base, at - base));
                    pieces += 1;
                }
                if base + bytes > end {
                    self.views.insert(end, (base + bytes - end, id));
                    left[1] = Some((end, base + bytes - end));
                    pieces += 1;
                }
                let (from, to) = (base.max(at), (base + bytes).min(end));
                let Some(Some(pool)) = self.pools.get_mut(id) else {
                    continue;
                };
                if pool.vram {
                    mark(&CARD, from, to - from, false);
                    place_cut(pool, base, left, self.quick);
                }
                pool.views = pool.views + pieces - 1;
                if pool.dead && pool.views == 0 {
                    self.pools[id] = None;
                }
            }
        }

        fn step(&mut self, op: Op) {
            match op {
                Op::Pool(vram) => self.pool(vram),
                Op::ToCard(id) => self.pool_to_card(id),
                Op::Gone(id) => self.pool_gone(id),
                Op::Map(id, at, len) => self.map(id, at, len),
                Op::Unmap(at, len) => self.forget(at, len),
            }
        }

        /// The marks of the model's pages.
        fn marks(&self) -> Vec<bool> {
            marked(&CARD, BASE, SIZE).collect()
        }

        /// The marks that the pools alone say, where every place starts and
        /// ends on 64 KiB pages: the pages of the place of each pool that is
        /// alone.
        fn alone_pages(&self) -> Vec<bool> {
            let mut marks = vec![false; SIZE / K64];
            for pool in self.pools.iter().flatten().filter(|pool| alone(pool)) {
                for &(at, len) in &pool.places {
                    for page in pages(at, len) {
                        marks[page - (BASE >> 16)] = true;
                    }
                }
            }
            marks
        }

        /// What the marks are argued from: a card pool's places are the
        /// views of it, no other pool has places, and a pool counts its
        /// views.
        fn check(&self) {
            for (id, pool) in self.pools.iter().enumerate() {
                let Some(pool) = pool else {
                    continue;
                };
                let views: Vec<(usize, usize)> = self
                    .views
                    .iter()
                    .filter(|(_, view)| view.1 == id)
                    .map(|(&base, view)| (base, view.0))
                    .collect();
                assert_eq!(pool.views as usize, views.len());
                let mut places = pool.places.clone();
                places.sort_unstable();
                assert_eq!(places, if pool.vram { views } else { Vec::new() });
                let whole = pool.places.iter().all(|&(at, len)| !ragged(at, len));
                assert!(pool.ragged || whole);
            }
            assert!(self.views.values().all(|view| self.pools[view.1].is_some()));
        }
    }

    fn next(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 11) as usize
    }

    /// Up to four pages of the model's addresses, one time in eight up to
    /// thirty-two, on `grid`.
    fn range(seed: &mut u64, grid: usize) -> (usize, usize) {
        let cells = SIZE / grid;
        let most = if next(seed).is_multiple_of(8) { 32 } else { 4 };
        let first = next(seed) % cells;
        let n = 1 + next(seed) % (cells - first).min(most * K64 / grid);
        (BASE + first * grid, n * grid)
    }

    /// `ops` steps, half of their ranges on `grid` and half on 64 KiB pages.
    fn script(mut seed: u64, grid: usize, ops: usize) -> Vec<Op> {
        (0..ops)
            .map(|_| {
                let grid = [K64, grid][next(&mut seed) % 2];
                let id = next(&mut seed) % POOLS;
                let (at, len) = range(&mut seed, grid);
                match next(&mut seed) % 16 {
                    0 => Op::Pool(!next(&mut seed).is_multiple_of(4)),
                    1 => Op::ToCard(id),
                    2 => Op::Gone(id),
                    3..=6 => Op::Unmap(at, len),
                    _ => Op::Map(id, at, len),
                }
            })
            .collect()
    }

    /// The marks after each step of `ops`.
    fn run(ops: &[Op], quick: bool, whole: bool) -> Vec<Vec<bool>> {
        let mut model = Model::new(quick);
        ops.iter()
            .map(|&op| {
                model.step(op);
                model.check();
                let marks = model.marks();
                if whole {
                    assert_eq!(marks, model.alone_pages(), "after {op:?}, quick {quick}");
                }
                marks
            })
            .collect()
    }

    #[test]
    fn the_quick_marks_are_the_marks_of_before() {
        let _turn = turn();
        for seed in 1..=24u64 {
            for grid in [K64, PTE] {
                let ops = script(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), grid, 4000);
                let before = run(&ops, false, grid == K64);
                let quick = run(&ops, true, grid == K64);
                if let Some(step) = before.iter().zip(&quick).position(|(a, b)| a != b) {
                    panic!(
                        "seed {seed}, grid {grid}: other marks after step {step}, {:?}",
                        ops[step]
                    );
                }
            }
        }
    }

    fn card_pool() -> Pool {
        let mut model = Model::new(false);
        model.pool(true);
        model.pools.remove(0).unwrap()
    }

    /// Which changes leave the other places' marks as they are: a mark set
    /// by hand on a place that is not the new one stays only then.
    #[test]
    fn only_a_pool_not_alone_and_never_ragged_keeps_its_marks() {
        let by_hand = |pool: &mut Pool, at: usize, len: usize, quick: bool| {
            mark(&CARD, BASE, K64, true);
            place_added(pool, at, len, quick);
            marked(&CARD, BASE, K64).all(|on| on)
        };
        let _turn = turn();
        let mut pool = card_pool();
        // The first place: alone, marked.
        place_added(&mut pool, BASE, K64, true);
        assert!(marked(&CARD, BASE, K64).all(|on| on));
        // The second: not alone any more, both unmarked.
        place_added(&mut pool, BASE + 2 * K64, K64, true);
        assert!(!marked(&CARD, BASE, 3 * K64).any(|on| on));
        // From here on it stays not alone: only the new place is marked.
        assert!(by_hand(&mut pool, BASE + 4 * K64, K64, true));
        assert!(!marked(&CARD, BASE + 4 * K64, K64).any(|on| on));
        // Without the switch all are marked again.
        assert!(!by_hand(&mut pool, BASE + 6 * K64, K64, false));
        // What forget leaves of a place needs no marks either.
        mark(&CARD, BASE, K64, true);
        place_cut(&mut pool, BASE + 6 * K64, [None, None], true);
        assert!(marked(&CARD, BASE, K64).all(|on| on));
        place_cut(&mut pool, BASE + 4 * K64, [None, None], false);
        assert!(!marked(&CARD, BASE, K64).any(|on| on));
        // A place off the 64 KiB grid: all are marked again from then on.
        assert!(!by_hand(&mut pool, BASE + 8 * K64, PTE, true));
        assert!(!by_hand(&mut pool, BASE + 10 * K64, K64, true));
    }

    /// `forget` unmarks whole pages: a cut off the 64 KiB grid unmarks a
    /// page of what it leaves, which is marked again while the pool is
    /// alone.
    #[test]
    fn a_cut_off_the_grid_leaves_the_rest_marked() {
        let _turn = turn();
        for quick in [false, true] {
            let mut model = Model::new(quick);
            model.pool(true);
            model.map(0, BASE, 2 * K64);
            model.forget(BASE + K64 + PTE, K64 - PTE);
            model.check();
            assert!(marked(&CARD, BASE, K64 + PTE).all(|on| on), "quick {quick}");
        }
    }

    /// Two pools on one 64 KiB page: the page's mark is that of the pool
    /// marked last, so a pool with a ragged place has all its places marked
    /// at each change, as before.
    #[test]
    fn a_ragged_pool_is_marked_again_over_another_pools_mark() {
        let _turn = turn();
        for quick in [false, true] {
            let mut model = Model::new(quick);
            model.pool(true);
            model.pool(true);
            model.map(0, BASE, K64);
            model.map(0, BASE + 2 * K64, K64 / 2);
            model.map(1, BASE + 2 * K64 + K64 / 2, K64 / 2);
            assert!(
                marked(&CARD, BASE + 2 * K64, K64).all(|on| on),
                "quick {quick}"
            );
            model.map(0, BASE + 4 * K64, K64);
            model.check();
            assert!(!marked(&CARD, BASE, 5 * K64).any(|on| on), "quick {quick}");
        }
    }
}

#[cfg(test)]
mod pool_ids {
    //! A pool's id goes to no new pool while the close of the pool that had
    //! it is under way: `forget` and `pool_gone` take a pool out under the
    //! state lock ([`State::take_pool`]) and close it once the lock is let go
    //! ([`close_pools`]), while `pool` picks an id under the lock
    //! ([`State::free_id`]). Without the driver: the state alone, and the
    //! real `forget`.
    use super::*;

    /// Title addresses that no other test maps or marks (`forget` unmarks
    /// them on [`SHOWN`]).
    const BASE: usize = 3 << 30;

    fn state() -> State {
        State {
            pools: Vec::new(),
            closing: Vec::new(),
            views: BTreeMap::new(),
            spans: BTreeMap::new(),
            cpu_spans: BTreeMap::new(),
            mirrors: BTreeMap::new(),
            phases: BTreeMap::new(),
            refused: false,
            seq: 0,
            changed: VecDeque::new(),
        }
    }

    /// A pool in the PC's memory, not paged: `forget` tells `residency`,
    /// `demand` and the card's marks nothing of it.
    fn in_ram(views: u64, dead: bool) -> Option<Pool> {
        Some(Pool {
            vram: false,
            paged: false,
            card: false,
            demand: false,
            memory: 0,
            window: 0,
            bytes: K64 as u64,
            views,
            dead,
            places: Vec::new(),
            ragged: false,
        })
    }

    #[test]
    fn an_id_goes_to_a_new_pool_only_once_its_close_has_ended() {
        let mut state = state();
        // Pool 0 alive, pool 1 dead with one view left, slot 2 empty.
        state.pools = vec![in_ram(0, false), in_ram(1, true), None];
        state.views.insert(BASE, (K64, 1, 0));
        assert_eq!(state.free_id(), 2);
        // The last view of pool 1 goes: `forget` takes it out, to be closed.
        let one = forget(&mut state, BASE, K64);
        assert_eq!(one.iter().map(|&(id, _)| id).collect::<Vec<_>>(), [1]);
        assert!(state.pools[1].is_none() && state.views.is_empty());
        // Its slot is empty and its close not done: the next pool gets the
        // slot that was empty before, and the one after a slot more.
        assert_eq!(state.free_id(), 2);
        state.pools[2] = in_ram(0, false);
        assert_eq!(state.free_id(), 3);
        // `pool_gone` of pool 0, which has no views: taken out at once.
        let zero = state.take_pool(0).expect("pool 0");
        assert_eq!(state.closing, [1, 0]);
        assert_eq!(state.free_id(), 3);
        // An empty slot is not taken out, and its id not held.
        assert!(state.take_pool(1).is_none());
        assert_eq!(state.closing, [1, 0]);
        // The close of pool 1 ends (`close_pools`): the next pool gets 1.
        state.closed(&one);
        assert_eq!(state.closing, [0]);
        assert_eq!(state.free_id(), 1);
        // And that of pool 0.
        state.closed(&[(0, zero)]);
        assert!(state.closing.is_empty());
        assert_eq!(state.free_id(), 0);
    }
}
