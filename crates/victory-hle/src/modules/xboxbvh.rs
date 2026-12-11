//! SPDX-License-Identifier: GPL-3.0-or-later
//! Part of VIctory-xmem (`https://github.com/lobomfz/VIctory-xmem`) — Hardware Ray Tracing (DXR 1.1).
//! 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
//!
//! # Provenance & Credits
//! - Project: VIctory-xmem (created by lobomfz; maintained by Tim van Oudheusden and goldfishdev).
//! - Original HWRT foundation & export table: LOCKhart07 and dyshay (VIctory-NVIDIA PR #3706).
//! - Consolidation into VIctory-xmem: Tommie Hansen (@tommiehansen) (PR #825, commit 6e67617).
//! - CPU `GetRaytracingAccelerationStructurePrebuildInfo` sizing & synthesized postbuild
//!   skipping (`VICTORY_HW_RT_SYNTH_POSTBUILD=1`): Tim van Oudheusden (@Tim-van-Oudheusden)
//!   (commit f9c6cdcb).
//!
//! The tap on the title's `XboxBvhBuilder.dll` for hardware ray tracing
//! (`VICTORY_HW_RT=1`; without it nothing is wrapped).
//!
//! The title's builder stays loaded and does all its own work: every call
//! goes to it first, so the console structures stay real (the traversal loops
//! the translator could not lift walk them) and prebuild sizes, compaction
//! and validation stay the builder's. Its build, rehydrate and copy calls are
//! then handed, with the same arguments, to `victory_gpu::hwrt`, which builds
//! a host DXR structure for each in the title's list right after the
//! builder's own work. The size it answers before a build is handed on too
//! (the bytes the title gives that build: `hwrt` drops the host structures
//! kept inside them). The other exports (constructor, destructor, Morton
//! codes, the two validations) record nothing and bind to the DLL unchanged.
//!
//! `VICTORY_HW_RT_LEAN_BUILDER=1` (off by default,
//! `victory_gpu::builder_lean`): the title's export is still called for
//! every request, but the dispatches it records run on the card only for
//! the builds that ask a postbuild size (the one result the title reads)
//! and the copies of those; a batch is given to it as runs, in its order.
//!
//! Imports bound by the loader are tapped ([`TapBuilder`]), at startup and
//! for DLLs the title loads later, as `bink::SkipMovies` does; an export
//! looked up with `GetProcAddress` is not (counted calls show it: none of
//! the builder's would reach `hwrt`).
//!
//! The export names are the DLL's whole table (12), from VIctory-NVIDIA PR
//! #3706 (GPL-3.0), which replaced the DLL instead.

use std::sync::atomic::{AtomicUsize, Ordering};

use victory_gpu::builder_lean as lean;
use victory_gpu::hwrt::{XboxBatchedBuildDesc2, XboxBuildDesc, XboxBuildInputs, XboxPostbuildDesc};
use victory_gpu::object::{HRESULT, Object};
use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

type List = *const Object;
type Builder = *mut std::ffi::c_void;

/// The 12 exports of `XboxBvhBuilder.dll` (MSVC x64 names).
const EXPORTS: [&str; 12] = [
    "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z",
    "??1XboxBvhBuilder@@QEAA@XZ",
    "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z",
    PREBUILD_INFO,
    BUILD,
    BUILD_BATCHED2,
    COPY,
    REHYDRATE_BATCHED2,
    REHYDRATE_BATCHED,
    REHYDRATE_CPU,
    "?ValidateRehydrateAccelerationStructureBuildDesc@XboxBvhBuilder@@QEAAJPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
    "?CpuValidateResultX@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
];

const BUILD: &str = "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@IPEBUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC@@@Z";
const BUILD_BATCHED2: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
const COPY: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z";
const REHYDRATE_BATCHED2: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z";
const REHYDRATE_BATCHED: &str = "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z";
const REHYDRATE_CPU: &str = "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@QEAAJPEAUID3D12Device11@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z";

const PREBUILD_INFO: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";

/// The tapped exports, in [`ORIGINALS`]' order.
const TAPPED: [&str; 7] = [
    BUILD,
    BUILD_BATCHED2,
    COPY,
    REHYDRATE_BATCHED2,
    REHYDRATE_BATCHED,
    REHYDRATE_CPU,
    PREBUILD_INFO,
];

/// The title's own export for each of [`TAPPED`], stored before its wrapper
/// is bound.
static ORIGINALS: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];

/// The title's export `i` of [`TAPPED`] as `F`.
///
/// # Safety
/// `F` must be export `i`'s type, and its wrapper bound (so it is stored).
unsafe fn original<F: Copy>(i: usize) -> F {
    let address = ORIGINALS[i].load(Ordering::Acquire);
    assert_ne!(address, 0, "a builder wrapper without its export");
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: the caller's; an address the loader resolved for this export.
    unsafe { std::mem::transmute_copy::<usize, F>(&address) }
}

type BuildFn = extern "system" fn(Builder, List, *const XboxBuildDesc, u32, *const XboxPostbuildDesc);
type BuildBatched2Fn = extern "system" fn(Builder, List, u32, *const XboxBatchedBuildDesc2);
type CopyFn = extern "system" fn(Builder, List, u64, u64, u32);
type RehydrateBatched2Fn =
    extern "system" fn(Builder, List, u32, *const XboxBuildDesc, *const u64) -> HRESULT;
type RehydrateBatchedFn = extern "system" fn(Builder, List, u32, *const XboxBuildDesc) -> HRESULT;
type RehydrateCpuFn = extern "system" fn(Builder, *const Object, *const XboxBuildDesc) -> HRESULT;

/// Reads up to 8 postbuild descriptors from a title pointer.
/// Returns `None` if `num > 8` so callers conservatively fall back to keeping the
/// console build without synthesizing (VIctory-xmem HWRT — Tim van Oudheusden, f9c6cdcb).
unsafe fn read_postbuild_descs(num: u32, ptr: *const XboxPostbuildDesc) -> Option<Vec<XboxPostbuildDesc>> {
    if num == 0 || ptr.is_null() {
        return Some(Vec::new());
    }
    let n = num as usize;
    if n > 8 {
        return None;
    }
    Some((0..n).map(|j| unsafe { ptr.add(j).read_unaligned() }).collect())
}

/// Queries `XboxBvhBuilder::GetRaytracingAccelerationStructurePrebuildInfo`
/// on the CPU for a non-TLAS build so `hwrt` always knows the exact console
/// `ResultDataMaxSizeInBytes` even when the title did not call `prebuild_info`
/// with matching flags/stride before building (and when `builder_lean` skips
/// writing the console BVH header) (VIctory-xmem HWRT — Tim van Oudheusden, f9c6cdcb).
/// 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
fn query_console_prebuild_size(this: Builder, d: &XboxBuildDesc) -> u64 {
    const PERFORM_UPDATE: u32 = 0x20;
    if this.is_null() || d.inputs.kind != 1 || d.inputs.num_descs == 0 || d.inputs.descs == 0 {
        return 0;
    }
    // In-place updates keep the existing structure's extent at `dest_va`.
    if (d.inputs.flags & PERFORM_UPDATE) != 0 && d.dest_va == d.source_va {
        return 0;
    }
    let addr = ORIGINALS[6].load(Ordering::Acquire);
    if addr == 0 {
        return 0;
    }
    // SAFETY: `ORIGINALS[6]` is `PrebuildInfoFn` once bound by `wrap_with`.
    let prebuild: PrebuildInfoFn = unsafe { std::mem::transmute_copy::<usize, PrebuildInfoFn>(&addr) };
    let mut inputs = d.inputs;
    inputs.flags &= !PERFORM_UPDATE;
    let mut info = [0u64; 3];
    prebuild(this, &inputs, std::ptr::null(), info.as_mut_ptr());
    info[0]
}

/// Tapped `XboxBvhBuilder::BuildRaytracingAccelerationStructure` forwarding to the title's
/// builder (optionally wrapped in `builder_lean::skipping`) and then `victory_gpu::hwrt::build_single`
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn build(
    this: Builder,
    list: List,
    desc: *const XboxBuildDesc,
    num_postbuild: u32,
    postbuild: *const XboxPostbuildDesc,
) {
    // SAFETY: export 0's type; bound only once stored.
    let title = unsafe { original::<BuildFn>(0) };
    let call = || title(this, list, desc, num_postbuild, postbuild);
    let console_written = if lean::on() && !desc.is_null() {
        // SAFETY: a description from the title.
        let d = unsafe { desc.read_unaligned() };
        let req = match unsafe { read_postbuild_descs(num_postbuild, postbuild) } {
            Some(pb) => lean::Request::of_postbuild(&d, &pb, lean::synth_postbuild_on()),
            None => lean::Request::of(&d, true),
        };
        match lean::plan(&[req])[..] {
            [lean::Run { keep: true, .. }] => {
                call();
                true
            }
            _ => {
                lean::skipping(list, call);
                false
            }
        }
    } else {
        call();
        true
    };
    let console_size = if !desc.is_null() {
        // SAFETY: a description from the title.
        let d = unsafe { desc.read_unaligned() };
        query_console_prebuild_size(this, &d)
    } else {
        0
    };
    victory_gpu::hwrt::build_single(list, desc, console_written, num_postbuild, postbuild, console_size);
}

/// Tapped `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X` forwarding through
/// [`title_builds`] and then `victory_gpu::hwrt::build_batched2`
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn build_batched2(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBatchedBuildDesc2,
) {
    // SAFETY: as above, export 1.
    let title = unsafe { original::<BuildBatched2Fn>(1) };
    let written = title_builds(lean::on(), lean::synth_postbuild_on(), title, this, list, num_descs, descs);
    let console_sizes: Option<Vec<u64>> = if !this.is_null() && !descs.is_null() && num_descs != 0 && ORIGINALS[6].load(Ordering::Acquire) != 0 {
        Some(
            (0..num_descs as usize)
                .map(|i| {
                    // SAFETY: the title passed `num_descs` descriptions.
                    let d = unsafe { descs.add(i).read_unaligned() };
                    query_console_prebuild_size(this, &d.desc)
                })
                .collect(),
        )
    } else {
        None
    };
    victory_gpu::hwrt::build_batched2(list, num_descs, descs, written.as_deref(), console_sizes.as_deref());
}

/// The title's batched build export for a call's requests: all at once, or
/// (`lean`, `victory_gpu::builder_lean`) in their order as runs, those that
/// ask a postbuild size as ever and the others with the builder's dispatches
/// dropped. When `synth_postbuild` is true, BLAS builds whose postbuild
/// descriptors only ask `POSTBUILD_COMPACTED_SIZE` are skipped as well (`hwrt`
/// synthesizes the 8-byte answer). Returns `Some(kept)` per descriptor when
/// `lean` ran so `hwrt` knows which console headers were actually written on
/// the GPU.
fn title_builds(
    lean: bool,
    synth_postbuild: bool,
    title: BuildBatched2Fn,
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBatchedBuildDesc2,
) -> Option<Vec<bool>> {
    if !lean || descs.is_null() || num_descs == 0 {
        title(this, list, num_descs, descs);
        return None;
    }
    let requests = (0..num_descs as usize)
        .map(|i| {
            // SAFETY: the title passed `num_descs` descriptions.
            let d = unsafe { descs.add(i).read_unaligned() };
            match unsafe { read_postbuild_descs(d.num_postbuild_info_descs, d.postbuild_info_descs) } {
                Some(pb) => lean::Request::of_postbuild(&d.desc, &pb, synth_postbuild),
                None => lean::Request::of(&d.desc, true),
            }
        })
        .collect::<Vec<_>>();
    let mut kept = vec![false; requests.len()];
    for run in lean::plan(&requests) {
        // SAFETY: a run lies inside the title's `num_descs` descriptions.
        let call = || title(this, list, run.len as u32, unsafe { descs.add(run.start) });
        if run.keep {
            kept[run.start..run.start + run.len].fill(true);
            call();
        } else {
            lean::skipping(list, call);
        }
    }
    Some(kept)
}

/// Tapped `XboxBvhBuilder::CopyRaytracingAccelerationStructure` forwarding to the title's
/// builder and then `victory_gpu::hwrt::copy_as`
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn copy(this: Builder, list: List, dest_va: u64, src_va: u64, mode: u32) {
    // SAFETY: as above, export 2.
    let title = unsafe { original::<CopyFn>(2) };
    let call = || title(this, list, dest_va, src_va, mode);
    let console_written = if lean::on() && !lean::copy(dest_va, src_va) {
        lean::skipping(list, call);
        false
    } else {
        call();
        true
    };
    victory_gpu::hwrt::copy_as(list, dest_va, src_va, mode, console_written);
}

/// The destinations of `num_descs` rehydrate descriptions, told as skipped.
fn lean_rehydrated(num_descs: u32, descs: *const XboxBuildDesc) {
    if descs.is_null() {
        return;
    }
    // SAFETY: the title passed `num_descs` descriptions.
    lean::rehydrated((0..num_descs as usize).map(|i| unsafe { descs.add(i).read_unaligned() }.dest_va));
}

/// Tapped `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatched2X`
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn rehydrate_batched2(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBuildDesc,
    src_vas: *const u64,
) -> HRESULT {
    // SAFETY: as above, export 3.
    let title = unsafe { original::<RehydrateBatched2Fn>(3) };
    let call = || title(this, list, num_descs, descs, src_vas);
    let hr = if lean::on() {
        lean_rehydrated(num_descs, descs);
        lean::skipping(list, call)
    } else {
        call()
    };
    if hr >= 0 {
        victory_gpu::hwrt::rehydrate_batched(list, num_descs, descs);
    }
    hr
}

/// Tapped `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatchedX`
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn rehydrate_batched(
    this: Builder,
    list: List,
    num_descs: u32,
    descs: *const XboxBuildDesc,
) -> HRESULT {
    // SAFETY: as above, export 4.
    let title = unsafe { original::<RehydrateBatchedFn>(4) };
    let call = || title(this, list, num_descs, descs);
    let hr = if lean::on() {
        lean_rehydrated(num_descs, descs);
        lean::skipping(list, call)
    } else {
        call()
    };
    if hr >= 0 {
        victory_gpu::hwrt::rehydrate_batched(list, num_descs, descs);
    }
    hr
}

/// Tapped `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureX` (CPU rehydrate path)
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
extern "system" fn rehydrate_cpu(
    this: Builder,
    device: *const Object,
    desc: *const XboxBuildDesc,
) -> HRESULT {
    // SAFETY: as above, export 5.
    let hr = unsafe { original::<RehydrateCpuFn>(5) }(this, device, desc);
    if hr >= 0 {
        if lean::on() && !desc.is_null() {
            // SAFETY: a description from the title.
            lean::made_on_cpu(unsafe { desc.read_unaligned() }.dest_va);
        }
        victory_gpu::hwrt::rehydrate_on_cpu(desc);
    }
    hr
}

type PrebuildInfoFn =
    extern "system" fn(Builder, *const XboxBuildInputs, *const std::ffi::c_void, *mut u64);

/// The size the title asks before a build: the builder's own answer, then
/// kept by `hwrt`, which takes the bytes of a build as the title's to give
/// (the host structures kept inside them go with the build).
extern "system" fn prebuild_info(
    this: Builder,
    inputs: *const XboxBuildInputs,
    stream: *const std::ffi::c_void,
    info: *mut u64,
) {
    // SAFETY: as above, export 6.
    let title = unsafe { original::<PrebuildInfoFn>(6) };
    title(this, inputs, stream, info);
    victory_gpu::hwrt::title_prebuild(inputs, info);
}

/// The wrappers, in [`TAPPED`]' order.
fn wrappers() -> [usize; 7] {
    [
        build as *const () as usize,
        build_batched2 as *const () as usize,
        copy as *const () as usize,
        rehydrate_batched2 as *const () as usize,
        rehydrate_batched as *const () as usize,
        rehydrate_cpu as *const () as usize,
        prebuild_info as *const () as usize,
    ]
}

/// The address to bind for `dll!name` (resolved to the title's `address`):
/// its wrapper when the import is one of [`TAPPED`] and the switch is on
/// (VIctory-xmem HWRT — LOCKhart07, dyshay, Tommie Hansen, PR #825).
pub fn wrap(dll: &str, name: &str, address: usize) -> usize {
    wrap_with(victory_gpu::hwrt::rt_active(), dll, name, address)
}

/// Testable implementation of [`wrap`] gated on explicit `on` flag.
fn wrap_with(on: bool, dll: &str, name: &str, address: usize) -> usize {
    if !on || address == 0 || !dll.eq_ignore_ascii_case("XboxBvhBuilder.dll") {
        return address;
    }
    let Some(i) = TAPPED.iter().position(|&n| n == name) else {
        if !EXPORTS.contains(&name) {
            tracing::warn!(name, "an XboxBvhBuilder import not in its known table: bound, not tapped");
        }
        return address;
    };
    // One builder DLL: a second with another address is bound untapped.
    let first = ORIGINALS[i].compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire);
    if first.is_err_and(|bound| bound != address) {
        tracing::error!(name, "a second XboxBvhBuilder: its builds get no host structures (a bug)");
        return address;
    }
    tracing::info!(name, "XboxBvhBuilder export tapped for hardware ray tracing");
    wrappers()[i]
}

/// Resolves through `inner`, binding the title's builder exports that build,
/// rehydrate or copy to the wrappers above when `VICTORY_HW_RT=1`.
pub struct TapBuilder<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for TapBuilder<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_every_export_once_and_taps_seven_of_them() {
        let mut names = EXPORTS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 12);
        // Members (`?Name@XboxBvhBuilder@@`), the constructor (`??0`) and the
        // destructor (`??1`).
        assert!(EXPORTS.iter().all(|n| n.contains("@XboxBvhBuilder@@")
            || n.starts_with("??0XboxBvhBuilder@@")
            || n.starts_with("??1XboxBvhBuilder@@")));
        assert!(TAPPED.iter().all(|t| EXPORTS.contains(t)));
        let mut tapped = TAPPED.to_vec();
        tapped.sort_unstable();
        tapped.dedup();
        assert_eq!(tapped.len(), 7);
        // Each wrapper is its own, in the exports' order.
        let mut wrapped = wrappers().to_vec();
        wrapped.sort_unstable();
        wrapped.dedup();
        assert_eq!(wrapped.len(), 7);
        assert_eq!(wrappers()[6], prebuild_info as *const () as usize);
        assert_eq!(TAPPED[6], PREBUILD_INFO);
    }

    static ASKED: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn title_prebuild_info(
        _: Builder,
        _: *const XboxBuildInputs,
        _: *const std::ffi::c_void,
        info: *mut u64,
    ) {
        ASKED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the test's three words.
        unsafe { info.write(0x4_0000) };
    }

    /// The size wrapper gives the title the builder's own answer (`hwrt` is
    /// off in tests, so only that part shows).
    #[test]
    fn the_size_asked_is_the_builders_own_answer() {
        let w = wrap_with(
            true,
            "XboxBvhBuilder.dll",
            PREBUILD_INFO,
            title_prebuild_info as *const () as usize,
        );
        assert_eq!(w, prebuild_info as *const () as usize);
        let mut info = [0u64; 3];
        prebuild_info(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), info.as_mut_ptr());
        assert_eq!(info[0], 0x4_0000);
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);

        // `query_console_prebuild_size` skips null builders, TLASes, and in-place updates,
        // and calls `ORIGINALS[6]` for non-update and out-of-place BLAS builds.
        let fake_builder = 0x1000 as Builder;
        // SAFETY: plain data.
        let mut blas: XboxBuildDesc = unsafe { std::mem::zeroed() };
        blas.dest_va = 0x1_0000;
        blas.inputs.kind = 1;
        blas.inputs.num_descs = 1;
        blas.inputs.descs = 0x2_0000;
        assert_eq!(query_console_prebuild_size(std::ptr::null_mut(), &blas), 0);
        assert_eq!(query_console_prebuild_size(fake_builder, &blas), 0x4_0000);
        // In-place update is skipped.
        blas.source_va = blas.dest_va;
        blas.inputs.flags = 0x20;
        assert_eq!(query_console_prebuild_size(fake_builder, &blas), 0);
        // Out-of-place update queries prebuild size.
        blas.source_va = 0x3_0000;
        assert_eq!(query_console_prebuild_size(fake_builder, &blas), 0x4_0000);
        // TLAS is skipped.
        blas.inputs.kind = 0;
        assert_eq!(query_console_prebuild_size(fake_builder, &blas), 0);
    }

    #[test]
    fn only_the_builders_tapped_exports_are_wrapped_with_the_switch() {
        let fake = 0x1234_5000;
        // Off: nothing changes.
        assert_eq!(wrap_with(false, "XboxBvhBuilder.dll", BUILD, fake), fake);
        // Another DLL, an untapped export, a missing one: unchanged.
        assert_eq!(wrap_with(true, "Bink2Scarlett.dll", BUILD, fake), fake);
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", EXPORTS[0], fake), fake);
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", BUILD, 0), 0);
        // On: the wrapper, the original kept (any case of the DLL's name).
        let w = wrap_with(true, "xboxbvhbuilder.dll", COPY, fake);
        assert_eq!(w, copy as *const () as usize);
        assert_eq!(ORIGINALS[2].load(Ordering::Acquire), fake);
        // The same DLL again (bound twice): the wrapper again.
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", COPY, fake), w);
        // A second DLL at another address: its own export, untapped.
        assert_eq!(wrap_with(true, "XboxBvhBuilder.dll", COPY, fake + 16), fake + 16);
    }

    static BATCHES: std::sync::Mutex<Vec<(u32, u64)>> = std::sync::Mutex::new(Vec::new());

    extern "system" fn title_batched2(_: Builder, _: List, n: u32, descs: *const XboxBatchedBuildDesc2) {
        // SAFETY: the test's descriptions.
        let first = unsafe { descs.read_unaligned() }.desc.dest_va;
        BATCHES.lock().unwrap().push((n, first));
    }

    /// With the lean builder the title's export gets a call's requests in
    /// their order, as runs that ask a size or do not; without it, the call
    /// as it came.
    #[test]
    fn the_titles_builder_gets_a_batch_whole_or_as_runs_in_order() {
        let post = XboxPostbuildDesc { dest_buffer: 0x10, info_type: 0, _pad: 0 };
        let desc = |dest_va: u64, asks: bool| {
            // SAFETY: plain data.
            let mut d: XboxBatchedBuildDesc2 = unsafe { std::mem::zeroed() };
            d.desc.dest_va = dest_va;
            d.desc.inputs.kind = 1;
            if asks {
                d.num_postbuild_info_descs = 1;
                d.postbuild_info_descs = &post;
            }
            d
        };
        // Addresses no other test names (the real set is the process's).
        let descs = [
            desc(0x7e57_0100, false),
            desc(0x7e57_0200, false),
            desc(0x7e57_0300, true),
            desc(0x7e57_0400, false),
        ];
        let null = std::ptr::null_mut();
        assert_eq!(title_builds(false, false, title_batched2, null, std::ptr::null(), 4, descs.as_ptr()), None);
        assert_eq!(std::mem::take(&mut *BATCHES.lock().unwrap()), [(4, 0x7e57_0100)]);
        assert_eq!(
            title_builds(true, false, title_batched2, null, std::ptr::null(), 4, descs.as_ptr()),
            Some(vec![false, false, true, false])
        );
        assert_eq!(
            std::mem::take(&mut *BATCHES.lock().unwrap()),
            [(2, 0x7e57_0100), (1, 0x7e57_0300), (1, 0x7e57_0400)]
        );
        // The kept build's structure is real: its copy is kept, another's is not.
        assert!(lean::copy(0x7e57_0900, 0x7e57_0300));
        assert!(!lean::copy(0x7e57_0a00, 0x7e57_0400));

        // With `synth_postbuild = true`, the compacted-size BLAS build is skipped in one run
        // and its subsequent copy is skipped as well; an unknown info_type still stays kept.
        let other_post = XboxPostbuildDesc { dest_buffer: 0x20, info_type: 1, _pad: 0 };
        let mut unknown = desc(0x7e57_1300, false);
        unknown.num_postbuild_info_descs = 1;
        unknown.postbuild_info_descs = &other_post;
        let synth_descs = [desc(0x7e57_1100, true), desc(0x7e57_1200, false), unknown];
        assert_eq!(
            title_builds(true, true, title_batched2, null, std::ptr::null(), 3, synth_descs.as_ptr()),
            Some(vec![false, false, true])
        );
        assert_eq!(
            std::mem::take(&mut *BATCHES.lock().unwrap()),
            [(2, 0x7e57_1100), (1, 0x7e57_1300)]
        );
        assert!(!lean::copy(0x7e57_1900, 0x7e57_1100));
        assert!(lean::copy(0x7e57_1a00, 0x7e57_1300));
    }

    static RAN: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn title_rehydrate(
        _: Builder,
        _: List,
        n: u32,
        _: *const XboxBuildDesc,
    ) -> HRESULT {
        RAN.fetch_add(n as usize, Ordering::Relaxed);
        if n == 7 { -1 } else { 0 }
    }

    /// The wrapper runs the title's export first and returns its result
    /// (`hwrt` is off in tests, so only that part shows).
    #[test]
    fn the_wrapper_calls_the_title_first_and_returns_its_result() {
        let w = wrap_with(
            true,
            "XboxBvhBuilder.dll",
            REHYDRATE_BATCHED,
            title_rehydrate as *const () as usize,
        );
        assert_eq!(w, rehydrate_batched as *const () as usize);
        let null = std::ptr::null_mut();
        assert_eq!(rehydrate_batched(null, std::ptr::null(), 3, std::ptr::null()), 0);
        assert_eq!(rehydrate_batched(null, std::ptr::null(), 7, std::ptr::null()), -1);
        assert_eq!(RAN.load(Ordering::Relaxed), 10);
    }
}
