//! `amd_fidelityfx_loader_xbox.dll`: AMD FidelityFX's API, served by the
//! host's PC build of it (`VICTORY_FIDELITYFX_DIR`) or Intel XeSS
//! (`VICTORY_XESS_DIR`) on the host GPU when the user selects a 4K FSR / XeSS
//! profile, or asks for it at the title's own sizes on any profile
//! (`VICTORY_FSR_HOST=1` / `VICTORY_XESS_HOST=1`). Otherwise the title's own
//! console DLLs serve it.
//!
//! Both builds have the same API (the FidelityFX SDK's, MIT): five functions
//! over chains of descriptions, each starting with a type id and the next
//! one's address; contexts are opaque pointers. The console-specific parts
//! are translated: the backend description names the console device (type
//! 0x0100_0002; on PC type 2 with the host device), and a dispatch names the
//! title's command list and resources (their host list and host copies, in
//! the states the title gives, see `victory_gpu::external`). The rest passes
//! through unchanged: sizes, flags, jitter, motion-vector scale, camera
//! values, the resource descriptions, the context. Only the upscaler: other
//! effects the title asks for (frame generation) are refused. The host makes
//! its own from the upscale's depth and motion with
//! `VICTORY_FIDELITYFX_FRAMEGEN=1` (`victory_gpu::framegen`).
#![allow(non_snake_case)]
// Title code calls these through its import table.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock};

use victory_gpu::object::Object;
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::Interface;

use crate::{HleModule, hle_export};

/// The PC build's upscaler, which has the five functions itself.
const DLL: &str = "amd_fidelityfx_upscaler_dx12.dll";

// Return codes.
pub(super) const OK: u32 = 0;
pub(super) const UNKNOWN_TYPE: u32 = 2;
pub(super) const NO_PROVIDER: u32 = 4;
pub(super) const PARAMETER: u32 = 6;

// Description types.
pub(super) const CREATE_UPSCALE: u64 = 0x1_0000;
pub(super) const DISPATCH_UPSCALE: u64 = 0x1_0001;
const CONSOLE_BACKEND: u64 = 0x100_0002;
const HOST_BACKEND: u64 = 2;
pub(super) const GET_VERSIONS: u64 = 4;
const OVERRIDE_VERSION: u64 = 5;
pub(super) const GET_PROVIDER_VERSION: u64 = 6;
pub(super) const MEMORY_USAGE_WITH_DEVICE: u64 = 0x1_0009;
pub(super) const GET_RENDER_RESOLUTION: u64 = 0x1_0003;
const DISPLAY_RESOLUTION_MOTION_VECTORS: u32 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Header {
    pub(super) kind: u64,
    pub(super) next: *mut Header,
}

/// An upscaler context: flags, largest render and output sizes, a message
/// callback.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct CreateUpscale {
    pub(super) header: Header,
    pub(super) flags: u32,
    pub(super) max_render: [u32; 2],
    pub(super) max_output: [u32; 2],
    pub(super) message: usize,
}

/// The backend description: a device.
#[repr(C)]
struct Backend {
    header: Header,
    device: *mut c_void,
}

/// A resource, its description (type, format, sizes, mips, flags, usage)
/// and the state it is in.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Resource {
    pub(super) resource: *mut c_void,
    pub(super) description: [u32; 8],
    pub(super) state: u32,
}

/// One upscaling: the command list, then colour, depth, motion vectors,
/// exposure, reactive mask, transparency mask and output; then jitter,
/// motion-vector scale, sizes, sharpening, frame time, pre-exposure, reset,
/// camera and flags, which pass through.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct DispatchUpscale {
    pub(super) header: Header,
    pub(super) list: *mut c_void,
    pub(super) resources: [Resource; 7],
    pub(super) jitter: [f32; 2],
    pub(super) motion_scale: [f32; 2],
    pub(super) render_size: [u32; 2],
    pub(super) upscale_size: [u32; 2],
    pub(super) settings: [u32; 10],
}

const _: () = assert!(size_of::<CreateUpscale>() == 0x30);
const _: () = assert!(size_of::<Resource>() == 0x30);
const _: () = assert!(size_of::<DispatchUpscale>() == 0x1b0);

/// The versions a backend offers: count in and out, ids, names.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct GetVersions {
    pub(super) header: Header,
    pub(super) create_kind: u64,
    pub(super) device: *mut c_void,
    pub(super) count: *mut u64,
    pub(super) ids: *mut u64,
    pub(super) names: *mut *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct MemoryUsageWithDevice {
    pub(super) header: Header,
    pub(super) device: *mut c_void,
    pub(super) max_render: [u32; 2],
    pub(super) max_output: [u32; 2],
    pub(super) flags: u32,
    pub(super) usage: *mut c_void,
}

#[repr(C)]
pub(super) struct ProviderVersion {
    pub(super) header: Header,
    pub(super) id: u64,
    pub(super) name: *const c_char,
}

#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

type Create = unsafe extern "C" fn(*mut *mut c_void, *mut Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> u32;
/// Configure, query and dispatch.
type Call = unsafe extern "C" fn(*mut *mut c_void, *mut Header) -> u32;

struct Host {
    _library: Library,
    create: Create,
    destroy: Destroy,
    configure: Call,
    query: Call,
    dispatch: Call,
    device: ID3D12Device,
    provider_id: u64,
}

pub(super) struct Library(pub(super) windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference acquired by LoadLibraryExW.
        unsafe {
            windows_sys::Win32::Foundation::FreeLibrary(self.0);
        }
    }
}

// SAFETY: D3D12 devices are free-threaded; the rest is code.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

enum Provider {
    Amd(Host),
    Xess(super::xess::Host),
}

static PROVIDER: OnceLock<Provider> = OnceLock::new();
struct Context {
    // Serializes recording and destruction for this particular temporal history.
    live: Mutex<bool>,
    first_dispatch: std::sync::Once,
    // The FFX API requires pointers in the creation descriptor to remain
    // live through destroy, including our replacement backend.
    creation: CreateChain,
}

struct CreateChain {
    description: Box<CreateUpscale>,
    _backend: Box<Backend>,
    _version: Box<OverrideVersion>,
}

// SAFETY: after Create, the boxed descriptors are retained immutably.
// The device is held by Host; the remaining extension pointers belong
// to the title under the FFX context lifetime contract.
unsafe impl Send for CreateChain {}
// SAFETY: as above, no thread mutates the retained descriptors.
unsafe impl Sync for CreateChain {}

static CONTEXTS: Mutex<BTreeMap<usize, Arc<Context>>> = Mutex::new(BTreeMap::new());

fn fits(extent: [u32; 2], maximum: [u32; 2]) -> bool {
    extent[0] != 0 && extent[1] != 0 && extent[0] <= maximum[0] && extent[1] <= maximum[1]
}

pub(super) fn dispatch_output(
    render: [u32; 2],
    output: [u32; 2],
    max_render: [u32; 2],
    max_output: [u32; 2],
) -> Option<[u32; 2]> {
    let output = if output == [0, 0] { max_output } else { output };
    (fits(render, max_render) && fits(output, max_output) && fits(render, output)).then_some(output)
}

pub(super) fn minimum_extent(
    index: usize,
    flags: u32,
    render: [u32; 2],
    output: [u32; 2],
) -> [u32; 2] {
    match index {
        6 => output,
        2 if flags & DISPLAY_RESOLUTION_MOTION_VECTORS != 0 => output,
        3 => [1, 1], // Optional exposure texture.
        _ => render,
    }
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// Select the PC AMD FidelityFX provider before the title's import registry is initialized.
pub fn use_host_dir(dir: &Path) -> Result<(), String> {
    let (host, version) = load(dir)?;
    PROVIDER
        .set(Provider::Amd(host))
        .map_err(|_| String::from("FidelityFX provider already initialized"))?;
    victory_gpu::external::set_upscaler_version(version.clone());
    tracing::info!(folder = %dir.display(), version, "FidelityFX: selected PC upscaler");
    Ok(())
}

/// Select Intel XeSS (`libxess.dll` in `dir`) as the host upscaler provider
/// before the title's import registry is initialized.
pub fn use_xess_dir(dir: &Path) -> Result<(), String> {
    let (host, version) = super::xess::load(dir)?;
    PROVIDER
        .set(Provider::Xess(host))
        .map_err(|_| String::from("FidelityFX provider already initialized"))?;
    victory_gpu::external::set_upscaler_version(version.clone());
    tracing::info!(folder = %dir.display(), version, "FidelityFX: selected Intel XeSS upscaler");
    Ok(())
}

/// AMD frame generation on the frames the host upscales, from `dir`.
pub fn use_frame_generation(dir: &Path) -> Result<String, String> {
    victory_gpu::external::use_frame_generation(dir)
}

pub use victory_gpu::external::Camera;

/// Installs the title viewport camera reader used by host frame generation.
pub fn set_camera_source(source: fn() -> Option<Camera>) {
    victory_gpu::external::set_camera_source(source);
}

/// Whether a host upscaler provider (AMD FSR or Intel XeSS) serves the title's
/// FidelityFX imports.
pub(crate) fn serving() -> bool {
    PROVIDER.get().is_some()
}

fn load(dir: &Path) -> Result<(Host, String), String> {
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
    // Its own folder and System32 only, never the current folder.
    let search = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: a NUL-terminated path to the user's FidelityFX build.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), search) };
    if module.is_null() {
        return Err(format!(
            "{DLL} did not load ({})",
            std::io::Error::last_os_error()
        ));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL} has no {}", name.to_string_lossy()))
    };
    let device = victory_gpu::external::host_device().ok_or("there is no host GPU")?;
    // SAFETY: the SDK's ffxQuery export, with its declared signature.
    let query = unsafe { std::mem::transmute::<*const c_void, Call>(find(c"ffxQuery")?) };
    let (provider_id, version) = select_version(query, &device)?;
    // SAFETY: the API's exports, with its signatures.
    let host = unsafe {
        Host {
            create: std::mem::transmute::<*const c_void, Create>(find(c"ffxCreateContext")?),
            destroy: std::mem::transmute::<*const c_void, Destroy>(find(c"ffxDestroyContext")?),
            configure: std::mem::transmute::<*const c_void, Call>(find(c"ffxConfigure")?),
            query,
            dispatch: std::mem::transmute::<*const c_void, Call>(find(c"ffxDispatch")?),
            _library: library,
            device,
            provider_id,
        }
    };
    Ok((host, version))
}

fn is_fsr_4_1(name: &str) -> bool {
    name.strip_prefix("4.1.")
        .is_some_and(|patch| patch.starts_with(|c: char| c.is_ascii_digit()))
}

/// The SDK supplies the version id to put in the context creation chain.
fn select_version(query_fn: Call, device: &ID3D12Device) -> Result<(u64, String), String> {
    let mut count = 0u64;
    let mut query = GetVersions {
        header: Header {
            kind: GET_VERSIONS,
            next: null_mut(),
        },
        create_kind: CREATE_UPSCALE,
        device: device.as_raw(),
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    // SAFETY: a version query naming the host device.
    let code = unsafe { query_fn(null_mut(), &mut query.header) };
    if code != OK || count == 0 {
        return Err(format!(
            "it offers no upscaler for the host GPU (code {code})"
        ));
    }
    let mut names = vec![null::<c_char>(); count as usize];
    let mut ids = vec![0u64; names.len()];
    query.names = names.as_mut_ptr();
    query.ids = ids.as_mut_ptr();
    // SAFETY: as above, with room for `count` names.
    let code = unsafe { query_fn(null_mut(), &mut query.header) };
    if code != OK {
        return Err(format!(
            "upscaler version names could not be queried (code {code})"
        ));
    }
    let mut available = Vec::new();
    let mut fallback_3_1 = None;
    for (id, name) in ids.into_iter().zip(names).take(count as usize) {
        if !name.is_null() {
            // SAFETY: NUL-terminated name owned by the SDK.
            let name = unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned();
            if is_fsr_4_1(&name) {
                return Ok((id, name));
            }
            if name.starts_with("3.1.") {
                fallback_3_1 = Some((id, name.clone()));
            }
            available.push(name);
        }
    }
    if let Some(provider) = fallback_3_1 {
        return Ok(provider);
    }
    Err(format!(
        "no FSR 4.1 provider for this adapter (available: {})",
        available.join(", ")
    ))
}

/// Puts the host backend after the title's upscaler description, in place
/// of the console's backend that follows it (where the title puts it);
/// anywhere else the console's is left for the host DLL to ignore, ours
/// coming first.
fn link(upscale: &mut CreateUpscale, backend: &mut Backend) {
    let after = upscale.header.next;
    // SAFETY: the title's chain.
    backend.header.next = match unsafe { after.as_ref() } {
        Some(h) if h.kind == CONSOLE_BACKEND => h.next,
        _ => after,
    };
    backend.header.kind = HOST_BACKEND;
    upscale.header.next = &raw mut backend.header;
}

const FFX_STATE_UNORDERED_ACCESS: u32 = 0x2;
const FFX_STATE_COMPUTE_READ: u32 = 0x4;
pub(super) const HOST_UNORDERED_ACCESS: u32 = 0x8;
pub(super) const HOST_COMPUTE_READ: u32 = 0x40;

fn parse_sharpness(raw: Option<&str>) -> f32 {
    raw.and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or(0.0, |v| v.clamp(0.0, 1.0))
}

fn fsr_sharpness() -> f32 {
    static SHARPNESS: OnceLock<f32> = OnceLock::new();
    *SHARPNESS.get_or_init(|| {
        let s = parse_sharpness(std::env::var("VICTORY_FSR_SHARPNESS").ok().as_deref());
        if s > 0.0 {
            tracing::info!(sharpness = s, "FidelityFX: RCAS sharpening enabled");
        }
        s
    })
}

/// A FidelityFX resource state as the host resource state it means (as the
/// PC backend reads it); `None` for generic read and indirect arguments,
/// which a host texture cannot be in.
pub(super) fn host_state(state: u32) -> Option<u32> {
    Some(match state {
        0x1 | 0x80 => 0,  // common, present
        0x2 => 0x8,       // unordered access
        0x4 => 0x40,      // compute read
        0x8 => 0x80,      // pixel read
        0xc => 0xc0,      // both
        0x10 => 0x800,    // copy source
        0x20 => 0x400,    // copy destination
        0x100 => 0x4,     // render target
        0x200 => 0x10,    // depth write
        _ => return None, // generic read, indirect arguments
    })
}

extern "C" fn ffxCreateContext(
    context: *mut *mut c_void,
    desc: *mut Header,
    memory: *const c_void,
) -> u32 {
    let host = match PROVIDER.get() {
        Some(Provider::Amd(host)) => host,
        Some(Provider::Xess(host)) => return super::xess::create_context(host, context, desc),
        None => return NO_PROVIDER,
    };
    if context.is_null() || desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a chain of descriptions.
    let kind = unsafe { (*desc).kind };
    if kind != CREATE_UPSCALE {
        once!(
            warn,
            kind = format_args!("{kind:#x}"),
            "FidelityFX: only the upscaler runs on the host; another effect was refused"
        );
        return NO_PROVIDER;
    }
    // SAFETY: an upscaler description, by its type.
    let mut upscale = Box::new(unsafe { desc.cast::<CreateUpscale>().read() });
    let mut backend = Box::new(Backend {
        header: Header {
            kind: HOST_BACKEND,
            next: null_mut(),
        },
        device: host.device.as_raw(),
    });
    link(&mut upscale, &mut backend);
    let mut requested = Box::new(OverrideVersion {
        header: Header {
            kind: OVERRIDE_VERSION,
            next: backend.header.next,
        },
        id: host.provider_id,
    });
    backend.header.next = &raw mut requested.header;
    // SAFETY: a PC chain; the title's later descriptions live for the call.
    let code = unsafe { (host.create)(context, &mut upscale.header, memory) };
    if code != OK {
        tracing::error!(code, render = ?upscale.max_render, output = ?upscale.max_output, flags = format_args!("{:#x}", upscale.flags), "FidelityFX: the host refused the title's upscaler");
        return code;
    }
    let mut version = ProviderVersion {
        header: Header {
            kind: GET_PROVIDER_VERSION,
            next: null_mut(),
        },
        id: 0,
        name: null(),
    };
    // SAFETY: a provider query on the context just made.
    let query_code = unsafe { (host.query)(context, &mut version.header) };
    // SAFETY: a NUL-terminated name the DLL keeps, if any.
    let name = (!version.name.is_null())
        .then(|| unsafe { CStr::from_ptr(version.name) }.to_string_lossy());
    if query_code != OK
        || version.id != host.provider_id
        || !name
            .as_deref()
            .is_some_and(|n| is_fsr_4_1(n) || n.starts_with("3.1."))
    {
        tracing::warn!(
            query_code,
            provider = name.as_deref().unwrap_or("?"),
            "FidelityFX created a different provider than the requested 4.1"
        );
        // SAFETY: the PC provider just created the context with this allocator.
        unsafe { (host.destroy)(context, memory) };
        return NO_PROVIDER;
    }
    // SAFETY: a successful SDK creation wrote an opaque context into this slot.
    tracing::info!(
        provider = name.as_deref().unwrap_or("?"),
        id = format_args!("{:#x}", version.id),
        render = ?upscale.max_render,
        output = ?upscale.max_output,
        flags = format_args!("{:#x}", upscale.flags),
        "FidelityFX: upscaler context on the host"
    );
    CONTEXTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        unsafe { *context } as usize,
        Arc::new(Context {
            live: Mutex::new(true),
            first_dispatch: std::sync::Once::new(),
            creation: CreateChain {
                description: upscale,
                _backend: backend,
                _version: requested,
            },
        }),
    );
    OK
}

extern "C" fn ffxDestroyContext(context: *mut *mut c_void, memory: *const c_void) -> u32 {
    let host = match PROVIDER.get() {
        Some(Provider::Amd(host)) => host,
        Some(Provider::Xess(host)) => return super::xess::destroy_context(host, context),
        None => return NO_PROVIDER,
    };
    if context.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes its context. Capture its value before destroy clears it.
    let handle = unsafe { *context } as usize;
    let ctx = CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let Some(ctx) = ctx else { return PARAMETER };
    let mut live = ctx.live.lock().unwrap_or_else(|e| e.into_inner());
    if !*live {
        return PARAMETER;
    }
    // The guest releases a context after submitting its frames. The host
    // may still be executing their lists, even after guest Execute returns.
    victory_gpu::external::finish_submitted();
    let code = unsafe { (host.destroy)(context, memory) };
    if code == OK {
        *live = false;
        let mut contexts = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
        // A concurrent Create may already have reused the released SDK address.
        if contexts
            .get(&handle)
            .is_some_and(|current| Arc::ptr_eq(current, &ctx))
        {
            contexts.remove(&handle);
        }
    }
    code
}

/// Settings (key-value pairs, debug messages) name nothing console-specific.
extern "C" fn ffxConfigure(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    match PROVIDER.get() {
        // SAFETY: the title passes its context and descriptions.
        Some(Provider::Amd(h)) => unsafe { (h.configure)(context, desc) },
        Some(Provider::Xess(_)) => super::xess::configure(desc),
        None => NO_PROVIDER,
    }
}

extern "C" fn ffxQuery(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    let host = match PROVIDER.get() {
        Some(Provider::Amd(host)) => host,
        Some(Provider::Xess(host)) => return super::xess::query(host, context, desc),
        None => return NO_PROVIDER,
    };
    if desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a description.
    let kind = unsafe { (*desc).kind };
    // Substitute the native device; the SDK returns values through the
    // title's original output pointers in both request structures.
    if kind == GET_VERSIONS {
        let mut query = unsafe { *desc.cast::<GetVersions>() };
        query.device = host.device.as_raw();
        return unsafe { (host.query)(context, &mut query.header) };
    }
    if kind == MEMORY_USAGE_WITH_DEVICE {
        let mut query = unsafe { *desc.cast::<MemoryUsageWithDevice>() };
        query.device = host.device.as_raw();
        return unsafe { (host.query)(context, &mut query.header) };
    }
    // SAFETY: as above.
    let code = unsafe { (host.query)(context, desc) };
    if kind == GET_RENDER_RESOLUTION && code != OK {
        tracing::warn!(
            code,
            "FidelityFX provider refused the render-resolution query"
        );
    }
    code
}

extern "C" fn ffxDispatch(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    let host = match PROVIDER.get() {
        Some(Provider::Amd(host)) => host,
        Some(Provider::Xess(host)) => return super::xess::dispatch(host, context, desc),
        None => return NO_PROVIDER,
    };
    if desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a description.
    let kind = unsafe { (*desc).kind };
    if kind != DISPATCH_UPSCALE {
        once!(
            warn,
            kind = format_args!("{kind:#x}"),
            "FidelityFX: only upscaling runs on the host; a dispatch was refused"
        );
        return UNKNOWN_TYPE;
    }
    // SAFETY: an upscaling, by its type.
    let mut dispatch = unsafe { desc.cast::<DispatchUpscale>().read() };
    if context.is_null() {
        once!(warn, "FidelityFX dispatch arrived without a context");
        return PARAMETER;
    }
    if let Some(index) = [0, 1, 2, 6]
        .into_iter()
        .find(|&i| dispatch.resources[i].resource.is_null())
    {
        once!(
            warn,
            index,
            "FidelityFX dispatch is missing a required texture"
        );
        return PARAMETER;
    }
    // SAFETY: the title passes the same opaque context slot as for creation.
    let handle = unsafe { *context } as usize;
    let ctx = CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned();
    let Some(ctx) = ctx else {
        once!(
            warn,
            "FidelityFX dispatch referenced an unregistered context"
        );
        return PARAMETER;
    };
    let live = ctx.live.lock().unwrap_or_else(|e| e.into_inner());
    if !*live {
        return PARAMETER;
    }
    let create = &ctx.creation.description;
    let Some(output_size) = dispatch_output(
        dispatch.render_size,
        dispatch.upscale_size,
        create.max_render,
        create.max_output,
    ) else {
        once!(warn, render = ?dispatch.render_size, output = ?dispatch.upscale_size,
            max_render = ?create.max_render, max_output = ?create.max_output,
            "FidelityFX rejected dispatch dimensions outside the context's allocations");
        return PARAMETER;
    };
    let list = dispatch.list.cast::<Object>().cast_const();
    victory_gpu::external::record(list, |list| {
        record_dispatch(list, host, context, &ctx, &mut dispatch, output_size)
    })
    .unwrap_or_else(|| {
        once!(
            warn,
            "FidelityFX could not record to the title command list"
        );
        PARAMETER
    })
}

fn record_dispatch(
    list: &victory_gpu::external::Recording<'_>,
    host: &Host,
    context: *mut *mut c_void,
    ctx: &Context,
    dispatch: &mut DispatchUpscale,
    output_size: [u32; 2],
) -> u32 {
    let output = dispatch.resources[6].resource.cast::<Object>();
    let title = *dispatch;
    // Alive for the call (the list holds them too).
    let mut textures = Vec::new();
    let mut backing_extents = [None; 7];
    // Inputs/output transitioned to COMPUTE_READ / UNORDERED_ACCESS around the
    // dispatch (for example reactive & transparency masks the title leaves in
    // UNORDERED_ACCESS after its mask pass) and restored right afterward.
    let mut restore: Vec<(*const Object, u32)> = Vec::new();
    for (index, r) in dispatch.resources.iter_mut().enumerate() {
        if r.resource.is_null() {
            continue;
        }
        let title_res = r.resource.cast::<Object>();
        if index < 6 && list.prepare_input(title_res).is_none() {
            once!(
                warn,
                index,
                "FidelityFX input could not be prepared on the title command list"
            );
            for (res, orig) in restore {
                let _ = list.texture(res, orig);
            }
            return PARAMETER;
        }
        let wanted = host_state(r.state);
        let (need_ffx, need_host) = if index == 6 {
            (FFX_STATE_UNORDERED_ACCESS, HOST_UNORDERED_ACCESS)
        } else {
            (FFX_STATE_COMPUTE_READ, HOST_COMPUTE_READ)
        };
        let texture = if let Some(orig_host) = wanted {
            if r.state & need_ffx == 0
                && let Some((tex, st)) = list
                    .texture(title_res, need_host)
                    .filter(|&(_, st)| st == need_host)
            {
                r.state = need_ffx;
                restore.push((title_res, orig_host));
                Some((tex, st))
            } else {
                list.texture(title_res, orig_host)
                    .filter(|&(_, state)| state == orig_host)
            }
        } else {
            None
        };
        let Some((texture, _)) = texture else {
            once!(
                warn,
                index,
                state = r.state,
                "FidelityFX: a resource has no host texture in its state; the upscaling did not run"
            );
            for (res, orig) in restore {
                let _ = list.texture(res, orig);
            }
            return PARAMETER;
        };
        let desc = unsafe { texture.GetDesc() };
        backing_extents[index] = Some((desc.Width, desc.Height));
        let needed = minimum_extent(
            index,
            ctx.creation.description.flags,
            dispatch.render_size,
            output_size,
        );
        if desc.Width < u64::from(needed[0]) || desc.Height < needed[1] {
            once!(
                warn,
                index,
                ?needed,
                width = desc.Width,
                height = desc.Height,
                "FidelityFX resource cannot cover the active dispatch rectangle"
            );
            for (res, orig) in restore {
                let _ = list.texture(res, orig);
            }
            return PARAMETER;
        }
        r.resource = texture.as_raw();
        textures.push(texture);
    }
    once!(info, formats = ?textures.iter().map(|t| {
        // SAFETY: a live texture.
        unsafe { t.GetDesc() }.Format.0
    }).collect::<Vec<_>>(), "FidelityFX: first upscaling, host formats of its textures");
    let sharpness = fsr_sharpness();
    if sharpness > 0.0 {
        dispatch.settings[0] = 1;
        dispatch.settings[1] = sharpness.to_bits();
    }
    let has_exposure = !dispatch.resources[3].resource.is_null();
    let title_pre_exposure = f32::from_bits(dispatch.settings[3]);
    let pre_exposure = effective_pre_exposure(title_pre_exposure, has_exposure);
    dispatch.settings[3] = pre_exposure.to_bits();
    dispatch.list = list.commands().as_raw();
    // SAFETY: the PC dispatch on host objects. The context is live and locked.
    let code = unsafe { (host.dispatch)(context, &raw mut dispatch.header) };
    for (res, orig) in restore {
        let _ = list.texture(res, orig);
    }
    if code == OK {
        victory_gpu::external::output_written(output);
        list.frame_generation_inputs(
            title.resources[1].resource.cast::<Object>(),
            title.resources[2].resource.cast::<Object>(),
            frame_inputs(&title, ctx.creation.description.flags),
        );
        ctx.first_dispatch.call_once(|| {
            tracing::info!(render = ?dispatch.render_size, output = ?output_size, ?backing_extents,
                jitter = ?dispatch.jitter, motion_vector_scale = ?dispatch.motion_scale,
                exposure = has_exposure, title_pre_exposure, pre_exposure,
                "FidelityFX 4 recorded the title's temporal dispatch");
        });
    } else {
        once!(
            warn,
            code,
            "FidelityFX 4 provider rejected the title dispatch"
        );
    }
    code
}

/// `2^10`: the title's exposure writer subtracts 10.0 EV before `v_exp_f32`,
/// so `colour_p50 * exposure.r` stays near `2^-10` (`PengVIn #1378`).
const TITLE_EXPOSURE_EV_OFFSET: f32 = 1024.0;

/// FidelityFX's `ComputeAutoExposureFromLavg` aims `(colour / pre_exposure) * exposure` at `1 / 9.6`.
const FFX_EXPOSED_COLOUR_DIVISOR: f32 = 9.6;

/// Scale on `pre_exposure` for the title's 1x1 exposure texture: restores the
/// exposed colour to FSR's range while its final multiply keeps output brightness.
const TITLE_EXPOSURE_PRE_SCALE: f32 = FFX_EXPOSED_COLOUR_DIVISOR / TITLE_EXPOSURE_EV_OFFSET;

fn effective_pre_exposure(title_pre_exposure: f32, has_exposure_texture: bool) -> f32 {
    if !has_exposure_texture {
        return title_pre_exposure;
    }
    let base = if title_pre_exposure.is_finite() && title_pre_exposure > 0.0 {
        title_pre_exposure
    } else {
        1.0
    };
    base * TITLE_EXPOSURE_PRE_SCALE
}

pub(super) fn frame_inputs(
    d: &DispatchUpscale,
    flags: u32,
) -> victory_gpu::external::FrameInputs {
    let f = |i: usize| f32::from_bits(d.settings[i]);
    victory_gpu::external::FrameInputs {
        render: d.render_size,
        jitter: d.jitter,
        motion_scale: d.motion_scale,
        frame_time_ms: f(2),
        reset: d.settings[4] & 0xff != 0,
        camera: [f(5), f(6), f(7), f(8)],
        flags,
        depth_desc: d.resources[1].description,
        motion_desc: d.resources[2].description,
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "fidelityfx",
        dlls: &["amd_fidelityfx_loader_xbox.dll"],
        exports: vec![
            hle_export!(ffxConfigure),
            hle_export!(ffxCreateContext),
            hle_export!(ffxDestroyContext),
            hle_export!(ffxDispatch),
            hle_export!(ffxQuery),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_logical_rectangles_against_the_current_context() {
        for display in [[1920, 1080], [2560, 1440], [3840, 2160]] {
            for divisor in [1.0_f32, 1.5, 1.7, 2.0, 3.0] {
                let render = display.map(|v| (v as f32 / divisor) as u32);
                assert_eq!(
                    dispatch_output(render, display, render, display),
                    Some(display)
                );
                assert_eq!(
                    dispatch_output(render, [0, 0], render, display),
                    Some(display)
                );
                assert_eq!(minimum_extent(2, 0x29, render, display), render);
                assert_eq!(minimum_extent(2, 0x2b, render, display), display);
                assert_eq!(minimum_extent(6, 0x29, render, display), display);
                assert_eq!(minimum_extent(3, 0x29, render, display), [1, 1]);
            }
        }
        assert_eq!(
            dispatch_output([0, 720], [0, 0], [1280, 720], [2560, 1440]),
            None
        );
        assert_eq!(
            dispatch_output([1281, 720], [0, 0], [1280, 720], [2560, 1440]),
            None
        );
        assert_eq!(
            dispatch_output([1280, 720], [0, 1440], [1280, 720], [2560, 1440]),
            None
        );
        assert_eq!(
            dispatch_output([1280, 720], [3000, 1440], [1280, 720], [2560, 1440]),
            None
        );
        assert_eq!(
            dispatch_output([1280, 720], [960, 540], [1280, 720], [2560, 1440]),
            None
        );
    }

    fn header(kind: u64, next: *mut Header) -> Header {
        Header { kind, next }
    }

    /// The title's chain: upscaler, console backend, version.
    #[test]
    fn the_console_backend_becomes_the_hosts() {
        let mut version = header(0x1_000b, null_mut());
        let mut console = Backend {
            header: header(CONSOLE_BACKEND, &raw mut version),
            device: 0x1234 as *mut c_void,
        };
        let mut upscale = CreateUpscale {
            header: header(CREATE_UPSCALE, &raw mut console.header),
            flags: 0x29,
            max_render: [1280, 720],
            max_output: [1920, 1080],
            message: 0,
        };
        let mut backend = Backend {
            header: header(0, null_mut()),
            device: 0x5678 as *mut c_void,
        };
        link(&mut upscale, &mut backend);
        assert_eq!(upscale.header.next, &raw mut backend.header);
        assert_eq!(backend.header.kind, HOST_BACKEND);
        assert_eq!(backend.header.next, &raw mut version);
        assert_eq!(backend.device, 0x5678 as *mut c_void);
        // Without a console backend right after it, ours goes in front.
        let mut upscale = CreateUpscale {
            header: header(CREATE_UPSCALE, &raw mut version),
            ..upscale
        };
        link(&mut upscale, &mut backend);
        assert_eq!(backend.header.next, &raw mut version);
    }

    /// Without the PC build the title's own DLL serves its imports.
    #[test]
    fn without_the_dll_the_titles_own_runs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).err().unwrap().contains(DLL));
        assert!(!serving());
        let symbol = victory_pe::ImportSymbol::Name {
            hint: 0,
            name: "ffxCreateContext".into(),
        };
        let resolver = crate::HleResolver::new(crate::HostPolicy::none());
        assert_eq!(
            resolver.classify("amd_fidelityfx_loader_xbox.dll", &symbol),
            None
        );
    }

    #[test]
    fn resource_states_read_as_the_pc_backend_reads_them() {
        assert_eq!(host_state(0xc), Some(0xc0));
        assert_eq!(host_state(0x2), Some(0x8));
        assert_eq!(host_state(0x200), Some(0x10));
        assert_eq!(host_state(0x14), None);
    }

    #[test]
    fn sharpness_parses_and_clamps() {
        assert_eq!(parse_sharpness(None), 0.0);
        assert_eq!(parse_sharpness(Some("")), 0.0);
        assert_eq!(parse_sharpness(Some("-0.5")), 0.0);
        assert_eq!(parse_sharpness(Some("NaN")), 0.0);
        assert_eq!(parse_sharpness(Some("0.4")), 0.4);
        assert_eq!(parse_sharpness(Some("2.5")), 1.0);
    }

    #[test]
    fn pre_exposure_scales_only_when_exposure_texture_is_bound() {
        // Without a bound exposure texture, the title's pre_exposure passes through unchanged.
        assert_eq!(effective_pre_exposure(0.0, false), 0.0);
        assert_eq!(effective_pre_exposure(1.0, false), 1.0);
        assert_eq!(effective_pre_exposure(2.5, false), 2.5);

        // With a bound 1x1 exposure texture, non-positive/non-finite defaults to 1.0 * (9.6 / 1024.0),
        // and positive values scale proportionally.
        let expected_unit = 9.6_f32 / 1024.0_f32;
        assert_eq!(effective_pre_exposure(0.0, true), expected_unit);
        assert_eq!(effective_pre_exposure(-1.0, true), expected_unit);
        assert_eq!(effective_pre_exposure(f32::NAN, true), expected_unit);
        assert_eq!(effective_pre_exposure(f32::INFINITY, true), expected_unit);
        assert_eq!(effective_pre_exposure(1.0, true), expected_unit);
        assert_eq!(effective_pre_exposure(2.0, true), 2.0 * expected_unit);
    }
}
