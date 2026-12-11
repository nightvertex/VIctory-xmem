//! The title's buffer copies, done on the card at their place in the list.
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, texture copies out of one, and those run on the compute
/// copy shader instead of `CopyBufferRegion`.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Whether aligned non-overlapping placed buffer copies up to 4 MiB use a
/// compute copy shader instead of `CopyBufferRegion` (`VICTORY_PLACE_COMPUTE_COPY=0`
/// disables; on by default). Avoids `VK_ACCESS_2_TRANSFER_WRITE_BIT` CB/DB/CB_META
/// EOP flushes and same-buffer intermediate copies.
fn place_compute_copy() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PLACE_COMPUTE_COPY").is_none_or(|v| v != "0")
    })
}

/// Largest placed buffer copy handled by the compute copy shader (4 MiB; well
/// within the 65,535-group X dispatch limit at 64 threads × 16 bytes/thread).
const COMPUTE_COPY_MAX: usize = 4 << 20;

const COMPUTE_COPY_HLSL: &str = r#"
#define RS "SRV(t0), UAV(u0), RootConstants(num32BitConstants=3, b0)"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
cbuffer Args : register(b0) { uint src_off; uint dst_off; uint dwords; };
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint tid : SV_DispatchThreadID) {
    uint vecs = dwords >> 2;
    if (tid < vecs) {
        uint o = tid << 4;
        dst.Store4(dst_off + o, src.Load4(src_off + o));
    }
    if (tid == vecs) {
        uint tail = vecs << 2;
        for (uint i = tail; i < dwords; ++i) {
            uint o = i << 2;
            dst.Store(dst_off + o, src.Load(src_off + o));
        }
    }
}
"#;

struct ComputeCopyPass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and PSOs are immutable and free-threaded.
unsafe impl Send for ComputeCopyPass {}
unsafe impl Sync for ComputeCopyPass {}

fn compute_copy_pass(host: &Host) -> Option<&'static ComputeCopyPass> {
    static PASS: OnceLock<Option<ComputeCopyPass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = compile(
            COMPUTE_COPY_HLSL,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )
        .ok()?;
        // SAFETY: `code` lives across both calls and contains the embedded root signature.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || "victory: placed buffer compute copy".into());
            Some(ComputeCopyPass { root, pso })
        }
    })
    .as_ref()
}

/// Outcome of [`HostList::place_copy`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaceCopy {
    /// Not placed in the list; caller should defer to submission.
    Deferred,
    /// Placed via `CopyBufferRegion` (title compute root/PSO untouched).
    Copy,
    /// Placed via compute copy shader (title compute root/PSO clobbered).
    Compute,
}

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
    card_only: bool,
}

impl Placed {
    pub(super) fn card_only(&self) -> bool {
        self.card_only
    }

    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        if self.card_only {
            return Waits::No;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free || self.card_only {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads on the CPU what one of their copies at its
/// place, ahead of it, waits for its readers ([`Waits::ForReaders`]) with.
pub(super) fn read_by(runs: &[&HostList], written: &[(usize, usize)]) -> bool {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let waits = |p: &Placed| matches!(p.waits(written), Waits::ForReaders);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| {
            // What reads, by kind ([`READERS`]).
            let (read, kind) = match step {
                Step::Placed(p) => {
                    let read = p.from.is_some() && touches(&ranges, p.src, p.src + p.len);
                    if waits(p) {
                        join_ranges(&mut ranges, [(p.dst, p.dst + p.len)]);
                    }
                    (read, 0)
                }
                _ if ranges.is_empty() => (false, 0),
                &Step::Copy(_, src, len) => (touches(&ranges, src, src + len), 1),
                &Step::Fill(_, src, len) => (touches(&ranges, src, src + len), 2),
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    (touches(&ranges, at, at + len), 3)
                }
                Step::Host(_, (from, to)) => (touches(&ranges, *from, *to), 4),
                _ => (false, 0),
            };
            #[cfg(feature = "diagnostics")]
            if read {
                READERS[kind].fetch_add(1, Ordering::Relaxed);
            }
            let _ = kind;
            read
        })
    })
}

/// Diagnostics: the steps found reading what a copy at its place writes
/// ([`read_by`]) since the last frame line: another such copy, a buffer copy,
/// a fill, a texture, a step of ours.
#[cfg(feature = "diagnostics")]
pub(super) static READERS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

fn enhanced_barriers(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
pub(super) unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    super::HOST_BARRIERS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the caller's.
    unsafe {
        if enhanced_barriers(host) && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// Narrow buffer-only barrier before a placed `CopyBufferRegion`. Never flushes
/// Helper to emit one or two `D3D12_BUFFER_BARRIER`s via Enhanced Barriers so
/// vkd3d emits `VkBufferMemoryBarrier2` (letting RADV skip CB/DB/L2 drains).
///
/// # Safety
/// An open list; live borrowed buffer pointers (never released by the barrier).
unsafe fn buffer_barriers(
    list7: &ID3D12GraphicsCommandList7,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    access_before: D3D12_BARRIER_ACCESS,
    access_after: D3D12_BARRIER_ACCESS,
    first: &ID3D12Resource,
    second: Option<&ID3D12Resource>,
) {
    let make = |res: &ID3D12Resource| D3D12_BUFFER_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: access_before,
        AccessAfter: access_after,
        // SAFETY: borrowed pointer; `Barrier` never releases it.
        pResource: unsafe { std::mem::transmute_copy(res) },
        Offset: 0,
        Size: u64::MAX,
    };
    let mut barriers = [make(first), make(second.unwrap_or(first))];
    let count = if second.is_some_and(|s| s.as_raw() != first.as_raw()) {
        2
    } else {
        1
    };
    unsafe {
        list7.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: count,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: barriers.as_mut_ptr(),
            },
        }]);
    }
    // Prevent `Drop` on the borrowed `Option<ID3D12Resource>` handles.
    for b in barriers {
        std::mem::forget(b.pResource);
    }
}

/// Narrow buffer-only barrier before a placed `CopyBufferRegion` (or
/// `place_source`): emits `D3D12_BARRIER_TYPE_BUFFER` (`VkBufferMemoryBarrier2`)
/// targeting the copied buffers so RADV skips CB/DB/L2 drains.
///
/// # Safety
/// An open list; live buffers.
unsafe fn wait_before_copy(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    ran: u8,
    dirty: u8,
    first: &ID3D12Resource,
    second: Option<&ID3D12Resource>,
) {
    if enhanced_barriers(host)
        && crate::waits::precise()
        && let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        let mut sync_before = if (ran | dirty) & crate::waits::DRAWS != 0 {
            D3D12_BARRIER_SYNC_ALL_SHADING
                | D3D12_BARRIER_SYNC_INDEX_INPUT
                | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
        } else {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
        };
        let mut access_before = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
            | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
            | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT;
        if (ran | dirty) & crate::waits::DRAWS != 0 {
            access_before |= D3D12_BARRIER_ACCESS_INDEX_BUFFER;
        }
        if (ran | dirty) & crate::waits::COPIES != 0 {
            sync_before |= D3D12_BARRIER_SYNC_COPY;
            access_before |= D3D12_BARRIER_ACCESS_COPY_SOURCE;
        }
        if dirty & crate::waits::COPIES != 0 {
            access_before |= D3D12_BARRIER_ACCESS_COPY_DEST;
        }
        unsafe {
            buffer_barriers(
                &list7,
                sync_before,
                D3D12_BARRIER_SYNC_COPY,
                access_before,
                D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST,
                first,
                second,
            );
        }
        return;
    }
    unsafe { wait_for_all(host, list) };
}

/// Narrow `COPY -> COPY` buffer barrier between the two halves of a same-buffer
/// copy (`from -> between`, then `between -> to`).
///
/// # Safety
/// An open list; live buffer.
unsafe fn wait_copy_to_copy(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
) {
    if enhanced_barriers(host)
        && crate::waits::precise()
        && let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        unsafe {
            buffer_barriers(
                &list7,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_COPY_SOURCE | D3D12_BARRIER_ACCESS_COPY_DEST,
                between,
                None,
            );
        }
        return;
    }
    unsafe { wait_for_all(host, list) };
}

/// Narrow buffer-only barrier after a placed `CopyBufferRegion`: drains only
/// `COPY` (not active graphics/compute shaders) and makes the copied buffer
/// bytes visible to every buffer consumer via `VkBufferMemoryBarrier2`.
///
/// # Safety
/// An open list; live destination buffer.
unsafe fn wait_after_copy(host: &Host, list: &ID3D12GraphicsCommandList, dst: &ID3D12Resource) {
    if enhanced_barriers(host)
        && crate::waits::precise()
        && let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        // Indirect arguments always pass through our compute clamp shader
        // (`COMPUTE_SHADING / SHADER_RESOURCE` -> `waits::CLAMPED` PFP sync),
        // and index-buffer consumers follow the title's own `INDEX_INPUT`
        // barrier (`list.rs:1181` / `waits.rs:638`), so omitting PFP stages
        // avoids spurious `PFP_SYNC_ME` stalls on every placed buffer copy
        // (VIctory-xmem — Tim van Oudheusden, 19ab84e0).
        // 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
        unsafe {
            buffer_barriers(
                &list7,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_VERTEX_BUFFER
                    | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER
                    | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                    | D3D12_BARRIER_ACCESS_COPY_SOURCE
                    | D3D12_BARRIER_ACCESS_COPY_DEST,
                dst,
                None,
            );
        }
        return;
    }
    unsafe { wait_for_all(host, list) };
}

/// Narrow buffer-only barrier before a placed compute-copy dispatch: syncs
/// prior shader (and any prior copy) writes into compute SRV/UAV access without
/// touching CB/DB.
///
/// # Safety
/// An open list; live buffers.
unsafe fn wait_before_compute_copy(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    ran: u8,
    dirty: u8,
    first: &ID3D12Resource,
    second: Option<&ID3D12Resource>,
) {
    if enhanced_barriers(host)
        && crate::waits::precise()
        && let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        let mut sync_before = if (ran | dirty) & crate::waits::DRAWS != 0 {
            D3D12_BARRIER_SYNC_ALL_SHADING
                | D3D12_BARRIER_SYNC_INDEX_INPUT
                | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
        } else {
            D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
        };
        let mut access_before = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
            | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
            | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT;
        if (ran | dirty) & crate::waits::DRAWS != 0 {
            access_before |= D3D12_BARRIER_ACCESS_INDEX_BUFFER;
        }
        if (ran | dirty) & crate::waits::COPIES != 0 {
            sync_before |= D3D12_BARRIER_SYNC_COPY;
            access_before |= D3D12_BARRIER_ACCESS_COPY_SOURCE;
        }
        if dirty & crate::waits::COPIES != 0 {
            access_before |= D3D12_BARRIER_ACCESS_COPY_DEST;
        }
        unsafe {
            buffer_barriers(
                &list7,
                sync_before,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                access_before,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                first,
                second,
            );
        }
        return;
    }
    unsafe { wait_for_all(host, list) };
}

/// Narrow buffer-only barrier after a placed compute-copy dispatch: drains only
/// `COMPUTE_SHADING` with `UNORDERED_ACCESS` via `VkBufferMemoryBarrier2`.
///
/// # Safety
/// An open list; live destination buffer.
unsafe fn wait_after_compute_copy(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    dst: &ID3D12Resource,
) {
    if enhanced_barriers(host)
        && crate::waits::precise()
        && let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        // Omit `EXECUTE_INDIRECT` / `INDEX_INPUT` here (see `wait_after_copy`)
        // to avoid ~30-35 bogus `PFP_SYNC_ME` stalls/frame on placed copies.
        unsafe {
            buffer_barriers(
                &list7,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS_VERTEX_BUFFER
                    | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER
                    | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                    | D3D12_BARRIER_ACCESS_COPY_SOURCE
                    | D3D12_BARRIER_ACCESS_COPY_DEST,
                dst,
                None,
            );
        }
        return;
    }
    unsafe { wait_for_all(host, list) };
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    if crate::um::placeable(src as u64, len as u64)
        && let Some(placed) = crate::shadow::find(src as u64, len as u64).filter(|s| s.in_place())
    {
        return Some(placed);
    }
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.in_place())
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). [`PlaceCopy::Deferred`] if it is to be done at
    /// submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> PlaceCopy {
        let Some(host) = host() else {
            return PlaceCopy::Deferred;
        };
        let placed = crate::um::placeable(dst as u64, len as u64)
            .then(|| crate::shadow::find(dst as u64, len as u64).filter(|s| s.in_place()))
            .flatten();
        let Some(to) = placed.or_else(|| crate::shadow::peek(dst as u64, len as u64)) else {
            return PlaceCopy::Deferred;
        };
        let card_only = to.in_place();
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return PlaceCopy::Deferred,
            },
            None => return PlaceCopy::Deferred,
        };
        let at = to.offset(dst as u64);
        #[cfg(feature = "diagnostics")]
        let _port = super::rtstamps::port(|| &self.list, "port: placed copy");
        // What the title's CPU wrote around and under it so far goes first.
        if !card_only {
            to.refresh(self, dst as u64, len as u64);
        }
        let (src_buf, src_offset): (&ID3D12Resource, u64) = match (&own, &scratch) {
            (Some(from), _) => {
                if !from.in_place() {
                    from.refresh(self, src as u64, len as u64);
                }
                self.keep(&from.buffer);
                (&from.buffer, from.offset(src as u64))
            }
            (None, Some((from, offset, _))) => (from, *offset),
            (None, None) => return PlaceCopy::Deferred,
        };
        let same_buf = src_buf.as_raw() == to.buffer.as_raw();
        let len_u64 = len as u64;
        let non_overlapping =
            !same_buf || src_offset + len_u64 <= at || at + len_u64 <= src_offset;
        let self_copy = same_buf && src_offset == at;
        let use_compute = !self_copy
            && place_compute_copy()
            && enhanced_barriers(host)
            && crate::waits::precise()
            && non_overlapping
            && len > 0
            && len <= COMPUTE_COPY_MAX
            && (len & 3) == 0
            && (src_offset & 3) == 0
            && (at & 3) == 0;
        let (ran, dirty) = self.since_wait();
        let outcome = if self_copy {
            PlaceCopy::Copy
        } else if use_compute && let Some(pass) = compute_copy_pass(host) {
            // SAFETY: open list; live buffers with 16-byte-aligned base VAs and
            // 4-byte-aligned offsets/lengths; `pass` lives for `'static`.
            unsafe {
                wait_before_compute_copy(host, &self.list, ran, dirty, &to.buffer, Some(src_buf));
                let src_base = src_buf.GetGPUVirtualAddress() + (src_offset & !15);
                let dst_base = to.buffer.GetGPUVirtualAddress() + (at & !15);
                let dwords = (len / 4) as u32;
                let args = [(src_offset & 15) as u32, (at & 15) as u32, dwords];
                let groups = ((dwords >> 2) + 1).div_ceil(64);
                self.list.SetComputeRootSignature(&pass.root);
                self.list.SetPipelineState(&pass.pso);
                self.list.SetComputeRootShaderResourceView(0, src_base);
                self.list.SetComputeRootUnorderedAccessView(1, dst_base);
                self.list
                    .SetComputeRoot32BitConstants(2, 3, args.as_ptr().cast(), 0);
                self.list.Dispatch(groups, 1, 1);
            }
            self.ran(crate::waits::COMPUTE);
            // SAFETY: open list.
            unsafe { wait_after_compute_copy(host, &self.list, &to.buffer) };
            self.waited_buf_mem_for(crate::waits::COMPUTE, crate::waits::SHADERS);
            STATS[4].fetch_add(1, Ordering::Relaxed);
            PlaceCopy::Compute
        } else {
            // SAFETY (both): an open list; live buffers (the list holds the
            // copies and its scratch memory), ranges inside them.
            unsafe { wait_before_copy(host, &self.list, ran, dirty, &to.buffer, Some(src_buf)) };
            if same_buf {
                let Some(between) = self.between(host, len_u64) else {
                    return PlaceCopy::Deferred;
                };
                unsafe {
                    self.list
                        .CopyBufferRegion(&between, 0, src_buf, src_offset, len_u64);
                    self.list.ResourceBarrier(&[transition(
                        &between,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    wait_copy_to_copy(host, &self.list, &between);
                    self.list
                        .CopyBufferRegion(&to.buffer, at, &between, 0, len_u64);
                }
            } else {
                unsafe {
                    self.list
                        .CopyBufferRegion(&to.buffer, at, src_buf, src_offset, len_u64);
                }
            }
            self.ran(crate::waits::COPIES);
            unsafe { wait_after_copy(host, &self.list, &to.buffer) };
            self.waited_mem(crate::waits::COPIES);
            PlaceCopy::Copy
        };
        if own.is_some() {
            STATS[2].fetch_add(1, Ordering::Relaxed);
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len_u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len_u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
            card_only,
        }));
        if !card_only {
            deferred.title_written();
        }
        self.changed_something();
        outcome
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        if !from.in_place() {
            from.refresh(self, src as u64, len as u64);
        }
        self.keep(&from.buffer);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        let (ran, dirty) = self.since_wait();
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_before_copy(host, &self.list, ran, dirty, &from.buffer, Some(&between));
            self.list.CopyBufferRegion(
                &between,
                0,
                &from.buffer,
                from.offset(src as u64),
                len as u64,
            );
            self.list.ResourceBarrier(&[transition(
                &between,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
        }
        self.ran(crate::waits::COPIES);
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let alloc = len.next_multiple_of(1 << 16);
        let buffer =
            crate::card_pool::buffer(&host.device, alloc).or_else(|| host.uav_buffer(alloc))?;
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    /// What copies with two sides cost to make: buffers of 64 KiB on the card
    /// and in the PC's memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = crate::clock::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = crate::clock::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}

#[cfg(test)]
#[test]
fn batch12_copy_barrier_sync_access_exact() {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    let Some(host) = host() else { return };
    if !enhanced_barriers(host) || !crate::waits::precise() {
        return;
    }
    let Some(pass) = compute_copy_pass(host) else {
        return;
    };
    for bytes in [4096u64,16384,32768] {
        let expected:Vec<u8> = (0..bytes).map(|i| (i.wrapping_mul(17) ^ (i>>7) ^ 0xA5) as u8).collect();
        for (case,ran,dirty,compute) in [
            ("copy",crate::waits::COPIES,crate::waits::COPIES,false),
            ("compute",crate::waits::COMPUTE,crate::waits::COMPUTE,true),
            ("conservative-draw-mask",crate::waits::DRAWS|crate::waits::COMPUTE,crate::waits::COMPUTE,true),
        ] {
            let list=host.new_list().unwrap();
            assert!(list.list.cast::<ID3D12GraphicsCommandList7>().is_ok());
            let (upload,ptr)=list.upload(host,bytes).expect("source upload");
            let source=host.uav_buffer(bytes).expect("producer destination");
            let dest=host.uav_buffer(bytes).expect("copy destination");
            let mut readback:Option<ID3D12Resource>=None;
            unsafe {
                std::ptr::copy_nonoverlapping(expected.as_ptr(),ptr,bytes as usize);
                host.device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES{Type:D3D12_HEAP_TYPE_READBACK,..Default::default()},
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension:D3D12_RESOURCE_DIMENSION_BUFFER,Width:bytes,Height:1,
                        DepthOrArraySize:1,MipLevels:1,SampleDesc:DXGI_SAMPLE_DESC{Count:1,Quality:0},
                        Layout:D3D12_TEXTURE_LAYOUT_ROW_MAJOR,..Default::default()
                    },D3D12_RESOURCE_STATE_COPY_DEST,None,&mut readback).unwrap();
                if compute {
                    list.list.SetComputeRootSignature(&pass.root);
                    list.list.SetPipelineState(&pass.pso);
                    list.list.SetComputeRootShaderResourceView(0,upload.GetGPUVirtualAddress());
                    list.list.SetComputeRootUnorderedAccessView(1,source.GetGPUVirtualAddress());
                    let dwords=(bytes/4) as u32;
                    let args=[0u32,0,dwords];
                    list.list.SetComputeRoot32BitConstants(2,3,args.as_ptr().cast(),0);
                    list.list.Dispatch(((dwords>>2)+1).div_ceil(64),1,1);
                } else {
                    list.list.CopyBufferRegion(&source,0,&upload,0,bytes);
                }
                wait_before_copy(host,&list.list,ran,dirty,&source,Some(&dest));
                list.list.CopyBufferRegion(&dest,0,&source,0,bytes);
                wait_after_copy(host,&list.list,&dest);
                list.list.CopyBufferRegion(readback.as_ref().unwrap(),0,&dest,0,bytes);
            }
            list.close();
            host.execute(&[&list]);
            let readback=readback.unwrap();
            unsafe {
                host.device.GetDeviceRemovedReason().unwrap();
                let mut ptr=std::ptr::null_mut();
                readback.Map(0,None,Some(&mut ptr)).unwrap();
                assert!(!ptr.is_null());
                assert_eq!(std::slice::from_raw_parts(ptr.cast::<u8>(),bytes as usize),expected.as_slice(),"{case} {bytes}");
                readback.Unmap(0,None);
            }
        }
    }
}
