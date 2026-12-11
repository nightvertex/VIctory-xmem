//! Intel XeSS Super Resolution backend for the title's FidelityFX upscaler
//! imports (`amd_fidelityfx_loader_xbox.dll`), loaded from `libxess.dll` in
//! `VICTORY_XESS_DIR` (or `[paths].xess_dir`).
//!
//! XeSS runs on AMD RDNA 2/3/4, Intel Arc, and NVIDIA GPUs through its
//! built-in DP4a (Shader Model 6.4) D3D12 compute kernels, so no vendor bridge
//! DLL is needed under Wine + vkd3d-proton + RADV.
//!
//! Design references:
//! - Intel XeSS SDK v3.0.2 (`xess.h`, `xess_d3d12.h`, 8-byte struct packing).
//! - `djesseazy/VIctory-INTEL` (`crates/victory-gpu/src/xess.rs`) for
//!   FidelityFX-to-XeSS flag mapping, motion-vector / jitter scaling, and
//!   per-dispatch execution parameters.
//! - `larpcity/larp` (`crates/larp-gpu/src/dlss.rs`) for pure-Rust FidelityFX
//!   `ffxQuery` responses (Halton(2, 3) jitter offsets and phase counts).

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::{offset_of, size_of};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use victory_gpu::object::Object;
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Resource};
use windows::core::Interface;

use super::fidelityfx::{
    CREATE_UPSCALE, CreateUpscale, DISPATCH_UPSCALE, DispatchUpscale, GET_PROVIDER_VERSION,
    GET_RENDER_RESOLUTION, GET_VERSIONS, GetVersions, HOST_COMPUTE_READ, HOST_UNORDERED_ACCESS,
    Header, Library, MEMORY_USAGE_WITH_DEVICE, MemoryUsageWithDevice, OK, PARAMETER,
    ProviderVersion, UNKNOWN_TYPE, dispatch_output, frame_inputs, host_state, minimum_extent,
};

/// Intel XeSS Super Resolution runtime library (`intel/xess` v3.0.2).
pub(super) const DLL: &str = "libxess.dll";

// FidelityFX API query types not intercepted by the AMD pass-through path.
const GET_UPSCALE_RATIO: u64 = 0x1_0002;
const GET_JITTER_PHASE_COUNT: u64 = 0x1_0004;
const GET_JITTER_OFFSET: u64 = 0x1_0005;
const GET_GPU_MEMORY_USAGE: u64 = 0x1_0008;

// FidelityFX context creation flags (`ffx_upscale.h`).
const FFX_HIGH_DYNAMIC_RANGE: u32 = 1 << 0;
const FFX_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const FFX_MV_JITTERED: u32 = 1 << 2;
const FFX_DEPTH_INVERTED: u32 = 1 << 3;
const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

// XeSS C API types (`xess.h`, `xess_d3d12.h`, `#pragma pack(8)`).
type XessContext = *mut c_void;
type XessResult = i32;

const XESS_RESULT_SUCCESS: XessResult = 0;
const XESS_RESULT_WARNING_OLD_DRIVER: XessResult = 2;

const QUALITY_ULTRA_PERFORMANCE: i32 = 100;
const QUALITY_PERFORMANCE: i32 = 101;
const QUALITY_BALANCED: i32 = 102;
const QUALITY_QUALITY: i32 = 103;
const QUALITY_ULTRA_QUALITY: i32 = 104;
const QUALITY_ULTRA_QUALITY_PLUS: i32 = 105;
const QUALITY_AA: i32 = 106;

const QUALITIES: [(i32, &str); 7] = [
    (QUALITY_AA, "native AA"),
    (QUALITY_ULTRA_QUALITY_PLUS, "ultra quality plus"),
    (QUALITY_ULTRA_QUALITY, "ultra quality"),
    (QUALITY_QUALITY, "quality"),
    (QUALITY_BALANCED, "balanced"),
    (QUALITY_PERFORMANCE, "performance"),
    (QUALITY_ULTRA_PERFORMANCE, "ultra performance"),
];

const FLAG_HIGH_RES_MV: u32 = 1 << 0;
const FLAG_INVERTED_DEPTH: u32 = 1 << 1;
const FLAG_EXPOSURE_SCALE_TEXTURE: u32 = 1 << 2;
const FLAG_RESPONSIVE_PIXEL_MASK: u32 = 1 << 3;
const FLAG_LDR_INPUT_COLOR: u32 = 1 << 6;
const FLAG_JITTERED_MV: u32 = 1 << 7;
const FLAG_ENABLE_AUTOEXPOSURE: u32 = 1 << 8;

const LOG_LEVEL_DEBUG: i32 = 0;
const LOG_LEVEL_INFO: i32 = 1;
const LOG_LEVEL_WARNING: i32 = 2;
const LOG_LEVEL_ERROR: i32 = 3;

/// Fallback VRAM usage reported to `GET_GPU_MEMORY_USAGE` if `xessGetProperties`
/// is unavailable or returns 0 (64 MiB).
const FALLBACK_MEMORY_USAGE_BYTES: u64 = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct XessVersion {
    major: u16,
    minor: u16,
    patch: u16,
    reserved: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Xess2d {
    x: u32,
    y: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct XessProperties {
    required_descriptor_count: u32,
    temp_buffer_heap_size: u64,
    temp_texture_heap_size: u64,
}

#[repr(C)]
struct XessD3D12InitParams {
    output_resolution: Xess2d,
    quality_setting: i32,
    init_flags: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
}

#[repr(C)]
struct XessD3D12ExecuteParams {
    color: *mut c_void,
    velocity: *mut c_void,
    depth: *mut c_void,
    exposure_scale: *mut c_void,
    responsive_mask: *mut c_void,
    output: *mut c_void,
    jitter_offset_x: f32,
    jitter_offset_y: f32,
    exposure_scale_value: f32,
    reset_history: u32,
    input_width: u32,
    input_height: u32,
    input_color_base: Xess2d,
    input_motion_vector_base: Xess2d,
    input_depth_base: Xess2d,
    input_responsive_mask_base: Xess2d,
    reserved0: Xess2d,
    output_color_base: Xess2d,
    descriptor_heap: *mut c_void,
    descriptor_heap_offset: u32,
}

// Verified against intel/xess v3.0.2 headers (`#pragma pack(8)` on x86_64).
const _: () = assert!(size_of::<XessVersion>() == 8);
const _: () = assert!(size_of::<Xess2d>() == 8);
const _: () = assert!(size_of::<XessProperties>() == 24);
const _: () = assert!(size_of::<XessD3D12InitParams>() == 64);
const _: () = assert!(offset_of!(XessD3D12InitParams, temp_buffer_heap) == 24);
const _: () = assert!(offset_of!(XessD3D12InitParams, pipeline_library) == 56);
const _: () = assert!(size_of::<XessD3D12ExecuteParams>() == 136);
const _: () = assert!(offset_of!(XessD3D12ExecuteParams, jitter_offset_x) == 48);
const _: () = assert!(offset_of!(XessD3D12ExecuteParams, input_width) == 64);
const _: () = assert!(offset_of!(XessD3D12ExecuteParams, descriptor_heap) == 120);
const _: () = assert!(offset_of!(XessD3D12ExecuteParams, descriptor_heap_offset) == 128);

// FidelityFX query structs (`ffx_upscale.h`).
#[repr(C)]
struct RatioQuery {
    header: Header,
    quality: u32,
    ratio: *mut f32,
}

#[repr(C)]
struct RenderResolutionQuery {
    header: Header,
    display: [u32; 2],
    quality: u32,
    width: *mut u32,
    height: *mut u32,
}

#[repr(C)]
struct PhaseCountQuery {
    header: Header,
    render_width: u32,
    output_width: u32,
    count: *mut i32,
}

#[repr(C)]
struct JitterOffsetQuery {
    header: Header,
    index: i32,
    phases: i32,
    x: *mut f32,
    y: *mut f32,
}

#[repr(C)]
struct MemoryUsageQuery {
    header: Header,
    usage: *mut [u64; 2],
}

type CreateContextFn =
    unsafe extern "C" fn(device: *mut c_void, context: *mut XessContext) -> XessResult;
type InitFn =
    unsafe extern "C" fn(context: XessContext, params: *const XessD3D12InitParams) -> XessResult;
type ExecuteFn = unsafe extern "C" fn(
    context: XessContext,
    list: *mut c_void,
    params: *const XessD3D12ExecuteParams,
) -> XessResult;
type OptimalInputFn = unsafe extern "C" fn(
    context: XessContext,
    output: *const Xess2d,
    quality: i32,
    optimal: *mut Xess2d,
    min: *mut Xess2d,
    max: *mut Xess2d,
) -> XessResult;
type SetScaleFn = unsafe extern "C" fn(context: XessContext, x: f32, y: f32) -> XessResult;
type DestroyContextFn = unsafe extern "C" fn(context: XessContext) -> XessResult;
type GetVersionFn = unsafe extern "C" fn(version: *mut XessVersion) -> XessResult;
type GetPropertiesFn = unsafe extern "C" fn(
    context: XessContext,
    output: *const Xess2d,
    properties: *mut XessProperties,
) -> XessResult;
type ForceLegacyScaleFn =
    unsafe extern "C" fn(context: XessContext, force: bool) -> XessResult;
type LogCallback = unsafe extern "C" fn(message: *const c_char, level: i32);
type SetLoggingCallbackFn = unsafe extern "C" fn(
    context: XessContext,
    level: i32,
    callback: LogCallback,
) -> XessResult;
type IsOptimalDriverFn = unsafe extern "C" fn(context: XessContext) -> XessResult;

pub(super) struct Host {
    _library: Library,
    device: ID3D12Device,
    create_context: CreateContextFn,
    init: InitFn,
    execute: ExecuteFn,
    optimal_input: OptimalInputFn,
    set_velocity_scale: SetScaleFn,
    set_jitter_scale: SetScaleFn,
    destroy_context: DestroyContextFn,
    get_properties: Option<GetPropertiesFn>,
    force_legacy_scale: Option<ForceLegacyScaleFn>,
    set_logging_callback: Option<SetLoggingCallbackFn>,
    provider_id: u64,
    version_cstr: CString,
}

// SAFETY: D3D12 devices are free-threaded; function pointers live for the lifetime of `_library`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

struct ActiveXess {
    handle: XessContext,
    output: Xess2d,
    flags: u32,
    range: (Xess2d, Xess2d),
}

// SAFETY: `ActiveXess` is only accessed while holding `Context::state`.
unsafe impl Send for ActiveXess {}

struct ContextState {
    live: bool,
    active: Option<ActiveXess>,
}

struct Context {
    create: CreateUpscale,
    memory_usage_bytes: u64,
    state: Mutex<ContextState>,
    first_dispatch: std::sync::Once,
    dispatches: AtomicU64,
    failed: AtomicU64,
}

// SAFETY: `CreateUpscale` is retained as plain values; `state` serializes access to the XeSS handle.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

static CONTEXTS: Mutex<BTreeMap<usize, Arc<Context>>> = Mutex::new(BTreeMap::new());
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

unsafe extern "C" fn xess_log_callback(message: *const c_char, level: i32) {
    if message.is_null() {
        return;
    }
    // SAFETY: Intel XeSS passes a NUL-terminated UTF-8 string valid for this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    match level {
        LOG_LEVEL_ERROR => tracing::error!(target: "victory_hle::xess", "{text}"),
        LOG_LEVEL_WARNING => tracing::warn!(target: "victory_hle::xess", "{text}"),
        LOG_LEVEL_INFO => tracing::info!(target: "victory_hle::xess", "{text}"),
        _ => tracing::debug!(target: "victory_hle::xess", "{text}"),
    }
}

fn xess_log_level() -> Option<i32> {
    static LEVEL: OnceLock<Option<i32>> = OnceLock::new();
    *LEVEL.get_or_init(|| parse_log_level(std::env::var("VICTORY_XESS_LOG").ok().as_deref()))
}

fn parse_log_level(raw: Option<&str>) -> Option<i32> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "off" | "false" => None,
        "debug" | "trace" => Some(LOG_LEVEL_DEBUG),
        "1" | "info" => Some(LOG_LEVEL_INFO),
        "warn" | "warning" => Some(LOG_LEVEL_WARNING),
        "error" => Some(LOG_LEVEL_ERROR),
        _ => None,
    }
}

/// Parses `"x,y"` scale multipliers; returns `[1.0, 1.0]` when unset or malformed.
fn parse_pair(raw: Option<&str>) -> [f32; 2] {
    let Some(raw) = raw else {
        return [1.0, 1.0];
    };
    let mut parts = raw.split(',').map(|s| s.trim().parse::<f32>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(x)), Some(Some(y)), None) if x.is_finite() && y.is_finite() => [x, y],
        _ => [1.0, 1.0],
    }
}

fn velocity_scale_override() -> [f32; 2] {
    static MV: OnceLock<[f32; 2]> = OnceLock::new();
    *MV.get_or_init(|| {
        let pair = parse_pair(std::env::var("VICTORY_XESS_MV").ok().as_deref());
        if pair != [1.0, 1.0] {
            tracing::info!(scale = ?pair, "XeSS: custom velocity scale multiplier (VICTORY_XESS_MV)");
        }
        pair
    })
}

fn jitter_scale_override() -> [f32; 2] {
    static JITTER: OnceLock<[f32; 2]> = OnceLock::new();
    *JITTER.get_or_init(|| {
        let pair = parse_pair(std::env::var("VICTORY_XESS_JITTER").ok().as_deref());
        if pair != [1.0, 1.0] {
            tracing::info!(scale = ?pair, "XeSS: custom jitter scale multiplier (VICTORY_XESS_JITTER)");
        }
        pair
    })
}

fn xess_flags(ffx_flags: u32, has_exposure: bool, has_reactive: bool) -> u32 {
    let mut flags = 0u32;
    if ffx_flags & FFX_HIGH_DYNAMIC_RANGE == 0 {
        flags |= FLAG_LDR_INPUT_COLOR;
    }
    if ffx_flags & FFX_DISPLAY_RESOLUTION_MV != 0 {
        flags |= FLAG_HIGH_RES_MV;
    }
    if ffx_flags & FFX_MV_JITTERED != 0 {
        flags |= FLAG_JITTERED_MV;
    }
    if ffx_flags & FFX_DEPTH_INVERTED != 0 {
        flags |= FLAG_INVERTED_DEPTH;
    }
    if has_exposure && ffx_flags & FFX_AUTO_EXPOSURE == 0 {
        flags |= FLAG_EXPOSURE_SCALE_TEXTURE;
    } else if ffx_flags & FFX_AUTO_EXPOSURE != 0 {
        flags |= FLAG_ENABLE_AUTOEXPOSURE;
    }
    if has_reactive {
        flags |= FLAG_RESPONSIVE_PIXEL_MASK;
    }
    flags
}

/// Optional tie-breaker quality hint derived from `VICTORY_XESS` (for legacy/3.x overlap).
fn preferred_quality(raw: Option<&str>) -> Option<i32> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "aa" => Some(QUALITY_AA),
        "ultra-quality" => Some(QUALITY_ULTRA_QUALITY_PLUS),
        "quality" => Some(QUALITY_ULTRA_QUALITY),
        "balanced" => Some(QUALITY_QUALITY),
        "performance" => Some(QUALITY_BALANCED),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QualityMatch {
    quality: i32,
    name: &'static str,
    optimal: Xess2d,
    range: (Xess2d, Xess2d),
}

/// Picks the XeSS quality mode whose `[min, max]` range contains `render` and
/// whose `optimal` input size is closest to `render`.
fn choose_best_quality(
    render: Xess2d,
    preferred: Option<i32>,
    candidates: impl IntoIterator<Item = QualityMatch>,
) -> Option<QualityMatch> {
    candidates
        .into_iter()
        .filter(|c| {
            (c.range.0.x..=c.range.1.x).contains(&render.x)
                && (c.range.0.y..=c.range.1.y).contains(&render.y)
        })
        .min_by_key(|c| {
            let dist = u64::from(c.optimal.x.abs_diff(render.x))
                + u64::from(c.optimal.y.abs_diff(render.y));
            let pref_rank = u8::from(preferred != Some(c.quality));
            // Prefer closer optimal resolution, then requested preset, then higher quality.
            (dist, pref_rank, -c.quality)
        })
}

fn result_name(code: XessResult) -> &'static str {
    match code {
        0 => "SUCCESS",
        1 => "WARNING_NONEXISTING_FOLDER",
        2 => "WARNING_OLD_DRIVER",
        -1 => "ERROR_UNSUPPORTED_DEVICE",
        -2 => "ERROR_UNSUPPORTED_DRIVER",
        -3 => "ERROR_UNINITIALIZED",
        -4 => "ERROR_INVALID_ARGUMENT",
        -5 => "ERROR_DEVICE_OUT_OF_MEMORY",
        -6 => "ERROR_DEVICE",
        -7 => "ERROR_NOT_IMPLEMENTED",
        -8 => "ERROR_INVALID_CONTEXT",
        -9 => "ERROR_OPERATION_IN_PROGRESS",
        -10 => "ERROR_UNSUPPORTED",
        -11 => "ERROR_CANT_LOAD_LIBRARY",
        -12 => "ERROR_WRONG_CALL_ORDER",
        _ => "ERROR_UNKNOWN",
    }
}

/// FidelityFX's Halton(2, 3) sequence (`ffx_fsr3upscaler.cpp`).
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    let mut current = index;
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current /= base;
    }
    result
}

fn ffx_quality_ratio(quality: u32) -> Option<f32> {
    Some(match quality {
        0 => 1.0,
        1 => 1.5,
        2 => 1.7,
        3 => 2.0,
        4 => 3.0,
        _ => return None,
    })
}

fn ffx_phase_count(render_width: u32, output_width: u32) -> Option<i32> {
    if render_width == 0 {
        return None;
    }
    let ratio = output_width as f32 / render_width as f32;
    Some(((8.0f32 * ratio * ratio) as i32).max(1))
}

fn ffx_jitter_offset(index: i32, phases: i32) -> Option<[f32; 2]> {
    if phases <= 0 {
        return None;
    }
    let sample = index.rem_euclid(phases) + 1;
    Some([halton(sample, 2) - 0.5, halton(sample, 3) - 0.5])
}

pub(super) fn load(dir: &Path) -> Result<(Host, String), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };

    let path = std::path::absolute(dir.join(DLL)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {DLL} there"));
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let search = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: NUL-terminated full path to the user's Intel XeSS DLL.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), search) };
    if module.is_null() {
        return Err(format!(
            "{DLL} did not load ({})",
            std::io::Error::last_os_error()
        ));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: loaded module and NUL-terminated ASCII export name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {}", name.to_string_lossy()))
    };
    let find_opt = |name: &CStr| {
        // SAFETY: as above.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as *const c_void)
    };

    let device = victory_gpu::external::host_device().ok_or("there is no host GPU")?;

    // SAFETY: Intel XeSS SDK v3.0.2 C ABI signatures (`xess.h`, `xess_d3d12.h`).
    let (
        create_context,
        init,
        execute,
        optimal_input,
        set_velocity_scale,
        set_jitter_scale,
        destroy_context,
        get_version,
        get_properties,
        force_legacy_scale,
        set_logging_callback,
        is_optimal_driver,
    ) = unsafe {
        (
            std::mem::transmute::<*const c_void, CreateContextFn>(find(c"xessD3D12CreateContext")?),
            std::mem::transmute::<*const c_void, InitFn>(find(c"xessD3D12Init")?),
            std::mem::transmute::<*const c_void, ExecuteFn>(find(c"xessD3D12Execute")?),
            std::mem::transmute::<*const c_void, OptimalInputFn>(find(
                c"xessGetOptimalInputResolution",
            )?),
            std::mem::transmute::<*const c_void, SetScaleFn>(find(c"xessSetVelocityScale")?),
            std::mem::transmute::<*const c_void, SetScaleFn>(find(c"xessSetJitterScale")?),
            std::mem::transmute::<*const c_void, DestroyContextFn>(find(c"xessDestroyContext")?),
            find_opt(c"xessGetVersion")
                .map(|p| std::mem::transmute::<*const c_void, GetVersionFn>(p)),
            find_opt(c"xessGetProperties")
                .map(|p| std::mem::transmute::<*const c_void, GetPropertiesFn>(p)),
            find_opt(c"xessForceLegacyScaleFactors")
                .map(|p| std::mem::transmute::<*const c_void, ForceLegacyScaleFn>(p)),
            find_opt(c"xessSetLoggingCallback")
                .map(|p| std::mem::transmute::<*const c_void, SetLoggingCallbackFn>(p)),
            find_opt(c"xessIsOptimalDriver")
                .map(|p| std::mem::transmute::<*const c_void, IsOptimalDriverFn>(p)),
        )
    };

    let mut version = XessVersion::default();
    if let Some(get) = get_version {
        // SAFETY: valid out-pointer to `xess_version_t`.
        let _ = unsafe { get(&mut version) };
    }

    // Probe device compatibility at startup (SM 6.4 / DP4a support check) so an
    // unsupported GPU fails immediately rather than mid-frame.
    let mut probe: XessContext = null_mut();
    // SAFETY: live D3D12 device and out-pointer.
    let probe_code = unsafe { create_context(device.as_raw(), &mut probe) };
    if probe_code != XESS_RESULT_SUCCESS || probe.is_null() {
        return Err(format!(
            "xessD3D12CreateContext rejected the host GPU ({} / {probe_code}; SM 6.4 / DP4a required)",
            result_name(probe_code)
        ));
    }
    if let Some(check) = is_optimal_driver {
        // SAFETY: freshly created XeSS context.
        let status = unsafe { check(probe) };
        if status == XESS_RESULT_WARNING_OLD_DRIVER {
            tracing::warn!("XeSS: driver reported as non-optimal (XESS_RESULT_WARNING_OLD_DRIVER)");
        }
    }
    // SAFETY: `probe` was never initialized or executed on any command list.
    let _ = unsafe { destroy_context(probe) };

    let version_str = if version.major > 0 {
        format!("XeSS {}.{}.{}", version.major, version.minor, version.patch)
    } else {
        String::from("XeSS")
    };
    let provider_id = (0x5865_5353u64 << 32)
        | (u64::from(version.major) << 16)
        | (u64::from(version.minor) << 8)
        | u64::from(version.patch);
    let version_cstr = CString::new(version_str.as_str()).unwrap_or_else(|_| c"XeSS".to_owned());

    Ok((
        Host {
            _library: library,
            device,
            create_context,
            init,
            execute,
            optimal_input,
            set_velocity_scale,
            set_jitter_scale,
            destroy_context,
            get_properties,
            force_legacy_scale,
            set_logging_callback,
            provider_id,
            version_cstr,
        },
        version_str,
    ))
}

fn query_memory_estimate(host: &Host, output: [u32; 2]) -> u64 {
    let Some(get_props) = host.get_properties else {
        return FALLBACK_MEMORY_USAGE_BYTES;
    };
    if output[0] == 0 || output[1] == 0 {
        return FALLBACK_MEMORY_USAGE_BYTES;
    }
    let mut handle: XessContext = null_mut();
    // SAFETY: live host device and out-pointer.
    let code = unsafe { (host.create_context)(host.device.as_raw(), &mut handle) };
    if code != XESS_RESULT_SUCCESS || handle.is_null() {
        return FALLBACK_MEMORY_USAGE_BYTES;
    }
    let mut props = XessProperties::default();
    let res = Xess2d {
        x: output[0],
        y: output[1],
    };
    // SAFETY: valid XeSS context and structs.
    let prop_code = unsafe { get_props(handle, &res, &mut props) };
    // SAFETY: uninitialized temporary context.
    let _ = unsafe { (host.destroy_context)(handle) };
    if prop_code == XESS_RESULT_SUCCESS {
        let total = props
            .temp_buffer_heap_size
            .saturating_add(props.temp_texture_heap_size);
        if total > 0 {
            return total;
        }
    }
    FALLBACK_MEMORY_USAGE_BYTES
}

pub(super) fn create_context(
    host: &Host,
    context: *mut *mut c_void,
    desc: *mut Header,
) -> u32 {
    if context.is_null() || desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: title passes a FidelityFX description chain.
    let kind = unsafe { (*desc).kind };
    if kind != CREATE_UPSCALE {
        once!(
            warn,
            kind = format_args!("{kind:#x}"),
            "XeSS: only the upscaler runs on the host; another FidelityFX effect was refused"
        );
        return super::fidelityfx::NO_PROVIDER;
    }
    // SAFETY: validated `CREATE_UPSCALE` header.
    let upscale = unsafe { desc.cast::<CreateUpscale>().read() };
    let memory_usage_bytes = query_memory_estimate(host, upscale.max_output);
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed) as usize;
    CONTEXTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        handle,
        Arc::new(Context {
            create: upscale,
            memory_usage_bytes,
            state: Mutex::new(ContextState {
                live: true,
                active: None,
            }),
            first_dispatch: std::sync::Once::new(),
            dispatches: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        }),
    );
    // SAFETY: non-null output slot for the opaque FidelityFX context handle.
    unsafe { context.write(handle as *mut c_void) };
    tracing::info!(
        provider = %host.version_cstr.to_string_lossy(),
        render = ?upscale.max_render,
        output = ?upscale.max_output,
        flags = format_args!("{:#x}", upscale.flags),
        est_vram_mb = memory_usage_bytes >> 20,
        "XeSS: upscaler context registered"
    );
    OK
}

pub(super) fn destroy_context(host: &Host, context: *mut *mut c_void) -> u32 {
    if context.is_null() {
        return PARAMETER;
    }
    // SAFETY: title passes its context slot.
    let handle = unsafe { *context } as usize;
    let ctx = CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let Some(ctx) = ctx else { return PARAMETER };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.live {
        return PARAMETER;
    }
    if let Some(active) = state.active.take() {
        // Settle submitted GPU work before freeing XeSS internal resources.
        victory_gpu::external::finish_submitted();
        // SAFETY: owned XeSS context settled above.
        let code = unsafe { (host.destroy_context)(active.handle) };
        if code != XESS_RESULT_SUCCESS {
            tracing::warn!(
                code,
                status = result_name(code),
                "XeSS: xessDestroyContext returned non-success"
            );
        }
    }
    state.live = false;
    let mut contexts = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    if contexts
        .get(&handle)
        .is_some_and(|current| Arc::ptr_eq(current, &ctx))
    {
        contexts.remove(&handle);
    }
    // SAFETY: title's context slot.
    unsafe { context.write(null_mut()) };
    OK
}

pub(super) fn configure(desc: *mut Header) -> u32 {
    if desc.is_null() {
        return PARAMETER;
    }
    OK
}

pub(super) fn query(host: &Host, context: *mut *mut c_void, desc: *mut Header) -> u32 {
    let memory_usage = if !context.is_null() {
        // SAFETY: title's optional context slot.
        let handle = unsafe { *context } as usize;
        CONTEXTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .map(|c| c.memory_usage_bytes)
            .unwrap_or(FALLBACK_MEMORY_USAGE_BYTES)
    } else {
        FALLBACK_MEMORY_USAGE_BYTES
    };
    query_pure(
        desc,
        host.provider_id,
        host.version_cstr.as_ptr(),
        memory_usage,
        |output| query_memory_estimate(host, output),
    )
}

/// Pure FidelityFX query evaluator (factored out so unit tests can verify every
/// query type without loading `libxess.dll`).
fn query_pure(
    desc: *mut Header,
    provider_id: u64,
    provider_name: *const c_char,
    context_memory_bytes: u64,
    memory_for_output: impl FnOnce([u32; 2]) -> u64,
) -> u32 {
    if desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: non-null FidelityFX query header.
    let kind = unsafe { (*desc).kind };
    match kind {
        GET_VERSIONS => {
            // SAFETY: `GetVersions` layout verified in `fidelityfx.rs`.
            let q = unsafe { &*desc.cast::<GetVersions>() };
            if q.count.is_null() {
                return PARAMETER;
            }
            if q.create_kind != CREATE_UPSCALE {
                // SAFETY: caller's count pointer.
                unsafe { q.count.write(0) };
                return OK;
            }
            if q.ids.is_null() && q.names.is_null() {
                // SAFETY: caller's count pointer.
                unsafe { q.count.write(1) };
                return OK;
            }
            // SAFETY: caller's count pointer.
            let capacity = unsafe { q.count.read() };
            // SAFETY: report 1 available upscaler provider.
            unsafe { q.count.write(1) };
            if capacity < 1 {
                return PARAMETER;
            }
            if !q.ids.is_null() {
                // SAFETY: capacity >= 1.
                unsafe { q.ids.write(provider_id) };
            }
            if !q.names.is_null() {
                // SAFETY: capacity >= 1; `provider_name` is static/host-owned NUL-terminated.
                unsafe { q.names.write(provider_name) };
            }
            OK
        }
        GET_PROVIDER_VERSION => {
            // SAFETY: `ProviderVersion` layout.
            let q = unsafe { &mut *desc.cast::<ProviderVersion>() };
            q.id = provider_id;
            q.name = provider_name;
            OK
        }
        GET_UPSCALE_RATIO => {
            // SAFETY: `RatioQuery` layout.
            let q = unsafe { &*desc.cast::<RatioQuery>() };
            if q.ratio.is_null() {
                return PARAMETER;
            }
            let Some(ratio) = ffx_quality_ratio(q.quality) else {
                return PARAMETER;
            };
            // SAFETY: caller's out pointer.
            unsafe { q.ratio.write(ratio) };
            OK
        }
        GET_RENDER_RESOLUTION => {
            // SAFETY: `RenderResolutionQuery` layout.
            let q = unsafe { &*desc.cast::<RenderResolutionQuery>() };
            if q.width.is_null() || q.height.is_null() {
                return PARAMETER;
            }
            let Some(ratio) = ffx_quality_ratio(q.quality) else {
                return PARAMETER;
            };
            let align = |size: u32| {
                let raw = (size as f32 / ratio) as u32;
                let even = raw & !1;
                if even > 0 { even } else { raw }
            };
            // SAFETY: caller's out pointers.
            unsafe {
                q.width.write(align(q.display[0]));
                q.height.write(align(q.display[1]));
            }
            OK
        }
        GET_JITTER_PHASE_COUNT => {
            // SAFETY: `PhaseCountQuery` layout.
            let q = unsafe { &*desc.cast::<PhaseCountQuery>() };
            if q.count.is_null() {
                return PARAMETER;
            }
            let Some(phases) = ffx_phase_count(q.render_width, q.output_width) else {
                return PARAMETER;
            };
            // SAFETY: caller's out pointer.
            unsafe { q.count.write(phases) };
            OK
        }
        GET_JITTER_OFFSET => {
            // SAFETY: `JitterOffsetQuery` layout.
            let q = unsafe { &*desc.cast::<JitterOffsetQuery>() };
            if q.x.is_null() || q.y.is_null() {
                return PARAMETER;
            }
            let Some([x, y]) = ffx_jitter_offset(q.index, q.phases) else {
                return PARAMETER;
            };
            // SAFETY: caller's out pointers.
            unsafe {
                q.x.write(x);
                q.y.write(y);
            }
            OK
        }
        GET_GPU_MEMORY_USAGE => {
            // SAFETY: `MemoryUsageQuery` layout.
            let q = unsafe { &*desc.cast::<MemoryUsageQuery>() };
            if q.usage.is_null() {
                return PARAMETER;
            }
            // SAFETY: `[total, aliasable]`.
            unsafe { q.usage.write([context_memory_bytes, context_memory_bytes]) };
            OK
        }
        MEMORY_USAGE_WITH_DEVICE => {
            // SAFETY: `MemoryUsageWithDevice` layout.
            let q = unsafe { &*desc.cast::<MemoryUsageWithDevice>() };
            if q.usage.is_null() {
                return PARAMETER;
            }
            let bytes = memory_for_output(q.max_output);
            // SAFETY: caller's `FfxApiEffectMemoryUsage` (`[u64; 2]`).
            unsafe { q.usage.cast::<[u64; 2]>().write([bytes, bytes]) };
            OK
        }
        other => {
            once!(
                warn,
                kind = format_args!("{other:#x}"),
                "XeSS: unhandled FidelityFX query type"
            );
            UNKNOWN_TYPE
        }
    }
}

fn probe_qualities(
    host: &Host,
    handle: XessContext,
    output: Xess2d,
    render: Xess2d,
    preferred: Option<i32>,
) -> Option<QualityMatch> {
    let mut matches = Vec::with_capacity(QUALITIES.len());
    for &(quality, name) in &QUALITIES {
        let (mut optimal, mut min, mut max) =
            (Xess2d::default(), Xess2d::default(), Xess2d::default());
        // SAFETY: live XeSS context and valid pointers.
        let code = unsafe {
            (host.optimal_input)(handle, &output, quality, &mut optimal, &mut min, &mut max)
        };
        if code == XESS_RESULT_SUCCESS {
            matches.push(QualityMatch {
                quality,
                name,
                optimal,
                range: (min, max),
            });
        }
    }
    choose_best_quality(render, preferred, matches)
}

/// Ensures `state.active` matches `(output, render, flags)`.
///
/// MUST be called OUTSIDE `victory_gpu::external::record(...)` so any prior
/// XeSS context can settle submitted GPU work cleanly without holding a
/// command-list mutex.
fn ensure_active(
    host: &Host,
    state: &mut ContextState,
    output: Xess2d,
    render: Xess2d,
    flags: u32,
) -> Result<XessContext, String> {
    let fits = |active: &ActiveXess| {
        active.output == output
            && active.flags == flags
            && (active.range.0.x..=active.range.1.x).contains(&render.x)
            && (active.range.0.y..=active.range.1.y).contains(&render.y)
    };
    if let Some(active) = state.active.as_ref()
        && fits(active)
    {
        return Ok(active.handle);
    }
    if let Some(old) = state.active.take() {
        victory_gpu::external::finish_submitted();
        // SAFETY: owned XeSS context settled above.
        unsafe { (host.destroy_context)(old.handle) };
    }

    let mut handle: XessContext = null_mut();
    // SAFETY: live host device and out-pointer.
    let code = unsafe { (host.create_context)(host.device.as_raw(), &mut handle) };
    if code != XESS_RESULT_SUCCESS || handle.is_null() {
        return Err(format!(
            "xessD3D12CreateContext failed ({} / {code})",
            result_name(code)
        ));
    }

    if let (Some(set_log), Some(level)) = (host.set_logging_callback, xess_log_level()) {
        // SAFETY: live XeSS context and static `extern "C"` callback.
        let _ = unsafe { set_log(handle, level, xess_log_callback) };
    }

    let preferred = preferred_quality(std::env::var("VICTORY_XESS").ok().as_deref());
    let mut legacy_scales = false;
    let mut chosen = probe_qualities(host, handle, output, render, preferred);
    if chosen.is_none()
        && let Some(force_legacy) = host.force_legacy_scale
    {
        // SAFETY: live XeSS context before `xessD3D12Init`.
        if unsafe { force_legacy(handle, true) } == XESS_RESULT_SUCCESS {
            legacy_scales = true;
            chosen = probe_qualities(host, handle, output, render, preferred);
        }
    }

    let Some(matched) = chosen else {
        // SAFETY: uninitialized context we just created.
        unsafe { (host.destroy_context)(handle) };
        return Err(format!(
            "no XeSS mode covers {}x{} -> {}x{}",
            render.x, render.y, output.x, output.y
        ));
    };

    let init_params = XessD3D12InitParams {
        output_resolution: output,
        quality_setting: matched.quality,
        init_flags: flags,
        creation_node_mask: 0,
        visible_node_mask: 0,
        temp_buffer_heap: null_mut(),
        buffer_heap_offset: 0,
        temp_texture_heap: null_mut(),
        texture_heap_offset: 0,
        pipeline_library: null_mut(),
    };
    // SAFETY: live context and fully initialized `xess_d3d12_init_params_t`.
    let code = unsafe { (host.init)(handle, &init_params) };
    if code != XESS_RESULT_SUCCESS {
        // SAFETY: context we just created.
        unsafe { (host.destroy_context)(handle) };
        return Err(format!(
            "xessD3D12Init failed ({} / {code})",
            result_name(code)
        ));
    }

    let jitter_scale = jitter_scale_override();
    // SAFETY: initialized XeSS context.
    let _ = unsafe { (host.set_jitter_scale)(handle, jitter_scale[0], jitter_scale[1]) };

    tracing::info!(
        output = ?output,
        render = ?render,
        mode = matched.name,
        optimal = ?matched.optimal,
        range = ?matched.range,
        legacy_scales,
        flags = format_args!("{flags:#x}"),
        "XeSS: D3D12 context initialized"
    );

    state.active = Some(ActiveXess {
        handle,
        output,
        flags,
        range: matched.range,
    });
    Ok(handle)
}

enum RecordOutcome {
    Done(u32),
    /// An optional texture (exposure or reactive mask) could not be transitioned
    /// to `NON_PIXEL_SHADER_RESOURCE`; re-initialize XeSS with these flags
    /// outside the command-list lock and retry once.
    RetryWithFlags(u32),
}

pub(super) fn dispatch(host: &Host, context: *mut *mut c_void, desc: *mut Header) -> u32 {
    if desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: non-null FidelityFX dispatch header.
    let kind = unsafe { (*desc).kind };
    if kind != DISPATCH_UPSCALE {
        once!(
            warn,
            kind = format_args!("{kind:#x}"),
            "XeSS: only upscaling runs on the host; a dispatch was refused"
        );
        return UNKNOWN_TYPE;
    }
    if context.is_null() {
        once!(warn, "XeSS dispatch arrived without a context");
        return PARAMETER;
    }
    // SAFETY: validated `DISPATCH_UPSCALE` header.
    let dispatch = unsafe { desc.cast::<DispatchUpscale>().read() };
    if let Some(index) = [0, 1, 2, 6]
        .into_iter()
        .find(|&i| dispatch.resources[i].resource.is_null())
    {
        once!(warn, index, "XeSS dispatch is missing a required texture");
        return PARAMETER;
    }
    // SAFETY: title's context slot.
    let handle = unsafe { *context } as usize;
    let ctx = CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let Some(ctx) = ctx else {
        once!(warn, "XeSS dispatch referenced an unregistered context");
        return PARAMETER;
    };
    let mut state = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.live {
        return PARAMETER;
    }
    let Some(output_size) = dispatch_output(
        dispatch.render_size,
        dispatch.upscale_size,
        ctx.create.max_render,
        ctx.create.max_output,
    ) else {
        once!(
            warn,
            render = ?dispatch.render_size,
            output = ?dispatch.upscale_size,
            max_render = ?ctx.create.max_render,
            max_output = ?ctx.create.max_output,
            "XeSS rejected dispatch dimensions outside the context's allocations"
        );
        return PARAMETER;
    };

    let output = Xess2d {
        x: output_size[0],
        y: output_size[1],
    };
    let render = Xess2d {
        x: dispatch.render_size[0],
        y: dispatch.render_size[1],
    };
    let want_exposure = !dispatch.resources[3].resource.is_null()
        && ctx.create.flags & FFX_AUTO_EXPOSURE == 0;
    let want_reactive = !dispatch.resources[4].resource.is_null();
    let mut target_flags = xess_flags(ctx.create.flags, want_exposure, want_reactive);
    let list = dispatch.list.cast::<Object>().cast_const();

    for attempt in 0..2 {
        let xess_handle = match ensure_active(host, &mut state, output, render, target_flags) {
            Ok(h) => h,
            Err(why) => {
                ctx.failed.fetch_add(1, Ordering::Relaxed);
                once!(warn, %why, "XeSS: failed to initialize upscaler context");
                return PARAMETER;
            }
        };
        let outcome = victory_gpu::external::record(list, |recording| {
            record_dispatch(
                recording,
                host,
                xess_handle,
                &ctx,
                &dispatch,
                output_size,
                target_flags,
            )
        });
        match outcome {
            Some(RecordOutcome::Done(code)) => return code,
            Some(RecordOutcome::RetryWithFlags(next_flags)) if attempt == 0 => {
                target_flags = next_flags;
            }
            Some(RecordOutcome::RetryWithFlags(_)) => {
                ctx.failed.fetch_add(1, Ordering::Relaxed);
                return PARAMETER;
            }
            None => {
                ctx.failed.fetch_add(1, Ordering::Relaxed);
                once!(warn, "XeSS could not record to the title command list");
                return PARAMETER;
            }
        }
    }
    PARAMETER
}

fn record_dispatch(
    list: &victory_gpu::external::Recording<'_>,
    host: &Host,
    xess_handle: XessContext,
    ctx: &Context,
    dispatch: &DispatchUpscale,
    output_size: [u32; 2],
    active_flags: u32,
) -> RecordOutcome {
    let output_obj = dispatch.resources[6].resource.cast::<Object>();
    let mut textures: [Option<ID3D12Resource>; 7] = Default::default();
    let mut backing_extents = [None; 7];
    let mut restore: Vec<(*const Object, u32)> = Vec::new();

    let restore_all = |restore: Vec<(*const Object, u32)>| {
        for (res, orig) in restore {
            let _ = list.texture(res, orig);
        }
    };

    let use_exposure = active_flags & FLAG_EXPOSURE_SCALE_TEXTURE != 0;
    let use_reactive = active_flags & FLAG_RESPONSIVE_PIXEL_MASK != 0;

    for index in [0usize, 1, 2, 3, 4, 6] {
        if index == 3 && !use_exposure {
            continue;
        }
        if index == 4 && !use_reactive {
            continue;
        }
        let r = &dispatch.resources[index];
        if r.resource.is_null() {
            continue;
        }
        let optional = index == 3 || index == 4;
        let title_res = r.resource.cast::<Object>();
        if index < 6 && list.prepare_input(title_res).is_none() {
            if optional {
                continue;
            }
            once!(
                warn,
                index,
                "XeSS input could not be prepared on the title command list"
            );
            restore_all(restore);
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::Done(PARAMETER);
        }
        let wanted_host = if index == 6 {
            HOST_UNORDERED_ACCESS
        } else {
            HOST_COMPUTE_READ
        };
        let orig_host = host_state(r.state);
        let transitioned = list
            .texture(title_res, wanted_host)
            .filter(|&(_, st)| st == wanted_host);
        let Some((texture, _)) = transitioned else {
            if optional {
                continue;
            }
            once!(
                warn,
                index,
                state = r.state,
                "XeSS: a required texture has no host copy in the state XeSS needs"
            );
            restore_all(restore);
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::Done(PARAMETER);
        };
        if let Some(orig) = orig_host
            && orig != wanted_host
        {
            restore.push((title_res, orig));
        }
        // SAFETY: live D3D12 texture held for this dispatch.
        let desc = unsafe { texture.GetDesc() };
        backing_extents[index] = Some((desc.Width, desc.Height));
        let needed = minimum_extent(index, ctx.create.flags, dispatch.render_size, output_size);
        if desc.Width < u64::from(needed[0]) || desc.Height < needed[1] {
            if optional {
                if let Some(orig) = orig_host
                    && orig != wanted_host
                {
                    let _ = list.texture(title_res, orig);
                    restore.pop();
                }
                continue;
            }
            once!(
                warn,
                index,
                ?needed,
                width = desc.Width,
                height = desc.Height,
                "XeSS resource cannot cover the active dispatch rectangle"
            );
            restore_all(restore);
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::Done(PARAMETER);
        }
        textures[index] = Some(texture);
    }

    // If an optional exposure or reactive mask had to be skipped, recreate the
    // XeSS context with matching flags outside the command-list lock.
    let actual_flags = xess_flags(
        ctx.create.flags,
        textures[3].is_some(),
        textures[4].is_some(),
    );
    if actual_flags != active_flags {
        restore_all(restore);
        return RecordOutcome::RetryWithFlags(actual_flags);
    }

    once!(
        info,
        formats = ?textures
            .iter()
            .flatten()
            .map(|t| {
                // SAFETY: live D3D12 texture.
                unsafe { t.GetDesc() }.Format.0
            })
            .collect::<Vec<_>>(),
        "XeSS: first upscaling, host formats of its textures"
    );

    let mv = velocity_scale_override();
    // SAFETY: initialized XeSS context.
    unsafe {
        (host.set_velocity_scale)(
            xess_handle,
            dispatch.motion_scale[0] * mv[0],
            dispatch.motion_scale[1] * mv[1],
        );
    }

    let raw = |i: usize| textures[i].as_ref().map_or(null_mut(), |t| t.as_raw());
    let reset = u32::from(dispatch.settings[4] & 0xff != 0);
    let title_pre_exposure = f32::from_bits(dispatch.settings[3]);
    let params = XessD3D12ExecuteParams {
        color: raw(0),
        velocity: raw(2),
        depth: raw(1),
        exposure_scale: raw(3),
        responsive_mask: raw(4),
        output: raw(6),
        jitter_offset_x: dispatch.jitter[0],
        jitter_offset_y: dispatch.jitter[1],
        exposure_scale_value: 1.0,
        reset_history: reset,
        input_width: dispatch.render_size[0],
        input_height: dispatch.render_size[1],
        input_color_base: Xess2d::default(),
        input_motion_vector_base: Xess2d::default(),
        input_depth_base: Xess2d::default(),
        input_responsive_mask_base: Xess2d::default(),
        reserved0: Xess2d::default(),
        output_color_base: Xess2d::default(),
        descriptor_heap: null_mut(),
        descriptor_heap_offset: 0,
    };

    // SAFETY: open host command list, live textures in `NON_PIXEL_SHADER_RESOURCE` /
    // `UNORDERED_ACCESS`, and initialized XeSS context.
    let code = unsafe { (host.execute)(xess_handle, list.commands().as_raw(), &params) };
    restore_all(restore);

    if code == XESS_RESULT_SUCCESS {
        victory_gpu::external::output_written(output_obj);
        list.frame_generation_inputs(
            dispatch.resources[1].resource.cast::<Object>(),
            dispatch.resources[2].resource.cast::<Object>(),
            frame_inputs(dispatch, ctx.create.flags),
        );
        let count = ctx.dispatches.fetch_add(1, Ordering::Relaxed) + 1;
        ctx.first_dispatch.call_once(|| {
            tracing::info!(
                render = ?dispatch.render_size,
                output = ?output_size,
                ?backing_extents,
                jitter = ?dispatch.jitter,
                motion_vector_scale = ?dispatch.motion_scale,
                exposure = textures[3].is_some(),
                reactive = textures[4].is_some(),
                xess_flags = format_args!("{actual_flags:#x}"),
                title_pre_exposure,
                reset,
                "XeSS recorded the title's temporal dispatch"
            );
        });
        if count.is_multiple_of(5000) {
            tracing::info!(
                upscalings = count,
                failed = ctx.failed.load(Ordering::Relaxed),
                render = ?dispatch.render_size,
                output = ?output_size,
                "XeSS: upscaling progress"
            );
        }
        RecordOutcome::Done(OK)
    } else {
        ctx.failed.fetch_add(1, Ordering::Relaxed);
        once!(
            warn,
            code,
            status = result_name(code),
            "XeSS provider rejected the title dispatch"
        );
        RecordOutcome::Done(PARAMETER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null;

    fn header(kind: u64) -> Header {
        Header {
            kind,
            next: null_mut(),
        }
    }

    #[test]
    fn xess_flags_map_all_fidelityfx_bits() {
        // HDR + inverted depth + auto exposure (title's typical 0x29).
        assert_eq!(
            xess_flags(0x29, false, false),
            FLAG_INVERTED_DEPTH | FLAG_ENABLE_AUTOEXPOSURE
        );
        // Even if an exposure texture is non-null, FFX_AUTO_EXPOSURE wins.
        assert_eq!(
            xess_flags(0x29, true, true),
            FLAG_INVERTED_DEPTH | FLAG_ENABLE_AUTOEXPOSURE | FLAG_RESPONSIVE_PIXEL_MASK
        );
        // LDR + high-res jittered MV + explicit exposure texture + reactive mask.
        assert_eq!(
            xess_flags(
                FFX_DISPLAY_RESOLUTION_MV | FFX_MV_JITTERED,
                true,
                true,
            ),
            FLAG_LDR_INPUT_COLOR
                | FLAG_HIGH_RES_MV
                | FLAG_JITTERED_MV
                | FLAG_EXPOSURE_SCALE_TEXTURE
                | FLAG_RESPONSIVE_PIXEL_MASK
        );
        // HDR with no auto-exposure and no exposure texture leaves both exposure flags clear.
        assert_eq!(xess_flags(FFX_HIGH_DYNAMIC_RANGE, false, false), 0);
    }

    #[test]
    fn parses_scale_pairs_and_log_levels() {
        assert_eq!(parse_pair(None), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("")), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("-1,1")), [-1.0, 1.0]);
        assert_eq!(parse_pair(Some(" -1.0 , -1.0 ")), [-1.0, -1.0]);
        assert_eq!(parse_pair(Some("1,2,3")), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("NaN,1")), [1.0, 1.0]);
        assert_eq!(parse_pair(Some("inf,1")), [1.0, 1.0]);

        assert_eq!(parse_log_level(None), None);
        assert_eq!(parse_log_level(Some("0")), None);
        assert_eq!(parse_log_level(Some("off")), None);
        assert_eq!(parse_log_level(Some("1")), Some(LOG_LEVEL_INFO));
        assert_eq!(parse_log_level(Some("debug")), Some(LOG_LEVEL_DEBUG));
        assert_eq!(parse_log_level(Some("WARN")), Some(LOG_LEVEL_WARNING));
        assert_eq!(parse_log_level(Some("error")), Some(LOG_LEVEL_ERROR));
    }

    #[test]
    fn selects_closest_quality_mode_within_range() {
        // Simulated XeSS 3.0.2 ratios for 3840x2160 output.
        let table = [
            QualityMatch {
                quality: QUALITY_AA,
                name: "native AA",
                optimal: Xess2d { x: 3840, y: 2160 },
                range: (Xess2d { x: 3840, y: 2160 }, Xess2d { x: 3840, y: 2160 }),
            },
            QualityMatch {
                quality: QUALITY_ULTRA_QUALITY_PLUS,
                name: "ultra quality plus",
                optimal: Xess2d { x: 2954, y: 1662 },
                range: (Xess2d { x: 1920, y: 1080 }, Xess2d { x: 3840, y: 2160 }),
            },
            QualityMatch {
                quality: QUALITY_ULTRA_QUALITY,
                name: "ultra quality",
                optimal: Xess2d { x: 2560, y: 1440 },
                range: (Xess2d { x: 1920, y: 1080 }, Xess2d { x: 3840, y: 2160 }),
            },
            QualityMatch {
                quality: QUALITY_QUALITY,
                name: "quality",
                optimal: Xess2d { x: 2134, y: 1200 },
                range: (Xess2d { x: 1920, y: 1080 }, Xess2d { x: 3840, y: 2160 }),
            },
            QualityMatch {
                quality: QUALITY_BALANCED,
                name: "balanced",
                optimal: Xess2d { x: 1920, y: 1080 },
                range: (Xess2d { x: 1280, y: 720 }, Xess2d { x: 3840, y: 2160 }),
            },
        ];

        // 1.0x -> Native AA
        assert_eq!(
            choose_best_quality(Xess2d { x: 3840, y: 2160 }, None, table)
                .unwrap()
                .quality,
            QUALITY_AA
        );
        // 1.3x -> Ultra Quality Plus
        assert_eq!(
            choose_best_quality(Xess2d { x: 2952, y: 1660 }, None, table)
                .unwrap()
                .quality,
            QUALITY_ULTRA_QUALITY_PLUS
        );
        // 1.5x -> Ultra Quality (even when wide DRS ranges overlap!)
        assert_eq!(
            choose_best_quality(Xess2d { x: 2560, y: 1440 }, None, table)
                .unwrap()
                .quality,
            QUALITY_ULTRA_QUALITY
        );
        // 1.7x -> Quality (1.8x is closest to 2258x1270)
        assert_eq!(
            choose_best_quality(Xess2d { x: 2258, y: 1270 }, None, table)
                .unwrap()
                .quality,
            QUALITY_QUALITY
        );
        // 2.0x -> Balanced (XeSS 3.0.2 2.0x mode)
        assert_eq!(
            choose_best_quality(Xess2d { x: 1920, y: 1080 }, None, table)
                .unwrap()
                .quality,
            QUALITY_BALANCED
        );
        // Out of all ranges -> None
        assert_eq!(
            choose_best_quality(Xess2d { x: 640, y: 360 }, None, table),
            None
        );
    }

    #[test]
    fn pure_fidelityfx_queries_match_sdk_contract() {
        let provider_id = 0x5865_5353_0003_0002u64;
        let name = c"XeSS 3.0.2";
        let mem = 96 * 1024 * 1024u64;

        // GET_VERSIONS count probe + fill.
        let mut count = 0u64;
        let mut versions = GetVersions {
            header: header(GET_VERSIONS),
            create_kind: CREATE_UPSCALE,
            device: null_mut(),
            count: &mut count,
            ids: null_mut(),
            names: null_mut(),
        };
        assert_eq!(
            query_pure(&mut versions.header, provider_id, name.as_ptr(), mem, |_| mem),
            OK
        );
        assert_eq!(count, 1);

        let mut id_out = 0u64;
        let mut name_out: *const c_char = null();
        versions.ids = &mut id_out;
        versions.names = &mut name_out;
        assert_eq!(
            query_pure(&mut versions.header, provider_id, name.as_ptr(), mem, |_| mem),
            OK
        );
        assert_eq!(id_out, provider_id);
        assert_eq!(unsafe { CStr::from_ptr(name_out) }, name);

        // GET_PROVIDER_VERSION.
        let mut prov = ProviderVersion {
            header: header(GET_PROVIDER_VERSION),
            id: 0,
            name: null(),
        };
        assert_eq!(
            query_pure(&mut prov.header, provider_id, name.as_ptr(), mem, |_| mem),
            OK
        );
        assert_eq!(prov.id, provider_id);
        assert_eq!(unsafe { CStr::from_ptr(prov.name) }, name);

        // GET_UPSCALE_RATIO.
        let mut ratio = 0.0f32;
        for (mode, expected) in [(0, 1.0), (1, 1.5), (2, 1.7), (3, 2.0), (4, 3.0)] {
            let mut q = RatioQuery {
                header: header(GET_UPSCALE_RATIO),
                quality: mode,
                ratio: &mut ratio,
            };
            assert_eq!(
                query_pure(&mut q.header, provider_id, name.as_ptr(), mem, |_| mem),
                OK
            );
            assert_eq!(ratio, expected);
        }

        // GET_RENDER_RESOLUTION at 4K.
        let (mut w, mut h) = (0u32, 0u32);
        for (mode, expected) in [
            (0, [3840, 2160]),
            (1, [2560, 1440]),
            (2, [2258, 1270]),
            (3, [1920, 1080]),
        ] {
            let mut q = RenderResolutionQuery {
                header: header(GET_RENDER_RESOLUTION),
                display: [3840, 2160],
                quality: mode,
                width: &mut w,
                height: &mut h,
            };
            assert_eq!(
                query_pure(&mut q.header, provider_id, name.as_ptr(), mem, |_| mem),
                OK
            );
            assert_eq!([w, h], expected);
        }

        // GET_JITTER_PHASE_COUNT & GET_JITTER_OFFSET (Halton(2, 3) in [-0.5, 0.5]).
        let mut phases = 0i32;
        let mut pq = PhaseCountQuery {
            header: header(GET_JITTER_PHASE_COUNT),
            render_width: 2560,
            output_width: 3840,
            count: &mut phases,
        };
        assert_eq!(
            query_pure(&mut pq.header, provider_id, name.as_ptr(), mem, |_| mem),
            OK
        );
        assert_eq!(phases, 18);

        for i in 0..phases {
            let (mut x, mut y) = (f32::NAN, f32::NAN);
            let mut jq = JitterOffsetQuery {
                header: header(GET_JITTER_OFFSET),
                index: i,
                phases,
                x: &mut x,
                y: &mut y,
            };
            assert_eq!(
                query_pure(&mut jq.header, provider_id, name.as_ptr(), mem, |_| mem),
                OK
            );
            assert!(x.abs() <= 0.5 && y.abs() <= 0.5, "phase {i}: ({x}, {y})");
        }
        // Index 0 -> sample 1: Halton(1, 2) - 0.5 = 0.0, Halton(1, 3) - 0.5 = -1/6.
        let [x0, y0] = ffx_jitter_offset(0, 18).unwrap();
        assert!((x0 - 0.0).abs() < 1e-6);
        assert!((y0 - (1.0 / 3.0 - 0.5)).abs() < 1e-6);

        // GET_GPU_MEMORY_USAGE & MEMORY_USAGE_WITH_DEVICE.
        let mut usage = [0u64; 2];
        let mut mq = MemoryUsageQuery {
            header: header(GET_GPU_MEMORY_USAGE),
            usage: &mut usage,
        };
        assert_eq!(
            query_pure(&mut mq.header, provider_id, name.as_ptr(), mem, |_| mem),
            OK
        );
        assert_eq!(usage, [mem, mem]);

        let mut dev_usage = [0u64; 2];
        let mut dmq = MemoryUsageWithDevice {
            header: header(MEMORY_USAGE_WITH_DEVICE),
            device: null_mut(),
            max_render: [2560, 1440],
            max_output: [3840, 2160],
            flags: 0x29,
            usage: (&raw mut dev_usage).cast(),
        };
        assert_eq!(
            query_pure(&mut dmq.header, provider_id, name.as_ptr(), mem, |out| {
                assert_eq!(out, [3840, 2160]);
                128 * 1024 * 1024
            }),
            OK
        );
        assert_eq!(dev_usage, [128 * 1024 * 1024, 128 * 1024 * 1024]);
    }

    #[test]
    fn missing_xess_dll_returns_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = load(dir.path()).err().unwrap();
        assert!(err.contains(DLL), "unexpected error: {err}");
    }
}
