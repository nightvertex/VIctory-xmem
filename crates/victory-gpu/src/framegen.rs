//! AMD FidelityFX frame generation for the frames the host upscales
//! (`VICTORY_FIDELITYFX_FRAMEGEN=1` beside `VICTORY_FIDELITYFX_DIR`). The
//! title asks for none: each host upscale's depth, motion vectors and
//! constants are kept ([`record`]), and those of the last submitted list feed
//! the next present, whose swap chain is AMD's proxy
//! (`amd_fidelityfx_framegeneration_dx12.dll`, the SDK's built-in 3.x
//! provider). It inserts the generated frames, or without the proxy ([`direct`]).
//!
//! A separate interface plane is composed over every frame instead of
//! interpolated ([`Presentation::ui_plane`]).
//!
//! shortcut: an RGBA8 swap chain only.

use std::ffi::{CStr, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_STATES, ID3D12CommandQueue, ID3D12Device,
};
use windows::Win32::Graphics::Direct3D12::{ID3D12QueryHeap, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_TYPELESS,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_TYPELESS,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC1, IDXGIFactory2, IDXGISwapChain3, IDXGISwapChain4,
};
use windows::core::Interface;

use crate::host::HostList;
use crate::resource::HostTexture;

mod slot;
pub(crate) use slot::Trigger;

const DLL: &str = "amd_fidelityfx_framegeneration_dx12.dll";
const OK: u32 = 0;
const RUNTIME_ERROR: u32 = 3;

// FidelityFX SDK v2.4.0: ffx_api.h, ffx_framegeneration.h, ffx_api_dx12.h
// and dx12/ffx_api_framegeneration_dx12.h.
const BACKEND_DX12: u64 = 2;
const GET_VERSIONS: u64 = 4;
const OVERRIDE_VERSION: u64 = 5;
const PROVIDER_VERSION: u64 = 6;
const CREATE: u64 = 0x20001;
const CONFIGURE: u64 = 0x20002;
const DISPATCH: u64 = 0x20003;
const PREPARE: u64 = 0x2000c;
const VERSION: u64 = 0x2000e;
const SWAPCHAIN_CREATE: u64 = 0x30006;
const SWAPCHAIN_WAIT: u64 = 0x30007;
const SWAPCHAIN_VERSION: u64 = 0x3000b;
const SWAPCHAIN_UI: u64 = 0x30002;
const TEXTURE_2D: u32 = 2;
const RGBA16_FLOAT: u32 = 4;
const RGBA8_UNORM: u32 = 10;
const BGRA8_UNORM: u32 = 14;
const R10G10B10A2_UNORM: u32 = 17;
const TRANSFER_SRGB: u32 = 0;
const TRANSFER_PQ: u32 = 1;
const TRANSFER_SCRGB: u32 = 2;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;
const UI_PREMULTIPLIED: u32 = 1 << 0;
// The title redraws the plane while the proxy still composes it over generated frames.
const UI_DOUBLE_BUFFERED: u32 = 1 << 1;
/// Display-resolution motion vectors, jitter cancellation, inverted and
/// infinite depth: the upscale's creation flags that also mean something here.
const MOTION_DEPTH_FLAGS: u32 = 0b11110;

/// FFX surface format ID for swap-chain formats supported by frame generation.
fn ffx_surface_format(format: DXGI_FORMAT) -> Option<u32> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => RGBA8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM => BGRA8_UNORM,
        DXGI_FORMAT_R10G10B10A2_UNORM => R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT => RGBA16_FLOAT,
        _ => return None,
    })
}

pub(crate) fn supports_format(format: DXGI_FORMAT) -> bool {
    ffx_surface_format(format).is_some()
}

pub(crate) fn same_family(texture_format: DXGI_FORMAT, swap_format: DXGI_FORMAT) -> bool {
    match swap_format {
        DXGI_FORMAT_R8G8B8A8_UNORM => matches!(
            texture_format,
            DXGI_FORMAT_R8G8B8A8_TYPELESS
                | DXGI_FORMAT_R8G8B8A8_UNORM
                | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        ),
        DXGI_FORMAT_B8G8R8A8_UNORM => matches!(
            texture_format,
            DXGI_FORMAT_B8G8R8A8_TYPELESS
                | DXGI_FORMAT_B8G8R8A8_UNORM
                | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        ),
        DXGI_FORMAT_R10G10B10A2_UNORM => matches!(
            texture_format,
            DXGI_FORMAT_R10G10B10A2_TYPELESS | DXGI_FORMAT_R10G10B10A2_UNORM
        ),
        DXGI_FORMAT_R16G16B16A16_FLOAT => matches!(
            texture_format,
            DXGI_FORMAT_R16G16B16A16_TYPELESS | DXGI_FORMAT_R16G16B16A16_FLOAT
        ),
        _ => false,
    }
}

fn is_hdr_with(format: DXGI_FORMAT, hdr_enabled: bool) -> bool {
    format == DXGI_FORMAT_R16G16B16A16_FLOAT
        || (format == DXGI_FORMAT_R10G10B10A2_UNORM && hdr_enabled)
}

fn is_hdr(format: DXGI_FORMAT) -> bool {
    is_hdr_with(format, crate::host::hdr())
}

fn transfer_and_luminance_with(
    format: DXGI_FORMAT,
    hdr_enabled: bool,
    hdr_nits: f32,
) -> (u32, [f32; 2]) {
    match format {
        DXGI_FORMAT_R16G16B16A16_FLOAT => (TRANSFER_SCRGB, [0.0, 80.0]),
        DXGI_FORMAT_R10G10B10A2_UNORM if hdr_enabled => (TRANSFER_PQ, [0.0, hdr_nits]),
        _ => (TRANSFER_SRGB, [0.0, 0.0]),
    }
}

fn transfer_and_luminance(format: DXGI_FORMAT) -> (u32, [f32; 2]) {
    transfer_and_luminance_with(format, crate::host::hdr(), crate::host::hdr_nits())
}
const NO_SWAPCHAIN_CONTEXT_NOTIFY: u32 = 1 << 3;
const DEBUG_PACING_LINES: u32 = 1 << 4;
/// Tear lines, reset indicators, debug view and pacing lines.
const DEBUG_FLAGS: u32 = 0b111 | DEBUG_PACING_LINES;
const FFX_USAGE_UAV: u32 = 1 << 1;
const FFX_COMPUTE_READ: u32 = 1 << 2;
const FFX_PIXEL_READ: u32 = 1 << 3;
const HOST_NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;

#[repr(C)]
struct Header {
    kind: u64,
    next: *mut Header,
}

fn header(kind: u64) -> Header {
    Header {
        kind,
        next: null_mut(),
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Resource {
    resource: *mut c_void,
    description: [u32; 8],
    state: u32,
}

#[repr(C)]
struct BackendDx12 {
    header: Header,
    device: *mut c_void,
}

#[repr(C)]
struct Version {
    header: Header,
    version: u32,
}

#[repr(C)]
struct Versions {
    header: Header,
    effect: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const std::ffi::c_char,
}

#[repr(C)]
struct ProviderOverride {
    header: Header,
    id: u64,
}

#[repr(C)]
struct SwapchainDesc {
    header: Header,
    output: *mut *mut c_void,
    hwnd: HWND,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    fullscreen_desc: *const c_void,
    factory: *mut c_void,
    queue: *mut c_void,
}

#[repr(C)]
struct Create {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

type Callback = unsafe extern "C" fn(*mut Generate, *mut c_void) -> u32;

#[repr(C)]
struct Configure {
    header: Header,
    swapchain: *mut c_void,
    present_callback: *const c_void,
    present_user: *mut c_void,
    generate_callback: Option<Callback>,
    generate_user: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    id: u64,
}

#[repr(C)]
struct Prepare {
    header: Header,
    id: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    scale: [f32; 2],
    time_ms: f32,
    reset: bool,
    camera: [f32; 4],
    depth: Resource,
    motion: Resource,
    camera_position: [f32; 3],
    camera_up: [f32; 3],
    camera_right: [f32; 3],
    camera_forward: [f32; 3],
}

#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    color: Resource,
    output: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    id: u64,
}

#[repr(C)]
struct RegisterUi {
    header: Header,
    resource: Resource,
    flags: u32,
}

#[repr(C)]
struct ProviderVersion {
    header: Header,
    id: u64,
    name: *const std::ffi::c_char,
}

const _: () = {
    use std::mem::offset_of;

    // x64 offsets, so a reordered field fails even at the same size.
    assert!(size_of::<Resource>() == 48);
    assert!(offset_of!(Resource, state) == 40);
    assert!(size_of::<Versions>() == 56);
    assert!(offset_of!(Versions, names) == 48);
    assert!(size_of::<ProviderOverride>() == 24);
    assert!(size_of::<SwapchainDesc>() == 64);
    assert!(offset_of!(SwapchainDesc, queue) == 56);
    assert!(size_of::<Create>() == 40);
    assert!(offset_of!(Create, max_render) == 28);
    assert!(size_of::<Configure>() == 144);
    assert!(offset_of!(Configure, enabled) == 56);
    assert!(offset_of!(Configure, id) == 136);
    assert!(size_of::<Prepare>() == 232);
    assert!(offset_of!(Prepare, depth) == 88);
    assert!(offset_of!(Prepare, motion) == 136);
    assert!(offset_of!(Generate, color) == 24);
    assert!(offset_of!(Generate, count) == 264);
    assert!(offset_of!(Generate, reset) == 268);
    assert!(offset_of!(Generate, transfer) == 272);
    assert!(offset_of!(Generate, luminance) == 276);
    assert!(offset_of!(Generate, rect) == 284);
    assert!(offset_of!(Generate, id) == 304);
    assert!(size_of::<Generate>() == 312);
    assert!(offset_of!(RegisterUi, flags) == 64);
};

type CreateFn = unsafe extern "C" fn(*mut *mut c_void, *mut Header, *const c_void) -> u32;
type DestroyFn = unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> u32;
type CallFn = unsafe extern "C" fn(*mut *mut c_void, *mut Header) -> u32;

struct Api {
    create: CreateFn,
    destroy: DestroyFn,
    configure: CallFn,
    query: CallFn,
    dispatch: CallFn,
    generator: u64,
    swapchain: u64,
}

static API: OnceLock<Api> = OnceLock::new();

/// The id of a provider of `effect` whose version is `version` (a prefix
/// when it ends in a dot). A null device lists the SDK's built-in providers.
fn find_provider(query: CallFn, effect: u64, device: *mut c_void, version: &[u8]) -> Option<u64> {
    let mut count = 0;
    let mut versions = Versions {
        header: header(GET_VERSIONS),
        effect,
        device,
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    // SAFETY: a null context asks for the versions; the description and its
    // count live through both calls.
    if unsafe { query(null_mut(), &mut versions.header) } != OK || !(1..=64).contains(&count) {
        return None;
    }
    let mut ids = vec![0; count as usize];
    let mut names = vec![null(); count as usize];
    versions.ids = ids.as_mut_ptr();
    versions.names = names.as_mut_ptr();
    // SAFETY: both arrays hold `count` entries.
    if unsafe { query(null_mut(), &mut versions.header) } != OK {
        return None;
    }
    ids.into_iter().zip(names).find_map(|(id, name)| {
        if id == 0 || name.is_null() {
            return None;
        }
        // SAFETY: the API's version names are static and NUL-terminated.
        let name = unsafe { CStr::from_ptr(name) }.to_bytes();
        let matches = if version.ends_with(b".") {
            name.starts_with(version)
        } else {
            name == version
        };
        matches.then_some(id)
    })
}

/// Selects a 4.x provider for `effect` on `device` (which enables ML providers
/// hidden from a null-device query), falling back to the built-in `fallback`.
fn select_provider(
    query: CallFn,
    effect: u64,
    device: *mut c_void,
    fallback: u64,
) -> (u64, bool) {
    match find_provider(query, effect, device, b"4.") {
        Some(id) => (id, id != fallback),
        None => (fallback, false),
    }
}

/// Loads AMD's frame generation from `dir`, which turns it on: the DLL's
/// path, or why not.
pub(crate) fn load(dir: &Path) -> Result<String, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    // The search flags below want a full path.
    let path = std::path::absolute(dir.join(DLL)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {DLL} there"));
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let search = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: a NUL-terminated path; its own folder and System32 only.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), search) };
    if module.is_null() {
        return Err(format!(
            "{DLL} did not load ({})",
            std::io::Error::last_os_error()
        ));
    }
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {}", name.to_string_lossy()))
    };
    // SAFETY: the API's exports, with their signatures.
    let api = unsafe {
        let query = std::mem::transmute::<*const c_void, CallFn>(find(c"ffxQuery")?);
        Api {
            create: std::mem::transmute::<*const c_void, CreateFn>(find(c"ffxCreateContext")?),
            destroy: std::mem::transmute::<*const c_void, DestroyFn>(find(c"ffxDestroyContext")?),
            configure: std::mem::transmute::<*const c_void, CallFn>(find(c"ffxConfigure")?),
            dispatch: std::mem::transmute::<*const c_void, CallFn>(find(c"ffxDispatch")?),
            generator: find_provider(query, CREATE, null_mut(), b"4.")
                .or_else(|| find_provider(query, CREATE, null_mut(), b"3."))
                .ok_or("no built-in Frame Generation 4 or 3 provider")?,
            swapchain: find_provider(query, SWAPCHAIN_CREATE, null_mut(), b"4.")
                .or_else(|| find_provider(query, SWAPCHAIN_CREATE, null_mut(), b"3."))
                .ok_or("no built-in Frame Generation 4 or 3 swap chain provider")?,
            query,
        }
    };
    let _ = API.set(api);
    Ok(path.display().to_string())
}

pub(crate) fn enabled() -> bool {
    API.get().is_some() && !proxy_failed()
}

static ARMED: AtomicBool = AtomicBool::new(false);
static PROXY_FAILED: AtomicBool = AtomicBool::new(false);

pub(crate) fn proxy_failed() -> bool {
    PROXY_FAILED.load(Ordering::Acquire)
}

pub(crate) fn hud_tag() -> &'static str {
    match (enabled(), ARMED.load(Ordering::Relaxed)) {
        (false, _) => "FG:OFF",
        (true, false) => "FG:IDLE",
        (true, true) if direct() => "FG:DIRECT",
        (true, true) => "FG:ON",
    }
}

// Exactly "1", as run.conf writes an empty `VAR=` for off.
fn direct_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_FIDELITYFX_FRAMEGEN_DIRECT").is_some_and(|v| v == "1")
    })
}

pub(crate) fn direct() -> bool {
    API.get().is_some() && direct_switch()
}

static DIRECT_WARNED: AtomicBool = AtomicBool::new(false);
static DIRECT_CONFIGURED: AtomicBool = AtomicBool::new(false);
static DIRECT_REFUSED: AtomicBool = AtomicBool::new(false);

const REAL: usize = 0;
const GEN: usize = 1;
const PRESENT_US: usize = 2;
const PRESENT_MAX_US: usize = 3;
const PLAIN: usize = 4;
const RESETS: usize = 5;
const TIMED: usize = 6;
const MARK_US: usize = 7;
const MARKS: usize = 5;
static DIRECT_STATS: [AtomicU64; MARK_US + MARKS - 1] =
    [const { AtomicU64::new(0) }; MARK_US + MARKS - 1];

/// A present of the direct path: `generated` or real, `us` inside `Present`.
pub(crate) fn direct_presented(generated: bool, us: u64) {
    DIRECT_STATS[if generated { GEN } else { REAL }].fetch_add(1, Ordering::Relaxed);
    DIRECT_STATS[PRESENT_US].fetch_add(us, Ordering::Relaxed);
    DIRECT_STATS[PRESENT_MAX_US].fetch_max(us, Ordering::Relaxed);
}

/// A real frame the direct path showed without generating one before it.
pub(crate) fn direct_plain() {
    DIRECT_STATS[PLAIN].fetch_add(1, Ordering::Relaxed);
    direct_broken();
}

pub(crate) fn direct_broken() {
    slotting().broken();
}

/// Lists the title's submissions were made of so far.
static UNITS: AtomicU64 = AtomicU64::new(0);
/// The unit count at which the deferred real present is due.
static DUE: AtomicU64 = AtomicU64::new(u64::MAX);
/// The lowest submission number whose landing the slot waits for.
static WATCH: AtomicU64 = AtomicU64::new(u64::MAX);
static DEFERRED: AtomicBool = AtomicBool::new(false);

fn slotting() -> std::sync::MutexGuard<'static, slot::Slot> {
    static SLOT: Mutex<slot::Slot> = Mutex::new(slot::Slot::new());
    SLOT.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn after_submit(units: usize) {
    let n = UNITS.fetch_add(units as u64, Ordering::Relaxed) + units as u64;
    if n >= DUE.load(Ordering::Relaxed)
        && let Some(host) = crate::host::host()
    {
        host.present_deferred(Trigger::Units);
    }
}

/// Whether a real frame is still deferred.
pub(crate) fn idle() -> bool {
    if !DEFERRED.load(Ordering::Relaxed) {
        return false;
    }
    let (started, finished) = crate::host::submissions();
    let due = slotting().idle_due(Instant::now(), finished >= started);
    if due && let Some(host) = crate::host::host() {
        host.present_deferred(Trigger::Idle);
    }
    DEFERRED.load(Ordering::Relaxed)
}

/// Maximum sleep duration before [`idle`] could trigger a deferred real
/// present (`None` when nothing is deferred).
pub(crate) fn idle_wait() -> Option<std::time::Duration> {
    if !DEFERRED.load(Ordering::Relaxed) {
        return None;
    }
    let (started, finished) = crate::host::submissions();
    slotting().idle_wait(Instant::now(), finished >= started)
}

/// Submissions up to `number` landed at `at`; called after `FINISHED` holds it.
pub(crate) fn landed(number: u64, at: Instant) {
    // Pairs with the fence in `watch`: either we see its WATCH or it sees our FINISHED.
    std::sync::atomic::fence(Ordering::SeqCst);
    if number >= WATCH.load(Ordering::Relaxed) {
        let mut slot = slotting();
        slot.landed(number, at);
        WATCH.store(slot.watching(), Ordering::Relaxed);
    }
    if DEFERRED.load(Ordering::Relaxed) {
        let (started, finished) = crate::host::submissions();
        if finished >= started {
            crate::queue::wake_idle();
        }
    }
}

fn watch(slot: &mut slot::Slot, now: Instant) {
    WATCH.store(slot.watching(), Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::SeqCst);
    let (_, finished) = crate::host::submissions();
    if finished >= slot.watching() {
        slot.landed(finished, now);
        WATCH.store(slot.watching(), Ordering::Relaxed);
    }
}

/// The present list `fg` was sent, its generated frame presented and its real frame deferred.
pub(crate) fn deferred(fg: u64) {
    let mut slot = slotting();
    let now = Instant::now();
    let due = slot.sent(fg, UNITS.load(Ordering::Relaxed), now);
    watch(&mut slot, now);
    DUE.store(due, Ordering::Relaxed);
    DEFERRED.store(true, Ordering::Relaxed);
}

/// The deferred real frame was presented by `trigger`.
pub(crate) fn deferred_presented(trigger: Trigger) {
    DUE.store(u64::MAX, Ordering::Relaxed);
    DEFERRED.store(false, Ordering::Relaxed);
    let (started, finished) = crate::host::submissions();
    let mut slot = slotting();
    let now = Instant::now();
    slot.presented(trigger, now, started, finished);
    watch(&mut slot, now);
}

/// Drops the upscale's inputs no present will take, so the next ones do not count as replacing them.
pub(crate) fn discard_inputs() {
    drop(take_inputs());
}

/// The `fg_direct` stats line over the last `seconds`.
pub(crate) fn direct_line(seconds: f64) {
    if !direct() || seconds <= 0.0 {
        return;
    }
    let take = |i: usize| DIRECT_STATS[i].swap(0, Ordering::Relaxed);
    let [
        real,
        generated,
        present_us,
        present_max_us,
        plain,
        resets,
        timed,
    ] = [REAL, GEN, PRESENT_US, PRESENT_MAX_US, PLAIN, RESETS, TIMED].map(take);
    let [prepare, inputs, interp, compose] =
        [0, 1, 2, 3].map(|i| take(MARK_US + i) as f64 / 1e3 / timed.max(1) as f64);
    let presents = (real + generated).max(1) as f64;
    let slotted = slotting().take_stats();
    let frames = slotted.frames.max(1) as f64;
    let gaps = slotted.gaps.max(1) as f64;
    tracing::info!(
        target: "stats",
        real = crate::two(real as f64 / seconds),
        gen = crate::two(generated as f64 / seconds),
        without_gen = crate::two(plain as f64 / seconds),
        resets,
        present_ms = crate::two(present_us as f64 / 1e3 / presents),
        present_max_ms = crate::two(present_max_us as f64 / 1e3),
        fg_prepare_ms = crate::two(prepare),
        fg_inputs_ms = crate::two(inputs),
        fg_interp_ms = crate::two(interp),
        fg_compose_ms = crate::two(compose),
        timed,
        slot_units = slotted.units,
        slot_title = slotted.title,
        slot_idle = slotted.idle,
        slot_flush = slotted.flush,
        f = crate::two(slotted.f_sum / frames),
        w = crate::two(slotted.w_sum as f64 / frames),
        gap_ms = crate::two(slotted.gap_ms_sum / gaps),
        half_ms = crate::two(slotted.half_ms_sum / gaps),
        "fg_direct"
    );
}

static CAMERA_SOURCE: OnceLock<fn() -> Option<crate::external::Camera>> = OnceLock::new();

pub(crate) fn set_camera_source(source: fn() -> Option<crate::external::Camera>) {
    let _ = CAMERA_SOURCE.set(source);
}

pub(crate) fn read_camera() -> Option<crate::external::Camera> {
    CAMERA_SOURCE.get().and_then(|read| read())
}

/// Validates the title's viewport camera against the upscaler dispatch and
/// extracts `[right, up, forward, position]` in world space.
fn camera_axes(
    camera: &crate::external::Camera,
    frame: &crate::external::FrameInputs,
) -> Option<[[f32; 3]; 4]> {
    let m = camera.matrix;
    let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
    let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    if ![right, up, back, at].iter().flatten().all(|v| v.is_finite()) {
        return None;
    }
    let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
    let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
    if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
        return None;
    }
    let (near, far) = (
        f64::from(camera.near.min(camera.far)),
        f64::from(camera.near.max(camera.far)),
    );
    let fov = f64::from(camera.fov_degrees).to_radians();
    let aspect = f64::from(camera.aspect);
    if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
        return None;
    }
    let (least, most) = (
        f64::from(frame.camera[0].min(frame.camera[1])),
        f64::from(frame.camera[0].max(frame.camera[1])),
    );
    let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
    if !(close(near, least) && close(far, most) && close(fov, f64::from(frame.camera[2]))) {
        return None;
    }
    let cast = |a: [f64; 3], sign: f64| [(a[0] * sign) as f32, (a[1] * sign) as f32, (a[2] * sign) as f32];
    Some([cast(right, 1.0), cast(up, 1.0), cast(back, -1.0), cast(at, 1.0)])
}

/// An upscaled frame's depth and motion host copies, held until the
/// present that reads them has run, and its constants.
#[derive(Clone)]
pub(crate) struct Inputs {
    pub(crate) depth: Arc<HostTexture>,
    pub(crate) motion: Arc<HostTexture>,
    pub(crate) frame: crate::external::FrameInputs,
    pub(crate) camera: Option<crate::external::Camera>,
}

// SAFETY: D3D12 resources are free-threaded; the rest is plain data.
unsafe impl Send for Inputs {}
// SAFETY: as above.
unsafe impl Sync for Inputs {}

static SUBMITTED: Mutex<Option<Inputs>> = Mutex::new(None);

/// At an upscale recorded into `list`: once the list is submitted, its
/// inputs feed the next present, which runs after it on the queue.
pub(crate) fn record(list: &HostList, inputs: Inputs) {
    list.defer_host(move || {
        let replaced = SUBMITTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(inputs.clone())
            .is_some();
        if replaced {
            let n = REPLACED.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!(n, "FidelityFX frame generation: an upscale's inputs replaced before a present took them");
            }
        }
    });
}

static REPLACED: AtomicU64 = AtomicU64::new(0);
static MISSED: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_FIDELITYFX_FRAMEGEN_DEBUG`; NO_SWAPCHAIN_CONTEXT_NOTIFY is masked out as it would break the proxy.
fn debug_flags() -> u32 {
    static FLAGS: OnceLock<u32> = OnceLock::new();
    *FLAGS.get_or_init(|| {
        std::env::var("VICTORY_FIDELITYFX_FRAMEGEN_DEBUG")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0)
            & DEBUG_FLAGS
    })
}

fn take_inputs() -> Option<Inputs> {
    SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

struct Context {
    api: &'static Api,
    handle: *mut c_void,
}

// SAFETY: the presenter's mutex serializes every use, including the
// callbacks the proxy makes during Present.
unsafe impl Send for Context {}

impl Context {
    fn create(api: &'static Api, desc: &mut Header) -> Result<Self, u32> {
        let mut ctx = Self {
            api,
            handle: null_mut(),
        };
        // SAFETY: the typed chain and the handle slot live through the call.
        let code = unsafe { (api.create)(&mut ctx.handle, desc, null()) };
        if code == OK && !ctx.handle.is_null() {
            Ok(ctx)
        } else {
            Err(code)
        }
    }

    fn configure(&self, desc: &mut Configure) -> u32 {
        self.configure_raw(&mut desc.header)
    }

    fn configure_raw(&self, desc: &mut Header) -> u32 {
        // SAFETY: our context and a matching description.
        unsafe { (self.api.configure)(&mut { self.handle }, desc) }
    }

    fn dispatch(&self, desc: &mut Header) -> u32 {
        // SAFETY: our context and a matching description.
        unsafe { (self.api.dispatch)(&mut { self.handle }, desc) }
    }

    fn provider(&self) -> String {
        let mut q = ProviderVersion {
            header: header(PROVIDER_VERSION),
            id: 0,
            name: null(),
        };
        // SAFETY: a provider query on our context.
        let code = unsafe { (self.api.query)(&mut { self.handle }, &mut q.header) };
        if code != OK || q.name.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated name the DLL keeps.
        unsafe { CStr::from_ptr(q.name) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: owned, and no present that names it is in the air.
        unsafe { (self.api.destroy)(&mut self.handle, null()) };
    }
}

struct Generator {
    context: Context,
    generated: AtomicU64,
    error: AtomicU32,
}

impl Generator {
    fn fail(&self, code: u32) {
        let _ = self
            .error
            .compare_exchange(OK, code, Ordering::AcqRel, Ordering::Acquire);
    }
}

unsafe extern "C" fn generate(desc: *mut Generate, user: *mut c_void) -> u32 {
    // SAFETY: `user` is the boxed generator we configured; `desc` is the
    // SDK's live description.
    let g = unsafe { &*user.cast::<Generator>() };
    let failed = g.error.load(Ordering::Acquire);
    if failed != OK {
        return failed;
    }
    // SAFETY: as above.
    let code = unsafe { (g.context.api.dispatch)(&mut { g.context.handle }, desc.cast()) };
    if code == OK {
        // SAFETY: as above; the SDK may have updated the count.
        let count = unsafe { std::ptr::addr_of!((*desc).count).read() };
        g.generated.fetch_add(u64::from(count), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::GeneratedFrames, u64::from(count));
    } else {
        g.fail(code);
    }
    code
}

/// Frame generation for one presenter: the proxy swap chain's context and
/// the generator for the current sizes.
pub(crate) struct Presentation {
    api: &'static Api,
    format: DXGI_FORMAT,
    /// `None` on the direct path.
    proxy: Option<Context>,
    pub(crate) direct: Option<Direct>,
    generator: Option<Box<Generator>>,
    key: Option<([u32; 2], [u32; 2], u32)>,
    armed: bool,
    next_id: u64,
    continuous: u64,
    last_frame: u64,
    base_presents: u32,
    logged: bool,
    held: Option<Inputs>,
    ui_registered: bool,
    ui_texture: Option<ID3D12Resource>,
    retry_after: Option<Instant>,
}

impl Presentation {
    /// The proxy swap chain for `hwnd`, in place of a plain one; `None` when
    /// off, for another format, or if the SDK refuses it.
    pub(crate) fn create(
        factory: &IDXGIFactory2,
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        hwnd: HWND,
        desc: &DXGI_SWAP_CHAIN_DESC1,
    ) -> Option<(IDXGISwapChain3, Self)> {
        if proxy_failed() {
            return None;
        }
        let api = API.get()?;
        if !supports_format(desc.Format) {
            tracing::warn!(
                format = desc.Format.0,
                "FidelityFX frame generation: unsupported swap chain format; presenting without it"
            );
            return None;
        }
        let (swapchain_id, with_device) =
            select_provider(api.query, SWAPCHAIN_CREATE, device.as_raw(), api.swapchain);
        let create_with = |id: u64| -> Result<(Context, *mut c_void), u32> {
            let mut version = Version {
                header: header(SWAPCHAIN_VERSION),
                version: 4 << 22,
            };
            let mut provider = ProviderOverride {
                header: Header {
                    kind: OVERRIDE_VERSION,
                    next: &mut version.header,
                },
                id,
            };
            let mut output = null_mut();
            let mut args = SwapchainDesc {
                header: Header {
                    kind: SWAPCHAIN_CREATE,
                    next: &mut provider.header,
                },
                output: &mut output,
                hwnd,
                desc,
                fullscreen_desc: null(),
                factory: factory.as_raw(),
                queue: queue.as_raw(),
            };
            let proxy = Context::create(api, &mut args.header)?;
            Ok((proxy, output))
        };
        let (proxy, output, with_device) = match create_with(swapchain_id) {
            Ok((proxy, output)) => (proxy, output, with_device),
            Err(code) if with_device => {
                tracing::warn!(
                    code,
                    "FidelityFX frame generation: device 4.x proxy swap chain failed; falling back to built-in provider"
                );
                let (proxy, output) = create_with(api.swapchain)
                    .inspect_err(|code| {
                        tracing::warn!(
                            code,
                            "FidelityFX frame generation: no proxy swap chain; presenting without it"
                        )
                    })
                    .ok()?;
                (proxy, output, false)
            }
            Err(code) => {
                tracing::warn!(
                    code,
                    "FidelityFX frame generation: no proxy swap chain; presenting without it"
                );
                return None;
            }
        };
        if output.is_null() {
            return None;
        }
        // SAFETY: the SDK returned an owned IDXGISwapChain4 reference.
        let swap_chain = unsafe { IDXGISwapChain4::from_raw(output) }.cast().ok()?;
        tracing::info!(
            provider = proxy.provider(),
            with_device,
            "FidelityFX frame generation: proxy swap chain"
        );
        Some((
            swap_chain,
            Self {
                api,
                format: desc.Format,
                proxy: Some(proxy),
                direct: None,
                generator: None,
                key: None,
                armed: false,
                next_id: 0,
                continuous: 0,
                last_frame: 0,
                base_presents: 0,
                logged: false,
                held: None,
                ui_registered: false,
                ui_texture: None,
                retry_after: None,
            },
        ))
    }

    /// The interface the proxy composes over the coming presents, or none.
    pub(crate) fn set_ui(&mut self, ui: Option<&UiPlane>) {
        if ui.is_none() && !self.ui_registered {
            return;
        }
        let mut desc = RegisterUi {
            header: header(SWAPCHAIN_UI),
            resource: ui.map_or(
                Resource {
                    resource: null_mut(),
                    description: [0; 8],
                    state: 0,
                },
                |u| u.resource,
            ),
            flags: UI_PREMULTIPLIED | UI_DOUBLE_BUFFERED,
        };
        let Some(proxy) = &self.proxy else {
            return;
        };
        let code = proxy.configure_raw(&mut desc.header);
        if code != OK {
            tracing::warn!(
                code,
                "FidelityFX frame generation: interface plane not registered"
            );
            return;
        }
        if ui.is_some() && !self.ui_registered {
            tracing::info!(
                "FidelityFX frame generation: the interface plane is composed over every frame"
            );
        }
        self.ui_registered = ui.is_some();
    }

    /// Off for the coming presents: waits for the proxy's queued frames.
    pub(crate) fn disable(&mut self, chain: &IDXGISwapChain3) {
        if !self.armed {
            return;
        }
        if let Some(g) = &self.generator {
            let code = g.context.configure(&mut self.config(chain, false, [0; 4]));
            if code != OK && self.proxy.is_none() {
                g.fail(code);
                direct_failure(code, "configure (off)");
            } else if code != OK {
                PROXY_FAILED.store(true, Ordering::Release);
                tracing::warn!(
                    code,
                    "FidelityFX frame generation: replacing the proxy after disable failed"
                );
            }
        }
        if let Some(proxy) = &self.proxy {
            let code = proxy.dispatch(&mut header(SWAPCHAIN_WAIT));
            if code != OK {
                PROXY_FAILED.store(true, Ordering::Release);
                tracing::warn!(
                    code,
                    "FidelityFX frame generation: replacing the proxy after wait failed"
                );
            }
        }
        if let Some(d) = &mut self.direct {
            d.pending = None;
        }
        self.armed = false;
        ARMED.store(false, Ordering::Relaxed);
    }

    /// Updates cached format/resolution state after `ResizeBuffers` on the
    /// swap chain (`PengVIn #1957`): a format transition (e.g. SDR `RGBA8` to
    /// HDR10 `R10G10B10A2` or scRGB `RGBA16F`) invalidates the FFX generator
    /// context so the next `renew()` recreates it with the matching
    /// `HIGH_DYNAMIC_RANGE` flag and `ffx_surface_format`, and drops stale
    /// `Direct` / `UiPlane` textures.
    pub(crate) fn on_format_or_size_changed(
        &mut self,
        chain: &IDXGISwapChain3,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) {
        self.disable(chain);
        if self.ui_registered {
            self.set_ui(None);
        }
        let format_changed = self.reset_for_format_or_size(format);
        tracing::info!(
            width,
            height,
            format = format.0,
            hdr = is_hdr(format),
            format_changed,
            direct = self.direct.is_some(),
            "FidelityFX frame generation: invalidated state after swap chain resize/format change"
        );
    }

    fn reset_for_format_or_size(&mut self, format: DXGI_FORMAT) -> bool {
        let format_changed = self.format != format;
        self.ui_texture = None;
        if let Some(d) = &mut self.direct {
            d.scene = None;
            d.generated = None;
            d.real = None;
            d.cleared = None;
            d.pending = None;
        }
        if format_changed {
            self.format = format;
            self.generator = None;
            self.key = None;
            self.retry_after = None;
            self.next_id = 0;
            self.continuous = 0;
            self.logged = false;
            self.held = None;
        }
        format_changed
    }

    /// `rect`: where the frame is in the back buffer (left, top, width,
    /// height); the rest is black bars, which the generator leaves alone.
    fn config(&self, chain: &IDXGISwapChain3, armed: bool, rect: [u32; 4]) -> Configure {
        let direct = self.proxy.is_none();
        let generator = self.generator.as_deref().filter(|_| armed && !direct);
        let notify = NO_SWAPCHAIN_CONTEXT_NOTIFY * u32::from(direct);
        Configure {
            header: header(CONFIGURE),
            swapchain: if direct { null_mut() } else { chain.as_raw() },
            present_callback: null(),
            present_user: null_mut(),
            generate_callback: generator.map(|_| generate as Callback),
            generate_user: generator
                .map_or(null_mut(), |g| std::ptr::from_ref(g).cast_mut().cast()),
            enabled: armed,
            allow_async: false,
            hudless: Resource {
                resource: null_mut(),
                description: [0; 8],
                state: 0,
            },
            flags: debug_flags() | notify,
            only_generated: false,
            rect: rect.map(|v| v as i32),
            id: self.next_id,
        }
    }

    /// Before presenting `frame` in a back buffer of `display` size, the
    /// frame at `rect` in it (left, top, width, height; black bars around):
    /// the generator gets the last submitted upscale's depth and motion,
    /// recorded into `list`, which runs before the present. True if this
    /// present generates frames.
    pub(crate) fn prepare(
        &mut self,
        chain: &IDXGISwapChain3,
        device: &ID3D12Device,
        list: &HostList,
        display: [u32; 2],
        rect: [u32; 4],
        frame: u64,
    ) -> bool {
        if !supports_format(self.format) {
            self.disable(chain);
            return false;
        }
        let Some(input) = take_inputs().filter(|i| {
            i.frame
                .render
                .into_iter()
                .zip([rect[2], rect[3]])
                .all(|(r, d)| r > 0 && r <= d)
        }) else {
            if self.armed {
                let n = MISSED.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::warn!(
                        n,
                        frame,
                        "FidelityFX frame generation: a present found no upscale's inputs"
                    );
                }
            }
            self.disable(chain);
            return false;
        };
        let key = (
            display,
            input.frame.render,
            input.frame.flags & MOTION_DEPTH_FLAGS,
        );
        if self.retry_after.is_some_and(|after| Instant::now() < after) {
            return false;
        }
        if self.direct.is_some() && DIRECT_REFUSED.load(Ordering::Relaxed) {
            return false;
        }
        if self.direct.is_some() && self.retry_after.is_some() {
            // The direct path retries with a new generator; the proxy's waits for a new key.
            self.key = None;
        }
        if self.key != Some(key) {
            self.renew(chain, device, key);
            if proxy_failed() {
                return false;
            }
        }
        let Some(g) = &self.generator else {
            return false;
        };
        if g.error.load(Ordering::Acquire) != OK {
            if self.retry_after.is_none() {
                self.failed(chain);
            }
            // Only a new generator (a changed key or a new presenter) may arm again.
            return false;
        }
        // A prepare left without its dispatch by an early exit of the direct path.
        let orphaned = self.direct.as_ref().is_some_and(|d| d.pending.is_some());
        let reset = input.frame.reset || !self.armed || self.last_frame + 1 != frame || orphaned;
        let mut barriers = Vec::new();
        let depth = read(list, &input.depth, input.frame.depth_desc, &mut barriers);
        let motion = read(list, &input.motion, input.frame.motion_desc, &mut barriers);
        if !barriers.is_empty() {
            // SAFETY: an open list and textures the inputs hold.
            unsafe { list.list.ResourceBarrier(&barriers) };
        }
        let code = g.context.configure(&mut self.config(chain, true, rect));
        if let Some(d) = &self.direct
            && !DIRECT_CONFIGURED.load(Ordering::Relaxed)
        {
            if code == OK {
                DIRECT_CONFIGURED.store(true, Ordering::Relaxed);
                tracing::info!(
                    buffers = DIRECT_BUFFERS,
                    latency_frames = %d.latency,
                    "FidelityFX frame generation (direct): on, without the proxy swap chain; generated in the present's list, the real frame presented within the next frame's submissions"
                );
            } else if code == RUNTIME_ERROR {
                // A DLL without NO_SWAPCHAIN_CONTEXT_NOTIFY fails the swap-chain ABI probe on NULL with this code.
                DIRECT_REFUSED.store(true, Ordering::Relaxed);
                tracing::warn!(
                    code,
                    "FidelityFX frame generation (direct): this DLL refuses to generate without a swap chain (NO_SWAPCHAIN_CONTEXT_NOTIFY); real frames only for this run, the proxy is not used while VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1"
                );
                return false;
            }
        }
        if code != OK {
            if self.direct.is_some() {
                direct_failure(code, "configure");
            } else {
                tracing::warn!(code, "FidelityFX frame generation: configure failed");
            }
            g.fail(code);
            self.armed = true;
            self.failed(chain);
            return false;
        }
        let [camera_right, camera_up, camera_forward, camera_position] = input
            .camera
            .as_ref()
            .and_then(|c| camera_axes(c, &input.frame))
            .inspect(|_| {
                static REAL_CAMERA_SAID: AtomicBool = AtomicBool::new(false);
                if !REAL_CAMERA_SAID.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        "FidelityFX frame generation: feeding real camera vectors from title viewport"
                    );
                }
            })
            .unwrap_or([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0; 3]]);
        let mut prepare = Prepare {
            header: header(PREPARE),
            id: self.next_id,
            flags: debug_flags(),
            list: list.list.as_raw(),
            render: input.frame.render,
            jitter: input.frame.jitter,
            scale: input.frame.motion_scale,
            time_ms: input.frame.frame_time_ms,
            reset,
            camera: input.frame.camera,
            depth,
            motion,
            camera_position,
            camera_up,
            camera_right,
            camera_forward,
        };
        let code = g.context.dispatch(&mut prepare.header);
        self.held = Some(input);
        if code != OK {
            if self.direct.is_some() {
                direct_failure(code, "prepare");
            } else {
                tracing::warn!(code, "FidelityFX frame generation: prepare failed");
            }
            g.fail(code);
            self.armed = true;
            self.failed(chain);
            return false;
        }
        self.armed = true;
        ARMED.store(true, Ordering::Relaxed);
        if let Some(d) = &mut self.direct {
            d.pending = Some((self.next_id, reset));
        }
        self.last_frame = frame;
        self.next_id += 1;
        self.continuous += u64::from(!reset);
        if self.next_id == 1 {
            let (screen, render, _) = key;
            tracing::info!(
                frame,
                ?render,
                ?screen,
                ?rect,
                "FidelityFX frame generation: first upscaled frame's depth and motion given to it"
            );
        }
        true
    }

    /// The inputs the last [`Presentation::prepare`] recorded, for the
    /// caller to hold until that list has run.
    pub(crate) fn take_held(&mut self) -> Option<Inputs> {
        self.held.take()
    }

    fn renew(
        &mut self,
        chain: &IDXGISwapChain3,
        device: &ID3D12Device,
        key: ([u32; 2], [u32; 2], u32),
    ) {
        self.disable(chain);
        if proxy_failed() {
            return;
        }
        if self.generator.is_some() {
            // Presents sent ahead may still run the old generator's prepare.
            crate::host::settle_for_present();
        }
        self.generator = None;
        self.key = Some(key);
        self.retry_after = None;
        self.next_id = 0;
        self.continuous = 0;
        self.logged = false;
        // SAFETY: a live proxy swap chain; the presenter serializes us.
        self.base_presents = unsafe { chain.GetLastPresentCount() }.unwrap_or(0);
        let (screen, render, flags) = key;
        let (generator_id, with_device) =
            select_provider(self.api.query, CREATE, device.as_raw(), self.api.generator);
        let create_with = |id: u64| {
            let mut backend = BackendDx12 {
                header: header(BACKEND_DX12),
                device: device.as_raw(),
            };
            let mut version = Version {
                header: Header {
                    kind: VERSION,
                    next: &mut backend.header,
                },
                version: (4 << 22) | 2,
            };
            let mut provider = ProviderOverride {
                header: Header {
                    kind: OVERRIDE_VERSION,
                    next: &mut version.header,
                },
                id,
            };
            let mut args = Create {
                header: Header {
                    kind: CREATE,
                    next: &mut provider.header,
                },
                flags: flags | if is_hdr(self.format) { HIGH_DYNAMIC_RANGE } else { 0 },
                display: screen,
                max_render: render,
                format: ffx_surface_format(self.format).unwrap_or(RGBA8_UNORM),
            };
            Context::create(self.api, &mut args.header)
        };
        let (created, with_device) = match create_with(generator_id) {
            Ok(context) => (Ok(context), with_device),
            Err(code) if with_device => {
                tracing::warn!(
                    code,
                    ?screen,
                    ?render,
                    "FidelityFX frame generation: device 4.x generator failed; falling back to built-in provider"
                );
                (create_with(self.api.generator), false)
            }
            Err(code) => (Err(code), false),
        };
        match created {
            Ok(context) => {
                tracing::info!(
                    provider = context.provider(),
                    with_device,
                    ?screen,
                    ?render,
                    format = self.format.0,
                    hdr = is_hdr(self.format),
                    "FidelityFX frame generation: generator for the upscaled frames"
                );
                self.generator = Some(Box::new(Generator {
                    context,
                    generated: AtomicU64::new(0),
                    error: AtomicU32::new(0),
                }));
            }
            Err(code) => {
                self.failed(chain);
                if self.direct.is_some() {
                    direct_failure(code, "creating the generator");
                } else {
                    tracing::warn!(
                        code,
                        ?screen,
                        ?render,
                        "FidelityFX frame generation: no generator"
                    )
                }
            }
        }
    }

    /// After presenting `frame`: a failed generation switches it off; the
    /// first steady stretch is logged.
    pub(crate) fn presented(&mut self, chain: &IDXGISwapChain3, frame: u64) {
        let Some(g) = &self.generator else {
            return;
        };
        let error = g.error.load(Ordering::Acquire);
        if error != OK {
            tracing::warn!(error, "FidelityFX frame generation: generating failed; off");
            self.failed(chain);
        } else if !self.logged && self.continuous >= 2 && g.generated.load(Ordering::Relaxed) >= 3 {
            // SAFETY: a live proxy swap chain.
            let presents = unsafe { chain.GetLastPresentCount() }
                .unwrap_or(0)
                .saturating_sub(self.base_presents);
            tracing::info!(
                frame,
                rendered = self.next_id,
                generated = g.generated.load(Ordering::Relaxed),
                presents,
                "FidelityFX frame generation: generated frames"
            );
            self.logged = true;
        }
    }

    pub(crate) fn present_failed(&mut self, chain: &IDXGISwapChain3, code: u32) {
        if let Some(g) = &self.generator {
            g.fail(code);
        }
        self.failed(chain);
    }

    fn failed(&mut self, chain: &IDXGISwapChain3) {
        self.retry_after = Some(Instant::now() + Duration::from_secs(2));
        self.disable(chain);
    }

    pub(crate) fn generated_count(&self) -> u64 {
        self.generator
            .as_ref()
            .map_or(0, |g| g.generated.load(Ordering::Relaxed))
    }
}

pub(crate) const DIRECT_BUFFERS: u32 = 3;

fn direct_failure(code: u32, what: &str) {
    if DIRECT_WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!(
            code,
            what,
            "FidelityFX frame generation (direct): failed again"
        );
    } else {
        tracing::warn!(
            code,
            what,
            "FidelityFX frame generation (direct): failed; real frames only, a new generator every 2 s"
        );
    }
}

pub(crate) struct Direct {
    latency: String,
    /// Set by a prepare until its dispatch takes it.
    pending: Option<(u64, bool)>,
    scene: Option<ID3D12Resource>,
    generated: Option<ID3D12Resource>,
    real: Option<ID3D12Resource>,
    cleared: Option<[u32; 4]>,
    marks: Vec<Option<Marks>>,
    us_per_tick: f64,
}

/// S (the real frame the generator reads), G (generated) and R (real frame with the interface, copied to the back buffer at its present).
pub(crate) struct DirectTextures {
    pub(crate) scene: ID3D12Resource,
    pub(crate) generated: ID3D12Resource,
    pub(crate) real: ID3D12Resource,
}

/// R's state between lists: only copies read it.
pub(crate) const REAL_STATE: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES =
    windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COPY_SOURCE;

fn display_texture(
    host: &crate::host::Host,
    display: [u32; 2],
    format: DXGI_FORMAT,
    flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
    what: &str,
) -> Option<ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: plain resource creation on our device.
    let made = unsafe {
        host.device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: u64::from(display[0]),
                Height: display[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: flags,
            },
            state,
            None,
            &mut texture,
        )
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, what, "FidelityFX frame generation: no texture");
        return None;
    }
    texture
}

struct Marks {
    heap: ID3D12QueryHeap,
    buffer: ID3D12Resource,
    resolved: bool,
}

impl Presentation {
    pub(crate) fn direct(queue: &ID3D12CommandQueue, desc: &DXGI_SWAP_CHAIN_DESC1) -> Option<Self> {
        if !direct() {
            if direct_switch() {
                tracing::warn!(
                    "VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1 needs frame generation (VICTORY_FIDELITYFX_FRAMEGEN=1 with FSR 4)"
                );
            }
            return None;
        }
        let api = API.get()?;
        if !supports_format(desc.Format) {
            tracing::warn!(
                format = desc.Format.0,
                "FidelityFX frame generation (direct): unsupported swap chain format; presenting without it"
            );
            return None;
        }
        // vkd3d-proton's limit counts presents (two per frame here), and a block stalls every submission.
        const LATENCY: &str = "VKD3D_SWAPCHAIN_LATENCY_FRAMES";
        let latency = match std::env::var(LATENCY) {
            Ok(value) => value,
            Err(_) => {
                // SAFETY: Windows locks its environment block; nothing keeps a pointer into it.
                unsafe { std::env::set_var(LATENCY, "6") };
                "6 (set here)".into()
            }
        };
        // SAFETY: a live queue.
        let frequency = unsafe { queue.GetTimestampFrequency() }.unwrap_or(0);
        if debug_flags() & DEBUG_PACING_LINES != 0 {
            tracing::warn!(
                "VICTORY_FIDELITYFX_FRAMEGEN_DEBUG: pacing lines (16) are drawn by the proxy only"
            );
        }
        Some(Self {
            api,
            format: desc.Format,
            proxy: None,
            direct: Some(Direct {
                latency,
                pending: None,
                scene: None,
                generated: None,
                real: None,
                cleared: None,
                marks: Vec::new(),
                us_per_tick: if frequency > 0 {
                    1e6 / frequency as f64
                } else {
                    0.0
                },
            }),
            generator: None,
            key: None,
            armed: false,
            next_id: 0,
            continuous: 0,
            last_frame: 0,
            base_presents: 0,
            logged: false,
            held: None,
            ui_registered: false,
            ui_texture: None,
            retry_after: None,
        })
    }

    /// G's bars are cleared here when the frame moved, as the generator writes only `rect`.
    pub(crate) fn real_texture(&self) -> Option<ID3D12Resource> {
        self.direct.as_ref()?.real.clone()
    }

    pub(crate) fn direct_textures(
        &mut self,
        host: &crate::host::Host,
        list: &HostList,
        display: [u32; 2],
        rect: [u32; 4],
    ) -> Option<DirectTextures> {
        use windows::Win32::Graphics::Direct3D12::*;
        let format = self.format;
        let d = self.direct.as_mut()?;
        let stale = |t: &Option<ID3D12Resource>| {
            t.as_ref().is_none_or(|t| {
                // SAFETY: a live resource.
                let have = unsafe { t.GetDesc() };
                [have.Width as u32, have.Height] != display || have.Format != format
            })
        };
        if stale(&d.scene) || stale(&d.generated) || stale(&d.real) {
            let read = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE;
            let target = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
            d.scene = display_texture(host, display, format, target, read, "scene");
            d.generated = display_texture(
                host,
                display,
                format,
                target | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                read,
                "generated",
            );
            d.real = display_texture(host, display, format, target, REAL_STATE, "real");
            d.cleared = None;
        }
        let textures = DirectTextures {
            scene: d.scene.clone()?,
            generated: d.generated.clone()?,
            real: d.real.clone()?,
        };
        let generated = &textures.generated;
        list.keep(&textures.scene);
        list.keep(generated);
        list.keep(&textures.real);
        if d.cleared != Some(rect) {
            let read = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE;
            let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
            // SAFETY: an open list; G lives through it.
            unsafe {
                list.list
                    .ResourceBarrier(&[crate::host::transition(generated, read, target)]);
                list.list.ClearRenderTargetView(
                    host.rtv(Some(generated), None),
                    &[0.0, 0.0, 0.0, 1.0],
                    None,
                );
                list.list
                    .ResourceBarrier(&[crate::host::transition(generated, target, read)]);
            }
            d.cleared = Some(rect);
        }
        Some(textures)
    }

    pub(crate) fn generate_into(
        &mut self,
        chain: &IDXGISwapChain3,
        list: &HostList,
        scene: &ID3D12Resource,
        output: &ID3D12Resource,
        display: [u32; 2],
        rect: [u32; 4],
    ) -> bool {
        let Some((id, reset)) = self.direct.as_mut().and_then(|d| d.pending.take()) else {
            return false;
        };
        let Some(g) = &self.generator else {
            return false;
        };
        let ffx_format = ffx_surface_format(self.format).unwrap_or(RGBA8_UNORM);
        let (transfer, luminance) = transfer_and_luminance(self.format);
        let texture = |r: &ID3D12Resource, usage| Resource {
            resource: r.as_raw(),
            description: [
                TEXTURE_2D,
                ffx_format,
                display[0],
                display[1],
                1,
                1,
                0,
                usage,
            ],
            state: FFX_COMPUTE_READ | FFX_PIXEL_READ,
        };
        let empty = Resource {
            resource: null_mut(),
            description: [0; 8],
            state: 0,
        };
        let mut desc = Generate {
            header: header(DISPATCH),
            list: list.list.as_raw(),
            color: texture(scene, 0),
            output: [texture(output, FFX_USAGE_UAV), empty, empty, empty],
            count: 1,
            reset,
            transfer,
            luminance,
            rect: rect.map(|v| v as i32),
            id,
        };
        let code = g.context.dispatch(&mut desc.header);
        if code != OK {
            direct_failure(code, "dispatch");
            g.fail(code);
            self.failed(chain);
            return false;
        }
        g.generated.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::GeneratedFrames, 1);
        if reset {
            DIRECT_STATS[RESETS].fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Direct: adds the timestamps of `slot`'s last list, which has run.
    pub(crate) fn marks_landed(&mut self, slot: usize) {
        let Some(d) = &mut self.direct else {
            return;
        };
        let Some(Some(m)) = d.marks.get_mut(slot) else {
            return;
        };
        if !std::mem::take(&mut m.resolved) || d.us_per_tick == 0.0 {
            return;
        }
        let mut t = [0u64; MARKS];
        let size = size_of_val(&t);
        let mut data = null_mut();
        // SAFETY: a read-back buffer of `size` bytes no list writes now.
        unsafe {
            if m.buffer
                .Map(
                    0,
                    Some(&windows::Win32::Graphics::Direct3D12::D3D12_RANGE {
                        Begin: 0,
                        End: size,
                    }),
                    Some(&mut data),
                )
                .is_err()
            {
                return;
            }
            std::ptr::copy_nonoverlapping(data.cast::<u64>(), t.as_mut_ptr(), MARKS);
            m.buffer.Unmap(
                0,
                Some(&windows::Win32::Graphics::Direct3D12::D3D12_RANGE::default()),
            );
        }
        if t.windows(2).any(|w| w[1] < w[0]) {
            return;
        }
        for (i, w) in t.windows(2).enumerate() {
            let us = ((w[1] - w[0]) as f64 * d.us_per_tick) as u64;
            DIRECT_STATS[MARK_US + i].fetch_add(us, Ordering::Relaxed);
        }
        DIRECT_STATS[TIMED].fetch_add(1, Ordering::Relaxed);
        slotting().cost((t[MARKS - 1] - t[0]) as f64 * d.us_per_tick / 1e3);
    }

    pub(crate) fn mark(
        &mut self,
        host: &crate::host::Host,
        list: &HostList,
        slot: usize,
        n: usize,
    ) {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(d) = &mut self.direct else {
            return;
        };
        if d.marks.len() <= slot {
            d.marks.resize_with(slot + 1, || None);
        }
        if d.marks[slot].is_none() {
            let mut heap: Option<ID3D12QueryHeap> = None;
            // SAFETY: plain object creation.
            let made = unsafe {
                host.device.CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: MARKS as u32,
                        NodeMask: 0,
                    },
                    &mut heap,
                )
            };
            let buffer = host.read_back_buffer((MARKS * 8) as u64);
            if let (Ok(()), Some(heap), Some(buffer)) = (made, heap, buffer) {
                d.marks[slot] = Some(Marks {
                    heap,
                    buffer,
                    resolved: false,
                });
            }
        }
        let Some(m) = &mut d.marks[slot] else {
            return;
        };
        // SAFETY: an open list; the heap and buffer live as long as the presenter.
        unsafe {
            list.list
                .EndQuery(&m.heap, D3D12_QUERY_TYPE_TIMESTAMP, n as u32);
            if n + 1 == MARKS {
                list.list.ResolveQueryData(
                    &m.heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    0,
                    MARKS as u32,
                    &m.buffer,
                    0,
                );
                m.resolved = true;
            }
        }
    }
}

/// Timing of render-thread presents. DXGI timestamps refer to the displayed
/// present reported by the swap chain, when the platform exposes them.
#[derive(Default)]
pub(crate) struct PresentTiming {
    last: Option<Instant>,
    displayed: Option<(u32, i64)>,
    rendered: u64,
}

impl PresentTiming {
    pub(crate) fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| crate::switch::on("VICTORY_PRESENT_TIMING"))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        chain: &IDXGISwapChain3,
        frame: u64,
        start: Instant,
        status: windows::core::HRESULT,
        generated: u64,
        generation_armed: bool,
        kind: &'static str,
    ) {
        let done = Instant::now();
        let interval_us = self
            .last
            .map(|last| done.duration_since(last).as_micros() as u64);
        if status == windows::Win32::Foundation::S_OK {
            self.last = Some(done);
            self.rendered += 1;
        } else {
            self.last = None;
        }
        let mut stats = windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS::default();
        // SAFETY: a live swap chain and a writable statistics structure.
        let have_stats = unsafe { chain.GetFrameStatistics(&mut stats) }.is_ok();
        let mut displayed = None;
        let mut display_interval_qpc = None;
        if have_stats {
            let now = (stats.PresentCount, stats.SyncQPCTime);
            if self.displayed != Some(now) {
                if let Some((count, qpc)) = self.displayed
                    && now.0 > count
                    && now.1 > qpc
                {
                    displayed = Some(now.0 - count);
                    display_interval_qpc = Some(now.1 - qpc);
                }
                self.displayed = Some(now);
            }
        } else {
            self.displayed = None;
        }
        tracing::info!(
            frame,
            rendered = self.rendered,
            status = status.0,
            blocked_us = done.duration_since(start).as_micros() as u64,
            ?interval_us,
            generated,
            generation_armed,
            kind,
            ?displayed,
            ?display_interval_qpc,
            "present timing"
        );
    }
}

/// An interface plane as the proxy composes it: our copy of the title's,
/// left in copy-destination state for the panel to draw over until
/// [`UiPlane::finish`].
pub(crate) struct UiPlane {
    texture: ID3D12Resource,
    resource: Resource,
}

impl UiPlane {
    fn new(texture: ID3D12Resource, display: [u32; 2], format: DXGI_FORMAT) -> Self {
        let ffx_format = ffx_surface_format(format).unwrap_or(RGBA8_UNORM);
        let resource = Resource {
            resource: texture.as_raw(),
            description: [TEXTURE_2D, ffx_format, display[0], display[1], 1, 1, 0, 0],
            state: FFX_COMPUTE_READ | FFX_PIXEL_READ,
        };
        Self { texture, resource }
    }

    pub(crate) fn texture(&self) -> &ID3D12Resource {
        &self.texture
    }

    /// Readable by the proxy from here on in `list`.
    pub(crate) fn finish(&self, list: &HostList) {
        use windows::Win32::Graphics::Direct3D12::*;
        // SAFETY: an open list; the texture lives through it.
        unsafe {
            list.list.ResourceBarrier(&[crate::host::transition(
                &self.texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
            )])
        };
    }
}

impl Presentation {
    /// `plane` (in host state `state`), copied in `list` to a texture of
    /// the back buffer's `display` size that the proxy composes over the
    /// coming frames. Scaled into `rect` (the frame's place, as in
    /// [`Presentation::prepare`]) by `composer` (at its views `slot`) when it
    /// does not fill the texture as it is (a 4K interface over a 1440p
    /// frame, black bars); `None` for what it cannot take, which leaves the
    /// interface to the composer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ui_plane(
        &mut self,
        host: &crate::host::Host,
        composer: Option<&mut crate::compose::Composer>,
        slot: usize,
        list: &HostList,
        plane: &ID3D12Resource,
        state: D3D12_RESOURCE_STATES,
        display: [u32; 2],
        rect: [u32; 4],
        scene: DXGI_FORMAT,
    ) -> Option<UiPlane> {
        use windows::Win32::Graphics::Direct3D12::*;
        // SAFETY: a live resource.
        let desc = unsafe { plane.GetDesc() };
        let same_size = [desc.Width as u32, desc.Height] == display
            && rect == [0, 0, display[0], display[1]];
        let copyable = same_size && same_family(desc.Format, self.format);
        let scaler = composer
            .filter(|_| !copyable)
            .zip(crate::compose::view(&desc));
        let fits = (copyable || scaler.is_some()) && same_family(scene, self.format);
        if !fits {
            static ONCE: std::sync::Once = std::sync::Once::new();
            let screen = display;
            ONCE.call_once(|| {
                tracing::warn!(plane = ?[desc.Width as u32, desc.Height], plane_format = desc.Format.0,
                    ?screen, scene = scene.0,
                    "FidelityFX frame generation: the interface plane is interpolated with the scene");
            });
            return None;
        }
        let (own, fresh) = self.ui_texture_for(host, display)?;
        if fresh && !same_size {
            let screen = display;
            tracing::info!(plane = ?[desc.Width as u32, desc.Height], ?screen, ?rect,
                "FidelityFX frame generation: the interface plane is scaled to the frame");
        }
        list.keep(&own);
        if let Some((composer, view)) = scaler {
            let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
            let mut before = vec![crate::host::transition(
                &own,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )];
            let mut after = vec![crate::host::transition(
                &own,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )];
            if state != read {
                before.push(crate::host::transition(plane, state, read));
                after.push(crate::host::transition(plane, read, state));
            }
            // SAFETY: an open list; both textures live through it.
            unsafe { list.list.ResourceBarrier(&before) };
            let sdr_to_pq = self.format == DXGI_FORMAT_R10G10B10A2_UNORM
                && crate::host::hdr()
                && !is_hdr(view);
            let drawn = composer.resample(
                host,
                slot,
                &list.list,
                (plane, view),
                &own,
                (display[0], display[1]),
                (rect[0], rect[1], rect[2], rect[3]),
                sdr_to_pq,
            );
            // SAFETY: as above; the states return whether or not it was drawn.
            unsafe { list.list.ResourceBarrier(&after) };
            if let Err(e) = drawn {
                // SAFETY: as above; back to the state the next frame expects.
                unsafe {
                    list.list.ResourceBarrier(&[crate::host::transition(
                        &own,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                    )])
                };
                tracing::warn!(error = %e, "FidelityFX frame generation: the interface plane was not scaled");
                return None;
            }
        } else {
            let mut before = vec![crate::host::transition(
                &own,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )];
            let mut after = Vec::new();
            if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                before.push(crate::host::transition(
                    plane,
                    state,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ));
                after.push(crate::host::transition(
                    plane,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    state,
                ));
            }
            // SAFETY: an open list; both textures live through it.
            unsafe {
                list.list.ResourceBarrier(&before);
                list.list.CopyResource(&own, plane);
                if !after.is_empty() {
                    list.list.ResourceBarrier(&after);
                }
            }
        }
        Some(UiPlane::new(own, display, self.format))
    }

    /// The panel needs a plane even when the title presents none.
    pub(crate) fn clear_ui(
        &mut self,
        host: &crate::host::Host,
        list: &HostList,
        display: [u32; 2],
    ) -> Option<UiPlane> {
        use windows::Win32::Graphics::Direct3D12::*;
        let (own, _) = self.ui_texture_for(host, display)?;
        list.keep(&own);
        // SAFETY: an open list; the texture lives through it.
        unsafe {
            list.list.ResourceBarrier(&[crate::host::transition(
                &own,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )]);
            list.list
                .ClearRenderTargetView(host.rtv(Some(&own), None), &[0.0; 4], None);
            list.list.ResourceBarrier(&[crate::host::transition(
                &own,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
        }
        Some(UiPlane::new(own, display, self.format))
    }

    fn ui_texture_for(
        &mut self,
        host: &crate::host::Host,
        display: [u32; 2],
    ) -> Option<(ID3D12Resource, bool)> {
        use windows::Win32::Graphics::Direct3D12::*;
        let format = self.format;
        let fresh = self.ui_texture.as_ref().is_none_or(|t| {
            // SAFETY: a live resource.
            let have = unsafe { t.GetDesc() };
            [have.Width as u32, have.Height] != display || have.Format != format
        });
        if fresh {
            self.ui_texture = Some(display_texture(
                host,
                display,
                format,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                "interface plane",
            )?);
        }
        Some((self.ui_texture.clone()?, fresh))
    }
}

fn read(
    list: &HostList,
    copy: &Arc<HostTexture>,
    description: [u32; 8],
    barriers: &mut Vec<D3D12_RESOURCE_BARRIER>,
) -> Resource {
    let wanted = HOST_NON_PIXEL_SHADER_RESOURCE;
    if let Some(before) = list.move_copy(copy.clone(), wanted) {
        barriers.push(crate::host::transition(
            &copy.texture,
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATES(wanted as i32),
        ));
    }
    Resource {
        resource: copy.texture.as_raw(),
        description,
        state: FFX_COMPUTE_READ,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_failure_stays_latched_until_the_generator_is_recreated() {
        unsafe extern "C" fn create(_: *mut *mut c_void, _: *mut Header, _: *const c_void) -> u32 {
            OK
        }
        unsafe extern "C" fn destroy(_: *mut *mut c_void, _: *const c_void) -> u32 {
            OK
        }
        unsafe extern "C" fn dispatch(_: *mut *mut c_void, desc: *mut Header) -> u32 {
            // SAFETY: this test calls generate with a live Generate.
            if unsafe { (*desc.cast::<Generate>()).count } == 0 {
                19
            } else {
                OK
            }
        }
        static SDK: Api = Api {
            create,
            destroy,
            configure: dispatch,
            query: dispatch,
            dispatch,
            generator: 0,
            swapchain: 0,
        };
        let make = || Generator {
            context: Context {
                api: &SDK,
                handle: null_mut(),
            },
            generated: AtomicU64::new(0),
            error: AtomicU32::new(OK),
        };
        let empty = Resource {
            resource: null_mut(),
            description: [0; 8],
            state: 0,
        };
        let mut desc = Generate {
            header: header(0),
            list: null_mut(),
            color: empty,
            output: [empty; 4],
            count: 0,
            reset: false,
            transfer: 0,
            luminance: [0.0; 2],
            rect: [0; 4],
            id: 0,
        };
        let mut first = make();
        let mut replacement = make();
        let call = |g: &mut Generator, d: &mut Generate| unsafe {
            generate(d, std::ptr::from_mut(g).cast())
        };
        assert_eq!(call(&mut first, &mut desc), 19);
        desc.count = 1;
        assert_eq!(call(&mut first, &mut desc), 19);
        assert_eq!(first.generated.load(Ordering::Relaxed), 0);
        assert_eq!(call(&mut replacement, &mut desc), OK);
        assert_eq!(replacement.generated.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn without_the_dll_frame_generation_stays_off() {
        let dir = std::env::temp_dir().join("victory-no-framegen");
        let _ = std::fs::create_dir_all(&dir);
        assert!(load(&dir).unwrap_err().contains(DLL));
    }

    #[test]
    fn selects_the_builtin_three_provider_for_each_effect() {
        unsafe extern "C" fn query(ctx: *mut *mut c_void, desc: *mut Header) -> u32 {
            // SAFETY: find_provider passes its live Versions description.
            let versions = unsafe { &mut *desc.cast::<Versions>() };
            if !ctx.is_null() || versions.header.kind != GET_VERSIONS || !versions.device.is_null()
            {
                return 1;
            }
            let provider_id = match versions.effect {
                CREATE => 31,
                SWAPCHAIN_CREATE => 32,
                _ => return 1,
            };
            // SAFETY: the count is live; on the second call both arrays hold two.
            unsafe {
                if versions.ids.is_null() {
                    *versions.count = 2;
                } else {
                    *versions.ids = 40;
                    *versions.ids.add(1) = provider_id;
                    *versions.names = c"4.0.2".as_ptr();
                    *versions.names.add(1) = c"3.1.6".as_ptr();
                }
            }
            OK
        }

        assert_eq!(find_provider(query, CREATE, null_mut(), b"3."), Some(31));
        assert_eq!(
            find_provider(query, SWAPCHAIN_CREATE, null_mut(), b"3."),
            Some(32)
        );
    }

    #[test]
    fn device_query_prefers_ml_four_provider_and_falls_back_when_absent() {
        unsafe extern "C" fn query(ctx: *mut *mut c_void, desc: *mut Header) -> u32 {
            // SAFETY: find_provider passes its live Versions description.
            let versions = unsafe { &mut *desc.cast::<Versions>() };
            if !ctx.is_null() || versions.header.kind != GET_VERSIONS {
                return 1;
            }
            let with_ml = versions.device == 0x1000 as *mut c_void;
            // SAFETY: count is live; ids/names hold `count` entries on the second call.
            unsafe {
                if versions.ids.is_null() {
                    *versions.count = if with_ml { 2 } else { 1 };
                } else if with_ml {
                    *versions.ids = match versions.effect {
                        CREATE => 402,
                        SWAPCHAIN_CREATE => 400,
                        _ => return 1,
                    };
                    *versions.ids.add(1) = 316;
                    *versions.names = c"4.0.2".as_ptr();
                    *versions.names.add(1) = c"3.1.6".as_ptr();
                } else {
                    *versions.ids = 316;
                    *versions.names = c"3.1.6".as_ptr();
                }
            }
            OK
        }

        // Null device only sees built-in 3.1.6.
        assert_eq!(find_provider(query, CREATE, null_mut(), b"4."), None);
        assert_eq!(find_provider(query, CREATE, null_mut(), b"3."), Some(316));

        // ML-capable device selects 4.x and marks `with_device = true`.
        let ml_dev = 0x1000 as *mut c_void;
        assert_eq!(select_provider(query, CREATE, ml_dev, 316), (402, true));
        assert_eq!(
            select_provider(query, SWAPCHAIN_CREATE, ml_dev, 316),
            (400, true)
        );

        // Non-ML device cleanly falls back to the built-in 3.1.6 id.
        let non_ml_dev = 0x2000 as *mut c_void;
        assert_eq!(select_provider(query, CREATE, non_ml_dev, 316), (316, false));
        assert_eq!(
            select_provider(query, SWAPCHAIN_CREATE, non_ml_dev, 316),
            (316, false)
        );
    }

    #[test]
    fn validates_camera_axes_against_dispatch_and_rejects_mismatches() {
        let fov_deg = 60.0f32;
        let cam = crate::external::Camera {
            matrix: [
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [-1.0, 0.0, 0.0, 0.0],
                [10.0, 20.0, 30.0, 1.0],
            ],
            near: 0.15,
            far: 5000.0,
            fov_degrees: fov_deg,
            aspect: 16.0 / 9.0,
        };
        // Inverted-depth dispatch swaps near and far.
        let frame = crate::external::FrameInputs {
            camera: [5000.0, 0.15, fov_deg.to_radians(), 1.0],
            ..Default::default()
        };
        let axes = camera_axes(&cam, &frame).expect("valid camera");
        assert_eq!(axes[0], [0.0, 0.0, 1.0]); // right
        assert_eq!(axes[1], [0.0, 1.0, 0.0]); // up
        assert_eq!(axes[2], [1.0, 0.0, 0.0]); // forward = -back
        assert_eq!(axes[3], [10.0, 20.0, 30.0]); // position

        // Mismatched FOV is rejected.
        let bad_fov = crate::external::FrameInputs {
            camera: [5000.0, 0.15, 45.0f32.to_radians(), 1.0],
            ..Default::default()
        };
        assert!(camera_axes(&cam, &bad_fov).is_none());

        // Non-orthonormal matrix is rejected.
        let mut sheared = cam;
        sheared.matrix[0] = [1.0, 0.5, 0.0, 0.0];
        assert!(camera_axes(&sheared, &frame).is_none());
    }

    #[test]
    fn supports_sdr_and_hdr_swap_formats() {
        assert_eq!(ffx_surface_format(DXGI_FORMAT_R8G8B8A8_UNORM), Some(RGBA8_UNORM));
        assert_eq!(ffx_surface_format(DXGI_FORMAT_B8G8R8A8_UNORM), Some(BGRA8_UNORM));
        assert_eq!(ffx_surface_format(DXGI_FORMAT_R10G10B10A2_UNORM), Some(R10G10B10A2_UNORM));
        assert_eq!(ffx_surface_format(DXGI_FORMAT_R16G16B16A16_FLOAT), Some(RGBA16_FLOAT));
        assert_eq!(transfer_and_luminance(DXGI_FORMAT_R16G16B16A16_FLOAT), (TRANSFER_SCRGB, [0.0, 80.0]));
        assert!(same_family(DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R10G10B10A2_UNORM));
        assert!(same_family(DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R16G16B16A16_FLOAT));
    }

    #[test]
    fn format_transitions_update_hdr_flags_and_invalidate_generator_state() {
        unsafe extern "C" fn noop_create(_: *mut *mut c_void, _: *mut Header, _: *const c_void) -> u32 {
            OK
        }
        unsafe extern "C" fn noop_destroy(_: *mut *mut c_void, _: *const c_void) -> u32 {
            OK
        }
        unsafe extern "C" fn noop_call(_: *mut *mut c_void, _: *mut Header) -> u32 {
            OK
        }
        static SDK: Api = Api {
            create: noop_create,
            destroy: noop_destroy,
            configure: noop_call,
            query: noop_call,
            dispatch: noop_call,
            generator: 0,
            swapchain: 0,
        };
        let mut p = Presentation {
            api: &SDK,
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            proxy: None,
            direct: Some(Direct {
                latency: "6".into(),
                pending: Some((7, false)),
                scene: None,
                generated: None,
                real: None,
                cleared: Some([0, 0, 2560, 1440]),
                marks: Vec::new(),
                us_per_tick: 0.0,
            }),
            generator: None,
            key: Some(([2560, 1440], [1706, 960], 0)),
            armed: false,
            next_id: 42,
            continuous: 10,
            last_frame: 100,
            base_presents: 0,
            logged: true,
            held: None,
            ui_registered: false,
            ui_texture: None,
            retry_after: Some(Instant::now()),
        };

        // Size-only change keeps format and generator key (next prepare renews for new display size),
        // while dropping direct cached surfaces and pending state.
        assert!(!p.reset_for_format_or_size(DXGI_FORMAT_R8G8B8A8_UNORM));
        assert_eq!(p.format, DXGI_FORMAT_R8G8B8A8_UNORM);
        assert!(!is_hdr(p.format));
        assert_eq!(ffx_surface_format(p.format), Some(RGBA8_UNORM));
        assert!(p.key.is_some());
        assert_eq!(p.direct.as_ref().unwrap().pending, None);
        assert_eq!(p.direct.as_ref().unwrap().cleared, None);

        // SDR -> R10G10B10A2 transition updates format, FFX surface format, HDR/transfer mapping,
        // and invalidates generator key/id so renew recreates the FFX context with the new format.
        assert!(p.reset_for_format_or_size(DXGI_FORMAT_R10G10B10A2_UNORM));
        assert_eq!(p.format, DXGI_FORMAT_R10G10B10A2_UNORM);
        assert!(!is_hdr_with(p.format, false));
        assert!(is_hdr_with(p.format, true));
        assert_eq!(ffx_surface_format(p.format), Some(R10G10B10A2_UNORM));
        assert_eq!(
            transfer_and_luminance_with(p.format, false, 1000.0),
            (TRANSFER_SRGB, [0.0, 0.0])
        );
        assert_eq!(
            transfer_and_luminance_with(p.format, true, 1000.0),
            (TRANSFER_PQ, [0.0, 1000.0])
        );
        assert!(p.key.is_none());
        assert!(p.retry_after.is_none());
        assert_eq!(p.next_id, 0);
        assert_eq!(p.continuous, 0);
        assert!(!p.logged);

        // HDR10 -> scRGB float transition updates format and transfer again (always HDR).
        p.key = Some(([2560, 1440], [1706, 960], HIGH_DYNAMIC_RANGE));
        assert!(p.reset_for_format_or_size(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert_eq!(p.format, DXGI_FORMAT_R16G16B16A16_FLOAT);
        assert!(is_hdr_with(p.format, false));
        assert!(is_hdr_with(p.format, true));
        assert_eq!(ffx_surface_format(p.format), Some(RGBA16_FLOAT));
        assert_eq!(
            transfer_and_luminance_with(p.format, false, 1000.0),
            (TRANSFER_SCRGB, [0.0, 80.0])
        );
        assert!(p.key.is_none());
    }
}
