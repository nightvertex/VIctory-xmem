//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

#[cfg(windows)]
mod ambient;
#[cfg(windows)]
mod bench;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
pub mod builder_lean;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
pub mod console;
pub(crate) mod vrs;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(windows)]
pub mod cores;
pub(crate) mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
pub(crate) mod dxgi;
#[cfg(windows)]
pub mod external;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
pub(crate) mod fence;
pub mod frame;
#[cfg(windows)]
mod framegen;
#[cfg(all(windows, feature = "diagnostics"))]
mod gpuvm;
#[cfg(windows)]
mod host;
/// Hardware ray tracing (`VICTORY_HW_RT=1`): host DXR 1.1 structures for the
/// title's, from its `XboxBvhBuilder` calls (`victory-hle`'s `xboxbvh` tap).
#[cfg(windows)]
pub mod hwrt;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod jobs;
#[cfg(windows)]
mod lightprobe;
pub(crate) mod list;
#[cfg(windows)]
mod material_demand;
#[cfg(windows)]
mod memory;
pub mod object;
#[cfg(windows)]
mod pillarbox;
#[cfg(windows)]
pub mod pipeline;
#[cfg(windows)]
mod card_pool;
#[cfg(windows)]
mod pool;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
#[cfg(windows)]
mod port_cbv;
#[cfg(windows)]
pub mod port_descriptors;
#[cfg(windows)]
mod port_heap;
#[cfg(windows)]
mod port_journal;
#[cfg(windows)]
#[cfg(windows)]
mod primitive;
pub(crate) mod query;
pub(crate) mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
pub mod resource;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod shadow;
pub(crate) mod signature;
mod switch;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texback;
#[cfg(windows)]
mod texlate;
#[cfg(windows)]
#[cfg(windows)]
mod texture;
#[cfg(windows)]
pub mod timeline;
#[cfg(windows)]
#[cfg(windows)]
mod upload;
mod waits;
#[cfg(windows)]
mod watch;

mod clock;
#[cfg(feature = "diagnostics")]
mod probe;
#[cfg(windows)]
mod records;
#[cfg(windows)]
pub mod um;

#[cfg(windows)]
pub use host::{WindowMessageHandler, on_failure, on_presenter_message};
/// `victory node-probe` (see `host::node_test`).
#[cfg(windows)]
pub use host::node_test::standalone as node_probe;

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}

pub(crate) fn two(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
#[cfg(windows)]
pub use inplace::{
    page_shown_at, title_memory_freeing, title_memory_section, title_memory_section_gone,
    title_memory_view,
};
#[cfg(windows)]
pub use watch::{
    Coming, Queued, Remapping, kernel_writing, reading as kernel_will_read, stream_completed,
    title_memory_allocated, title_memory_coming, title_memory_freed, title_memory_mapped_batch,
    title_memory_queued, title_memory_queued_physical, title_memory_remapped,
    title_memory_remapping, title_memory_unmapping, title_memory_unmapping_batch,
    title_memory_views_ready, writing as kernel_will_write,
};
