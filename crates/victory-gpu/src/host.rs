//! The host GPU: one D3D12 device and direct queue (decision 0007), and a
//! window to present on.
//!
//! The title's submissions go to the card without a wait for each
//! ([`Flight`]); ours that have to see their result are waited for
//! ([`Host::execute`]).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, FillRect, GetStockObject, HBRUSH, HDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    const SRV: u32 = 0x40 | 0x80;
    let s = pc_state(state) & !BUFFER_ONLY;
    if s & SRV != 0 { s | SRV } else { s }
}

/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
const RTV_RING: u32 = 1024;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    rtvs: ID3D12DescriptorHeap,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    dsvs: ID3D12DescriptorHeap,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Option<Presenter>>,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// Physical dedicated VRAM reported by the adapter (`DedicatedVideoMemory`),
    /// used to cap live budget inflation so compositor surfaces cannot be
    /// squeezed to 99-100% of physical VRAM.
    physical_vram: u64,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
/// In parts, a thread always in the same one: the list threads and those of
/// the heaps' records retire some 10,000 views a frame, and stood 12 ms a frame
/// for one lock of them all (run city1).
static RETIRED: [Mutex<std::collections::VecDeque<(u64, u64, Retired)>>; 16] =
    [const { Mutex::new(std::collections::VecDeque::new()) }; 16];

/// The calling thread's part of [`RETIRED`].
fn retired() -> std::sync::MutexGuard<'static, std::collections::VecDeque<(u64, u64, Retired)>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local! {
        static PART: usize = NEXT.fetch_add(1, Ordering::Relaxed) % RETIRED.len();
    }
    // (A thread that ends may come here after its locals are gone.)
    let part = PART.try_with(|p| *p).unwrap_or(0);
    RETIRED[part].lock().unwrap_or_else(|e| e.into_inner())
}

/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Highest D3D12 queue fence value actually signalled on `Host::fence`.
static FENCE_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource(ID3D12Resource),
}
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<crate::clock::Instant> = OnceLock::new();
    EPOCH
        .get_or_init(crate::clock::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// [`now_ms`] to the system's tick (16 ms): a few nanoseconds, where the
/// performance counter's are 25. For what is noted tens of thousands of
/// times a frame and read in tenths of a second.
pub(crate) fn coarse_ms() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // The same beginning as `now_ms`.
    static BEGAN: OnceLock<u64> = OnceLock::new();
    // SAFETY: a plain query.
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(*BEGAN.get_or_init(|| now.saturating_sub(now_ms())))
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start. Host copies of title memory, staging buffers and
/// host textures note when they were last used with it.
pub(crate) fn moment() -> u64 {
    (crate::frame::current() << 32) | ((coarse_ms() / 100) & 0xffff_ffff)
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn available_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullAvailPhys)
}

/// Total physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn total_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullTotalPhys)
}

/// Live process working set (RSS) in bytes, from `K32GetProcessMemoryInfo`.
pub(crate) fn process_working_set_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    ok.then_some(c.WorkingSetSize as u64)
}

/// How long host copies of textures the title fills must have been idle to
/// be let go, in milliseconds, and how many bytes of them go at most (the
/// longest idle first): none but those of ten minutes while what is in use
/// of the card (`used`: without what our own blocks have free, with what is
/// kept free for others) is under 88 % of its budget, else enough to come
/// down to 85 %.
///
/// (By those times everything idle for 2.5 s went from 75 % of the budget
/// on: 61,000 of them in the first 300 s of session play-1125-0203, at 78 to
/// 80 %, of which 13,000 were made and uploaded again.)
pub(crate) fn vram_keep(budget: u64, used: u64) -> (u64, u64) {
    vram_keep_at(budget, used, keep_line())
}

/// The line [`vram_keep`]'s thresholds hang on: 86, the code's own line for
/// new textures (`resource::ROOM_PERCENT`); with `VICTORY_TEXTURE_KEEP=line`
/// (off; local trial of 2026-12-02) the line as it is set
/// (`resource::room_percent`).
///
/// The rule's numbers (80, 86, 92; down to 76, 78, 80) fit a line of 86. A
/// start script that sets `VICTORY_TEXTURE_ROOM_PERCENT=72` to keep 4 GB of a
/// 20 GB card free stops new textures at 72 %, so the 80 % at which anything
/// idle would go are never reached: nothing is let go for ten minutes, the
/// card "has no room", and what the title streams in next reads zeros.
fn keep_line() -> u64 {
    static LINE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LINE.get_or_init(|| {
        if std::env::var("VICTORY_TEXTURE_KEEP").is_ok_and(|v| v.trim() == "line") {
            crate::resource::room_percent()
        } else {
            86
        }
    })
}

/// [`vram_keep`] for a card on which new textures are made up to `line`
/// percent of the budget: gentle from 6 under the line (down to 10 under it),
/// active from the line (down to 8 under it), urgent from 6 over it (down to
/// 6 under it). At 86 these are the rule's own numbers.
pub(crate) fn vram_keep_at(budget: u64, used: u64, line: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const GENTLE_MS: u64 = 4_000;
    const ACTIVE_MS: u64 = 2_000;
    const URGENT_MS: u64 = 1_200;
    const GENTLE_CAP: u64 = 192 << 20;
    const ACTIVE_CAP: u64 = 384 << 20;
    const URGENT_CAP: u64 = 512 << 20;
    if budget == 0 {
        return (5_000, u64::MAX);
    }
    let share = |percent: u64| budget / 100 * percent;
    if used < share(line.saturating_sub(6)) {
        (KEPT_MS, u64::MAX)
    } else if used < share(line) {
        (GENTLE_MS, (used - share(line.saturating_sub(10))).min(GENTLE_CAP))
    } else if used < share(line + 6) {
        (ACTIVE_MS, (used - share(line.saturating_sub(8))).min(ACTIVE_CAP))
    } else {
        (URGENT_MS, (used - share(line.saturating_sub(6))).min(URGENT_CAP))
    }
}

/// What one look for textures to let go does (`resource::let_go_idle`).
pub(crate) struct Keep {
    /// How long a host copy must have been idle to count as idle at all:
    /// for the blocks that go back to the card whole and the textures
    /// outside blocks, by what the card holds.
    pub(crate) idle_ms: u64,
    /// Bytes to give back to the card.
    pub(crate) back: u64,
    /// Bytes of room to make inside the blocks that stay (`u64::MAX`: none
    /// is wanted, textures are kept for minutes).
    pub(crate) room: u64,
    /// How long a host copy must have been idle to go for that room: never
    /// under `idle_ms`.
    pub(crate) room_ms: u64,
}

/// The look's plan from the card's memory: `used` of `budget`, `kept` free
/// for render targets not made yet, `coming_back` already let go and on its
/// way to the card, `free` in our own texture blocks that still take
/// textures, and whether more textures are admitted (`open`).
///
/// What goes back to the card (`back`, `idle_ms`) follows what the card
/// holds, free space of our blocks included: that space is the card's only
/// once its block is given back, and giving blocks back is what keeps the
/// card under the line where admissions close.
///
/// What goes for room inside the blocks (`room`, `room_ms`) follows what
/// textures hold, as [`vram_keep`] says of its `used`: free space in a block
/// is room already. By the card's share alone, a card at 88 % with 12 % of
/// it free in our blocks let textures go after 2 s idle at each look that
/// found them over 80 %, where 4 s is meant up to 86 % (201,938 let go and
/// 18.4 GB uploaded again in the 500 s of play-20261202-0250).
#[cfg(test)]
pub(crate) fn vram_plan(
    budget: u64,
    used: u64,
    kept: u64,
    coming_back: u64,
    free: u64,
    open: bool,
) -> Keep {
    vram_plan_at(budget, used, kept, coming_back, free, open, keep_line())
}

pub(crate) fn vram_plan_at(
    budget: u64,
    used: u64,
    kept: u64,
    coming_back: u64,
    free: u64,
    open: bool,
    line: u64,
) -> Keep {
    let settled = used.saturating_sub(coming_back);
    let (idle_ms, back) = vram_keep_at(budget, settled + kept, line);
    if back == u64::MAX {
        return Keep {
            idle_ms,
            back: 0,
            room: u64::MAX,
            room_ms: idle_ms,
        };
    }
    if !open {
        let (idle_ms, room) = vram_keep_at(budget, used + kept, line);
        return Keep {
            idle_ms,
            back,
            room,
            room_ms: idle_ms,
        };
    }
    let (room_ms, room) = match vram_keep_at(budget, settled.saturating_sub(free) + kept, line) {
        (_, u64::MAX) => (idle_ms, 0),
        (room_ms, room) => (room_ms.max(idle_ms), room),
    };
    Keep {
        idle_ms,
        back,
        room,
        room_ms,
    }
}

/// A depth texture (the title resource's host copy) and its twin, whose
/// depth plane was used before its pass.
pub(crate) type LatePlane = (
    std::sync::Arc<crate::resource::HostTexture>,
    std::sync::Arc<crate::resource::Twin>,
);

/// The flag memory is made with that [`resident`] waits for.
pub(crate) fn not_resident() -> D3D12_HEAP_FLAGS {
    D3D12_HEAP_FLAG_NONE
}

// SAFETY: D3D12 objects are free-threaded, the event is waited on by one
// thread at a time (the lock).

/// New memory (made with [`not_resident`]) is resident when this returns.
pub(crate) fn resident(object: &impl Interface) -> windows::core::Result<()> {
    image_fence::allocated(object);
    Ok(())
    // SAFETY: a live heap or resource of the device's.
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (staging
/// buffers, loose shadows, and the mapped pipeline library), scaled down
/// when free physical RAM is low or shared (NonLocal / GTT) memory is
/// pressed (>= 80% of budget). Never returns less than 2,000 ms.
/// With plenty of both, five minutes.
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    ram_idle_for_pressure(avail_phys, shared_memory_pressed())
}

fn ram_idle_for_pressure(avail_phys: Option<u64>, gtt_pressed: bool) -> u64 {
    let ms = ram_idle_for(avail_phys);
    if gtt_pressed { ms.min(5_000) } else { ms }
}

fn ram_idle_for(avail_phys: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const KEPT_MS: u64 = 300_000;
    if avail_phys.is_some_and(|avail| avail >= 12 * GIB) {
        return KEPT_MS;
    }
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Once a second on a background thread ([`start_sweep`]): lets go of what
/// nothing names any more (copies of windows of title memory, staging
/// buffers, host copies of textures the title fills). Every victim is
/// verified idle and held by its table alone (`Arc::strong_count == 1`, COM
/// `references == 1`) and retired via [`retire`] (`BURY_LAG` submissions
/// after those in flight), so the sweep needs neither a GPU settle nor the
/// submission lock.
fn sweep() {
    // The in-place probe and census, if asked for.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::pool::room(host().and_then(|h| h.video_memory()));
    crate::pipeline::trim_library();
    crate::shadow::let_go_idle();
    crate::shadow::trim_staging_pool();
    crate::texture::let_go_idle();
    crate::resource::let_go_idle();
    static LAST_TRIM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if now >= LAST_TRIM.load(Ordering::Relaxed) + 10_000 {
        LAST_TRIM.store(now, Ordering::Relaxed);
        crate::card_pool::trim(2);
        crate::texture::trim_through();
    }
}

/// Starts the background idle-sweep thread once.
fn start_sweep() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-sweep".into())
            .spawn(|| {
                crate::cores::pin_background_worker("victory-sweep");
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    if host().is_some() {
                        sweep();
                    }
                }
            });
    });
}

/// The number of the newest submission begun, and of the newest of which all
/// before it have finished too.
pub(crate) fn submissions() -> (u64, u64) {
    (
        STARTED.load(Ordering::Acquire),
        FINISHED.load(Ordering::Acquire),
    )
}

/// Highest D3D12 fence value signalled on `Host::fence` so far.
pub(crate) fn fence_sent() -> u64 {
    FENCE_SENT.load(Ordering::Acquire)
}

/// Current GPU-completed value of `Host::fence` (`u64::MAX` if no host device).
pub(crate) fn fence_completed() -> u64 {
    let Some(h) = host() else {
        return u64::MAX;
    };
    // SAFETY: `h.fence` is a live D3D12 fence owned by the singleton `Host`.
    unsafe { h.fence.GetCompletedValue() }
}

// A removed D3D12 device reports the maximum fence value, not completion.
fn fence_completion_proven(completed: u64, target: u64, device_ok: bool) -> bool {
    device_ok && completed != u64::MAX && target != 0 && completed >= target
}

/// Blocks until `Host::fence` reaches `target` (which must already have been
/// signalled, i.e. `target <= fence_sent()`). Returns `false` if the device
/// was removed or the wait failed.
pub(crate) fn wait_fence(target: u64) -> bool {
    if target == 0 {
        return true;
    }
    if target > fence_sent() {
        return false;
    }
    let Some(h) = host() else {
        return true;
    };
    // SAFETY: `h.fence` and `h.device` are live; passing a null `HANDLE`
    // blocks the calling thread until `h.fence >= target`.
    unsafe {
        let completed = h.fence.GetCompletedValue();
        let device_ok = h.device.GetDeviceRemovedReason().is_ok();
        if completed == u64::MAX || !device_ok {
            return false;
        }
        if fence_completion_proven(completed, target, device_ok) {
            return true;
        }
        if h.fence
            .SetEventOnCompletion(target, windows::Win32::Foundation::HANDLE::default())
            .is_err()
        {
            return false;
        }
        fence_completion_proven(
            h.fence.GetCompletedValue(),
            target,
            h.device.GetDeviceRemovedReason().is_ok(),
        )
    }
}

/// Drops `object` once every submission begun by now, or in the line, has
/// finished, plus [`BURY_LAG_FRAMES`] frames (at least [`BURY_LAG_MIN`] and at
/// most [`BURY_LAG`] submissions).
pub(crate) fn retire<T: 'static>(object: T) {
    RETIREMENTS.fetch_add(1, Ordering::Relaxed);
    retired().push_back((
        newest_submission(),
        crate::frame::current(),
        Retired::Any(Box::new(object)),
    ));
}

/// [`retire`] for a resource.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    RETIREMENTS.fetch_add(1, Ordering::Relaxed);
    retired().push_back((
        newest_submission(),
        crate::frame::current(),
        Retired::Resource(object),
    ));
}

/// The number of the newest submission that may name what is alive now:
/// those the title made and the host has not begun get the next numbers.
fn newest_submission() -> u64 {
    STARTED.load(Ordering::Acquire) + crate::queue::queued()
}

/// Maximum submissions an object let go or landed host list waits after its
/// submission finishes (hard upper bound during loading/0-fps pauses).
const BURY_LAG: u64 = 128;

/// Minimum submissions kept behind completion even when frames advance slowly.
const BURY_LAG_MIN: u64 = 16;

/// Target frame lag after completion (~3 frames, matching the original "about
/// two frames" margin from 60-submits/frame days after submission joining cut
/// submissions to ~6.5/frame, where a fixed 128-flight lag held ~20 frames /
/// ~5,200 dead host lists in VRAM).
const BURY_LAG_FRAMES: u64 = 3;

/// Whether a retired entry from `(at, retired_frame)` is past the bury lag.
pub(crate) fn bury_ready(at: u64, retired_frame: u64, finished: u64, current_frame: u64) -> bool {
    let Some(submissions) = finished.checked_sub(at) else {
        return false;
    };
    submissions >= BURY_LAG
        || (submissions >= BURY_LAG_MIN
            && current_frame.saturating_sub(retired_frame) >= BURY_LAG_FRAMES)
}

/// Whether the oldest entry of `remaining` landed flights (stamped with
/// `landed_frame`) should be drained for recycling at `current_frame`.
fn land_should_drain(remaining: usize, landed_frame: u64, current_frame: u64) -> bool {
    remaining > BURY_LAG as usize
        || (remaining > BURY_LAG_MIN as usize
            && current_frame.saturating_sub(landed_frame) >= BURY_LAG_FRAMES)
}

/// Background dropper for retired D3D12 resources (`bury`): keeps 2,000-6,400
/// texture destruction bursts from `victory-sweep` off the relay thread so
/// `FINISHED`, title fence wakes, and present pacing never stall.
fn burier() -> Option<&'static std::sync::mpsc::SyncSender<Vec<(u64, u64, Retired)>>> {
    static TX: OnceLock<Option<std::sync::mpsc::SyncSender<Vec<(u64, u64, Retired)>>>> =
        OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<(u64, u64, Retired)>>(64);
        std::thread::Builder::new()
            .name("victory-bury".into())
            .spawn(move || {
                crate::cores::pin_background_worker("victory-bury");
                // SAFETY: plain priority call on our own background thread.
                unsafe {
                    use windows::Win32::System::Threading::*;
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                while let Ok(batch) = rx.recv() {
                    drop(batch);
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}

/// Drops what waited for submissions up to `finished` ([`bury_ready`]). The
/// numbers come in order, but for threads that overtake each other: one of
/// those is dropped a little later than it could be.
fn bury(finished: u64) {
    let frame = crate::frame::current();
    let tx = burier();
    for part in &RETIRED {
        let done: Vec<(u64, u64, Retired)> = {
            let mut retired = part.lock().unwrap_or_else(|e| e.into_inner());
            let n = retired
                .iter()
                .take_while(|(at, retired_frame, _)| bury_ready(*at, *retired_frame, finished, frame))
                .count();
            if n == 0 {
                continue;
            }
            retired.drain(..n).collect()
        };
        if let Some(tx) = tx {
            if let Err(std::sync::mpsc::TrySendError::Full(batch) | std::sync::mpsc::TrySendError::Disconnected(batch)) =
                tx.try_send(done)
            {
                drop(batch);
            }
        } else {
            drop(done);
        }
    }
}

/// Objects let go ([`retire`]) since the start.
static RETIREMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the layer did to the host's objects lately, newest last (sweeps that
/// let host copies go, pipeline library calls, saves and trims): said once when
/// the host device is removed ([`log_removal_context`]), with what the
/// submitting thread and the pipeline workers were doing at that moment. A
/// device the driver removes "internally" names no command, and the pass that
/// happens to notice first names only the view it was at: the three such losses
/// of runs 72, 73 and 82 each came within 5 ms of a pipeline library call that
/// no line of the log tied to them.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> =
    Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<crate::clock::Instant> = OnceLock::new();
    EPOCH
        .get_or_init(crate::clock::Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]); `what` is only
/// run when the trail is kept.
pub(crate) fn trail(what: impl FnOnce() -> String) {
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline library's state and the calls running in it,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions (nothing of ours was running on the card)",
        1 => "preparing a submission (nothing of ours was running on the card)",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote (nothing of ours was running on the card)",
    };
    let mut text = format!(
        "the submitting thread was {phase}, of {} lists, for {:.1} ms; {}; objects let go so far {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::library_removal_note(),
        RETIREMENTS.load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(
            text,
            "\n  {:.1} ms before, thread {thread}: {what}",
            ms(*at)
        );
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed. A second thread that finds it removed waits here
/// until the first has said it: it would otherwise go on to end the process
/// while the first is still gathering the device-removed data, and the one
/// report that names the cause would never reach the log.
pub(crate) fn log_removal_context() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::error!("when the host device went: {}", removal_context());
        if dred_any() {
            let data = host().map(|h| h.removal_data(&[])).unwrap_or_default();
            tracing::error!(
                "device-removed data{}",
                if data.is_empty() { "; none" } else { &data }
            );
        }
    });
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working (the
/// card idle behind us: preparing and copying back are done with the card
/// standing); and how long that thread stood waiting for the card.
///
/// Every send of lists to the queue is followed by a signal on a fence of
/// the clock's own ([`Host::card_sent`]). A thread of the clock waits for
/// the newest signal and notes the moment the card reached it with nothing
/// newer sent; the next send ends that idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 {
        (now_us() + 1).saturating_sub(since)
    } else {
        0
    };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: crate::clock::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    state: Mutex<(
        u64,
        Option<(crate::clock::Instant, u64)>,
        Option<(ID3D12Fence, u64)>,
    )>,
    sent: std::sync::Condvar,
}

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread: waits for the newest signal sent and notes when the
/// card got there with nothing newer behind it.
fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let (target, fence, value) = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            let (fence, value) = state
                .2
                .as_ref()
                .map_or((&clock.fence, state.0), |(fence, value)| (fence, *value));
            (state.0, fence.clone(), value)
        };
        unsafe {
            if fence.GetCompletedValue() < value && fence.SetEventOnCompletion(value, event).is_ok()
            {
                WaitForSingleObject(event, INFINITE);
            }
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((crate::clock::Instant::now(), worked()));
        }
    }
}

/// Frame lengths of a second for the frame-rate line: the longest (us) and
/// how many took 45, 60, 80 and 100 ms and more. A second's mean hides them:
/// a frame of 80 ms among thirty moves it by 1.5 ms.
#[derive(Clone, Copy, Default)]
struct FrameLengths {
    longest_us: u64,
    over: [u32; 4],
}

impl FrameLengths {
    const OVER_MS: [u64; 4] = [45, 60, 80, 100];

    fn count(&mut self, us: u64) {
        self.longest_us = self.longest_us.max(us);
        for (n, ms) in self.over.iter_mut().zip(Self::OVER_MS) {
            *n += u32::from(us >= ms * 1000);
        }
    }
}

/// For the frame-rate line: the second's frames and their lengths, and
/// [`CARD_CLOCK_US`] per frame, `ms` being the frame's time.
fn card_clock_line(frames: f64, ms: f64, lengths: FrameLengths) {
    let [idle, behind, stood] =
        [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        target: "stats",
        idle_ms = crate::two(idle),
        busy_percent = crate::two(if ms > 0.0 {
            (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0)
        } else {
            0.0
        }),
        idle_behind_us_ms = crate::two(behind),
        stood_ms = crate::two(stood),
        frames,
        frame_ms = crate::two(ms),
        longest_ms = crate::two(lengths.longest_us as f64 / 1000.0),
        over45 = lengths.over[0],
        over60 = lengths.over[1],
        over80 = lengths.over[2],
        over100 = lengths.over[3],
        "clock"
    );
}

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of run 60,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second allocator and list, made when it
/// first needs one); and, in diagnostics builds, the
/// bytes the process's private memory grew by while lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in run 65, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in run 69: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes (diagnostics: around the making of lists).
#[cfg(feature = "diagnostics")]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build names the command).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            text.push_str(&format!("; device removed: {e}"));
            log_removal_context();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => {
                text.push_str("; a diagnostics build with VICTORY_D3D12_DEBUG=1 names the command")
            }
            None => {}
        }
    }
    tracing::error!("{text}");
    // Tests have no log: the reason goes to their output.
    #[cfg(test)]
    eprintln!("host GPU failure: {text}");
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// The host GPU if it is made already.
#[cfg(feature = "diagnostics")]
pub(crate) fn made_host() -> Option<&'static Host> {
    HOST.get()?.as_ref()
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => Some(host),
        Err(e) => {
            tracing::warn!(error = %e, "no host D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

fn create() -> windows::core::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer only in builds with diagnostics.
        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "no D3D12 debug layer"),
            }
            // GPU-based validation (`VICTORY_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if crate::switch::on("VICTORY_D3D12_GBV")
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::info!("GPU-based validation on");
            }
        }
        // Diagnostics: device-removed data (the command that faulted, the
        // faulting address), read when the device is removed.
        if dred_any() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                if dred_on() || dred_light() {
                    dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                tracing::info!(
                    breadcrumbs = dred_on() || dred_light(),
                    markers = dred_on(),
                    "crash tracing on (device-removed data)"
                );
            } else {
                tracing::warn!(
                    "crash tracing asked for and not there: no device-removed data settings"
                );
            }
        }
        let mut device: Option<ID3D12Device> = None;
        // Diagnostics: the software adapter, on which a shader's wild access
        // is an access violation in this process (a crash report with the
        // address and instruction) instead of a GPU fault and driver reset.
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP") {
            let adapter = warp_adapter()?;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            tracing::info!("host device on the software adapter (WARP)");
        } else {
            device = Some(victory_shader::emit::host::create_preferred_device()?);
            // Whether a GPU hang ends the run or freezes the PC (#1054).
            crate::tdr::log();
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        // Before anything is made with it (`VICTORY_RECORD`).
        #[cfg(feature = "diagnostics")]
        crate::replay::record::from_env(&device);
        // `VICTORY_D3D12_BACKGROUND=0`: the runtime's background work (the
        // driver compiling shaders again on the "D3D Background Thread"s,
        // for minutes after pipelines were made or loaded) is switched off.
        // An experiment: while those threads ran, the same shot took
        // 1,000-1,200 ms a frame, and 830-950 ms from the moment they
        // stopped (run 54, 08:32:01 to 08:32:06). Left as it is by default:
        // whether the card is slower with the shaders it then keeps is not
        // known.
        if std::env::var_os("VICTORY_D3D12_BACKGROUND").is_some_and(|v| v == "0")
            && let Ok(device6) = device.cast::<ID3D12Device6>()
        {
            let set = device6.SetBackgroundProcessingMode(
                D3D12_BACKGROUND_PROCESSING_MODE_DISABLE_BACKGROUND_WORK,
                D3D12_MEASUREMENTS_ACTION_KEEP_ALL,
                None,
                None,
            );
            tracing::info!(
                ok = set.is_ok(),
                "the host's background shader work is switched off (VICTORY_D3D12_BACKGROUND=0)"
            );
        }
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        if device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS1,
                (&raw mut o1).cast(),
                size_of_val(&o1) as u32,
            )
            .is_ok()
        {
            tracing::info!(
                min = o1.WaveLaneCountMin,
                max = o1.WaveLaneCountMax,
                "host wave lanes"
            );
            victory_shader::emit::set_host_max_wave(o1.WaveLaneCountMax);
            // (RDNA has waves of 32 and 64, the vendor's older cards of 64 alone.)
            let amd = crate::indirect::amd(&device);
            let rdna = amd && o1.WaveLaneCountMin == 32 && o1.WaveLaneCountMax == 64;
            victory_shader::emit::set_host_rdna(rdna);
            let radv_bridges = rdna
                && crate::um::available()
                && std::env::var_os("VICTORY_RADV_BRIDGES").is_none_or(|v| v != "0");
            victory_shader::emit::set_host_radv(radv_bridges);
            tracing::info!(
                on = radv_bridges,
                "custom RADV shader instruction bridges"
            );
        }
        // The console's ray-tracing node test by the card's own instruction,
        // over title memory where the title has it: with the structures in
        // place, on a card and a driver that have it (`VICTORY_BVH_HARDWARE=0`:
        // inline code as on any other host).
        let card_tests = std::env::var_os("VICTORY_BVH_HARDWARE").is_none_or(|v| v != "0")
            && crate::memory::in_place()
            && crate::um::card_tests_nodes()
            && node_test::apart();
        victory_shader::emit::set_host_bvh(card_tests);
        tracing::info!(
            on = card_tests,
            "the ray-tracing node test by the card's own instruction"
        );
        crate::hwrt::resolve_from_device(&device);
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let dsvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let dsv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        let mut physical_vram = 0u64;
        if let Some(desc) = adapter.as_ref().and_then(|a| a.GetDesc1().ok()) {
            physical_vram = desc.DedicatedVideoMemory as u64;
            let name = String::from_utf16_lossy(&desc.Description);
            tracing::info!(
                adapter = name.trim_end_matches('\0'),
                vendor = format_args!("{:#06x}", desc.VendorId),
                device = format_args!("{:#06x}", desc.DeviceId),
                vram_mb = desc.DedicatedVideoMemory >> 20,
                "host D3D12 adapter"
            );
        }
        tracing::info!("host D3D12 device ready");
        Ok(Host {
            device,
            queue,
            fence,
            submitted: Mutex::new(0),
            event,
            rtvs,
            rtv_size,
            dsvs,
            dsv_size,
            next_dsv: AtomicU32::new(0),
            messages,
            next_rtv: AtomicU32::new(0),
            presenter: Mutex::new(None),
            adapter,
            physical_vram,
        })
    }
}

impl Host {
    /// The driver's version, as the system counts it (0: not known).
    pub(crate) fn adapter_id(&self) -> [u8; 16] {
        let desc = self
            .adapter
            .as_ref()
            .and_then(|a| unsafe { a.GetDesc1().ok() });
        let mut id = [0; 16];
        if let Some(d) = desc {
            for (bytes, word) in id
                .chunks_exact_mut(4)
                .zip([d.VendorId, d.DeviceId, d.SubSysId, d.Revision])
            {
                bytes.copy_from_slice(&word.to_le_bytes());
            }
        }
        id
    }

    pub(crate) fn driver(&self) -> i64 {
        let adapter = self.adapter.as_ref();
        // SAFETY: a plain query.
        adapter.map_or(0, |a| {
            unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0)
        })
    }
}

/// DXGI may return hardware for `EnumWarpAdapter` (notably under Proton).
/// Reject it before creating a device in diagnostics' software-only mode.
pub(crate) fn warp_adapter() -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: plain DXGI adapter queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter()?;
        let desc = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            tracing::warn!(
                vendor = format_args!("{:#x}", desc.VendorId),
                flags = format_args!("{:#x}", desc.Flags),
                "DXGI did not identify the WARP adapter as software; refusing device"
            );
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        Ok(adapter)
    }
}

/// For tests: `lists` sent in one call on a direct queue of their own, with
/// a [`joint`] before each list of `cuts`, and waited for.
#[cfg(test)]
pub(crate) fn run_joined(host: &Host, lists: Vec<Option<ID3D12CommandList>>, cuts: &[usize]) {
    let mut pooled = Vec::new();
    let joints: Vec<Option<ID3D12CommandList>> = cuts
        .iter()
        .map(|_| joint(host, &mut pooled, JointBefore::ALL).map(Some))
        .collect::<Option<Vec<_>>>()
        .expect("joints are recorded");
    // SAFETY: a queue and fence of our own; closed lists.
    unsafe {
        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .unwrap();
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.ExecuteCommandLists(&joined(lists, cuts, joints));
        queue.Signal(&fence, 1).unwrap();
        let began = std::time::Instant::now();
        while fence.GetCompletedValue() < 1 {
            assert!(began.elapsed().as_secs() < 10, "the call did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    preludes_sent(pooled, 0, 0);
}

#[cfg(test)]
mod tests {
    /// A joint stands before the list each cut names, and nothing moves.
    #[test]
    fn joints_go_before_the_lists_that_begin_parts() {
        let lists = || vec![1, 2, 3, 4];
        assert_eq!(super::joined(lists(), &[], vec![]), [1, 2, 3, 4]);
        assert_eq!(super::joined(lists(), &[2], vec![10]), [1, 2, 10, 3, 4]);
        assert_eq!(
            super::joined(lists(), &[1, 2], vec![10, 11]),
            [1, 10, 2, 11, 3, 4]
        );
        assert_eq!(
            super::joined(lists(), &[1, 3], vec![10, 11]),
            [1, 10, 2, 3, 11, 4]
        );
    }

    /// Three parts in one call, each copying what the one before copied,
    /// with joints between them: the last copy holds the first value.
    #[test]
    fn parts_in_one_call_run_in_order() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::Interface;
        let Some(host) = super::host() else {
            return;
        };
        let _ = host.log_messages();
        let Some(buffers) = (0..4)
            .map(|_| host.shared_buffer(256))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        // SAFETY: mapped buffers of 256 bytes.
        unsafe {
            for (i, (_, data)) in buffers.iter().enumerate() {
                (*data as *mut u32).write_volatile(if i == 0 { 0x5eed_1234 } else { 0 });
            }
        }
        // SAFETY: plain creation and recording on closed, owned lists.
        let parts: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> = unsafe {
            (0..3)
                .map(|i| {
                    let allocator: ID3D12CommandAllocator = host
                        .device
                        .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                        .unwrap();
                    let list: ID3D12GraphicsCommandList = host
                        .device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                        .unwrap();
                    list.CopyBufferRegion(&buffers[i + 1].0, 0, &buffers[i].0, 0, 4);
                    list.Close().unwrap();
                    (allocator, list)
                })
                .collect()
        };
        let lists: Vec<Option<ID3D12CommandList>> =
            parts.iter().map(|(_, list)| list.cast().ok()).collect();
        super::run_joined(host, lists, &[1, 2]);
        // SAFETY: as above; the card is done with it.
        let last = unsafe { (buffers[3].1 as *const u32).read_volatile() };
        assert_eq!(last, 0x5eed_1234);
        assert_eq!(host.log_messages(), None);
    }

    /// A list of ours is found by its name, with the debug layer's note or not.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_list_is_found_by_the_number_in_its_name() {
        assert_eq!(super::list_number("victory host list 7"), Some(7));
        assert_eq!(
            super::list_number("victory host list 158 (debug layer indirect)"),
            Some(158)
        );
        assert_eq!(super::list_number("victory host list 7x"), None);
        assert_eq!(super::list_number("victory host list 7 x"), None);
        assert_eq!(super::list_number("another list 7"), None);
        assert_eq!(super::list_number(""), None);
    }

    /// What is there of a range some of whose pages are not: those bytes,
    /// counted, and zeros for the rest, whatever the buffer held.
    #[test]
    fn what_is_there_is_read_and_the_rest_is_zeros() {
        use windows_sys::Win32::System::Memory::*;
        const SIZE: usize = 0x8_0000;
        // SAFETY: a reservation of ours; only committed pages are written.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!at.is_null());
            // 0-0x1_1000 and 0x3_0000-0x4_0000 are there.
            for (from, len) in [(0, 0x1_1000), (0x3_0000, 0x1_0000)] {
                assert!(
                    !VirtualAlloc(at.add(from).cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null()
                );
                at.add(from).write_bytes(0x5a, len);
            }
            // From an address inside a page, as textures are packed.
            let mut out = vec![0x77u8; SIZE - 0x300];
            assert_eq!(
                super::read_there(at.add(0x300), &mut out),
                0x1_1000 - 0x300 + 0x1_0000
            );
            for (i, &b) in out.iter().enumerate() {
                let from = i + 0x300;
                let there = from < 0x1_1000 || (0x3_0000..0x4_0000).contains(&from);
                assert_eq!(b, if there { 0x5a } else { 0 }, "byte {from:#x}");
            }
            // All there: one read.
            let mut out = vec![0x77u8; 0x1_0000];
            assert_eq!(super::read_there(at.add(0x1000), &mut out), 0x1_0000);
            assert!(out.iter().all(|&b| b == 0x5a));
            // Nothing there.
            let mut out = vec![0x77u8; 0x1_0000];
            assert_eq!(super::read_there(at.add(0x5_0000), &mut out), 0);
            assert!(out.iter().all(|&b| b == 0));
            assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// Zeros for a title destination that went meanwhile are no fault.
    #[test]
    fn zeros_where_nothing_is_are_lost() {
        use windows_sys::Win32::System::Memory::*;
        // SAFETY: a reservation of ours, its first page committed.
        unsafe {
            let at =
                VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE).is_null());
            at.write_bytes(7, 4096);
            super::zero(at, 4096);
            assert!(std::slice::from_raw_parts(at, 4096).iter().all(|&b| b == 0));
            super::zero(at.add(4096), 4096);
            VirtualFree(at.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn sparse_copies_preserve_islands_and_observe_remaps() {
        use windows_sys::Win32::System::Memory::*;
        const N: usize = 5 << 16;
        // SAFETY: we reserve a private region, commit selected pages inside it,
        // and only directly access the pages while they are writable.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), N, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            let mut expected = vec![0; N];
            for (offset, value) in [(0, 9), (2 << 16, 37), (N - 4096, 85)] {
                let at = base.add(offset);
                assert_eq!(
                    VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE),
                    at.cast()
                );
                at.write_bytes(value, 4096);
                expected[offset..offset + 4096].fill(value);
            }
            for remap in [false, true] {
                if remap {
                    let mut old = 0;
                    assert_ne!(
                        VirtualProtect(base.cast(), 4096, PAGE_NOACCESS, &mut old),
                        0
                    );
                    expected[..4096].fill(0);
                    let at = base.add(1 << 16);
                    assert_eq!(
                        VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE),
                        at.cast()
                    );
                    at.write_bytes(0xc7, 4096);
                    expected[1 << 16..(1 << 16) + 4096].fill(0xc7);
                }
                let mut out = vec![0xee; N];
                super::copy_mapped(out.as_mut_ptr().add(27), base.add(27), N - 54, false);
                assert_eq!(out[27..N - 27], expected[27..N - 27]);
                assert!(out[..27].iter().chain(&out[N - 27..]).all(|&v| v == 0xee));
            }
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    use super::*;

    #[test]
    fn warp_adapter_accepts_only_software() {
        // This probes DXGI without creating a D3D12 device or running a title.
        // SAFETY: plain DXGI adapter queries.
        let raw = unsafe {
            let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            else {
                return;
            };
            factory.EnumWarpAdapter::<IDXGIAdapter>()
        };
        let Ok(raw) = raw else { return };
        // SAFETY: EnumWarpAdapter returns a DXGI adapter, which implements
        // IDXGIAdapter1; `raw` owns that interface.
        let desc = unsafe { raw.cast::<IDXGIAdapter1>().unwrap().GetDesc1().unwrap() };
        eprintln!(
            "EnumWarpAdapter: vendor={:#x}, flags={:#x}",
            desc.VendorId, desc.Flags
        );
        assert_eq!(
            warp_adapter().is_ok(),
            desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        );
    }
}

#[inline]
fn pack_consumers(stages: u8, consumers: u8) -> u32 {
    let s = u32::from(stages);
    let mut out = 0u32;
    if consumers & crate::waits::COMPUTE != 0 {
        out |= s;
    }
    if consumers & crate::waits::DRAWS_NON_PIXEL != 0 {
        out |= s << 8;
    }
    if consumers & crate::waits::DRAWS_PIXEL != 0 {
        out |= s << 16;
    }
    out
}

#[inline]
fn unpack_consumers(packed: u32, consumers: u8) -> u8 {
    let mut out = 0u8;
    if consumers & crate::waits::COMPUTE != 0 {
        out |= packed as u8;
    }
    if consumers & crate::waits::DRAWS_NON_PIXEL != 0 {
        out |= (packed >> 8) as u8;
    }
    if consumers & crate::waits::DRAWS_PIXEL != 0 {
        out |= (packed >> 16) as u8;
    }
    out
}

/// The places of clamped records in one scratch buffer (256 KiB): 32
/// batches of 256 jobs or 8 of 1,024 ([`HostList::batch_place`]).
const BATCH_SLOTS: u32 = 8192;

/// Pooled indirect-batch UAV buffer in `D3D12_RESOURCE_STATE_COMMON`, shared
/// across all `HostList`s so idle lists never retain duplicate VRAM buffers.
struct BatchBuf(ID3D12Resource);
// SAFETY: D3D12 resources are free-threaded; buffers enter the pool only after
// their owning list's last GPU submission has completed and transitioned them
// back to COMMON.
unsafe impl Send for BatchBuf {}

static SPARE_BATCH: Mutex<Vec<BatchBuf>> = Mutex::new(Vec::new());
const SPARE_BATCH_MAX: usize = 64;

fn take_batch_buffer(size: u64) -> Option<ID3D12Resource> {
    if let Some(BatchBuf(buf)) = SPARE_BATCH.lock().unwrap_or_else(|e| e.into_inner()).pop() {
        return Some(buf);
    }
    // 64 KiB: placed together (`crate::card_pool`), not 256 KiB of the card each.
    let host = host()?;
    let made = crate::card_pool::buffer(&host.device, size).or_else(|| host.uav_buffer(size))?;
    name(&made, || format!("indirect batches {size:#x}"));
    Some(made)
}

fn give_batch_buffers(buffers: Vec<ID3D12Resource>) {
    if buffers.is_empty() {
        return;
    }
    let limit = SPARE_BATCH_MAX;
    let mut overflow = Vec::new();
    {
        let mut spare = SPARE_BATCH.lock().unwrap_or_else(|e| e.into_inner());
        for buf in buffers {
            if spare.len() < limit {
                spare.push(BatchBuf(buf));
            } else {
                overflow.push(buf);
            }
        }
    }
    drop(overflow);
}

/// A host command list and its allocator, always used together.
/// Process-wide latch set once any `ExecuteIndirect` with a non-null count
/// buffer has ever been recorded. While `false`, title indirect argument
/// buffers are read exclusively by our compute clamp pass (never directly by
/// `ExecuteIndirect` on PFP), which finishes via `waits::CLAMPED` before draws
/// begin.
static ANY_INDIRECT_COUNT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Records that an `ExecuteIndirect` with a title count buffer ran.
pub(crate) fn mark_indirect_count() {
    ANY_INDIRECT_COUNT.store(true, Ordering::Release);
}

/// Whether any `ExecuteIndirect` with a title count buffer has been recorded.
pub(crate) fn had_any_indirect_count() -> bool {
    ANY_INDIRECT_COUNT.load(Ordering::Acquire)
}

pub(crate) struct HostList {
    #[cfg(feature = "diagnostics")]
    pub(crate) gpuvm: Mutex<crate::gpuvm::Uses>,
    pub(crate) arena_uses: std::sync::atomic::AtomicBool,
    allocator: Mutex<Aged>,
    /// With barriers held and joined (`rec`).
    pub(crate) list: rec::Rec,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// What the list does with depth textures that have a colour twin, by
    /// twin ([`TwinUse`]).
    twins: Mutex<std::collections::HashMap<usize, TwinUse>>,
    /// Depth planes used, since the last draw or dispatch was prepared,
    /// before the pass that gives them their twin's contents
    /// ([`HostList::twin_use`]): the pass is recorded before that draw or
    /// dispatch ([`HostList::planes_now`]).
    plane_late: Mutex<Vec<LatePlane>>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// What its indirect executions ran, for the report of a removed device.
    #[cfg(feature = "diagnostics")]
    indirects: indirects::Shared,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Whether `card_budget` has already been zeroed by at least one recording
    /// of this list: a freshly placed `card_pool` buffer holds recycled VRAM
    /// bytes, so its first renewal zeroes it without copying garbage into `notes`.
    card_budget_initialized: std::sync::atomic::AtomicBool,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// Scratch buffers of the batched clamps (`crate::indirect::batch`), and
    /// how many places of records of this recording are taken in them.
    batch_args: Mutex<(Vec<ID3D12Resource>, u32)>,
    /// Refreshes of host copies that a thread of ours is still finding, and
    /// where among the list's steps they belong ([`aside`]).
    coming: Mutex<Option<(usize, std::sync::Arc<aside::Coming>)>>,
    /// Another number each time something changes that what a draw reads
    /// depends on ([`HostList::changed_something`]); no two lists have the
    /// same.
    epoch: std::sync::atomic::AtomicU64,
    /// The title calls that may record into the list, so far
    /// ([`HostList::title_call`]).
    title_calls: std::sync::atomic::AtomicU64,
    /// The list's last indirect executions as the joining sees them
    /// ([`crate::indirect::merge`]); what is held back of them is the
    /// recorder's ([`rec::Rec::hold`]).
    indirect_run: Mutex<Option<crate::indirect::merge::Run>>,
    /// Per-consumer stage masks packed in 3 × 8-bit lanes (`COMPUTE`,
    /// `DRAWS_NON_PIXEL`, `DRAWS_PIXEL`): stages that executed since the last
    /// wait covering that consumer (initialized to `ALL_WORK` in every lane).
    ran: std::sync::atomic::AtomicU32,
    /// Host occlusion query segments recorded on this list.
    queries: crate::query::OnList,
    /// Per-consumer stage masks (same 3 × 8-bit lane layout) of stages that
    /// may have written since the last memory barrier covering that consumer
    /// (not cleared by execution-only WAR barriers).
    dirty: std::sync::atomic::AtomicU32,
    /// Same layout as `dirty`, but cleared only by non-buffer (`GLOBAL`/`TEXTURE`)
    /// barriers so an intervening `BUFFER`-only barrier never suppresses a later
    /// `TEXTURE`/`GLOBAL` barrier from marking `l2_wb_pending` for non-coherent RBs.
    tex_dirty: std::sync::atomic::AtomicU32,
    /// Whether CB/DB (`RENDER_TARGET` / `DEPTH_STENCIL`) writes may be unflushed
    /// on this list since the last `RB_BEFORE` flush (initialized true at reset
    /// since an earlier list on the queue may have rendered to an attachment).
    rb_dirty: std::sync::atomic::AtomicBool,
    /// Whether this list recorded any copy/resolve/clear/twin/upload since reset.
    had_copies: std::sync::atomic::AtomicBool,
    /// Whether this list recorded a renderable texture copy/resolve/twin copy since reset.
    had_rb_copies: std::sync::atomic::AtomicBool,
    /// Whether this list recorded any graphics draw/clear/resolve since reset.
    had_draws: std::sync::atomic::AtomicBool,
    /// Whether this list bound an index buffer or recorded an indexed draw since reset.
    had_indexed: std::sync::atomic::AtomicBool,
    /// Whether this list recorded any indirect execution since reset.
    had_indirect: std::sync::atomic::AtomicBool,
    /// Whether this list recorded any host HWRT acceleration-structure build or copy since reset.
    had_hwrt_build: std::sync::atomic::AtomicBool,
    /// The title command list type (0 direct, 2 compute).
    title_kind: std::sync::atomic::AtomicU8,
    /// Bitmasks of `VsharpRing` segments (8 segments) referenced by this list's
    /// current recording, and which of those bits still hold an unsubmitted
    /// reference count in the ring (`cleared` once submitted, reset, or dropped).
    uav_ring_segs: std::sync::atomic::AtomicU8,
    uav_ring_unsub: std::sync::atomic::AtomicU8,
    aside_ring_segs: std::sync::atomic::AtomicU8,
    aside_ring_unsub: std::sync::atomic::AtomicU8,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: std::sync::Arc<Mutex<Vec<Note>>>,
}

impl Drop for HostList {
    fn drop(&mut self) {
        self.release_vsharp_rings();
    }
}

/// A list's prelude: an allocator and a closed list.
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

type Aged = (ID3D12CommandAllocator, u64);

/// Seconds after which an allocator or an idle list that only grew is made
/// anew.
pub(crate) const ALLOCATOR_TRIM: u64 = 60;

pub(crate) static ALLOCATOR_TRIMS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Remakes for age left out with [`keep_host_buffers`] on: of lists' allocators,
/// of preludes'. One per allocator and [`ALLOCATOR_TRIM`], as many as the
/// remakes it spared.
pub(crate) static ALLOCATOR_KEPT: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether an allocator made `age_ms` ago is made anew at its reset: past
/// [`ALLOCATOR_TRIM`], unless host command memory is kept (`keep`) and the
/// card's memory is within its budget (`over_budget` false).
fn remake_for_age(age_ms: u64, keep: bool, over_budget: bool) -> bool {
    age_ms >= ALLOCATOR_TRIM * 1000 && (!keep || over_budget)
}

/// Whether the command memory host lists and preludes hold is kept rather
/// than given back and made again: on by default unless
/// `VICTORY_KEEP_HOST_BUFFERS=0`.
///
/// What an allocator holds is the driver's (RADV's) command memory: each
/// command buffer's command blocks (80 KiB, doubled as a recording outgrows
/// them, the largest kept at a reset) and its upload block (16 KiB, doubled
/// likewise), each a buffer of its own in the card's memory. An allocator
/// made anew (every [`ALLOCATOR_TRIM`] seconds for each list, [`allocator_refresh`])
/// frees all of them when the old one is dropped, and the new one's command
/// buffers grow back block by block, each growth freeing the smaller block at
/// the next reset. Every free unmaps the buffer from the card's address space,
/// and the kernel's page-table update for an unmap waits for all work queued in
/// the process's address space; the next submission waits for that update and
/// flushes the card's TLB (kernel trace n29: 120 such buffers made and 150 freed
/// a second in play, on the list threads and at resets on the landing threads;
/// some 380 of 834 graphics jobs in 5 s that flushed the TLB came right after
/// such frees). With this on, allocators are not made anew for age while the
/// card's memory is within 92% of its budget: a list's command memory stays at
/// the largest it recorded, as between two remakes it grows to anyway.
pub(crate) fn keep_host_buffers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_KEEP_HOST_BUFFERS").is_none_or(|v| v != "0");
        tracing::info!(on, "host command memory kept (VICTORY_KEEP_HOST_BUFFERS)");
        on
    })
}

/// Whether the card's memory in use was at or over 92% of its budget at a look
/// at most a tenth of a second ago (no budget known: not over).
pub(crate) fn card_over_budget_lately() -> bool {
    // The tenth of a second of the last look, counted from 1, and its answer
    // in the lowest bit.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = now_ms() / 100 + 1;
    let last = LAST.load(Ordering::Relaxed);
    if last >> 1 == tenth {
        return last & 1 != 0;
    }
    let over = host()
        .and_then(|h| h.video_memory())
        .is_some_and(|[budget, used, ..]| budget != 0 && used >= budget / 100 * 92);
    LAST.store((tenth << 1) | u64::from(over), Ordering::Relaxed);
    over
}

/// Whether shared (NonLocal / GTT) memory usage is at or above the pressure
/// threshold (`80%` normally; `96%` when unified memory is active on constrained
/// GTT budgets `<= 10 GiB` — e.g. 16 GiB RAM hosts where UM's pinned pools
/// permanently occupy ~95% of GTT — while keeping 80% / ~3 GiB headroom on
/// 32+ GiB hosts for HWRT).
pub(crate) fn shared_memory_pressed_for(memory: Option<[u64; 4]>, um_active: bool) -> bool {
    const SMALL_GTT_BUDGET: u64 = 10 << 30;
    memory.is_some_and(|[_, _, shared_budget, shared_used]| {
        let pct: u128 = if um_active && shared_budget <= SMALL_GTT_BUDGET {
            96
        } else {
            80
        };
        shared_budget != 0 && u128::from(shared_used) * 100 >= u128::from(shared_budget) * pct
    })
}

/// Whether shared (NonLocal / GTT) memory usage is at or above its pressure
/// threshold for the current memory mode.
pub(crate) fn shared_memory_pressed_at(memory: Option<[u64; 4]>) -> bool {
    shared_memory_pressed_for(memory, crate::um::active())
}

/// Cached check (100 ms window, matching [`card_over_budget_lately`]) for
/// whether shared (NonLocal / GTT) memory is pressed (>= 80% of budget).
pub(crate) fn shared_memory_pressed() -> bool {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = now_ms() / 100 + 1;
    let last = LAST.load(Ordering::Relaxed);
    if last >> 1 == tenth {
        return last & 1 != 0;
    }
    let pressed = shared_memory_pressed_at(host().and_then(|h| h.video_memory()));
    LAST.store((tenth << 1) | u64::from(pressed), Ordering::Relaxed);
    pressed
}

/// Lock-free 100 ms sliding-window token bucket capping command-allocator
/// remakes to `max_per_window` (20 remakes/sec at `max_per_window = 2`).
/// Prevents the 885-remake / 5 s driver-unmap storm observed when VRAM crosses
/// 92% and hundreds of aged allocators trigger [`allocator_refresh`] together.
fn allocator_remake_allowed(
    state: &std::sync::atomic::AtomicU64,
    now_ms: u64,
    max_per_window: u64,
) -> bool {
    let window = now_ms / 100 + 1;
    loop {
        let cur = state.load(Ordering::Relaxed);
        let cur_window = cur >> 16;
        let count = if cur_window == window { cur & 0xffff } else { 0 };
        if count >= max_per_window {
            return false;
        }
        let next = (window << 16) | (count + 1);
        if state
            .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return true;
        }
    }
}

fn allocator_refresh(slot: &mut Aged, count: &std::sync::atomic::AtomicU64) -> bool {
    let now = now_ms();
    let age = now.saturating_sub(slot.1);
    if age < ALLOCATOR_TRIM * 1000 {
        return false;
    }
    let keep = keep_host_buffers();
    if !remake_for_age(age, keep, keep && card_over_budget_lately()) {
        // Kept: counted once a trim period, as a remake it spares.
        slot.1 = now;
        let preludes = std::ptr::eq(count, &ALLOCATOR_TRIMS[1]);
        ALLOCATOR_KEPT[usize::from(preludes)].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    static REMAKE_WINDOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !allocator_remake_allowed(&REMAKE_WINDOW, now, 2) {
        return false;
    }
    let Some(host) = host() else {
        return false;
    };
    let made: windows::core::Result<ID3D12CommandAllocator> = unsafe {
        host.device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    };
    match made {
        Ok(fresh) => {
            let old = std::mem::replace(slot, (fresh, now));
            retire(old.0);
            count.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(_) => {
            slot.1 = now;
            false
        }
    }
}

/// Command allocators made and let go a second, by why, from the counts
/// since the start: [made with a new host list, with a new prelude, remade
/// for age (lists, preludes); let go with a host list dropped, a prelude let
/// go; remakes for age left out ([`keep_host_buffers`])]. Each allocator made
/// is driver command memory made (a command buffer's 80 KiB command block and
/// 16 KiB upload block, and more as they grow); each one let go frees what it
/// held, an unmap of each block from the card's address space (and remade
/// ones are both).
fn command_memory_rates(
    before: &[u64; COMMAND_COUNTS],
    now: &[u64; COMMAND_COUNTS],
    secs: f64,
) -> [f64; COMMAND_COUNTS] {
    std::array::from_fn(|i| now[i].saturating_sub(before[i]) as f64 / secs.max(1e-3))
}

const COMMAND_COUNTS: usize = 7;

fn command_counts() -> [u64; COMMAND_COUNTS] {
    let l = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
    [
        l(&LISTS[0]),
        l(&LISTS[1]),
        l(&ALLOCATOR_TRIMS[0]),
        l(&ALLOCATOR_TRIMS[1]),
        l(&LISTS_GONE),
        l(&PRELUDE_POOL_STATS[2]),
        l(&ALLOCATOR_KEPT[0]) + l(&ALLOCATOR_KEPT[1]),
    ]
}

/// The line of [`command_memory_rates`], each second.
fn command_memory_line() {
    static LAST: Mutex<Option<(crate::clock::Instant, [u64; COMMAND_COUNTS])>> = Mutex::new(None);
    let now = command_counts();
    let at = crate::clock::Instant::now();
    let before = LAST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace((at, now));
    let Some((then, before)) = before else {
        return;
    };
    let rates = command_memory_rates(&before, &now, at.duration_since(then).as_secs_f64());
    let [lists, pre, aged, aged_pre, gone, pre_gone, kept] = rates;
    let made = lists + pre + aged + aged_pre;
    let let_go = aged + aged_pre + gone + pre_gone;
    tracing::info!(
        "host command allocators a second (each with the driver's command memory, buffers made or freed and \
         mapped or unmapped on the card): made {made:.1} (new host lists {lists:.1}, new preludes {pre:.1}, \
         remade for age {:.1}), let go {let_go:.1} (remade for age {:.1}, host lists dropped {gone:.1}, \
         preludes let go {pre_gone:.1}); remakes for age left out {kept:.1} (VICTORY_KEEP_HOST_BUFFERS {})",
        aged + aged_pre,
        aged + aged_pre,
        if keep_host_buffers() { "on" } else { "off" },
    );
}

#[cfg(test)]
mod keep_tests {
    use super::{ALLOCATOR_TRIM, COMMAND_COUNTS, command_memory_rates, remake_for_age};

    const AGE: u64 = ALLOCATOR_TRIM * 1000;

    #[test]
    fn young_allocators_are_kept_either_way() {
        for keep in [false, true] {
            for over in [false, true] {
                assert!(!remake_for_age(AGE - 1, keep, over));
                assert!(!remake_for_age(0, keep, over));
            }
        }
    }

    #[test]
    fn old_allocators_are_remade_without_the_switch() {
        assert!(remake_for_age(AGE, false, false));
        assert!(remake_for_age(AGE * 10, false, true));
    }

    #[test]
    fn with_the_switch_old_allocators_stay_within_the_budget() {
        assert!(!remake_for_age(AGE, true, false));
        assert!(!remake_for_age(u64::MAX, true, false));
    }

    #[test]
    fn with_the_switch_old_allocators_go_past_the_budget() {
        assert!(remake_for_age(AGE, true, true));
    }

    #[test]
    fn rates_are_differences_a_second() {
        let before = [10, 0, 5, 1, 100, 0, 7];
        let now = [20, 0, 5, 3, 160, 0, 7];
        let r = command_memory_rates(&before, &now, 2.0);
        assert_eq!(r, [5.0, 0.0, 0.0, 1.0, 30.0, 0.0, 0.0]);
        // A count that went down (none should) is no negative rate.
        let r = command_memory_rates(&now, &before, 1.0);
        assert!(r.iter().all(|&v| v >= 0.0));
        assert_eq!(r.len(), COMMAND_COUNTS);
    }
}

const PRELUDE_POOL_IDLE_MS: u64 = 30000;

struct Pooled {
    allocator: Aged,
    list: ID3D12GraphicsCommandList,
    fence: u64,
    sent: u64,
}

// SAFETY: D3D12 command allocators and command lists are free-threaded when
// each pair is accessed exclusively by one thread at a time.
unsafe impl Send for Pooled {}

static PRELUDE_POOL: Mutex<Vec<Pooled>> = Mutex::new(Vec::new());

pub(crate) static PRELUDE_POOL_STATS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

// The removal sentinel is not a completed fence, including for preludes.
fn prelude_completed(host: &Host) -> u64 {
    let completed = unsafe { host.fence.GetCompletedValue() };
    if completed == u64::MAX {
        fail(format_args!("host GPU removed before prelude reuse"));
    }
    completed
}

fn take_prelude(host: &Host) -> Option<Pooled> {
    let completed = prelude_completed(host);
    let taken = {
        let mut pool = PRELUDE_POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.iter()
            .rposition(|p| p.fence <= completed)
            .map(|at| pool.remove(at))
    };
    if let Some(mut pooled) = taken {
        if !allocator_refresh(&mut pooled.allocator, &ALLOCATOR_TRIMS[1])
            && let Err(e) = unsafe { pooled.allocator.0.Reset() }
        {
            fail(format_args!(
                "a pooled prelude's allocator did not reset ({e})"
            ));
        }
        return Some(pooled);
    }
    let (allocator, list) = host.make_prelude()?;
    PRELUDE_POOL_STATS[0].fetch_add(1, Ordering::Relaxed);
    PRELUDE_POOL_STATS[1].fetch_add(1, Ordering::Relaxed);
    Some(Pooled {
        allocator: (allocator, now_ms()),
        list,
        fence: 0,
        sent: 0,
    })
}

/// Checks out `count` prelude allocator/list pairs in one `GetCompletedValue`
/// and one `PRELUDE_POOL` lock; the boolean flags entries reused from the pool
/// whose allocator still needs `Reset()` (which can then run in parallel).
fn take_preludes(host: &Host, count: usize) -> Vec<(Pooled, bool)> {
    if count == 0 {
        return Vec::new();
    }
    let completed = prelude_completed(host);
    let mut out = Vec::with_capacity(count);
    {
        let mut pool = PRELUDE_POOL.lock().unwrap_or_else(|e| e.into_inner());
        let ready = pool.partition_point(|p| p.fence <= completed);
        let take = ready.min(count);
        if take > 0 {
            let start = ready - take;
            out.extend(pool.drain(start..ready).map(|p| (p, true)));
        }
        while out.len() < count {
            let Some(at) = pool.iter().rposition(|p| p.fence <= completed) else {
                break;
            };
            out.push((pool.remove(at), true));
        }
    }
    while out.len() < count {
        let Some((allocator, list)) = host.make_prelude() else {
            fail(format_args!("no host list for a state prelude"));
        };
        PRELUDE_POOL_STATS[0].fetch_add(1, Ordering::Relaxed);
        PRELUDE_POOL_STATS[1].fetch_add(1, Ordering::Relaxed);
        out.push((
            Pooled {
                allocator: (allocator, now_ms()),
                list,
                fence: 0,
                sent: 0,
            },
            false,
        ));
    }
    out
}

/// Pure-CPU plan produced sequentially in submission order by
/// [`HostList::plan_prelude`] so the D3D12 command recording (`allocator.Reset`,
/// `list.Reset`, barriers, copies, `list.Close`) can run in parallel across
/// worker threads.
struct PreludePlan {
    host_list: *const HostList,
    syncs: Vec<(
        std::sync::Arc<crate::resource::HostTexture>,
        std::sync::Arc<crate::resource::Twin>,
        bool,
    )>,
    /// An aliasing barrier for each upload that is a host texture's first
    /// ([`first_upload_barrier`]), recorded before `to_copy`; empty with
    /// `VICTORY_FIRST_UPLOAD_BARRIER=0`.
    aliasing: Vec<D3D12_RESOURCE_BARRIER>,
    to_copy: Vec<D3D12_RESOURCE_BARRIER>,
    barriers: Vec<D3D12_RESOURCE_BARRIER>,
    uploads: Vec<(crate::texture::PreludeUpload, (bool, u32))>,
    joint_before: Option<JointBefore>,
    arena: Vec<crate::memory::card::Job>,
}

struct PreludeJob {
    plan: PreludePlan,
    pooled: Pooled,
    needs_reset: bool,
    out: Option<ID3D12CommandList>,
}

impl PreludeJob {
    fn record(&mut self, host: &Host) {
        if self.needs_reset
            && !allocator_refresh(&mut self.pooled.allocator, &ALLOCATOR_TRIMS[1])
            && let Err(e) = unsafe { self.pooled.allocator.0.Reset() }
        {
            fail(format_args!(
                "a pooled prelude's allocator did not reset ({e})"
            ));
        }
        let allocator = &self.pooled.allocator.0;
        let list = &self.pooled.list;
        let plan = &self.plan;
        // SAFETY: `runs` outlives the synchronous prelude-recording phase and
        // `HostList` is thread-safe; each prelude uses its own allocator/list.
        let host_list = unsafe { &*plan.host_list };
        let recorded = unsafe {
            list.Reset(allocator, None).and_then(|()| {
                if let Some(jb) = plan.joint_before {
                    record_joint(host, list, jb);
                }
                {
                    #[cfg(feature = "diagnostics")]
                    let _port = (!plan.aliasing.is_empty() || !plan.to_copy.is_empty())
                        .then(|| rtstamps::port(|| list, "port: prelude barriers before"))
                        .flatten();
                    if !plan.aliasing.is_empty() {
                        list.ResourceBarrier(&plan.aliasing);
                    }
                    HOST_BARRIERS[2].fetch_add(plan.to_copy.len() as u64, Ordering::Relaxed);
                    if !plan.to_copy.is_empty() {
                        list.ResourceBarrier(&plan.to_copy);
                    }
                }
                for (depth, twin, colour) in &plan.syncs {
                    record_twin_copy(list, &depth.texture, twin, *colour);
                }
                crate::memory::card::record(host_list, list, &plan.arena);
                {
                    #[cfg(feature = "diagnostics")]
                    let _port = (!plan.uploads.is_empty())
                        .then(|| rtstamps::port(|| list, "port: texture uploads"))
                        .flatten();
                    for (upload, (_, levels)) in &plan.uploads {
                        upload.record(list, *levels);
                    }
                }
                if !plan.barriers.is_empty() {
                    #[cfg(feature = "diagnostics")]
                    let _port = rtstamps::port(|| list, "port: prelude barriers after");
                    HOST_BARRIERS[2].fetch_add(plan.barriers.len() as u64, Ordering::Relaxed);
                    list.ResourceBarrier(&plan.barriers);
                }
                #[cfg(feature = "diagnostics")]
                rtstamps::close(list);
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a host state prelude did not record ({e})"));
        }
        self.out = list.cast().ok();
    }
}

/// The list of a submission's hardware RT compactions
/// ([`crate::hwrt::interlude`]), a pooled prelude list (in `pooled`), if
/// any was recorded. Under the submission lock, before its lists' steps.
fn hwrt_interlude(pooled: &mut Vec<Pooled>) -> Option<ID3D12CommandList> {
    if !crate::hwrt::interlude_due() {
        return None;
    }
    let Some(taken) = host().and_then(take_prelude) else {
        fail(format_args!("no host list for the hardware RT compactions"));
    };
    // SAFETY: a pooled list not executing (its fence has passed).
    if let Err(e) = unsafe { taken.list.Reset(&taken.allocator.0, None) } {
        fail(format_args!("the hardware RT compactions' list did not reset ({e})"));
    }
    let recorded = crate::hwrt::interlude(&taken.list);
    // SAFETY: the list was reset above.
    if let Err(e) = unsafe { taken.list.Close() } {
        fail(format_args!("the hardware RT compactions' list did not record ({e})"));
    }
    let out = (recorded > 0).then(|| taken.list.cast().ok()).flatten();
    pooled.push(taken);
    out
}
fn preludes_sent(sent: Vec<Pooled>, fence: u64, completed: u64) {
    if sent.is_empty() {
        return;
    }
    let now = now_ms();
    let age_trim = !keep_host_buffers() || card_over_budget_lately();
    let gone: Vec<Pooled> = {
        let mut pool = PRELUDE_POOL.lock().unwrap_or_else(|e| e.into_inner());
        let idle = PRELUDE_POOL_IDLE_MS;
        let n = if age_trim {
            pool.iter()
                .take_while(|p| p.fence <= completed && now.saturating_sub(p.sent) > idle)
                .count()
        } else {
            0
        };
        let gone = pool.drain(..n).collect();
        pool.extend(sent.into_iter().map(|p| Pooled {
            fence,
            sent: now,
            ..p
        }));
        gone
    };
    PRELUDE_POOL_STATS[0].fetch_sub(gone.len() as u64, Ordering::Relaxed);
    PRELUDE_POOL_STATS[2].fetch_add(gone.len() as u64, Ordering::Relaxed);
    drop(gone);
}

/// The parts of a joined submission ([`JOINS`]) go to the queue in one
/// `ExecuteCommandLists`, with a [`joint`] between two parts. On this stack
/// every call ends in a full drain and a kernel job of its own: vkd3d-proton
/// chains calls with a semaphore, RADV gives a submission that waits a
/// preamble that drains the card and empties its caches, and the kernel adds
/// a wait for the job before (`RESEARCH-FRAME-RATE-HOST.md (in the history, commit 71955de)`, section
/// 2). A joint is one drain only. On unless `VICTORY_ONE_EXECUTE=0`.
fn one_execute() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ONE_EXECUTE").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line: `ExecuteCommandLists` calls of the host,
/// and joints sent in place of calls ([`one_execute`]).
static EXECUTES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame-rate line, barriers of the host's own: full waits
/// (`place::wait_for_all`, joints among them), transitions of the buffers
/// alias copies go through (`crate::texture::alias`), transitions in
/// preludes.
pub(crate) static HOST_BARRIERS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// A closed list of ours that waits for everything recorded before it and
/// makes it seen by everything after: what a call of its own gave a part
/// (a part goes along only when its waits are met by what is before it,
/// `queue::behind`), and the barrier placed copies use. It is recorded for
/// each use and goes back to the pool with `pooled` once the submission has
/// run. A joint moves no texture's state, and vkd3d runs the first-use
/// transitions of all lists of a call before the first one: a texture first
/// used in a later part is then moved before the earlier parts run, which is
/// safe because no host memory is given to another resource while a frame
/// may still use it (`crate::pool`).
/// Since the last frame line: joints emitted as pure compute-only barriers
/// (`waits::after(COMPUTE)`, no `COPY_DEST`/`RESOLVE_DEST` EOP CB/DB flush).
static JOINTS_COMPUTE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Since the last frame line: same-queue joined part boundaries with no
/// folded wait/value where the redundant `joint()` full drain was omitted.
static JOINTS_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn note_same_queue_joint_skipped() {
    JOINTS_SKIPPED.fetch_add(1, Ordering::Relaxed);
}

/// `VICTORY_FIRST_UPLOAD_BARRIER` (on unless `0`): the first upload into a
/// host texture is recorded behind an aliasing barrier that names it
/// (planned in `HostList::plan_prelude`, recorded by `PreludeJob::record`
/// after the joint and before the transitions to the copy states), as
/// before 0627ba69. `0`: no such barrier, upstream's behaviour since that
/// commit, which had no switch.
///
/// Why it is on: a texture cut from a pool block may lie where another did,
/// and the barrier is what tells the host that the card's work on the old
/// one is done with before the new one is written. Without it the only
/// guard is the time a pool piece rests before it is given out again
/// (`crate::pool`, 5 s): an argument about the clock, not about the card.
/// What it costs is what upstream took it out for: vkd3d-proton drains for
/// an aliasing barrier, on every submission that uploads a new texture.
/// (The uploads ahead, `crate::texture::ahead`, record none.)
fn first_upload_barrier() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_FIRST_UPLOAD_BARRIER").is_none_or(|v| v != "0");
        if !on {
            tracing::info!(
                "first uploads into host textures go without an aliasing barrier (VICTORY_FIRST_UPLOAD_BARRIER=0)"
            );
        }
        on
    })
}

/// Summary of work before and after a joined submission boundary.
#[derive(Clone, Copy)]
struct JointBefore {
    before_draws: bool,
    before_rb_copies: bool,
    before_buf_copies: bool,
    before_hwrt_build: bool,
    after_draws: bool,
    after_copies: bool,
    after_indexed: bool,
    after_hwrt_build: bool,
}

impl JointBefore {
    #[cfg(test)]
    const ALL: Self = Self {
        before_draws: true,
        before_rb_copies: true,
        before_buf_copies: true,
        before_hwrt_build: true,
        after_draws: true,
        after_copies: true,
        after_indexed: true,
        after_hwrt_build: true,
    };

    fn between(before: &[&HostList], after: &[&HostList]) -> Self {
        if before.is_empty() {
            return Self {
                before_draws: true,
                before_rb_copies: true,
                before_buf_copies: true,
                before_hwrt_build: true,
                after_draws: true,
                after_copies: true,
                after_indexed: true,
                after_hwrt_build: true,
            };
        }
        let before_draws = before.iter().any(|l| l.had_draws());
        let before_rb_copies = before.iter().any(|l| l.had_rb_copies());
        let before_buf_copies = !before_rb_copies && before.iter().any(|l| l.had_copies());
        let before_hwrt_build = before.iter().any(|l| l.had_hwrt_build());
        let after_draws = after.iter().any(|l| l.had_draws() || l.has_twins());
        let after_copies = after.iter().any(|l| l.had_copies() || l.has_prelude_copies());
        // Indirect argument buffers are read by our compute clamp shaders
        // (covered by `COMPUTE_SHADING` / `SHADER_RESOURCE`, followed by
        // `waits::CLAMPED` `PFP_SYNC_ME`), and mesh shaders do not read IA
        // index buffers; joints only need `INDEX_INPUT` PFP sync when a
        // subsequent list actually binds/reads an index buffer.
        let after_indexed = after.iter().any(|l| l.had_indexed());
        let after_hwrt_build = after.iter().any(|l| l.had_hwrt_build());
        Self {
            before_draws,
            before_rb_copies,
            before_buf_copies,
            before_hwrt_build,
            after_draws,
            after_copies,
            after_indexed,
            after_hwrt_build,
        }
    }
}

/// Wine's D3D12 backend supports RADV-specific barrier optimizations.
pub(crate) fn is_wine() -> bool {
    static WINE: OnceLock<bool> = OnceLock::new();
    *WINE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: look up an export in the already-loaded ntdll.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null()
                && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    })
}

/// Whether the host runtime accepts `RENDER_TARGET` / `DEPTH_STENCIL_*`
/// access flags inside a `D3D12_GLOBAL_BARRIER` (vkd3d-proton/RADV: yes,
/// keeping narrow CB/DB flush scoping; native Windows `D3D12Core.dll`: no,
/// rejects with `E_INVALIDARG`, requiring `D3D12_BARRIER_ACCESS_COMMON`).
fn global_rt_ds_access_supported(host: &Host) -> bool {
    // Native D3D12 rejects this access combination. Do not record an
    // invalid probe that also leaves errors in the debug message queue.
    if !is_wine() {
        return false;
    }
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let probe = (|| -> windows::core::Result<()> {
            // SAFETY: one-shot probe on an isolated direct list, never executed.
            unsafe {
                let allocator: ID3D12CommandAllocator = host
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None,
                )?;
                let list7: ID3D12GraphicsCommandList7 = list.cast()?;
                let barrier = D3D12_GLOBAL_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC_DRAW,
                    SyncAfter: D3D12_BARRIER_SYNC_RENDER_TARGET | D3D12_BARRIER_SYNC_DEPTH_STENCIL,
                    AccessBefore: D3D12_BARRIER_ACCESS_RENDER_TARGET
                        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
                    AccessAfter: D3D12_BARRIER_ACCESS_RENDER_TARGET
                        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ
                        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
                };
                crate::waits::record(&list7, &barrier);
                list.Close()
            }
        })();
        probe.is_ok()
    })
}

fn record_joint(host: &Host, list: &ID3D12GraphicsCommandList, jb: JointBefore) {
    #[cfg(feature = "diagnostics")]
    let _port = rtstamps::port(|| list, "port: joint");
    let precise = crate::waits::precise()
        .then(|| list.cast::<ID3D12GraphicsCommandList7>().ok())
        .flatten();
    if let Some(precise) = precise {
        if !jb.before_draws && !jb.before_rb_copies {
            JOINTS_COMPUTE.fetch_add(1, Ordering::Relaxed);
        } else {
            HOST_BARRIERS[0].fetch_add(1, Ordering::Relaxed);
        }
        let rt_ds_global = global_rt_ds_access_supported(host);
        let mut sync_before = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0;
        let mut access_before = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0;
        if crate::hwrt::rt_active() && jb.before_hwrt_build {
            sync_before |= D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0
                | D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE.0;
            access_before |= D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0;
        }
        if jb.before_draws {
            sync_before |= D3D12_BARRIER_SYNC_DRAW.0;
            if rt_ds_global {
                access_before |= D3D12_BARRIER_ACCESS_RENDER_TARGET.0
                    | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0;
            }
        }
        if jb.before_rb_copies {
            sync_before |= D3D12_BARRIER_SYNC_COPY.0
                | D3D12_BARRIER_SYNC_RESOLVE.0
                | D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0;
            access_before |=
                D3D12_BARRIER_ACCESS_COPY_DEST.0 | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0;
        }
        let mut sync_after = if jb.after_draws {
            D3D12_BARRIER_SYNC_ALL_SHADING.0
        } else {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
        };
        let mut access_after = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
            | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0
            | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0;
        if crate::hwrt::rt_active() {
            if jb.after_hwrt_build {
                sync_after |= D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0
                    | D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE.0;
                access_after |= D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0
                    | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0;
            } else if jb.before_hwrt_build {
                // Subsequent lifted RayQuery dispatches read freshly built
                // BLAS/TLAS structures via COMPUTE/ALL_SHADING without
                // triggering BUILD_RTAS's front-end `PFP_SYNC_ME` stall.
                access_after |= D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0;
            }
        }
        if jb.after_draws {
            access_after |= D3D12_BARRIER_ACCESS_VERTEX_BUFFER.0;
            // Only flush/invalidate CB/DB on dst when `before` actually wrote
            // via CB/DB or renderable copies; UAV->RT/DS transitions in `after`'s
            // prelude and `radv_CmdBeginRendering` handle STORAGE attachments
            // without forcing bogus CB/DB drains on compute-only joints.
            if jb.before_draws || jb.before_rb_copies {
                sync_after |= D3D12_BARRIER_SYNC_RENDER_TARGET.0
                    | D3D12_BARRIER_SYNC_DEPTH_STENCIL.0;
                if rt_ds_global {
                    access_after |= D3D12_BARRIER_ACCESS_RENDER_TARGET.0
                        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0
                        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0;
                }
            }
        }
        if jb.after_copies {
            sync_after |= D3D12_BARRIER_SYNC_COPY.0
                | D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0;
            access_after |=
                D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_COPY_DEST.0;
            if jb.after_draws {
                sync_after |= D3D12_BARRIER_SYNC_RESOLVE.0;
                access_after |= D3D12_BARRIER_ACCESS_RESOLVE_SOURCE.0
                    | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0;
            }
        }
        if jb.after_indexed {
            sync_after |= D3D12_BARRIER_SYNC_INDEX_INPUT.0;
            access_after |= D3D12_BARRIER_ACCESS_INDEX_BUFFER.0;
        }
        if !rt_ds_global {
            // Native D3D12 rejects RT/DS access flags in a global barrier and
            // requires SYNC_ALL with ACCESS_COMMON to cover RT/DS scopes.
            if jb.before_draws {
                sync_before = D3D12_BARRIER_SYNC_ALL.0;
                access_before = D3D12_BARRIER_ACCESS_COMMON.0;
            }
            if jb.after_draws && (jb.before_draws || jb.before_rb_copies) {
                sync_after = D3D12_BARRIER_SYNC_ALL.0;
                access_after = D3D12_BARRIER_ACCESS_COMMON.0;
            }
        }
        // When `before` only ran buffer/non-renderable copies (no draws or
        // renderable copies), emit the `COPY_DEST` flush as a `BUFFER` barrier
        // alongside the `COMPUTE` global barrier so RADV skips bogus CB/DB/INV_L2.
        if jb.before_buf_copies && !jb.before_draws && !jb.before_rb_copies {
            if let Some(sentinel) = crate::waits::buffer_sentinel() {
                let global = D3D12_GLOBAL_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC(sync_before),
                    SyncAfter: D3D12_BARRIER_SYNC(sync_after),
                    AccessBefore: D3D12_BARRIER_ACCESS(access_before),
                    AccessAfter: D3D12_BARRIER_ACCESS(access_after),
                };
                // SAFETY: `sentinel` outlives `list.Barrier` and `ManuallyDrop` never drops.
                let buf = D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC(
                        D3D12_BARRIER_SYNC_COPY.0
                            | D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0,
                    ),
                    SyncAfter: D3D12_BARRIER_SYNC(sync_after),
                    AccessBefore: D3D12_BARRIER_ACCESS(
                        D3D12_BARRIER_ACCESS_COPY_DEST.0
                            | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0,
                    ),
                    AccessAfter: D3D12_BARRIER_ACCESS(access_after),
                    pResource: std::mem::ManuallyDrop::new(Some(unsafe {
                        std::ptr::read(sentinel)
                    })),
                    Offset: 0,
                    Size: u64::MAX,
                };
                unsafe {
                    precise.Barrier(&[
                        D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_GLOBAL,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pGlobalBarriers: &global,
                            },
                        },
                        D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pBufferBarriers: &buf,
                            },
                        },
                    ]);
                }
                return;
            }
            sync_before |= D3D12_BARRIER_SYNC_COPY.0
                | D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0;
            access_before |= D3D12_BARRIER_ACCESS_COPY_DEST.0;
        }
        let barrier = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(sync_before),
            SyncAfter: D3D12_BARRIER_SYNC(sync_after),
            AccessBefore: D3D12_BARRIER_ACCESS(access_before),
            AccessAfter: D3D12_BARRIER_ACCESS(access_after),
        };
        // SAFETY: open command list; explicit GPU-only enhanced global barrier.
        unsafe { crate::waits::record(&precise, &barrier) };
        return;
    }
    unsafe { place::wait_for_all(host, list) };
}

fn joint(host: &Host, pooled: &mut Vec<Pooled>, before: JointBefore) -> Option<ID3D12CommandList> {
    let taken = take_prelude(host)?;
    // SAFETY: a pooled list whose last submission has finished
    // (`take_prelude`), reset on its own allocator.
    let recorded = unsafe {
        taken.list.Reset(&taken.allocator.0, None).and_then(|()| {
            record_joint(host, &taken.list, before);
            #[cfg(feature = "diagnostics")]
            rtstamps::close(&taken.list);
            taken.list.Close()
        })
    };
    let out = recorded.ok().and_then(|()| taken.list.cast().ok());
    pooled.push(taken);
    out
}

/// `lists` with `joints[i]` before `lists[cuts[i]]`; `cuts` ascending, each
/// inside the lists.
fn joined<T>(lists: Vec<T>, cuts: &[usize], joints: Vec<T>) -> Vec<T> {
    debug_assert_eq!(cuts.len(), joints.len());
    debug_assert!(cuts.windows(2).all(|w| w[0] < w[1]));
    debug_assert!(cuts.iter().all(|&c| 0 < c && c < lists.len()));
    let mut out = Vec::with_capacity(lists.len() + joints.len());
    let mut joints = joints.into_iter();
    let mut cuts = cuts.iter().peekable();
    for (i, list) in lists.into_iter().enumerate() {
        if cuts.next_if(|&&c| c == i).is_some()
            && let Some(joint) = joints.next()
        {
            out.push(joint);
        }
        out.push(list);
    }
    out
}

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
type Note = (String, Option<(u64, u64)>);

type States =
    std::collections::HashMap<usize, (u32, u32, std::sync::Arc<crate::resource::HostTexture>)>;

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    depth: std::sync::Arc<crate::resource::HostTexture>,
    twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    late: bool,
}

// No array, mip, stencil plane, MSAA, read-only DSV or uncertain view.
fn full_depth_view(d: &D3D12_RESOURCE_DESC, v: &D3D12_DEPTH_STENCIL_VIEW_DESC) -> bool {
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && d.Width != 0 && d.Height != 0
        && d.DepthOrArraySize == 1 && d.MipLevels == 1 && d.SampleDesc.Count == 1
        && v.ViewDimension == D3D12_DSV_DIMENSION_TEXTURE2D
        && v.Flags == D3D12_DSV_FLAG_NONE
        && matches!((d.Format.0, v.Format.0), (53, 55) | (39, 40) | (55, 55) | (40, 40))
        // SAFETY: the exact discriminant was checked above.
        && unsafe { v.Anonymous.Texture2D.MipSlice } == 0
}

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
const PLANE_STEPS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<uint> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
const PLANE_FLOATS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<float> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Views of twins the pass reads, in a heap of ours used as a ring.
/// shortcut: a view must last until its list has run; with one or two
/// passes a frame the ring is far from coming round.
const PLANE_VIEWS: u32 = 256;

/// What the pass draws with: the heap of its views of twins, and per kind
/// of twin (16-bit steps or floats) and depth format the root signature
/// and pipeline, made when first needed (`None`: the host refused).
struct PlanePass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

fn plane_pass() -> Option<&'static PlanePass> {
    static PASS: OnceLock<Option<PlanePass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain heap creation and queries.
        unsafe {
            let views: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: PLANE_VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            Some(PlanePass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: host.device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                made: Mutex::default(),
            })
        }
    })
    .as_ref()
}

/// Compiles function `entry` of `source` for `target` with the system's
/// compiler, as the indirect-argument clamp is (`crate::indirect`).
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("victory"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                )
            };
            tracing::warn!("a shader of ours: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "no pipeline to draw a depth plane from its twin: such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let vs = compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: the root signature is inside the pixel shader; the
        // description points at live data and never releases its pointer.
        unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &ps[..])?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Records into `list` the pass that draws `plane`, the twin of the depth
/// plane of `depth`, into that plane: `depth` in the depth-write state,
/// `plane` readable by pixel shaders. The pass sets the list's descriptor
/// heap, graphics root signature, pipeline, depth target, viewport,
/// scissor and topology and puts none of them back: it is for a list that
/// records nothing of the title's after it.
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
) {
    #[cfg(feature = "diagnostics")]
    let _port = rtstamps::port(|| list, "port: twin to depth plane draw");
    let (Some(host), Some(pass)) = (host(), plane_pass()) else {
        return;
    };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = pass.pipeline(steps, format) else {
        return;
    };
    for slice in 0..u32::from(of.DepthOrArraySize) {
        for mip in 0..u32::from(of.MipLevels) {
            let slot = pass.next.fetch_add(1, Ordering::Relaxed) % PLANE_VIEWS;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(if steps { 57 } else { 41 }),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: mip,
                        MipLevels: 1,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: pass.cpu + (slot * pass.step) as usize,
            };
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            };
            // SAFETY: an open list; a slot of our heap; live resources and
            // objects (the pass's own live as long as the process).
            unsafe {
                host.device
                    .CreateShaderResourceView(plane, Some(&view), cpu);
                list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
                list.SetGraphicsRootSignature(&root);
                list.SetPipelineState(&pipeline);
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                );
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records into `list` the copy of a depth texture into its colour twin
/// (`colour`) or of the twin into the depth texture, both already in their
/// copy states: whole textures of one size in one format family, which the
/// host copies as they are; or, for the twin of a stencil plane, that plane
/// alone, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    twin: &crate::resource::Twin,
    colour: bool,
) {
    #[cfg(feature = "diagnostics")]
    let _port = rtstamps::port(
        || list,
        if colour {
            "port: copy depth to twin"
        } else {
            "port: copy twin to depth"
        },
    );
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test, run 29), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures.
        unsafe { list.CopyResource(to, from) };
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let Some(host) = host() else { return };
    // SAFETY: a live texture.
    let of = unsafe { depth.GetDesc() };
    let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
    let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
    // SAFETY: a plain query writing `planes` footprints.
    unsafe {
        host.device.GetCopyableFootprints(
            &of,
            planes,
            planes,
            0,
            Some(rows.as_mut_ptr()),
            None,
            None,
            None,
        );
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        list.ResourceBarrier(&[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        list.ResourceBarrier(&[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        list.ResourceBarrier(&[transition(through, source, common)]);
    }
}

/// Whether device-removed data is on (`VICTORY_D3D12_DRED`, diagnostics
/// builds).
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && crate::switch::on("VICTORY_D3D12_DRED")
            && !dred_faults()
            && !dred_light()
    })
}

/// Breadcrumbs and the faulting address, but no markers and no texts
/// (`VICTORY_D3D12_DRED=light`): which list a removed device stopped in, at
/// which of its commands, and the pipelines the list binds; formatting a text
/// for every command is what makes the whole of it slow.
pub(crate) fn dred_light() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "light")
    })
}

/// Any of the three.
pub(crate) fn dred_any() -> bool {
    dred_on() || dred_light() || dred_faults()
}

/// Whether only the faulting address of a removed device is kept
/// (`VICTORY_D3D12_DRED=faults`): no breadcrumbs, no markers and no texts, so
/// it costs next to nothing and can stay on while the title is played.
pub(crate) fn dred_faults() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics")
            && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "faults")
    })
}

/// The lists alive while device-removed data is on, by the number their name
/// ends in, with their marker texts and the pipelines they bind: a report made
/// on another thread than the one that submits has no lists of its own.
#[cfg(feature = "diagnostics")]
#[allow(clippy::type_complexity)]
static LIST_NOTES: Mutex<
    std::collections::BTreeMap<
        u32,
        (
            std::sync::Weak<Mutex<Vec<Note>>>,
            std::sync::Weak<Mutex<std::collections::BTreeSet<String>>>,
            std::sync::Weak<Mutex<indirects::Indirects>>,
        ),
    >,
> = Mutex::new(std::collections::BTreeMap::new());

/// The number in the name of a list of ours ("victory host list 7", which the
/// debug layer ends with a note of its own in brackets).
#[cfg(feature = "diagnostics")]
fn list_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("victory host list ")?;
    let digits = rest.split(' ').next()?;
    (rest.len() == digits.len() || rest[digits.len()..].starts_with(" ("))
        .then(|| digits.parse().ok())
        .flatten()
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records that ran empty for want of their list's budget, and the
/// largest cost of one (told from 2^22 on), likewise.
static BUDGET_NOTES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records since the last frame line: mesh records of x groups
/// with y or z at 0 (run as (x, 1, 1), as no group with
/// `VICTORY_MESH_ONE_DIM=0`), and dispatch records of no group. The clamp of one
/// execution counts each record it bounds (a window clamped ahead of its
/// executions once, its unfilled slots too); a batch counts a record once
/// for each execution that reads it.
static CLAMP_NOTES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Reads the clamp notes a list's last run wrote into its mapped budget
/// words at `at`, accumulates them into the frame counters, and zeroes the
/// words for the next run.
fn take_notes(at: usize) -> Box<dyn Fn() + Send> {
    // SAFETY: the list's own mapped words, read at submission before the list
    // runs again.
    Box::new(move || unsafe {
        let words = at as *mut u32;
        let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
        MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
        MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
        let (refused, biggest) = (words.add(3).read_volatile(), words.add(4).read_volatile());
        BUDGET_NOTES[0].fetch_add(u64::from(refused), Ordering::Relaxed);
        BUDGET_NOTES[1].fetch_max(u64::from(biggest), Ordering::Relaxed);
        for (k, note) in CLAMP_NOTES.iter().enumerate() {
            note.fetch_add(
                u64::from(words.add(5 + k).read_volatile()),
                Ordering::Relaxed,
            );
        }
        for k in 0..7 {
            words.add(k).write_volatile(0);
        }
    })
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Host lists dropped since the start (with their allocators, and the
/// driver's command memory those hold).
static LISTS_GONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        LISTS_GONE.fetch_add(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.chunks));
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk: most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of scratch chunks kept for the next list ([`SPARE`]).
/// Upload chunks land in HVV VRAM on ReBAR GPUs, so cap spares at 128 MiB
/// instead of 1 GiB.
const SPARE_KEPT: u64 = 128 << 20;

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
    low: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare {
            kept: Vec::new(),
            bytes: 0,
            low: 0,
        }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        self.low = self.low.min(self.bytes);
        Some(self.kept.remove(at).0)
    }

    fn trim(&mut self) -> Vec<(T, u64)> {
        let mut out = Vec::new();
        let mut left = self.low;
        while let Some(at) = self.kept.iter().position(|(_, s)| *s <= left) {
            let (thing, size) = self.kept.remove(at);
            left -= size;
            self.bytes -= size;
            out.push((thing, size));
        }
        self.low = self.bytes;
        out
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Scratch chunks no list holds.
static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size) {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        return Some(chunk);
    }
    let (buffer, data) = host.upload_buffer(size)?;
    name(&buffer, || "list scratch".into());
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    Some(Chunk {
        buffer,
        data: data as usize,
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_KEPT`].
fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            let back = {
                let limit = SPARE_KEPT;
                spare.give(chunk, size, limit)
            };
            match back {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000
            && LAST
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            for (chunk, size) in spare.trim() {
                ALIVE[3].fetch_sub(1, Ordering::Relaxed);
                ALIVE[4].fetch_sub(size, Ordering::Relaxed);
                ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                SPARE_TRIMMED.fetch_add(size, Ordering::Relaxed);
                freed.push(chunk);
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

pub(crate) static SPARE_TRIMMED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The lists of ours that bring copies in the card's memory up to date, those
/// not in use: a plan takes one and gives it back when its submission has
/// run (`Host::card_done`), so that submissions sent ahead ([`Flight`]) each
/// have their own.
static CARD_LISTS: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());

/// What a submission does for copies in the card's memory.
struct CardPlan {
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The list of ours the plan recorded, given back by `Host::card_done`.
    list: Prelude,
    /// With [`send`]: the memory its sends come from.
    sends: Option<send::Memory>,
}

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory
    /// (destination, source, bytes).
    Fill(usize, usize, usize),
    /// Brings a range (address, bytes) of a copy of title memory up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Batched submission-time `memory::land` addresses for BVH builder dispatches,
    /// coalesced so `MEMORY.lock()` is taken once per consecutive group.
    BvhLand(Vec<u64>),
    /// Brings a texture's staging buffer up to date and uploads it on the
    /// list's prelude when changed: once per submission, whichever lists
    /// sample it, until a `Copy` or `Run` intervenes.
    Texture(crate::texture::PreludeUpload),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<ID3D12Resource>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// The pipelines [`HostList::bind_pipeline`] kept, by address.
    bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Title memory in place the list's commands read, by address: alive
    /// until the list is reset.
    placed: std::collections::HashMap<
        usize,
        std::sync::Arc<crate::shadow::Shadow>,
        std::hash::BuildHasherDefault<AddressHash>,
    >,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: std::collections::HashSet<
        (usize, usize, usize),
        std::hash::BuildHasherDefault<AddressHash>,
    >,
    /// The prefix of the append-only by-address copies already refreshed
    /// with their directory since the last write to title memory.
    address_copies: Option<usize>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    gpu_written: std::collections::HashSet<
        (usize, usize, usize),
        std::hash::BuildHasherDefault<AddressHash>,
    >,
    placed_writes: Vec<(usize, usize)>,
    /// Loose in-place BVH builder writes: passed to `um::residency::card_writes`
    /// before submit for replica coherence without entering `PLACED_WRITES`.
    bvh_writes: Vec<(usize, usize)>,
    /// Per-list cache of `(write_len, heat_len)` by BVH root address so the
    /// 8-byte BVH header is read at most once per unique address per list.
    bvh_lens: std::collections::HashMap<
        u64,
        (usize, usize),
        std::hash::BuildHasherDefault<AddressHash>,
    >,
    page_writes: write_pages::Recording,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    filled:
        std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Textures whose contents the list brings up to date.
    textures: std::collections::HashSet<usize>,
    texture_aliases: std::collections::HashMap<usize, usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(ID3D12Resource, usize, crate::resource::ReadBackLayout)>,
    after_gpu: Vec<Box<dyn Fn() + Send>>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    texture_backs: Vec<crate::texback::Back>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// The host copies this list's copies and resolves write, each with the
    /// subresources as [`crate::texture::GpuWritten::record`] gave them:
    /// told to the host copy once more when the list is submitted
    /// (`HostList::note_gpu_written`).
    copied_into: Vec<(std::sync::Arc<crate::resource::HostTexture>, u64)>,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    indirect_readable: usize,
    /// What of ours the list's commands use and that may be used again only
    /// once the list has run its last time: let go when it is reset
    /// ([`HostList::hold`]; the scratch memory of `crate::hwrt`'s builds).
    held: Vec<Box<dyn Send>>,
}

impl Deferred {
    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(buffer);
    }

    /// Holds title memory in place until the list is reset.
    fn hold_placed(&mut self, shadow: std::sync::Arc<crate::shadow::Shadow>) {
        self.placed
            .entry(std::sync::Arc::as_ptr(&shadow) as usize)
            .or_insert(shadow);
    }

    fn refresh(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
        if !self.refreshed.insert(key) {
            return;
        }
        if shadow.in_place() {
            crate::um::lazy::want(address, len, crate::um::lazy::Who::Buffer);
            crate::um::heat_from(address, len, crate::um::Reader::Buffer);
            self.hold_placed(shadow.clone());
            return;
        }
        self.copies.push(Step::Refresh(shadow.clone(), address, len));
    }

    /// The steps recorded last write title memory: what was brought up to
    /// date before them is not any more.
    fn title_written(&mut self) {
        self.refreshed.clear();
        self.address_copies = None;
        self.gpu_written.clear();
        self.filled.clear();
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    }
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`relay_worker`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues stand at.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`relay_worker`]): who waits for that looks
/// again.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// Since the last frame-rate line, of the thread that lands flights
/// ([`relay_worker`]): landings, flights landed, then microseconds: it waited for
/// the card with nothing to land, landing in all, and of that the flights'
/// read-backs, what the title is told, the rest.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Adds the microseconds since `from` to [`RELAY_STATS`]' place `which`; now.
fn relay_spent(which: usize, from: crate::clock::Instant) -> crate::clock::Instant {
    let now = crate::clock::Instant::now();
    RELAY_STATS[which].fetch_add((now - from).as_micros() as u64, Ordering::Relaxed);
    now
}

/// Of the line's things in order (a flight: the value signalled on the
/// host's fence behind it; a write or a signal behind a flight: `None`):
/// how many, from the front, can be landed when the card has reached
/// `completed`: everything ahead of the first flight it has not run. A
/// later flight never lands before an earlier one, and what follows a
/// flight (its bottom-of-pipe writes, signals) never before the flight.
fn landable(line: &[Option<u64>], completed: u64) -> usize {
    if completed == u64::MAX {
        return 0;
    }
    line.iter()
        .position(|f| f.is_some_and(|f| f > completed))
        .unwrap_or(line.len())
}

#[cfg(test)]
mod relay_tests {
    use super::landable;

    /// Two flights and what follows each: nothing of the second lands
    /// before the card has run it, and nothing behind a flight lands
    /// before the flight.
    #[test]
    fn flights_land_in_the_order_they_were_sent() {
        // Flight (fence 5), its write, a signal, flight (fence 6), its write.
        let line = [Some(5), None, None, Some(6), None];
        assert_eq!(landable(&line, 4), 0);
        assert_eq!(landable(&line, 5), 3);
        assert_eq!(landable(&line, 6), 5);
        assert_eq!(landable(&line, u64::MAX), 0);
        assert_eq!(landable(&[None, None], u64::MAX), 0);
        // Signals with no flight ahead land at once; behind one they wait.
        assert_eq!(landable(&[None, None], 0), 2);
        assert_eq!(landable(&[None, Some(9), None], 8), 1);
        assert_eq!(landable(&[], 3), 0);
        // After the first three landed, the rest when its turn comes.
        assert_eq!(landable(&line[3..], 5), 0);
        assert_eq!(landable(&line[3..], 6), 2);
    }
}

/// The most host lists in the air before the flights are settled: their dynamic
/// descriptor slots, upload memory and scratch chunks are held until then, and
/// a frame's lists held all at once ran the slots out before (run 45).
/// Default 512 (~2.5 frames at ~205 lists/frame) avoids mid-frame `WHY_MOST`
/// phase-beat stalls against `Present` cadence (256 caused 1.4-1.5 mid-frame
/// waits/frame and a 1.55x tall/short frame-time sawtooth).
/// `VICTORY_LATE_MOST=<n>` (64 to 1024) overrides it.
fn late_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_LATE_MOST")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| (64..=1024).contains(n))
            .unwrap_or(512)
    })
}

struct PlacedFlight {
    number: u64,
    ranges: Vec<(usize, usize)>,
    sections: crate::inplace::WrittenSections,
    broad: Option<(Vec<(usize, usize)>, crate::inplace::WrittenSections)>,
    pages: Vec<write_pages::Flight>,
}

static PLACED_WRITES: Mutex<std::collections::VecDeque<std::sync::Arc<PlacedFlight>>> =
    Mutex::new(std::collections::VecDeque::new());

pub(crate) static PLACED_WRITTEN: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn placed_sent(number: u64, runs: &[&HostList]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut pages = Vec::new();
    for list in runs {
        let deferred = list.deferred();
        ranges.extend_from_slice(&deferred.placed_writes);
        deferred.page_writes.capture(&mut pages);
    }
    let broad = if pages.is_empty() {
        None
    } else {
        join_ranges(&mut ranges, []);
        let broad = (
            ranges.clone(),
            crate::inplace::WrittenSections::capture(&ranges),
        );
        ranges.extend(pages.iter().map(|f| f.range()));
        Some(broad)
    };
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        if next.0 > last.1 {
            return false;
        }
        last.1 = last.1.max(next.1);
        true
    });
    let flight = PlacedFlight {
        number,
        sections: crate::inplace::WrittenSections::capture(&ranges),
        ranges: ranges.clone(),
        broad,
        pages,
    };
    PLACED_WRITES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(std::sync::Arc::new(flight));
    ranges
}

fn bvh_writes_of(runs: &[&HostList]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for list in runs {
        let deferred = list.deferred();
        if !deferred.bvh_writes.is_empty() {
            ranges.extend_from_slice(&deferred.bvh_writes);
        }
    }
    if !ranges.is_empty() {
        join_ranges(&mut ranges, []);
    }
    ranges
}

/// What the flights in the air may write of title memory, as it stands
/// now ([`Line::written`], the writes in place of [`PLACED_WRITES`]): whether
/// that touches the `bytes` at an address. For the pass that reads its
/// uploads before its list is submitted (`crate::texture::early`): the
/// submission that reads such memory waits for those flights first
/// ([`late_blocked`], [`reads_under_placed`]).
pub(crate) fn written_in_the_air() -> impl Fn(usize, usize) -> bool {
    let written = line().written.clone();
    let flights: Vec<_> = PLACED_WRITES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect();
    move |at, bytes| {
        touches(&written, at, at + bytes)
            || flights
                .iter()
                .any(|f| touches(&f.ranges, at, at + bytes) || f.sections.touches(at, at + bytes))
    }
}

fn reads_under_placed(runs: &[&HostList]) -> bool {
    let flights: Vec<_> = PLACED_WRITES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect();
    if flights.is_empty() {
        return false;
    }
    let mut placed = Vec::new();
    join_ranges(
        &mut placed,
        flights.iter().flat_map(|f| f.ranges.iter().copied()),
    );
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            Step::Refresh(_, address, len) => touches(&placed, *address, *address + *len),
            Step::Host(_, (from, to)) if from < to => touches(&placed, *from, *to),
            Step::Texture(upload) => {
                let (at, n) = upload.memory();
                touches(&placed, at, at + n)
                    || flights.iter().any(|f| f.sections.touches(at, at + n))
            }
            _ => false,
        })
    })
}

fn placed_landed(finished: u64) {
    let done: Vec<_> = PLACED_WRITES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .take_while(|f| f.number <= finished)
        .cloned()
        .collect();
    if done.is_empty() {
        return;
    }
    for flight in done {
        let (mut dirty, sections) = match &flight.broad {
            Some((ranges, sections)) => (ranges.clone(), sections),
            None => (flight.ranges.clone(), &flight.sections),
        };
        sections.landed();
        for pages in &flight.pages {
            pages.land(&mut dirty);
        }
        if !flight.pages.is_empty() {
            join_ranges(&mut dirty, []);
        }
        PLACED_WRITTEN[0].fetch_add(1, Ordering::Relaxed);
        PLACED_WRITTEN[1].fetch_add(flight.ranges.len() as u64, Ordering::Relaxed);
        for &(at, end) in &dirty {
            PLACED_WRITTEN[2].fetch_add((end - at) as u64, Ordering::Relaxed);
            crate::watch::card_wrote(at, end - at);
        }
    }
    let mut waiting = PLACED_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let n = waiting.iter().take_while(|f| f.number <= finished).count();
    waiting.drain(..n);
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    card: Option<CardPlan>,
    /// Title-memory ranges written when its shader textures are copied back.
    texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
}

/// A submission on the card that has not been waited for: its host lists,
/// taken from the title's (which it may reset meanwhile), and what is to be
/// done once it has run. A queue's submissions all go this way.
///
/// Before, every submission was prepared, sent and waited for before the
/// next one was looked at, so the card stood idle while we prepared and we stood idle
/// while it ran, one after the other, on the one thread that submits.
///
/// Sent ahead, a queue's submission joins a line of "flights" ([`Flight`]);
/// the thread goes on to the next one while the card runs. A thread of its
/// own lands them as soon as the card has run them, in the order they were
/// sent and without the submission lock ([`relay_worker`]: their read-backs,
/// their bottom-of-pipe writes and the fence signals behind them). Whoever
/// can observe what flights do waits for their landing first
/// ([`Host::settle`]). Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a read-back or
///    map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]);
/// 3. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 4. the title blocks on a fence without an event;
/// 5. the flights hold [`late_most`] host lists.
///
/// The present is none of them: the copy to the back buffer is sent as a
/// flight of its own (`Host::execute_own`, a list of its own for each
/// present in the air) and the swap chain is told to present behind it; the
/// queue's call returns, and the card finishes the frame while the title
/// records the next one. A frame that is saved or listed (diagnostics) is
/// presented and read back at once. Once every second and a half a
/// submission waits for the flights all the same, for the sweep that lets
/// idle host objects go (it needs nothing in the air).
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, never earlier; a fence signalled
/// on a queue while flights are in the air is set behind them. A wait for a
/// memory value that a flight's bottom-of-pipe write satisfies counts as
/// met: the waiting part goes to the card behind that flight, which is the
/// order the wait asks for.
///
/// What it assumes: memory the title rewrites between two of its
/// submissions, without waiting for the first, may be seen by the first's
/// shaders (as on the console, where the card reads title memory when it
/// runs, not when the list is submitted).
struct Flight {
    number: u64,
    /// The value signalled on the host's fence behind it.
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    texture_back_ranges: Vec<(usize, usize)>,
}

/// One thing in the line of what waits for the card, in order.
#[allow(clippy::large_enum_variant)]
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence signalled behind the flights before it (retaining a COM ref).
    Signal(crate::fence::FenceRef, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues stand at.
    poke: bool,
    /// Host lists of settled flights, stamped with their landing frame, reset
    /// and given back outside the submission lock ([`land`]: a settle may run
    /// under a caller's own locks).
    landed: Vec<(u64, Vec<crate::list::Detached>, Vec<usize>)>,
    /// The bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    lists: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
});
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why something waited for landings ([`relay_wait`]): a synchronous
/// submission, a present or the sweep; a wait for a memory value; title
/// memory read; a step of ours; too many lists in the air; a blocking fence
/// wait.
const WHY_SYNC: usize = 0;
const WHY_VALUE: usize = 1;
const WHY_READ: usize = 2;
const WHY_RUN: usize = 3;
const WHY_MOST: usize = 4;
const WHY_FENCE: usize = 5;
const WHY_PRESENT: usize = 6;
const WHYS: usize = 7;

/// Since the last frame-rate line: the waits for landings by why (the
/// `WHY_` places), and their microseconds.
static LATE_WAITS: [[std::sync::atomic::AtomicU64; WHYS]; 2] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; WHYS] }; 2];

/// Since the last frame-rate line: submissions sent ahead; waits for
/// memory values met by a flight's bottom-of-pipe write; fence signals set
/// behind flights.
static LATE_SENT: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the last frame-rate line: the waits for title memory read
/// ([`WHY_READ`]), by what read it: a buffer copy, a fill of upload memory,
/// a texture.
static LATE_READS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// With flights in the air ([`Flight`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures) and
/// runs steps of ours that may read or write it anywhere; what the
/// flights' shaders write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let written = line().written.clone();
    blocked_by(&written, runs, true)
}

/// Diagnostics: the waits for flights, by what waited, its bytes, and the
/// declared write it lies in (start, bytes).
#[cfg(feature = "diagnostics")]
type Blamed = (&'static str, usize, usize, usize);
/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> =
    Mutex::new(None);
/// What the wait that comes next is for, and where it reads.
#[cfg(feature = "diagnostics")]
static BLAMED: Mutex<Option<(Blamed, usize)>> = Mutex::new(None);

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> =
    Mutex::new(None);

/// Diagnostics: a draw or dispatch declares that it writes `len` bytes at
/// `address`, through a root view of `pipeline`, a view in a table (0) or a
/// raw address (1).
#[cfg(feature = "diagnostics")]
pub(crate) fn wide_write(address: u64, len: u64, pipeline: usize) {
    if len < 1 << 20 {
        return;
    }
    let mut all = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry((address as usize, (address + len) as usize, pipeline))
        .or_insert_with(|| {
            let shaders = match pipeline {
                0 => "a view in a table".into(),
                1 => "a raw address".into(),
                p => crate::pipeline::host_pipeline(p as crate::object::This).map_or_else(
                    String::new,
                    |p| {
                        p.stages
                            .iter()
                            .map(|s| s.shader.hash.to_string())
                            .collect::<Vec<_>>()
                            .join("+")
                    },
                ),
            };
            (0, shaders)
        });
    e.0 += 1;
}

#[cfg(feature = "diagnostics")]
fn blame(kind: &'static str, written: &[(usize, usize)], at: usize, len: usize) {
    let i = written.partition_point(|r| r.1 <= at);
    let (from, to) = written.get(i).copied().unwrap_or((0, 0));
    *BLAMED.lock().unwrap_or_else(|e| e.into_inner()) = Some(((kind, len, from, to - from), at));
}

/// The wait for what [`blame`] last named, or a wait of another reason than
/// title memory read, took `us`.
#[cfg(feature = "diagnostics")]
fn blamed(why: usize, us: u64) {
    let named = BLAMED.lock().unwrap_or_else(|e| e.into_inner()).take();
    let (key, at) = match (why, named) {
        (WHY_READ, Some(named)) => named,
        _ => {
            let kind = match why {
                WHY_SYNC => "a synchronous submission, a present or the sweep",
                WHY_VALUE => "a memory value",
                WHY_READ => "title memory read",
                WHY_RUN => "a step of ours",
                WHY_MOST => "lists in the air",
                WHY_FENCE => "a blocking fence wait",
                WHY_PRESENT => "present pacing",
                _ => "another reason",
            };
            ((kind, 0, 0, 0), 0)
        }
    };
    let mut all = BLAME.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry(key)
        .or_default();
    *e = (e.0 + 1, e.1 + us, at);
}

/// For the frame-rate line: the five that waited longest.
#[cfg(feature = "diagnostics")]
fn log_blame(frames: f64) {
    let all = BLAME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let wide = WIDE_WRITES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|(_, (_, us, _))| std::cmp::Reverse(*us));
    for ((kind, len, from, size), (n, us, at)) in all.into_iter().take(5) {
        // The passes that declare it written, the ones that do so most.
        let mut passes: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
        for ((a, b, _), (n, shaders)) in &wide {
            if *a < at + len && at < *b {
                *passes.entry(shaders).or_default() += n;
            }
        }
        let mut passes: Vec<(&str, u64)> = passes.into_iter().collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
        let passes: Vec<String> = passes
            .into_iter()
            .take(5)
            .map(|(shaders, n)| format!("{shaders} {:.1}x", n as f64 / frames))
            .collect();
        tracing::info!(
            "waited for flights, per frame: {:.1} ms in {:.2} waits for {kind} +{len:#x} (last at {at:#x}), in shader writes declared \
             over {from:#x}+{size:#x} (declared per frame over a megabyte or more there, by shader: {})",
            us as f64 / 1e3 / frames,
            n as f64 / frames,
            passes.join(", "),
        );
    }
}

/// Whether flights that write `written` stop a read of `len` bytes at `src`.
fn read_blocked(written: &[(usize, usize)], src: usize, len: usize) -> bool {
    touches(written, src, src + len)
}

/// Whether they stop a title buffer copy, and if so whether by its source.
fn copy_blocked(written: &[(usize, usize)], dst: usize, src: usize, len: usize) -> Option<bool> {
    let read = read_blocked(written, src, len);
    (read || touches(written, dst, dst + len)).then_some(read)
}

/// [`late_blocked`] against `written`, the title memory flights' shaders
/// may write (in order, joined); `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(written: &[(usize, usize)], runs: &[&HostList], count: bool) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    // Whether a copy at its place waits for flights if a step reads it.
    let mut placed = false;
    for list in runs {
        for step in &list.deferred().copies {
            match step {
                &Step::Copy(dst, src, len) => {
                    if let Some(_read) = copy_blocked(written, dst, src, len) {
                        if count {
                            LATE_READS[0].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            if _read {
                                blame("a buffer copy's source", written, src, len);
                            } else {
                                blame("a buffer copy's destination", written, dst, len);
                            }
                        }
                        return Some(WHY_READ);
                    }
                }
                &Step::Fill(_, src, len) => {
                    if read_blocked(written, src, len) {
                        if count {
                            LATE_READS[1].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a fill of upload memory", written, src, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Texture(upload) => {
                    let (at, len) = upload.staging.memory();
                    if touches(written, at, at + len) {
                        if count {
                            LATE_READS[2].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a texture", written, at, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Run(_) => return Some(WHY_RUN),
                Step::Placed(p) => match p.waits(written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed = true,
                    place::Waits::Yes => {
                        if count {
                            LATE_READS[0].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a buffer copy at its place", written, p.src, p.len);
                        }
                        return Some(WHY_READ);
                    }
                },
                Step::Refresh(..) | Step::Host(..) | Step::BvhLand(..) => {}
            }
        }
    }
    if placed && place::read_by(runs, written) {
        #[cfg(feature = "diagnostics")]
        if count {
            blame("what a copy at its place writes", &[], 0, 0);
        }
        Some(WHY_READ)
    } else {
        None
    }
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one.
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) const JOINS: (usize, usize) = (24, 128);

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, and it
/// changes no title memory that they read ([`Step::Copy`], [`Step::Run`]).
#[inline]
fn joinable_precheck(next: &[&HostList]) -> bool {
    !next.iter().any(|l| {
        l.deferred()
            .copies
            .iter()
            .any(|s| matches!(s, Step::Copy(..) | Step::Run(_)))
    })
}

/// For a single nonempty normalized range, combine the unconditional
/// Copy/Run rejection with the range-dependent hazard scan.
#[inline]
fn joinable_single_range(range: (usize, usize), next: &[&HostList]) -> bool {
    let written = [range];
    let mut placed = false;
    for list in next {
        let deferred = list.deferred();
        if let [Step::Fill(_, src, len)] = deferred.copies.as_slice() {
            let end = *src + *len;
            if *src < end && *src < range.1 && range.0 < end {
                return false;
            }
            continue;
        }
        for step in &deferred.copies {
            match step {
                Step::Copy(..) | Step::Run(_) => return false,
                &Step::Fill(_, src, len) => {
                    let end = src + len;
                    if src < end && src < range.1 && range.0 < end {
                        return false;
                    }
                }
                Step::Texture(upload) => {
                    let (at, len) = upload.staging.memory();
                    let end = at + len;
                    if at < end && at < range.1 && range.0 < end {
                        return false;
                    }
                }
                Step::Placed(p) => match p.waits(&written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed = true,
                    place::Waits::Yes => return false,
                },
                Step::Refresh(..) | Step::Host(..) | Step::BvhLand(..) => {}
            }
        }
    }
    !placed || !place::read_by(next, &written)
}

pub(crate) fn joinable<'a>(mut ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    let Some(first) = ahead.next() else {
        return joinable_precheck(next);
    };
    let deferred = first.deferred();
    if ahead.size_hint() == (0, Some(0)) && deferred.backs.is_empty() {
        match deferred.writes.as_slice() {
            [] => {
                drop(deferred);
                return joinable_precheck(next);
            }
            [(at, _, bytes)] => {
                let range = (*at, *at + *bytes);
                drop(deferred);
                return if range.0 < range.1 {
                    joinable_single_range(range, next)
                } else {
                    joinable_precheck(next)
                };
            }
            [(a, _, a_bytes), (b, _, b_bytes)] => {
                let first = (*a, *a + *a_bytes);
                let second = (*b, *b + *b_bytes);
                drop(deferred);
                let valid_a = first.0 < first.1;
                let valid_b = second.0 < second.1;
                return match (valid_a, valid_b) {
                    (false, false) => joinable_precheck(next),
                    (true, false) => joinable_single_range(first, next),
                    (false, true) => joinable_single_range(second, next),
                    (true, true) => {
                        let (lo, hi) = if first.0 <= second.0 {
                            (first, second)
                        } else {
                            (second, first)
                        };
                        if hi.0 <= lo.1 {
                            joinable_single_range((lo.0, lo.1.max(hi.1)), next)
                        } else {
                            joinable_precheck(next)
                                && blocked_by(&[lo, hi], next, false).is_none()
                        }
                    }
                };
            }
            _ => {}
        }
    }
    let mut written: Vec<(usize, usize)> = Vec::new();
    written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
    written.extend(deferred.backs.iter().map(|(_, at, layout)| (*at, at + layout.title_bytes)));
    drop(deferred);
    if !joinable_precheck(next) {
        return false;
    }
    for list in ahead {
        let deferred = list.deferred();
        written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        written.extend(
            deferred
                .backs
                .iter()
                .map(|(_, at, layout)| (*at, at + layout.title_bytes)),
        );
    }
    written.retain(|&(from, to)| from < to);
    join_ranges(&mut written, std::iter::empty::<(usize, usize)>());
    blocked_by(&written, next, false).is_none()
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred
        .writes
        .iter()
        .rev()
        .find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// A fence signal on a queue ([`Flight`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Returns `Ok(())`
/// if queued, or `Err(fence)` if the caller should set the fence now.
pub(crate) fn late_signal(
    fence: crate::fence::FenceRef,
    value: u64,
) -> Result<(), crate::fence::FenceRef> {
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return Err(fence);
    }
    line.line.push(Late::Signal(fence, value));
    LATE_SENT[2].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    Ok(())
}

pub(crate) fn late_signal_borrowed(fence: crate::object::This, value: u64) -> bool {
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return false;
    }
    line.line.push(Late::Signal(crate::fence::FenceRef::new(fence), value));
    LATE_SENT[2].fetch_add(1, Ordering::Relaxed);
    drop(line);
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

/// A queue stands at `wait`, which memory does not meet now ([`Flight`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind that
/// flight, which is the order the wait asks for. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again.
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> bool {
    if let Some(met) = late_met_known(wait) {
        return met;
    }
    settle_now(WHY_VALUE);
    wait.met()
}

/// [`late_met`] without a wait for the card; `None`: it has to be waited for.
pub(crate) fn late_met_known(wait: &crate::list::ValueWait) -> Option<bool> {
    let (address, bytes) = wait.place();
    {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return Some(false);
        }
        let mut unsure = touches(&line.written, address, address + bytes);
        // (With the relay: first the writes of flights being landed.)
        let writes = line
            .in_hand
            .iter()
            .map(|(at, what, n)| (at, what, n))
            .chain(line.line.iter().filter_map(|item| match item {
                Late::Write(at, what, n) => Some((at, what, n)),
                _ => None,
            }));
        for (at, what, n) in writes {
            if *at >= address + bytes || address >= *at + *n {
                continue;
            }
            match what {
                crate::queue::Written::Value(v) if *at == address && *n >= bytes => {
                    if wait.holds_for(*v) {
                        LATE_SENT[1].fetch_add(1, Ordering::Relaxed);
                        return Some(true);
                    }
                }
                _ => unsure = true,
            }
        }
        if !unsure {
            return Some(false);
        }
    }
    None
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    let Some(host) = host() else {
        return;
    };
    let _submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    host.settle(why);
}

pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

pub(crate) fn settle_for_present() {
    settle_now(WHY_SYNC);
}

/// Resets the host lists of settled flights and keeps them for reuse, as
/// a queue does for the lists it ran (`crate::list::recycle`).
fn land() {
    let frame = crate::frame::current();
    let landed: Vec<_> = {
        let mut line = line();
        let len = line.landed.len();
        let mut n = 0;
        while n < len && land_should_drain(len - n, line.landed[n].0, frame) {
            n += 1;
        }
        line.landed.drain(..n).collect()
    };
    for (_, lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
}

/// The thread that, whenever flights have landed ([`relay_worker`] pokes
/// it), resets their lists and looks at what queues stand at: both take locks
/// that a thread waiting for a landing may hold, so the landing thread
/// leaves them to this one.
fn late_helper() {
    crate::cores::keep_on_fast_cores("victory-late-wait");
    loop {
        {
            let mut line = line();
            while !line.poke {
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            line.poke = false;
        }
        let mut helping = crate::timeline::span("helper: landed lists reset and given back");
        land();
        helping.next("helper: looking at what queues stand at");
        crate::queue::line_moved();
    }
}

/// Starts the threads of [`Flight`], once: the one that lands flights
/// ([`relay_worker`]) and the one that resets their lists and looks at what
/// queues hold ([`late_helper`]).
fn late_threads() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // Without it nothing would ever land.
        if let Err(e) = std::thread::Builder::new().name("victory-relay".into()).spawn(relay_worker) {
            fail(format_args!("no thread to land submissions sent ahead: {e}"));
        }
        if let Err(e) = std::thread::Builder::new().name("victory-late-wait".into()).spawn(late_helper) {
            fail(format_args!("no thread to reset the lists of submissions sent ahead: {e}"));
        }
        tracing::info!(
            most = late_most(),
            "submissions are sent to the card without a wait for each, and landed by a thread of its own"
        );
    });
}

/// Waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_WAITS[0][why].fetch_add(1, Ordering::Relaxed);
    let was_working = working(false);
    let waiting = crate::clock::Instant::now();
    let _waiting = crate::timeline::span(match why {
        WHY_SYNC => "waiting for landings: everything (a present, the sweep)",
        WHY_VALUE => "waiting for landings: a memory value",
        WHY_READ => "waiting for landings: title memory read",
        WHY_MOST => "waiting for landings: lists in the air",
        WHY_FENCE => "waiting for landings: a blocking fence wait",
        WHY_PRESENT => "waiting for landings: present pacing",
        _ => "waiting for landings: another reason",
    });
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_WAITS[1][why].fetch_add(us, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    blamed(why, us);
}

/// The thread that lands flights: as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues stand at are left to [`late_helper`].
fn relay_worker() {
    crate::cores::keep_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!(
            "no event for the thread that lands submissions sent ahead"
        ));
    };
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<u64>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some(flight.fence),
                        _ => None,
                    })
                    .collect();
                // SAFETY: a plain query.
                let completed = unsafe { host.fence.GetCompletedValue() };
                if completed == u64::MAX {
                    // Report outside the line lock; do not drain any items.
                    break Err(u64::MAX);
                }
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or(0));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items),
            Err(target) => {
                if target == u64::MAX {
                    fail(format_args!("host GPU removed before flight landing"));
                }
                let waiting = crate::clock::Instant::now();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(target));
                // SAFETY: the host's fence and this thread's event.
                let waited = unsafe {
                    host.fence.SetEventOnCompletion(target, event).map(|()| {
                        WaitForSingleObject(event, INFINITE)
                    })
                };
                match waited {
                    Ok(WAIT_OBJECT_0) => {}
                    Ok(status) => fail(format_args!("host relay fence wait failed ({status:?})")),
                    Err(e) => fail(format_args!("host relay fence event failed ({e})")),
                }
                RELAY_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// For the frame-rate line, with [`Flight`]: what the line of flights did
/// per frame since the last one.
fn late_line(frames: f64) {
    let [sent, met, signals] =
        [0, 1, 2].map(|i| LATE_SENT[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let [copies, fills, textures] =
        [0, 1, 2].map(|i| LATE_READS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let waits: [f64; WHYS] =
        std::array::from_fn(|i| LATE_WAITS[0][i].swap(0, Ordering::Relaxed) as f64 / frames);
    let ms: [f64; WHYS] = std::array::from_fn(|i| {
        LATE_WAITS[1][i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
    });
    tracing::info!(
        "submissions sent ahead per frame: {sent:.1}; waits for their landing {:.1} ({:.1} ms): for a synchronous \
         submission or present {:.1} ({:.1} ms), a wait for a memory value {:.1} ({:.1} ms), title memory read {:.1} \
         ({:.1} ms; by a buffer copy {copies:.1}, a fill of upload memory {fills:.1}, a texture {textures:.1}), a step \
         of ours {:.1} ({:.1} ms), {} lists in the air {:.1} ({:.1} ms), a blocking fence wait {:.1} ({:.1} ms), \
         present pacing {:.1} ({:.1} ms); {met:.1} waits for memory values met by a flight's bottom-of-pipe write, \
         {signals:.1} fence signals set behind flights",
        waits.iter().sum::<f64>(),
        ms.iter().sum::<f64>(),
        waits[WHY_SYNC],
        ms[WHY_SYNC],
        waits[WHY_VALUE],
        ms[WHY_VALUE],
        waits[WHY_READ],
        ms[WHY_READ],
        waits[WHY_RUN],
        ms[WHY_RUN],
        late_most(),
        waits[WHY_MOST],
        ms[WHY_MOST],
        waits[WHY_FENCE],
        ms[WHY_FENCE],
        waits[WHY_PRESENT],
        ms[WHY_PRESENT],
    );
    let [calls, joints] = [0, 1].map(|i| EXECUTES[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let [full, alias, prelude] =
        [0, 1, 2].map(|i| HOST_BARRIERS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!(
        "ExecuteCommandLists calls per frame: {calls:.1} (joints in place of calls {joints:.1}, VICTORY_ONE_EXECUTE {}); \
         host barriers per frame: full waits {full:.1} (joints among them), alias buffer transitions {alias:.1}, \
         prelude transitions {prelude:.1}",
        if one_execute() { "on" } else { "off" },
    );
    let compute_joints = JOINTS_COMPUTE.swap(0, Ordering::Relaxed) as f64 / frames;
    let skipped_joints = JOINTS_SKIPPED.swap(0, Ordering::Relaxed) as f64 / frames;
    crate::waits::opt_line(frames, compute_joints, skipped_joints);
    {
        let r: Vec<f64> = RELAY_STATS
            .iter()
            .map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "the relay per frame: {:.1} flights landed in {:.1} landings by a thread of its own, beside the submitting \
             thread; that thread waited {:.1} ms for the card with nothing to land and was {:.1} ms landing in all \
             (read-backs and lists {:.2}, the title told {:.2}, the rest {:.2}; \"settles\" above are waits of other \
             threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
            r[5] / 1000.0,
            r[6] / 1000.0,
        );
        let t: Vec<f64> = send::STATS
            .iter()
            .map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "bytes of submissions' own sent up per frame: {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
            t[0] / (1 << 20) as f64,
            t[1],
            t[2],
            t[3] / 1000.0,
        );
    }
    {
        let t: Vec<f64> = place::STATS
            .iter()
            .map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "title buffer copies at their place in the lists, per frame: {:.1} of {:.1} KB, {:.1} of them out of what shaders wrote ({:.1} compute-copied); {:.2} copies into textures out of what shaders wrote",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[4],
            t[3],
        );
    }
    if let Some(line) = crate::um::line() {
        let [submissions, ranges, bytes] =
            PLACED_WRITTEN.each_ref().map(|n| n.load(Ordering::Relaxed));
        tracing::info!(
            "{line}; shaders wrote title memory in place in {submissions} submissions, {ranges} ranges, {} MB declared, {} slots of textures there looked at again",
            bytes >> 20,
            crate::descriptor::host::STALE[3].load(Ordering::Relaxed)
        );
    }
    crate::port_cbv::log(frames);
    crate::watch::port_guard_line(frames);
    crate::watch::guard_lock_line(frames);
    crate::port_journal::line(frames);
    #[cfg(feature = "diagnostics")]
    rtstamps::line(frames);
    #[cfg(feature = "diagnostics")]
    tiles::line();
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
}

pub(crate) mod aside;
#[cfg(feature = "diagnostics")]
pub(crate) mod awake;
pub(crate) mod image_fence;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) mod indirects;
pub mod node_test;
#[cfg(feature = "diagnostics")]
pub(crate) mod tiles;
mod panel;
mod place;
pub(crate) use place::PlaceCopy;
pub(crate) mod rec;
#[cfg(test)]
mod rtbench;
#[cfg(feature = "diagnostics")]
pub(crate) mod rtstamps;
mod send;
#[cfg(test)]
mod core_tests;
#[cfg(feature = "diagnostics")]
pub(crate) mod spans;
#[cfg(feature = "diagnostics")]
mod stamps;
#[cfg(feature = "diagnostics")]
mod traffic;
mod write_pages;
#[cfg(feature = "diagnostics")]
pub(crate) use stamps::{timeline_ready, timeline_restart, timeline_stamps};

#[cfg(test)]
mod late_tests {
    use super::{continues, join_ranges, touches};

    /// Copies join only when both ends continue and the whole does not
    /// overlap itself.
    #[test]
    fn copies_join_only_end_to_end_and_apart() {
        // (destination, source, bytes)
        assert!(continues((1000, 5000, 16), (1016, 5016, 32)));
        assert!(continues((5000, 1000, 16), (5016, 1016, 32)));
        // A gap, or only one side continues.
        assert!(!continues((1000, 5000, 16), (1020, 5016, 32)));
        assert!(!continues((1000, 5000, 16), (1016, 5020, 32)));
        assert!(!continues((1000, 5000, 16), (1000, 5000, 16)));
        // Together they would overlap: the second reads what the first wrote.
        assert!(!continues((1000, 1016, 16), (1016, 1032, 16)));
        assert!(!continues((1016, 1000, 16), (1032, 1016, 16)));
        // They touch without overlapping.
        assert!(continues((1000, 1032, 16), (1016, 1048, 16)));
        assert!(!continues((usize::MAX - 8, 0, 8), (0, 8, 8)));
    }

    /// Ranges are found by what they hold, not by where they start, and a
    /// range that only touches another's end does not touch it.
    #[test]
    fn ranges_touch_where_they_overlap() {
        let mut ranges = Vec::new();
        join_ranges(
            &mut ranges,
            [(40, 50), (10, 20), (20, 25), (45, 60), (7, 7)],
        );
        assert_eq!(ranges, [(10, 25), (40, 60)]);
        join_ranges(&mut ranges, [(25, 40)]);
        assert_eq!(ranges, [(10, 60)]);
        let ranges = [(10usize, 25usize), (40, 60), (100, 101)];
        for (from, to, hit) in [
            (0, 10, false),
            (0, 11, true),
            (24, 25, true),
            (25, 40, false),
            (25, 41, true),
            (59, 200, true),
            (60, 100, false),
            (100, 101, true),
            (101, 500, false),
            (30, 30, false),
            (50, 50, false),
        ] {
            assert_eq!(touches(&ranges, from, to), hit, "{from}..{to}");
        }
        assert!(!touches(&[], 0, usize::MAX));
    }
}

/// Since the last frame-rate line: title buffer copies recorded, and those
/// that continue the one before.
static COPIES_JOINED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether the copy `next` (destination, source, bytes) goes on exactly
/// where `last` ended, source and destination both, and the two as one do
/// not overlap (source over destination): then one copy of both moves the
/// bytes the two would move in turn.
fn continues(last: (usize, usize, usize), next: (usize, usize, usize)) -> bool {
    let ((d, s, n), (dst, src, len)) = (last, next);
    let Some(all) = n.checked_add(len) else {
        return false;
    };
    d.checked_add(n) == Some(dst)
        && s.checked_add(n) == Some(src)
        && (d.checked_add(all).is_some_and(|end| end <= s)
            || s.checked_add(all).is_some_and(|end| end <= d))
}

/// The walls trace (`VICTORY_WALLS_TRACE=1` or `2`; off by default): log lines
/// that say what the title's CPU was given while it decided whether the camera
/// is in a room. The values of the small read-backs ([`read_backs`]), the
/// frame's main pass by scissor rectangle with its culling dispatches
/// (`draw.rs`, `walls_census`), the shader-written buffers merged into title
/// memory (`shadow.rs`, `walls_merged`), host copies found stale after their
/// refresh (`shadow.rs`), and, in the runtime, the read requests that fail
/// (with 2: every request).
pub(crate) fn walls_trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_WALLS_TRACE")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .is_some_and(|level| level != 0)
    })
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`Flight`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    // Textures shaders wrote that the title reads on the CPU
    // ([`crate::texback`]).
    let mut deferred = list.deferred();
    for observe in &deferred.after_gpu {
        observe();
    }
    crate::texback::land(std::mem::take(&mut deferred.texture_backs));
    for (buffer, at, layout) in &deferred.backs {
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer of ours, written by the list that has
        // run; the title's destination holds every row (checked when the
        // copy was recorded).
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_ok() && !data.is_null() {
                let from = data.cast::<u8>().cast_const();
                layout.copy_rows(from, *at as *mut u8);
                // The walls trace: what the title is handed (one row of at
                // most 24 values: its 5x1 and 1x1 float targets).
                if walls_trace() && layout.rows == 1 && layout.depth == 1 && layout.row <= 96 {
                    let mut values = [0f32; 24];
                    std::ptr::copy_nonoverlapping(
                        from,
                        values.as_mut_ptr().cast::<u8>(),
                        layout.row & !3,
                    );
                    tracing::info!(
                        frame = crate::frame::current(),
                        to = format_args!("{:#x}", *at),
                        bytes = layout.row,
                        values = ?&values[..layout.row / 4],
                        "walls trace: a read-back lands in title memory"
                    );
                }
                buffer.Unmap(0, None);
            }
        }
    }
}

impl Host {
    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        static MESH: OnceLock<bool> = OnceLock::new();
        *MESH.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            // SAFETY: each query writes its own structure of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS7,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
                    && self
                        .device
                        .CheckFeatureSupport(
                            D3D12_FEATURE_SHADER_MODEL,
                            (&raw mut model).cast(),
                            size_of_val(&model) as u32,
                        )
                        .is_ok()
            };
            let mesh = ok
                && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
            tracing::info!(mesh, "host mesh shader support");
            mesh
        })
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool();
            tracing::info!(supported, "host depth bounds support");
            supported
        })
    }

    /// A new list, open for recording.
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        #[cfg(feature = "diagnostics")]
        let started = crate::clock::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list();
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// An allocator and a closed list for a prelude.
    fn make_prelude(&self) -> Option<Prelude> {
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator = self
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None,
                )?;
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        match made {
            Ok(prelude) => Some(prelude),
            Err(e) => {
                tracing::warn!(error = %e, "no host list for a prelude");
                None
            }
        }
    }

    fn make_list(&self) -> windows::core::Result<HostList> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None,
            )?;
            #[cfg(feature = "diagnostics")]
            self.tile(&list);
            #[cfg(feature = "diagnostics")]
            let notes = std::sync::Arc::<Mutex<Vec<Note>>>::default();
            let pipelines = std::sync::Arc::<Mutex<std::collections::BTreeSet<String>>>::default();
            #[cfg(feature = "diagnostics")]
            let indirects = indirects::Shared::default();
            #[cfg(feature = "diagnostics")]
            if dred_on() || dred_light() {
                static NUMBER: AtomicU32 = AtomicU32::new(0);
                let number = NUMBER.fetch_add(1, Ordering::Relaxed);
                name(&list, || format!("victory host list {number}"));
                let mut all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                if number.is_multiple_of(256) {
                    all.retain(|_, l| l.0.strong_count() > 0);
                }
                all.insert(
                    number,
                    (
                        std::sync::Arc::downgrade(&notes),
                        std::sync::Arc::downgrade(&pipelines),
                        std::sync::Arc::downgrade(&indirects),
                    ),
                );
            }
            Ok(HostList {
                #[cfg(feature = "diagnostics")]
                gpuvm: Mutex::default(),
                allocator: Mutex::new((allocator, now_ms())),
                list: rec::Rec::new(list),
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                states: Mutex::default(),
                twins: Mutex::default(),
                plane_late: Mutex::default(),
                pipelines,
                #[cfg(feature = "diagnostics")]
                indirects,
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                card_budget_initialized: std::sync::atomic::AtomicBool::new(false),
                indirect_args: Mutex::default(),
                batch_args: Mutex::default(),
                coming: Mutex::default(),
                arena_uses: Default::default(),
                epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                title_calls: std::sync::atomic::AtomicU64::new(0),
                indirect_run: Mutex::default(),
                ran: std::sync::atomic::AtomicU32::new(pack_consumers(
                    crate::waits::ALL_WORK,
                    crate::waits::SHADERS,
                )),
                queries: crate::query::OnList::default(),
                dirty: std::sync::atomic::AtomicU32::new(pack_consumers(
                    crate::waits::ALL_WORK,
                    crate::waits::SHADERS,
                )),
                tex_dirty: std::sync::atomic::AtomicU32::new(pack_consumers(
                    crate::waits::ALL_WORK,
                    crate::waits::SHADERS,
                )),
                rb_dirty: std::sync::atomic::AtomicBool::new(true),
                had_copies: std::sync::atomic::AtomicBool::new(false),
                had_rb_copies: std::sync::atomic::AtomicBool::new(false),
                had_draws: std::sync::atomic::AtomicBool::new(false),
                had_indexed: std::sync::atomic::AtomicBool::new(false),
                had_indirect: std::sync::atomic::AtomicBool::new(false),
                had_hwrt_build: std::sync::atomic::AtomicBool::new(false),
                title_kind: std::sync::atomic::AtomicU8::new(0),
                uav_ring_segs: std::sync::atomic::AtomicU8::new(0),
                uav_ring_unsub: std::sync::atomic::AtomicU8::new(0),
                aside_ring_segs: std::sync::atomic::AtomicU8::new(0),
                aside_ring_unsub: std::sync::atomic::AtomicU8::new(0),
                _alive: Counted::new(),
                #[cfg(feature = "diagnostics")]
                notes,
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: a plain fence on our device.
                let fence = unsafe {
                    self.device
                        .CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
                }
                .ok()?;
                Some(CardClock {
                    fence,
                    state: Mutex::new((0, None, None)),
                    sent: std::sync::Condvar::new(),
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
                tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
            }
        });
        Some(clock)
    }

    /// Lists of ours just went to the queue: the clock's signal goes
    /// behind them, and an idle stretch of the card, if one was under way,
    /// ends here ([`CARD_CLOCK_US`]).
    fn card_sent(&self) {
        let Some(clock) = self.card_clock() else {
            return;
        };
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 += 1;
        {
            let _ = unsafe { self.queue.Signal(&clock.fence, state.0) };
        }
        if let Some((since, worked_then)) = state.1.take() {
            CARD_CLOCK_US[0].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
            CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
        }
        drop(state);
        clock.sent.notify_one();
    }

    /// Before a submission's lists run, for copies in the card's memory
    /// ([`crate::shadow::by_address`]): what changed on their CPU side since
    /// the last submission goes to their card side (a list of ours, run
    /// now; the submission's lists follow it on the queue). `None` if there
    /// is nothing to do.
    fn card_before(&self) -> Option<CardPlan> {
        self.card_before_with(send::take)
    }

    fn card_before_with(
        &self,
        take: impl FnOnce(&Host, &[(std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>)]) -> Option<send::Own>,
    ) -> Option<CardPlan> {
        let gathering = crate::timeline::span("copies in the card's memory: what changed");
        let dirty = crate::shadow::card_dirty();
        gathering.end();
        if dirty.is_empty() {
            return None;
        }
        // The bytes as they are now, whatever later submissions put there.
        let taking = crate::timeline::span("copies in the card's memory: taken");
        let own = take(self, &dirty);
        taking.end();
        let kept = CARD_LISTS.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let Some(sync) = kept.or_else(|| self.make_prelude()) else {
            fail(format_args!(
                "no host list to bring host copies in the card's memory up to date"
            ));
        };
        let _recording = crate::timeline::span("copies in the card's memory: the list");
        let (allocator, list) = &sync;
        // SAFETY: the list's last run finished (it ran ahead of a
        // submission that was waited for, and came back after that);
        // live buffers, and the ranges lie in them.
        let recorded = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                if let Some(own) = &own {
                    own.record(self, list, &dirty);
                }
                for (shadow, ranges) in &dirty {
                    let Some(staging) = shadow.card_side() else {
                        continue;
                    };
                    if own.is_none() {
                        for &(a, b) in ranges {
                            list.CopyBufferRegion(
                                &shadow.buffer,
                                a as u64,
                                staging,
                                a as u64,
                                (b - a) as u64,
                            );
                        }
                    }
                    let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                    crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                    crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                    #[cfg(feature = "diagnostics")]
                    traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                }
                list.Close()?;
                self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                EXECUTES[0].fetch_add(1, Ordering::Relaxed);
                Ok(())
            })()
        };
        if let Err(e) = recorded {
            fail(format_args!(
                "host copies in the card's memory could not be brought up to date ({e})"
            ));
        }
        // Allocation failure leaves the copy reading mutable CPU staging.
        // Complete that copy before the caller can prepare another generation.
        if own.is_none() {
            let completed = unsafe {
                (|| -> windows::core::Result<bool> {
                    let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                    self.queue.Signal(&fence, 1)?;
                    fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())?;
                    Ok(fence_completion_proven(
                        fence.GetCompletedValue(), 1, self.device.GetDeviceRemovedReason().is_ok(),
                    ))
                })()
            };
            if !matches!(completed, Ok(true)) {
                fail(format_args!("card staging fallback completion unproven ({completed:?})"));
            }
        }
        Some(CardPlan {
            _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
            list: sync,
            sends: own.map(send::Own::memory),
        })
    }

    /// The plan's submission has run: its list is free for the next plan.
    fn card_done(&self, plan: CardPlan) {
        if let Some(memory) = plan.sends {
            send::give_back(memory);
        }
        CARD_LISTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(plan.list);
    }

    /// On the thread that lands flights ([`relay_worker`]): `items` are the first
    /// things of the line, flights the card has run and what follows them.
    /// In the line's order: each flight's read-backs, its bottom-of-pipe
    /// writes and the fence signals behind it.
    fn relay_land(&self, items: Vec<Late>) {
        let landing = crate::clock::Instant::now();
        let landed_at = crate::framegen::direct().then(std::time::Instant::now);
        let mut stage = crate::timeline::span("landing: the flights");
        {
            let flights: Vec<&Flight> = items
                .iter()
                .filter_map(|l| match l {
                    Late::Run(flight) => Some(flight),
                    _ => None,
                })
                .collect();
            if !flights.is_empty() {
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = flights
                        .iter()
                        .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                        .collect();
                    fail(format_args!(
                        "host GPU device removed after {} submissions sent ahead of {} lists{}{}",
                        flights.len(),
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        stage.next("landing: read-backs, telling the title");
        let mut last = 0;
        let mut landed = Vec::new();
        let mut telling = crate::clock::Instant::now();
        for item in items {
            telling = match item {
                Late::Run(mut flight) => {
                    last = flight.number;
                    placed_landed(last);
                    for &i in &flight.order {
                        read_backs(flight.lists[i].host());
                    }
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    for detached in &mut flight.lists {
                        detached.release_tables();
                    }
                    landed.push((crate::frame::current(), flight.lists, flight.order));
                    relay_spent(4, telling)
                }
                Late::Write(at, what, bytes) => {
                    what.write(at as *mut u8, bytes);
                    relay_spent(5, telling)
                }
                Late::Signal(fence, value) => {
                    crate::fence::set(fence.as_this(), value);
                    relay_spent(5, telling)
                }
            };
        }
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            if let Some(at) = landed_at {
                crate::framegen::landed(last, at);
            }
            bury(last);
        }
        stage.next("landing: the rest");
        crate::texback::flush();
        self.log_messages();
        relay_spent(6, telling);
        RELAY_STATS[3].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
        {
            let mut line = line();
            let Line {
                line: items,
                written,
                lists,
                settling,
                poke,
                landed: kept,
                in_hand,
                ..
            } = &mut *line;
            kept.extend(landed);
            in_hand.clear();
            // What is still in the air, from the flights that are.
            written.clear();
            *lists = 0;
            let mut ranges = Vec::new();
            for item in items.iter() {
                if let Late::Run(flight) = item {
                    *lists += flight.order.len().max(1);
                    ranges.extend(flight.texture_back_ranges.iter().copied());
                }
            }
            join_ranges(written, ranges);
            *settling = false;
            // The landed lists are reset, and what queues stand at looked at,
            // by the helper thread (they take locks a waiter may hold).
            *poke = true;
        }
        LINE_MOVED.notify_all();
        LINE_LANDED.notify_all();
    }

    /// Runs closed lists and waits for them, and with [`Flight`] for
    /// everything sent to the card before them, which is settled first.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        // Behind what the title's queues were given before it.
        crate::queue::before_sync();
        let _ = self.submit(runs, &[], false, true);
    }

    /// A queue's submission with [`Flight`]: the host lists `lists`, taken
    /// from the title's, go to the card in `order` and are not waited for.
    /// They join the line of flights and are settled, with the others in
    /// the air, at the next point where what they do can be observed
    /// ([`Flight`] lists those points); their host lists are reset and kept
    /// for reuse then, as a queue does for the lists it ran.
    pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
        self.execute_parts(lists, order, &[]);
    }

    /// [`Host::execute_late`] of parts of submissions in one: another begins
    /// at each place of `order` in `parts` ([`JOINS`]).
    pub(crate) fn execute_parts(
        &self,
        lists: Vec<crate::list::Detached>,
        order: Vec<usize>,
        parts: &[usize],
    ) {
        if order.is_empty() {
            crate::list::recycle(lists, &order);
            return;
        }
        late_threads();
        self.send_late(lists, order, parts);
    }

    fn send_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        // The texture passes' lists that wait (`crate::texture::pass`) go
        // with it, ahead of the title's.
        let riders = crate::texture::pass::take();
        let sent = {
            let runs: Vec<&HostList> = riders
                .iter()
                .map(|r| r.list())
                .chain(order.iter().map(|&i| lists[i].host()))
                .collect();
            let parts: Vec<usize> = parts.iter().map(|part| part + riders.len()).collect();
            self.submit(&runs, &parts, true, true)
        };
        let Some((submitted, sent)) = sent else {
            // (Not reached: a submission sent ahead always comes back.)
            crate::texture::pass::put_back(riders);
            crate::list::recycle(lists, &order);
            return;
        };
        for rider in &riders {
            rider.sent(sent.number);
        }
        let sizes = crate::memory::asked_sizes(order.iter().map(|&i| lists[i].host()));
        let (most, backlog) = {
            let mut line = line();
            let Line {
                line: items,
                written,
                lists: flying,
                landed,
                ..
            } = &mut *line;
            join_ranges(written, sent.texture_back_ranges.iter().copied());
            *flying += order.len();
            items.push(Late::Run(Flight {
                number: sent.number,
                fence: *submitted,
                lists,
                order,
                card: sent.card,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(
                sent.writes
                    .into_iter()
                    .map(|(at, what, bytes)| Late::Write(at, what, bytes)),
            );
            let backlog = landed.len() > (BURY_LAG as usize) * 4;
            (*flying >= late_most(), backlog)
        };
        LATE_SENT[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        if sizes {
            self.settle(WHY_READ);
        } else if most {
            // Until there are fewer, not until there are none.
            relay_wait(WHY_MOST, |line| line.lists < late_most());
        } else {
            LINE_MOVED.notify_one();
        }
        drop(submitted);
        if backlog {
            let _landing = crate::timeline::span("landed lists reset and given back");
            land();
        }
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight: not waited for, landed with the others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    fn execute_own(&self, list: &HostList) -> u64 {
        late_threads();
        // Host-only display/present/FSR4 lists never read the title's descriptor
        // heap, so skip triggering a synchronous heap-sync round on Present.
        let Some((submitted, sent)) = self.submit(&[list], &[], true, false) else {
            return 0;
        };
        let number = sent.number;
        {
            let mut line = line();
            let Line {
                line: items,
                written,
                lists: flying,
                ..
            } = &mut *line;
            join_ranges(written, sent.texture_back_ranges.iter().copied());
            *flying += 1;
            items.push(Late::Run(Flight {
                number,
                fence: *submitted,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(
                sent.writes
                    .into_iter()
                    .map(|(at, what, bytes)| Late::Write(at, what, bytes)),
            );
        }
        LATE_SENT[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        number
    }

    pub(crate) fn queue_drained<T>(&self, f: impl FnOnce() -> T) -> T {
        use windows::core::{GUID, HRESULT, Interface};
        const INTEROP: GUID = GUID::from_u128(0x39da4e09_bd1c_4198_9fae_86bbe3be41fd);
        type Lock =
            unsafe extern "system" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> HRESULT;
        type Release = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
        let mut interop: *mut std::ffi::c_void = std::ptr::null_mut();
        let found = unsafe { self.device.query(&INTEROP, &mut interop) };
        if found.is_err() || interop.is_null() {
            return f();
        }
        let (lock, unlock, release) = unsafe {
            let table = *(interop as *const *const usize);
            (
                std::mem::transmute::<usize, Lock>(*table.add(11)),
                std::mem::transmute::<usize, Lock>(*table.add(12)),
                std::mem::transmute::<usize, Release>(*table.add(2)),
            )
        };
        let queue = self.queue.as_raw();
        unsafe {
            if lock(interop, queue).is_ok() {
                let _ = unlock(interop, queue);
            }
            release(interop);
        }
        f()
    }

    /// Waits until everything in the air has landed ([`relay_worker`] lands
    /// the flights, in order, as the card has run them): whoever calls this
    /// then sees title memory, fences and bottom-of-pipe values as the
    /// flights left them. `why` one of the `WHY_` places. Nothing happens if
    /// nothing flies. The caller may hold the submission lock.
    fn settle(&self, why: usize) {
        relay_wait(why, |line| line.line.is_empty() && !line.settling);
    }

    /// [`Host::execute`], or with `late` the first half of
    /// [`Host::execute_late`]: the lists are prepared and sent, and what is
    /// to be done once they have run comes back with the submission lock
    /// still held.
    ///
    /// `parts`: the lists of `runs` at which another part begins
    /// ([`JOINS`]): those go to the queue in calls of their own, one after the
    /// other, as they would have.
    fn submit<'a>(
        &'a self,
        runs: &[&HostList],
        parts: &[usize],
        late: bool,
        sync_heaps: bool,
    ) -> Option<(std::sync::MutexGuard<'a, u64>, Sent)> {
        let called = crate::clock::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_begins();
        #[cfg(feature = "diagnostics")]
        let feed_begin = spans::milestone();
        // One submission at a time from preparation to copy-back: snapshots
        // and the ranges shaders write are per host copy, not per submission.
        let mut stage = crate::timeline::span("submit: the submission lock");
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        let was_working = working(true);
        submitting(1, runs.len());
        #[cfg(feature = "diagnostics")]
        crate::capture::sent(runs.iter().map(|l| std::ptr::from_ref(*l) as usize));
        let ahead = Split::begin();
        SPLIT[split::LOCK].fetch_add(called.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // Flights in the air ([`Flight`]): a submission that is waited for
        // waits for them first, one sent ahead only if preparing it reads
        // what they write.
        stage.next("submit: waiting for flights it reads from");
        if !late {
            self.settle(WHY_SYNC);
        } else if let Some(why) = late_blocked(runs) {
            if why == WHY_READ {
                // Only until the flights that may write what is read have
                // landed, not the card's other work.
                relay_wait(why, |line| blocked_by(&line.written, runs, false).is_none());
            } else {
                self.settle(why);
            }
        }
        if late && reads_under_placed(runs) {
            relay_wait(WHY_READ, |_| !reads_under_placed(runs));
        }
        ahead.part(split::FLIGHTS);
        // Descriptors the title copied into placed heaps directly, before
        // command lists that index those slots are submitted.
        // Renderer port #7 (from renderer patch #4): the round asked for when
        // the title submitted it, if that is known (`crate::port_journal`).
        let heaps_synced = sync_heaps.then(|| match crate::port_journal::needed() {
            0 => crate::descriptor::begin_sync_heaps(),
            mark => crate::descriptor::begin_sync_heaps_after(mark),
        });
        stage.next("submit: the sweep");
        // Idle sweep runs on its own background thread (`victory-sweep`) so
        // submitting never stalls behind a full GPU settle or texture table
        // walk; every swept resource is deferred through `retire()`.
        start_sweep();
        stage.next("submit: gathering what to ask about");
        let this_submission = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        let started = crate::clock::Instant::now();
        ahead.part(split::RECORDS);
        #[cfg(feature = "diagnostics")]
        let lock = (started - called).as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        // Where each run's lists start in `lists`.
        let mut firsts = Vec::with_capacity(runs.len());
        let mut batch = Batch::default();
        let split = Split::begin();
        // The time a settle of flights takes inside this preparing: the
        // wait for the card and the copy-back have their own places on the
        // frame line (run 92 showed them twice, "preparing" 250 ms for 135).
        let settled = std::time::Duration::ZERO;
        // One write-watch asking for everything the submission refreshes:
        // per copy, the span of its refreshed ranges.
        {
            let mut spans: ByCopy<(usize, usize)> = ByCopy::default();
            for list in runs {
                for step in &list.deferred().copies {
                    if let Step::Refresh(shadow, address, len) = step
                        && shadow.asked_ahead()
                    {
                        let span = spans
                            .entry(std::sync::Arc::as_ptr(shadow) as usize)
                            .or_insert((*address, *address + *len));
                        *span = (span.0.min(*address), span.1.max(*address + *len));
                    }
                }
            }
            let ranges: Vec<(usize, usize)> = spans.into_values().collect();
            SPLIT[split::FIND].fetch_add(split.so_far(), Ordering::Relaxed);
            stage.next("submit: asking the write watch");
            crate::watch::ask_once(&ranges);
            split.part(split::ASK);
        }
        // What flights in the air may write.
        let air = line().written.clone();
        #[cfg(feature = "diagnostics")]
        let feed_steps = spans::milestone();
        stage.next("submit: refreshes");
        batch.refresh_front(runs);
        stage.next("submit: the lists' steps");
        let merge_joints = late
            && one_execute()
            && !parts.is_empty()
            && parts.windows(2).all(|w| w[0] < w[1])
            && parts.first().is_some_and(|&c| c > 0)
            && parts.last().is_some_and(|&c| c < runs.len());
        let mut part_idx = 0usize;
        let mut prev_part = 0usize;
        let mut merged_joints = 0usize;
        let mut plans: Vec<Option<PreludePlan>> = Vec::with_capacity(runs.len());
        let mut prelude_count = 0usize;
        let mut pooled = Vec::new();
        // Submit pending HWRT reuse and compaction before the title lists.
        crate::hwrt::reuse_step();
        if let Some(interlude) = hwrt_interlude(&mut pooled) {
            lists.push(Some(interlude));
        }
        for (i, list) in runs.iter().enumerate() {
            let uploads = list.run_deferred(&mut batch, &air);
            let joint_before = if merge_joints && part_idx < parts.len() && parts[part_idx] == i {
                let next_cut = parts.get(part_idx + 1).copied().unwrap_or(runs.len());
                let jb = JointBefore::between(&runs[prev_part..i], &runs[i..next_cut]);
                prev_part = i;
                part_idx += 1;
                merged_joints += 1;
                Some(jb)
            } else {
                None
            };
            let plan = list.plan_prelude(uploads, joint_before);
            if plan.is_some() {
                prelude_count += 1;
            }
            plans.push(plan);
        }
        pooled.reserve(prelude_count);
        if prelude_count > 0 {
            let mut taken = take_preludes(self, prelude_count).into_iter();
            let mut jobs: Vec<PreludeJob> = Vec::with_capacity(prelude_count);
            let mut job_index: Vec<Option<usize>> = Vec::with_capacity(runs.len());
            for plan in plans {
                if let Some(plan) = plan {
                    let (p, needs_reset) = taken.next().unwrap();
                    let idx = jobs.len();
                    jobs.push(PreludeJob {
                        plan,
                        pooled: p,
                        needs_reset,
                        out: None,
                    });
                    job_index.push(Some(idx));
                } else {
                    job_index.push(None);
                }
            }
            const WIDE_PRELUDES: usize = 4;
            if jobs.len() >= WIDE_PRELUDES {
                #[derive(Clone, Copy)]
                struct PreludeWork(*const Host, *mut PreludeJob, usize);
                // SAFETY: `self`, `runs`, and `jobs` outlive `wide_each`, which
                // waits for every worker before returning; each index `n` is
                // visited exclusively once.
                unsafe impl Send for PreludeWork {}
                unsafe impl Sync for PreludeWork {}
                let work = PreludeWork(std::ptr::from_ref(self), jobs.as_mut_ptr(), jobs.len());
                crate::shadow::wide_each(jobs.len(), move |n| {
                    let work = work;
                    debug_assert!(n < work.2);
                    // SAFETY: disjoint element `n` owned for this call.
                    let (host, job) = unsafe { (&*work.0, &mut *work.1.add(n)) };
                    job.record(host);
                });
            } else {
                for job in &mut jobs {
                    job.record(self);
                }
            }
            let mut outs: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(jobs.len());
            for job in jobs {
                outs.push(job.out);
                pooled.push(job.pooled);
            }
            for (list, slot) in runs.iter().zip(job_index) {
                firsts.push(lists.len());
                if let Some(idx) = slot {
                    if let Some(prelude) = outs[idx].take() {
                        lists.push(Some(prelude));
                    }
                }
                lists.push(list.list.cast().ok());
            }
        } else {
            for list in runs {
                firsts.push(lists.len());
                lists.push(list.list.cast().ok());
            }
        }
        batch.fill();
        stage.next("submit: the last refreshes");
        batch.flush();
        crate::watch::ask_once_end();
        split.part(split::STEPS);
        #[cfg(feature = "diagnostics")]
        let feed_finish = spans::milestone();
        stage.next("submit: copies in the card's memory");
        // Copies in the card's memory: what changed on their CPU side goes
        // up ahead of the lists.
        let card = self.card_before();
        // The sends are taken: from here on the references hold what the
        // copies in the lists put.
        for (shadow, at, bytes) in batch.placed.drain(..) {
            shadow.placed_copy(at, &bytes);
        }
        split.part(split::CARD);
        if let Some(heaps_synced) = heaps_synced {
            stage.next("submit: waiting for the heaps' records");
            let heaps_began = crate::clock::Instant::now();
            drop(heaps_synced);
            crate::port_journal::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
            // The slots that waited for a texture's host copy, before the
            // lists that may read them run.
            crate::descriptor::make_waiting();
            crate::records::before_send();
        }
        split.part(split::HEAPS);
        let prepared = crate::clock::Instant::now();
        stage.next("submit: sending");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            lists.insert(0, Some(ahead));
            lists.push(Some(behind));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        let mut texture_back_ranges = placed_sent(this_submission, runs);
        let bvh_card_ranges = bvh_writes_of(runs);
        // Before the lists go: pages they write on the card must have no
        // copy there that the write would land in.
        crate::um::residency::card_writes(&texture_back_ranges);
        if !bvh_card_ranges.is_empty() {
            crate::um::residency::card_writes(&bvh_card_ranges);
        }
        if late {
            *submitted += 1;
            #[cfg(feature = "diagnostics")]
            if let Some([front, behind]) = self.span_lists([feed_begin, feed_steps, feed_finish]) {
                lists.insert(0, Some(front));
                lists.push(Some(behind));
                firsts.iter_mut().for_each(|first| *first += 1);
            }
            // SAFETY: closed lists; the fence is ours.
            let signalled = unsafe {
                image_fence::sending(*submitted);
                if merge_joints {
                    EXECUTES[0].fetch_add(1, Ordering::Relaxed);
                    EXECUTES[1].fetch_add(merged_joints as u64, Ordering::Relaxed);
                    self.queue.ExecuteCommandLists(&lists);
                } else {
                    let cuts: Vec<usize> = parts
                        .iter()
                        .filter_map(|&n| firsts.get(n).copied())
                        .collect();
                    let ordered = cuts.windows(2).all(|w| w[0] < w[1])
                        && cuts.first().is_some_and(|&c| c > 0)
                        && cuts.last().is_some_and(|&c| c < lists.len());
                    let joints = (one_execute() && ordered)
                        .then(|| {
                            let mut prev = 0usize;
                            parts
                                .iter()
                                .enumerate()
                                .filter_map(|(idx, &n)| firsts.get(n).map(|_| (idx, n)))
                                .map(|(idx, part)| {
                                    let next_cut = parts.get(idx + 1).copied().unwrap_or(runs.len());
                                    let jb = JointBefore::between(&runs[prev..part], &runs[part..next_cut]);
                                    prev = part;
                                    joint(self, &mut pooled, jb).map(Some)
                                })
                                .collect::<Option<Vec<_>>>()
                        })
                        .flatten();
                    match joints {
                        Some(joints) => {
                            EXECUTES[0].fetch_add(1, Ordering::Relaxed);
                            EXECUTES[1].fetch_add(joints.len() as u64, Ordering::Relaxed);
                            let lists = joined(std::mem::take(&mut lists), &cuts, joints);
                            self.queue.ExecuteCommandLists(&lists);
                        }
                        None => {
                            EXECUTES[0].fetch_add(cuts.len() as u64 + 1, Ordering::Relaxed);
                            let mut from = 0;
                            for to in cuts.into_iter().chain([lists.len()]) {
                                self.queue.ExecuteCommandLists(&lists[from..to]);
                                from = to;
                            }
                        }
                    }
                }
                self.queue.Signal(&self.fence, *submitted)
            };
            if let Err(e) = signalled {
                fail(format_args!(
                    "a submission sent ahead could not be followed by a signal ({e})"
                ));
            }
            FENCE_SENT.fetch_max(*submitted, Ordering::Release);
            for list in runs {
                let (ua, uu, aa, au) = list.take_vsharp_rings_submitted();
                if (ua | uu | aa | au) != 0 {
                    crate::records::on_list_vsharp_submitted(ua, uu, aa, au, *submitted);
                }
            }
            #[cfg(feature = "diagnostics")]
            spans::sent();
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp);
            self.card_sent();
            preludes_sent(pooled, *submitted, prelude_completed(self));
            stage.next("submit: noting what is in the air");
            split.part(split::SEND);
            for list in runs {
                texture_back_ranges.extend(
                    list.deferred()
                        .texture_backs
                        .iter()
                        .map(crate::texback::Back::range),
                );
            }
            let writes = runs
                .iter()
                .flat_map(|l| l.deferred().writes.clone())
                .collect();
            SUBMISSION_US[0].fetch_add(
                (prepared - started).saturating_sub(settled).as_micros() as u64,
                Ordering::Relaxed,
            );
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let sent = Sent {
                number: this_submission,
                card,
                texture_back_ranges,
                writes,
            };
            working(was_working);
            return Some((submitted, sent));
        }
        submitting(2, runs.len());
        *submitted += 1;
        let sent_at = crate::clock::Instant::now();
        // SAFETY: closed lists; the fence and event are ours.
        unsafe {
            image_fence::sending(*submitted);
            self.queue.ExecuteCommandLists(&lists);
            EXECUTES[0].fetch_add(1, Ordering::Relaxed);
            self.card_sent();
            let signalled = self.queue.Signal(&self.fence, *submitted);
            if signalled.is_ok() {
                FENCE_SENT.fetch_max(*submitted, Ordering::Release);
                for list in runs {
                    let (ua, uu, aa, au) = list.take_vsharp_rings_submitted();
                    if (ua | uu | aa | au) != 0 {
                        crate::records::on_list_vsharp_submitted(ua, uu, aa, au, *submitted);
                    }
                }
            }
            let waited =
                signalled.and_then(|()| self.fence.SetEventOnCompletion(*submitted, self.event));
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp);
            match waited {
                Ok(()) => {
                    working(false);
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(Some(*submitted));
                    let status = WaitForSingleObject(self.event, INFINITE);
                    stood(sent_at);
                    working(true);
                    if status != WAIT_OBJECT_0 {
                        fail(format_args!("host submission wait failed ({status:?})"));
                    }
                }
                Err(e) => fail(format_args!("host submission not waited for ({e})")),
            }
        }
        // Prove completion before publishing FINISHED or recycling resources.
        let completed = unsafe { self.fence.GetCompletedValue() };
        let device_ok = unsafe { self.device.GetDeviceRemovedReason() }.is_ok();
        if !fence_completion_proven(completed, *submitted, device_ok) {
            fail(format_args!(
                "host GPU completion unproven for {} lists (target {}, completed {}, device_ok {}){}{}",
                runs.len(),
                *submitted,
                completed,
                device_ok,
                self.removal_data(runs),
                last_notes(runs)
            ));
        }
        let _ = &firsts;
        preludes_sent(pooled, *submitted, completed);
        placed_landed(this_submission);
        FINISHED.store(this_submission, Ordering::Release);
        if crate::framegen::direct() {
            crate::framegen::landed(this_submission, std::time::Instant::now());
        }
        bury(this_submission);
        let gpu = prepared.elapsed();
        SUBMISSION_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::card_waited(gpu.as_micros() as u64, || {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| {
                    l.pipelines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                })
                .collect();
            let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
            text.chars().take(1200).collect()
        });
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| {
                    l.pipelines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                })
                .collect();
            tracing::warn!(
                ms = gpu.as_millis(),
                lists = runs.len(),
                ?pipelines,
                "slow host submission"
            );
        }
        submitting(3, runs.len());
        stage.next("submit: telling the title");
        if let Some(card) = card {
            self.card_done(card);
        }
        // Nothing of this submission goes back to the title: no value
        // written when it is done. The wait for such a one is only for
        // order and for what the card still holds.
        #[cfg(feature = "diagnostics")]
        if runs.iter().all(|l| l.deferred().writes.is_empty()) {
            use crate::copystat::{C, add};
            add(C::NothingBack, 1);
            add(C::NothingBackUs, gpu.as_micros() as u64);
        }
        for list in runs {
            // Read backs first: a value written at the bottom of the pipe
            // may be what tells the title that they are there.
            read_backs(list);
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        self.log_messages();
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        working(was_working);
        None
    }

    /// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[&HostList]) -> String {
        #[cfg(feature = "diagnostics")]
        crate::gpuvm::lost(runs);
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
                && fault.PageFaultVA != 0
            {
                let va = fault.PageFaultVA;
                fault_va = Some(va);
                text.push_str(&format!("; page fault at {va:#x}"));
                for (what, head) in [
                    ("inside", fault.pHeadExistingAllocationNode),
                    ("inside freed", fault.pHeadRecentFreedAllocationNode),
                ] {
                    let mut names = Vec::new();
                    let mut node = head;
                    while let Some(n) = node.as_ref()
                        && names.len() < 8
                    {
                        let name = if n.ObjectNameW.is_null() {
                            "unnamed".to_owned()
                        } else {
                            n.ObjectNameW.to_string().unwrap_or_default()
                        };
                        names.push(format!("{name} (type {})", n.AllocationType.0));
                        node = n.pNext;
                    }
                    if !names.is_empty() {
                        text.push_str(&format!("; {what} {names:?}"));
                    }
                }
                text.push_str(&crate::shadow::near(va));
                text.push_str(&crate::descriptor::host::near_heaps(va));
                #[cfg(feature = "diagnostics")]
                text.push_str(&crate::book::at_loss(va));
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            if dred_faults() {
                return text;
            }
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    return text;
                }
            };
            // Every list's progress (done/count), in the runtime's order.
            let mut progress = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
                let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
                progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
                node = p.pNext;
            }
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            let mut plain = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = plain.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    let Some(line) = stopped_command(history, done, p.BreadcrumbCount) else {
                        plain = p.pNext;
                        continue;
                    };
                    text.push_str(&line);
                    let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                    let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                    let named = [
                        (!p.pCommandListDebugNameW.is_null())
                            .then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                        (!p.pCommandListDebugNameA.is_null()).then(|| {
                            std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast())
                                .to_string_lossy()
                                .into_owned()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_default();
                    text.push_str(&format!(" of \"{named}\""));
                    // Not one of the caller's: by the name.
                    #[cfg(feature = "diagnostics")]
                    let by_name = list_number(&named).and_then(|n| {
                        let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                        all.get(&n)
                            .map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                    });
                    #[cfg(feature = "diagnostics")]
                    let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                        let n = list_number(&named)?;
                        LIST_NOTES
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&n)?
                            .2
                            .upgrade()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    #[allow(clippy::type_complexity)]
                    let by_name: Option<(
                        Option<()>,
                        Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>,
                    )> = None;
                    #[cfg(feature = "diagnostics")]
                    let noted = run
                        .map(|r| r.notes.clone())
                        .or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                    let bound = run
                        .map(|r| r.pipelines.clone())
                        .or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                    // The k-th marker command is the k-th note.
                    #[cfg(feature = "diagnostics")]
                    let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                        let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    let markers: Vec<(u32, String)> = Vec::new();
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = fault_va;
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    }
                    #[cfg(feature = "diagnostics")]
                    if let Some(indirects) = indirects {
                        text.push_str(&indirects_around(history, done as usize, &indirects));
                    }
                    // (Without markers a list that stopped midway says what
                    // it may have been at only by what it binds.)
                    if (done == 0 || markers.is_empty())
                        && let Some(bound) = bound
                    {
                        let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
                plain = p.pNext;
            }
        }
        text
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// A host render target view of `resource`, valid until it is recorded.
    pub(crate) fn rtv(
        &self,
        resource: Option<&ID3D12Resource>,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a slot of our heap and a live resource, or none with a
        // description (a typed null view).
        unsafe {
            let mut handle = self.rtvs.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += (slot * self.rtv_size) as usize;
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }

    /// A host depth view of `resource`, valid until it is recorded.
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            let mut handle = self.dsvs.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += (slot * self.dsv_size) as usize;
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }
}

impl HostList {
    pub(crate) fn queries(&self) -> &crate::query::OnList {
        &self.queries
    }

    pub(crate) fn close(&self) {
        let _closing = crate::timeline::span("closing a host list");
        crate::query::close(self);
        // Planes noted late by a use no draw or dispatch followed: their
        // pass is `twins_to_depth`'s.
        self.plane_late
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.twins_to_depth();
        self.textures_back();
        let scratch = self
            .indirect_args
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((scratch, _)) = scratch {
            self.indirect_common(&scratch);
        }
        self.batches_common();
        self.card_budget_out();
        self.take_coming();
        #[cfg(feature = "diagnostics")]
        rtstamps::close(&self.list);
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// `work` finds, on a thread of ours, refreshes that belong at this
    /// place among the list's steps; they are there when the list is closed.
    pub(crate) fn refreshes_coming(
        &self,
        work: impl FnOnce() -> Vec<aside::Refresh> + Send + 'static,
    ) {
        self.take_coming();
        let at = self.deferred().copies.len();
        let coming = aside::begin(work);
        *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, coming));
    }

    /// The refreshes that were still to come are put among the steps.
    fn take_coming(&self) {
        let Some((at, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take()
        else {
            return;
        };
        let found = coming.wait();
        let mut deferred = self.deferred();
        let at = at.min(deferred.copies.len());
        let (placed, copies): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|(shadow, ..)| shadow.in_place());
        for (shadow, ..) in placed {
            deferred.hold_placed(shadow);
        }
        deferred.copies.splice(
            at..at,
            copies.into_iter().map(|(shadow, from, to)| {
                Step::Refresh(shadow, from as usize, (to - from) as usize)
            }),
        );
    }

    /// Only after the list's last submission finished (every one is waited
    /// for).
    pub(crate) fn reset(&self) {
        self.release_vsharp_rings();
        crate::query::reset(self);
        self.arena_uses.store(false, Ordering::Release);
        self.ran.store(
            pack_consumers(crate::waits::ALL_WORK, crate::waits::SHADERS),
            Ordering::Relaxed,
        );
        self.dirty.store(
            pack_consumers(crate::waits::ALL_WORK, crate::waits::SHADERS),
            Ordering::Relaxed,
        );
        self.tex_dirty.store(
            pack_consumers(crate::waits::ALL_WORK, crate::waits::SHADERS),
            Ordering::Relaxed,
        );
        self.rb_dirty.store(true, Ordering::Relaxed);
        self.had_copies.store(false, Ordering::Relaxed);
        self.had_rb_copies.store(false, Ordering::Relaxed);
        self.had_draws.store(false, Ordering::Relaxed);
        self.had_indexed.store(false, Ordering::Relaxed);
        self.had_indirect.store(false, Ordering::Relaxed);
        self.had_hwrt_build.store(false, Ordering::Relaxed);
        // What a list that was not closed still holds back goes with it.
        self.list.forget();
        *self.indirect_run() = None;
        #[cfg(feature = "diagnostics")]
        if crate::gpuvm::on() {
            self.gpuvm.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.changed_something();
        #[cfg(feature = "diagnostics")]
        let started = crate::clock::Instant::now();
        let _resetting = crate::timeline::span("resetting a host list");
        self._alive.used();
        *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.deferred() = Deferred::default();
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.plane_late
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pipelines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        #[cfg(feature = "diagnostics")]
        self.indirects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        #[cfg(feature = "diagnostics")]
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        {
            let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            (scratch.current, scratch.used) = (0, 0);
            // Every submission of the list has run: nothing reads its
            // scratch memory any more, and the next list to ask takes it.
            give_chunks(std::mem::take(&mut scratch.chunks));
        }
        {
            let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
            let left = std::mem::take(&mut args.1);
            let buffers = std::mem::take(&mut args.0);
            drop(args);
            if left == 0 {
                give_batch_buffers(buffers);
            }
        }
        let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = allocator_refresh(&mut allocator, &ALLOCATOR_TRIMS[0]);
        // SAFETY: the list is not executing.
        let reset = unsafe {
            (if fresh { Ok(()) } else { allocator.0.Reset() })
                .and_then(|()| self.list.Reset(&allocator.0, None))
        };
        drop(allocator);
        if let Err(e) = reset {
            fail(format_args!("a host command list did not reset ({e})"));
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::ResetNs,
            started.elapsed().as_nanos() as u64,
        );
    }

    /// Stages that ran in this list since its last wait (and may have written
    /// dirty caches).
    pub(crate) fn ran(&self, stages: u8) {
        self.ran_stages(stages, stages);
    }

    /// Stages that executed (`ran`) vs stages that may have written UAV caches
    /// (`dirty`) since the last wait. Read-only shaders set `ran` without `dirty`,
    /// allowing pure-RAW barriers to skip unnecessary stage flushes and WAR-only
    /// barriers to skip L2 invalidation.
    pub(crate) fn ran_stages(&self, ran: u8, dirty: u8) {
        if ran != 0 {
            self.ran
                .fetch_or(pack_consumers(ran, crate::waits::SHADERS), Ordering::Relaxed);
        }
        if dirty != 0 {
            let bits = pack_consumers(dirty, crate::waits::SHADERS);
            self.dirty.fetch_or(bits, Ordering::Relaxed);
            self.tex_dirty.fetch_or(bits, Ordering::Relaxed);
        }
        if (ran | dirty) & (crate::waits::COPIES | crate::waits::CLEARS) != 0 {
            self.had_copies.store(true, Ordering::Relaxed);
            self.had_rb_copies.store(true, Ordering::Relaxed);
        }
        if (ran | dirty) & crate::waits::DRAWS != 0 {
            self.had_draws.store(true, Ordering::Relaxed);
        }
        if (ran | dirty) & crate::waits::DRAWS_PIXEL != 0 {
            self.rb_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Records a pure buffer or non-renderable texture copy (never writes CB/DB).
    pub(crate) fn ran_buf_copy(&self) {
        let bits = pack_consumers(crate::waits::COPIES, crate::waits::SHADERS);
        self.ran.fetch_or(bits, Ordering::Relaxed);
        self.dirty.fetch_or(bits, Ordering::Relaxed);
        self.had_copies.store(true, Ordering::Relaxed);
    }

    /// Marks that CB/DB (`RENDER_TARGET` or `DEPTH_STENCIL_WRITE`) writes ran on this list.
    pub(crate) fn ran_rb(&self) {
        self.rb_dirty.store(true, Ordering::Relaxed);
    }

    /// Whether CB/DB (`RENDER_TARGET` or `DEPTH_STENCIL_WRITE`) writes may be unflushed.
    pub(crate) fn rb_dirty(&self) -> bool {
        self.rb_dirty.load(Ordering::Relaxed)
    }

    /// A `RENDER_TARGET`/`DEPTH_STENCIL_WRITE` memory barrier flushed CB/DB writes.
    pub(crate) fn waited_rb(&self) {
        self.rb_dirty.store(false, Ordering::Relaxed);
    }

    /// Host-owned compute pass that writes only buffers (never storage render
    /// targets): marks `ran` and `dirty` without setting `tex_dirty`.
    pub(crate) fn ran_buf_only(&self, stages: u8) {
        if stages != 0 {
            let bits = pack_consumers(stages, crate::waits::SHADERS);
            self.ran.fetch_or(bits, Ordering::Relaxed);
            self.dirty.fetch_or(bits, Ordering::Relaxed);
        }
    }

    /// An execution-only WAR barrier drained `stages` for `consumers`: clears
    /// in-flight execution for those consumers without clearing `dirty`.
    pub(crate) fn waited_exec_for(&self, stages: u8, consumers: u8) {
        self.ran
            .fetch_and(!pack_consumers(stages, consumers), Ordering::Relaxed);
    }

    /// A buffer-only memory+execution barrier drained and flushed `stages` for
    /// `consumers` into GL2 without setting RADV `l2_wb_pending` (`tex_dirty`
    /// remains set for any later texture/global barrier).
    pub(crate) fn waited_buf_mem_for(&self, stages: u8, consumers: u8) {
        let mask = !pack_consumers(stages, consumers);
        self.ran.fetch_and(mask, Ordering::Relaxed);
        self.dirty.fetch_and(mask, Ordering::Relaxed);
    }

    /// A memory+execution barrier drained and flushed `stages` for `consumers`.
    pub(crate) fn waited_mem_for(&self, stages: u8, consumers: u8) {
        let mask = !pack_consumers(stages, consumers);
        self.ran.fetch_and(mask, Ordering::Relaxed);
        self.dirty.fetch_and(mask, Ordering::Relaxed);
        self.tex_dirty.fetch_and(mask, Ordering::Relaxed);
    }

    /// A memory+execution barrier drained and flushed `stages` for all shading consumers.
    pub(crate) fn waited_mem(&self, stages: u8) {
        self.waited_mem_for(stages, crate::waits::SHADERS);
    }

    /// A full wait (`wait_for_all`) drained and flushed all work.
    #[allow(dead_code)]
    pub(crate) fn waited_all(&self) {
        self.ran.store(0, Ordering::Relaxed);
        self.dirty.store(0, Ordering::Relaxed);
        self.tex_dirty.store(0, Ordering::Relaxed);
        self.rb_dirty.store(false, Ordering::Relaxed);
    }

    /// `(ran, dirty)` stage masks since the last wait covering any stage in `consumers`.
    pub(crate) fn since_wait_for(&self, consumers: u8) -> (u8, u8) {
        (
            unpack_consumers(self.ran.load(Ordering::Relaxed), consumers),
            unpack_consumers(self.dirty.load(Ordering::Relaxed), consumers),
        )
    }

    /// Stage mask of shader writes since the last non-buffer (`GLOBAL`/`TEXTURE`) wait.
    pub(crate) fn since_tex_wait_for(&self, consumers: u8) -> u8 {
        unpack_consumers(self.tex_dirty.load(Ordering::Relaxed), consumers)
    }

    /// `(ran, dirty)` stage masks since the last full-shading wait.
    pub(crate) fn since_wait(&self) -> (u8, u8) {
        self.since_wait_for(crate::waits::SHADERS)
    }

    /// Notes the title list type this host list records for (0 direct, 2 compute).
    pub(crate) fn for_title(&self, kind: u32) {
        self.title_kind
            .store(kind.min(255) as u8, Ordering::Relaxed);
    }

    /// Whether this list recorded any copy, resolve, or clear since reset.
    pub(crate) fn had_copies(&self) -> bool {
        self.had_copies.load(Ordering::Relaxed)
    }

    /// Whether this list recorded any renderable texture copy, resolve, or twin sync since reset.
    pub(crate) fn had_rb_copies(&self) -> bool {
        self.had_rb_copies.load(Ordering::Relaxed)
    }

    /// Whether this list has pending prelude uploads, arena copies, or twin syncs.
    fn has_prelude_copies(&self) -> bool {
        self.arena_uses.load(Ordering::Relaxed)
            || !self.deferred().uploads.is_empty()
            || !self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Whether this list has depth/colour twin syncs that run in its prelude.
    fn has_twins(&self) -> bool {
        !self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Whether this list recorded any graphics draw/clear/resolve since reset.
    pub(crate) fn had_draws(&self) -> bool {
        self.had_draws.load(Ordering::Relaxed)
    }

    /// Notes that this list bound an index buffer or recorded an indexed draw.
    pub(crate) fn mark_indexed(&self) {
        self.had_indexed.store(true, Ordering::Relaxed);
    }

    /// Whether this list bound an index buffer or recorded an indexed draw since reset.
    pub(crate) fn had_indexed(&self) -> bool {
        self.had_indexed.load(Ordering::Relaxed)
    }

    /// Notes that this list recorded an indirect draw or dispatch.
    pub(crate) fn mark_indirect(&self) {
        self.had_indirect.store(true, Ordering::Relaxed);
    }

    /// Whether this list recorded any indirect execution since reset.
    #[allow(dead_code)]
    pub(crate) fn had_indirect(&self) -> bool {
        self.had_indirect.load(Ordering::Relaxed)
    }

    /// Notes that this list recorded a host HWRT acceleration-structure build or copy.
    pub(crate) fn mark_hwrt_build(&self) {
        self.had_hwrt_build.store(true, Ordering::Relaxed);
    }

    /// Whether this list recorded any host HWRT acceleration-structure build or copy since reset.
    pub(crate) fn had_hwrt_build(&self) -> bool {
        self.had_hwrt_build.load(Ordering::Relaxed)
    }

    /// Something changed in this list that bringing a draw's textures and
    /// buffers up to date depends on: a texture's state, a twin, what was
    /// refreshed.
    pub(crate) fn changed_something(&self) {
        self.epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// See [`HostList::changed_something`].
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// A title call that may record into the list or change what draws see
    /// (all but indirect executions and calls that only change what the
    /// next draw or dispatch binds, `crate::list`): an indirect execution
    /// after it joins none before it ([`crate::indirect::merge`]).
    pub(crate) fn title_call(&self) {
        self.title_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// The title calls counted so far ([`HostList::title_call`]).
    pub(crate) fn title_calls(&self) -> u64 {
        self.title_calls.load(Ordering::Relaxed)
    }

    /// The list's run of indirect executions ([`crate::indirect::merge`]).
    pub(crate) fn indirect_run(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<crate::indirect::merge::Run>> {
        self.indirect_run.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves a title texture's host copy to `wanted` (a host state) in this
    /// list: the host texture and the state it leaves, if that is a change.
    /// The list's first use of a texture records nothing: its prelude brings
    /// the texture there at submission.
    pub(crate) fn transition(
        &self,
        resource: crate::object::This,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        // SAFETY: as in `crate::resource::host_resource`; the list's states
        // hold the copy from here on.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        self.move_copy(copy, wanted).map(|before| (texture, before))
    }

    /// As [`HostList::transition`], for a host copy that outlives its title resource.
    pub(crate) fn move_copy(
        &self,
        copy: std::sync::Arc<crate::resource::HostTexture>,
        wanted: u32,
    ) -> Option<u32> {
        let wanted = legal_for(copy.flags(), wanted);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some(before)
            }
        }
    }

    /// The host texture of title texture `resource` and the state this
    /// list has it in now, if the list uses it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn state_now(
        &self,
        resource: crate::object::This,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        // SAFETY: as in `HostList::transition`.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        states
            .get(&(std::sync::Arc::as_ptr(&copy) as usize))
            .map(|s| (texture, s.1))
    }

    /// Moves host texture `copy` to `wanted` (a host state) in this list,
    /// as [`HostList::transition`] does a title resource's host copy, and
    /// records the barrier: for textures that are not a title resource's
    /// host copy (colour twins) and for the copies between the two.
    pub(crate) fn settle(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
        let wanted = legal_for(copy.flags(), wanted);
        self.changed_something();
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let before = match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy.clone()));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                (before != wanted).then_some(before)
            }
        };
        drop(states);
        if let Some(before) = before {
            let barrier = transition(
                &copy.texture,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATES(wanted as i32),
            );
            // SAFETY: an open list and a live texture.
            unsafe { self.list.ResourceBarrier(&[barrier]) };
        }
    }

    /// A use of title texture `resource` about to be recorded, if it is a
    /// depth texture with a colour twin (false if it is not): of the twin
    /// (`colour`: unordered access) or of the depth texture (depth target,
    /// clear, shader read, copy, resolve), writing it or only reading. The
    /// side used is first brought up to date: by a copy recorded here if
    /// this list wrote the other side since, by the list's prelude if the
    /// list uses the side as it finds it. The twin is left in the
    /// unordered access state; the caller moves the depth texture to the
    /// state its use needs, as for any texture. A twin still ahead when the
    /// list closes is copied then (`twins_to_depth`).
    /// shortcut: every depth target bound for a draw counts as written
    /// (also when the draw only tests), and every unordered access view a
    /// shader names as written; views a shader picks from the heap by a
    /// computed index are not seen here at all.
    pub(crate) fn twin_use(
        &self,
        resource: crate::object::This,
        colour: bool,
        write: bool,
    ) -> bool {
        self.twin_use_inner::<false>(resource, colour, write, None)
    }

    /// The caller records a full clear immediately after this use. Only
    /// admit a one-plane, one-subresource depth texture and exact live DSV.
    pub(crate) fn twin_clear(
        &self,
        resource: crate::object::This,
        texture: &ID3D12Resource,
        view: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
        flags: u32,
        depth: f32,
        count: u32,
    ) -> bool {
        self.twin_use_inner::<true>(resource, false, true, Some((texture, view, flags, depth, count)))
    }

    fn twin_use_inner<const CLEAR: bool>(
        &self,
        resource: crate::object::This,
        colour: bool,
        write: bool,
        overwrite: Option<(&ID3D12Resource, Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>, u32, f32, u32)>,
    ) -> bool {
        const UNORDERED_ACCESS: u32 = 0x8;
        // Asked for every texture a draw reads: most have no twin.
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        let side = usize::from(colour);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        // A clear of an already-current depth side needs neither admission
        // nor another copy. Preserve earlier readers and pending writes.
        if CLEAR && u.behind[0] == Some(false) {
            if u.behind[1] != Some(true) {
                u.behind[1] = Some(true);
                self.changed_something();
            }
            return true;
        }
        let was = (u.needs, u.behind, u.writing);
        // Preserve the already-current path without evaluating clear
        // admission. Only a stale or unknown side can avoid a copy.
        let overwrites = || CLEAR && overwrite.is_some_and(|(texture, view, flags, z, count)| {
            flags == 1 && count == 0 && (0.0..=1.0).contains(&z)
                && view.is_some_and(|view| texture.as_raw() == depth.texture.as_raw()
                    && twin.plane.is_none() && twin.through.is_none()
                    && full_depth_view(&unsafe { texture.GetDesc() }, view))
        });
        let copy = match u.behind[side] {
            Some(false) => false,
            Some(true) => !overwrites(),
            None => {
                if !overwrites() {
                    u.needs[side] = true;
                }
                false
            }
        };
        u.behind[side] = Some(false);
        match (write, colour) {
            // Shaders write the twin when the draw or dispatch runs: what
            // the same one reads of the depth texture is prepared before
            // (`twins_written`).
            (true, true) => u.writing = true,
            (true, false) => u.behind[1] = Some(true),
            (false, _) => {}
        }
        if was != (u.needs, u.behind, u.writing) || copy || colour {
            self.changed_something();
        }
        // The depth plane's twin is not drawn into the plane here: the pass
        // sets a pipeline and a target of ours, which a list still
        // recording the title's commands cannot take as it is. The draw or
        // dispatch being prepared records the pass once it is bound, sets
        // the title's state again and binds anew
        // (`crate::draw::State::planes_due`), so it sees the plane as
        // written. For a use that no draw or dispatch of this
        // list follows (a copy, a clear), the use sees the plane as it was
        // and the pass runs when the list closes (`twins_to_depth`).
        // Counted.
        if copy && !colour && twin.plane.is_some() {
            u.late = true;
            crate::resource::PLANES[2].fetch_add(1, Ordering::Relaxed);
            self.plane_late
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((depth.clone(), twin.clone()));
        }
        drop(twins);
        if copy {
            self.twin_copy(&depth, &twin, colour);
        } else if colour {
            self.settle(&twin.colour, UNORDERED_ACCESS);
        }
        // The depth plane's twin is written through unordered access too.
        if colour && let Some(plane) = &twin.plane {
            self.settle(plane, UNORDERED_ACCESS);
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn test_twin_clear_state(&self) -> Vec<([bool; 2], [Option<bool>; 2])> {
        self.twins.lock().unwrap_or_else(|e| e.into_inner()).values()
            .map(|u| (u.needs, u.behind)).collect()
    }

    /// The depth planes used before their pass since the last call.
    pub(crate) fn take_plane_late(&self) -> Vec<LatePlane> {
        std::mem::take(&mut *self.plane_late.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Records now the pass that draws each plane's
    /// twin into the plane (`pass_plane`), which else runs when the list
    /// closes. The pass leaves its own pipeline, heap, target, viewport,
    /// scissor and topology on the list: the caller sets the title's state
    /// again (`crate::draw::State::replay`) and binds anew before its draw
    /// or dispatch.
    pub(crate) fn planes_now(&self, late: &[LatePlane]) {
        for (depth, twin) in late {
            self.pass_plane(depth, twin);
            // Not again at the close, unless the twin is written again.
            let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(u) = twins.get_mut(&(std::sync::Arc::as_ptr(twin) as usize)) {
                u.late = false;
            }
        }
        crate::resource::PLANES[3].fetch_add(late.len() as u64, Ordering::Relaxed);
        self.changed_something();
    }

    /// Records the pass that draws the twin of the depth plane of `depth`
    /// into the plane, if `twin` has one, with the moves to the states the
    /// pass needs; the twin is left in the unordered access state. Only
    /// for a list that records nothing of the title's afterwards, or whose
    /// caller sets the title's state again (`record_plane_pass`,
    /// [`HostList::planes_now`]).
    fn pass_plane(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const DEPTH_WRITE: u32 = 0x10;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        let Some(plane) = &twin.plane else { return };
        self.settle(depth, DEPTH_WRITE);
        self.settle(plane, PIXEL_SHADER_RESOURCE);
        crate::query::outside(self, || {
            record_plane_pass(&self.list, &depth.texture, &plane.texture);
        });
        self.ran(crate::waits::DRAWS);
        self.settle(plane, UNORDERED_ACCESS);
    }

    /// Records the copy of a depth texture into its colour twin (`colour`)
    /// or of the twin into the depth texture, with the moves to the copy
    /// states. The twin is left in the unordered access state.
    fn twin_copy(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
        colour: bool,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let (from, to) = if colour {
            (depth, &twin.colour)
        } else {
            (&twin.colour, depth)
        };
        self.settle(from, COPY_SOURCE);
        self.settle(to, COPY_DEST);
        record_twin_copy(&self.list, &depth.texture, twin, colour);
        self.ran(crate::waits::COPIES);
        self.settle(&twin.colour, UNORDERED_ACCESS);
    }

    /// Before the list closes: the depth textures whose twins it wrote last
    /// are given what was written, and left readable by shaders. Shaders
    /// that pick a view from the heap by a computed index are not seen by
    /// `twin_use` and read the depth texture in lists that never name it
    /// (in a captured frame of the title no table names a shadow
    /// map for reading but the pass that fills the next one).
    fn twins_to_depth(&self) {
        const SHADER_RESOURCE: u32 = 0x40 | 0x80;
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let written: Vec<_> = twins
            .values_mut()
            .filter(|u| u.behind[0] == Some(true) || u.late)
            .map(|u| {
                // Not copied again if the list copied since the last write
                // and only the depth plane's pass is left.
                let copy = u.behind[0] == Some(true);
                u.behind[0] = Some(false);
                u.late = false;
                (u.depth.clone(), u.twin.clone(), copy)
            })
            .collect();
        drop(twins);
        for (depth, twin, copy) in &written {
            if *copy {
                self.twin_copy(depth, twin, false);
            }
            // Nothing of the title's is recorded after this: the pass may
            // leave its own pipeline and target set.
            self.pass_plane(depth, twin);
            self.settle(depth, SHADER_RESOURCE);
        }
    }

    /// A draw or dispatch being prepared writes title texture `resource`
    /// through unordered access: if it is of a kind copied back
    /// ([`crate::texback`]), the list copies it when it closes.
    pub(crate) fn texture_written(&self, resource: crate::object::This) {
        if crate::texback::wanted(resource) {
            self.register_texture_back(resource);
        }
    }

    /// A draw or clear writes title render target `resource`: if it is the
    /// phone camera's photo target ([`crate::texback::render_target_wanted`]),
    /// the list copies it when it closes. The title's CPU encodes the photo
    /// from that texture's title memory.
    pub(crate) fn render_target_written(&self, resource: crate::object::This) {
        if crate::texback::render_target_wanted(resource) {
            self.register_texture_back(resource);
        }
    }

    fn register_texture_back(&self, resource: crate::object::This) {
        let mut deferred = self.deferred();
        if !deferred
            .back_wanted
            .iter()
            .any(|target| target.owner() == resource as usize)
            && let Some(target) = crate::texback::Target::new(resource)
        {
            deferred.back_wanted.push(target);
        }
    }

    /// Before the list closes: the textures it wrote that are copied back go
    /// into read-back buffers ([`crate::texback::record`]).
    fn textures_back(&self) {
        const COPY_SOURCE: u32 = 0x800;
        let wanted = std::mem::take(&mut self.deferred().back_wanted);
        for target in wanted {
            self.settle(&target.copy, COPY_SOURCE);
            if let Some(back) = crate::texback::record(&self.list, target) {
                self.deferred().texture_backs.push(back);
            }
        }
    }

    /// The draw or dispatch just prepared is recorded: the twins it writes
    /// now hold what their depth textures lack.
    pub(crate) fn twins_written(&self) {
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        for u in twins.values_mut().filter(|u| u.writing) {
            u.writing = false;
            u.behind[0] = Some(true);
            self.changed_something();
        }
    }

    /// At submission: the list that moves each texture this list uses from
    /// its real state to the one the list starts with; the textures' real
    /// states become those the list ends with. For depth textures with a
    /// colour twin it first copies the side the list uses as it finds it
    /// from the other, if a list submitted earlier left it behind. For
    /// title-written textures refreshed on this submission (`uploads`), it
    /// records `CopyTextureRegion` right before the list runs.
    ///
    /// Phase 1 (sequential in exact submission order): updates tracked texture
    /// states, twin dirty flags, and list summary flags, returning a
    /// self-contained [`PreludePlan`] whose D3D12 command recording can run in
    /// parallel across worker threads.
    fn plan_prelude(
        &self,
        uploads: Vec<(crate::texture::PreludeUpload, (bool, u32))>,
        joint_before: Option<JointBefore>,
    ) -> Option<PreludePlan> {
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        // The copies (depth texture, twin, whether into the twin); the
        // sides are then as this list leaves them.
        let mut syncs = Vec::new();
        let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        for u in twins.values() {
            let real = u.twin.behind.load(Ordering::Relaxed);
            let mut behind = [real & 1 != 0, real & 2 != 0];
            for side in [0, 1] {
                if u.needs[side] && behind[side] {
                    syncs.push((u.depth.clone(), u.twin.clone(), side == 1));
                    behind = [false; 2];
                }
            }
            let left = [0, 1].map(|side| u.behind[side].unwrap_or(behind[side]));
            let left = u32::from(left[0]) | (u32::from(left[1]) << 1);
            u.twin.behind.store(left, Ordering::Relaxed);
        }
        drop(twins);
        // A copy runs with its textures in the copy states: each moves
        // there from its real state, and from there to the state the list
        // starts with (back to its real state if the list does not use it).
        // Pool pieces rest for `pool::REST` (5 s) after their prior resource
        // was retired and dropped, so no in-flight GPU work can overlap a
        // newly allocated pooled texture; skipping `D3D12_RESOURCE_BARRIER_TYPE_ALIASING`
        // avoids full `ALL_COMMANDS` GPU drains and RTAS-batch flushes in vkd3d
        // on every direct-queue texture upload (matching `texture::ahead`).
        // (That with `VICTORY_FIRST_UPLOAD_BARRIER=0`; else the barrier is
        // recorded, [`first_upload_barrier`].)
        let aliased = first_upload_barrier();
        let mut aliasing = Vec::new();
        let mut to_copy = Vec::new();
        let mut barriers = Vec::new();
        let mut copying: Option<std::collections::HashMap<usize, u32>> =
            (!syncs.is_empty() || !uploads.is_empty())
                .then(|| std::collections::HashMap::with_capacity(syncs.len() * 2 + uploads.len()));
        if let Some(copying) = copying.as_mut() {
            for (depth, twin, colour) in &syncs {
                let (from, to) = if *colour {
                    (depth, &twin.colour)
                } else {
                    (&twin.colour, depth)
                };
                for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                    let key = std::sync::Arc::as_ptr(texture) as usize;
                    let real = texture.state.load(Ordering::Relaxed);
                    copying.insert(key, state);
                    if real != state {
                        to_copy.push(transition(
                            &texture.texture,
                            host_state(real),
                            host_state(state),
                        ));
                        if !states.contains_key(&key) {
                            barriers.push(transition(
                                &texture.texture,
                                host_state(state),
                                host_state(real),
                            ));
                        }
                    }
                }
            }
            for (upload, (first_upload, _)) in &uploads {
                let copy = &upload.copy;
                let key = std::sync::Arc::as_ptr(copy) as usize;
                // A texture cut from a block may lie where another did: what the card
                // holds of that one is done with before the first upload into this one.
                if aliased && *first_upload {
                    aliasing.push(D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                                pResourceBefore: std::mem::ManuallyDrop::new(None),
                                // SAFETY: a borrowed pointer the barrier never releases; the
                                // texture is held by `uploads`, which the plan keeps.
                                pResourceAfter: unsafe { std::mem::transmute_copy(&copy.texture) },
                            }),
                        },
                    });
                }
                let real = copying
                    .get(&key)
                    .copied()
                    .unwrap_or_else(|| copy.state.load(Ordering::Relaxed));
                if real != COPY_DEST {
                    to_copy.push(transition(
                        &copy.texture,
                        host_state(real),
                        host_state(COPY_DEST),
                    ));
                    copying.insert(key, COPY_DEST);
                    if !states.contains_key(&key) {
                        barriers.push(transition(
                            &copy.texture,
                            host_state(COPY_DEST),
                            host_state(real),
                        ));
                    }
                } else {
                    copying.insert(key, COPY_DEST);
                }
            }
        }
        barriers.extend(states.iter().filter_map(|(key, (first, last, copy))| {
            let real = copy.state.swap(*last, Ordering::Relaxed);
            let real = copying
                .as_ref()
                .and_then(|c| c.get(key).copied())
                .unwrap_or(real);
            (real != *first)
                .then(|| transition(&copy.texture, host_state(real), host_state(*first)))
        }));
        let arena = if self.arena_uses.load(Ordering::Acquire) {
            crate::memory::card::take()
        } else {
            Vec::new()
        };
        if !syncs.is_empty() {
            self.had_draws.store(true, Ordering::Relaxed);
            self.had_rb_copies.store(true, Ordering::Relaxed);
        }
        if !syncs.is_empty() || !uploads.is_empty() || !arena.is_empty() {
            self.had_copies.store(true, Ordering::Relaxed);
        }
        if joint_before.is_none()
            && barriers.is_empty()
            && syncs.is_empty()
            && uploads.is_empty()
            && arena.is_empty()
        {
            return None;
        }
        Some(PreludePlan {
            host_list: std::ptr::from_ref(self),
            syncs,
            aliasing,
            to_copy,
            barriers,
            uploads,
            joint_before,
            arena,
        })
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        if !dred_on() {
            crate::capture::op(std::ptr::from_ref(self) as usize, what);
            return;
        }
        let started = crate::clock::Instant::now();
        let what = what();
        crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
        let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
        const UNICODE: u32 = 0;
        // SAFETY: an open list; the marker is copied when recorded.
        unsafe {
            self.list
                .SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
        };
        self.notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, range));
        crate::copystat::add(
            crate::copystat::C::NoteNs,
            started.elapsed().as_nanos() as u64,
        );
    }

    /// Whether nothing recorded since the list was opened does any work:
    /// no draw or dispatch (the first keeps its pipeline), no copy, clear,
    /// upload or resolve (they defer a step or move a texture's state), no
    /// bottom-of-pipe write. State set on the list does not count.
    pub(crate) fn untouched(&self) -> bool {
        {
            let deferred = self.deferred();
            if !(deferred.copies.is_empty()
                && deferred.uploads.is_empty()
                && deferred.kept.is_empty()
                && deferred.textures.is_empty()
                && deferred.writes.is_empty()
                && deferred.backs.is_empty()
                && deferred.texture_backs.is_empty())
            {
                return false;
            }
        }
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && self
                .twins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    /// Notes an indirect execution, while device-removed data is kept
    /// ([`indirects`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn ran_indirect(
        &self,
        pipeline: usize,
        name: &str,
        kind: u32,
        count: u32,
        user: &[u32],
    ) {
        if dred_on() || dred_light() {
            self.indirects
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .note(pipeline, name, kind, count, user);
        }
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if !pipelines.contains(name) {
            pipelines.insert(name.to_owned());
        }
    }

    /// The list binds a pipeline: it and its root signature are kept until
    /// the list is reset, and its name noted, the first time only (a kept
    /// pipeline's address names no other).
    pub(crate) fn bind_pipeline(
        &self,
        name: &str,
        pso: &ID3D12PipelineState,
        root: &ID3D12RootSignature,
    ) {
        {
            let mut deferred = self.deferred();
            if !deferred.bound.insert(pso.as_raw() as usize) {
                return;
            }
            deferred.kept.push(pso.clone().into());
            deferred.kept.push(root.clone().into());
        }
        self.used_pipeline(name);
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
        let mut deferred = self.deferred();
        COPIES_JOINED[0].fetch_add(1, Ordering::Relaxed);
        // A copy that goes on where the one recorded just before it ended,
        // source and destination both: with `join_copies` the two are one
        // step.
        if let Some(Step::Copy(d, s, n)) = deferred.copies.last_mut()
            && continues((*d, *s, *n), (dst as usize, src as usize, len))
        {
            COPIES_JOINED[1].fetch_add(1, Ordering::Relaxed);
            *n += len;
            return;
        }
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len));
        deferred.title_written();
        self.changed_something();
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len));
    }

    /// The host address of `len` bytes of scratch memory that hold the title
    /// memory at `src` as of the list's submission: one fill for every ask
    /// until the list next writes title memory.
    pub(crate) fn fill_scratch(&self, src: *const u8, len: u64) -> Option<u64> {
        let key = (src as usize, len as usize);
        let known = self.deferred().filled.get(&key).copied();
        if known.is_some() {
            return known;
        }
        let (gpu, to) = self.scratch(len)?;
        self.defer_fill(to, src, len as usize);
        self.deferred().filled.insert(key, gpu);
        Some(gpu)
    }

    /// Brings `[address, address + len)` of a copy of title memory up to
    /// date when the list is submitted (once per range until a title copy
    /// intervenes), keeping the copy alive until the list is reset. Title
    /// memory in place is only kept alive: the card reads it where it is,
    /// once its pages are shown to it.
    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        self.deferred().refresh(shadow, address, len);
    }

    /// Schedules the directory and any new by-address copies in the same
    /// order as individual refreshes. In-place unified memory copies only
    /// need lifetime retention (`hold_placed`) — their pages are requested
    /// once per frame in `memory.rs`, avoiding per-list 472+ MB bitmap scans
    /// and bogus residency heat. Empty fallback arenas (`!has_arena_pages`)
    /// are skipped until a fallback page actually lands in one.
    pub(crate) fn refresh_address_copies(
        &self,
        directory: &std::sync::Arc<crate::shadow::Shadow>,
        copies: &[std::sync::Arc<crate::shadow::Shadow>],
        arenas: &[(usize, usize)],
        has_arena_pages: bool,
    ) {
        let mut deferred = self.deferred();
        let first = deferred.address_copies.unwrap_or(0);
        if deferred.address_copies.is_none() {
            let (start, len) = directory.span();
            deferred.refresh(directory, start as usize, len as usize);
        }
        for (i, shadow) in copies.iter().enumerate().skip(first) {
            if shadow.in_place() {
                deferred.hold_placed(shadow.clone());
                continue;
            }
            if !has_arena_pages && arenas.iter().any(|&(n, _)| n == i) {
                continue;
            }
            let (start, len) = shadow.span();
            deferred.refresh(shadow, start as usize, len as usize);
        }
        deferred.address_copies = Some(copies.len());
    }

    pub(crate) fn write_page_target(&self) -> u64 {
        let mut deferred = self.deferred();
        let Deferred {
            page_writes,
            placed_writes,
            ..
        } = &mut *deferred;
        page_writes.target(placed_writes)
    }

    pub(crate) fn defer_page_write(&self, at: usize, len: usize) {
        if len != 0 {
            crate::um::lazy::want(at, len, crate::um::lazy::Who::CardWrite);
            crate::um::heat_from(at, len, crate::um::Reader::PageWrite);
            self.deferred().page_writes.add(at, len);
        }
    }

    pub(crate) fn defer_placed_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        if len == 0 {
            return;
        }
        let mut deferred = self.deferred();
        let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
        if deferred.gpu_written.insert(key) {
            crate::um::lazy::want(address, len, crate::um::lazy::Who::CardWrite);
            crate::um::heat_from(address, len, crate::um::Reader::PlacedWrite);
            deferred.placed_writes.push((address, address + len));
        }
    }

    /// Keeps a loose in-place window alive for a BVH builder read/write,
    /// reveals its lazy pages, heats the exact BVH range (`Reader::Structure`)
    /// so active TLAS/BLAS/scratch stay resident in VRAM without smearing 4 MiB
    /// of neighboring textures, and notifies `um::residency::card_writes` before
    /// submit — without entering `PLACED_WRITES`. Caches `(write_len, heat_len)`
    /// per address on the list so header probes run at most once per address.
    /// Returns the resolved `write_len`.
    pub(crate) fn defer_bvh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: u64,
        read: bool,
        write: bool,
        resolve: impl FnOnce() -> (u64, u64),
    ) -> u64 {
        let mut deferred = self.deferred();
        let (write_len, heat_len) = *deferred.bvh_lens.entry(address).or_insert_with(|| {
            let (w, h) = resolve();
            (w as usize, h as usize)
        });
        if write_len == 0 {
            return 0;
        }
        deferred.hold_placed(shadow.clone());
        let addr = address as usize;
        let key = (std::sync::Arc::as_ptr(shadow) as usize, addr, write_len);
        if read && deferred.refreshed.insert(key) {
            crate::um::lazy::want(addr, write_len, crate::um::lazy::Who::Buffer);
            if heat_len != 0 {
                crate::um::heat_from(addr, heat_len, crate::um::Reader::Structure);
            }
        }
        if write && deferred.gpu_written.insert(key) {
            crate::um::lazy::want(addr, write_len, crate::um::lazy::Who::CardWrite);
            if heat_len != 0 {
                crate::um::heat_from(addr, heat_len, crate::um::Reader::Structure);
            }
            deferred.bvh_writes.push((addr, addr + write_len));
        }
        write_len as u64
    }

    /// Once the list has run, copy the written rows from `buffer` to the
    /// title's original footprint at `dst`. The buffer lives until the list
    /// is reset.
    pub(crate) fn defer_read_back(
        &self,
        buffer: ID3D12Resource,
        dst: *mut u8,
        layout: crate::resource::ReadBackLayout,
    ) {
        self.deferred()
            .backs
            .push((buffer, dst as usize, layout));
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// A contiguous resolved occlusion range, with the same individual
    /// writes and ordering as defer_write, under a single list lock.
    pub(crate) fn defer_query_values(&self,dst:*mut u8,what:crate::queue::Written,count:u32) {
        Self::append_query_values(&mut self.deferred().writes,dst,what,count);
    }

    /// The translator has verified adjacent commands and their ranges.
    /// Preserve each individual deferred write, including overlaps.
    pub(crate) fn defer_query_ranges(&self,ranges:impl Iterator<Item=(*mut u8,crate::queue::Written,u32)>) {
        let mut deferred=self.deferred();
        // One contiguous copy for a run of singleton entries. Flush before
        // every wider resolve so overlapping write order is unchanged.
        let mut singles=[(0usize,crate::queue::Written::Value(0),8usize);64];
        let mut used=0usize;
        for (dst,what,count) in ranges {
            if count==1 {
                singles[used]=(dst as usize,what,8);
                used+=1;
                if used==singles.len() {
                    deferred.writes.extend_from_slice(&singles);
                    used=0;
                }
            } else {
                if used!=0 {
                    deferred.writes.extend_from_slice(&singles[..used]);
                    used=0;
                }
                Self::append_query_values(&mut deferred.writes,dst,what,count);
            }
        }
        if used!=0 {deferred.writes.extend_from_slice(&singles[..used]);}
    }

    fn append_query_values(writes:&mut Vec<(usize,crate::queue::Written,usize)>,dst:*mut u8,
        what:crate::queue::Written,count:u32) {
        if count==1 {
            writes.push((dst as usize,what,8));
        } else if count<=8 {
            let at=dst as usize;
            let entries:[(usize,crate::queue::Written,usize);8]=
                std::array::from_fn(|i|(at+i*8,what,8));
            writes.extend_from_slice(&entries[..count as usize]);
        } else {
            writes.extend((0..count).map(|i|(dst as usize+i as usize*8,what,8)));
        }
    }

    /// A mapped upload buffer of `size` bytes, alive until the list is
    /// reset.
    ///
    /// shortcut: one buffer per copy; pool them once uploads are frequent.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let (buffer, data) = host.shared_buffer(size)?;
        name(&buffer, || format!("list upload {size:#x}"));
        self.deferred().hold_upload(buffer.clone(), size);
        Some((buffer, data))
    }

    /// `len` bytes of upload memory (256-byte aligned) until the list is
    /// reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        let (buffer, at, data) = self.scratch_at(len)?;
        // SAFETY: a live buffer.
        Some((unsafe { buffer.GetGPUVirtualAddress() } + at, data))
    }

    /// [`HostList::scratch`]: the buffer, the offset in it and the CPU
    /// pointer.
    pub(crate) fn scratch_at(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let host = host()?;
        let mut s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        let len = len.max(1).next_multiple_of(256);
        if len > SCRATCH_CHUNK {
            let (buffer, data) = host.upload_buffer(len)?;
            name(&buffer, || format!("list scratch {len:#x}"));
            self.deferred().hold_upload(buffer.clone(), len);
            return Some((buffer, 0, data));
        }
        // The chunk in use while `len` fits in what is left of it, else the
        // next one (a list's first chunk may be a small one).
        while s.current < s.chunks.len() && s.used + len > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if s.chunks.is_empty() && len <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let chunk = take_chunk(host, size)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let (data, buffer) = (
            s.chunks[s.current].0.data,
            s.chunks[s.current].0.buffer.clone(),
        );
        let at = s.used;
        s.used += len;
        Some((buffer, at, (data + at as usize) as *mut u8))
    }

    /// The bytes of scratch chunks the list holds now (after a reset:
    /// none while lists share their chunks).
    pub(crate) fn scratch_kept(&self) -> u64 {
        let scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        scratch.chunks.iter().map(|c| c.1).sum()
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    pub(crate) fn budget(&self) -> Option<u64> {
        let (buffer, data) = self
            .budget
            .get_or_init(|| {
                let (b, d) = host()?.shared_buffer(256)?;
                Some((b, d as usize))
            })
            .as_ref()?;
        let card = self
            .card_budget
            .get_or_init(|| self.make_card_budget())
            .as_ref();
        let mut deferred = self.deferred();
        if !deferred.budget_zeroed {
            deferred.budget_zeroed = true;
            let notes = take_notes(*data);
            deferred.copies.push(Step::Host(notes, (0, 0)));
            drop(deferred);
            if let Some(card) = card {
                let copy_notes = self
                    .card_budget_initialized
                    .swap(true, Ordering::AcqRel);
                if !crate::indirect::renew_budget(self, card, buffer, copy_notes) {
                    self.zero_card_budget(card);
                }
            }
        }
        // SAFETY: a live buffer.
        Some(unsafe { card.unwrap_or(buffer).GetGPUVirtualAddress() })
    }

    /// As [`HostList::budget`], for a clamp pass of one group (`scan`):
    /// at the list's first clamp the pass renews the budget itself
    /// (`crate::indirect::renew_in_pass`), returning `(notes_gpu, copy_notes)`
    /// where `copy_notes` is `false` on a freshly placed `card_budget`. Else
    /// the budget, renewed as before.
    pub(crate) fn budget_for_pass(&self, scan: bool) -> Option<(u64, Option<(u64, bool)>)> {
        let in_pass = scan
            && crate::indirect::renew_in_pass()
            && crate::indirect::renews()
            && !self.deferred().budget_zeroed;
        if !in_pass {
            return self.budget().map(|b| (b, None));
        }
        let (buffer, data) = self
            .budget
            .get_or_init(|| {
                let (b, d) = host()?.shared_buffer(256)?;
                Some((b, d as usize))
            })
            .as_ref()?;
        let Some(card) = self
            .card_budget
            .get_or_init(|| self.make_card_budget())
            .as_ref()
        else {
            return self.budget().map(|b| (b, None));
        };
        let mut deferred = self.deferred();
        deferred.budget_zeroed = true;
        deferred.copies.push(Step::Host(take_notes(*data), (0, 0)));
        drop(deferred);
        let copy_notes = self
            .card_budget_initialized
            .swap(true, Ordering::AcqRel);
        // SAFETY: live buffers.
        unsafe {
            Some((
                card.GetGPUVirtualAddress(),
                Some((buffer.GetGPUVirtualAddress(), copy_notes)),
            ))
        }
    }

    /// The budget's words in the card's own memory ([`card_budget`]), if
    /// the list can zero them itself (`WriteBufferImmediate`).
    fn make_card_budget(&self) -> Option<ID3D12Resource> {
        self.list.cast::<ID3D12GraphicsCommandList2>().ok()?;
        // 256 bytes per list: placed together (`crate::card_pool`).
        let host = host()?;
        let buffer = crate::card_pool::buffer(&host.device, 256).or_else(|| host.uav_buffer(256))?;
        name(&buffer, || "indirect budget".to_owned());
        Some(buffer)
    }

    /// Records, before the list's first clamp, the zeroing of the card's
    /// copy of the budget: common, written as a copy, then left for
    /// unordered access until the list closes ([`HostList::card_budget_out`]).
    fn zero_card_budget(&self, card: &ID3D12Resource) {
        let Ok(list2) = self.list.cast::<ID3D12GraphicsCommandList2>() else {
            return;
        };
        // SAFETY: a live buffer.
        let at = unsafe { card.GetGPUVirtualAddress() };
        let zeros =
            [0u64, 4, 8, 12, 16, 20, 24].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                Dest: at + offset,
                Value: 0,
            });
        // SAFETY: an open list; the buffer is the list's own and in the
        // common state at the start of every recording.
        unsafe {
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list2.WriteBufferImmediate(zeros.len() as u32, zeros.as_ptr(), None);
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
    }

    /// Before the list closes, if this recording charged the card's copy
    /// of the budget: its notes on mesh records go to the mapped words
    /// (read at the next submission), and it goes back to common.
    fn card_budget_out(&self) {
        if !self.deferred().budget_zeroed || crate::indirect::renews() {
            return;
        }
        let (Some(Some(card)), Some(Some((mapped, _)))) =
            (self.card_budget.get(), self.budget.get())
        else {
            return;
        };
        // SAFETY: an open list; both buffers are the list's own. The
        // mapped one is promoted from common to the copy destination.
        unsafe {
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            self.list.CopyBufferRegion(mapped, 4, card, 4, 24);
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
    }

    /// A device-local unordered-access buffer of at least `size` bytes for
    /// clamped indirect arguments, reused across executions and resets of the
    /// list. Smaller buffers replaced mid-list stay alive until
    /// [`HostList::reset`].
    pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
        let needed = size.max(64 << 10);
        let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, cap)) = &*slot
            && *cap >= needed
        {
            return Some(buffer.clone());
        }
        let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
        let alloc = prev
            .saturating_mul(2)
            .max(needed)
            .next_multiple_of(64 << 10);
        let host = host()?;
        let buffer = crate::card_pool::buffer(&host.device, alloc).or_else(|| host.uav_buffer(alloc))?;
        name(&buffer, || format!("indirect arguments {alloc:#x}"));
        let old = slot.replace((buffer.clone(), alloc));
        drop(slot);
        if let Some((old_buf, _)) = old {
            // It ends the list common, as every scratch buffer does.
            self.indirect_common(&old_buf);
            self.keep(&old_buf);
        }
        Some(buffer)
    }

    /// Where the next batch of clamped records goes, `jobs` places of them:
    /// a device-local buffer the list keeps from recording to recording,
    /// the batch's place in it and the state the buffer is in. Every batch
    /// of a recording has a place of its own: the executions before it may
    /// still read theirs. `jobs` divides [`BATCH_SLOTS`] (a list's batches
    /// are all of one shape), so no batch is cut by the end of a buffer.
    pub(crate) fn batch_place(
        &self,
        jobs: u32,
    ) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
        use crate::indirect::batch::SLOT;
        debug_assert!(BATCH_SLOTS.is_multiple_of(jobs));
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let (buffer, i) = ((args.1 / BATCH_SLOTS) as usize, args.1 % BATCH_SLOTS);
        if buffer == args.0.len() {
            let size = u64::from(BATCH_SLOTS * SLOT);
            let made = take_batch_buffer(size)?;
            args.0.push(made);
        }
        args.1 += jobs;
        // (Its first batch finds it as the recording before left it:
        // `batches_common`.)
        let state = if i == 0 {
            D3D12_RESOURCE_STATE_COMMON
        } else {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        };
        Some((args.0[buffer].clone(), i * SLOT, state))
    }

    /// Before the list closes: the scratch buffers of the batched clamps go
    /// back to the common state, where the next recording expects them.
    fn batches_common(&self) {
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let used = std::mem::take(&mut args.1).div_ceil(BATCH_SLOTS) as usize;
        if crate::waits::precise() {
            return;
        }
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
            .iter()
            .map(|b| {
                transition(
                    b,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COMMON,
                )
            })
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list and live buffers this recording left in
            // `INDIRECT_ARGUMENT`.
            unsafe { self.list.ResourceBarrier(&barriers) };
        }
    }

    /// Moves `scratch` back to the common state if a clamp left it readable
    /// as indirect arguments ([`HostList::indirect_readable`]): where the
    /// list's first clamp expects it. Done before the list closes and before
    /// a bigger scratch buffer replaces it: one barrier per list (where
    /// there was one per indirect execution), and the list ends as it
    /// begins however it is submitted.
    fn indirect_common(&self, scratch: &ID3D12Resource) {
        {
            let mut deferred = self.deferred();
            if deferred.indirect_readable != scratch.as_raw() as usize {
                return;
            }
            deferred.indirect_readable = 0;
        }
        let barrier = transition(
            scratch,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COMMON,
        );
        // SAFETY: an open list and a live buffer this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { self.list.ResourceBarrier(&[barrier]) };
    }

    /// The state the list's indirect scratch buffer `scratch` is in at this
    /// point of the recording: indirect arguments if a clamp in this
    /// recording left it so ([`HostList::indirect_readable`]), otherwise
    /// common: the state a buffer is made in, and the one a recording
    /// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
    pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
        if self.deferred().indirect_readable == scratch.as_raw() as usize {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        } else {
            D3D12_RESOURCE_STATE_COMMON
        }
    }

    /// A clamp recorded in this list left `scratch` readable as indirect
    /// arguments. It stays so for every execution that reads it, until the
    /// next clamp moves it back to unordered access.
    pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
        self.deferred().indirect_readable = scratch.as_raw() as usize;
    }

    /// Keeps `object` until the list is reset, after its last execution:
    /// what it gives back when dropped is used again only then (the scratch
    /// memory of `crate::hwrt`'s structure builds).
    pub(crate) fn hold(&self, object: Box<dyn Send>) {
        self.deferred().held.push(object);
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.deferred().kept.push(object);
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_len(&self) -> usize {
        self.deferred().kept.len()
    }

    /// Marks `seg_mask` on the UAV (`is_uav == true`) or aside (`is_uav == false`)
    /// `VsharpRing` for this list's current recording, returning only the bits
    /// that were newly added to the unsubmitted mask.
    pub(crate) fn note_vsharp_ring(&self, is_uav: bool, seg_mask: u8) -> u8 {
        if seg_mask == 0 {
            return 0;
        }
        let (all, unsub) = if is_uav {
            (&self.uav_ring_segs, &self.uav_ring_unsub)
        } else {
            (&self.aside_ring_segs, &self.aside_ring_unsub)
        };
        all.fetch_or(seg_mask, Ordering::AcqRel);
        let prev = unsub.fetch_or(seg_mask, Ordering::AcqRel);
        seg_mask & !prev
    }

    /// Returns `(uav_all, uav_unsub, aside_all, aside_unsub)` when this list is
    /// submitted. `*_unsub` is cleared once (so re-executing a closed list does
    /// not double-decrement `unsubmitted`), while `*_all` stays set until
    /// `reset()` / `Drop` so re-execution still bumps `last_fence`.
    fn take_vsharp_rings_submitted(&self) -> (u8, u8, u8, u8) {
        let ua = self.uav_ring_segs.load(Ordering::Acquire);
        let uu = self.uav_ring_unsub.swap(0, Ordering::AcqRel);
        let aa = self.aside_ring_segs.load(Ordering::Acquire);
        let au = self.aside_ring_unsub.swap(0, Ordering::AcqRel);
        (ua, uu, aa, au)
    }

    fn release_vsharp_rings(&self) {
        let uu = self.uav_ring_unsub.swap(0, Ordering::AcqRel);
        self.uav_ring_segs.store(0, Ordering::Release);
        let au = self.aside_ring_unsub.swap(0, Ordering::AcqRel);
        self.aside_ring_segs.store(0, Ordering::Release);
        if (uu | au) != 0 {
            crate::records::release_ring_unsubmitted(uu, au);
        }
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    pub(crate) fn alias_source_changed(
        &self,
        view: &ID3D12Resource,
        source: &ID3D12Resource,
    ) -> bool {
        let source = source.as_raw() as usize;
        self.deferred()
            .texture_aliases
            .insert(view.as_raw() as usize, source)
            != Some(source)
    }

    /// Whether `key` was asked about ([`HostList::first_use`]) since the
    /// reset.
    pub(crate) fn used(&self, key: usize) -> bool {
        self.deferred().textures.contains(&key)
    }

    pub(crate) fn after_gpu(&self, work: impl Fn() + Send + 'static) {
        self.deferred().after_gpu.push(Box::new(work));
    }

    /// Runs `work` when the list is submitted, in order with its copies.
    /// `work` may write title memory (refreshes after it copy again).
    pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Run(Box::new(work)));
        deferred.title_written();
        drop(deferred);
        self.changed_something();
    }

    /// As [`HostList::defer`], for work that writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred()
            .copies
            .push(Step::Host(Box::new(work), (0, 0)));
    }

    /// Defers a BVH builder `memory::land(at)` call to submission time,
    /// coalescing consecutive addresses into a single `Step::BvhLand` batch so
    /// `MEMORY.lock()` is acquired once instead of once per address.
    pub(crate) fn defer_bvh_land(&self, at: u64) {
        let mut deferred = self.deferred();
        if let Some(Step::BvhLand(addrs)) = deferred.copies.last_mut() {
            addrs.push(at);
        } else {
            deferred.copies.push(Step::BvhLand(vec![at]));
        }
    }

    /// As [`HostList::defer_host`], for work that reads `len` bytes of title
    /// memory at `from`.
    pub(crate) fn defer_host_read(
        &self,
        from: usize,
        len: usize,
        work: impl Fn() + Send + 'static,
    ) {
        self.deferred()
            .copies
            .push(Step::Host(Box::new(work), (from, from + len)));
    }

    /// A copy or resolve this list records writes subresource `sub` (`None`:
    /// every one) of title texture `resource` on the host. Its host copy
    /// learns it at once, for the uploads asked for from here on
    /// (`crate::texture::upload_from`), and once more when this list is
    /// submitted, for the uploads of the lists submitted after it
    /// (`crate::texture::PreludeUpload::finish_refresh`). The list holds the
    /// host copy until it is reset, as it does every texture it names.
    pub(crate) fn note_gpu_written(&self, resource: crate::object::This, sub: Option<u32>) {
        if !crate::texture::keep_gpu_written() {
            return;
        }
        let Some(copy) = crate::resource::made_copy(resource) else {
            return;
        };
        let written = copy.gpu_written.record(sub);
        if written == 0 {
            return;
        }
        let mut deferred = self.deferred();
        match deferred.copied_into.last_mut() {
            // (A bake copies level after level into one texture.)
            Some((last, mask)) if std::sync::Arc::ptr_eq(last, &copy) => *mask |= written,
            _ => deferred.copied_into.push((copy, written)),
        }
    }

    /// Brings a texture's staging buffer up to date when the list is
    /// submitted and records its upload on the prelude if changed, keeping
    /// both staging and host texture alive until the list is reset.
    pub(crate) fn defer_texture(&self, upload: crate::texture::PreludeUpload) {
        self.deferred().copies.push(Step::Texture(upload));
    }

    /// The staging buffers of the uploads asked of the list so far
    /// ([`HostList::defer_texture`]), in the order they were asked for
    /// (`VICTORY_PASS_REFRESH`, `crate::texture::early`).
    pub(crate) fn deferred_textures(&self) -> Vec<std::sync::Arc<crate::texture::Staging>> {
        self.deferred()
            .copies
            .iter()
            .filter_map(|step| match step {
                Step::Texture(upload) => Some(upload.staging.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether anything waits for the list's submission: a list without is
    /// not worth sending.
    pub(crate) fn has_steps(&self) -> bool {
        !self.deferred().copies.is_empty()
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges). Returns the textures
    /// whose host copies must be uploaded on this list's prelude, paired with
    /// whether it is their first upload.
    fn run_deferred(
        &self,
        batch: &mut Batch,
        air: &[(usize, usize)],
    ) -> Vec<(crate::texture::PreludeUpload, (bool, u32))> {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        // The time and the bytes of the copies and fills, some 13,000 a
        // frame between 20,000 refreshes: summed here and added once.
        let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
        #[cfg(feature = "diagnostics")]
        let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
        let mut textures: Vec<crate::texture::PreludeUpload> = Vec::new();
        let d = self.deferred();
        for step in d.copies.iter() {
            let (started, copied) = match step {
                &Step::Copy(dst, src, len) => {
                    let started = crate::clock::Instant::now();
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    batch.fill();
                    if !batch.due.is_empty() {
                        batch.refresh_textures();
                    }
                    batch.title_written();
                    // Renderer port #7: into a heap's records, the rounds
                    // asked earlier did not see it.
                    if crate::descriptor::in_shader_heap(dst, len) {
                        crate::port_journal::prep_wrote();
                    }
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    // With the submission's one asking: the journal learns it.
                    crate::watch::wrote(dst, len);
                    // What the card holds there may be another value although
                    // ours did not change.
                    crate::shadow::send_copied(dst, len);
                    (started, len)
                }
                &Step::Fill(dst, src, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    batch.fills.push((dst, src, len));
                    bytes += len as u64;
                    continue;
                }
                Step::Placed(p) => {
                    let started = crate::clock::Instant::now();
                    if crate::descriptor::in_shader_heap(p.dst, p.len) {
                        crate::port_journal::prep_wrote();
                    }
                    let free = !p.card_only()
                        && !touches(air, p.src, p.src + p.len)
                        && !touches(air, p.dst, p.dst + p.len);
                    batch.fill();
                    if free {
                        if !batch.due.is_empty() {
                            batch.refresh_textures();
                        }
                        batch.title_written();
                    }
                    if let Some(bytes) = p.prepare(free) {
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    (started, p.len)
                }
                Step::Refresh(shadow, address, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        refreshes += 1;
                        refreshed += *len as u64;
                    }
                    batch.add(shadow, *address, *len);
                    continue;
                }
                Step::Run(work) | Step::Host(work, _) => {
                    batch.fill();
                    #[cfg(feature = "diagnostics")]
                    let started = crate::clock::Instant::now();
                    if matches!(step, Step::Run(_)) {
                        if !batch.due.is_empty() {
                            batch.refresh_textures();
                        }
                        batch.title_written();
                        // (It may write anywhere, a heap's records too.)
                        crate::port_journal::prep_wrote();
                    }
                    let _step = crate::timeline::span("a step of ours");
                    work();
                    // It wrote title memory, where is not known here: the
                    // submission's one asking ends, later refreshes ask anew.
                    if matches!(step, Step::Run(_)) {
                        crate::watch::ask_once_end();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    continue;
                }
                Step::BvhLand(addrs) => {
                    #[cfg(feature = "diagnostics")]
                    let started = crate::clock::Instant::now();
                    let _step = crate::timeline::span("a step of ours");
                    crate::memory::land_batch(addrs);
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    continue;
                }
                Step::Texture(upload) => {
                    if batch.texture_due(&upload.staging) {
                        batch.due.push(upload.staging.clone());
                    }
                    textures.push(upload.clone());
                    continue;
                }
            };
            us += started.elapsed();
            bytes += copied as u64;
        }
        drop(d);
        PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
        PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            add(C::Copies, copies);
            add(C::CopyBytes, bytes);
            add(C::Refreshes, refreshes);
            add(C::RefreshBytes, refreshed);
        }
        SPLIT[split::FILLS].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
        // Finish refreshing any textures not already refreshed in `refresh_front`
        // (or invalidated by a title write), then claim the ones whose staging
        // buffer changed so `self.prelude` uploads them on this exact submission.
        batch.refresh_textures();
        let mut uploads = Vec::new();
        for mut upload in textures {
            if let Some(first_upload) = upload.finish_refresh() {
                uploads.push((upload, first_upload));
            }
        }
        // What this list's copies and resolves write is written for the lists
        // submitted after it: their uploads leave those levels out. Told only
        // now: this list's own uploads, decided above, run on its prelude,
        // before its copies. (A list submitted again tells it again, which
        // changes nothing.)
        let this_submission = submissions().0;
        for (copy, written) in &self.deferred().copied_into {
            if let Some(first_sub) = copy.gpu_written.submit(*written) {
                copy.note_direct_upload(copy.base + first_sub, this_submission);
            }
        }
        uploads
    }
}

/// The numbers of [`HostList::epoch`].
fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A table by a copy's address.
pub(crate) type ByCopy<T> =
    std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(u64);

impl std::hash::Hasher for AddressHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_usize(usize::from(b));
        }
    }
    fn write_usize(&mut self, n: usize) {
        let h = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    fn write_u64(&mut self, n: u64) {
        self.write_usize(n as usize);
    }
    fn write_u32(&mut self, n: u32) {
        self.write_usize(n as usize);
    }
}

/// Since the last frame-rate line, nanoseconds of the submitting thread's
/// preparing, by part ([`split`]).
static SPLIT: [std::sync::atomic::AtomicU64; split::PARTS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; split::PARTS];

/// The parts of [`SPLIT`], in the order a submission goes through them.
mod split {
    /// The wait for the submission lock.
    pub(super) const LOCK: usize = 0;
    /// The wait for flights whose writes it reads.
    pub(super) const FLIGHTS: usize = 1;
    /// The heaps' records and what is swept.
    pub(super) const RECORDS: usize = 2;
    /// Finding what to ask the write watch, and the asking.
    pub(super) const FIND: usize = 3;
    pub(super) const ASK: usize = 4;
    /// The lists' steps; of them the refreshes, and the copies and fills.
    pub(super) const STEPS: usize = 5;
    pub(super) const REFRESHES: usize = 6;
    pub(super) const FILLS: usize = 7;
    /// What goes to copies in the card's memory.
    pub(super) const CARD: usize = 8;
    /// The wait for the heaps' records, at the end.
    pub(super) const HEAPS: usize = 9;
    /// The lists sent.
    pub(super) const SEND: usize = 10;
    pub(super) const PARTS: usize = 11;
}

/// Since the last frame-rate line: flushes of refreshes, their refreshes,
/// those known to copy nothing, and those done on several threads.
static FLUSHES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Counts into [`SPLIT`].
struct Split(std::cell::Cell<crate::clock::Instant>);

impl Split {
    fn begin() -> Split {
        Split(std::cell::Cell::new(crate::clock::Instant::now()))
    }

    /// Nanoseconds since the last part.
    fn so_far(&self) -> u64 {
        self.0.get().elapsed().as_nanos() as u64
    }

    /// What came since the last part was part `i`.
    fn part(&self, i: usize) {
        let now = crate::clock::Instant::now();
        SPLIT[i].fetch_add(
            (now - self.0.replace(now)).as_nanos() as u64,
            Ordering::Relaxed,
        );
    }
}

/// The split of the preparing, per frame, for the frame-rate line.
fn split_line(frames: f64) {
    let ms: Vec<f64> = SPLIT
        .iter()
        .map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames)
        .collect();
    let f: Vec<f64> = FLUSHES
        .iter()
        .map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames)
        .collect();
    tracing::info!(
        "preparing per frame, the submitting thread: {:.1} ms waiting for the submission lock, {:.1} waiting for \
         flights, {:.1} the heaps' records and what is swept, {:.1} asking the write watch ({:.1} of them finding \
         what to ask), {:.1} in the lists' steps (refreshes {:.1} in {:.0} flushes of {:.0}, {:.0} of them known to \
         copy nothing, {:.0} on several threads; copies and fills {:.1}, the refreshes before copies among them), \
         {:.1} for copies in the card's memory, {:.1} waiting for the heaps' records, {:.1} sending the lists",
        ms[split::LOCK],
        ms[split::FLIGHTS],
        ms[split::RECORDS],
        ms[split::ASK],
        ms[split::FIND],
        ms[split::STEPS],
        ms[split::REFRESHES],
        f[0],
        f[1],
        f[2],
        f[3],
        ms[split::FILLS],
        ms[split::CARD],
        ms[split::HEAPS],
        ms[split::SEND],
    );
    #[cfg(feature = "diagnostics")]
    {
        let a: Vec<f64> = crate::watch::asks()
            .iter()
            .map(|&n| n as f64 / frames)
            .collect();
        let h: Vec<f64> = crate::draw::HEAP_SPLIT
            .iter()
            .map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames)
            .collect();
        let s: Vec<f64> = crate::shadow::send_stats()
            .iter()
            .map(|&n| n as f64 / frames)
            .collect();
        tracing::info!(
            "asking about title memory per frame, all threads: {:.0} kernel askings over {:.0} MB ({:.1} ms, {:.0} pages of 4 KiB found \
             written, {:.0} askings refused); {:.0} questions about holes; view ranges: {:.0} answered by their \
             bits, {:.0} by the guards whole, {:.0} block by block; {:.0} blocks made read-only, {:.0} opened by ourselves; {:.1} ms \
             waiting for the guards, {:.1} ms changing protections; pages taken for the card: {:.1} MB compared, {:.1} MB of them \
             as they were, {:.1} MB to go up in {:.0} runs",
            a[0],
            a[1] / 1024.0,
            a[11] / 1e6,
            a[12],
            a[10],
            a[9],
            a[2],
            a[3],
            a[4],
            a[5],
            a[6],
            a[7] / 1e6,
            a[8] / 1e6,
            s[0] / 1048576.0,
            s[1] / 1048576.0,
            s[2] / 1048576.0,
            s[3],
        );
        tracing::info!(
            "the pass over the heap's views per frame: {:.1} ms looking at slots, {:.1} their copies' spans and refreshes, {:.1} textures; the \
             first two beside the recording, {:.1} ms waited for at the lists' close",
            h[0],
            h[1],
            h[2],
            aside::WAITED.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames,
        );
    }
}

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
struct Batch {
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be.
    textures: std::collections::HashSet<usize>,
    /// Those due ([`Batch::refresh_textures`]).
    due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes).
    fills: Vec<(usize, usize, usize)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_front`]).
    ahead: ByCopy<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    front: bool,
}

/// Per copy (by address) what is refreshed in front of a submission's steps:
/// the span of its refreshes (copy, from, to), in the order the copies first
/// come.
fn front_spans(steps: impl Iterator<Item = (usize, usize, usize)>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut last = usize::MAX;
    for (copy, from, to) in steps {
        // (Most come several times on end.)
        let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
            last
        } else {
            *at.entry(copy).or_insert_with(|| {
                spans.push((copy, usize::MAX, 0));
                spans.len() - 1
            })
        };
        last = i;
        let span = &mut spans[i];
        (span.1, span.2) = (span.1.min(from), span.2.max(to));
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// Steps of a submission's lists from which [`Batch::refresh_front`] makes
/// each list's part beside the submitting thread (renderer port #6).
const WIDE_PLAN_STEPS: usize = 4096;

/// One list's part of [`front_spans`] (renderer port #6, [`list_front`]).
#[derive(Default)]
struct ListFront {
    /// The copies it refreshes, in the order of their first touch, each with
    /// the span its refreshes cover: what [`join_fronts`] takes.
    copies: Vec<(usize, usize, usize)>,
    /// A copy the list refreshes, by address.
    shadows: Vec<(usize, std::sync::Arc<crate::shadow::Shadow>)>,
    /// The textures to bring up to date, in order.
    textures: Vec<std::sync::Arc<crate::texture::Staging>>,
}

/// A list's part of [`front_spans`] ([`ListFront`]).
fn list_front(steps: &[Step]) -> ListFront {
    let mut shadows: Vec<(usize, std::sync::Arc<crate::shadow::Shadow>)> = Vec::new();
    let mut staged: Vec<std::sync::Arc<crate::texture::Staging>> = Vec::new();
    let mut refreshed: ByCopy<()> = ByCopy::default();
    let touches = steps.iter().filter_map(|step| match step {
        Step::Refresh(shadow, from, len) => {
            let key = std::sync::Arc::as_ptr(shadow) as usize;
            if refreshed.insert(key, ()).is_none() {
                shadows.push((key, shadow.clone()));
            }
            Some((key, *from, *from + *len))
        }
        Step::Texture(upload) => {
            staged.push(upload.staging.clone());
            None
        }
        _ => None,
    });
    let copies = front_spans(touches);
    ListFront {
        copies,
        shadows,
        textures: staged,
    }
}

/// [`front_spans`] of the lists whose parts are `fronts`, with their copies.
fn join_fronts<'a>(
    fronts: impl Iterator<Item = &'a ListFront> + Clone,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let mut shadows: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
    for front in fronts.clone() {
        for (key, shadow) in &front.shadows {
            shadows.entry(*key).or_insert_with(|| shadow.clone());
        }
    }
    front_spans(fronts.flat_map(|f| f.copies.iter().copied()))
        .into_iter()
        .filter_map(|(key, from, to)| Some((shadows.remove(&key)?, from, to)))
        .collect()
}

#[cfg(test)]
mod front_spans_tests {
    use super::front_spans;

    #[test]
    fn a_copy_is_refreshed_once_over_all_its_refreshes() {
        let found =
            front_spans([(1, 10, 20), (1, 12, 25), (2, 0, 5), (1, 30, 40), (3, 7, 7)].into_iter());
        assert_eq!(found, [(1, 10, 40), (2, 0, 5)]);
    }
}

impl Batch {
    fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if self
            .ahead
            .get(&key)
            .is_some_and(|&(from, to)| from <= address && end <= to)
        {
            return;
        }
        match self.index.get(&key) {
            Some(&at) => {
                let r = &mut self.refreshes[at];
                (r.1, r.2) = (r.1.min(address), r.2.max(end));
            }
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
            }
        }
    }

    /// Brings `[from, to)` of a copy up to date, timed.
    fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        let started = crate::clock::Instant::now();
        let _one = crate::timeline::span("a copy's refresh");
        let copied = shadow.update(from, to - from);
        let us = started.elapsed().as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::range(from, to - from, us, 0);
        PREPARING[0].fetch_add(us, Ordering::Relaxed);
        PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed).
    fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.textures
            .insert(std::sync::Arc::as_ptr(staging) as *const () as usize)
    }

    /// Before a step that writes title memory: pending refreshes are done
    /// first, and textures are checked again after it.
    fn title_written(&mut self) {
        self.flush();
        self.ahead.clear();
        self.textures.clear();
    }

    /// Before the steps of `runs`: the copies they refresh are brought up to
    /// date, each once, and their textures.
    fn refresh_front(&mut self, runs: &[&HostList]) {
        let mut planning = crate::timeline::span("refreshes in front: the steps gathered");
        let mut due = Vec::new();
        // Renderer port #6: each list's part made on the threads beside, and
        // joined here in order (`list_front`, `join_fronts`): one submission
        // a frame has most of the frame's steps, 3-6 ms of this alone (run
        // guard-4).
        let steps: usize = runs.iter().map(|list| list.deferred().copies.len()).sum();
        if runs.len() >= 2 && steps >= WIDE_PLAN_STEPS {
            #[derive(Clone, Copy)]
            struct Lists(*const *const HostList, usize);
            // SAFETY: the lists outlive the call, which waits for every job.
            unsafe impl Send for Lists {}
            unsafe impl Sync for Lists {}
            let lists: Vec<*const HostList> =
                runs.iter().map(|&list| std::ptr::from_ref(list)).collect();
            let at = Lists(lists.as_ptr(), lists.len());
            let fronts: std::sync::Arc<Vec<std::sync::Mutex<Option<ListFront>>>> =
                std::sync::Arc::new(
                    (0..runs.len())
                        .map(|_| std::sync::Mutex::new(None))
                        .collect(),
                );
            let out = fronts.clone();
            crate::shadow::wide_each(runs.len(), move |n| {
                let at = at;
                // SAFETY: as above; a list's deferred steps are behind its lock.
                let list = unsafe { &**at.0.add(n) };
                debug_assert!(n < at.1);
                let front = list_front(&list.deferred().copies);
                *out[n].lock().unwrap_or_else(|e| e.into_inner()) = Some(front);
            });
            drop(lists);
            planning.next("refreshes in front: the spans");
            let fronts: Vec<ListFront> = fronts
                .iter()
                .map(|m| {
                    m.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_default()
                })
                .collect();
            for front in &fronts {
                for staging in &front.textures {
                    if self.texture_due(staging) {
                        due.push(staging.clone());
                    }
                }
            }
            let spans = join_fronts(fronts.iter());
            self.refresh_spans(spans, due, planning);
            return;
        }
        let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
        let mut touches = Vec::new();
        for list in runs {
            let mut last = 0;
            for step in &list.deferred().copies {
                match step {
                    Step::Refresh(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        if key != last {
                            copies.entry(key).or_insert_with(|| shadow.clone());
                            last = key;
                        }
                        touches.push((key, *at, *at + *len));
                    }
                    Step::Texture(upload) => {
                        if self.texture_due(&upload.staging) {
                            due.push(upload.staging.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        planning.next("refreshes in front: the spans");
        let spans: Vec<_> = front_spans(touches.into_iter())
            .into_iter()
            .filter_map(|(key, from, to)| Some((copies.remove(&key)?, from, to)))
            .collect();
        self.refresh_spans(spans, due, planning);
    }

    /// The rest of [`Batch::refresh_front`]: `spans` brought up to date in
    /// front, and the textures `due`.
    fn refresh_spans(
        &mut self,
        spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
        due: Vec<std::sync::Arc<crate::texture::Staging>>,
        planning: crate::timeline::Span,
    ) {
        planning.end();
        self.front = true;
        for (shadow, from, to) in &spans {
            self.ahead
                .insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(spans.len() as u64, Ordering::Relaxed);
        let _flush = crate::timeline::span("refreshes of copies");
        let started = crate::clock::Instant::now();
        let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
        // Those known to copy nothing are said so here, unless they are very
        // many: then beside the others.
        const FEW: usize = 256;
        let mut spans = spans;
        // (Renderer port #6: on the threads beside, whatever their number.)
        let many = spans.len() > FEW || spans.len() + due.len() >= 4;
        if !many {
            let _known = crate::timeline::span("refreshes in front: those known to copy nothing");
            let all = spans.len();
            spans.retain(|(shadow, from, to)| !shadow.nothing_new(*from, *to - *from));
            FLUSHES[2].fetch_add((all - spans.len()) as u64, Ordering::Relaxed);
        }
        let ahead = spans.len() > 1;
        if ahead {
            let ranges: Vec<(usize, usize)> = spans
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            crate::watch::ask_ahead(&ranges);
        }
        FLUSHES[3].fetch_add(spans.len() as u64, Ordering::Relaxed);
        crate::shadow::wide_each(spans.len() + due.len(), move |i| {
            // The textures first: they are the longer pieces.
            let Some(i) = i.checked_sub(due.len()) else {
                due[i].refresh();
                return;
            };
            let (shadow, from, to) = &spans[i];
            if many && shadow.nothing_new(*from, *to - *from) {
                FLUSHES[2].fetch_add(1, Ordering::Relaxed);
                return;
            }
            Self::update(shadow, *from, *to);
        });
        if ahead {
            crate::watch::ask_ahead_done();
        }
        // The time counted is the time it took, not the threads' sum.
        let took = started.elapsed().as_micros() as u64;
        let summed = [0, 2]
            .map(|i| PREPARING[i].load(Ordering::Relaxed))
            .iter()
            .zip(before)
            .map(|(now, was)| now.saturating_sub(was))
            .collect::<Vec<_>>();
        PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
        PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
        PREPARING[0].fetch_add(took, Ordering::Relaxed);
        SPLIT[split::REFRESHES].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// The fills noted are done.
    fn fill(&mut self) {
        // Below this many the threads cost more than they save.
        const FEW: usize = 96;
        const PART: usize = 64;
        if self.fills.is_empty() {
            return;
        }
        let started = crate::clock::Instant::now();
        if self.fills.len() < FEW {
            for (dst, src, len) in self.fills.drain(..) {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        } else {
            let fills = std::mem::take(&mut self.fills);
            crate::shadow::wide_each(fills.len().div_ceil(PART), move |i| {
                for &(dst, src, len) in fills.iter().skip(i * PART).take(PART) {
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
        }
        let took = started.elapsed();
        PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        SPLIT[split::FILLS].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The textures due are brought up to date.
    fn refresh_textures(&mut self) {
        if self.due.len() < 2 {
            self.due.drain(..).for_each(|staging| staging.refresh());
            return;
        }
        let _textures = crate::timeline::span("textures brought up to date");
        // The time counted is the time it took, not the threads' sum.
        let started = crate::clock::Instant::now();
        let before = PREPARING[2].load(Ordering::Relaxed);
        let due = std::mem::take(&mut self.due);
        crate::shadow::wide_each(due.len(), move |i| due[i].refresh());
        let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[2].fetch_sub(
            summed.saturating_sub(started.elapsed().as_micros() as u64),
            Ordering::Relaxed,
        );
    }

    fn flush(&mut self) {
        self.refresh_textures();
        self.index.clear();
        if self.refreshes.is_empty() {
            return;
        }
        let (began, all) = (crate::clock::Instant::now(), self.refreshes.len());
        let _flush = crate::timeline::span("refreshes of copies");
        self.flush_all();
        SPLIT[split::REFRESHES].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    }

    fn flush_all(&mut self) {
        // Most of a flush's copies are as they were: they are told so here,
        // from what the submission's asking found, before anything is asked
        // and any thread woken. (Thousands of them, the heap's buffer views
        // once a frame: on the threads, below.)
        const FEW: usize = 256;
        // Renderer port #6: looked at on the threads beside, below.
        let beside = self.refreshes.len() >= 4;
        if self.refreshes.len() <= FEW && !beside {
            let started = crate::clock::Instant::now();
            let all = self.refreshes.len();
            self.refreshes
                .retain(|(shadow, from, to)| !shadow.nothing_new(*from, *to - *from));
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            FLUSHES[2].fetch_add((all - self.refreshes.len()) as u64, Ordering::Relaxed);
        }
        // One write-watch asking for the copies that lie close together,
        // not one per copy.
        let ahead = self.refreshes.len() > 1;
        if ahead {
            let started = crate::clock::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            crate::watch::ask_ahead(&ranges);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if self.refreshes.len() >= 4 {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = crate::clock::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
            {
                // A number to a free thread, not a job to each copy.
                let refreshes = std::mem::take(&mut self.refreshes);
                crate::shadow::wide_each(refreshes.len(), move |i| {
                    let (shadow, from, to) = &refreshes[i];
                    if (refreshes.len() > FEW || beside) && shadow.nothing_new(*from, *to - *from) {
                        FLUSHES[2].fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    Self::update(shadow, *from, *to);
                });
            }
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(
                summed.saturating_sub(started.elapsed().as_micros() as u64),
                Ordering::Relaxed,
            );
        } else {
            for (shadow, from, to) in self.refreshes.drain(..) {
                Self::update(&shadow, from, to);
            }
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
#[track_caller]
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    if len == 0 {
        return;
    }
    // A title destination that is not all mapped is left alone. Asking
    // Windows first (`VirtualQuery`) walks the page tables to the end of
    // the destination's region: in the title's big blocks that is
    // milliseconds a copy, and it was a seventh of the submitting thread's
    // time in gameplay (run 60: 71 of 500 looks). The kernel's copy below
    // says the same when it fails, so the question is only asked then.
    if title_dst {
        // The kernel writes the destination: it must not be guarded.
        crate::watch::writing(dst as usize, len);
    }
    #[cfg(feature = "diagnostics")]
    let moved = crate::clock::Instant::now();
    let whole = read(src, dst, len);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::MoveUs,
        moved.elapsed().as_micros() as u64,
    );
    if whole {
        if title_dst {
            crate::inplace::texture_write(dst as usize, len, "copy");
        }
        return;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !crate::texture::committed(dst, len) {
        crate::watch::lost("a copy of the title's", dst as usize, len);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    let sparse = crate::clock::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len);
    }
    FALLBACK_LONGEST_US.fetch_max(sparse.elapsed().as_micros() as u64, Ordering::Relaxed);
    if title_dst {
        crate::inplace::texture_write(dst as usize, len, "copy");
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::SparseUs,
        sparse.elapsed().as_micros() as u64,
    );
}

/// Since the last frame line, the longest a copy of title memory took to
/// read on piece by piece after its first read failed ([`copy_mapped`]), in
/// microseconds.
pub(crate) static FALLBACK_LONGEST_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let mut remaining = len - offset;
        if crate::um::lazy::touches(at as usize, remaining) {
            let (piece, n) = crate::um::lazy::run(at as usize, remaining);
            match piece {
                crate::um::lazy::Piece::Through(_) => {
                    if !read(at, to, n) {
                        read_pieces(at, to, n);
                    }
                    offset += n;
                    continue;
                }
                crate::um::lazy::Piece::Hole => {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    unsafe { to.write_bytes(0, n) };
                    offset += n;
                    continue;
                }
                crate::um::lazy::Piece::Plain => remaining = n,
            }
        }
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize)
            .saturating_add(info.RegionSize)
            .saturating_sub(at as usize)
            .min(remaining);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, remaining);
            offset += remaining;
            continue;
        }
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read(at, to, n) {
            // A mapping may change between query and read.
            read_pieces(at, to, n);
        }
        offset += n;
    }
}

fn read_pieces(src: *const u8, dst: *mut u8, len: usize) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read(at as *const u8, to, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read(at as *const u8, to, n) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    zero(to, n);
                }
            });
        }
    });
}

/// Zeros at `to`, in one 4 KiB page or two. It may be title memory (the
/// destination of a title's copy), which can go between the question whether
/// it is there and this.
fn zero(to: *mut u8, n: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    if n <= ZEROS.len() && crate::safecopy::on() {
        // SAFETY: a destination that is not there fails the copy.
        if !unsafe { crate::safecopy::copy(to, ZEROS.as_ptr(), n) } {
            crate::watch::lost("zeros", to as usize, n);
        }
        return;
    }
    // SAFETY: inside the destination, which is mapped.
    unsafe { to.write_bytes(0, n) };
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
#[track_caller]
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    let ok = read(src, dst.as_mut_ptr(), dst.len());
    ok
}

/// Reads what is there of the `dst.len()` bytes of title memory at `src`,
/// zeros for the rest; returns how many bytes were there. Safe while the
/// runtime remaps title memory (the kernel, or a copy that takes the fault,
/// reads). What the runtime's record says is mapped is read in one go each,
/// and by pieces where that fails; memory it has no record of by pieces.
#[track_caller]
pub(crate) fn read_there(src: *const u8, dst: &mut [u8]) -> usize {
    dst.fill(0);
    let (start, len) = (src as usize, dst.len());
    let mut got = 0;
    let mut runs = crate::inplace::shown_runs(start, len);
    if runs.is_empty() {
        runs.push((start, len));
    }
    for (at, n) in runs {
        let piece = &mut dst[at - start..at - start + n];
        if read_into(at as *const u8, piece) {
            got += n;
            continue;
        }
        // (What failed may have written its first pages.)
        piece.fill(0);
        for_pieces(at, n, 64 << 10, |from, n| {
            let piece = &mut dst[from - start..from - start + n];
            if read_into(from as *const u8, piece) {
                got += n;
                return;
            }
            piece.fill(0);
            for_pieces(from, n, 4 << 10, |from, n| {
                let piece = &mut dst[from - start..from - start + n];
                if read_into(from as *const u8, piece) {
                    got += n;
                } else {
                    piece.fill(0);
                }
            });
        });
    }
    got
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _cost = crate::texture::cost(1);
    #[cfg(feature = "diagnostics")]
    let _cpu = crate::texture::read_profile(src as usize, len);
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if crate::safecopy::on() {
        // SAFETY: the destination is mapped writable memory of `len` bytes;
        // a source page that is not there fails the copy.
        if len >= 64 && crate::um::touches_card(src as usize, len) {
            let whole = unsafe { crate::safecopy::read_wc(dst, src, len) };
            if whole {
                crate::um::VRAM_READ.fetch_add(len as u64, Ordering::Relaxed);
            }
            return whole;
        }
        return unsafe { crate::safecopy::copy(dst, src, len) };
    }
    let mut done = 0;
    // SAFETY: the destination is mapped writable memory of `len` bytes; the
    // kernel checks the source.
    unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) != 0 }
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

impl Host {
    /// A buffer in the upload heap, mapped for writing.
    /// A buffer of `size` bytes the card writes and we read (a read back),
    /// in the state copies into it need.
    pub(crate) fn read_back_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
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
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a read-back buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
        };
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no read-back buffer");
                None
            }
        }
    }

    pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        self.upload_in(size, false)
    }

    /// A texture's row-major COPY_SOURCE is streamed once. On a discrete card
    /// generic UPLOAD can be promoted to ReBAR alongside the sampled texture.
    /// Keep only this temporary source in coherent host RAM; frequently fetched
    /// constants, descriptors and geometry still use their normal heap.
    pub(crate) fn texture_staging(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if let Some(b) = self.upload_in(size, true) {
            return Some(b);
        }
        self.upload_buffer(size)
    }

    fn upload_in(&self, size: u64, host_stage: bool) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        let heap = if host_stage {
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
            }
        } else {
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            }
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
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
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "an upload buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, size, "no upload buffer");
                None
            }
        }
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

/// Whether the title was told HDR is on (`VICTORY_HDR=1`, as in
/// `victory_hle`'s display module): a 10-bit swap chain then presents
/// HDR10 (PQ, BT.2020), a half-float one scRGB.
pub(crate) fn hdr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HDR").is_some_and(|v| v == "1"))
}

/// The most nits the title was told the display shows (`VICTORY_HDR_NITS`,
/// finite and above 0: the same rule the title's side uses).
pub(crate) fn hdr_nits() -> f32 {
    std::env::var("VICTORY_HDR_NITS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1000.0)
}

/// The colour space a swap chain of `format` presents in with [`hdr`].
fn hdr_space(format: DXGI_FORMAT) -> Option<DXGI_COLOR_SPACE_TYPE> {
    if !hdr() {
        return None;
    }
    match format {
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709),
        _ => None,
    }
}

/// With [`hdr`]: the swap chain told its colour space and the display's
/// luminance, for buffers of `format`. Says what it did.
fn set_hdr_space(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    if !hdr() {
        return;
    }
    let Some(space) = hdr_space(format) else {
        tracing::warn!(
            format = format.0,
            "VICTORY_HDR=1, but the title presents in an SDR format: presented as SDR"
        );
        return;
    };
    // SAFETY: our live swap chain; plain queries and settings.
    unsafe {
        let support = swap_chain.CheckColorSpaceSupport(space).unwrap_or(0);
        if support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 == 0 {
            tracing::warn!(
                space = space.0,
                support,
                "HDR: the swap chain cannot present this colour space (it needs an HDR-capable \
                 surface, e.g. VICTORY_WAYLAND=1 on an HDR desktop or gamescope --hdr-enabled): \
                 presented as SDR"
            );
            return;
        }
        if let Err(e) = swap_chain.SetColorSpace1(space) {
            tracing::warn!(error = %e, space = space.0, "HDR: colour space not set");
            return;
        }
        let nits = hdr_nits();
        if let Ok(four) = windows::core::Interface::cast::<IDXGISwapChain4>(swap_chain) {
            // BT.2020 primaries and D65, in units of 0.00002; luminance in
            // nits (most) and 0.0001 nits (least).
            let meta = DXGI_HDR_METADATA_HDR10 {
                RedPrimary: [35400, 14600],
                GreenPrimary: [8500, 39850],
                BluePrimary: [6550, 2300],
                WhitePoint: [15635, 16450],
                MaxMasteringLuminance: nits as u32,
                MinMasteringLuminance: 1,
                MaxContentLightLevel: nits as u16,
                MaxFrameAverageLightLevel: nits as u16,
            };
            // SAFETY: the bytes of a plain C struct, alive for the call.
            let bytes = std::slice::from_raw_parts(
                (&raw const meta).cast::<u8>(),
                size_of::<DXGI_HDR_METADATA_HDR10>(),
            );
            let _ = four.SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, Some(bytes));
        }
        tracing::info!(
            space = space.0,
            format = format.0,
            nits,
            "HDR: the swap chain presents in HDR (VICTORY_HDR=1)"
        );
    }
}

const BUFFERS: u32 = 3;
// Pacing comes from the present's place in the stream; at 1 the compositor's throttling of a hidden window blocks the sender.
const DIRECT_SYNC_INTERVAL: u32 = 0;

/// Pace each non-framegen `Present` against the prior presented frame's GPU
/// landing (`VICTORY_PRESENT_PACE=0` disables; on by default). Keeps one full
/// frame queued ahead on the GPU (zero GPU idle bubble) while stopping
/// `victory-submit` from bursting two frames back-to-back into `Present(0, 0)`
/// and stalling for 2x GPU frame time on the next fence (the 2x sawtooth comb).
fn present_pace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_PACE").is_none_or(|v| v != "0"))
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    copy: HostList,
    /// With presents sent ahead ([`Flight`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    ahead: Vec<(HostList, u64, Option<crate::framegen::Inputs>)>,
    /// Submission fence of the previous real presented frame, for 1-frame-in-flight
    /// present pacing after submitting the current frame's copy list.
    prev_present_flown: u64,
    hwnd: HWND,
    meter: Meter,
    /// Composes a second presented plane over the first ([`crate::compose`]).
    composer: Option<crate::compose::Composer>,
    /// Draws the frame with black bars when the window is another shape
    /// ([`crate::pillarbox`]).
    scaler: Option<crate::pillarbox::Scaler>,
    panel: panel::Panel,
    framegen: Option<crate::framegen::Presentation>,
    direct: Option<crate::framegen::Presentation>,
    /// Four views per present list.
    direct_composer: Option<crate::compose::Composer>,
    direct_composer_failed: bool,
    /// Lists copying the real frame to the back buffer, with the submission each last flew in.
    direct_copies: Vec<(HostList, u64)>,
    /// The frame whose real image waits for its present.
    deferred: Option<u64>,
    present_timing: crate::framegen::PresentTiming,
}

/// The frame rate, shown in the window's caption every second and logged every
/// few seconds. Makes the frame meter's lines of every 5 s: on a thread of ours
/// ("victory-meter"), so presenting goes on. Their counters are taken a moment
/// later than the frames they are divided by; they are only logged. Never
/// waits: the thread takes them in order.
fn meter_lines(lines: impl FnOnce() + Send + 'static) {
    type Lines = Box<dyn FnOnce() + Send>;
    static TO: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Lines>>>> = OnceLock::new();
    let to = TO.get_or_init(|| {
        let (to, from) = std::sync::mpsc::channel::<Lines>();
        std::thread::Builder::new()
            .name("victory-meter".into())
            .spawn(move || {
                crate::cores::pin_background_worker("victory-meter");
                crate::cores::set_background_priority(true);
                for lines in from {
                    lines();
                }
            })
            .ok()
            .map(|_| Mutex::new(to))
    });
    match to {
        Some(to) => {
            let lines: Lines = Box::new(lines);
            if let Err(back) = to.lock().unwrap_or_else(|e| e.into_inner()).send(lines) {
                (back.0)();
            }
        }
        None => lines(),
    }
}

struct Meter {
    last_present: windows::core::HRESULT,
    /// A covered window's frames count too (`VICTORY_METER_OCCLUDED=1`).
    occluded: bool,
    since: crate::clock::Instant,
    frames: u32,
    /// Frames since the last 5 s lines: what their counters, taken every
    /// 5 s, are per frame of.
    five_frames: u64,
    drawn: u64,
    logged: crate::clock::Instant,
    /// When the frame before was counted, and the lengths of the frames
    /// since the last frame-rate line.
    last_frame: crate::clock::Instant,
    lengths: FrameLengths,
    /// The caption the window had, once read.
    caption: Option<Vec<u16>>,
}

impl Meter {
    fn new() -> Self {
        let now = crate::clock::Instant::now();
        Meter {
            last_present: windows::Win32::Foundation::S_OK,
            occluded: crate::switch::on("VICTORY_METER_OCCLUDED"),
            since: now,
            frames: 0,
            five_frames: 0,
            drawn: crate::draw::drawn(),
            logged: now,
            last_frame: now,
            lengths: FrameLengths::default(),
            caption: None,
        }
    }

    /// Whether the next frame counted makes the frame-rate line.
    fn line_due(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(1)
    }

    /// Record a frame once the swap chain has accepted it. A frame the swap
    /// chain did not show because the window is covered is made like any
    /// other: it counts for the meter's lines when asked (for timing runs
    /// behind other windows), and is still not a shown one.
    fn record_present(&mut self, hwnd: HWND, status: windows::core::HRESULT) -> bool {
        use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, S_OK};
        if status != S_OK && status != self.last_present {
            tracing::warn!(?status, "swap chain did not present the frame");
        }
        self.last_present = status;
        if status != S_OK {
            if self.occluded && status == DXGI_STATUS_OCCLUDED {
                self.frame(hwnd);
            }
            return false;
        }
        self.frame(hwnd);
        true
    }

    /// Counts a presented frame.
    fn frame(&mut self, hwnd: HWND) {
        crate::texture::action_memory::line();
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        self.frames += 1;
        self.five_frames += 1;
        let now = crate::clock::Instant::now();
        self.lengths
            .count(now.duration_since(self.last_frame).as_micros() as u64);
        self.last_frame = now;
        long_frame();
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (crate::clock::Instant::now(), 0, drawn);
        let lengths = std::mem::take(&mut self.lengths);
        // The lines (every second, and more every 5 s: sorting, system
        // calls, some forty lines written) are made by a thread of ours
        // ([`meter_lines`]), not by the presenting thread, the lane: about
        // 3 ms each second there (run ask-1), and 30 ms each 5 s (lane2-0).
        // Their counters are taken there, a moment after the frames counted.
        let five = self.logged.elapsed() >= std::time::Duration::from_secs(5);
        if five {
            self.logged = crate::clock::Instant::now();
        }
        let five_frames = if five {
            std::mem::take(&mut self.five_frames) as f64
        } else {
            0.0
        };
        meter_lines(move || {
            // Of a frame, ms preparing submissions and ms waiting for the GPU.
            let [cpu, gpu] = [0, 1]
                .map(|i| SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
            let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
                let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
                PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
            });
            let dropped = crate::draw::take_dropped() as f64 / frames;
            let indirect = crate::list::take_indirect() as f64 / frames;
            let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
            let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
            let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
            let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
            let [flat, empty] = CLAMP_NOTES
                .each_ref()
                .map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames);
            tracing::info!(
                "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^27), the largest cost of one {biggest} (0: under 2^22); {flat:.1} mesh records a frame with y or z at 0, run as {} (VICTORY_MESH_ONE_DIM=0: no group); {empty:.1} indirect dispatch records a frame of no group",
                if crate::indirect::mesh_one_dimensional() {
                    "(x, 1, 1)"
                } else {
                    "no group"
                }
            );
            crate::descriptor::sync_line(frames);
            write_pages::line(frames);
            late_line(frames);
            command_memory_line();
            crate::queue::behind_line(frames);
            card_clock_line(frames, ms, lengths);
            crate::framegen::direct_line(frames * ms / 1000.0);
            rec::line(frames);
            crate::indirect::merge::line(frames);
            crate::indirect::batch::kept_line(frames);
            #[cfg(feature = "diagnostics")]
            spans::line(frames);
            crate::shadow::back_line(frames);
            split_line(frames);
            crate::texture::ledger::line(frames);
            {
                let [own, asking, all] = [0, 1, 2].map(|i| {
                    crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64
                        / 1000.0
                        / frames
                });
                if all >= 1.0 {
                    tracing::info!(
                        target: "stats",
                        all_ms = crate::two(all),
                        other_thread_ms = crate::two(own),
                        asking_ms = crate::two(asking),
                        "refresh"
                    );
                }
            }
            {
                let [copies, joined] =
                    [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
                if copies > 0.0 {
                    tracing::info!(
                        "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                         and are one copy with it"
                    );
                }
            }
            // Passes over the heap's buffer views for shaders that pick them by index.
            let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
            let picked_ms =
                crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
            // Textures picked by index: slots with content written under them,
            // and the looks at uploaded ones.
            let [written_under, written_again] = [0, 1].map(|i| {
                crate::descriptor::host::CONTENT_SLOTS[i].swap(0, Ordering::Relaxed) as f64 / frames
            });
            let [looks_same, looks_changed, looks_told, looks_copy_differs] =
                [0, 1, 2, 3].map(|i| {
                    crate::draw::HEAP_TEXTURES_RECHECKED[i].swap(0, Ordering::Relaxed) as f64
                        / frames
                });
            // Copies between depth textures and their colour twins, each way.
            let [twin_to_depth, twin_to_colour] = [2, 3]
                .map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
            // Depth planes drawn from their twins.
            let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
            // Copies in the card's memory (`crate::shadow::cards`).
            let card = crate::shadow::card_stats();
            #[cfg(feature = "diagnostics")]
            let slow = crate::watch::slow_asks();
            // Over the same frames as the counts above.
            #[cfg(feature = "diagnostics")]
            let drops = crate::pipeline::take_drops();
            if !five {
                return;
            }
            tracing::info!(
                "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
                crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
            );
            tracing::info!(
                "texture slots shown the neutral texture while their view is not made, since the start: {} unmade (memory another texture's, or gone), {} whose null view the host would have written",
                crate::descriptor::host::UNMADE_NEUTRAL.load(Ordering::Relaxed),
                crate::descriptor::host::NULL_NEUTRAL.load(Ordering::Relaxed)
            );
            image_fence::status();
            {
                let [queued, due, away, partly, oldest] = [0, 1, 2, 3, 4]
                    .map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
                let [same, parts, tails] =
                    [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest written {oldest} frames ago), \
                         {away} waiting for their memory, {partly} uploaded in part; since the start: {} slots found uploaded already by \
                         the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                         as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                         {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                         {} ranges of memory mapped, unmapped or written under texture views ({} dropped), {} slots made due by them, \
                         {} made slots found unmapped and made null",
                    crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[4].load(Ordering::Relaxed)
                );
            }
            tracing::info!(
                "slots of textures made while lists sent before them ran, shown once those had run, since the start: {}",
                crate::descriptor::host::NEW_LATER.load(Ordering::Relaxed)
            );
            crate::texlate::line();
            {
                let [copies, bytes, grown, whole] =
                    [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
                let [flipped, missed] =
                    [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
                let [v_budget, v_used, _, v_shared] =
                    host().and_then(|h| h.video_memory()).unwrap_or_default();
                let [pool_mb, stg_mb] = crate::pool::memory();
                tracing::info!(
                    "textures from the first level viewed, since the start: {copies} host copies of the \
                         levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                         {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                         out as the host copy held those bytes; {} MB of texture blocks free (pool {pool_mb} MB, \
                         staging {stg_mb} MB, vram {}/{} MB, shared {} MB); \
                         {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                    bytes >> 20,
                    whole >> 20,
                    crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                    crate::pool::texture_room() >> 20,
                    v_used >> 20,
                    v_budget >> 20,
                    v_shared >> 20,
                    crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                    crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                        / 1e3
                        / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                    crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
                );
            }
            {
                let [blocks, draining, leaving, gone, refilled] = crate::pool::drains();
                let [emptied, emptied_bytes, aged, aged_bytes, idle_bytes] =
                    [0, 1, 2, 3, 4].map(|i| crate::resource::LET_GO_FOR[i].load(Ordering::Relaxed));
                let [in_holes, no_hole] = crate::pool::in_holes();
                tracing::info!(
                    "texture blocks: {blocks} alive, {draining} being emptied ({leaving} of them with nothing left but what \
                         the card still runs), {gone} given back to the card since the start, {refilled} taken into use again for \
                         want of room elsewhere; host copies let go since the start: {emptied} to empty blocks ({} MB), \
                         {aged} for room or age ({} MB); {} MB of host copies nothing showed at the last look under pressure; \
                         without room, since the start {in_holes} textures put in free space of blocks already made, {no_hole} \
                         found none; room line {}% of the budget, {}% with texture blocks' free space taken off",
                    emptied_bytes >> 20,
                    aged_bytes >> 20,
                    idle_bytes >> 20,
                    crate::resource::room_cap_percent(),
                    crate::resource::room_percent()
                );
            }
            {
                let [lists_made, preludes_made, _, _] =
                    [0, 1, 2, 3].map(|i| LISTS[i].load(Ordering::Relaxed));
                let [pool_alive, pool_made, pool_gone] =
                    [0, 1, 2].map(|i| PRELUDE_POOL_STATS[i].load(Ordering::Relaxed));
                let (idle_lists, _) = crate::list::idle_pool();
                tracing::info!(
                    "command memory kept, since the start: {lists_made} host lists and {preludes_made} preludes made, {} lists alive, \
                         {idle_lists} idle; allocators taken anew: {} of lists, {} of preludes; {} idle lists let \
                         go; shared preludes {pool_alive} alive, {pool_made} made, {pool_gone} let go; spare \
                         scratch {} MB kept, {} MB freed; staging {} MB in blocks, {} MB held",
                    ALIVE[0].load(Ordering::Relaxed),
                    ALLOCATOR_TRIMS[0].load(Ordering::Relaxed),
                    ALLOCATOR_TRIMS[1].load(Ordering::Relaxed),
                    crate::list::TRIMMED_LISTS.load(Ordering::Relaxed),
                    ALIVE[4].load(Ordering::Relaxed) >> 20,
                    SPARE_TRIMMED.load(Ordering::Relaxed) >> 20,
                    crate::pool::memory()[1],
                    crate::pool::staged() >> 20
                );
            }
            let [pass_us, longest_us, cut, left_out, passes] = [0, 1, 2, 3, 4]
                .map(|i| crate::draw::INDEX_PASS_TIME[i].swap(0, Ordering::Relaxed) as f64);
            let [setup_us, longest_setup_us, longest_slot_us, bake_us] = [0, 1, 2, 3]
                .map(|i| crate::draw::INDEX_PASS_SPLIT[i].swap(0, Ordering::Relaxed) as f64);
            // By phase of the pass (`crate::texture::action_memory::phase`).
            let phases = |of: &[std::sync::atomic::AtomicU64], per_frame: bool| {
                of.iter()
                    .map(|c| {
                        let ms = c.swap(0, Ordering::Relaxed) as f64 / 1e3;
                        format!("{:.2}", if per_frame { ms / five_frames } else { ms })
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let phase_ms = phases(&crate::texture::action_memory::PHASE_US, true);
            let phase_longest_ms = phases(&crate::texture::action_memory::PHASE_LONGEST_US, false);
            // The longest waits for the locks of the view phases, and the
            // longest fingerprint (`crate::texture::action_memory`).
            let lock_wait_ms = phases(&crate::texture::action_memory::LOCK_WAIT_LONGEST_US, false);
            let print_parts_ms = phases(
                &crate::texture::action_memory::PRINT_PARTS_LONGEST_US,
                false,
            );
            let (print_us, print_bytes, print_card) = std::mem::take(
                &mut *crate::texture::action_memory::FINGERPRINT_LONGEST
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            tracing::info!(
                target: "stats",
                written_under = crate::two(written_under),
                written_uploaded_again = crate::two(written_again),
                looks_same = crate::two(looks_same),
                looks_changed = crate::two(looks_changed),
                looks_told = crate::two(looks_told),
                looks_copy_differs = crate::two(looks_copy_differs),
                pass_ms = crate::two(pass_us / 1e3 / five_frames),
                longest_pass_ms = crate::two(longest_us / 1e3),
                cut_for_time = crate::two(cut / five_frames),
                left_out = crate::two(left_out / five_frames),
                passes = crate::two(passes / five_frames),
                allowance_low_ms = crate::two(
                    crate::draw::INDEX_ALLOWANCE_LOW
                        .swap(i64::MAX, Ordering::Relaxed)
                        .min(i64::MAX / 2) as f64
                        / 1e3
                ),
                setup_ms = crate::two(setup_us / 1e3 / five_frames),
                longest_setup_ms = crate::two(longest_setup_us / 1e3),
                longest_slot_ms = crate::two(longest_slot_us / 1e3),
                bake_ms = crate::two(bake_us / 1e3 / five_frames),
                phase_ms = %phase_ms,
                phase_longest_ms = %phase_longest_ms,
                longest_lock_wait_ms = %lock_wait_ms,
                longest_print_ms = crate::two(print_us as f64 / 1e3),
                longest_print_mb = crate::two(print_bytes as f64 / 1e6),
                longest_print_on_card = print_card,
                longest_print_parts_ms = %print_parts_ms,
                longest_settle_ms = crate::two(
                    crate::um::residency::SETTLE_LONGEST_US.swap(0, Ordering::Relaxed) as f64 / 1e3
                ),
                longest_touch_wait_ms = crate::two(
                    crate::um::lazy::MOVING_WAIT_LONGEST_US.swap(0, Ordering::Relaxed) as f64
                        / 1e3
                ),
                longest_first_touch_ms = %phases(&crate::watch::TOUCH_LONGEST_US, false),
                longest_copy_fallback_ms = crate::two(
                    FALLBACK_LONGEST_US.swap(0, Ordering::Relaxed) as f64 / 1e3
                ),
                longest_page_move_ms = crate::two(
                    crate::um::residency::PLACE_LONGEST_US.swap(0, Ordering::Relaxed) as f64
                        / 1e3
                ),
                "picked_textures"
            );
            #[cfg(feature = "diagnostics")]
            tracing::info!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            tracing::info!(
                "host copies in the card's memory: {} copies {} MB; per frame: {:.1} MB sent up in {:.0} ranges",
                card[2],
                card[3] >> 20,
                card[0] as f64 / frames / 1e6,
                card[1] as f64 / frames,
            );
            tracing::info!("{}", send::report());
            {
                // Alive is known only of the upload buffers whose holders
                // count them; the others are counted when made alone.
                let made = MADE.each_ref().map(|m| m.load(Ordering::Relaxed));
                tracing::info!(
                    "host buffers by who makes them, since the start: {} upload buffers made ({} MB), of them alive now \
                         {} MB of list scratch, {} MB of the lists' other uploads, {} MB of what submissions send up \
                         (the rest is not counted alive); {} shared buffers made ({} MB) and {} card buffers made ({} MB), \
                         neither counted alive",
                    made[0],
                    made[1] >> 20,
                    ALIVE[2].load(Ordering::Relaxed) >> 20,
                    ALIVE[7].load(Ordering::Relaxed) >> 20,
                    send::alive_bytes() >> 20,
                    made[2],
                    made[3] >> 20,
                    made[4],
                    made[5] >> 20,
                );
            }
            tracing::info!(
                target: "stats",
                fps = crate::two(fps),
                frame_ms = crate::two(ms),
                preparing_ms = crate::two(cpu),
                copy_ms = crate::two(copy_ms),
                copy_mb = crate::two(copy_mb),
                texture_ms = crate::two(texture_ms),
                texture_mb = crate::two(texture_mb),
                gpu_wait_ms = crate::two(gpu),
                draws = crate::two(draws),
                dropped = crate::two(dropped),
                indirect = crate::two(indirect),
                heap_buffer_passes = crate::two(picked),
                heap_buffer_ms = crate::two(picked_ms),
                "frame"
            );
            let native =
                [0, 1, 2].map(|i| crate::device::NATIVE_COMPUTE[i].load(Ordering::Relaxed));
            let graphics =
                [0, 1, 2].map(|i| crate::device::NATIVE_GRAPHICS[i].load(Ordering::Relaxed));
            if native.iter().chain(&graphics).any(|&n| n > 0) {
                tracing::info!(
                    target: "stats",
                    compute_made = native[0],
                    compute_refused = native[1],
                    compute_without = native[2],
                    graphics_started = graphics[0],
                    graphics_refused = graphics[1],
                    graphics_without = graphics[2],
                    "native_pipelines"
                );
            }
            tracing::info!(
                "draws without a host pipeline: {making} being made; \
                     texture slots written so far: {placed} placed, {objects} of objects; \
                     textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
                     {picked_waiting} waiting, {picked_away} passed over unmapped, {picked_blank} uploaded from memory that read all zeros ({picked_filled} of them filled later; {picked_blank_deferred} blank deferrals, {picked_queued_deferred} queued deferrals, {sharp_zero_clamped} sharp-mip zero clamps; va_reuse kept={reused_kept} dead={reused_dead} live={reused_live}); depth textures with \
                     unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x, \
                     unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}",
                picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
                picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
                picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
                picked_blank = crate::draw::HEAP_TEXTURES_BLANK[0].load(Ordering::Relaxed),
                picked_filled = crate::draw::HEAP_TEXTURES_BLANK[1].load(Ordering::Relaxed),
                picked_blank_deferred = crate::draw::HEAP_TEXTURES_BLANK_DEFERRED.load(Ordering::Relaxed),
                picked_queued_deferred = crate::draw::HEAP_TEXTURES_QUEUED_DEFERRED.load(Ordering::Relaxed),
                sharp_zero_clamped = crate::texture::SHARP_MIP_ZERO_CLAMPED.load(Ordering::Relaxed),
                reused_kept = crate::descriptor::host::REUSED_STATS[0].load(Ordering::Relaxed),
                reused_dead = crate::descriptor::host::REUSED_STATS[1].load(Ordering::Relaxed),
                reused_live = crate::descriptor::host::REUSED_STATS[2].load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
                refused = format!(
                    "{}; depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass, {} of those given the pass before the use after all",
                    crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                    crate::resource::TWINS[0].load(Ordering::Relaxed),
                    crate::resource::TWINS[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[2].load(Ordering::Relaxed),
                    crate::resource::PLANES[3].load(Ordering::Relaxed)
                ),
                making = crate::pipeline::making(),
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
            );
            #[cfg(feature = "diagnostics")]
            {
                traffic::line(five_frames);
                crate::copystat::log(five_frames);
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
            }
        });
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let _ = (fps, ms, draws);
        let mut text: Vec<u16> = "VIctory".encode_utf16().collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    crate::cores::pin_background_worker("victory-caption");
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

#[cfg(test)]
mod present_status_tests {
    use super::{HWND, Meter};
    use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, E_FAIL, S_OK};

    #[test]
    fn the_meter_counts_successful_presents_across_a_failure() {
        let mut meter = Meter::new();
        meter.occluded = false;
        let hwnd = HWND::default();
        assert!(meter.record_present(hwnd, S_OK));
        assert!(!meter.record_present(hwnd, DXGI_STATUS_OCCLUDED));
        assert!(!meter.record_present(hwnd, E_FAIL));
        assert!(!meter.record_present(hwnd, E_FAIL));
        assert!(meter.record_present(hwnd, S_OK));
        assert_eq!(meter.frames, 2);
        assert_eq!(meter.last_present, S_OK);
    }

    #[test]
    fn a_covered_windows_frames_count_when_asked() {
        let mut meter = Meter::new();
        meter.occluded = true;
        let hwnd = HWND::default();
        assert!(meter.record_present(hwnd, S_OK));
        assert!(!meter.record_present(hwnd, DXGI_STATUS_OCCLUDED));
        assert!(!meter.record_present(hwnd, DXGI_STATUS_OCCLUDED));
        assert!(!meter.record_present(hwnd, E_FAIL));
        assert_eq!(meter.frames, 3);
        assert_eq!(meter.last_present, E_FAIL);
    }
}

fn blend_mode(
    target_format: DXGI_FORMAT,
    hdr_enabled: bool,
    over_cs: u32,
    over_format: DXGI_FORMAT,
) -> crate::compose::BlendMode {
    if !hdr_enabled {
        return crate::compose::BlendMode::Sdr;
    }
    let over_is_hdr10 = over_cs == crate::queue::COLOR_SPACE_HDR10_PQ
        || (over_cs == 0 && over_format == DXGI_FORMAT_R10G10B10A2_UNORM);
    match target_format {
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            if over_is_hdr10 {
                crate::compose::BlendMode::Hdr10HdrUi
            } else {
                crate::compose::BlendMode::Hdr10SdrUi
            }
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            if over_cs == crate::queue::COLOR_SPACE_SCRGB_LINEAR
                || (over_cs == 0 && over_format == DXGI_FORMAT_R16G16B16A16_FLOAT)
            {
                crate::compose::BlendMode::Sdr
            } else {
                crate::compose::BlendMode::ScRgbSdrUi
            }
        }
        _ => crate::compose::BlendMode::Sdr,
    }
}

impl Host {
    /// Shows `texture`, which is in `state` (a host state) and stays in it,
    /// as frame `frame` (saved if captures are on). `None` if nothing was
    /// shown; else, in diagnostics builds, whether the frame was black.
    #[allow(dead_code)]
    pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
        self.present_planes(texture, state, 0, None, frame)
    }

    /// Shows `texture`, optionally alpha-compositing a second `overlay` plane
    /// over it (Series S two-plane presentation), and returns them to their states.
    pub(crate) fn present_planes(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        scene_cs: u32,
        overlay: Option<(&ID3D12Resource, u32, u32)>,
        frame: u64,
    ) -> Option<bool> {
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let planes = overlay.and_then(|(over, over_state, over_cs)| {
            // SAFETY: a live overlay resource.
            let over_desc = unsafe { over.GetDesc() };
            Some((
                over,
                D3D12_RESOURCE_STATES(over_state as i32),
                crate::compose::view(&desc)?,
                crate::compose::view(&over_desc)?,
                over_cs,
            ))
        });
        let format = match swap_format(desc.Format) {
            Some(format) => format,
            None if planes.is_some() => DXGI_FORMAT_R8G8B8A8_UNORM,
            None => {
                tracing::warn!(format = desc.Format.0, "cannot present this format");
                return None;
            }
        };
        let (width, height) = (desc.Width as u32, desc.Height);
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if crate::framegen::proxy_failed()
            && presenter.as_ref().is_some_and(|p| p.framegen.is_some())
        {
            settle_now(WHY_SYNC);
            *presenter = None;
        }
        // AMD's proxy swap chain caches creation-time image format internally:
        // resizing in-place across SDR <-> HDR10 leaves the proxy reading 10-bit
        // frames as 8-bit noise (PengVIn #1957). Recreate it cleanly on format change.
        if presenter
            .as_ref()
            .is_some_and(|p| p.framegen.is_some() && p.format != format)
        {
            if let Some(p) = presenter.as_mut() {
                if let Some(fg) = &mut p.framegen {
                    fg.disable(&p.swap_chain);
                }
            }
            settle_now(WHY_SYNC);
            *presenter = None;
        }
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "no swap chain");
                    return None;
                }
            };
        }
        let state_u32 = state;
        let p = presenter.as_mut()?;
        // R must be copied out before this frame's list rewrites it or the chain changes.
        self.flush_deferred(p, crate::framegen::Trigger::Title);
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
                    drop(presenter);
                    return self.present_planes(texture, state_u32, scene_cs, None, frame);
                }
            }
        }
        // With black bars the swap chain is the window's size and the frame
        // is drawn into it (by the scaler, or the composer with an interface
        // plane); else the swap chain is the frame's size. Frame generation
        // is told where the frame is and leaves the bars alone.
        let fitted = crate::pillarbox::enabled()
            .then(|| crate::pillarbox::formats(&desc, format))
            .flatten()
            .and_then(|formats| {
                let mut rect = RECT::default();
                // SAFETY: the window we present to; `rect` is ours.
                unsafe { GetClientRect(p.hwnd, &mut rect) }.ok()?;
                let client = (rect.right - rect.left, rect.bottom - rect.top);
                let client = (u32::try_from(client.0).ok()?, u32::try_from(client.1).ok()?);
                (client.0 > 0 && client.1 > 0 && client != (width, height))
                    .then_some((client, formats))
            });
        if fitted.is_some() && p.scaler.is_none() {
            match crate::pillarbox::Scaler::new(self) {
                Ok(s) => p.scaler = Some(s),
                Err(e) => {
                    crate::pillarbox::give_up();
                    tracing::warn!(error = %e, "black bars not drawn; the frame is copied");
                }
            }
        }
        let fitted = fitted.filter(|_| p.scaler.is_some());
        let (back_width, back_height) = fitted.map_or((width, height), |(client, _)| client);
        // Where the frame goes in the back buffer: (left, top, width, height).
        let frame_rect = crate::pillarbox::fit((width, height), (back_width, back_height));
        let frame_rect_arr = [frame_rect.0, frame_rect.1, frame_rect.2, frame_rect.3];
        if (p.width, p.height, p.format) != (back_width, back_height, format) {
            if let Some(fg) = &mut p.framegen {
                fg.disable(&p.swap_chain);
                if crate::framegen::proxy_failed() {
                    return None;
                }
            }
            if let Some(fg) = &mut p.direct {
                fg.disable(&p.swap_chain);
            }
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            // SAFETY: no back buffer is held; every submission was waited for.
            let resized = unsafe {
                p.swap_chain.ResizeBuffers(
                    if p.direct.is_some() {
                        crate::framegen::DIRECT_BUFFERS
                    } else {
                        BUFFERS
                    },
                    back_width,
                    back_height,
                    format,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            };
            match resized {
                Ok(()) => {
                    let old_format = p.format;
                    if old_format != format {
                        p.composer = None;
                        p.direct_composer = None;
                        p.direct_composer_failed = false;
                    }
                    (p.width, p.height, p.format) = (back_width, back_height, format);
                    p.prev_present_flown = 0;
                    set_hdr_space(&p.swap_chain, format);
                    if let Some(fg) = &mut p.framegen {
                        fg.on_format_or_size_changed(&p.swap_chain, back_width, back_height, format);
                    }
                    if let Some(fg) = &mut p.direct {
                        fg.on_format_or_size_changed(&p.swap_chain, back_width, back_height, format);
                    }
                    tracing::info!(
                        width = back_width,
                        height = back_height,
                        frame_width = width,
                        frame_height = height,
                        format = format.0,
                        frame,
                        "the swap chain's buffers were made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain not resized");
                    return None;
                }
            }
        }
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made after resize; showing base plane only");
                    drop(presenter);
                    return self.present_planes(texture, state_u32, scene_cs, None, frame);
                }
            }
        }
        let state = D3D12_RESOURCE_STATES(state_u32 as i32);
        // SAFETY: our swap chain, list and live source texture(s).
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`Flight`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            #[cfg(feature = "diagnostics")]
            let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame);
            #[cfg(not(feature = "diagnostics"))]
            let read_now = false;
            // A benchmark's last frame is read back too.
            let last = crate::bench::due();
            let read_now = read_now || last;
            let slot = if !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                p.ahead
                    .iter()
                    .position(|(_, flown, _)| *flown <= finished)
                    .or_else(|| {
                        let list = self.new_list().ok()?;
                        list.close();
                        p.ahead.push((list, 0, None));
                        Some(p.ahead.len() - 1)
                    })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            copy.keep(texture);
            if p.direct.is_some() {
                if let Some(i) = slot
                    && crate::framegen::supports_format(format)
                    && let Some(shown) = self.present_direct(
                        p,
                        i,
                        texture,
                        state,
                        planes,
                        &desc,
                        [back_width, back_height],
                        frame_rect_arr,
                        (width, height),
                        frame,
                    )
                {
                    return shown;
                }
                crate::framegen::direct_plain();
            }
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            let list = &copy.list;
            let generated = p.framegen.as_mut().is_some_and(|fg| {
                fg.prepare(
                    &p.swap_chain,
                    &self.device,
                    copy,
                    [back_width, back_height],
                    frame_rect_arr,
                    frame,
                )
            });
            // The proxy composes the interface over real and generated frames
            // alike, so it is not interpolated with the scene.
            let ui = planes
                .filter(|_| generated)
                .and_then(|(over, over_state, ..)| {
                    copy.keep(over);
                    p.framegen.as_mut()?.ui_plane(
                        self,
                        p.composer.as_mut(),
                        slot.map_or(0, |i| i + 1),
                        copy,
                        over,
                        over_state,
                        [back_width, back_height],
                        frame_rect_arr,
                        desc.Format,
                    )
                });
            if let Some(fg) = &mut p.framegen {
                fg.set_ui(ui.as_ref());
            }
            let planes = planes.filter(|_| ui.is_none());
            let composed = if let Some((over, over_state, base_fmt, over_fmt, over_cs)) = planes {
                copy.keep(over);
                if let Some(composer) = p.composer.as_mut() {
                    let mut pre = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(
                            texture,
                            state,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        ));
                    }
                    if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(
                            over,
                            over_state,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        ));
                    }
                    pre.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_PRESENT,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    ));
                    list.ResourceBarrier(&pre);
                    let compose_slot = slot.map_or(0, |i| i + 1);
                    let mode = blend_mode(format, hdr(), over_cs, over_fmt);
                    if let Err(err) = composer.record(
                        self,
                        compose_slot,
                        list,
                        [(texture, base_fmt), (over, over_fmt)],
                        &back,
                        (back_width, back_height),
                        frame_rect,
                        mode,
                    ) {
                        copy.close();
                        drop(back);
                        drop(presenter);
                        tracing::warn!(%err, "could not record display composite; presenting the base plane");
                        return self.present_planes(texture, state_u32, scene_cs, None, frame);
                    }
                    static ONCE: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            frame,
                            width,
                            height,
                            base_format = base_fmt.0,
                            scene_cs,
                            overlay_format = over_fmt.0,
                            over_cs,
                            swap_format = format.0,
                            blend = ?mode,
                            "display output: compositing two planes (overlay active)"
                        );
                    }
                    let mut post = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(
                            texture,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                            state,
                        ));
                    }
                    if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(
                            over,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                            over_state,
                        ));
                    }
                    post.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    list.ResourceBarrier(&post);
                    true
                } else {
                    false
                }
            } else if let (Some((_, (view, target))), Some(scaler)) = (fitted, p.scaler.as_mut()) {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    pre.push(transition(
                        texture,
                        state,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    ));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                ));
                list.ResourceBarrier(&pre);
                let recorded = scaler.record(
                    self,
                    slot.map_or(0, |i| i + 1),
                    list,
                    (texture, view),
                    (width, height),
                    (&back, target),
                    (back_width, back_height),
                );
                if let Err(err) = recorded {
                    // The list is half recorded: dropped, and the next
                    // frame copies (the swap chain is made the frame's size).
                    copy.close();
                    drop(back);
                    p.scaler = None;
                    crate::pillarbox::give_up();
                    tracing::warn!(%err, "could not draw the frame with black bars; copied from now on");
                    return None;
                }
                static ONCE: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        frame,
                        width,
                        height,
                        window_width = back_width,
                        window_height = back_height,
                        at = ?crate::pillarbox::fit((width, height), (back_width, back_height)),
                        "the frame is drawn with black bars around it"
                    );
                }
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    post.push(transition(
                        texture,
                        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        state,
                    ));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                list.ResourceBarrier(&post);
                true
            } else {
                false
            };
            if !composed {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                list.ResourceBarrier(&pre);
                list.CopyResource(&back, texture);
            }
            #[cfg(feature = "diagnostics")]
            let capture = crate::capture::wanted(frame)
                .then(|| {
                    if composed {
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        let res = crate::capture::read_back(&self.device, list, &back);
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                        res
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() || composed {
                None
            } else {
                crate::capture::probe(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            let watched = if composed {
                None
            } else {
                crate::popwatch::take(&self.device, list, texture)
            };
            // With the interface composed by the frame generation proxy, the
            // panel goes on it too: on the back buffer it would be interpolated
            // and drawn under the interface. Either is the back buffer's size.
            let panel_target = ui.as_ref().map_or(&back, |u| u.texture());
            let panel_size = (p.width, p.height);
            // The panel is laid out at the size it is drawn on, but reports
            // the title's frame: with black bars that is the frame, not the
            // window ([`crate::pillarbox`]).
            p.panel.draw(
                self,
                copy,
                panel_target,
                panel_size,
                (width, height),
                format,
            );
            if let Some(u) = &ui {
                u.finish(copy);
            }
            let shot = if last {
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let shot = crate::bench::read_back(&self.device, list, &back);
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                shot
            } else {
                None
            };
            #[cfg(not(feature = "diagnostics"))]
            let _ = frame;
            if composed {
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                ));
                list.ResourceBarrier(&post);
            }
            copy.close();
            let held = p
                .framegen
                .as_mut()
                .or(p.direct.as_mut())
                .and_then(|fg| fg.take_held());
            let flown = match slot {
                Some(i) => {
                    let flown = self.execute_own(copy);
                    p.ahead[i].1 = flown;
                    // Frees the inputs of this slot's previous flight, which has landed.
                    p.ahead[i].2 = held;
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    drop(held);
                    0
                }
            };
            #[cfg(feature = "diagnostics")]
            if let Some(taken) = watched {
                crate::popwatch::sent(taken, flown, frame);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = flown;
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            if last {
                crate::bench::finish(shot);
            }
            #[cfg(feature = "diagnostics")]
            crate::replay::record::present(texture, state);
            if p.framegen.is_some() && crate::framegen::proxy_failed() {
                return None;
            }
            if present_pace() && !generated && p.direct.is_none() && flown != 0 {
                let prev = p.prev_present_flown;
                if prev != 0 {
                    relay_wait(WHY_PRESENT, |_| FINISHED.load(Ordering::Acquire) >= prev);
                }
                p.prev_present_flown = flown;
            } else {
                p.prev_present_flown = 0;
            }
            let mut showing = crate::timeline::span("the host's Present");
            let timing = crate::framegen::PresentTiming::enabled();
            let started = timing.then(std::time::Instant::now);
            // The proxy paces generated frames against the display.
            let status = p.swap_chain.Present(u32::from(generated), DXGI_PRESENT(0));
            let kind = if generated { "proxy" } else { "real" };
            let presented =
                self.after_present(p, frame, started, status, generated, kind, &mut showing);
            showing.end();
            if !presented {
                return None;
            }
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    /// `None` when nothing was generated: the caller then shows the real frame plainly in the same list.
    #[allow(clippy::too_many_arguments)]
    fn present_direct(
        &self,
        p: &mut Presenter,
        i: usize,
        texture: &ID3D12Resource,
        state: D3D12_RESOURCE_STATES,
        overlay: Option<(
            &ID3D12Resource,
            D3D12_RESOURCE_STATES,
            DXGI_FORMAT,
            DXGI_FORMAT,
            u32,
        )>,
        desc: &D3D12_RESOURCE_DESC,
        display: [u32; 2],
        rect: [u32; 4],
        frame_size: (u32, u32),
        frame: u64,
    ) -> Option<Option<bool>> {
        let Presenter {
            swap_chain,
            ahead,
            panel,
            direct,
            direct_composer,
            direct_composer_failed,
            deferred,
            present_timing,
            format,
            ..
        } = p;
        let fg = direct.as_mut()?;
        let same_size =
            [desc.Width as u32, desc.Height] == display && rect == [0, 0, display[0], display[1]];
        let same_fmt = crate::framegen::same_family(desc.Format, *format);
        let scene_view = crate::compose::view(desc);
        if !(same_size && same_fmt) && scene_view.is_none() {
            return None;
        }
        if *direct_composer_failed {
            crate::framegen::discard_inputs();
            return None;
        }
        if direct_composer.is_none() {
            match crate::compose::Composer::new(self, *format) {
                Ok(c) => *direct_composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "FidelityFX frame generation (direct): no composer; real frames only");
                    *direct_composer_failed = true;
                    fg.disable(swap_chain);
                    crate::framegen::discard_inputs();
                    return None;
                }
            }
        }
        let composer = direct_composer.as_mut()?;
        let copy = &ahead[i].0;
        let list = &copy.list;
        fg.marks_landed(i);
        fg.mark(self, copy, i, 0);
        if !fg.prepare(swap_chain, &self.device, copy, display, rect, frame) {
            return None;
        }
        // An early None from here leaves the prepare undispatched: the next prepare resets, and the plain path runs this list.
        fg.mark(self, copy, i, 1);
        let crate::framegen::DirectTextures {
            scene,
            generated,
            real,
        } = fg.direct_textures(self, copy, display, rect)?;
        // SAFETY: our swap chain.
        let gen_index = unsafe { swap_chain.GetCurrentBackBufferIndex() };
        // SAFETY: as above.
        let Ok(gen_back) = (unsafe { swap_chain.GetBuffer::<ID3D12Resource>(gen_index) }) else {
            return None;
        };
        let slot = |k: usize| i * 4 + k;
        let (rect_t, full) = (
            (rect[0], rect[1], rect[2], rect[3]),
            (0, 0, display[0], display[1]),
        );
        let ui = overlay.and_then(|(over, over_state, ..)| {
            copy.keep(over);
            fg.ui_plane(
                self,
                Some(&mut *composer),
                slot(1),
                copy,
                over,
                over_state,
                display,
                rect,
                // The interface goes over S, whatever format the title's frame is in.
                *format,
            )
        });
        // An interface the generator would have to take apart goes into S.
        let scene_over = overlay.filter(|_| ui.is_none());
        let copyable = same_size && same_fmt && scene_over.is_none();
        let ui = ui.or_else(|| fg.clear_ui(self, copy, display))?;
        let shader_read = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE;
        let pixel_read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        // SAFETY: an open list; every texture lives through it.
        let drawn = unsafe {
            if copyable {
                let mut pre = vec![transition(
                    &scene,
                    shader_read,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )];
                let mut post = vec![transition(
                    &scene,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    shader_read,
                )];
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                list.ResourceBarrier(&pre);
                list.CopyResource(&scene, texture);
                list.ResourceBarrier(&post);
                Ok(())
            } else {
                let mut pre = vec![transition(
                    &scene,
                    shader_read,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )];
                let mut post = vec![transition(
                    &scene,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    shader_read,
                )];
                if state != pixel_read {
                    pre.push(transition(texture, state, pixel_read));
                    post.push(transition(texture, pixel_read, state));
                }
                if let Some((over, over_state, ..)) = scene_over
                    && over_state != pixel_read
                {
                    pre.push(transition(over, over_state, pixel_read));
                    post.push(transition(over, pixel_read, over_state));
                }
                list.ResourceBarrier(&pre);
                let drawn = match (scene_over, scene_view) {
                    (Some((over, _, base, over_format, over_cs)), _) => composer.record(
                        self,
                        slot(0),
                        list,
                        [(texture, base), (over, over_format)],
                        &scene,
                        (display[0], display[1]),
                        rect_t,
                        blend_mode(*format, hdr(), over_cs, over_format),
                    ),
                    (None, Some(view)) => composer.resample(
                        self,
                        slot(0),
                        list,
                        (texture, view),
                        &scene,
                        (display[0], display[1]),
                        rect_t,
                        false,
                    ),
                    (None, None) => Err(windows::core::Error::empty()),
                };
                list.ResourceBarrier(&post);
                drawn
            }
        };
        if let Err(e) = drawn {
            tracing::warn!(error = %e, "FidelityFX frame generation (direct): the frame was not drawn for the generator");
            ui.finish(copy);
            return None;
        }
        fg.mark(self, copy, i, 2);
        if !fg.generate_into(swap_chain, copy, &scene, &generated, display, rect) {
            ui.finish(copy);
            return None;
        }
        fg.mark(self, copy, i, 3);
        panel.draw(
            self,
            copy,
            ui.texture(),
            (display[0], display[1]),
            frame_size,
            *format,
        );
        ui.finish(copy);
        let fmt = *format;
        let present = D3D12_RESOURCE_STATE_PRESENT;
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let real_state = crate::framegen::REAL_STATE;
        // SAFETY: an open list; every texture lives through it.
        let composed = unsafe {
            list.ResourceBarrier(&[
                transition(&gen_back, present, target),
                transition(&real, real_state, target),
            ]);
            let ui_mode = blend_mode(fmt, hdr(), 0, fmt);
            let composed = [(&generated, &gen_back, slot(2)), (&scene, &real, slot(3))]
                .into_iter()
                .try_for_each(|(from, to, at)| {
                    composer.record(
                        self,
                        at,
                        list,
                        [(from, fmt), (ui.texture(), fmt)],
                        to,
                        (display[0], display[1]),
                        full,
                        ui_mode,
                    )
                });
            list.ResourceBarrier(&[
                transition(&gen_back, target, present),
                transition(&real, target, real_state),
            ]);
            composed
        };
        if let Err(e) = composed {
            tracing::warn!(error = %e, "FidelityFX frame generation (direct): not composed");
            return None;
        }
        fg.mark(self, copy, i, 4);
        copy.close();
        let held = fg.take_held();
        let flown = self.execute_own(copy);
        ahead[i].1 = flown;
        ahead[i].2 = held;
        #[cfg(feature = "diagnostics")]
        crate::replay::record::present(texture, state);
        let mut showing = crate::timeline::span("the host's Present");
        let started = std::time::Instant::now();
        // SAFETY: our swap chain; its current buffer holds G+U.
        let status = unsafe { swap_chain.Present(DIRECT_SYNC_INTERVAL, DXGI_PRESENT(0)) };
        crate::framegen::direct_presented(true, started.elapsed().as_micros() as u64);
        if crate::framegen::PresentTiming::enabled() {
            present_timing.record(
                swap_chain,
                frame,
                started,
                status,
                fg.generated_count(),
                true,
                "gen",
            );
        }
        if status == windows::Win32::Foundation::S_OK {
            *deferred = Some(frame);
            crate::framegen::deferred(flown);
            showing.end();
            return Some(Some(false));
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                ?status,
                frame,
                "FidelityFX frame generation (direct): a generated frame was not presented; the real one goes at once"
            );
        });
        let failed = status.is_err();
        if failed {
            fg.present_failed(swap_chain, status.0 as u32);
        }
        crate::framegen::direct_broken();
        let presented = self.present_real(p, frame, !failed, &mut showing);
        showing.end();
        Some(presented.then_some(false))
    }

    /// Whether the frame meter counted it.
    fn present_real(
        &self,
        p: &mut Presenter,
        frame: u64,
        generated: bool,
        showing: &mut crate::timeline::Span,
    ) -> bool {
        if !self.copy_real(p) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(frame, "FidelityFX frame generation (direct): a real frame not copied to the back buffer; not presented");
            });
            return false;
        }
        let started = std::time::Instant::now();
        // SAFETY: our swap chain; its current buffer holds R.
        let status = unsafe { p.swap_chain.Present(DIRECT_SYNC_INTERVAL, DXGI_PRESENT(0)) };
        crate::framegen::direct_presented(false, started.elapsed().as_micros() as u64);
        self.after_present(p, frame, Some(started), status, generated, "real", showing)
    }

    // On the host queue right before its Present, so DXGI's current back buffer is the one written.
    fn copy_real(&self, p: &mut Presenter) -> bool {
        let Some(real) = p.direct.as_ref().and_then(|fg| fg.real_texture()) else {
            return false;
        };
        let finished = FINISHED.load(Ordering::Acquire);
        let Some(i) = p
            .direct_copies
            .iter()
            .position(|(_, flown)| *flown <= finished)
            .or_else(|| {
                let list = self.new_list().ok()?;
                list.close();
                p.direct_copies.push((list, 0));
                Some(p.direct_copies.len() - 1)
            })
        else {
            return false;
        };
        let copy = &p.direct_copies[i].0;
        copy.reset();
        // SAFETY: our swap chain, an open list and textures it keeps.
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                copy.close();
                return false;
            };
            copy.keep(&real);
            copy.keep(&back);
            let list = &copy.list;
            list.ResourceBarrier(&[transition(
                &back,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list.CopyResource(&back, &real);
            list.ResourceBarrier(&[transition(
                &back,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PRESENT,
            )]);
        }
        copy.close();
        p.direct_copies[i].1 = self.execute_own(copy);
        true
    }

    /// After every real present, plain or direct; `generated`: frame generation was armed for it.
    fn after_present(
        &self,
        p: &mut Presenter,
        frame: u64,
        started: Option<std::time::Instant>,
        status: windows::core::HRESULT,
        generated: bool,
        kind: &'static str,
        showing: &mut crate::timeline::Span,
    ) -> bool {
        if let Some(started) = started {
            if crate::framegen::PresentTiming::enabled() {
                let generated_count = p
                    .framegen
                    .as_ref()
                    .or(p.direct.as_ref())
                    .map_or(0, |fg| fg.generated_count());
                p.present_timing.record(
                    &p.swap_chain,
                    frame,
                    started,
                    status,
                    generated_count,
                    generated,
                    kind,
                );
            }
        }
        if generated && let Some(fg) = p.framegen.as_mut().or(p.direct.as_mut()) {
            if status.is_ok() {
                fg.presented(&p.swap_chain, frame);
            } else {
                tracing::warn!(
                    ?status,
                    frame,
                    "FidelityFX frame generation: present failed; off"
                );
                fg.present_failed(&p.swap_chain, status.0 as u32);
            }
        }
        showing.next("the frame meter");
        if status == windows::Win32::Foundation::S_OK {
            p.panel.frame(p.meter.line_due());
            crate::bench::presented(|| {
                let vram = self.video_memory().map_or(0, |m| m[1]);
                (vram, panel::process_memory().0)
            });
        }
        p.meter.record_present(p.hwnd, status)
    }

    fn flush_deferred(&self, p: &mut Presenter, trigger: crate::framegen::Trigger) {
        let Some(frame) = p.deferred.take() else {
            return;
        };
        let mut showing = crate::timeline::span("the host's deferred Present");
        self.present_real(p, frame, true, &mut showing);
        showing.end();
        crate::framegen::deferred_presented(trigger);
    }

    /// On the sender between submissions.
    pub(crate) fn present_deferred(&self, trigger: crate::framegen::Trigger) {
        // Only the sender presents, so this never waits; try_lock rules out a deadlock regardless.
        let mut presenter = match self.presenter.try_lock() {
            Ok(presenter) => presenter,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        match presenter.as_mut() {
            Some(p) if p.deferred.is_some() => self.flush_deferred(p, trigger),
            _ => crate::framegen::deferred_presented(crate::framegen::Trigger::Flush),
        }
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: BUFFERS,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let direct = crate::framegen::Presentation::direct(&self.queue, &desc);
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                BufferCount: if direct.is_some() {
                    crate::framegen::DIRECT_BUFFERS
                } else {
                    BUFFERS
                },
                ..desc
            };
            let proxy = if !crate::framegen::direct() {
                crate::framegen::Presentation::create(
                    &factory,
                    &self.device,
                    &self.queue,
                    hwnd,
                    &desc,
                )
            } else {
                None
            };
            let (swap_chain, framegen) = match proxy {
                Some((swap_chain, fg)) => (swap_chain, Some(fg)),
                None => (
                    factory
                        .CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?
                        .cast::<IDXGISwapChain3>()?,
                    None,
                ),
            };
            let copy = self.new_list()?;
            copy.close();
            tracing::info!(width, height, format = format.0, "presenting to a window");
            set_hdr_space(&swap_chain, format);
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                ahead: Vec::new(),
                prev_present_flown: 0,
                hwnd,
                meter: Meter::new(),
                composer: None,
                scaler: None,
                panel: panel::Panel::new(),
                framegen,
                direct,
                direct_composer: None,
                direct_composer_failed: false,
                direct_copies: Vec::new(),
                deferred: None,
                present_timing: Default::default(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// `state` without the bits the host texture's flags forbid: the console
/// lets the title name states its own resources allow (unordered access on
/// a depth target, whose host copy cannot have both).
pub(crate) fn legal_state(texture: &ID3D12Resource, state: u32) -> u32 {
    // SAFETY: a plain query.
    legal_for(unsafe { texture.GetDesc() }.Flags.0 as u32, state)
}

/// [`legal_state`] for a texture with resource flags `flags`.
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

/// `VICTORY_VRAM_BUDGET_MB`: the card's memory every budget-led choice
/// (texture room, spare blocks, staging, mip caps) counts on, in place of
/// the budget the system reports, above or below it. Unset: the system's.
/// The system's budget is the card less what other programs hold; above it,
/// new memory makes the kernel move buffers to the PC's memory, the least
/// recently used first, whosever they are, unless the title's cgroup is
/// protected (`dmem.low`, which a foreground booster sets for the focused
/// window's scope).
fn vram_budget() -> Option<u64> {
    static ON: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_VRAM_BUDGET_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| mb >= 1024)
            .map(|mb| mb << 20)
    })
}

/// Effective local VRAM budget: honours `VICTORY_VRAM_BUDGET_MB` when set,
/// otherwise caps the driver's live budget at 92% of physical dedicated VRAM
/// (`DedicatedVideoMemory`) so RADV's `VK_EXT_memory_budget` inflation when
/// compositor surfaces spill to GTT cannot pull admission/eviction lines to
/// 99-100% of physical VRAM.
fn capped_local_budget(env_override: Option<u64>, live_budget: u64, physical_vram: u64) -> u64 {
    if let Some(budget) = env_override {
        return budget;
    }
    if physical_vram == 0 {
        return live_budget;
    }
    let cap = (u128::from(physical_vram) * 92 / 100) as u64;
    live_budget.min(cap)
}

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in runs 179 to 185, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        static LAST: [std::sync::atomic::AtomicU64; 3] =
            [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::info!(
                "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        Some([
            capped_local_budget(vram_budget(), own.Budget, self.physical_vram),
            own.CurrentUsage,
            shared.Budget,
            shared.CurrentUsage,
        ])
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [
                m.Budget,
                m.CurrentUsage,
                m.AvailableForReservation,
                m.CurrentReservation,
            ]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::info!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved (the layer reserves none)",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a shared buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, size, "no shared buffer");
                None
            }
        }
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state.
    pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "an unordered access buffer".into());
        }
        let made = made.and_then(|()| buffer.as_ref().map_or(Ok(()), |b| resident(b)));
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no unordered-access buffer");
                None
            }
        }
    }
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!(
                    "; list {i} of {}, of its {}: {n}",
                    runs.len(),
                    notes.len()
                ));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
/// For a list that stopped at command `done`: what the indirect executions
/// there ran, from the one before it to the next barrier (four at most), and
/// what the heap slots their user data names hold now.
#[cfg(feature = "diagnostics")]
fn indirects_around(
    history: &[D3D12_AUTO_BREADCRUMB_OP],
    done: usize,
    all: &indirects::Shared,
) -> String {
    let indirect = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT;
    let all = all.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut shown = 0;
    let mesh = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_DISPATCHMESH;
    for (at, op) in history.iter().enumerate().skip(done.saturating_sub(1)) {
        if shown == 4 || (at > done && *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER) {
            break;
        }
        if !indirect(op) && !mesh(op) {
            continue;
        }
        shown += 1;
        let direct = mesh(op);
        let nth = if direct {
            indirects::before(history, at, mesh)
        } else {
            indirects::before(history, at, indirect)
        };
        let Some((what, words)) = all.nth(nth, direct) else {
            continue;
        };
        text.push_str(&format!("; command {at} ran {what}"));
        for (word, slot, what) in crate::descriptor::host::describe_slots(words) {
            text.push_str(&format!(", word {word} slot {slot}: {what}"));
        }
    }
    text
}

/// The stop line for a list with `done` breadcrumbs completed. Microsoft
/// documents `pLastBreadcrumbValue` as the *number* of completed ops: the
/// last one that finished is at `done - 1`, and `history[done]` is the
/// first that had not completed. The old "stopped at command {done} of
/// {count}" read as one-based numbering and was taken to name the last
/// completed command, so say both explicitly, with zero-based indices.
/// `None` when the runtime reports no such command in `history`.
fn stopped_command(history: &[D3D12_AUTO_BREADCRUMB_OP], done: u32, count: u32) -> Option<String> {
    if done >= count || done as usize >= history.len() {
        return None;
    }
    let op = history[done as usize].0;
    Some(if done == 0 {
        format!(
            "; no command completed of {count}; the first uncompleted is command index 0 (op {op})"
        )
    } else {
        let last = done - 1;
        let last_op = history[last as usize].0;
        format!(
            "; {done} of {count} commands completed, last at index {last} (op {last_op}); the first uncompleted is command index {done} (op {op})"
        )
    })
}

#[cfg(test)]
mod breadcrumbs {
    use super::stopped_command;
    use windows::Win32::Graphics::Direct3D12::D3D12_AUTO_BREADCRUMB_OP;

    /// The op named is the first one that had *not* completed, at a
    /// zero-based index. This holds when none ran and when the last
    /// breadcrumb is the one that stopped the list.
    #[test]
    fn the_named_op_is_the_first_command_that_had_not_completed() {
        let op = D3D12_AUTO_BREADCRUMB_OP;
        let history = [op(46), op(3), op(15), op(6)];

        assert_eq!(
            stopped_command(&history, 0, 4).as_deref(),
            Some("; no command completed of 4; the first uncompleted is command index 0 (op 46)")
        );
        assert_eq!(
            stopped_command(&history, 1, 4).as_deref(),
            Some(
                "; 1 of 4 commands completed, last at index 0 (op 46); the first uncompleted is command index 1 (op 3)"
            )
        );
        assert_eq!(
            stopped_command(&history, 3, 4).as_deref(),
            Some(
                "; 3 of 4 commands completed, last at index 2 (op 15); the first uncompleted is command index 3 (op 6)"
            )
        );

        // A finished list has no stop command; nor does a driver that
        // reports more breadcrumbs than it handed us, or u32::MAX.
        assert_eq!(stopped_command(&history, 4, 4), None);
        assert_eq!(stopped_command(&history, 4, 8), None);
        assert_eq!(stopped_command(&history, u32::MAX, 4), None);
    }
}

fn in_flight(
    history: &[D3D12_AUTO_BREADCRUMB_OP],
    markers: &[(u32, String)],
    done: usize,
) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done]
        .iter()
        .rposition(barrier)
        .map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th (run 41).
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

/// Callback installed by the runtime (`victory-hle`) to observe and optionally
/// handle Win32 messages delivered to the host presenter window.
pub type WindowMessageHandler = fn(*mut std::ffi::c_void, u32, usize, isize) -> Option<isize>;

static ON_PRESENTER_MESSAGE: std::sync::atomic::AtomicPtr<()> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

#[inline]
fn decode_presenter_message_handler(raw: *mut ()) -> Option<WindowMessageHandler> {
    if raw.is_null() {
        None
    } else {
        // SAFETY: `ON_PRESENTER_MESSAGE` only stores null or a valid
        // `WindowMessageHandler` function pointer cast to `*mut ()`.
        Some(unsafe { std::mem::transmute::<*mut (), WindowMessageHandler>(raw) })
    }
}

/// Atomically installs (or clears) the presenter window message handler,
/// returning any previously installed handler.
pub fn on_presenter_message(
    handler: Option<WindowMessageHandler>,
) -> Option<WindowMessageHandler> {
    let next = handler.map_or(std::ptr::null_mut(), |f| f as *mut ());
    decode_presenter_message_handler(ON_PRESENTER_MESSAGE.swap(next, Ordering::AcqRel))
}

fn dispatch_presenter_message(
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> Option<isize> {
    decode_presenter_message_handler(ON_PRESENTER_MESSAGE.load(Ordering::Acquire))
        .and_then(|handler| handler(hwnd, message, wparam, lparam))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Suppress keyboard menu activation (Alt / F10) so Windows never stalls
    // the presenter window thread in a modal menu loop (mirroring `lifecycle.rs`).
    if message == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) == SC_KEYMENU as usize {
        return LRESULT(0);
    }
    if let Some(result) = dispatch_presenter_message(hwnd.0, message, wparam.0, lparam.0) {
        return LRESULT(result);
    }
    if message == WM_ERASEBKGND {
        let mut rect = RECT::default();
        // SAFETY: `hwnd` is our window and `wparam` is the erase HDC.
        unsafe {
            if GetClientRect(hwnd, &mut rect).is_ok() {
                let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                FillRect(HDC(wparam.0 as *mut _), &rect, brush);
            }
        }
        return LRESULT(1);
    }
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod trail {
    /// The trail keeps the newest things, and the report made when the
    /// host device is removed says them and the pipeline library's state
    /// (no card is asked for any of it).
    #[test]
    fn the_removal_report_says_the_newest_things_done() {
        for n in 0..super::TRAIL_MOST + 5 {
            super::trail(|| format!("thing {n} done"));
        }
        let text = super::removal_context();
        assert!(text.contains("the submitting thread was"));
        assert!(text.contains("pipeline library: no call running"));
        assert!(text.contains(&format!("thing {} done", super::TRAIL_MOST + 4)));
        assert!(
            !text.contains("thing 4 done"),
            "the oldest entries are dropped"
        );
    }
}

#[cfg(test)]
mod spare {
    use super::Spare;

    /// Kept things come back by size, the last given first, and nothing is
    /// kept past the limit.
    #[test]
    fn kept_things_come_back_by_size_within_the_limit() {
        let mut spare: Spare<u32> = Spare::new();
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.give(1, 4, 10), None);
        assert_eq!(spare.give(2, 1, 10), None);
        assert_eq!(spare.give(3, 4, 10), None);
        assert_eq!(spare.bytes, 9);
        // Past the limit: handed back, nothing changes.
        assert_eq!(spare.give(4, 4, 10), Some(4));
        assert_eq!(spare.bytes, 9);
        assert_eq!(spare.take(2), None, "no thing of that size");
        assert_eq!(spare.take(4), Some(3));
        assert_eq!(spare.take(4), Some(1));
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.take(1), Some(2));
        assert_eq!(spare.bytes, 0);
        assert!(spare.kept.is_empty());
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::Batch;
    use crate::shadow::Shadow;
    use std::sync::Arc;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
        VirtualAlloc,
    };

    const PAGE: usize = 64 << 10;
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Title memory for the tests (never given back: copies of it stay in
    /// the guards): write-watched, or a view of a section.
    fn title(len: usize, view: bool) -> usize {
        // SAFETY: plain allocations.
        let at = unsafe {
            if view {
                let section = CreateFileMappingW(
                    -1isize as _,
                    std::ptr::null(),
                    PAGE_READWRITE,
                    0,
                    len as u32,
                    std::ptr::null(),
                );
                let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
                // As the runtime tells of it.
                crate::title_memory_section(section as usize);
                crate::title_memory_remapped(at, len);
                crate::title_memory_view(at, len, section as usize, 0);
                at
            } else {
                VirtualAlloc(
                    std::ptr::null(),
                    len,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                ) as usize
            }
        };
        assert_ne!(at, 0);
        at
    }

    fn memory(len: usize) -> *mut u8 {
        // SAFETY: a plain allocation.
        unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
            .cast()
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }
    }

    /// Prepares as a submission does: one asking for all the ranges, the
    /// refreshes in several flushes, the asking's end.
    fn submission(ranges: &[(Arc<Shadow>, usize, usize)], flushes: usize) {
        // One at a time, as submissions are.
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let asked: Vec<(usize, usize)> = ranges
            .iter()
            .filter(|r| !r.0.unwatched())
            .map(|r| (r.1, r.1 + r.2))
            .collect();
        crate::watch::ask_once(&asked);
        let mut batch = Batch::default();
        for part in ranges.chunks(ranges.len().div_ceil(flushes).max(1)) {
            for (shadow, at, len) in part {
                batch.add(shadow, *at, *len);
            }
            batch.flush();
        }
        crate::watch::ask_once_end();
    }

    /// Whatever is written where, and whichever copies (of both kinds of
    /// memory, over one another, none on a page line) are refreshed in which
    /// ranges: a refreshed range holds what title memory holds.
    #[test]
    fn refreshed_ranges_hold_title_memory() {
        // SAFETY (all blocks): title memory and copies of the test's own,
        // written by this thread and, in `Batch::flush`, by the threads that
        // refresh, which are done when it returns.
        let mut random = Random(0x1234_5678_9ABC_DEF1);
        const LEN: usize = 24 * PAGE;
        let regions = [title(LEN, false), title(LEN, true)];
        let mut copies = Vec::new();
        for &region in &regions {
            for (from, to) in [
                (0, LEN),
                (100, LEN - 5000),
                (3 * PAGE + 777, 9 * PAGE + 10),
                (8 * PAGE, 8 * PAGE + 300),
                (PAGE, 20 * PAGE),
            ] {
                let data = memory(to - from);
                copies.push((
                    Shadow::unbacked((region + from) as u64, data, (to - from) as u64),
                    data,
                ));
            }
        }
        let byte = |at: usize| unsafe { (at as *const u8).read_volatile() };
        for round in 0..600 {
            for _ in 0..random.below(4) {
                let at = regions[random.below(2)] + random.below(LEN - 64);
                let n = 1 + random.below(60);
                for i in 0..n {
                    unsafe { ((at + i) as *mut u8).write_volatile(random.below(256) as u8) };
                }
            }
            let mut ranges = Vec::new();
            for (shadow, _) in &copies {
                if random.below(3) == 0 {
                    continue;
                }
                let (start, len) = shadow.span();
                let (start, len) = (start as usize, len as usize);
                // Often the range of the time before, as a list's is.
                let from = if random.below(2) == 0 {
                    0
                } else {
                    random.below(len)
                };
                let n = if random.below(2) == 0 {
                    len - from
                } else {
                    1 + random.below(len - from)
                };
                ranges.push((shadow.clone(), start + from, n));
            }
            if ranges.is_empty() {
                continue;
            }
            let flushes = 1 + random.below(3);
            submission(&ranges, flushes);
            for (shadow, at, n) in &ranges {
                let data = copies.iter().find(|c| Arc::ptr_eq(&c.0, shadow)).unwrap().1;
                let start = shadow.span().0 as usize;
                let same = unsafe {
                    std::slice::from_raw_parts(*at as *const u8, *n)
                        == std::slice::from_raw_parts(data.add(at - start), *n)
                };
                assert!(
                    same,
                    "round {round}: {at:#x}+{n:#x} of a copy at {start:#x}; first byte {}",
                    byte(*at)
                );
            }
        }
    }

    /// A range nothing wrote is known to be as it was, at its ends too, and
    /// is so no more once something wrote it.
    #[test]
    fn unchanged_ranges_are_known() {
        for view in [false, true] {
            let region = title(8 * PAGE, view);
            // (A page read for the first time counts as written.)
            // SAFETY: the test's own memory.
            unsafe { std::ptr::write_bytes(region as *mut u8, 1, 8 * PAGE) };
            let data = memory(8 * PAGE);
            let copy = Shadow::unbacked(region as u64, data, (8 * PAGE) as u64);
            // Ends in the middle of pages.
            let (at, len) = (region + 500, 5 * PAGE);
            let look = |expected: bool, what: &str| {
                // The submission's one asking, which takes two ranges. (Again
                // if a submission of another test ended it.)
                let mut known = false;
                for _ in 0..100 {
                    crate::watch::ask_once(&[
                        (at, at + len),
                        (region + 7 * PAGE, region + 8 * PAGE),
                    ]);
                    known = copy.nothing_new(at, len);
                    if known || !expected {
                        break;
                    }
                }
                assert_eq!(known, expected, "view {view}: {what}");
                let copied = copy.update(at, len);
                crate::watch::ask_once_end();
                copied
            };
            assert_eq!(look(false, "never taken"), len);
            assert_eq!(look(true, "taken"), 0);
            assert_eq!(look(true, "taken"), 0);
            // SAFETY: the test's own memory.
            unsafe { ((region + 600) as *mut u8).write_volatile(1) };
            // (The kernel names the 4 KiB, the guards only the block.)
            assert_eq!(
                look(false, "written at its end"),
                if view { PAGE } else { 4096 } - 500
            );
            assert_eq!(look(true, "taken again"), 0);
            // Outside the range, on its last page.
            // SAFETY: as above.
            unsafe { ((region + 5 * PAGE + 600) as *mut u8).write_volatile(1) };
            assert_eq!(look(false, "written on its last page"), 500);
            // A longer range was never taken whole.
            assert!(!copy.nothing_new(region, 6 * PAGE));
        }
    }
}

#[cfg(test)]
mod batch {
    // Batch::texture_due lives here; `mod tests` is already taken at the top of this file
    use super::Batch;
    use std::sync::Arc;

    #[test]
    fn a_texture_is_checked_once_per_submission() {
        let mut batch = Batch::default();
        let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
        // The first list sampling each texture checks it ...
        assert!(batch.texture_due(&a));
        assert!(batch.texture_due(&b));
        // ... later lists of the same submission do not.
        assert!(!batch.texture_due(&a));
        assert!(!batch.texture_due(&a.clone()));
        assert!(!batch.texture_due(&b));
    }

    #[test]
    fn title_writes_make_textures_due_again() {
        let mut batch = Batch::default();
        let a = Arc::new(1u32);
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A copy into title memory or work that may write it may have
        // changed the texture's memory.
        batch.title_written();
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A fresh submission starts over.
        let mut next = Batch::default();
        assert!(next.texture_due(&a));
    }

    /// The hashing a submission does for textures in physical-page memory,
    /// with every list checking the textures it samples (before) and with
    /// each checked once (after). Run with
    /// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
    #[test]
    #[ignore = "benchmark"]
    fn texture_checks_per_submission() {
        const TEXTURES: usize = 48;
        const SIZE: usize = 4 << 20;
        const LISTS: usize = 12;
        let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
            .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
            .collect();
        let submit = |dedupe: bool| {
            let mut batch = Batch::default();
            let mut hashed = 0usize;
            let started = crate::clock::Instant::now();
            for _ in 0..LISTS {
                for t in &textures {
                    if !dedupe || batch.texture_due(t) {
                        std::hint::black_box(blake3::hash(t));
                        hashed += 1;
                    }
                }
            }
            (started.elapsed(), hashed)
        };
        submit(false); // warm up
        let (before, n_before) = submit(false);
        let (after, n_after) = submit(true);
        assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
        println!(
            "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
             before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
            SIZE >> 20,
            before.as_secs_f64() / after.as_secs_f64()
        );
    }

    #[test]
    fn textures_are_kept_while_the_card_has_room() {
        use super::vram_keep;
        let gib = 1 << 30;
        assert_eq!(vram_keep(100 * gib, 79 * gib).0, 600_000);
        // Past 80%: gentle/active/urgent capped sweeps below the admission line.
        assert_eq!(vram_keep(100 * gib, 82 * gib), (4_000, 192 << 20));
        assert_eq!(vram_keep(100 * gib, 88 * gib), (2_000, 384 << 20));
        assert_eq!(vram_keep(100 * gib, 95 * gib), (1_200, 512 << 20));
        assert_eq!(vram_keep(0, 7).0, 5_000);
        // By the line (`VICTORY_TEXTURE_KEEP=line`): at 86 the rule as it is, at 72 all of it
        // 14 lower.
        for used in [0, 79, 80, 82, 86, 88, 92, 95, 120] {
            assert_eq!(super::vram_keep_at(100 * gib, used * gib, 86), vram_keep(100 * gib, used * gib));
        }
        assert_eq!(super::vram_keep_at(100 * gib, 65 * gib, 72).0, 600_000);
        assert_eq!(super::vram_keep_at(100 * gib, 66 * gib, 72), (4_000, 192 << 20));
        assert_eq!(super::vram_keep_at(100 * gib, 72 * gib, 72), (2_000, 384 << 20));
        assert_eq!(super::vram_keep_at(100 * gib, 78 * gib, 72), (1_200, 512 << 20));
    }

    #[test]
    fn room_in_blocks_goes_by_what_textures_hold() {
        use super::vram_plan;
        let gib = 1u64 << 30;
        let plan = |used: u64, free: u64, open: bool| {
            let k = vram_plan(100 * gib, used * gib, 0, 0, free * gib, open);
            (k.idle_ms, k.back, k.room_ms, k.room)
        };
        // Under 80 % of the card: kept for minutes, nothing goes back.
        assert_eq!(plan(79, 0, true), (600_000, 0, 600_000, u64::MAX));
        // The card at 88 %, textures at 76 %: blocks go back as before, no
        // texture goes for room.
        assert_eq!(plan(88, 12, true), (2_000, 384 << 20, 2_000, 0));
        // Textures at 82 %: room is made of what was idle 4 s, not 2.
        assert_eq!(plan(88, 6, true), (2_000, 384 << 20, 4_000, 192 << 20));
        // No free space in blocks: the card's share and the textures' agree.
        assert_eq!(plan(88, 0, true), (2_000, 384 << 20, 2_000, 384 << 20));
        // Admissions closed: by the card alone, free space or not.
        assert_eq!(plan(88, 12, false), (2_000, 384 << 20, 2_000, 384 << 20));
        assert_eq!(plan(95, 12, false), (1_200, 512 << 20, 1_200, 512 << 20));
        // Never sooner for room than for the card, whatever is asked.
        for used in 70..100 {
            for free in 0..30 {
                for open in [false, true] {
                    let (idle_ms, _, room_ms, _) = plan(used, free, open);
                    assert!(room_ms >= idle_ms, "{used} {free} {open}");
                }
            }
        }
        // Aligned to a 90% line (>=16 GiB default): textures stay kept through
        // 83% and begin gentle eviction at 84% rather than 80%.
        let plan_at = |used: u64, free: u64, open: bool, line: u64| {
            let k = super::vram_plan_at(100 * gib, used * gib, 0, 0, free * gib, open, line);
            (k.idle_ms, k.back, k.room_ms, k.room)
        };
        assert_eq!(plan_at(83, 0, true, 90), (600_000, 0, 600_000, u64::MAX));
        assert_eq!(
            plan_at(86, 0, true, 90),
            (4_000, 192 << 20, 4_000, 192 << 20)
        );
        assert_eq!(
            plan_at(90, 0, true, 90),
            (2_000, 384 << 20, 2_000, 384 << 20)
        );
    }

    #[test]
    fn ram_idle_ms_scales_with_pressure() {
        let ram_idle_ms = super::ram_idle_for;
        assert_eq!(ram_idle_ms(Some(12 << 30)), 300_000);
        assert_eq!(ram_idle_ms(Some((12 << 30) - 1)), 10_000);
        let gib = 1024 * 1024 * 1024;
        // Normal (>= 4 GiB)
        assert_eq!(ram_idle_ms(Some(8 * gib)), 10_000);
        assert_eq!(ram_idle_ms(Some(4 * gib)), 10_000);
        // Moderate (2 GiB..4 GiB)
        assert_eq!(ram_idle_ms(Some(4 * gib - 1)), 5_000);
        assert_eq!(ram_idle_ms(Some(2 * gib)), 5_000);
        // High (< 2 GiB)
        assert_eq!(ram_idle_ms(Some(2 * gib - 1)), 2_000);
        assert_eq!(ram_idle_ms(Some(0)), 2_000);
        // Missing falls back to normal
        assert_eq!(ram_idle_ms(None), 10_000);
    }

    #[test]
    fn frame_paced_bury_lag_bounds_retired_and_landed_flights() {
        use super::{BURY_LAG, BURY_LAG_FRAMES, BURY_LAG_MIN, bury_ready, land_should_drain};
        // An object retired before the first submission waits for the same lag.
        assert!(!bury_ready(0, 0, 0, 0));
        assert!(!bury_ready(0, 0, BURY_LAG_MIN - 1, BURY_LAG_FRAMES));
        assert!(bury_ready(0, 0, BURY_LAG_MIN, BURY_LAG_FRAMES));
        assert!(!bury_ready(0, 0, BURY_LAG - 1, 0));
        assert!(bury_ready(0, 0, BURY_LAG, 0));
        // Below minimum submission floor: never ready even if many frames elapsed.
        assert!(!bury_ready(100, 1, 100 + BURY_LAG_MIN - 1, 1000));
        // At minimum submission floor, needs BURY_LAG_FRAMES frames elapsed.
        assert!(!bury_ready(100, 10, 100 + BURY_LAG_MIN, 10 + BURY_LAG_FRAMES - 1));
        assert!(bury_ready(100, 10, 100 + BURY_LAG_MIN, 10 + BURY_LAG_FRAMES));
        // Past hard BURY_LAG cap: ready even when frames have not advanced (loading).
        assert!(bury_ready(100, 10, 100 + BURY_LAG, 10));

        // Landed flights: keep at least BURY_LAG_MIN; drain past BURY_LAG_FRAMES;
        // always drain above BURY_LAG cap even at 0 fps.
        assert!(!land_should_drain(BURY_LAG_MIN as usize, 1, 100));
        assert!(!land_should_drain(BURY_LAG_MIN as usize + 1, 10, 10 + BURY_LAG_FRAMES - 1));
        assert!(land_should_drain(BURY_LAG_MIN as usize + 1, 10, 10 + BURY_LAG_FRAMES));
        assert!(land_should_drain(BURY_LAG as usize + 1, 10, 10));
    }

    #[test]
    fn capped_local_budget_stops_driver_budget_inflation() {
        use super::capped_local_budget;
        let phys = 20_464u64 << 20;
        let cap = (u128::from(phys) * 92 / 100) as u64;
        // Normal budget below 92% physical passes through unchanged.
        assert_eq!(capped_local_budget(None, 18_814 << 20, phys), 18_814 << 20);
        // Inflated driver budget (99.8% physical after compositor spill) is capped.
        assert_eq!(capped_local_budget(None, 20_431 << 20, phys), cap);
        // Explicit env override always wins.
        assert_eq!(capped_local_budget(Some(16_000 << 20), 20_431 << 20, phys), 16_000 << 20);
        // Unknown physical VRAM falls back to live budget.
        assert_eq!(capped_local_budget(None, 20_431 << 20, 0), 20_431 << 20);
    }

    #[test]
    fn shared_memory_pressure_tightens_ram_idle_and_flags_gtt() {
        use super::{ram_idle_for_pressure, shared_memory_pressed_at};
        let gib = 1u64 << 30;
        assert!(!shared_memory_pressed_at(None));
        assert!(!shared_memory_pressed_at(Some([20 * gib, 10 * gib, 0, 15 * gib])));
        assert!(!shared_memory_pressed_at(Some([20 * gib, 10 * gib, 15 * gib, 11 * gib])));
        assert!(shared_memory_pressed_at(Some([20 * gib, 10 * gib, 15 * gib, 12 * gib])));
        // Plenty of free physical RAM still tightens from 300s -> 5s under GTT pressure.
        assert_eq!(ram_idle_for_pressure(Some(16 * gib), false), 300_000);
        assert_eq!(ram_idle_for_pressure(Some(16 * gib), true), 5_000);
        // Very low physical RAM (< 2 GiB) keeps its tighter 2s limit.
        assert_eq!(ram_idle_for_pressure(Some(gib), true), 2_000);
    }

    #[test]
    fn shared_memory_pressure_threshold_accounts_for_um_gtt_occupancy() {
        use super::shared_memory_pressed_for;
        let gib = 1u64 << 30;
        let mib = 1u64 << 20;
        // Without UM: 80% threshold (7.8 GiB / 8 GiB is pressed).
        assert!(!shared_memory_pressed_for(Some([8 * gib, 6 * gib, 8 * gib, 6 * gib]), false));
        assert!(shared_memory_pressed_for(
            Some([8 * gib, 6 * gib, 8 * gib, 7_805 * mib]),
            false
        ));
        // With UM active: 96% threshold (~95.3% baseline UM GTT is not pressed, >= 96% is).
        assert!(!shared_memory_pressed_for(
            Some([8 * gib, 6 * gib, 8 * gib, 7_805 * mib]),
            true
        ));
        assert!(shared_memory_pressed_for(
            Some([8 * gib, 6 * gib, 8 * gib, 7_865 * mib]),
            true
        ));
        // With UM active on 32+ GiB hosts (shared budget > 10 GiB): keep 80% guard.
        assert!(!shared_memory_pressed_for(
            Some([20 * gib, 10 * gib, 15 * gib, 11 * gib]),
            true
        ));
        assert!(shared_memory_pressed_for(
            Some([20 * gib, 10 * gib, 15 * gib, 12 * gib]),
            true
        ));
        assert!(!shared_memory_pressed_for(None, true));
        assert!(!shared_memory_pressed_for(Some([8 * gib, 6 * gib, 0, 8 * gib]), true));
    }

    #[test]
    fn allocator_remake_rate_limiter_caps_bursts_per_100ms() {
        use super::allocator_remake_allowed;
        let state = std::sync::atomic::AtomicU64::new(0);
        assert!(allocator_remake_allowed(&state, 1000, 2));
        assert!(allocator_remake_allowed(&state, 1020, 2));
        assert!(!allocator_remake_allowed(&state, 1099, 2));
        // Next 100 ms window resets the bucket.
        assert!(allocator_remake_allowed(&state, 1100, 2));
        assert!(allocator_remake_allowed(&state, 1150, 2));
        assert!(!allocator_remake_allowed(&state, 1199, 2));
    }
}

/// How many long frames get a line (`VICTORY_LONG_FRAMES`, 50,000 by
/// default: hours of play at two a second; 5,000 ran out 20 minutes in).
fn long_frames_told() -> u64 {
    static TOLD_MOST: OnceLock<u64> = OnceLock::new();
    *TOLD_MOST.get_or_init(|| {
        std::env::var("VICTORY_LONG_FRAMES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(50_000)
    })
}

/// A frame that took 50 ms or more from the present before it, with what
/// its own time went to (counters the second's line takes and clears are
/// read here as they stand: a frame across that take shows less): to find
/// what the hitches are, by the lines around them.
///
/// With `VICTORY_PASS_REFRESH` the line also says what the texture-slot
/// pass read aside during the frame (`crate::texture::early`):
/// `pass_read_ms`, of all its threads together, and `pass_read_mb`. That
/// reading is no part of the preparing: `texture_ms` no longer holds its
/// time (`crate::texture::Staging::refresh_aside`); `texture_mb` holds its
/// bytes as before, `pass_read_mb` says how many of them. With the switch
/// off the line is as it was.
fn long_frame() {
    static LAST: Mutex<Option<(crate::clock::Instant, [u64; 8])>> = Mutex::new(None);
    static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::clock::Instant::now();
    // (Never cleared: zeros with the switch off.)
    let aside = crate::texture::early::read_so_far();
    let counts = [
        SUBMISSION_US[0].load(Ordering::Relaxed),
        SUBMISSION_US[1].load(Ordering::Relaxed),
        PREPARING[0].load(Ordering::Relaxed),
        PREPARING[1].load(Ordering::Relaxed),
        PREPARING[2].load(Ordering::Relaxed),
        PREPARING[3].load(Ordering::Relaxed),
        aside[0],
        aside[1],
    ];
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, before)) = last.replace((now, counts)) {
        let ms = now.duration_since(at).as_secs_f64() * 1000.0;
        if ms >= 50.0 && TOLD.fetch_add(1, Ordering::Relaxed) < long_frames_told() {
            let d: Vec<u64> = counts
                .iter()
                .zip(before)
                .map(|(&c, b)| if c >= b { c - b } else { c })
                .collect();
            if crate::texture::early::threads() > 0 {
                tracing::info!(
                    ms = crate::two(ms),
                    preparing_ms = crate::two(d[0] as f64 / 1000.0),
                    gpu_wait_ms = crate::two(d[1] as f64 / 1000.0),
                    copy_ms = crate::two(d[2] as f64 / 1000.0),
                    copy_mb = crate::two(d[3] as f64 / 1e6),
                    texture_ms = crate::two(d[4] as f64 / 1000.0),
                    texture_mb = crate::two(d[5] as f64 / 1e6),
                    pass_read_ms = crate::two(d[6] as f64 / 1000.0),
                    pass_read_mb = crate::two(d[7] as f64 / 1e6),
                    "long frame"
                );
                return;
            }
            tracing::info!(
                ms = crate::two(ms),
                preparing_ms = crate::two(d[0] as f64 / 1000.0),
                gpu_wait_ms = crate::two(d[1] as f64 / 1000.0),
                copy_ms = crate::two(d[2] as f64 / 1000.0),
                copy_mb = crate::two(d[3] as f64 / 1e6),
                texture_ms = crate::two(d[4] as f64 / 1000.0),
                texture_mb = crate::two(d[5] as f64 / 1e6),
                "long frame"
            );
        }
    }
}
