//! Host work that a host library records into a title's command list in
//! place of a console one (the host's FidelityFX upscaler, say): the host
//! device, a title texture's host copy in the state the library is told,
//! and the host list itself.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{
    ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource,
};

use crate::object::This;

static UPSCALER_VERSION: OnceLock<String> = OnceLock::new();

/// The host D3D12 device, created on first use; `None` without a host GPU.
pub fn host_device() -> Option<ID3D12Device> {
    crate::host::host().map(|h| h.device.clone())
}

/// The active host list for one synchronous external recording call.
pub struct Recording<'a>(&'a crate::host::HostList);

impl Recording<'_> {
    /// Move a title texture to the state the provider will see. The list
    /// holds the backing resource through submission.
    pub fn texture(&self, resource: This, state: u32) -> Option<(ID3D12Resource, u32)> {
        let tracked = crate::resource::direct_alias_of(resource).unwrap_or(resource);
        let texture = crate::resource::host_resource(tracked)?.clone();
        crate::list::ensure_state(self.0, tracked, state);
        let state = crate::host::legal_state(&texture, state);
        Some((texture, state))
    }

    /// Prepare aliases, mip uploads and depth twins like a compute SRV.
    pub fn prepare_input(&self, resource: This) -> Option<()> {
        if let Some(source) = crate::resource::direct_alias_of(resource) {
            self.0.twin_use(source, false, false);
            return Some(());
        }
        let texture = crate::resource::host_resource(resource)?;
        let aliased = crate::resource::alias_of(resource)
            .is_some_and(|source| crate::texture::alias(self.0, resource, source));
        if !aliased && crate::texture::title_written(texture) {
            crate::texture::upload_from(self.0, resource, 0);
        }
        self.0.twin_use(resource, false, false);
        Some(())
    }

    /// Access flushes any pending host barriers before the provider runs.
    pub fn commands(&self) -> &ID3D12GraphicsCommandList {
        &self.0.list
    }

    /// The upscale just recorded feeds frame generation, when it is on.
    pub fn frame_generation_inputs(&self, depth: This, motion: This, frame: FrameInputs) {
        if !crate::framegen::enabled() {
            return;
        }
        let (Some(depth), Some(motion)) = (
            crate::resource::host_copy(depth),
            crate::resource::host_copy(motion),
        ) else {
            return;
        };
        crate::framegen::record(
            self.0,
            crate::framegen::Inputs {
                depth,
                motion,
                frame,
                camera: crate::framegen::read_camera(),
            },
        );
    }
}

/// The producer recorded its output on the host's command list.
pub fn output_written(resource: This) {
    crate::texture::host_written(resource);
}

/// Settle submitted title work before releasing a provider's private GPU resources.
pub fn finish_submitted() {
    crate::queue::before_sync();
    crate::host::settle_for_fence();
}

/// Runs `f` with the host list behind the title list `list` (open for
/// recording); `None` without one. What `f` binds (descriptor heaps, root
/// signatures, pipeline) is replaced before the list's next draw or
/// dispatch.
pub fn record<R>(list: This, f: impl FnOnce(&Recording<'_>) -> R) -> Option<R> {
    let list = crate::list::thin::for_external(list)?;
    let mut out = None;
    crate::list::with_state(list, |host, state| {
        #[cfg(feature = "diagnostics")]
        let _port = crate::host::rtstamps::port(|| &host.list, "port: external upscale");
        out = Some(f(&Recording(host)));
        state.external_compute();
    });
    out
}

/// An upscale's constants that frame generation needs besides its depth and
/// motion vectors, as the FidelityFX description has them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameInputs {
    pub render: [u32; 2],
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub frame_time_ms: f32,
    pub reset: bool,
    /// Near, far, vertical field of view, metres per view-space unit.
    pub camera: [f32; 4],
    /// The upscale context's creation flags.
    pub flags: u32,
    pub depth_desc: [u32; 8],
    pub motion_desc: [u32; 8],
}

/// The title's camera for the frame being drawn, read from its viewport
/// record on the thread recording the upscaler dispatch.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    /// Row-major camera-to-world matrix (rows: right, up, back, position).
    pub matrix: [[f32; 4]; 4],
    pub near: f32,
    pub far: f32,
    pub fov_degrees: f32,
    pub aspect: f32,
}

/// Installs the callback that reads the title's active camera for frame
/// generation.
pub fn set_camera_source(source: fn() -> Option<Camera>) {
    crate::framegen::set_camera_source(source);
}

/// Turns on AMD frame generation from `amd_fidelityfx_framegeneration_dx12.dll`
/// in `dir`: the DLL's path, or why not. Before the first present.
pub fn use_frame_generation(dir: &std::path::Path) -> Result<String, String> {
    crate::framegen::load(dir)
}

/// Records the active host upscaler version string (e.g. `"4.1.2"`, `"3.1.6"`, or `"XeSS 3.0.2"`).
pub fn set_upscaler_version(version: String) {
    let _ = UPSCALER_VERSION.set(version);
}

/// Returns the display and compact HUD labels for the active host upscaler.
pub(crate) fn upscaler_label() -> (&'static str, &'static str) {
    match UPSCALER_VERSION.get() {
        Some(v) if v.starts_with("XeSS") => ("XeSS", "XeSS"),
        Some(v) if v.starts_with("3.") => ("FSR 3", "FSR3"),
        _ => ("FSR 4", "FSR4"),
    }
}
