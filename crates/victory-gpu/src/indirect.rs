//! Indirect execution's arguments, bounded before the GPU reads them. The
//! title's own compute passes write most of them; a pass we drop or
//! translate wrongly leaves whatever the memory held, and a draw of four
//! billion vertices or a dispatch past the host's limits runs until the
//! host resets the display driver. So active records are copied and clamped
//! on the GPU into a device-local scratch buffer, just before execution, by a
//! compute shader of ours (HLSL compiled by the system's compiler; a 5.1
//! shader with its root signature inside), leaving the title's argument and
//! count buffers untouched.
//!
//! The scratch buffer is left readable as indirect arguments after a clamp
//! and stays so until the next clamp into it, which moves it straight back
//! to unordered access; it goes back to the common state once, when the
//! list closes. The executions that read it record no barrier of their
//! own, so draws that read records clamped together (`crate::draw`'s
//! windows) follow each other with nothing between them. Before, each
//! execution was followed by a move of the scratch buffer back to the
//! common state, which drivers may treat as a full wait.
//!
//! The executions of one record without a count buffer (all the title's) are
//! clamped in batches: the rest of this is for the others.
//!
//! When a count buffer is given, threads at or past `min(max, count)` return
//! immediately without charging the list's budget or reading uninitialized
//! tail slots. Each list has a budget (2^27 vertex instances or threads,
//! groups counted as 64 threads, mesh groups as 128): active records past it
//! run empty, saturating without 32-bit wraparound so a list of thousands of
//! garbage records cannot run for seconds either.
//!
//! shortcut: the bounds (2^26 vertex instances per draw, 65,535 groups in y
//! and z, up to 2^20 in x ([`widest`]), one-dimensional mesh dispatches, and
//! the 2^27 list budget) cut legitimate work beyond them; raise them if
//! the title needs more.

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host, transition};

pub(crate) mod batch;
pub(crate) mod merge;

#[derive(Clone, Copy)]
pub(crate) enum Around<'a> {
    States(D3D12_RESOURCE_STATES),
    Named(&'a ID3D12GraphicsCommandList7, u8),
}

fn around<'a>(
    list: &'a HostList,
    before: impl FnOnce() -> D3D12_RESOURCE_STATES,
    alone: bool,
) -> Around<'a> {
    match list.list.precise() {
        Some(precise) => Around::Named(precise, if alone { crate::waits::COMPUTE } else { 0 }),
        None => Around::States(before()),
    }
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Record : register(b0) {
    uint kind;
    uint stride;
    uint records;
    uint args_offset;
    // Bit 0: a count buffer bounds the records. Bit 1: the records are a
    // window clamped ahead of their draws: one that asks for more than can
    // run is left empty and costs nothing.
    uint has_count;
    uint count_offset;
};
ByteAddressBuffer src_args : register(t0);
ByteAddressBuffer count_buf : register(t1);
RWByteAddressBuffer dst_args : register(u0);
// The list's work so far (vertex instances, threads): past the budget,
// records run empty.
RWByteAddressBuffer budget : register(u1);
static const uint BUDGET = 1u << 27;
// Each group charges the budget once: the costs of its records go here, one
// thread charges their sum, saturating as each record would in lane order, and
// every thread then reads whether its own record fitted. A compare and swap per
// record, 64 threads racing for one word, cost a round for each record of a
// window, and in memory the CPU maps every atomic crosses the bus on a card of
// its own.
groupshared uint costs[64];
groupshared uint fits[64];
groupshared uint largest_asked;
groupshared uint all_asked;
groupshared uint flat_meshes;
groupshared uint empty_dispatches;
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    uint eff_count = records;
    bool ahead = (has_count & 2u) != 0;
    if ((has_count & 1u) != 0) {
        eff_count = min(eff_count, count_buf.Load(count_offset));
    }
    // Threads past the records take part in the group's charge (cost 0)
    // and store nothing.
    bool active = id.x < eff_count;
    uint src_at = args_offset + id.x * stride;
    uint dst_at = id.x * stride;
    uint cost = 0;
    uint asked = 0;
    // Diagnostics (below): a mesh record of x groups with y or z at 0, and
    // a dispatch record of no group as the title wrote it.
    uint flat = 0;
    uint empty = 0;
    uint2 draw_counts = uint2(0, 0);
    uint3 groups = uint3(0, 0, 0);
    if (gi == 0) {
        largest_asked = 0;
        all_asked = 0;
        flat_meshes = 0;
        empty_dispatches = 0;
    }
    if (active && kind <= 1) {
        // Draws: vertex or index count, then instances. Total draw work stays
        // bounded by 2^26 (`DRAW_WORK`); PengVIn #1976 removed the old 2^23
        // single-instance vertex refusal.
        uint2 want = src_args.Load2(src_at);
        if (ahead && (want.x > (1u << 24) || want.y > (1u << 24))) {
            want = uint2(0, 0);
        }
        uint count = want.x;
        uint instances = min(want.y, (1u << 26) / max(count, 1u));
        cost = count * instances;
        draw_counts = uint2(count, instances);
    } else if (active && kind == 2) {
        uint3 g = src_args.Load3(src_at);
        empty = (g.x == 0 || g.y == 0 || g.z == 0) ? 1u : 0u;
        // Up to WIDEST groups in x run as asked (`widest`); y and z must stay
        // within D3D12's 65,535 per-axis limit (PengVIn #1976 removed the old
        // 2^20 total-group refusal).
        if (g.y > 65535u || g.z > 65535u) {
            g = uint3(0, 0, 0);
        } else {
            g.x = min(g.x, g.x <= WIDEST ? WIDEST : 65535u);
        }
        uint max_groups = BUDGET / 64u;
        if (g.x == 0 || g.y == 0 || g.z == 0) {
            cost = 0u;
        } else if (g.x > max_groups / g.y || (g.x * g.y) > max_groups / g.z) {
            // Exceeds what fits the list's budget (avoids 32-bit overflow in x*y*z*64).
            cost = BUDGET + 1u;
        } else {
            cost = g.x * g.y * g.z * 64u;
        }
        groups = g;
    } else if (active) {
        // Mesh dispatches: the console's are one-dimensional.
        uint3 g = src_args.Load3(src_at);
        // A record over the most a dispatch runs is a slot the title has
        // not filled (the title leaves all ones there): empty,
        // and not counted below either. (65,535 groups of meshlets read
        // through the garbage beside it read past every buffer.)
        if (g.x > 65535u) {
            g = uint3(0, 0, 0);
        }
        asked = g.x;
        flat = (g.x != 0 && (g.y == 0 || g.z == 0)) ? 1u : 0u;
        // The console's mesh dispatch is one-dimensional and the title
        // leaves y and z at 0: with ONE_D such a record runs as (x, 1, 1);
        // without, it runs no group (`mesh_one_dimensional`).
#if ONE_D
        g = uint3(min(g.x, 65535u), 1u, 1u);
#else
        g = uint3(min(g.x, 65535u), min(g.y, 1u), min(g.z, 1u));
#endif
        cost = g.x * g.y * g.z * 128u;
        groups = g;
    }
    costs[gi] = cost;
    GroupMemoryBarrierWithGroupSync();
    if (active && kind > 2) {
        // Diagnostics, in the budget buffer's next words (below): the
        // largest group count a mesh record asked for, and the groups
        // asked in all.
        uint was;
        InterlockedMax(largest_asked, asked, was);
        InterlockedAdd(all_asked, min(asked, 1u << 24), was);
    }
    if (flat + empty > 0) {
        uint was;
        InterlockedAdd(flat_meshes, flat, was);
        InterlockedAdd(empty_dispatches, empty, was);
    }
    // The group's own records: none for a group past a count buffer's
    // count (an execution may ask for thousands and count a few), which
    // touches the budget not at all, as its threads did not before.
    uint first = id.x - gi;
    uint n = eff_count > first ? min(64u, eff_count - first) : 0u;
    if (gi == 0 && n > 0) {
        // What the records charge, from `before` on, in lane order: a
        // record that does not fit whole runs empty and takes the rest
        // (`rest`).
        // Only the group's own records are walked (one, clamped alone).
        uint before;
        budget.InterlockedOr(0, 0, before);
        [allow_uav_condition]
        while (before < BUDGET) {
            uint next = before;
            for (uint j = 0; j < n; j++) {
                uint c = costs[j];
                if (c > 0 && next < BUDGET) {
                    next = (BUDGET - next < c) ? (REST ? BUDGET : next) : (next + c);
                }
            }
            if (next == before) break;
            uint prev;
            budget.InterlockedCompareExchange(0, before, next, prev);
            if (prev == before) break;
            before = prev;
        }
        uint at = before;
        uint refused = 0;
        uint biggest = 0;
        for (uint k = 0; k < n; k++) {
            uint c = costs[k];
            uint fit = 1;
            if (c > 0) {
                fit = (at < BUDGET && BUDGET - at >= c) ? 1u : 0u;
                at = (at >= BUDGET || BUDGET - at < c) ? (REST ? BUDGET : at) : (at + c);
                refused += 1 - fit;
                biggest = max(biggest, c);
            }
            fits[k] = fit;
        }
        // Diagnostics: the records that run empty for want of budget, and
        // the largest cost there was (small ones are not told).
        uint told;
        if (refused > 0) {
            budget.InterlockedAdd(12, refused, told);
        }
        if (biggest >= (1u << 22)) {
            budget.InterlockedMax(16, biggest, told);
        }
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0 && kind > 2 && n > 0) {
        uint was;
        budget.InterlockedMax(4, largest_asked, was);
        budget.InterlockedAdd(8, all_asked, was);
    }
    if (gi == 0 && flat_meshes + empty_dispatches > 0) {
        uint was;
        budget.InterlockedAdd(20, flat_meshes, was);
        budget.InterlockedAdd(24, empty_dispatches, was);
    }
    if (!active) {
        return;
    }
    bool over = fits[gi] == 0;
    if (kind <= 1) {
        if (over) {
            draw_counts = uint2(0, 0);
        }
        dst_args.Store2(dst_at, draw_counts);
        for (uint off = 8; off < stride; off += 4) {
            dst_args.Store(dst_at + off, src_args.Load(src_at + off));
        }
    } else {
        if (over) {
            groups = uint3(0, 0, 0);
        }
        dst_args.Store3(dst_at, groups);
        for (uint off = 12; off < stride; off += 4) {
            dst_args.Store(dst_at + off, src_args.Load(src_at + off));
        }
    }
}
"#;

struct Clamp {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Clamp {}
// SAFETY: as above.
unsafe impl Sync for Clamp {}

fn clamp() -> Option<&'static Clamp> {
    static CLAMP: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    CLAMP
        .get_or_init(|| match make() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no argument clamp: indirect execution dropped");
                None
            }
        })
        .as_ref()
}

fn make() -> windows::core::Result<Clamp> {
    let device = &host().ok_or_else(windows::core::Error::empty)?.device;
    make_for(device)
}

fn make_for(device: &ID3D12Device) -> windows::core::Result<Clamp> {
    make_from(device, SOURCE)
}

/// The most groups in x that an indirect dispatch runs as the title asks:
/// 65,535 is the most D3D12 names for a dispatch, 2^20 ([`SOURCE`]'s GROUPS)
/// what is bounded here anyway.
///
/// The title's tile lists are dispatches of one group per tile, and two of
/// them are classes of the picture's 8x4 tiles, 115,200 in all at
/// 2560x1440: in a captured frame 67,440 and 47,760 (the program
/// 2dc364df5d3278b8 and 940c2635dc1312f4). Cut to 65,535 the first list lost
/// its last 1,905 tiles, the lowest of the picture. The console runs what it
/// is asked (its dispatch counts are 32 bits), and so does an AMD card, whose
/// dispatch packets and group numbers are the same; D3D12 does not look at
/// indirect counts. Other cards stay at 65,535.
fn widest(amd: bool) -> u32 {
    if amd { 1 << 20 } else { 65_535 }
}

/// Whether `device` is an AMD card's.
pub(crate) fn amd(device: &ID3D12Device) -> bool {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
    };
    // SAFETY: plain queries.
    unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .is_ok_and(|d| d.VendorId == 0x1002)
    }
}

/// Whether a record that does not fit in what is left of its list's budget
/// takes the rest, so that every record after it runs empty too. A list whose
/// budget one garbage record empties loses all its later draws, and which
/// record that is may differ from frame to frame. The frame line says how many
/// records a frame are refused.
const REST: u32 = 1;

/// Whether the clamps run a mesh record of x groups as (x, 1, 1) whatever
/// its y and z hold (`VICTORY_MESH_ONE_DIM`, on; `0`: by the D3D12 rule,
/// each of y and z at most 1). The console's mesh dispatch is
/// one-dimensional and the title leaves y and z at 0; by the D3D12 rule
/// such a record runs no group, and what it was to draw is missing: beaches
/// shaded black, the mangrove bank, the sea of the boat intro and their
/// shadows (option G of `docs/ARCHITECTURE-PERF.md`; VKtory documents
/// `[1593, 0, 0]` as a filled record of this title). Either way the frame
/// line counts them.
pub(crate) fn mesh_one_dimensional() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_MESH_ONE_DIM").is_none_or(|v| v != "0")
    });
    *ON
}

/// The clamp compiled from `source` (ours, or in the benchmark the one it
/// replaced), with the mesh rule of [`mesh_one_dimensional`].
fn make_from(device: &ID3D12Device, source: &str) -> windows::core::Result<Clamp> {
    make_with(device, source, mesh_one_dimensional())
}

/// As [`make_from`], with the mesh rule given.
fn make_with(
    device: &ID3D12Device,
    source: &str,
    one_dimensional: bool,
) -> windows::core::Result<Clamp> {
    let parallel = true;
    let source = &format!(
        "#define WIDEST {}u\n#define REST {}\n#define PREFIX {}\n#define ONE_D {}\n{source}",
        widest(amd(device)),
        REST,
        u8::from(parallel),
        u8::from(one_dimensional)
    );
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("clamp"),
            None,
            None,
            s!("main"),
            s!("cs_5_1"),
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
            tracing::warn!("argument clamp: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes; the root signature is inside the shader.
    unsafe {
        let bytes =
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: bytes.as_ptr().cast(),
                BytecodeLength: bytes.len(),
            },
            ..Default::default()
        })?;
        #[cfg(feature = "diagnostics")]
        crate::host::name(&pso, || crate::replay::play::CLAMP.into());
        Ok(Clamp { root, pso })
    }
}

/// Minimum record byte stride for a supported PC indirect argument `kind`.
fn min_stride(kind: u32) -> Option<u32> {
    match kind {
        0 => Some(16),
        1 => Some(20),
        2 | 10 => Some(12),
        _ => None,
    }
}

/// Validates record alignment and returns the scratch byte size `stride * records`.
fn validate_layout(
    (kind, stride, records): (u32, u32, u32),
    src_offset: u64,
    count_offset: Option<u64>,
) -> Option<u64> {
    let min = min_stride(kind)?;
    if stride < min || !stride.is_multiple_of(4) || !src_offset.is_multiple_of(4) {
        return None;
    }
    if count_offset.is_some_and(|off| !off.is_multiple_of(4)) {
        return None;
    }
    let bytes = u64::from(stride).checked_mul(u64::from(records))?;
    (bytes <= u64::from(u32::MAX)).then_some(bytes)
}

/// Records, in `list`, the non-destructive clamp of up to `records` records of
/// `kind` (PC argument numbering) `stride` bytes apart from `src` (and bounded
/// by the 32-bit count in `count` when given) into a device-local scratch
/// buffer, at offset `0`. The scratch buffer is left in `INDIRECT_ARGUMENT`
/// until the next clamp into it: executions read it with no barrier of
/// their own. Replaces the list's compute root signature and pipeline
/// (callers bind theirs after). `None` if the clamp or alignment is not
/// available.
pub(crate) fn bound(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
) -> Option<ID3D12Resource> {
    let bytes = validate_layout(spec, src.1, count.map(|(_, off)| off))?;
    let (c, budget, dst) = (clamp()?, list.budget()?, list.indirect_scratch(bytes)?);
    clamp_into(list, c, &dst, budget, src, count, spec, false).then_some(dst)
}

/// [`bound`] for a window of records clamped ahead of the draws that will
/// read them (`crate::draw`'s windows; no count buffer). The records past
/// the ones the title filled are whatever the buffer holds, and each
/// record clamped charges the list's budget when it is clamped: a slot of
/// all ones, clamped to the most a mesh dispatch runs (65,535 groups),
/// charged a sixteenth of the budget, so sixteen of them emptied every
/// draw of the list after them (run 93: "the largest group count asked for
/// 4294967295", 43 to 153 such records a frame). Here a record that asks
/// for more than can run is left empty and charges nothing; a record
/// clamped alone is clamped and charged as before.
pub(crate) fn bound_ahead(
    list: &HostList,
    src: (&ID3D12Resource, u64),
    spec: (u32, u32, u32),
) -> Option<ID3D12Resource> {
    let bytes = validate_layout(spec, src.1, None)?;
    let (c, budget, dst) = (clamp()?, list.budget()?, list.indirect_scratch(bytes)?);
    clamp_into(list, c, &dst, budget, src, None, spec, true).then_some(dst)
}

/// [`record_clamp_as`] into `list`'s scratch buffer `dst`, from the state
/// the list left it in; afterwards the list knows it is readable as
/// indirect arguments.
#[allow(clippy::too_many_arguments)]
fn clamp_into(
    list: &HostList,
    c: &Clamp,
    dst: &ID3D12Resource,
    budget: u64,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    ahead: bool,
) -> bool {
    let around = around(list, || list.indirect_state(dst), true);
    let recorded = record_clamp(c, &list.list, dst, around, budget, src, count, spec, ahead);
    if recorded && matches!(around, Around::States(_)) {
        list.indirect_readable(dst);
    }
    recorded
}

/// Records the clamp into `dst`, which is in state `before` (common, or
/// indirect arguments after an earlier clamp into it), and leaves `dst` in
/// `INDIRECT_ARGUMENT`. `ahead`: the records are a window clamped ahead of
/// their draws ([`bound_ahead`]). False, with nothing recorded, if the
/// layout or the addresses do not fit the clamp.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_clamp_as(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    (dst, before): (&ID3D12Resource, D3D12_RESOURCE_STATES),
    budget: u64,
    src: (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    spec: (u32, u32, u32),
    ahead: bool,
) -> bool {
    record_clamp(
        c,
        l,
        dst,
        Around::States(before),
        budget,
        src,
        count,
        spec,
        ahead,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_clamp(
    c: &Clamp,
    l: &ID3D12GraphicsCommandList,
    dst: &ID3D12Resource,
    around: Around,
    budget: u64,
    (src, src_offset): (&ID3D12Resource, u64),
    count: Option<(&ID3D12Resource, u64)>,
    (kind, stride, records): (u32, u32, u32),
    ahead: bool,
) -> bool {
    let Some(bytes) = validate_layout(
        (kind, stride, records),
        src_offset,
        count.map(|(_, off)| off),
    ) else {
        return false;
    };
    // SAFETY: live D3D12 buffer resources.
    let (src_base, dst_gpu) = unsafe { (src.GetGPUVirtualAddress(), dst.GetGPUVirtualAddress()) };
    if !src_base.is_multiple_of(4) || !dst_gpu.is_multiple_of(4) || !budget.is_multiple_of(4) {
        return false;
    }
    let (src_gpu, args_offset) = match src_offset
        .checked_add(bytes)
        .filter(|&end| end <= u64::from(u32::MAX))
    {
        Some(_) => (src_base, src_offset as u32),
        None => {
            let Some(rebased) = src_base.checked_add(src_offset) else {
                return false;
            };
            (rebased, 0)
        }
    };
    let (count_gpu, has_count, count_offset) = match count {
        Some((buf, off)) => {
            // SAFETY: a live D3D12 buffer resource.
            let base = unsafe { buf.GetGPUVirtualAddress() };
            if !base.is_multiple_of(4) {
                return false;
            }
            match off.checked_add(4).filter(|&end| end <= u64::from(u32::MAX)) {
                Some(_) => (base, 1u32, off as u32),
                None => {
                    let Some(rebased) = base.checked_add(off) else {
                        return false;
                    };
                    (rebased, 1u32, 0u32)
                }
            }
        }
        None => (src_gpu, 0u32, 0u32),
    };
    let constants = [
        kind,
        stride,
        records,
        args_offset,
        has_count | (u32::from(ahead) << 1),
        count_offset,
    ];
    // SAFETY: an open list; our root signature and pipeline; live source,
    // count, scratch destination, and budget buffers. `src` and `count` stay
    // in `COMMON` / `GENERIC_READ` via implicit buffer promotion while `dst`
    // transitions `before -> UNORDERED_ACCESS -> INDIRECT_ARGUMENT`. Moving
    // it out of `INDIRECT_ARGUMENT` orders this clamp's writes after every
    // earlier execution's reads of the scratch buffer; nothing else writes it.
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::IndirectBounded, 1);
    unsafe {
        match around {
            Around::States(before) => l.ResourceBarrier(&[
                uav_barrier(),
                transition(dst, before, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            ]),
            Around::Named(precise, stages) => {
                if stages != 0 {
                    crate::waits::record_buffer(
                        precise,
                        dst,
                        &crate::waits::after_scoped(stages, crate::waits::COMPUTE, true),
                    );
                }
            }
        }
        if records > 0 {
            l.SetComputeRootSignature(&c.root);
            l.SetPipelineState(&c.pso);
            l.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            l.SetComputeRootShaderResourceView(1, src_gpu);
            l.SetComputeRootShaderResourceView(2, count_gpu);
            l.SetComputeRootUnorderedAccessView(3, dst_gpu);
            l.SetComputeRootUnorderedAccessView(4, budget);
            l.Dispatch(records.div_ceil(64), 1, 1);
        }
        match around {
            Around::States(_) => l.ResourceBarrier(&[
                uav_barrier(),
                transition(
                    dst,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                ),
            ]),
            Around::Named(precise, _) => {
                crate::waits::record_buffer(precise, dst, &crate::waits::CLAMPED)
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::waits::count(match around {
        Around::Named(_, 0) => crate::waits::Count::ClampsAsRecorded,
        _ => crate::waits::Count::ClampsAfterWait,
    });
    true
}

const RENEW: &str = r#"
#define RS "UAV(u0), UAV(u1), RootConstants(num32BitConstants=1, b0)"
globallycoherent RWByteAddressBuffer budget : register(u0);
RWByteAddressBuffer notes : register(u1);
cbuffer Renew : register(b0) { uint copy_notes; };
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    if (copy_notes != 0) {
        notes.Store4(4, budget.Load4(4));
        notes.Store2(20, budget.Load2(20));
    }
    uint prev;
    budget.InterlockedExchange(0, 0, prev);
    budget.InterlockedExchange(4, 0, prev);
    budget.InterlockedExchange(8, 0, prev);
    budget.InterlockedExchange(12, 0, prev);
    budget.InterlockedExchange(16, 0, prev);
    budget.InterlockedExchange(20, 0, prev);
    budget.InterlockedExchange(24, 0, prev);
}
"#;

fn renew() -> Option<&'static Clamp> {
    static RENEW_PASS: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    RENEW_PASS
        .get_or_init(|| {
            if !crate::waits::precise() {
                return None;
            }
            let made = host().ok_or_else(windows::core::Error::empty).and_then(|h| make_from(&h.device, RENEW));
            match made {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "no budget renewal pass: the budget is zeroed by a copy");
                    None
                }
            }
        })
        .as_ref()
}

pub(crate) fn renews() -> bool {
    renew().is_some()
}

/// Whether a list's first single-group clamp pass renews its budget itself
/// instead of running a separate renewal dispatch + wait (`VICTORY_RENEW_IN_PASS=0`
/// disables it).
pub(crate) fn renew_in_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RENEW_IN_PASS").is_none_or(|v| v != "0"))
}

pub(crate) fn renew_budget(
    list: &HostList,
    card: &ID3D12Resource,
    notes: &ID3D12Resource,
    copy_notes: bool,
) -> bool {
    let (Some(c), Some(precise)) = (renew(), list.list.precise()) else {
        return false;
    };
    let l: &ID3D12GraphicsCommandList = &list.list;
    let flag = u32::from(copy_notes);
    unsafe {
        l.SetComputeRootSignature(&c.root);
        l.SetPipelineState(&c.pso);
        l.SetComputeRootUnorderedAccessView(0, card.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(1, notes.GetGPUVirtualAddress());
        l.SetComputeRoot32BitConstants(2, 1, (&raw const flag).cast(), 0);
        l.Dispatch(1, 1, 1);
        crate::waits::record_buffer(
            precise,
            card,
            &crate::waits::after_scoped(crate::waits::COMPUTE, crate::waits::COMPUTE, true),
        );
    }
    list.ran_buf_only(crate::waits::COMPUTE);
    list.waited_buf_mem_for(crate::waits::COMPUTE, crate::waits::COMPUTE);
    true
}

/// The batched clamp's pipeline ([`batch`]) and its shape ([`batch_clamp`]).
static BATCH_CLAMP: std::sync::LazyLock<Option<(Clamp, batch::Shape)>> =
    std::sync::LazyLock::new(batch_clamp);

/// The shape the switches ask for ([`batch::Shape::now`]) once its pass has
/// clamped and charged as the old one on the card ([`batch::checked`]), else
/// the old one. Made at the first batch, on the thread that records it.
fn batch_clamp() -> Option<(Clamp, batch::Shape)> {
    let Some(host) = host() else {
        tracing::warn!("no batched argument clamp: records are clamped one at a time");
        return None;
    };
    let shape = batch::Shape::now();
    if shape != batch::Shape::OLD {
        match batch::checked(&host.device, shape) {
            Ok(c) => return Some((c, shape)),
            Err(e) => tracing::warn!(
                "batched argument clamp ({shape}) not taken: {e}; the old one ({}) for this session",
                batch::Shape::OLD
            ),
        }
    }
    match make_from(&host.device, &batch::source(batch::Shape::OLD)) {
        Ok(c) => Some((c, batch::Shape::OLD)),
        Err(e) => {
            tracing::warn!(error = %e, "no batched argument clamp: records are clamped one at a time");
            None
        }
    }
}

/// The shape of the batched clamp in use ([`BATCH_CLAMP`]; the old one if
/// there is none).
pub(crate) fn batch_shape() -> batch::Shape {
    BATCH_CLAMP.as_ref().map_or(batch::Shape::OLD, |b| b.1)
}

/// Opens a batch in `list` ([`batch`]): a pass that clamps the records of
/// the executions recorded after it, of `source` (a host copy's number and
/// buffer) and of the `recent` ones after it. The table to add them to,
/// and the scratch buffer its places are in. Replaces the list's compute
/// root signature and pipeline (callers bind theirs after). `None` if the
/// clamp is not available.
pub(crate) fn open_batch(
    list: &HostList,
    source: (u64, &ID3D12Resource),
    recent: &[(u64, ID3D12Resource)],
) -> Option<(batch::Table, ID3D12Resource)> {
    let (c, shape) = BATCH_CLAMP.as_ref()?;
    let shape = *shape;
    let (budget, renew) = list.budget_for_pass(shape.scan)?;
    let (upload, offset, at) = list.scratch_at(batch::table_bytes(shape.jobs))?;
    let jobs = unsafe { upload.GetGPUVirtualAddress() } + offset;
    let signature = (!shape.scan)
        .then(|| crate::draw::host_signature(2, 12))
        .flatten();
    let (dst, base, before) = list.batch_place(shape.jobs)?;
    let gpu = |b: &ID3D12Resource| {
        // SAFETY: a live buffer.
        Some(unsafe { b.GetGPUVirtualAddress() }).filter(|at| at.is_multiple_of(4))
    };
    // A source there is none of is the first again, which no job names.
    let mut ids = [0u64; batch::MOST_SOURCES];
    let mut sources = [gpu(source.1)?; batch::MOST_SOURCES];
    ids[0] = source.0;
    let others = recent
        .iter()
        .filter(|r| r.0 != source.0)
        .take(shape.sources - 1);
    for (i, (id, buffer)) in others.enumerate() {
        if let Some(at) = gpu(buffer) {
            // Bound, and read only if a job names it: kept alive like the
            // copies draws read (`Shadow::refresh`).
            list.keep(buffer);
            (ids[i + 1], sources[i + 1]) = (*id, at);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::IndirectBounded, 1);
    #[cfg(feature = "diagnostics")]
    let _port = crate::host::rtstamps::port(|| &list.list, "port: clamp pass");
    batch::record_sized(
        c,
        &list.list,
        &dst,
        around(list, || before, false),
        budget,
        shape,
        &sources[..shape.sources],
        jobs,
        signature.as_ref().map(|s| (s, &upload, offset)),
        renew,
    );
    if list.list.precise().is_some() {
        // `batch::record_sized` just ended with `waits::CLAMPED` (`CS_PARTIAL_FLUSH`),
        // draining compute execution, and wrote only private scratch/budget buffers
        // never read by title shaders. Do not poison `list.dirty` with `COMPUTE`
        // for subsequent title barriers.
        list.waited_exec_for(crate::waits::COMPUTE, crate::waits::SHADERS);
    } else {
        list.ran_buf_only(crate::waits::COMPUTE);
    }
    // SAFETY: the list's own upload memory of that many bytes, 256-byte
    // aligned, until it is reset.
    let table = unsafe { batch::Table::new(at, base, &ids[..shape.sources], shape) };
    #[cfg(feature = "diagnostics")]
    let table = table.count_sized(signature.is_some());
    Some((table, dst))
}

/// The batched clamp's root signature and pipeline on `device`, for the
/// replayer (whose lists name passes of the old shape).
#[cfg(feature = "diagnostics")]
pub(crate) fn batch_for(
    device: &ID3D12Device,
) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
    make_from(device, &batch::source(batch::Shape::OLD)).map(|c| (c.root, c.pso))
}

pub(crate) fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::Interface;

    const WORKER_CS: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer hits : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    uint prev;
    hits.InterlockedAdd(0, 1, prev);
}
"#;

    struct WarpHarness {
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        allocator: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        submitted: u64,
        event: HANDLE,
        clamp: Clamp,
        worker: Clamp,
        /// Last, so given up last.
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    /// The software adapter is one test's at a time. Two tests that compile
    /// and run shaders on it at once (it is one device for the process) make
    /// `d3d10warp.dll` (10.0.26100) crash now and then: access violations in
    /// its own shader compiler, on its own worker threads, in 12% of runs of
    /// all tests and 3% of runs of these alone on two threads; none in 100
    /// runs one after the other.
    pub(crate) fn warp_turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    impl WarpHarness {
        fn new() -> Option<Self> {
            Self::on(true)
        }

        /// On the software adapter, or the first one (for measurements).
        fn on(software: bool) -> Option<Self> {
            let turn = warp_turn();
            // SAFETY: plain DXGI query and D3D12 test harness setup.
            unsafe {
                let factory: IDXGIFactory4 =
                    CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
                let adapter: IDXGIAdapter = if software {
                    factory.EnumWarpAdapter().ok()?
                } else {
                    factory.EnumAdapters(0).ok()?
                };
                let desc = adapter.cast::<IDXGIAdapter1>().ok()?.GetDesc1().ok()?;
                if software != (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0) {
                    return None;
                }
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
                let device = device?;
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .ok()?;
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .ok()?;
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                let event = CreateEventW(None, false, false, None).ok()?;
                let clamp = make_for(&device).expect("clamp shader must compile on WARP");
                let worker = compile_cs(&device, WORKER_CS).expect("worker shader must compile");
                Some(Self {
                    device,
                    queue,
                    allocator,
                    list,
                    fence,
                    submitted: 0,
                    event,
                    clamp,
                    worker,
                    _turn: turn,
                })
            }
        }

        /// CPU-mapped L0 write-back buffer matching `Shadow`'s heap type.
        fn shared_buffer(&self, size: u64) -> (ID3D12Resource, *mut u8, u64) {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size.max(4),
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
            // SAFETY: plain buffer creation and persistent CPU mapping.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut buffer,
                    )
                    .unwrap();
                let buffer = buffer.unwrap();
                buffer.Map(0, None, Some(&mut data)).unwrap();
                let gpu = buffer.GetGPUVirtualAddress();
                (buffer, data.cast(), gpu)
            }
        }

        /// Device-local `DEFAULT`-heap UAV scratch buffer.
        fn default_uav(&self, size: u64) -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: size.max(64 << 10),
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
            // SAFETY: plain device-local buffer creation.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut buffer,
                    )
                    .unwrap();
            }
            buffer.unwrap()
        }

        fn signature(&self, kind: u32, stride: u32) -> ID3D12CommandSignature {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: stride,
                NumArgumentDescs: 1,
                pArgumentDescs: &arg,
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            // SAFETY: valid single-argument command signature description.
            unsafe {
                self.device
                    .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                    .unwrap();
            }
            sig.unwrap()
        }

        fn submit_and_wait(&mut self) {
            self.submitted += 1;
            // SAFETY: closing, executing, waiting on fence, and resetting our list.
            unsafe {
                self.list.Close().unwrap();
                let cmd: ID3D12CommandList = self.list.cast().unwrap();
                self.queue.ExecuteCommandLists(&[Some(cmd)]);
                self.queue.Signal(&self.fence, self.submitted).unwrap();
                self.fence
                    .SetEventOnCompletion(self.submitted, self.event)
                    .unwrap();
                WaitForSingleObject(self.event, INFINITE);
                self.allocator.Reset().unwrap();
                self.list.Reset(&self.allocator, None).unwrap();
            }
        }
    }

    fn compile_cs(device: &ID3D12Device, source: &str) -> windows::core::Result<Clamp> {
        let mut code: Option<ID3DBlob> = None;
        // SAFETY: source and entry names outlive `D3DCompile`.
        unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                s!("worker"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                None,
            )?;
            let code = code.unwrap();
            let bytes = std::slice::from_raw_parts(
                code.GetBufferPointer().cast::<u8>(),
                code.GetBufferSize(),
            );
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            })?;
            Ok(Clamp { root, pso })
        }
    }

    /// What raw loads through views that are not raw give past the view's
    /// end (ignored: a measurement of the card). A buffer view of 4 KiB in a
    /// buffer of 1 MiB whose every dword says where it lies: zeros past the
    /// view, or the bytes there (whatever the card has in that place).
    #[test]
    #[ignore]
    fn raw_loads_past_views() {
        let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some())
        else {
            return;
        };
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4,b0), DescriptorTable(SRV(t0,numDescriptors=8)), UAV(u0), DescriptorTable(CBV(b1,numDescriptors=8))"
cbuffer C : register(b0) { uint which; uint first; uint step; uint at; }
ByteAddressBuffer v[8] : register(t0);
struct Block { uint4 d[4096]; };
ConstantBuffer<Block> c[8] : register(b1);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID, uint g : SV_GroupIndex) {
    if (step == 0) { if (id.x == 0) o.Store(at, v[which].Load(first)); }
    else if (step == 1) { if (id.x == 0) o.Store(at, c[which].d[first / 16][(first / 4) & 3]); }
    else if (step == 16) { o.Store(at + id.x * 4, c[which].d[first / 16 + id.x][(first / 4) & 3]); }
    else { o.Store(at + id.x * 4, v[which].Load(first + id.x * step)); }
}
"#;
        let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
        let (buffer, data, _) = gpu.shared_buffer(1 << 20);
        for i in 0..(1usize << 18) {
            // SAFETY: inside the mapping.
            unsafe { data.cast::<u32>().add(i).write(0xA000_0000 | i as u32) };
        }
        let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 16);
        // SAFETY: plain heap creation, views of a live buffer.
        let heap: ID3D12DescriptorHeap = unsafe {
            gpu.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 16,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
        }
        .unwrap();
        // SAFETY: as above.
        let (cpu, table, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                heap.GetGPUDescriptorHandleForHeapStart(),
                gpu.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize,
            )
        };
        let names = [
            "raw",
            "structured 24 at 24",
            "structured 16",
            "typed u32",
            "typed u16",
            "typed 4 x u32",
            "constant buffer",
            "raw, moved to 8",
        ];
        let view =
            |i: usize, format: i32, first: u64, count: u32, stride: u32, raw: bool, null: bool| {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT(format),
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: first,
                            NumElements: count,
                            StructureByteStride: stride,
                            Flags: if raw {
                                D3D12_BUFFER_SRV_FLAG_RAW
                            } else {
                                D3D12_BUFFER_SRV_FLAG_NONE
                            },
                        },
                    },
                };
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu + i * step,
                };
                // SAFETY: a slot of our heap, a live buffer.
                unsafe {
                    gpu.device.CreateShaderResourceView(
                        if null { None } else { Some(&buffer) },
                        Some(&desc),
                        at,
                    )
                };
            };
        for base in [0, 8] {
            view(base, 39, 0, 1024, 0, true, false);
            view(base + 1, 0, 1, 170, 24, false, false);
            view(base + 2, 0, 0, 256, 16, false, false);
            view(base + 3, 42, 0, 1024, 0, false, false);
            view(base + 4, 57, 0, 2048, 0, false, false);
            view(base + 5, 3, 0, 256, 0, false, false);
            // 1,024 dwords from 0 made in a heap the card does not see, moved
            // on by 8 bytes (`descriptor::host::move_raw`), copied in.
            // SAFETY: plain heap creation, slots of live heaps.
            unsafe {
                let beside: ID3D12DescriptorHeap = gpu
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 1,
                        ..Default::default()
                    })
                    .unwrap();
                let at = beside.GetCPUDescriptorHandleForHeapStart();
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT(39),
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: 1024,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                gpu.device
                    .CreateShaderResourceView(&buffer, Some(&desc), at);
                let moved =
                    crate::descriptor::host::move_raw(at, buffer.GetGPUVirtualAddress(), 4096, 8);
                println!("the raw view was moved: {moved}");
                gpu.device.CopyDescriptorsSimple(
                    1,
                    D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: cpu + (base + 7) * step,
                    },
                    at,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                // SAFETY: a live buffer.
                BufferLocation: unsafe { buffer.GetGPUVirtualAddress() },
                SizeInBytes: 4096,
            };
            // SAFETY: a slot of our heap.
            unsafe {
                gpu.device.CreateConstantBufferView(
                    Some(&desc),
                    D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: cpu + (base + 6) * step,
                    },
                )
            };
        }
        let table2 = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: table.ptr + 8 * step as u64,
        };
        let offsets = [0u32, 4092, 4096, 4104, 8192, 65536, 524_288, (1 << 20) - 4];
        for mode in [
            "one load (uniform)",
            "a load a thread",
            "constant buffer load",
            "Constant buffer load a thread",
        ] {
            println!("{mode}:");
            for (which, name) in names.iter().enumerate() {
                // SAFETY: our open list, live buffers.
                unsafe {
                    std::ptr::write_bytes(out_ptr, 0x77, 1 << 16);
                    gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                    gpu.list.SetComputeRootSignature(&pass.root);
                    gpu.list.SetPipelineState(&pass.pso);
                    gpu.list.SetComputeRootDescriptorTable(1, table);
                    gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                    gpu.list.SetComputeRootDescriptorTable(3, table2);
                    for (k, &offset) in offsets.iter().enumerate() {
                        let step = match mode.as_bytes()[0] {
                            b'o' => 0u32,
                            b'c' => 1,
                            b'C' => 16,
                            _ => 4,
                        };
                        // (A thread's loads end at the offset.)
                        let first = if step == 4 {
                            offset.saturating_sub(63 * 4)
                        } else {
                            offset
                        };
                        let constants = [which as u32, first, step, k as u32 * 256];
                        gpu.list
                            .SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                        gpu.list.Dispatch(1, 1, 1);
                    }
                }
                gpu.submit_and_wait();
                let found: Vec<String> = offsets
                    .iter()
                    .enumerate()
                    .map(|(k, &offset)| {
                        let thread = if mode.as_bytes()[0] == b'a' {
                            (offset.min(63 * 4) / 4) as usize
                        } else {
                            0
                        };
                        // SAFETY: inside the mapping.
                        let word =
                            unsafe { out_ptr.cast::<u32>().add(k * 64 + thread).read_volatile() };
                        format!("{offset}: {word:#x}")
                    })
                    .collect();
                println!("  {name:20} {}", found.join("  "));
            }
        }
        // SAFETY: a plain query.
        println!("device: {:?}", unsafe {
            gpu.device.GetDeviceRemovedReason()
        });
    }

    /// Whether the card can read a texture's descriptor half written
    /// (ignored: a measurement of the card, `VICTORY_BENCH_S` seconds a way,
    /// 5). Two slots change between a texture of 64x64 and one of 2048x2048
    /// as fast as a thread can write them, while groups that each load the
    /// descriptor anew ask its size and read its last texel: size and texel
    /// of two textures are one descriptor half written. (Both lie in one heap
    /// that is there as a whole: a read past the small one finds memory.)
    #[test]
    #[ignore]
    fn descriptors_written_under_readers() {
        let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some())
        else {
            return;
        };
        let seconds = std::env::var("VICTORY_BENCH_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5u64);
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=1,b0), DescriptorTable(SRV(t0,numDescriptors=2,flags=DESCRIPTORS_VOLATILE)), UAV(u0)"
cbuffer C : register(b0) { uint odd; }
Texture2D<float4> t[2] : register(t0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint i : SV_GroupIndex) {
    uint w, h, n;
    uint which = (g.x + odd) & 1;
    t[which].GetDimensions(0, w, h, n);
    uint r = (uint)(t[which].Load(int3(w - 1, h - 1, 0)).x * 255.0 + 0.5);
    // 0: small, 1: large, 2: no size of the two, 3: small with another texel, 4: large with another
    uint kind = (w == 64 && h == 64) ? (r == 17 ? 0 : 3) : (w == 2048 && h == 2048) ? (r == 34 ? 1 : 4) : 2;
    if (i == 0) {
        uint was;
        o.InterlockedAdd(kind * 4, 1, was);
        if (kind > 1) { o.Store(32, w); o.Store(36, h); o.Store(40, r); }
    }
}
"#;
        let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
        let texture = |size: u64| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: size,
            Height: size as u32,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT(28),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        // SAFETY: plain creation; each texture in its own half of the heap.
        let (heap, textures) = unsafe {
            let mut heap: Option<ID3D12Heap> = None;
            gpu.device
                .CreateHeap(
                    &D3D12_HEAP_DESC {
                        SizeInBytes: 64 << 20,
                        Properties: D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        Alignment: 0,
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                    },
                    &mut heap,
                )
                .unwrap();
            let heap = heap.unwrap();
            let textures = [(0u64, 64u64), (32 << 20, 2048)].map(|(at, size)| {
                let mut made: Option<ID3D12Resource> = None;
                gpu.device
                    .CreatePlacedResource(
                        &heap,
                        at,
                        &texture(size),
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut made,
                    )
                    .unwrap();
                made.unwrap()
            });
            (heap, textures)
        };
        // Fill them: 17 and 34 in every byte.
        for (texture, (size, byte)) in textures.iter().zip([(64u32, 17u8), (2048, 34)]) {
            let pitch = size * 4;
            let (from, data, _) = gpu.shared_buffer(u64::from(pitch) * u64::from(size));
            // SAFETY: the mapping holds the bytes; an open list, live resources.
            unsafe {
                std::ptr::write_bytes(data, byte, (pitch * size) as usize);
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&from),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT(28),
                                Width: size,
                                Height: size,
                                Depth: 1,
                                RowPitch: pitch,
                            },
                        },
                    },
                };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                gpu.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                gpu.list.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                )]);
            }
            gpu.submit_and_wait();
        }
        let view_heap = |visible: bool| -> ID3D12DescriptorHeap {
            // SAFETY: plain heap creation.
            unsafe {
                gpu.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 4,
                        Flags: if visible {
                            D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
                        } else {
                            D3D12_DESCRIPTOR_HEAP_FLAG_NONE
                        },
                        NodeMask: 0,
                    })
            }
            .unwrap()
        };
        let (shown, kept) = (view_heap(true), view_heap(false));
        // SAFETY: live heaps.
        let (to, from, step) = unsafe {
            (
                shown.GetCPUDescriptorHandleForHeapStart().ptr,
                kept.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize,
            )
        };
        let at = |base: usize, i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: base + i * step,
        };
        for (i, texture) in textures.iter().enumerate() {
            // SAFETY: slots of our heaps, live textures.
            unsafe {
                gpu.device
                    .CreateShaderResourceView(texture, None, at(from, i));
                gpu.device
                    .CreateShaderResourceView(texture, None, at(to, i));
            }
        }
        let bytes = |base: usize, i: usize| {
            // SAFETY: a heap's handle; what it points at is read if it is memory.
            let mut out = vec![0u8; step];
            crate::host::read_into((base + i * step) as *const u8, &mut out).then_some(out)
        };
        println!(
            "step {step}, the heaps' handles point at {:#x} and {:#x} (shown, kept)",
            to, from
        );
        for i in 0..2 {
            println!("  shown {i}: {:02x?}", bytes(to, i));
            println!("  kept  {i}: {:02x?}", bytes(from, i));
        }
        let same = bytes(to, 0).is_some()
            && bytes(to, 0) == bytes(from, 0)
            && bytes(to, 1) == bytes(from, 1);
        println!("the shown heap's memory is the descriptors' own bytes: {same}");
        let images = [bytes(from, 0), bytes(from, 1)];
        // SAFETY: a live heap.
        let table = unsafe { shown.GetGPUDescriptorHandleForHeapStart() };
        for way in [
            "view creation",
            "copies from a CPU heap",
            "one 32 byte store",
        ] {
            if way.starts_with("one") && !(same && step == 32) {
                continue;
            }
            let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
            // SAFETY: the mapping.
            unsafe { std::ptr::write_bytes(out_ptr, 0, 1 << 12) };
            let stop = std::sync::atomic::AtomicBool::new(false);
            let writes = std::sync::atomic::AtomicU64::new(0);
            std::thread::scope(|scope| {
                let device = gpu.device.clone();
                let (stop, writes, textures, images) = (&stop, &writes, &textures, &images);
                scope.spawn(move || {
                    let mut k = 0usize;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for slot in 0..2 {
                            let which = (k + slot) & 1;
                            // SAFETY: slots of our heaps, live textures.
                            unsafe {
                                match way.as_bytes()[0] {
                                    b'v' => device.CreateShaderResourceView(
                                        &textures[which],
                                        None,
                                        at(to, slot),
                                    ),
                                    b'c' => device.CopyDescriptorsSimple(
                                        1,
                                        at(to, slot),
                                        at(from, which),
                                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                                    ),
                                    _ => {
                                        store32(to + slot * step, images[which].as_deref().unwrap())
                                    }
                                }
                            }
                        }
                        k += 1;
                        writes.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
                    }
                });
                let started = crate::clock::Instant::now();
                let mut odd = 0u32;
                while started.elapsed().as_secs() < seconds {
                    // SAFETY: our open list, live objects.
                    unsafe {
                        gpu.list.SetDescriptorHeaps(&[Some(shown.clone())]);
                        gpu.list.SetComputeRootSignature(&pass.root);
                        gpu.list.SetPipelineState(&pass.pso);
                        gpu.list.SetComputeRootDescriptorTable(1, table);
                        gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                        for _ in 0..8 {
                            gpu.list
                                .SetComputeRoot32BitConstants(0, 1, (&raw const odd).cast(), 0);
                            gpu.list.Dispatch(65_535, 1, 1);
                            odd += 1;
                        }
                    }
                    gpu.submit_and_wait();
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            // SAFETY: the mapping, the card is done.
            let found: Vec<u32> = (0..11)
                .map(|i| unsafe { out_ptr.cast::<u32>().add(i).read_volatile() })
                .collect();
            println!(
                "{way}: {} writes; groups that saw the small texture {}, the large {}; no size of the two {}, the small size with another texel {}, the large size with another texel {}; the last such: {}x{} texel {}",
                writes.load(std::sync::atomic::Ordering::Relaxed),
                found[0],
                found[1],
                found[2],
                found[3],
                found[4],
                found[8],
                found[9],
                found[10]
            );
            // SAFETY: a plain query.
            println!("  device: {:?}", unsafe {
                gpu.device.GetDeviceRemovedReason()
            });
        }
        drop(heap);
    }

    /// 32 bytes to `to` (32 byte aligned) in one store, then a fence.
    ///
    /// # Safety
    /// `to` is 32 bytes of memory that may be written.
    unsafe fn store32(to: usize, bytes: &[u8]) {
        #[target_feature(enable = "avx")]
        unsafe fn store(to: usize, bytes: *const u8) {
            use std::arch::x86_64::*;
            // SAFETY: the caller's.
            unsafe {
                _mm256_stream_si256(to as *mut __m256i, _mm256_loadu_si256(bytes.cast()));
                _mm_sfence();
            }
        }
        assert!(std::is_x86_feature_detected!("avx") && bytes.len() == 32 && to.is_multiple_of(32));
        // SAFETY: asked for above; the caller's memory.
        unsafe { store(to, bytes.as_ptr()) }
    }

    /// What a texture read in another dimension than its view's gives
    /// (ignored: a measurement of the card): a view of a small 2D texture
    /// read as an array, a volume and a cube, and a small volume read as 2D,
    /// far out. The texture lies at the start of a heap whose other megabytes
    /// hold other bytes: a texel of those is a read past the texture.
    #[test]
    #[ignore]
    fn textures_read_in_another_dimension() {
        let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some())
        else {
            return;
        };
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=2,b0), DescriptorTable(SRV(t0,numDescriptors=4,flags=DESCRIPTORS_VOLATILE)), UAV(u0), StaticSampler(s0,filter=FILTER_MIN_MAG_MIP_POINT,addressU=TEXTURE_ADDRESS_WRAP,addressV=TEXTURE_ADDRESS_WRAP,addressW=TEXTURE_ADDRESS_WRAP)"
cbuffer C : register(b0) { uint how; uint far; }
Texture2D<float4> flat_ : register(t0);
Texture2DArray<float4> layers : register(t1);
Texture3D<float4> volume : register(t2);
TextureCubeArray<float4> cube : register(t3);
SamplerState s : register(s0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 t : SV_DispatchThreadID) {
    uint2 at = uint2(t.x & 7, t.x >> 3);
    float4 c = 0;
    if (how == 0) c = flat_.Load(int3(at, 0));
    if (how == 1) c = layers.Load(int4(at, far, 0));
    if (how == 2) c = volume.Load(int4(at, far, 0));
    if (how == 3) c = layers.SampleLevel(s, float3((at + 0.5) / 64, far), 0);
    if (how == 4) c = volume.SampleLevel(s, float3((at + 0.5) / 64, (far + 0.5) / 4096.0), 0);
    if (how == 5) c = cube.SampleLevel(s, float4(1, (at + 0.5) / 64, far), 0);
    if (how == 6) c = flat_.Load(int3(at, far));
    uint r = (uint)(c.x * 255.0 + 0.5), was;
    // the texture's own bytes, zeros, anything else
    o.InterlockedAdd(r == 17 ? 0 : r == 0 ? 4 : 8, 1, was);
    if (r != 17 && r != 0) o.Store(12, r);
}
"#;
        let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
        // SAFETY: plain creation, each thing in its own part of the heap.
        let (_heap, small) = unsafe {
            let mut heap: Option<ID3D12Heap> = None;
            gpu.device
                .CreateHeap(
                    &D3D12_HEAP_DESC {
                        SizeInBytes: 256 << 20,
                        Properties: D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        Alignment: 0,
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                    },
                    &mut heap,
                )
                .unwrap();
            let heap = heap.unwrap();
            let place = |at: u64, size: u64| {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: size,
                    Height: size as u32,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT(28),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                };
                let mut made: Option<ID3D12Resource> = None;
                gpu.device
                    .CreatePlacedResource(
                        &heap,
                        at,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut made,
                    )
                    .unwrap();
                made.unwrap()
            };
            let small = place(0, 64);
            // The rest: 34 in every byte.
            let mut fill: Vec<(ID3D12Resource, u32, u8)> = vec![(small.clone(), 64, 17)];
            for k in 0..15u64 {
                fill.push((place((1 + k) << 24, 2048), 2048, 34));
            }
            for k in 1..16u64 {
                fill.push((place(k << 20, 512), 512, 34));
            }
            for (texture, size, byte) in fill {
                let pitch = size * 4;
                let (from, data, _) = gpu.shared_buffer(u64::from(pitch) * u64::from(size));
                std::ptr::write_bytes(data, byte, (pitch * size) as usize);
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&from),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT(28),
                                Width: size,
                                Height: size,
                                Depth: 1,
                                RowPitch: pitch,
                            },
                        },
                    },
                };
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                gpu.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                gpu.list.ResourceBarrier(&[crate::host::transition(
                    &texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                )]);
                gpu.submit_and_wait();
            }
            (heap, small)
        };
        // SAFETY: plain heap creation; slots of it, a live texture.
        let heap: ID3D12DescriptorHeap = unsafe {
            let heap: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 4,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            let step = gpu
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            for i in 0..4 {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + i * step,
                };
                // A 2D view of the small texture in every slot.
                gpu.device.CreateShaderResourceView(&small, None, at);
            }
            heap
        };
        for (how, name) in [
            "2D",
            "array, loaded",
            "volume, loaded",
            "array, sampled",
            "volume, sampled",
            "cube array",
            "2D, a level it has not",
        ]
        .iter()
        .enumerate()
        {
            for far in [0u32, 1, 7, 63, 1000, 4000] {
                let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
                // SAFETY: the mapping; our open list, live objects.
                unsafe {
                    std::ptr::write_bytes(out_ptr, 0, 1 << 12);
                    gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                    gpu.list.SetComputeRootSignature(&pass.root);
                    gpu.list.SetPipelineState(&pass.pso);
                    gpu.list.SetComputeRoot32BitConstants(
                        0,
                        2,
                        [how as u32, far].as_ptr().cast(),
                        0,
                    );
                    gpu.list.SetComputeRootDescriptorTable(
                        1,
                        heap.GetGPUDescriptorHandleForHeapStart(),
                    );
                    gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                    gpu.list.Dispatch(1, 1, 1);
                }
                gpu.submit_and_wait();
                // SAFETY: the mapping, the card is done.
                let found: Vec<u32> = (0..4)
                    .map(|i| unsafe { out_ptr.cast::<u32>().add(i).read_volatile() })
                    .collect();
                println!(
                    "{name} at {far}: its own texels {}, zeros {}, others {} (the last {})",
                    found[0], found[1], found[2], found[3]
                );
            }
        }
        // SAFETY: a plain query.
        println!("device: {:?}", unsafe {
            gpu.device.GetDeviceRemovedReason()
        });
    }

    /// Loads far outside their views (ignored: it may lose the device, and
    /// says which way did): raw, typed, constant and texture loads at the
    /// ends of 32 bits, uniform and per lane, and samples at coordinates,
    /// levels and gradients that are no numbers. Each way is a submission of
    /// its own.
    #[test]
    #[ignore]
    fn loads_far_outside_views() {
        let Some(mut gpu) = WarpHarness::on(std::env::var_os("VICTORY_BENCH_WARP").is_some())
        else {
            return;
        };
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4,b0), DescriptorTable(SRV(t0,numDescriptors=4),CBV(b1)), UAV(u0), StaticSampler(s0,filter=FILTER_MIN_MAG_MIP_LINEAR,addressU=TEXTURE_ADDRESS_WRAP,addressV=TEXTURE_ADDRESS_WRAP)"
cbuffer C : register(b0) { uint how; uint far; uint lane; uint out_at; }
ByteAddressBuffer raw : register(t0);
Buffer<float4> typed : register(t1);
Texture2D<float4> tex : register(t2);
struct Block { uint4 d[4096]; };
ConstantBuffer<Block> block : register(b1);
SamplerState s : register(s0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 t : SV_DispatchThreadID) {
    uint at = far + t.x * lane * 4;
    float4 c = 0;
    if (how == 0) c = asfloat(raw.Load4(at));
    if (how == 1) c = asfloat(raw.Load(at + 4092));
    if (how == 2) c = typed.Load(at);
    if (how == 3) c = asfloat(block.d[at]);
    if (how == 4) c = tex.Load(int3(at, 0, 0));
    if (how == 5) c = tex.Load(int3(0, 0, at));
    if (how == 6) c = tex.SampleLevel(s, asfloat(uint2(at, at)), 0);
    if (how == 7) c = tex.SampleLevel(s, float2(0.5, 0.5), asfloat(at));
    if (how == 8) c = tex.SampleGrad(s, float2(0.5, 0.5), asfloat(at).xx, asfloat(at).xx);
    uint was;
    o.InterlockedAdd(any(asuint(c) != 0) ? 4 : 0, 1, was);
}
"#;
        let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
        let (buffer, data, gpu_at) = gpu.shared_buffer(1 << 16);
        // SAFETY: the mapping.
        unsafe { std::ptr::write_bytes(data, 0x3f, 1 << 16) };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 7,
            Format: DXGI_FORMAT(28),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        // SAFETY: plain creation; slots of our heap, live objects.
        let (_texture, heap) = unsafe {
            let mut made: Option<ID3D12Resource> = None;
            gpu.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    None,
                    &mut made,
                )
                .unwrap();
            let texture = made.unwrap();
            let heap: ID3D12DescriptorHeap = gpu
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 5,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            let step = gpu
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + i * step,
            };
            for (i, format, count, flags) in [
                (0, 39, 1024, D3D12_BUFFER_SRV_FLAG_RAW),
                (1, 2, 256, D3D12_BUFFER_SRV_FLAG_NONE),
            ] {
                let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT(format),
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: count,
                            StructureByteStride: 0,
                            Flags: flags,
                        },
                    },
                };
                gpu.device
                    .CreateShaderResourceView(&buffer, Some(&view), at(i));
            }
            gpu.device.CreateShaderResourceView(&texture, None, at(2));
            gpu.device.CreateShaderResourceView(&texture, None, at(3));
            gpu.device.CreateConstantBufferView(
                Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC {
                    BufferLocation: gpu_at,
                    SizeInBytes: 4096,
                }),
                at(4),
            );
            (texture, heap)
        };
        let names = [
            "raw, 4 dwords",
            "raw, offset added",
            "typed",
            "constant buffer",
            "texel",
            "level of a texel",
            "sample",
            "level of a sample",
            "gradients of a sample",
        ];
        for (how, name) in names.iter().enumerate() {
            for far in [
                0u32,
                0x1000,
                0x7fff_fff0,
                0x8000_0000,
                0xffff_f000,
                0xffff_fff0,
                0xffff_fffc,
                0x7fc0_0000,
                0x7f80_0000,
                0xff80_0000,
                0x7f7f_ffff,
            ] {
                for lane in [0u32, 1] {
                    let (_out, out_ptr, out_gpu) = gpu.shared_buffer(1 << 12);
                    // SAFETY: the mapping; our open list, live objects.
                    unsafe {
                        std::ptr::write_bytes(out_ptr, 0, 1 << 12);
                        gpu.list.SetDescriptorHeaps(&[Some(heap.clone())]);
                        gpu.list.SetComputeRootSignature(&pass.root);
                        gpu.list.SetPipelineState(&pass.pso);
                        gpu.list.SetComputeRoot32BitConstants(
                            0,
                            4,
                            [how as u32, far, lane, 0].as_ptr().cast(),
                            0,
                        );
                        gpu.list.SetComputeRootDescriptorTable(
                            1,
                            heap.GetGPUDescriptorHandleForHeapStart(),
                        );
                        gpu.list.SetComputeRootUnorderedAccessView(2, out_gpu);
                        gpu.list.Dispatch(1, 1, 1);
                        // (Not `submit_and_wait`, which expects to go on.)
                        gpu.list.Close().unwrap();
                        gpu.submitted += 1;
                        let cmd: ID3D12CommandList = gpu.list.cast().unwrap();
                        gpu.queue.ExecuteCommandLists(&[Some(cmd)]);
                        let _ = gpu.queue.Signal(&gpu.fence, gpu.submitted);
                        let _ = gpu.fence.SetEventOnCompletion(gpu.submitted, gpu.event);
                        WaitForSingleObject(gpu.event, 8_000);
                    }
                    // SAFETY: the mapping; plain queries.
                    let (zeros, others, device) = unsafe {
                        (
                            out_ptr.cast::<u32>().read_volatile(),
                            out_ptr.cast::<u32>().add(1).read_volatile(),
                            gpu.device.GetDeviceRemovedReason(),
                        )
                    };
                    println!(
                        "{name} at {far:#x}, lanes {lane}: zeros {zeros}, others {others}{}",
                        if device.is_ok() { "" } else { " DEVICE LOST" }
                    );
                    if device.is_err() {
                        return;
                    }
                    // SAFETY: the card is done with them.
                    unsafe {
                        gpu.allocator.Reset().unwrap();
                        gpu.list.Reset(&gpu.allocator, None).unwrap();
                    }
                }
            }
        }
    }

    /// Whether lists on the card may read a texture of a block made after
    /// they were sent, through a slot they read by index (ignored: a
    /// measurement that loses the device, so each way runs in a process of
    /// its own; `VICTORY_BENCH_S` seconds a way, 30; `VICTORY_BENCH_N` runs of
    /// each, 3). Threads (`VICTORY_BENCH_THREADS`, 4) make blocks of 64 MiB, a texture in each and its
    /// view, and copies the view into a slot; long dispatches that read all
    /// the slots are always on the card.
    #[test]
    #[ignore]
    fn new_blocks_under_readers() {
        if let Ok(way) = std::env::var("VICTORY_BLOCK_WAY") {
            return new_blocks(&way);
        }
        let times: u32 = std::env::var("VICTORY_BENCH_N")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let seconds = std::env::var("VICTORY_BENCH_S").unwrap_or_else(|_| "30".into());
        // "never": never resident, what must lose the device. "fresh-": no
        // block goes (280 of them, 18 GB), so each has addresses no block had.
        for way in [
            "fresh-made",
            "fresh-waited",
            "fresh-enqueued",
            "made",
            "waited",
            "enqueued",
            "never",
        ] {
            let fresh = way.starts_with("fresh-");
            for n in 0..if way == "never" {
                1
            } else if fresh {
                times * 5
            } else {
                times
            } {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "indirect::tests::new_blocks_under_readers",
                        "--exact",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env("VICTORY_BLOCK_WAY", way)
                    .env("VICTORY_BENCH_S", if fresh { "3" } else { &seconds })
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                let said = |what: &str| {
                    text.lines()
                        .find(|l| l.contains(what))
                        .unwrap_or("(nothing said)")
                        .trim()
                        .to_owned()
                };
                println!(
                    "{way}, run {n}: {}; {} (exit {:?})",
                    said("dispatches a"),
                    said("blocks,"),
                    out.status.code()
                );
            }
        }
    }

    fn new_blocks(way: &str) {
        let Some(gpu) = WarpHarness::on(false) else {
            println!("no card: 0 blocks,");
            return;
        };
        let (way, fresh) = match way.strip_prefix("fresh-") {
            Some(way) => (way, true),
            None => (way, false),
        };
        const SLOTS: usize = 64;
        const BLOCK: u64 = 64 << 20;
        let seconds = std::env::var("VICTORY_BENCH_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30u64);
        const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0,numDescriptors=64,flags=DESCRIPTORS_VOLATILE|DATA_VOLATILE)), UAV(u0)"
Texture2D<float4> t[64] : register(t0);
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint i : SV_GroupIndex) {
    uint which = g.x & 63;
    float4 c = 0;
    for (uint k = 0; k < 8; k++)
        c += t[(which + k * 8) & 63].Load(int3((i + k * 13) & 127, (g.y + k * 29) & 255, 0));
    if (c.x < -1) o.Store(0, 1);
}
"#;
        let pass = compile_cs(&gpu.device, SOURCE).expect("the pass must compile");
        // SAFETY: plain heap creation.
        let heap = |visible: bool, n: u32| -> ID3D12DescriptorHeap {
            unsafe {
                gpu.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: n,
                        Flags: if visible {
                            D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
                        } else {
                            D3D12_DESCRIPTOR_HEAP_FLAG_NONE
                        },
                        NodeMask: 0,
                    })
            }
            .unwrap()
        };
        let (shown, beside) = (heap(true, SLOTS as u32), heap(false, 65));
        // SAFETY: live heaps.
        let (to, from, step) = unsafe {
            (
                shown.GetCPUDescriptorHandleForHeapStart().ptr,
                beside.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize,
            )
        };
        let null = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(28),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        let slot = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: to + i * step };
        let own = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: from + i * step,
        };
        // SAFETY: slots of our heaps.
        unsafe {
            gpu.device
                .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&null), own(0));
            for i in 0..SLOTS {
                gpu.device.CopyDescriptorsSimple(
                    1,
                    slot(i),
                    own(0),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        }
        let (_out, _, out_gpu) = gpu.shared_buffer(1 << 12);
        // SAFETY: a live heap.
        let table = unsafe { shown.GetGPUDescriptorHandleForHeapStart() };
        let list = |dispatches: u32| -> (ID3D12CommandAllocator, ID3D12GraphicsCommandList) {
            // SAFETY: plain creation and recording.
            unsafe {
                let allocator: ID3D12CommandAllocator = gpu
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                let list: ID3D12GraphicsCommandList = gpu
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .unwrap();
                list.SetDescriptorHeaps(&[Some(shown.clone())]);
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootDescriptorTable(0, table);
                list.SetComputeRootUnorderedAccessView(1, out_gpu);
                for _ in 0..dispatches {
                    list.Dispatch(1024, 64, 1);
                }
                list.Close().unwrap();
                (allocator, list)
            }
        };
        // Lists of some 5 ms, always five sent: some run while a slot changes.
        let mut sent = 0u64;
        let mut dispatches = 8;
        let ms = loop {
            let one = list(dispatches);
            let began = crate::clock::Instant::now();
            // SAFETY: a closed list of ours; waited for.
            unsafe {
                gpu.queue
                    .ExecuteCommandLists(&[Some(one.1.cast().unwrap())]);
                sent += 1;
                gpu.queue.Signal(&gpu.fence, sent).unwrap();
                let _ = gpu.fence.SetEventOnCompletion(sent, gpu.event);
                WaitForSingleObject(gpu.event, 10_000);
            }
            let ms = began.elapsed().as_secs_f64() * 1e3;
            if ms >= 4.0 || dispatches >= 1 << 14 {
                break ms;
            }
            dispatches *= 2;
        };
        println!("{dispatches} dispatches a list, {ms:.1} ms each");
        let lists: Vec<_> = (0..6).map(|_| list(dispatches)).collect();
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        let sent = AtomicU64::new(sent);
        let stop = AtomicBool::new(false);
        // Blocks; microseconds making a block, the longest; waiting, the longest.
        let counts: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
        let threads: usize = std::env::var("VICTORY_BENCH_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        let started = crate::clock::Instant::now();
        let lost = std::thread::scope(|scope| {
            for thread in 0..threads {
                let (device, fence) = (gpu.device.clone(), gpu.fence.clone());
                let (sent, stop, counts) = (&sent, &stop, &counts);
                scope.spawn(move || {
                    // Slots of its own, and a staged view of its own.
                    let mine = SLOTS / threads;
                    let slot = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: to + (thread * mine + i) * step,
                    };
                    let own = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: from + i * step,
                    };
                    let wait = way != "made";
                    let mut alive: Vec<(ID3D12Heap, ID3D12Resource)> = Vec::new();
                    let mut n = 0u64;
                    while !stop.load(SeqCst) {
                        // SAFETY: plain creation; slots of our heaps, this thread's.
                        unsafe {
                            let mut block: Option<ID3D12Heap> = None;
                            let flags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES
                                | if wait {
                                    D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
                                } else {
                                    D3D12_HEAP_FLAG_NONE
                                };
                            let heap = D3D12_HEAP_DESC {
                                SizeInBytes: BLOCK,
                                Properties: D3D12_HEAP_PROPERTIES {
                                    Type: D3D12_HEAP_TYPE_DEFAULT,
                                    ..Default::default()
                                },
                                Alignment: 0,
                                Flags: flags,
                            };
                            let began = crate::clock::Instant::now();
                            if device.CreateHeap(&heap, &mut block).is_err() {
                                break;
                            }
                            let us = began.elapsed().as_micros() as u64;
                            counts[1].fetch_add(us, SeqCst);
                            counts[2].fetch_max(us, SeqCst);
                            let block = block.unwrap();
                            let pageable: ID3D12Pageable = block.cast().unwrap();
                            let began = crate::clock::Instant::now();
                            if way == "waited"
                                && device.MakeResident(&[Some(pageable.clone())]).is_err()
                            {
                                break;
                            }
                            if way == "enqueued" {
                                let device: ID3D12Device3 = device.cast().unwrap();
                                let paged: ID3D12Fence =
                                    device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                                let asked = device.EnqueueMakeResident(
                                    D3D12_RESIDENCY_FLAG_NONE,
                                    &[Some(pageable)],
                                    &paged,
                                    1,
                                );
                                if asked.is_err() {
                                    break;
                                }
                                while paged.GetCompletedValue() < 1 {
                                    std::hint::spin_loop();
                                }
                            }
                            let us = began.elapsed().as_micros() as u64;
                            counts[3].fetch_add(us, SeqCst);
                            counts[4].fetch_max(us, SeqCst);
                            let desc = D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                                Width: 128,
                                Height: 256,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                Format: DXGI_FORMAT(28),
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                ..Default::default()
                            };
                            let mut texture: Option<ID3D12Resource> = None;
                            // Somewhere in the block, as the pool's pieces are.
                            let at = (n * 7 % 900) << 16;
                            if device
                                .CreatePlacedResource(
                                    &block,
                                    at,
                                    &desc,
                                    D3D12_RESOURCE_STATE_COMMON,
                                    None,
                                    &mut texture,
                                )
                                .is_err()
                            {
                                break;
                            }
                            let texture = texture.unwrap();
                            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
                            device.CreateShaderResourceView(&texture, None, own(1 + thread));
                            device.CopyDescriptorsSimple(
                                1,
                                slot(n as usize % mine),
                                own(1 + thread),
                                kind,
                            );
                            alive.push((block, texture));
                            n += 1;
                            counts[0].fetch_add(1, SeqCst);
                            if fresh {
                                if alive.len() >= 280 / threads {
                                    break;
                                }
                            } else if alive.len() >= 24 {
                                // Nothing shows or reads them any more when they go.
                                for i in 0..mine {
                                    device.CopyDescriptorsSimple(1, slot(i), own(0), kind);
                                }
                                let until = sent.load(SeqCst) + 1;
                                while fence.GetCompletedValue() < until && !stop.load(SeqCst) {
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                                if fence.GetCompletedValue() < until {
                                    break;
                                }
                                alive.clear();
                            }
                        }
                    }
                    // The lists sent last may read them: the process goes next.
                    std::mem::forget(alive);
                });
            }
            let lost = loop {
                // SAFETY: closed lists of ours, each run again only when it has run.
                unsafe {
                    let done = gpu.fence.GetCompletedValue();
                    if done == u64::MAX || gpu.device.GetDeviceRemovedReason().is_err() {
                        break true;
                    }
                    while sent.load(SeqCst) < done + 5 {
                        let n = sent.load(SeqCst);
                        let list: ID3D12CommandList = lists[(n % 6) as usize].1.cast().unwrap();
                        gpu.queue.ExecuteCommandLists(&[Some(list)]);
                        let _ = gpu.queue.Signal(&gpu.fence, n + 1);
                        sent.store(n + 1, SeqCst);
                    }
                }
                if started.elapsed().as_secs() >= seconds {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_micros(300));
            };
            stop.store(true, SeqCst);
            lost
        });
        let sent = sent.into_inner();
        let counts = counts.map(|c| c.into_inner());
        let blocks = counts[0];
        // SAFETY: a plain query.
        let reason = unsafe { gpu.device.GetDeviceRemovedReason() };
        println!(
            "{blocks} blocks, {sent} lists in {:.1} s; making {:.0} us a block, the longest {}; waiting {:.0} us, the longest {}; {}",
            started.elapsed().as_secs_f64(),
            counts[1] as f64 / blocks.max(1) as f64,
            counts[2],
            counts[3] as f64 / blocks.max(1) as f64,
            counts[4],
            if lost {
                format!("LOST: {reason:?}")
            } else {
                "the device lives".to_owned()
            }
        );
        if !lost {
            // SAFETY: waits for what was sent.
            unsafe {
                let _ = gpu.fence.SetEventOnCompletion(sent, gpu.event);
                WaitForSingleObject(gpu.event, 10_000);
            }
        }
    }

    /// The clamp compiles with the system's compiler and the host takes it.
    #[test]
    fn argument_clamp_builds() {
        if super::host().is_none() {
            return; // no host GPU here
        }
        assert!(super::clamp().is_some());
    }

    #[test]
    fn rejects_unaligned_or_undersized_layouts() {
        assert_eq!(validate_layout((0, 16, 4), 0, None), Some(64));
        assert_eq!(validate_layout((1, 20, 4), 64, Some(128)), Some(80));
        assert_eq!(validate_layout((2, 12, 0), 0, Some(0)), Some(0));
        assert_eq!(validate_layout((10, 16, 2), 8, None), Some(32));
        // Undersized strides for each kind.
        assert_eq!(validate_layout((0, 12, 1), 0, None), None);
        assert_eq!(validate_layout((1, 16, 1), 0, None), None);
        assert_eq!(validate_layout((2, 8, 1), 0, None), None);
        assert_eq!(validate_layout((10, 8, 1), 0, None), None);
        // Unknown kind.
        assert_eq!(validate_layout((3, 16, 1), 0, None), None);
        // Unaligned stride, source offset, or count offset.
        assert_eq!(validate_layout((0, 18, 1), 0, None), None);
        assert_eq!(validate_layout((0, 16, 1), 2, None), None);
        assert_eq!(validate_layout((0, 16, 1), 0, Some(6)), None);
        // Total byte size exceeding 32-bit ByteAddressBuffer indexing.
        assert_eq!(validate_layout((1, 20, u32::MAX), 0, None), None);
    }

    /// WARP D3D12 execution test proving:
    /// (a) `countBuffer` with a small count (`3`) and `4,093` garbage tail slots
    ///     (`max = 4096`) does NOT blow `BUDGET` or zero valid dispatches in
    ///     this or subsequent `ExecuteIndirect` calls in the same list,
    /// (b) `src_args` (and `count_buf`) are NOT mutated in-place, and
    /// (c) full `stride` bytes (`stride = 24` > `12`) are copied for active
    ///     records into `dst_args` at offset `0`.
    #[test]
    fn warp_count_buffer_ignores_garbage_tail_and_preserves_source() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        const KIND_DISPATCH: u32 = 2;
        const STRIDE: u32 = 24; // 6 dwords: 3 dispatch group counts + 3 extra payload dwords
        const MAX: u32 = 4096;
        const ARGS_OFFSET: usize = 64; // non-zero offset with sentinel prefix
        const COUNT_OFFSET_1: usize = 128;
        const COUNT_OFFSET_2: usize = 192;

        let src_bytes = ARGS_OFFSET + (STRIDE as usize) * (MAX as usize) + 64;
        let (src_buf, src_ptr, _) = warp.shared_buffer(src_bytes as u64);
        let (count_buf, count_ptr, _) = warp.shared_buffer(512);
        let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (_hits_buf, hits_ptr, hits_gpu) = warp.shared_buffer(256);
        let (readback_buf, readback_ptr, _) = warp.shared_buffer((STRIDE * 8) as u64);
        let dst_buf = warp.default_uav(u64::from(STRIDE) * u64::from(MAX));
        let sig = warp.signature(KIND_DISPATCH, STRIDE);

        // Fill the entire source buffer with non-zero sentinel bytes, then
        // populate 3 valid records at `ARGS_OFFSET` and 4,093 huge garbage
        // records in `3..MAX` that would exhaust `BUDGET` ~2,000x over if read.
        let mut initial_src = vec![0xA5u8; src_bytes];
        let write_record = |buf: &mut [u8], idx: usize, words: [u32; 6]| {
            let base = ARGS_OFFSET + idx * (STRIDE as usize);
            for (w, val) in words.into_iter().enumerate() {
                buf[base + w * 4..base + (w + 1) * 4].copy_from_slice(&val.to_le_bytes());
            }
        };
        write_record(
            &mut initial_src,
            0,
            [3, 2, 1, 0x1111_2222, 0x3333_4444, 0x5555_6666],
        );
        write_record(
            &mut initial_src,
            1,
            [5, 1, 1, 0x7777_8888, 0x9999_AAAA, 0xBBBB_CCCC],
        );
        // Record 2 exceeds what any card runs in X -> clamped to (65535, 1, 1).
        write_record(
            &mut initial_src,
            2,
            [(1 << 20) + 1, 1, 1, 0xDDDD_EEEE, 0xFFFF_0001, 0x0123_4567],
        );
        for slot in 3..MAX as usize {
            // Each garbage slot would clamp to 65535 * 16 * 1 = 1,048,560 groups
            // (`cost = 67,107,840 ~= BUDGET / 2`), exhausting `BUDGET` immediately!
            write_record(
                &mut initial_src,
                slot,
                [0xFFFF_FFFF, 16, 1, 0xDEAD_BEEF, 0xBAD0_C0DE, slot as u32],
            );
        }

        // Second indirect call's source records (at offset 0 of a second buffer,
        // or later in `count_buf`): put 2 active records + garbage tail in a
        // second range to run back-to-back in the SAME command list.
        let mut initial_count = vec![0x5Au8; 512];
        initial_count[COUNT_OFFSET_1..COUNT_OFFSET_1 + 4].copy_from_slice(&3u32.to_le_bytes());
        initial_count[COUNT_OFFSET_2..COUNT_OFFSET_2 + 4].copy_from_slice(&2u32.to_le_bytes());

        // SAFETY: buffers are mapped with exact capacities above.
        unsafe {
            std::ptr::copy_nonoverlapping(initial_src.as_ptr(), src_ptr, src_bytes);
            std::ptr::copy_nonoverlapping(initial_count.as_ptr(), count_ptr, 512);
            (budget_ptr as *mut u32).write_volatile(0);
            (hits_ptr as *mut u32).write_volatile(0);
            std::ptr::write_bytes(readback_ptr, 0, (STRIDE * 8) as usize);
        }

        // Record Call #1 (`eff_count = 3` out of `MAX = 4096`), copy the first
        // 5 records of `dst_buf` out for inspection, then record Call #2
        // (`eff_count = 2` out of `MAX = 4096`) reusing `dst_buf` in the same list!
        assert!(record_clamp_as(
            &warp.clamp,
            &warp.list,
            (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
            budget_gpu,
            (&src_buf, ARGS_OFFSET as u64),
            Some((&count_buf, COUNT_OFFSET_1 as u64)),
            (KIND_DISPATCH, STRIDE, MAX),
            false,
        ));
        // SAFETY: open command list, valid worker PSO/root and buffers.
        unsafe {
            warp.list.SetComputeRootSignature(&warp.worker.root);
            warp.list.SetPipelineState(&warp.worker.pso);
            warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            warp.list.ExecuteIndirect(
                &sig,
                MAX,
                &dst_buf,
                0,
                Some(&count_buf),
                COUNT_OFFSET_1 as u64,
            );
        }

        // Snapshot `dst_buf` after Call #1 (copy 5 * STRIDE bytes, then leave
        // `dst_buf` readable as arguments again, as the clamp left it).
        // SAFETY: open command list; the clamp left `dst_buf` in `INDIRECT_ARGUMENT`.
        unsafe {
            warp.list.ResourceBarrier(&[transition(
                &dst_buf,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            warp.list
                .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, u64::from(STRIDE * 5));
            warp.list.ResourceBarrier(&[transition(
                &dst_buf,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            )]);
        }

        // Call #2 in the SAME command list (`eff_count = 2` -> records 0 and 1:
        // 6 + 5 = 11 groups). Would run empty if Call #1's tail blew `BUDGET`!
        // The scratch buffer goes straight from arguments back to unordered
        // access.
        assert!(record_clamp_as(
            &warp.clamp,
            &warp.list,
            (&dst_buf, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
            budget_gpu,
            (&src_buf, ARGS_OFFSET as u64),
            Some((&count_buf, COUNT_OFFSET_2 as u64)),
            (KIND_DISPATCH, STRIDE, MAX),
            false,
        ));
        // SAFETY: open command list, valid worker PSO/root and buffers.
        unsafe {
            warp.list.SetComputeRootSignature(&warp.worker.root);
            warp.list.SetPipelineState(&warp.worker.pso);
            warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            warp.list.ExecuteIndirect(
                &sig,
                MAX,
                &dst_buf,
                0,
                Some(&count_buf),
                COUNT_OFFSET_2 as u64,
            );
        }

        warp.submit_and_wait();

        // SAFETY: GPU execution finished; read mapped host results.
        let (hits, spent, after_src, after_count, clamped_words) = unsafe {
            let hits = (hits_ptr as *const u32).read_volatile();
            let spent = (budget_ptr as *const u32).read_volatile();
            let after_src = std::slice::from_raw_parts(src_ptr.cast_const(), src_bytes).to_vec();
            let after_count = std::slice::from_raw_parts(count_ptr.cast_const(), 512).to_vec();
            let words = std::slice::from_raw_parts(
                readback_ptr.cast::<u32>().cast_const(),
                (STRIDE as usize / 4) * 5,
            )
            .to_vec();
            (hits, spent, after_src, after_count, words)
        };

        // Call #1: (3*2*1) + (5*1*1) + (65535*1*1) = 65,546 groups.
        // Call #2: (3*2*1) + (5*1*1) = 11 groups.
        let expected_groups = (6 + 5 + 65_535) + (6 + 5);
        assert_eq!(
            hits, expected_groups,
            "valid indirect dispatches must all execute"
        );
        assert_eq!(
            spent,
            expected_groups * 64,
            "budget must reflect only active records below countBuffer"
        );
        assert_eq!(
            after_src, initial_src,
            "src_args must never be mutated in-place"
        );
        assert_eq!(
            after_count, initial_count,
            "count_buf must never be mutated"
        );

        // Check `dst_args` records 0..3: clamped group counts + preserved extra stride words.
        assert_eq!(
            &clamped_words[0..6],
            &[3, 2, 1, 0x1111_2222, 0x3333_4444, 0x5555_6666]
        );
        assert_eq!(
            &clamped_words[6..12],
            &[5, 1, 1, 0x7777_8888, 0x9999_AAAA, 0xBBBB_CCCC]
        );
        assert_eq!(
            &clamped_words[12..18],
            &[65_535, 1, 1, 0xDDDD_EEEE, 0xFFFF_0001, 0x0123_4567]
        );
        // Inactive slot 3 was never copied from `src_args`.
        assert_ne!(clamped_words[21], 0xDEAD_BEEF);
    }

    /// WARP D3D12 test proving `BUDGET` saturates without 32-bit unsigned
    /// wraparound across >64 huge indexed-draw records (`count = None`), while
    /// preserving `StartIndexLocation`, `BaseVertexLocation`,
    /// `StartInstanceLocation`, and custom stride padding, and leaving
    /// `src_args` untouched.
    /// A window of mesh records clamped ahead: the filled ones come out as
    /// they are and are charged, the slots of all ones come out empty and
    /// charge nothing; clamped as single records the same slots are clamped
    /// to the most and spend the budget.
    #[test]
    fn warp_window_leaves_unfilled_slots_empty_and_uncharged() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        const KIND_MESH: u32 = 10;
        const STRIDE: u32 = 32;
        const RECORDS: u32 = 16;
        let filled = [5u32, 0, 519];
        let total = (STRIDE * RECORDS) as usize;
        let mut src = vec![0xffu8; total];
        for (i, groups) in filled.into_iter().enumerate() {
            let words = [groups, 1, 1, 0xAB00 + i as u32];
            for (w, word) in words.into_iter().enumerate() {
                let at = i * STRIDE as usize + w * 4;
                src[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        for ahead in [true, false] {
            let (src_buf, src_ptr, _) = warp.shared_buffer(total as u64);
            let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
            let (readback_buf, readback_ptr, _) = warp.shared_buffer(total as u64);
            let dst_buf = warp.default_uav(total as u64);
            // SAFETY: mapped buffers of these sizes.
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr(), src_ptr, total);
                std::ptr::write_bytes(budget_ptr, 0, 256);
                std::ptr::write_bytes(readback_ptr, 0, total);
            }
            assert!(record_clamp_as(
                &warp.clamp,
                &warp.list,
                (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
                budget_gpu,
                (&src_buf, 0),
                None,
                (KIND_MESH, STRIDE, RECORDS),
                ahead,
            ));
            // SAFETY: an open list; the scratch buffer, which the clamp left
            // readable as arguments, is copied for the check.
            unsafe {
                warp.list.ResourceBarrier(&[transition(
                    &dst_buf,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                warp.list
                    .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total as u64);
            }
            warp.submit_and_wait();
            // SAFETY: the work is done; mapped buffers.
            let (spent, largest, out) = unsafe {
                (
                    (budget_ptr as *const u32).read_volatile(),
                    (budget_ptr as *const u32).add(1).read_volatile(),
                    std::slice::from_raw_parts(readback_ptr.cast::<u32>().cast_const(), total / 4)
                        .to_vec(),
                )
            };
            for (i, groups) in filled.into_iter().enumerate() {
                let rec = &out[i * 8..i * 8 + 4];
                assert_eq!(
                    rec,
                    [
                        groups,
                        u32::from(groups > 0).max(1).min(1),
                        1,
                        0xAB00 + i as u32
                    ],
                    "filled record {i}, ahead {ahead}"
                );
            }
            let charged_filled = (5 + 519) * 128;
            // As one window ahead of its draws and one by one alike.
            // With `mesh_one_dimensional()` (default on), the clamp promotes
            // mesh records to `(x, 1, 1)` so an unfilled slot zeroes `x` to
            // `[0, 1, 1]` (zero groups dispatched, zero budget charged).
            let empty = if mesh_one_dimensional() {
                [0, 1, 1]
            } else {
                [0, 0, 0]
            };
            for i in filled.len()..RECORDS as usize {
                assert_eq!(
                    out[i * 8..i * 8 + 3],
                    empty,
                    "unfilled slot {i} must come out empty"
                );
                assert_eq!(
                    out[i * 8 + 3],
                    u32::MAX,
                    "the words after the record are copied as they are"
                );
            }
            assert_eq!(spent, charged_filled, "unfilled slots charge nothing");
            assert_eq!(largest, 519, "and are not counted as asked for");
        }
    }

    #[test]
    fn warp_budget_saturates_without_wraparound_and_preserves_draw_fields() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        const KIND_INDEXED: u32 = 1;
        const STRIDE: u32 = 24; // 5 indexed-draw words + 1 trailing custom word
        const RECORDS: u32 = 128; // 2 waves of 64: old InterlockedAdd wrapped 2^32 at 64!
        const BUDGET_CAP: u32 = 1 << 27;

        let total_bytes = (STRIDE * RECORDS) as usize;
        let (src_buf, src_ptr, _) = warp.shared_buffer(total_bytes as u64);
        let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (readback_buf, readback_ptr, _) = warp.shared_buffer(total_bytes as u64);
        let dst_buf = warp.default_uav(total_bytes as u64);

        let mut initial_src = vec![0u8; total_bytes];
        for i in 0..RECORDS as usize {
            let words: [u32; 6] = [
                // The last is no draw: empty, and free.
                if i + 1 < RECORDS as usize {
                    1 << 22
                } else {
                    1 << 23
                }, // IndexCount
                u32::MAX,        // InstanceCount -> clamps to 16 (cost = 1 << 26)
                1000 + i as u32, // StartIndexLocation
                (-200i32 + i as i32) as u32, // BaseVertexLocation
                5000 + i as u32, // StartInstanceLocation
                0xCAFE_0000 | (i as u32), // Extra stride word
            ];
            let base = i * (STRIDE as usize);
            for (w, val) in words.into_iter().enumerate() {
                initial_src[base + w * 4..base + (w + 1) * 4].copy_from_slice(&val.to_le_bytes());
            }
        }

        // SAFETY: mapped buffers have sufficient capacity.
        unsafe {
            std::ptr::copy_nonoverlapping(initial_src.as_ptr(), src_ptr, total_bytes);
            (budget_ptr as *mut u32).write_volatile(0);
            std::ptr::write_bytes(readback_ptr, 0, total_bytes);
        }

        assert!(record_clamp_as(
            &warp.clamp,
            &warp.list,
            (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
            budget_gpu,
            (&src_buf, 0),
            None,
            (KIND_INDEXED, STRIDE, RECORDS),
            false,
        ));

        // SAFETY: open command list; copy clamped scratch buffer (left
        // readable as arguments) for verification.
        unsafe {
            warp.list.ResourceBarrier(&[transition(
                &dst_buf,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            warp.list
                .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total_bytes as u64);
        }
        warp.submit_and_wait();

        // SAFETY: GPU work completed.
        let (spent, after_src, out_words) = unsafe {
            let spent = (budget_ptr as *const u32).read_volatile();
            let after_src = std::slice::from_raw_parts(src_ptr.cast_const(), total_bytes).to_vec();
            let out_words = std::slice::from_raw_parts(
                readback_ptr.cast::<u32>().cast_const(),
                total_bytes / 4,
            )
            .to_vec();
            (spent, after_src, out_words)
        };

        assert_eq!(
            spent, BUDGET_CAP,
            "budget must saturate at BUDGET without wrapping"
        );
        assert_eq!(after_src, initial_src, "src_args must remain untouched");

        let mut kept = 0usize;
        let mut zeroed = 0usize;
        for i in 0..RECORDS as usize {
            let rec = &out_words[i * 6..(i + 1) * 6];
            if rec[0] == (1 << 22) && rec[1] == 16 {
                kept += 1;
            } else {
                assert_eq!((rec[0], rec[1]), (0, 0), "excess draw must be zeroed");
                zeroed += 1;
            }
            assert_eq!(rec[2], 1000 + i as u32);
            assert_eq!(rec[3], (-200i32 + i as i32) as u32);
            assert_eq!(rec[4], 5000 + i as u32);
            assert_eq!(rec[5], 0xCAFE_0000 | (i as u32));
        }
        assert_eq!((kept, zeroed), (2, (RECORDS as usize) - 2));
    }

    /// Exercises `HostList::indirect_scratch`, `bound`, the scratch buffer's
    /// tracked state, `Host::execute`, and `HostList::reset` end-to-end on
    /// the host device.
    #[test]
    fn host_list_reuses_and_grows_scratch_across_submissions() {
        let Some(host) = super::host() else {
            return;
        };
        // What earlier tests left in the debug layer's queue, if it is on.
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let Some((src_buf, src_ptr)) = host.shared_buffer(256 << 10) else {
            return;
        };
        let Some((count_buf, count_ptr)) = host.shared_buffer(256) else {
            return;
        };
        // SAFETY: mapped host buffers.
        unsafe {
            std::ptr::write_bytes(src_ptr, 0x7F, 256 << 10);
            (count_ptr as *mut u32).write_volatile(2);
        }

        let args = readable_after_clamp();
        // First two calls fit inside the initial 64 KiB scratch buffer and
        // must reuse the exact same `ID3D12Resource`, which stays readable
        // as arguments between them.
        let b1 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (0, 16, 64)).unwrap();
        assert_eq!(
            list.indirect_state(&b1),
            args,
            "a clamp leaves the scratch readable as arguments"
        );
        let b2 = bound(&list, (&src_buf, 64), Some((&count_buf, 0)), (1, 20, 128)).unwrap();
        assert_eq!(
            b1.as_raw(),
            b2.as_raw(),
            "scratch buffer within capacity must be reused"
        );
        assert_eq!(list.indirect_state(&b2), args);

        // A call needing >64 KiB grows the scratch buffer mid-list while keeping
        // `b1` alive until reset. The new buffer starts out common.
        let grown = list.indirect_scratch(5000 * 20).unwrap();
        assert_eq!(
            list.indirect_state(&grown),
            D3D12_RESOURCE_STATE_COMMON,
            "a new scratch buffer is common"
        );
        let b3 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (1, 20, 5000)).unwrap();
        assert_eq!(b3.as_raw(), grown.as_raw());
        assert_ne!(
            b3.as_raw(),
            b1.as_raw(),
            "larger request must grow scratch buffer"
        );
        assert_eq!(list.indirect_state(&b3), args);
        assert_eq!(
            list.indirect_state(&b1),
            D3D12_RESOURCE_STATE_COMMON,
            "the replaced buffer went back to common"
        );

        list.close();
        // With the debug layer on (`VICTORY_D3D12_DEBUG=1`, diagnostics):
        // every barrier recorded named the state the buffer was in. Read
        // before the submission, which moves the messages to the log.
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();

        // After reset, requests up to the grown high-water mark reuse `b3` with
        // zero new allocations; the buffer decayed to common when the
        // submission ran.
        assert_eq!(
            list.indirect_state(&b3),
            D3D12_RESOURCE_STATE_COMMON,
            "a reset list starts with a common scratch buffer"
        );
        let b4 = bound(&list, (&src_buf, 0), Some((&count_buf, 0)), (1, 20, 4096)).unwrap();
        assert_eq!(
            b4.as_raw(),
            b3.as_raw(),
            "grown scratch buffer must persist across reset"
        );
        assert_eq!(list.indirect_state(&b4), args);
        list.close();
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
    }

    /// A group charges its records in lane order: with 300 left of the
    /// budget, the first draw (100) fits, the second (250) does not and
    /// takes the rest, and the ones after it run empty. (Racing for the
    /// word record by record, which of them fitted was up to the GPU.)
    #[test]
    fn warp_a_group_charges_its_records_in_lane_order() {
        let Some((left, out)) = four_records_of_a_group(true) else {
            return;
        };
        assert_eq!(out[0..4], [100, 1, 7, 9], "the first record fits");
        for i in 1..4 {
            assert_eq!(out[i * 4..i * 4 + 4], [0, 0, 7, 9], "record {i} runs empty");
        }
        assert_eq!(left, 0, "the record that did not fit took the rest");
    }

    /// As above where a record that does not fit takes nothing: those after
    /// it that fit run.
    #[test]
    fn warp_a_record_that_does_not_fit_may_take_nothing() {
        let Some((left, out)) = four_records_of_a_group(false) else {
            return;
        };
        for (i, count) in [100, 0, 50, 100].into_iter().enumerate() {
            assert_eq!(
                out[i * 4..i * 4 + 4],
                [count, count.min(1), 7, 9],
                "record {i}"
            );
        }
        assert_eq!(left, 50);
    }

    /// Draws of 100, 250, 50 and 100 with 300 left of the budget: what is
    /// left then, and the records as clamped.
    fn four_records_of_a_group(rest: bool) -> Option<(u32, Vec<u32>)> {
        let mut warp = WarpHarness::new()?;
        let source = if rest {
            SOURCE.to_owned()
        } else {
            SOURCE.replace("REST ?", "false ?")
        };
        let clamp = make_from(&warp.device, &source).expect("the clamp must compile on WARP");
        const KIND_DRAW: u32 = 0;
        const STRIDE: u32 = 16;
        const BUDGET_CAP: u32 = 1 << 27;
        let counts = [100u32, 250, 50, 100];
        let total = counts.len() * STRIDE as usize;
        let (src_buf, src_ptr, _) = warp.shared_buffer(total as u64);
        let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (readback_buf, readback_ptr, _) = warp.shared_buffer(total as u64);
        let dst_buf = warp.default_uav(total as u64);
        // SAFETY: mapped buffers of these sizes.
        unsafe {
            for (i, &count) in counts.iter().enumerate() {
                let words = [count, 1, 7, 9];
                std::ptr::copy_nonoverlapping(
                    words.as_ptr().cast::<u8>(),
                    src_ptr.add(i * STRIDE as usize),
                    16,
                );
            }
            std::ptr::write_bytes(budget_ptr, 0, 256);
            (budget_ptr as *mut u32).write_volatile(BUDGET_CAP - 300);
        }
        assert!(record_clamp_as(
            &clamp,
            &warp.list,
            (&dst_buf, D3D12_RESOURCE_STATE_COMMON),
            budget_gpu,
            (&src_buf, 0),
            None,
            (KIND_DRAW, STRIDE, counts.len() as u32),
            false,
        ));
        // SAFETY: an open list; the clamped records are copied for the check.
        unsafe {
            warp.list.ResourceBarrier(&[transition(
                &dst_buf,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            warp.list
                .CopyBufferRegion(&readback_buf, 0, &dst_buf, 0, total as u64);
        }
        warp.submit_and_wait();
        // SAFETY: the work is done; mapped buffers.
        let (spent, out) = unsafe {
            (
                (budget_ptr as *const u32).read_volatile(),
                std::slice::from_raw_parts(readback_ptr.cast::<u32>().cast_const(), total / 4)
                    .to_vec(),
            )
        };
        Some((BUDGET_CAP - spent, out))
    }

    /// The list's budget starts empty at each submission, wherever it
    /// lives (the card's copy is zeroed in the list): a recording whose
    /// clamps spend all of it is followed, after the reset, by one whose
    /// small record still runs.
    #[test]
    fn host_list_budget_starts_empty_at_each_submission() {
        let Some(host) = super::host() else {
            return;
        };
        let Ok(list) = host.new_list() else {
            return;
        };
        let _ = host.log_messages();
        let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
        const KIND_DISPATCH: u32 = 2;
        const STRIDE: u32 = 12;
        let signature = {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(KIND_DISPATCH as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: STRIDE,
                NumArgumentDescs: 1,
                pArgumentDescs: &arg,
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            // SAFETY: a valid single-argument command signature description.
            unsafe {
                host.device
                    .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                    .unwrap();
            }
            sig.unwrap()
        };
        // Three records of 65,535 x 16 groups: about half the budget each.
        let Some((big, big_ptr)) = host.shared_buffer(3 * u64::from(STRIDE)) else {
            return;
        };
        let Some((small, small_ptr)) = host.shared_buffer(u64::from(STRIDE)) else {
            return;
        };
        let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
            return;
        };
        // SAFETY: mapped buffers of these sizes; nothing runs yet.
        unsafe {
            for i in 0..3 {
                let words = [65535u32, 16, 1];
                std::ptr::copy_nonoverlapping(
                    words.as_ptr().cast::<u8>(),
                    big_ptr.add(i * STRIDE as usize),
                    12,
                );
            }
            std::ptr::copy_nonoverlapping([1u32, 1, 1].as_ptr().cast::<u8>(), small_ptr, 12);
            std::ptr::write_bytes(hits_ptr, 0, 256);
        }
        // SAFETY: a live buffer.
        let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
        for round in 0..2 {
            // Spends the budget (clamped, not executed), then one group.
            bound(&list, (&big, 0), None, (KIND_DISPATCH, STRIDE, 3)).unwrap();
            let scratch = bound(&list, (&small, 0), None, (KIND_DISPATCH, STRIDE, 1)).unwrap();
            // SAFETY: an open list; the worker's root signature and
            // pipeline; buffers the test holds until the list has run.
            unsafe {
                list.list.SetComputeRootSignature(&worker.root);
                list.list.SetPipelineState(&worker.pso);
                list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                list.list
                    .ExecuteIndirect(&signature, 1, &scratch, 0, None, 0);
            }
            list.close();
            assert_eq!(host.log_messages(), None, "the debug layer found an error");
            host.execute(&[&list]);
            list.reset();
            // SAFETY: the list has run; a mapped buffer.
            let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
            // The small record comes after the big ones spent the budget:
            // it runs empty, in every round alike (none carries over).
            assert_eq!(
                hits, 0,
                "round {round}: the spent budget empties the record after it"
            );
        }
        // A recording with only the small record: the budget is empty
        // again, so it runs.
        let scratch = bound(&list, (&small, 0), None, (KIND_DISPATCH, STRIDE, 1)).unwrap();
        // SAFETY: as above.
        unsafe {
            list.list.SetComputeRootSignature(&worker.root);
            list.list.SetPipelineState(&worker.pso);
            list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
            list.list
                .ExecuteIndirect(&signature, 1, &scratch, 0, None, 0);
        }
        list.close();
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        // SAFETY: the list has run; a mapped buffer.
        let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
        assert_eq!(hits, 1, "the budget starts empty at the next submission");
    }

    /// Records the dispatch records `groups` (three words each, `step`
    /// bytes apart, the rest of each record ones) into a fresh mapped
    /// buffer of `warp`'s device.
    fn dispatch_records(warp: &WarpHarness, groups: &[u32], step: u32) -> ID3D12Resource {
        let total = groups.len() * step as usize;
        let (buffer, ptr, _) = warp.shared_buffer(total as u64);
        let mut bytes = vec![0xffu8; total];
        for (i, &g) in groups.iter().enumerate() {
            for (w, word) in [g, 1, 1].into_iter().enumerate() {
                let at = i * step as usize + w * 4;
                bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        // SAFETY: the mapping holds `total` bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, total) };
        buffer
    }

    /// Two windows in one list, as `crate::draw` records them: each clamps
    /// its records ahead, then one execution per record reads the scratch
    /// buffer with no barrier between them; the second clamp moves the
    /// scratch buffer straight from arguments back to unordered access.
    /// Every record runs once, with the group count it asked for.
    #[test]
    fn warp_window_executions_read_their_records_with_no_barrier_between() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        const KIND_DISPATCH: u32 = 2;
        // The title names 12 bytes and keeps its records 32 apart.
        const STRIDE: u32 = 12;
        const STEP: u32 = 32;
        let windows: [&[u32]; 2] = [&[1, 2, 3, 4], &[10, 11, 12, 13]];
        let sources: Vec<ID3D12Resource> = windows
            .iter()
            .map(|g| dispatch_records(&warp, g, STEP))
            .collect();
        let (_budget_buf, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (_hits_buf, hits_ptr, hits_gpu) = warp.shared_buffer(256);
        let dst_buf = warp.default_uav(u64::from(STEP) * 4);
        let sig = warp.signature(KIND_DISPATCH, STRIDE);
        // SAFETY: mapped buffers of these sizes.
        unsafe {
            std::ptr::write_bytes(budget_ptr, 0, 256);
            std::ptr::write_bytes(hits_ptr, 0, 256);
        }
        let mut state = D3D12_RESOURCE_STATE_COMMON;
        for (groups, src) in windows.iter().zip(&sources) {
            assert!(record_clamp_as(
                &warp.clamp,
                &warp.list,
                (&dst_buf, state),
                budget_gpu,
                (src, 0),
                None,
                (KIND_DISPATCH, STEP, groups.len() as u32),
                true,
            ));
            state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
            // SAFETY: an open list; the worker's root signature and
            // pipeline; the scratch buffer is readable as arguments.
            unsafe {
                warp.list.SetComputeRootSignature(&warp.worker.root);
                warp.list.SetPipelineState(&warp.worker.pso);
                warp.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                for i in 0..groups.len() as u64 {
                    warp.list
                        .ExecuteIndirect(&sig, 1, &dst_buf, i * u64::from(STEP), None, 0);
                }
            }
        }
        warp.submit_and_wait();
        // SAFETY: the work is done; mapped buffers.
        let (hits, spent) = unsafe {
            (
                (hits_ptr as *const u32).read_volatile(),
                (budget_ptr as *const u32).read_volatile(),
            )
        };
        let expected: u32 = windows.iter().flat_map(|g| g.iter()).sum();
        assert_eq!(hits, expected, "every record of both windows runs once");
        assert_eq!(spent, expected * 64, "and is charged what it asked for");
    }

    /// The windows of `warp_window_executions_read_their_records_with_no_barrier_between`
    /// through a host list (`bound_ahead`, the list's tracked scratch state,
    /// `Host::execute`), twice: on the first recording the scratch buffer
    /// starts common, on the second (after the reset) it starts common
    /// again. With the debug layer on (`VICTORY_D3D12_DEBUG=1` in a
    /// diagnostics build) no barrier names a state the buffer is not in.
    #[test]
    fn host_list_window_executions_need_no_barrier_of_their_own() {
        let Some(host) = super::host() else {
            return;
        };
        // What earlier tests left in the debug layer's queue, if it is on.
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
        const KIND_DISPATCH: u32 = 2;
        const STRIDE: u32 = 12;
        const STEP: u32 = 32;
        let signature = {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(KIND_DISPATCH as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: STRIDE,
                NumArgumentDescs: 1,
                pArgumentDescs: &arg,
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            // SAFETY: a valid single-argument command signature description.
            unsafe {
                host.device
                    .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                    .unwrap();
            }
            sig.unwrap()
        };
        let windows: [&[u32]; 2] = [&[1, 2, 3, 4], &[10, 11, 12, 13]];
        let mut sources = Vec::new();
        for groups in windows {
            let total = groups.len() * STEP as usize;
            let Some((buffer, ptr)) = host.shared_buffer(total as u64) else {
                return;
            };
            let mut bytes = vec![0xffu8; total];
            for (i, &g) in groups.iter().enumerate() {
                for (w, word) in [g, 1, 1].into_iter().enumerate() {
                    let at = i * STEP as usize + w * 4;
                    bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
            }
            // SAFETY: the mapping holds `total` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, total) };
            sources.push(buffer);
        }
        let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
            return;
        };
        let expected: u32 = windows.iter().flat_map(|g| g.iter()).sum();
        // SAFETY: a live buffer.
        let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
        for _ in 0..2 {
            // SAFETY: the mapping holds 256 bytes; nothing runs.
            unsafe { std::ptr::write_bytes(hits_ptr, 0, 256) };
            for (groups, src) in windows.iter().zip(&sources) {
                let spec = (KIND_DISPATCH, STEP, groups.len() as u32);
                let scratch = bound_ahead(&list, (src, 0), spec).unwrap();
                assert_eq!(list.indirect_state(&scratch), readable_after_clamp());
                // SAFETY: an open list; the worker's root signature and
                // pipeline; buffers the test holds until the list has run.
                unsafe {
                    list.list.SetComputeRootSignature(&worker.root);
                    list.list.SetPipelineState(&worker.pso);
                    list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                    for i in 0..groups.len() as u64 {
                        let at = i * u64::from(STEP);
                        list.list
                            .ExecuteIndirect(&signature, 1, &scratch, at, None, 0);
                    }
                }
            }
            list.close();
            // With the debug layer on: nothing it objects to was recorded.
            // Read before the submission, which moves the messages to the log.
            assert_eq!(host.log_messages(), None, "the debug layer found an error");
            host.execute(&[&list]);
            list.reset();
            // SAFETY: the list has run; a mapped buffer.
            let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
            assert_eq!(hits, expected, "every record of both windows runs once");
        }
    }

    /// The state a host list's clamp leaves its scratch buffer in, as the
    /// list tracks it: indirect arguments, or common with enhanced barriers
    /// (no state tracked, `Around::Named`).
    fn readable_after_clamp() -> D3D12_RESOURCE_STATES {
        if crate::waits::precise() {
            D3D12_RESOURCE_STATE_COMMON
        } else {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        }
    }

    /// A command signature of one argument of `kind` on `device`.
    fn one_argument(device: &ID3D12Device, kind: u32, stride: u32) -> ID3D12CommandSignature {
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: stride,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: a valid single-argument command signature description.
        unsafe {
            device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        sig.unwrap()
    }

    /// An AMD card runs every group of an indirect dispatch of more than
    /// 65,535, each under its own number: the title's tile lists
    /// ([`widest`]), clamped one by one and in a batch. Others are not asked.
    #[test]
    fn card_runs_wide_indirect_dispatches() {
        const CS: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer seen : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main(uint3 group : SV_GroupID, uint3 thread : SV_DispatchThreadID) {
    uint was;
    seen.InterlockedAdd(0, 1, was);
    seen.InterlockedMax(4, group.x, was);
    seen.InterlockedMax(8, thread.x, was);
    seen.InterlockedAdd(16 + group.x * 4, 1, was);
}
"#;
        let Some(mut gpu) = WarpHarness::on(false) else {
            return;
        };
        if !amd(&gpu.device) || widest(true) == 65_535 {
            return;
        }
        let worker = compile_cs(&gpu.device, CS).expect("the worker must compile");
        let passes = batch_passes(&gpu.device, mesh_one_dimensional());
        let sig = gpu.signature(2, 12);
        for asked in [67_440u32, 115_200, 1 << 20, (1 << 20) + 1] {
            let runs = if asked > 1 << 20 { 65_535 } else { asked };
            for batched in std::iter::once(None).chain(passes.iter().map(Some)) {
                let (src, src_ptr, src_gpu) = gpu.shared_buffer(1024);
                let (_budget, budget_ptr, budget_gpu) = gpu.shared_buffer(256);
                let (_table, table_ptr, table_gpu) =
                    gpu.shared_buffer(batch::table_bytes(batch::WIDE_JOBS));
                let size = 16 + (4 << 20) + 16;
                let seen = gpu.default_uav(size);
                let (back, back_ptr, _) = gpu.shared_buffer(size);
                let dst = gpu.default_uav(64 << 10);
                // SAFETY: mapped buffers, which nothing reads yet; an open
                // list and live buffers.
                unsafe {
                    std::ptr::write_bytes(budget_ptr, 0, 256);
                    for (w, word) in [asked, 1, 1].into_iter().enumerate() {
                        src_ptr.cast::<u32>().add(w).write_volatile(word);
                    }
                    if let Some((shape, pass)) = batched {
                        batch::record(
                            pass,
                            &gpu.list,
                            (&dst, D3D12_RESOURCE_STATE_COMMON),
                            budget_gpu,
                            *shape,
                            &vec![src_gpu; shape.sources],
                            table_gpu,
                        );
                        assert_eq!(table_of(table_ptr, *shape).place(1, 0, 2), Ok(0));
                    } else {
                        let to = (&dst, D3D12_RESOURCE_STATE_COMMON);
                        assert!(record_clamp_as(
                            &gpu.clamp,
                            &gpu.list,
                            to,
                            budget_gpu,
                            (&src, 0),
                            None,
                            (2, 12, 1),
                            false
                        ));
                    }
                    gpu.list.SetComputeRootSignature(&worker.root);
                    gpu.list.SetPipelineState(&worker.pso);
                    gpu.list
                        .SetComputeRootUnorderedAccessView(0, seen.GetGPUVirtualAddress());
                    gpu.list.ExecuteIndirect(&sig, 1, &dst, 0, None, 0);
                    gpu.list.ResourceBarrier(&[uav_barrier()]);
                    gpu.list.ResourceBarrier(&[transition(
                        &seen,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    gpu.list.CopyBufferRegion(&back, 0, &seen, 0, size);
                }
                gpu.submit_and_wait();
                // SAFETY: the list has run; mapped words.
                let word = |i: usize| unsafe { back_ptr.cast::<u32>().add(i).read_volatile() };
                assert_eq!(
                    [word(0), word(1), word(2)],
                    [runs, runs - 1, runs - 1],
                    "asked for {asked}, batched {:?}",
                    batched.map(|b| b.0)
                );
                let wrong = (0..runs as usize).find(|&g| word(4 + g) != 1);
                assert_eq!(
                    (wrong, word(4 + runs as usize)),
                    (None, 0),
                    "every group once, asked for {asked}"
                );
            }
        }
    }

    /// A record a shader writes in one part of a joined submission is read
    /// in the next, as arguments with nothing but the joint between
    /// (`crate::host::joint`), and through the batched clamp: both dispatches
    /// run the record's 3 groups.
    #[test]
    fn records_written_in_one_part_are_read_in_the_next() {
        const WRITE: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer record : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    record.Store3(0, uint3(3, 1, 1));
}
"#;
        const COUNT: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer seen : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    uint was;
    seen.InterlockedAdd(0, 1, was);
}
"#;
        let Some(host) = crate::host::host() else {
            return;
        };
        let _ = host.log_messages();
        let device = &host.device;
        let writer = compile_cs(device, WRITE).expect("the writer must compile");
        let counter = compile_cs(device, COUNT).expect("the counter must compile");
        let shape = batch::Shape::now();
        let pass = make_from(device, &batch::source(shape)).expect("the pass must compile");
        let buffer = |size| host.shared_buffer(size).expect("a mapped buffer");
        let (src, src_ptr) = buffer(256);
        let (budget, budget_ptr) = buffer(256);
        let (table, table_ptr) = buffer(batch::table_bytes(shape.jobs));
        let (dst, _) = buffer(64 << 10);
        let (seen, seen_ptr) = buffer(256);
        let (fetched, fetched_ptr) = buffer(256);
        // SAFETY: mapped buffers of these sizes, which nothing reads yet.
        unsafe {
            for at in [src_ptr, budget_ptr, seen_ptr, fetched_ptr] {
                std::ptr::write_bytes(at, 0, 256);
            }
        }
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: 12,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: a valid single-argument command signature description.
        unsafe {
            device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        let sig = sig.unwrap();
        let list = || -> (ID3D12CommandAllocator, ID3D12GraphicsCommandList) {
            // SAFETY: plain creation.
            unsafe {
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                let list = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .unwrap();
                (allocator, list)
            }
        };
        let (first, second) = (list(), list());
        // SAFETY: open lists of our own and live buffers; the table is
        // mapped and lives until the lists have run.
        unsafe {
            let l = &first.1;
            l.SetComputeRootSignature(&writer.root);
            l.SetPipelineState(&writer.pso);
            l.SetComputeRootUnorderedAccessView(0, src.GetGPUVirtualAddress());
            l.Dispatch(1, 1, 1);
            l.Close().unwrap();
            let l = &second.1;
            // First the record itself as arguments, with nothing in this
            // part before it: only the joint orders the fetch after the
            // write.
            l.SetComputeRootSignature(&counter.root);
            l.SetPipelineState(&counter.pso);
            l.SetComputeRootUnorderedAccessView(0, fetched.GetGPUVirtualAddress());
            l.ExecuteIndirect(&sig, 1, &src, 0, None, 0);
            batch::record(
                &pass,
                l,
                (&dst, D3D12_RESOURCE_STATE_COMMON),
                budget.GetGPUVirtualAddress(),
                shape,
                &vec![src.GetGPUVirtualAddress(); shape.sources],
                table.GetGPUVirtualAddress(),
            );
            assert_eq!(table_of(table_ptr, shape).place(1, 0, 2), Ok(0));
            l.SetComputeRootSignature(&counter.root);
            l.SetPipelineState(&counter.pso);
            l.SetComputeRootUnorderedAccessView(0, seen.GetGPUVirtualAddress());
            l.ExecuteIndirect(&sig, 1, &dst, 0, None, 0);
            l.Close().unwrap();
        }
        crate::host::run_joined(host, vec![first.1.cast().ok(), second.1.cast().ok()], &[1]);
        // SAFETY: the lists have run; mapped words.
        let groups = unsafe { seen_ptr.cast::<u32>().read_volatile() };
        let fetched = unsafe { fetched_ptr.cast::<u32>().read_volatile() };
        assert_eq!(
            (fetched, groups),
            (3, 3),
            "fetched directly, through the clamp"
        );
        assert_eq!(host.log_messages(), None);
    }

    /// On GFX12 (`cp_sdma_ge_use_system_memory_scope`), CP bypasses GL2. A
    /// compute UAV write to a device-local buffer followed by a buffer-scoped
    /// shader barrier (`l2_buf_wb_pending`) in CB #1 must still be visible to
    /// `ExecuteIndirect` in CB #2 of the same `ExecuteCommandLists` submission
    /// (and after an intra-CB `pure_shader_read` -> `INDIRECT_ARGUMENT` barrier).
    #[test]
    fn shader_buffer_write_in_one_list_is_read_by_indirect_in_the_next() {
        const WRITE: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer record : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    record.Store3(0, uint3(3, 1, 1));
}
"#;
        const COUNT: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer seen : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    uint was;
    seen.InterlockedAdd(0, 1, was);
}
"#;
        let Some(host) = crate::host::host() else {
            return;
        };
        if !crate::waits::precise() {
            return;
        }
        let device = &host.device;
        let writer = compile_cs(device, WRITE).expect("writer compiles");
        let counter = compile_cs(device, COUNT).expect("counter compiles");
        const ROUNDS: usize = 16;
        let args = host.uav_buffer(256 * (ROUNDS * 2) as u64).expect("VRAM args");
        let (zeros, zeros_ptr) = host.shared_buffer(256 * (ROUNDS * 2) as u64).expect("zeros");
        let (seen, seen_ptr) = host.shared_buffer(256 * (ROUNDS * 2) as u64).expect("seen");
        unsafe {
            std::ptr::write_bytes(zeros_ptr, 0, 256 * ROUNDS * 2);
            std::ptr::write_bytes(seen_ptr, 0, 256 * ROUNDS * 2);
        }
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
            ..Default::default()
        };
        let desc = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: 12,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        unsafe {
            device
                .CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)
                .unwrap();
        }
        let sig = sig.unwrap();
        let queue: ID3D12CommandQueue = unsafe {
            device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap()
        };
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
        let event = unsafe { CreateEventW(None, false, false, None).unwrap() };
        let mut fv = 0u64;
        let mut submit_and_wait = |lists: &[Option<ID3D12CommandList>]| {
            fv += 1;
            unsafe {
                queue.ExecuteCommandLists(lists);
                queue.Signal(&fence, fv).unwrap();
                fence.SetEventOnCompletion(fv, event).unwrap();
                assert_eq!(
                    WaitForSingleObject(event, 10_000),
                    windows::Win32::Foundation::WAIT_OBJECT_0
                );
            }
        };
        let make_list = || -> (ID3D12CommandAllocator, ID3D12GraphicsCommandList7) {
            unsafe {
                let a: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                let l: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None)
                    .unwrap();
                (a, l.cast().unwrap())
            }
        };
        // Pre-zero the VRAM indirect args buffer cleanly in memory first.
        {
            let (_a, l) = make_list();
            unsafe {
                l.CopyBufferRegion(&args, 0, &zeros, 0, 256 * (ROUNDS * 2) as u64);
                l.Close().unwrap();
            }
            submit_and_wait(&[l.cast().ok()]);
        }
        let buf_uav_to_srv = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
        };
        let buf_srv_to_indirect = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
            AccessBefore: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            AccessAfter: D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT,
        };
        // Part 1: cross-CB (CB #1 writes args + buf-only barrier, CB #2 acquires + ExecuteIndirect).
        for i in 0..ROUNDS {
            let off = 256 * i as u64;
            let (_a1, l1) = make_list();
            let (_a2, l2) = make_list();
            unsafe {
                l1.SetComputeRootSignature(&writer.root);
                l1.SetPipelineState(&writer.pso);
                l1.SetComputeRootUnorderedAccessView(0, args.GetGPUVirtualAddress() + off);
                l1.Dispatch(1, 1, 1);
                crate::waits::record_buffer(&l1, &args, &buf_uav_to_srv);
                l1.Close().unwrap();

                crate::waits::record_buffer(&l2, &args, &buf_srv_to_indirect);
                l2.SetComputeRootSignature(&counter.root);
                l2.SetPipelineState(&counter.pso);
                l2.SetComputeRootUnorderedAccessView(0, seen.GetGPUVirtualAddress() + off);
                l2.ExecuteIndirect(&sig, 1, &args, off, None, 0);
                l2.Close().unwrap();
            }
            submit_and_wait(&[l1.cast().ok(), l2.cast().ok()]);
            let got = unsafe { seen_ptr.add(off as usize).cast::<u32>().read_volatile() };
            assert_eq!(
                got, 3,
                "cross-CB round {i}: CP read stale VRAM indirect args across buf-only barrier (got {got}, expected 3)"
            );
        }
        // Part 2: intra-CB pure_shader_read -> INDIRECT_ARGUMENT after buf-only UAV->SRV barrier.
        for i in 0..ROUNDS {
            let off = 256 * (ROUNDS + i) as u64;
            let (_a, l) = make_list();
            unsafe {
                l.SetComputeRootSignature(&writer.root);
                l.SetPipelineState(&writer.pso);
                l.SetComputeRootUnorderedAccessView(0, args.GetGPUVirtualAddress() + off);
                l.Dispatch(1, 1, 1);
                crate::waits::record_buffer(&l, &args, &buf_uav_to_srv);
                crate::waits::record_buffer(&l, &args, &buf_srv_to_indirect);
                l.SetComputeRootSignature(&counter.root);
                l.SetPipelineState(&counter.pso);
                l.SetComputeRootUnorderedAccessView(0, seen.GetGPUVirtualAddress() + off);
                l.ExecuteIndirect(&sig, 1, &args, off, None, 0);
                l.Close().unwrap();
            }
            submit_and_wait(&[l.cast().ok()]);
            let got = unsafe { seen_ptr.add(off as usize).cast::<u32>().read_volatile() };
            assert_eq!(
                got, 3,
                "intra-CB pure_shader_read round {i}: CP read stale VRAM indirect args (got {got}, expected 3)"
            );
        }
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
    }

    /// What a batch's table says of records added to it: one job per
    /// record, charged for every execution that reads it, and none for what
    /// the pass cannot read.
    #[test]
    fn batch_tables() {
        use batch::{Refused, SLOT, TIMES, Table, job, table_bytes};
        for shape in batch::Shape::ALL {
            let bytes = table_bytes(shape.jobs) as usize;
            let mut memory = vec![0xffff_ffffu32; bytes / 4 + 1];
            let mut sources = vec![0; shape.sources];
            (sources[0], sources[1]) = (7, 9);
            // SAFETY: the vector holds the table and outlives its use.
            let mut t = unsafe { Table::new(memory.as_mut_ptr().cast(), 4096, &sources, shape) };
            assert_eq!(t.place(7, 64, 10), Ok(4096));
            assert_eq!(t.place(9, 64, 10), Ok(4096 + u64::from(SLOT)));
            assert_eq!(
                t.place(7, 64, 2),
                Ok(4096 + 2 * u64::from(SLOT)),
                "another kind is another record"
            );
            // The same record again: the same place, charged twice.
            assert_eq!(t.place(9, 64, 10), Ok(4096 + u64::from(SLOT)));
            // A pass of one group is not sized from the table.
            assert_eq!(&memory[..4], [3, u32::from(!shape.scan), 1, 1]);
            assert_eq!(memory[4..8], [job(0, 10, 1), 64, 4096, 0]);
            assert_eq!(memory[8..12], [job(1, 10, 2), 64, 4096 + SLOT, 0]);
            assert_eq!(job(1, 10, 2), 1 | 10 << 4 | 3 << 8 | 2 << 16);
            // Not a copy of the pass, not on 4 bytes, past 32 bits, not a kind.
            for (id, offset, kind, why) in [
                (8, 64, 10, Refused::Source),
                (7, 66, 10, Refused::Record),
                (7, 1 << 32, 10, Refused::Record),
                (7, u64::from(u32::MAX) & !3, 10, Refused::Record),
                (7, 64, 3, Refused::Record),
            ] {
                assert_eq!(t.place(id, offset, kind), Err(why));
            }
            // Read more often than one job may be charged for: another job.
            for _ in 1..TIMES {
                assert_eq!(t.place(7, 64, 10), Ok(4096));
            }
            assert_eq!(t.place(7, 64, 10), Ok(4096 + 3 * u64::from(SLOT)));
            assert_eq!(t.place(7, 64, 10), Ok(4096 + 3 * u64::from(SLOT)));
            for i in 4..u64::from(shape.jobs) {
                assert_eq!(t.place(7, 1024 + 16 * i, 0), Ok(4096 + i * u64::from(SLOT)));
            }
            assert_eq!(t.place(7, 1024, 1), Err(Refused::Full));
            assert_eq!(t.place(7, 1024 + 16 * 5, 0), Ok(4096 + 5 * u64::from(SLOT)));
            assert_eq!((memory[0], memory[bytes / 4]), (shape.jobs, 0xffff_ffff));
        }
    }

    /// The batched clamp of every shape on `device`, with the mesh rule
    /// given.
    fn batch_passes(device: &ID3D12Device, one_dimensional: bool) -> Vec<(batch::Shape, Clamp)> {
        batch::Shape::ALL
            .into_iter()
            .map(|shape| {
                let pass = make_with(device, &batch::source(shape), one_dimensional)
                    .unwrap_or_else(|e| panic!("the batched clamp ({shape}) must compile: {e}"));
                (shape, pass)
            })
            .collect()
    }

    /// A table of a pass of `shape` at `at` whose sources are numbered 1 on.
    fn table_of(at: *mut u8, shape: batch::Shape) -> batch::Table {
        let ids: Vec<u64> = (1..=shape.sources as u64).collect();
        // SAFETY: the tests' tables are mapped buffers of at least the
        // shape's table bytes, which live until their lists have run.
        unsafe { batch::Table::new(at, 0, &ids, shape) }
    }

    /// A batch clamps records exactly as the clamp of one execution does, of
    /// any kind, sensible or not; they are added to its table after the pass
    /// was recorded; it charges each as often as it is read.
    #[test]
    fn warp_batch_clamps_as_the_clamp_of_one_does() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        let passes = batch_passes(&warp.device, mesh_one_dimensional());
        let kinds = [0u32, 1, 2, 10];
        let values = [
            0u32,
            1,
            3,
            100,
            65_535,
            65_536,
            1 << 20,
            (1 << 23) - 1,
            1 << 23,
            1 << 24,
            (1 << 26) + 1,
            u32::MAX,
        ];
        // Every kind with many records, in two sources.
        let mut records: Vec<(u32, [u32; 5])> = Vec::new();
        for kind in kinds {
            for (i, a) in values.into_iter().enumerate() {
                for (k, b) in values.into_iter().enumerate() {
                    records.push((kind, [a, b, values[(i * 3 + k) % 4], 77, 0xABCD]));
                }
            }
        }
        // In passes of so few that the budget holds whatever one asks for,
        // and one pass of them all, which it does not.
        let (src, src_ptr, src_gpu) = warp.shared_buffer(64 << 10);
        let (_other, other_ptr, other_gpu) = warp.shared_buffer(64 << 10);
        for (i, (_, words)) in records.iter().enumerate() {
            for (w, word) in words.iter().enumerate() {
                // SAFETY: 400 records of 32 bytes in 64 KiB.
                unsafe {
                    src_ptr.cast::<u32>().add(i * 8 + w).write_volatile(*word);
                    other_ptr.cast::<u32>().add(i * 8 + w).write_volatile(*word);
                }
            }
        }
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (back, back_ptr, _) = warp.shared_buffer(64 << 10);
        let dst = warp.default_uav(64 << 10);
        let (_table, table_ptr, table_gpu) =
            warp.shared_buffer(batch::table_bytes(batch::WIDE_JOBS));
        for (i, (kind, _)) in records.iter().enumerate().step_by(3) {
            let offset = i as u64 * 32;
            let words = batch::words(*kind).unwrap();
            let stride = words * 4;
            let read = |p: *mut u8| -> Vec<u32> {
                // SAFETY: the mapping holds more.
                (0..words as usize)
                    .map(|w| unsafe { p.cast::<u32>().add(w).read_volatile() })
                    .collect()
            };
            let mut seen = Vec::new();
            for batched in std::iter::once(None).chain(passes.iter().map(Some)) {
                // SAFETY: mapped buffers; nothing runs.
                unsafe { std::ptr::write_bytes(budget_ptr, 0, 256) };
                if let Some((shape, pass)) = batched {
                    // Every other source is the other buffer; the record is
                    // read by a source as far along as the shape has.
                    let sources: Vec<u64> = (0..shape.sources)
                        .map(|s| if s % 2 == 1 { other_gpu } else { src_gpu })
                        .collect();
                    batch::record(
                        pass,
                        &warp.list,
                        (&dst, D3D12_RESOURCE_STATE_COMMON),
                        budget_gpu,
                        *shape,
                        &sources,
                        table_gpu,
                    );
                    let id = 1 + (i % shape.sources) as u64;
                    assert_eq!(table_of(table_ptr, *shape).place(id, offset, *kind), Ok(0));
                } else {
                    assert!(record_clamp_as(
                        &warp.clamp,
                        &warp.list,
                        (&dst, D3D12_RESOURCE_STATE_COMMON),
                        budget_gpu,
                        (&src, offset),
                        None,
                        (*kind, stride, 1),
                        false,
                    ));
                }
                // SAFETY: an open list; the records are readable as arguments.
                unsafe {
                    warp.list.ResourceBarrier(&[transition(
                        &dst,
                        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    warp.list
                        .CopyBufferRegion(&back, 0, &dst, 0, u64::from(stride));
                    warp.list.ResourceBarrier(&[transition(
                        &dst,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )]);
                }
                warp.submit_and_wait();
                // SAFETY: the list has run; mapped words.
                let budget: Vec<u32> = (0..7)
                    .map(|k| unsafe { budget_ptr.cast::<u32>().add(k).read_volatile() })
                    .collect();
                seen.push((read(back_ptr), budget));
            }
            // (A mesh record that asks for nothing notes nothing.)
            for (k, batched) in seen.iter().enumerate().skip(1) {
                assert_eq!(
                    &seen[0],
                    batched,
                    "record {i} of kind {kind}, {}: {:?}",
                    batch::Shape::ALL[k - 1],
                    records[i].1
                );
            }
        }
    }

    /// Records past the list's budget come out empty, and one read by many
    /// executions is charged for each.
    #[test]
    fn warp_batch_charges_every_execution() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        const BUDGET: u32 = 1 << 27;
        // 2^26 vertices each, as much as a draw is let run: two fill it.
        let cases = [(1u32, 3u64, 2usize), (2, 1, 1), (1, 1, 1), (3, 1, 0)];
        for ((shape, pass), (times, records, filled)) in batch_passes(&warp.device, false)
            .iter()
            .flat_map(|p| cases.map(|c| (p, c)))
        {
            let (_src, src_ptr, src_gpu) = warp.shared_buffer(64 << 10);
            let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
            let (back, back_ptr, _) = warp.shared_buffer(1024);
            let (_table, table_ptr, table_gpu) =
                warp.shared_buffer(batch::table_bytes(batch::WIDE_JOBS));
            let dst = warp.default_uav(64 << 10);
            batch::record(
                pass,
                &warp.list,
                (&dst, D3D12_RESOURCE_STATE_COMMON),
                budget_gpu,
                *shape,
                &vec![src_gpu; shape.sources],
                table_gpu,
            );
            // SAFETY: mapped buffers, which the list has not read yet.
            let mut table = unsafe {
                std::ptr::write_bytes(budget_ptr, 0, 256);
                for r in 0..records {
                    for (w, word) in [1u32 << 22, 16, 5, 6].into_iter().enumerate() {
                        src_ptr
                            .cast::<u32>()
                            .add(r as usize * 4 + w)
                            .write_volatile(word);
                    }
                }
                table_of(table_ptr, *shape)
            };
            for _ in 0..times {
                for r in 0..records {
                    assert_eq!(table.place(1, r * 16, 0), Ok(r * u64::from(batch::SLOT)));
                }
            }
            // SAFETY: an open list; the records are readable as arguments.
            unsafe {
                warp.list.ResourceBarrier(&[transition(
                    &dst,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                warp.list.CopyBufferRegion(&back, 0, &dst, 0, 256);
            }
            warp.submit_and_wait();
            // SAFETY: the list has run; mapped words.
            let (spent, out): (u32, Vec<u32>) = unsafe {
                (
                    budget_ptr.cast::<u32>().read_volatile(),
                    (0..records as usize)
                        .map(|r| {
                            back_ptr
                                .cast::<u32>()
                                .add(r * batch::SLOT as usize / 4)
                                .read_volatile()
                        })
                        .collect(),
                )
            };
            assert_eq!(
                out.iter().filter(|&&v| v == 1 << 22).count(),
                filled,
                "{shape}: {times} times {records}: {out:?}"
            );
            assert!(out.iter().all(|&v| v == 0 || v == 1 << 22));
            assert_eq!(spent, BUDGET.min((1 << 26) * times * records as u32));
        }
    }

    /// Option G: a mesh record of x groups with y and z at 0, as the title
    /// writes them (VKtory documents `[1593, 0, 0]`), is counted in the
    /// budget's sixth word by both clamps (the batch once for each execution
    /// that reads it), and runs no group by the D3D12 rule; with the rule of
    /// `VICTORY_MESH_ONE_DIM` it runs as (1593, 1, 1). A dispatch
    /// record of no group is counted in the seventh word.
    #[test]
    fn warp_flat_mesh_records_are_counted_and_run_one_dimensional_by_the_switch() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        let (src, src_ptr, src_gpu) = warp.shared_buffer(256);
        // A mesh record at 0, a dispatch record of no group at 32.
        for (at, words) in [(0usize, [1593u32, 0, 0]), (8, [0, 1, 1])] {
            for (w, word) in words.into_iter().enumerate() {
                // SAFETY: inside the mapping.
                unsafe { src_ptr.cast::<u32>().add(at + w).write_volatile(word) };
            }
        }
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (back, back_ptr, _) = warp.shared_buffer(256);
        let (_table, table_ptr, table_gpu) =
            warp.shared_buffer(batch::table_bytes(batch::WIDE_JOBS));
        let dst = warp.default_uav(256);
        let other = warp.default_uav(256);
        for one_dimensional in [false, true] {
            let single =
                make_with(&warp.device, SOURCE, one_dimensional).expect("the clamp must compile");
            let passes = batch_passes(&warp.device, one_dimensional);
            for batched in std::iter::once(None).chain(passes.iter().map(Some)) {
                // SAFETY: mapped words; nothing runs.
                unsafe { std::ptr::write_bytes(budget_ptr, 0, 256) };
                if let Some((shape, pass)) = batched {
                    batch::record(
                        pass,
                        &warp.list,
                        (&dst, D3D12_RESOURCE_STATE_COMMON),
                        budget_gpu,
                        *shape,
                        &vec![src_gpu; shape.sources],
                        table_gpu,
                    );
                    let mut table = table_of(table_ptr, *shape);
                    for _ in 0..2 {
                        assert_eq!(table.place(1, 0, 10), Ok(0));
                        assert_eq!(table.place(1, 32, 2), Ok(u64::from(batch::SLOT)));
                    }
                } else {
                    for (to, offset, kind, stride) in
                        [(&dst, 0u64, 10u32, 12u32), (&other, 32, 2, 12)]
                    {
                        assert!(record_clamp_as(
                            &single,
                            &warp.list,
                            (to, D3D12_RESOURCE_STATE_COMMON),
                            budget_gpu,
                            (&src, offset),
                            None,
                            (kind, stride, 1),
                            false,
                        ));
                    }
                }
                // SAFETY: an open list; the clamped records are arguments.
                unsafe {
                    warp.list.ResourceBarrier(&[transition(
                        &dst,
                        D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    warp.list.CopyBufferRegion(&back, 0, &dst, 0, 12);
                    warp.list.ResourceBarrier(&[transition(
                        &dst,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )]);
                    if batched.is_none() {
                        warp.list.ResourceBarrier(&[transition(
                            &other,
                            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                            D3D12_RESOURCE_STATE_COMMON,
                        )]);
                    }
                }
                warp.submit_and_wait();
                // SAFETY: the list has run; mapped words.
                let (mesh, notes) = unsafe {
                    (
                        [0, 1, 2].map(|w| back_ptr.cast::<u32>().add(w).read_volatile()),
                        [5, 6].map(|w| budget_ptr.cast::<u32>().add(w).read_volatile()),
                    )
                };
                let what = format!(
                    "one-dimensional {one_dimensional}, batched {:?}",
                    batched.map(|b| b.0)
                );
                let ran = if one_dimensional {
                    [1593, 1, 1]
                } else {
                    [1593, 0, 0]
                };
                assert_eq!(mesh, ran, "{what}");
                let executions = if batched.is_some() { 2 } else { 1 };
                assert_eq!(notes, [executions, executions], "{what}");
            }
        }
    }

    /// A record of a [`batch_run`]: its kind, its words, and how many
    /// executions read it.
    type Job = (u32, [u32; 5], u32);

    /// One pass of `shape` over `jobs` with `spent` of the budget spent:
    /// job `i` is a record of its own in source `i % shape.sources`, each
    /// source a buffer of its own. The records as clamped (the words of
    /// their kind) and the budget's first seven words.
    fn batch_run(
        warp: &mut WarpHarness,
        (shape, pass): &(batch::Shape, Clamp),
        jobs: &[Job],
        spent: u32,
    ) -> (Vec<Vec<u32>>, [u32; 7]) {
        let n = shape.sources;
        let bytes = (jobs.len().div_ceil(n) * 32).max(256) as u64;
        let sources: Vec<_> = (0..n).map(|_| warp.shared_buffer(bytes)).collect();
        for (i, (_, words, _)) in jobs.iter().enumerate() {
            for (w, &word) in words.iter().enumerate() {
                // SAFETY: inside the mapping.
                unsafe {
                    sources[i % n]
                        .1
                        .cast::<u32>()
                        .add(i / n * 8 + w)
                        .write_volatile(word)
                };
            }
        }
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (_table, table_ptr, table_gpu) = warp.shared_buffer(batch::table_bytes(shape.jobs));
        let places = (jobs.len() * batch::SLOT as usize).max(256) as u64;
        let dst = warp.default_uav(places);
        let (back, back_ptr, _) = warp.shared_buffer(places);
        // SAFETY: mapped words; nothing runs.
        unsafe {
            std::ptr::write_bytes(budget_ptr, 0, 256);
            budget_ptr.cast::<u32>().write_volatile(spent);
        }
        let gpus: Vec<u64> = sources.iter().map(|s| s.2).collect();
        batch::record(
            pass,
            &warp.list,
            (&dst, D3D12_RESOURCE_STATE_COMMON),
            budget_gpu,
            *shape,
            &gpus,
            table_gpu,
        );
        let mut table = table_of(table_ptr, *shape);
        for (i, &(kind, _, times)) in jobs.iter().enumerate() {
            for _ in 0..times {
                assert_eq!(
                    table.place(1 + (i % n) as u64, (i / n * 32) as u64, kind),
                    Ok(i as u64 * u64::from(batch::SLOT))
                );
            }
        }
        // SAFETY: an open list; the records are readable as arguments.
        unsafe {
            warp.list.ResourceBarrier(&[transition(
                &dst,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            warp.list.CopyBufferRegion(&back, 0, &dst, 0, places);
        }
        warp.submit_and_wait();
        // SAFETY: the list has run; mapped words.
        let word = |p: *mut u8, i: usize| unsafe { p.cast::<u32>().add(i).read_volatile() };
        let out = jobs
            .iter()
            .enumerate()
            .map(|(i, &(kind, _, _))| {
                (0..batch::words(kind).unwrap() as usize)
                    .map(|w| word(back_ptr, i * 8 + w))
                    .collect()
            })
            .collect();
        (out, std::array::from_fn(|w| word(budget_ptr, w)))
    }

    /// A batch charges its records in lane order in every shape, as the
    /// clamp of one execution does
    /// (`warp_a_group_charges_its_records_in_lane_order`).
    #[test]
    fn warp_batches_charge_their_records_in_lane_order() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        let jobs: Vec<Job> = [100, 250, 50, 100]
            .map(|c| (0, [c, 1, 7, 9, 0], 1))
            .to_vec();
        for pass in &batch_passes(&warp.device, false) {
            let (out, budget) = batch_run(&mut warp, pass, &jobs, (1 << 27) - 300);
            let shape = pass.0;
            assert_eq!(out[0], [100, 1, 7, 9], "{shape}: the first record fits");
            for (i, record) in out.iter().enumerate().skip(1) {
                assert_eq!(record, &[0, 0, 7, 9], "{shape}: record {i} runs empty");
            }
            assert_eq!(
                (budget[0], budget[3]),
                (1 << 27, 3),
                "{shape}: the record that did not fit took the rest"
            );
        }
    }

    /// As `warp_budget_saturates_without_wraparound_and_preserves_draw_fields`
    /// for batches of every shape: two draws of 2^26 fill the budget, it does
    /// not wrap, and the words a clamp does not bound are as they were.
    #[test]
    fn warp_batches_saturate_the_budget_and_keep_draw_fields() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        let jobs: Vec<Job> = (0..128u32)
            .map(|i| {
                let count = if i < 127 { 1 << 22 } else { 1 << 23 };
                let base = (-200 + i as i32) as u32;
                (1, [count, u32::MAX, 1000 + i, base, 5000 + i], 1)
            })
            .collect();
        for pass in &batch_passes(&warp.device, false) {
            let (out, budget) = batch_run(&mut warp, pass, &jobs, 0);
            let shape = pass.0;
            assert_eq!(budget[0], 1 << 27, "{shape}");
            let mut kept = 0;
            for (i, record) in out.iter().enumerate() {
                if record[..2] == [1 << 22, 16] {
                    kept += 1;
                } else {
                    assert_eq!(record[..2], [0, 0], "{shape}: record {i}");
                }
                assert_eq!(record[2..], jobs[i].1[2..], "{shape}: record {i}");
            }
            assert_eq!(kept, 2, "{shape}");
        }
    }

    /// A wide table of 1,024 jobs whose budget runs out at job 700, past
    /// where the groups of 64 met: 700 run, the rest run empty and are told,
    /// and the budget is full. With the prefix sum they are the first 700.
    #[test]
    fn warp_wide_batches_run_out_at_job_700() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        // 700 of these fit 2^27, 701 do not.
        const COST: u32 = 191_739;
        let jobs: Vec<Job> = (0..1024).map(|i| (0, [COST, 1, i, 0, 0], 1)).collect();
        let passes = batch_passes(&warp.device, false);
        for pass in passes.iter().filter(|p| p.0.jobs == batch::WIDE_JOBS) {
            let (out, budget) = batch_run(&mut warp, pass, &jobs, 0);
            let shape = pass.0;
            let mut kept = Vec::new();
            for (i, record) in out.iter().enumerate() {
                if record[..2] == [COST, 1] {
                    kept.push(i);
                } else {
                    assert_eq!(record[..2], [0, 0], "{shape}: record {i}");
                }
                assert_eq!(record[2], i as u32, "{shape}: record {i}");
            }
            assert_eq!(kept.len(), 700, "{shape}");
            if shape.scan {
                assert_eq!(kept, (0..700).collect::<Vec<_>>(), "{shape}: in lane order");
            }
            assert_eq!((budget[0], budget[3]), (1 << 27, 324), "{shape}");
        }
    }

    /// A job from each source a pass has reads its own source.
    #[test]
    fn warp_batches_read_every_source() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        for pass in &batch_passes(&warp.device, false) {
            let n = pass.0.sources as u32;
            let jobs: Vec<Job> = (0..n).map(|i| (2, [i + 1, 1, 1, 0, 0], 1)).collect();
            let (out, budget) = batch_run(&mut warp, pass, &jobs, 0);
            for (i, record) in out.iter().enumerate() {
                assert_eq!(record, &[i as u32 + 1, 1, 1], "{}: source {i}", pass.0);
            }
            assert_eq!(budget[0], 64 * n * (n + 1) / 2, "{}", pass.0);
        }
    }

    /// A table of one job, read by three executions.
    #[test]
    fn warp_a_batch_of_one_job() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        for pass in &batch_passes(&warp.device, false) {
            let (out, budget) = batch_run(&mut warp, pass, &[(2, [5, 1, 1, 0, 0], 3)], 0);
            assert_eq!(out, [[5, 1, 1]], "{}", pass.0);
            assert_eq!(budget[0], 5 * 64 * 3, "{}", pass.0);
        }
    }

    /// Records that cost nothing still run after one that did not fit took
    /// the rest; those after it that cost something run empty.
    #[test]
    fn warp_free_records_after_a_refused_one_still_run() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        let jobs: [Job; 6] = [
            (0, [10, 1, 7, 0, 0], 1),
            (0, [200, 1, 7, 0, 0], 1),
            (0, [0, 5, 7, 0, 0], 1),
            (0, [5, 1, 7, 0, 0], 1),
            (2, [0, 1, 1, 0, 0], 1),
            (10, [3, 1, 1, 0, 0], 1),
        ];
        for pass in &batch_passes(&warp.device, false) {
            let (out, budget) = batch_run(&mut warp, pass, &jobs, (1 << 27) - 100);
            let ran: [&[u32]; 6] = [
                &[10, 1, 7, 0],
                &[0, 0, 7, 0],
                &[0, 5, 7, 0],
                &[0, 0, 7, 0],
                &[0, 1, 1],
                &[0, 0, 0],
            ];
            assert_eq!(out, ran, "{}", pass.0);
            assert_eq!((budget[0], budget[3]), (1 << 27, 3), "{}", pass.0);
        }
    }

    /// A clamp of one execution, a window and two batch passes in one list,
    /// with no barrier between them but their own: the budget ends at the
    /// sum of what each charged, so each pass sees what the one before
    /// wrote (the prefix sum's pass reads and writes the budget without
    /// atomics).
    #[test]
    fn warp_clamps_windows_and_batches_charge_one_budget() {
        let Some(mut warp) = WarpHarness::new() else {
            return;
        };
        // Dispatch records 32 bytes apart: 3 groups for the clamp of one, 4
        // and 5 for the window, 6 and 7 (read twice) for the batches.
        let src = dispatch_records(&warp, &[3, 4, 5, 6, 7], 32);
        // SAFETY: a live buffer.
        let src_gpu = unsafe { src.GetGPUVirtualAddress() };
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let step = batch::table_bytes(batch::WIDE_JOBS).next_multiple_of(256);
        let (_tables, tables_ptr, tables_gpu) = warp.shared_buffer(2 * step);
        for (shape, pass) in &batch_passes(&warp.device, false) {
            let dsts: Vec<ID3D12Resource> = (0..4).map(|_| warp.default_uav(256)).collect();
            let common = D3D12_RESOURCE_STATE_COMMON;
            // SAFETY: mapped words; nothing runs.
            unsafe { std::ptr::write_bytes(budget_ptr, 0, 256) };
            assert!(record_clamp_as(
                &warp.clamp,
                &warp.list,
                (&dsts[0], common),
                budget_gpu,
                (&src, 0),
                None,
                (2, 12, 1),
                false,
            ));
            assert!(record_clamp_as(
                &warp.clamp,
                &warp.list,
                (&dsts[1], common),
                budget_gpu,
                (&src, 32),
                None,
                (2, 32, 2),
                true,
            ));
            for (k, (record, times)) in [(3u64, 1), (4, 2)].into_iter().enumerate() {
                let at = k as u64 * step;
                batch::record(
                    pass,
                    &warp.list,
                    (&dsts[2 + k], common),
                    budget_gpu,
                    *shape,
                    &vec![src_gpu; shape.sources],
                    tables_gpu + at,
                );
                // SAFETY: inside the mapping.
                let mut table = table_of(unsafe { tables_ptr.add(at as usize) }, *shape);
                for _ in 0..times {
                    assert_eq!(table.place(1, record * 32, 2), Ok(0));
                }
            }
            warp.submit_and_wait();
            // SAFETY: the list has run; a mapped word.
            let spent = unsafe { budget_ptr.cast::<u32>().read_volatile() };
            assert_eq!(spent, 64 * (3 + 4 + 5 + 6 + 2 * 7), "{shape}");
        }
    }

    /// The check at the batched clamp's first use ([`batch::checked`]) finds
    /// the pass of every new shape the same as the old one, and tells a pass
    /// that lets records run past the budget.
    #[test]
    fn warp_batch_passes_pass_their_check() {
        let Some(warp) = WarpHarness::new() else {
            return;
        };
        for &shape in &batch::Shape::ALL[1..] {
            if let Err(e) = batch::checked(&warp.device, shape) {
                panic!("{shape}: {e}");
            }
        }
        let scan = batch::Shape::ALL[3];
        let right = "pref > BUDGET - start";
        assert!(batch::source(scan).contains(right));
        let wrong = batch::source(scan).replace(right, "pref > BUDGET + 64 - start");
        assert!(batch::checked_as(&warp.device, scan, &wrong).is_err());
    }

    /// As `warp_batch_passes_pass_their_check` on the card the host runs on.
    #[test]
    fn host_batch_passes_pass_their_check() {
        let Some(host) = super::host() else {
            return;
        };
        for &shape in &batch::Shape::ALL[1..] {
            if let Err(e) = batch::checked(&host.device, shape) {
                panic!("{shape}: {e}");
            }
        }
    }

    /// Two batches through a host list, twice (the second recording finds
    /// the scratch buffer as the first one's end left it): executions with
    /// nothing between them read what they asked for, of two source buffers,
    /// the second batch while the first one's places are still read. With
    /// the debug layer on no barrier names a state the buffer is not in.
    #[test]
    fn host_list_batches() {
        let Some(host) = super::host() else {
            return;
        };
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
        let signature = one_argument(&host.device, 2, 12);
        let mut sources = Vec::new();
        for first in [1u32, 100] {
            let Some((buffer, ptr)) = host.shared_buffer(1024) else {
                return;
            };
            for i in 0..16u32 {
                for (w, word) in [first + i, 1, 1].into_iter().enumerate() {
                    // SAFETY: inside the mapping.
                    unsafe {
                        ptr.cast::<u32>()
                            .add(i as usize * 8 + w)
                            .write_volatile(word)
                    };
                }
            }
            sources.push(buffer);
        }
        let Some((hits_buf, hits_ptr)) = host.shared_buffer(256) else {
            return;
        };
        // SAFETY: a live buffer.
        let hits_gpu = unsafe { hits_buf.GetGPUVirtualAddress() };
        for _ in 0..2 {
            // SAFETY: the mapping holds 256 bytes; nothing runs.
            unsafe { std::ptr::write_bytes(hits_ptr, 0, 256) };
            let mut expected = 0;
            // More batches than one scratch buffer holds.
            for k in 0..12u32 {
                let (mut table, scratch) = open_batch(
                    &list,
                    (1, &sources[0]),
                    &[(1, sources[0].clone()), (2, sources[1].clone())],
                )
                .unwrap();
                // SAFETY: an open list; the worker's root signature and
                // pipeline; buffers the test holds until the list has run.
                unsafe {
                    list.list.SetComputeRootSignature(&worker.root);
                    list.list.SetPipelineState(&worker.pso);
                    list.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                }
                for (id, record) in [(1u64, 3 + k % 4), (2, 5), (1, 0), (2, 5)] {
                    let at = table.place(id, u64::from(record) * 32, 2).unwrap();
                    // SAFETY: as above.
                    unsafe {
                        list.list
                            .ExecuteIndirect(&signature, 1, &scratch, at, None, 0)
                    };
                    expected += record + if id == 1 { 1 } else { 100 };
                }
            }
            list.close();
            assert_eq!(host.log_messages(), None, "the debug layer found an error");
            host.execute(&[&list]);
            list.reset();
            // SAFETY: the list has run; a mapped buffer.
            let hits = unsafe { (hits_ptr as *const u32).read_volatile() };
            assert_eq!(hits, expected, "every execution runs what it asked for");
        }
    }

    /// Executions held back and joined ([`merge`]): a run held by the
    /// list's recorder is recorded before the next thing recorded into the
    /// list, and by the list's close at the latest, as one execution of its
    /// records a batch's slots apart with a signature of that stride; each
    /// record runs once. The first run's work lands where the list pointed
    /// when it was held, not where the call after it points. With the debug
    /// layer on, nothing recorded is invalid.
    #[test]
    fn host_list_records_held_runs() {
        let Some(host) = super::host() else {
            return;
        };
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let worker = compile_cs(&host.device, WORKER_CS).expect("worker shader must compile");
        let one = one_argument(&host.device, 2, 12);
        let joined = one_argument(&host.device, 2, batch::SLOT);
        let Some((source, ptr)) = host.shared_buffer(1024) else {
            return;
        };
        // Dispatch records 32 bytes apart, of 1 to 8 groups.
        for i in 0..8u32 {
            for (w, word) in [i + 1, 1, 1].into_iter().enumerate() {
                // SAFETY: inside the mapping.
                unsafe {
                    ptr.cast::<u32>()
                        .add(i as usize * 8 + w)
                        .write_volatile(word)
                };
            }
        }
        let mut hits = Vec::new();
        for _ in 0..2 {
            let Some((buffer, at)) = host.shared_buffer(256) else {
                return;
            };
            // SAFETY: a live buffer; the mapping holds 256 bytes and nothing runs.
            let gpu = unsafe {
                std::ptr::write_bytes(at, 0, 256);
                buffer.GetGPUVirtualAddress()
            };
            hits.push((buffer, at, gpu));
        }
        let (mut table, scratch) = open_batch(&list, (1, &source), &[(1, source.clone())]).unwrap();
        // SAFETY: an open list; the worker's root signature and pipeline;
        // buffers the test holds until the list has run.
        unsafe {
            list.list.SetComputeRootSignature(&worker.root);
            list.list.SetPipelineState(&worker.pso);
            list.list.SetComputeRootUnorderedAccessView(0, hits[0].2);
        }
        // Records 0 to 2 held as one run, then 3 and 4.
        for records in [0..3u64, 3..5] {
            for r in records.clone() {
                let at = table.place(1, r * 32, 2).unwrap();
                if r == records.start {
                    list.list.hold(merge::Held {
                        signature: one.clone(),
                        buffer: scratch.clone(),
                        at,
                        records: 1,
                    });
                } else {
                    assert!(list.list.join(joined.clone()), "the run is held");
                }
            }
            if records.start == 0 {
                // The next thing recorded: the run held back goes first, so
                // its work still lands in the first buffer.
                // SAFETY: as above.
                unsafe { list.list.SetComputeRootUnorderedAccessView(0, hits[1].2) };
                assert!(!list.list.join(joined.clone()), "nothing is held after a use of the list");
            }
        }
        list.close();
        assert!(!list.list.join(joined.clone()), "the close recorded what was held");
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        // SAFETY: the list has run; mapped buffers.
        let [first, second] = [0, 1].map(|i| unsafe { (hits[i].1 as *const u32).read_volatile() });
        assert_eq!(first, 1 + 2 + 3, "every record of the first run runs once, before the call after it");
        assert_eq!(second, 4 + 5, "every record of the second run runs once");
    }

    /// What clamps of a frame cost on the card one by one and in batches
    /// (ignored: a measurement): 2,355 executions of an empty dispatch, in
    /// 49 lists' worth of runs, as in the captured frame.
    #[test]
    #[ignore]
    fn batch_costs() {
        let Some(mut gpu) = WarpHarness::on(false) else {
            return;
        };
        const EXECUTIONS: u32 = 2355;
        let shape = batch::Shape::OLD;
        let pass =
            make_from(&gpu.device, &batch::source(shape)).expect("the batched clamp must compile");
        let table_bytes = batch::table_bytes(shape.jobs);
        let sig = gpu.signature(2, 12);
        let groups: Vec<u32> = vec![1; 2048];
        let src = dispatch_records(&gpu, &groups, 32);
        // SAFETY: a live buffer.
        let src_gpu = unsafe { src.GetGPUVirtualAddress() };
        let budget = gpu.default_uav(256);
        let hits = gpu.default_uav(256);
        // SAFETY: live buffers.
        let (budget_gpu, hits_gpu) =
            unsafe { (budget.GetGPUVirtualAddress(), hits.GetGPUVirtualAddress()) };
        let (_tables, tables_ptr, tables_gpu) = gpu.shared_buffer(table_bytes * 2400);
        let dst = gpu.default_uav(4 << 20);
        for run in [0u32, 2355 / 49, 5, 1] {
            let mut best = f64::MAX;
            for _ in 0..6 {
                let mut state = D3D12_RESOURCE_STATE_COMMON;
                let mut table = batch::Table::default();
                for i in 0..EXECUTIONS {
                    if run == 0 {
                        assert!(record_clamp_as(
                            &gpu.clamp,
                            &gpu.list,
                            (&dst, state),
                            budget_gpu,
                            (&src, u64::from(i % 2048) * 32),
                            None,
                            (2, 12, 1),
                            false
                        ));
                    } else if i % run == 0 {
                        let k = u64::from(i / run) * table_bytes;
                        batch::record(
                            &pass,
                            &gpu.list,
                            (&dst, state),
                            budget_gpu,
                            shape,
                            &[src_gpu; batch::SOURCES],
                            tables_gpu + k,
                        );
                        // SAFETY: the mapped table; the list has not run.
                        table = table_of(unsafe { tables_ptr.add(k as usize) }, shape);
                    }
                    state = D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT;
                    let at = if run == 0 {
                        0
                    } else {
                        table.place(1, u64::from(i % 2048) * 32, 2).unwrap()
                    };
                    // SAFETY: an open list; live buffers.
                    unsafe {
                        if run == 0 || i % run == 0 {
                            gpu.list.SetComputeRootSignature(&gpu.worker.root);
                            gpu.list.SetPipelineState(&gpu.worker.pso);
                            gpu.list.SetComputeRootUnorderedAccessView(0, hits_gpu);
                        }
                        gpu.list.ExecuteIndirect(&sig, 1, &dst, at, None, 0);
                    }
                }
                let t = crate::clock::Instant::now();
                gpu.submit_and_wait();
                best = best.min(t.elapsed().as_secs_f64() * 1e3);
            }
            let what = if run == 0 {
                "each clamped on its own".to_owned()
            } else {
                format!("a batch every {run}")
            };
            println!("{EXECUTIONS} indirect dispatches, {what}: {best:.2} ms");
        }
    }

    /// PengVIn #1976 (D48): indirect dispatches with > 2^20 total groups (within
    /// 65,535 per axis and list budget) and indirect draws with >= 2^23 vertices
    /// (bounded by `DRAW_WORK = 2^26`) pass through cleanly, while invalid
    /// per-axis y/z > 65,535 dispatches are zeroed without charging the budget.
    #[test]
    fn warp_allows_large_draws_and_multi_axis_dispatches_within_budget() {
        let Some(mut warp) = WarpHarness::new().or_else(|| WarpHarness::on(false)) else {
            return;
        };
        let passes = batch_passes(&warp.device, mesh_one_dimensional());
        let cases: &[(u32, [u32; 5], &[u32], u32)] = &[
            // 65,535 * 20 * 1 = 1,310,700 groups (> 2^20, <= BUDGET/64 = 2^21).
            (2, [65_535, 20, 1, 0, 0], &[65_535, 20, 1], 65_535 * 20 * 64),
            // Draws with >= 2^23 vertices pass through; instances cap to 2^26 / count.
            (0, [1 << 23, 1, 7, 9, 0], &[1 << 23, 1, 7, 9], 1 << 23),
            (1, [1 << 24, 10, 3, 4, 5], &[1 << 24, 4, 3, 4, 5], 1 << 26),
            // Invalid per-axis y or z > 65,535 zero cleanly without spending budget.
            (2, [10, 65_536, 1, 0, 0], &[0, 0, 0], 0),
            (2, [10, 1, 65_536, 0, 0], &[0, 0, 0], 0),
        ];
        let (src, src_ptr, _) = warp.shared_buffer(256);
        let (_budget, budget_ptr, budget_gpu) = warp.shared_buffer(256);
        let (back, back_ptr, _) = warp.shared_buffer(256);
        let dst = warp.default_uav(256);
        for &(kind, input, expected, expected_cost) in cases {
            // Check single-execution clamp (`SOURCE`).
            let words = batch::words(kind).unwrap();
            let stride = words * 4;
            // SAFETY: mapped buffers of 256 bytes; nothing in flight.
            unsafe {
                std::ptr::write_bytes(budget_ptr, 0, 256);
                for (w, &val) in input.iter().enumerate() {
                    src_ptr.cast::<u32>().add(w).write_volatile(val);
                }
            }
            assert!(record_clamp_as(
                &warp.clamp,
                &warp.list,
                (&dst, D3D12_RESOURCE_STATE_COMMON),
                budget_gpu,
                (&src, 0),
                None,
                (kind, stride, 1),
                false,
            ));
            // SAFETY: open list; clamp left `dst` in `INDIRECT_ARGUMENT`.
            unsafe {
                warp.list.ResourceBarrier(&[transition(
                    &dst,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                warp.list
                    .CopyBufferRegion(&back, 0, &dst, 0, u64::from(stride));
                warp.list.ResourceBarrier(&[transition(
                    &dst,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            warp.submit_and_wait();
            let single_out: Vec<u32> = (0..words as usize)
                // SAFETY: GPU work completed; `back_ptr` holds `stride` bytes.
                .map(|w| unsafe { back_ptr.cast::<u32>().add(w).read_volatile() })
                .collect();
            // SAFETY: GPU work completed; `budget_ptr` holds 7 words.
            let single_budget = unsafe { budget_ptr.cast::<u32>().read_volatile() };
            assert_eq!(
                single_out.as_slice(),
                expected,
                "single clamp: input {input:?}"
            );
            assert_eq!(
                single_budget, expected_cost,
                "single clamp budget: input {input:?}"
            );

            // Check every batched shape (`RECORD`).
            let jobs: [Job; 1] = [(kind, input, 1)];
            for pass in &passes {
                let (out, budget) = batch_run(&mut warp, pass, &jobs, 0);
                assert_eq!(out[0].as_slice(), expected, "{}: input {input:?}", pass.0);
                assert_eq!(budget[0], expected_cost, "{}: budget for {input:?}", pass.0);
            }
        }
    }
}

/// The benchmark of the clamp and its barriers (ignored by default).
#[cfg(test)]
mod bench;

/// The floor of the stack and what lifts a dispatch above it (ignored by
/// default: measurements on the card).
#[cfg(test)]
mod floor;

/// What one small draw costs this card, bare and with one thing changed
/// between every two draws: a measurement, not a check (it asserts only
/// that the card answered). The timing run of the lit scene (run 187) has
/// some 11,000 small commands a frame at 5 to 16 microseconds each, and no
/// log says whether that is what we put around a command or what the card
/// takes for one. Each variant here is 10,000 one-triangle draws into a
/// 2560x1440 target, timed on the card by one pair of timestamps around
/// the whole batch (not one per command, which would time the stamps).
///
/// Run by name, no game needed:
/// `cargo test -p victory-gpu --release -- --ignored bare_command_cost --nocapture`
#[cfg(test)]
mod bare_cost {
    use windows::Win32::Foundation::{HANDLE, RECT};
    use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::{Interface, s};

    use crate::host::{compile, transition};

    /// Draws in a batch.
    const DRAWS: u32 = 10_000;
    const WIDTH: u32 = 2560;
    const HEIGHT: u32 = 1440;

    /// One small triangle in the middle of the target (about 180 pixels),
    /// and two pixel programs that read one texel of a texture through a
    /// table, so that the view heap set is in use.
    const DRAW: &str = r#"
#define RS "DescriptorTable(SRV(t0))"
Texture2D<float4> image : register(t0);
[RootSignature(RS)]
float4 corner(uint i : SV_VertexID) : SV_Position {
    float2 p = float2((i << 1) & 2, i & 2);
    return float4(p * 0.02 - 0.01, 0.5, 1.0);
}
[RootSignature(RS)]
float4 first(float4 at : SV_Position) : SV_Target {
    return image.Load(int3(0, 0, 0));
}
[RootSignature(RS)]
float4 second(float4 at : SV_Position) : SV_Target {
    return 1.0 - image.Load(int3(0, 0, 0));
}
"#;

    /// A compute pass of next to nothing, as our clamp of an indirect
    /// record is: one group of one thread that writes one word.
    const WORK: &str = r#"
#define RS "UAV(u0)"
RWByteAddressBuffer words : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void work() {
    words.Store(0, words.Load(0) + 1);
}
"#;

    /// What changes between every two draws of a batch.
    #[derive(Clone, Copy, PartialEq)]
    enum Between {
        /// Nothing.
        Nothing,
        /// The pipeline: two alternate.
        Pipeline,
        /// A second texture goes from target to shader read and back.
        BarrierPair,
        /// The depth texture bound for testing goes from write to read or
        /// back.
        DepthMove,
        /// The pair of descriptor heaps: two pairs alternate.
        Heaps,
        /// The colour target: two alternate.
        Targets,
        /// A compute pass of ours of one group, and the pipeline back.
        Compute,
        /// The same between two waits for every earlier shader write, as
        /// the clamp records them.
        ComputeWithWaits,
    }

    struct Rig {
        queue: ID3D12CommandQueue,
        allocator: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
        fence: ID3D12Fence,
        submitted: u64,
        event: HANDLE,
        root: ID3D12RootSignature,
        pipelines: [ID3D12PipelineState; 2],
        work_root: ID3D12RootSignature,
        work: ID3D12PipelineState,
        words: ID3D12Resource,
        other: ID3D12Resource,
        depth: ID3D12Resource,
        /// Kept alive: the views below name them.
        _kept: Vec<ID3D12Resource>,
        _target_heaps: [ID3D12DescriptorHeap; 2],
        heap_pairs: [[Option<ID3D12DescriptorHeap>; 2]; 2],
        tables: [D3D12_GPU_DESCRIPTOR_HANDLE; 2],
        targets: [D3D12_CPU_DESCRIPTOR_HANDLE; 2],
        _depth_written: D3D12_CPU_DESCRIPTOR_HANDLE,
        depth_tested: D3D12_CPU_DESCRIPTOR_HANDLE,
        stamps: ID3D12QueryHeap,
        back: ID3D12Resource,
        card: String,
    }

    fn texture(
        device: &ID3D12Device,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: flags,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain texture creation.
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
                .unwrap();
        }
        out.unwrap()
    }

    fn buffer(
        device: &ID3D12Device,
        size: u64,
        kind: D3D12_HEAP_TYPE,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: kind,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: plain buffer creation.
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
                .unwrap();
        }
        out.unwrap()
    }

    fn heap(
        device: &ID3D12Device,
        kind: D3D12_DESCRIPTOR_HEAP_TYPE,
        count: u32,
        visible: bool,
    ) -> ID3D12DescriptorHeap {
        let flags = if visible {
            D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
        } else {
            D3D12_DESCRIPTOR_HEAP_FLAG_NONE
        };
        // SAFETY: plain heap creation.
        unsafe {
            device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: count,
                    Flags: flags,
                    NodeMask: 0,
                })
                .unwrap()
        }
    }

    fn pipeline(
        device: &ID3D12Device,
        root: &ID3D12RootSignature,
        vs: &[u8],
        ps: &[u8],
    ) -> ID3D12PipelineState {
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
        let mut formats = [DXGI_FORMAT(0); 8];
        formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        // SAFETY: the description points at live data and never releases
        // its pointer to the root signature.
        unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(root),
                VS: code(vs),
                PS: code(ps),
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Depth is tested and never written, so the texture may be
                // in the write state or in the read state under one view.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D12_COMPARISON_FUNC_LESS_EQUAL,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                DSVFormat: DXGI_FORMAT_D32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc).unwrap()
        }
    }

    impl Rig {
        /// The default adapter, as the layer takes it; `None` without one
        /// or on a software adapter.
        fn new() -> Option<Self> {
            let vs = compile(DRAW, s!("corner"), s!("vs_5_1")).ok()?;
            let ps = [
                compile(DRAW, s!("first"), s!("ps_5_1")).ok()?,
                compile(DRAW, s!("second"), s!("ps_5_1")).ok()?,
            ];
            let cs = compile(WORK, s!("work"), s!("cs_5_1")).ok()?;
            // SAFETY: plain object creation on a device of our own; the
            // views are made in heaps that live as long as the rig.
            unsafe {
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
                let device = device?;
                let desc = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                    .and_then(|factory| {
                        factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid())
                    })
                    .ok()?
                    .cast::<IDXGIAdapter1>()
                    .ok()?
                    .GetDesc1()
                    .ok()?;
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    return None;
                }
                let card = String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .to_owned();
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                        ..Default::default()
                    })
                    .ok()?;
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .ok()?;
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                let event = CreateEventW(None, false, false, None).ok()?;

                let root: ID3D12RootSignature = device.CreateRootSignature(0, &vs[..]).ok()?;
                let pipelines = [
                    pipeline(&device, &root, &vs, &ps[0]),
                    pipeline(&device, &root, &vs, &ps[1]),
                ];
                let work_root: ID3D12RootSignature = device.CreateRootSignature(0, &cs[..]).ok()?;
                let work: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&work_root),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: cs.as_ptr().cast(),
                            BytecodeLength: cs.len(),
                        },
                        ..Default::default()
                    })
                    .ok()?;

                let size = (WIDTH, HEIGHT);
                let colour = |state| {
                    texture(
                        &device,
                        size,
                        DXGI_FORMAT_R8G8B8A8_UNORM,
                        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        state,
                    )
                };
                let target = [
                    colour(D3D12_RESOURCE_STATE_RENDER_TARGET),
                    colour(D3D12_RESOURCE_STATE_RENDER_TARGET),
                ];
                let other = colour(D3D12_RESOURCE_STATE_RENDER_TARGET);
                let depth = texture(
                    &device,
                    size,
                    DXGI_FORMAT_D32_FLOAT,
                    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                    D3D12_RESOURCE_STATE_DEPTH_WRITE,
                );
                let image = texture(
                    &device,
                    (4, 4),
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                );
                let words = buffer(
                    &device,
                    64 << 10,
                    D3D12_HEAP_TYPE_DEFAULT,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                );
                let back = buffer(
                    &device,
                    16,
                    D3D12_HEAP_TYPE_READBACK,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let mut stamps: Option<ID3D12QueryHeap> = None;
                device
                    .CreateQueryHeap(
                        &D3D12_QUERY_HEAP_DESC {
                            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                            Count: 2,
                            NodeMask: 0,
                        },
                        &mut stamps,
                    )
                    .ok()?;
                let stamps = stamps?;

                // Target and depth views.
                let rtvs = heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2, false);
                let rtv_step = device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)
                    as usize;
                let mut targets = [rtvs.GetCPUDescriptorHandleForHeapStart(); 2];
                targets[1].ptr += rtv_step;
                device.CreateRenderTargetView(&target[0], None, targets[0]);
                device.CreateRenderTargetView(&target[1], None, targets[1]);
                let dsvs = heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 2, false);
                let dsv_step = device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV)
                    as usize;
                let depth_written = dsvs.GetCPUDescriptorHandleForHeapStart();
                let mut depth_tested = depth_written;
                depth_tested.ptr += dsv_step;
                device.CreateDepthStencilView(&depth, None, depth_written);
                let tested = D3D12_DEPTH_STENCIL_VIEW_DESC {
                    Format: DXGI_FORMAT_D32_FLOAT,
                    ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                    Flags: D3D12_DSV_FLAG_READ_ONLY_DEPTH,
                    ..Default::default()
                };
                device.CreateDepthStencilView(&depth, Some(&tested), depth_tested);

                // Two pairs of shader-visible heaps: views (one view of the
                // small texture each) and samplers (none used).
                let view_heaps = [
                    heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, true),
                    heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, true),
                ];
                let sampler_heaps = [
                    heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 1, true),
                    heap(&device, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 1, true),
                ];
                for views in &view_heaps {
                    device.CreateShaderResourceView(
                        &image,
                        None,
                        views.GetCPUDescriptorHandleForHeapStart(),
                    );
                }
                let tables = [
                    view_heaps[0].GetGPUDescriptorHandleForHeapStart(),
                    view_heaps[1].GetGPUDescriptorHandleForHeapStart(),
                ];
                let heap_pairs = [
                    [Some(view_heaps[0].clone()), Some(sampler_heaps[0].clone())],
                    [Some(view_heaps[1].clone()), Some(sampler_heaps[1].clone())],
                ];

                // The first list: both targets and the depth texture cleared.
                list.ClearRenderTargetView(targets[0], &[0.0; 4], None);
                list.ClearRenderTargetView(targets[1], &[0.0; 4], None);
                list.ClearDepthStencilView(depth_written, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
                let [first_target, second_target] = target;
                let mut rig = Rig {
                    queue,
                    allocator,
                    list,
                    fence,
                    submitted: 0,
                    event,
                    root,
                    pipelines,
                    work_root,
                    work,
                    words,
                    other,
                    depth,
                    _kept: vec![first_target, second_target, image],
                    _target_heaps: [rtvs, dsvs],
                    heap_pairs,
                    tables,
                    targets,
                    _depth_written: depth_written,
                    depth_tested,
                    stamps,
                    back,
                    card,
                };
                rig.finish();
                Some(rig)
            }
        }

        /// Closes the open list, runs it, waits for the card and opens the
        /// list again.
        fn finish(&mut self) {
            self.submitted += 1;
            // SAFETY: our list, queue and fence; the allocator is reset
            // only after the card finished everything recorded from it.
            unsafe {
                self.list.Close().unwrap();
                let run: ID3D12CommandList = self.list.cast().unwrap();
                self.queue.ExecuteCommandLists(&[Some(run)]);
                self.queue.Signal(&self.fence, self.submitted).unwrap();
                self.fence
                    .SetEventOnCompletion(self.submitted, self.event)
                    .unwrap();
                WaitForSingleObject(self.event, INFINITE);
                self.allocator.Reset().unwrap();
                self.list.Reset(&self.allocator, None).unwrap();
            }
        }

        /// What every list starts with: a new list has nothing set.
        fn begin(&self) {
            let l = &self.list;
            // SAFETY: an open list and live objects and views.
            unsafe {
                l.SetDescriptorHeaps(&self.heap_pairs[0]);
                l.SetGraphicsRootSignature(&self.root);
                l.SetPipelineState(&self.pipelines[0]);
                l.SetGraphicsRootDescriptorTable(0, self.tables[0]);
                l.OMSetRenderTargets(1, Some(&self.targets[0]), false, Some(&self.depth_tested));
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: WIDTH as f32,
                    Height: HEIGHT as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                l.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: WIDTH as i32,
                    bottom: HEIGHT as i32,
                }]);
                // A triangle list.
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(4));
            }
        }

        /// One batch of [`DRAWS`] draws in `lists` lists run one by one,
        /// with `between` recorded before every draw: the microseconds a
        /// draw took on the card, and the milliseconds recording took.
        fn batch(&mut self, between: Between, lists: u32) -> (f64, f64) {
            let (target, read, written, tested) = (
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_DEPTH_WRITE,
                D3D12_RESOURCE_STATE_DEPTH_READ,
            );
            let started = crate::clock::Instant::now();
            let mut drawn = 0u32;
            for part in 0..lists {
                let l = &self.list;
                // SAFETY: an open list; our query heap; live objects.
                unsafe {
                    if part == 0 {
                        l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    }
                }
                self.begin();
                // SAFETY: an open list with everything set; live objects.
                // Every state moved is moved back within the batch (the
                // draws of a list are an even number).
                unsafe {
                    for _ in 0..DRAWS / lists {
                        let odd = (drawn % 2) as usize;
                        match between {
                            Between::Nothing => {}
                            Between::Pipeline => l.SetPipelineState(&self.pipelines[odd]),
                            Between::BarrierPair => {
                                l.ResourceBarrier(&[transition(&self.other, target, read)]);
                                l.ResourceBarrier(&[transition(&self.other, read, target)]);
                            }
                            Between::DepthMove => {
                                let (from, to) = if odd == 0 {
                                    (written, tested)
                                } else {
                                    (tested, written)
                                };
                                l.ResourceBarrier(&[transition(&self.depth, from, to)]);
                            }
                            Between::Heaps => {
                                l.SetDescriptorHeaps(&self.heap_pairs[odd]);
                                l.SetGraphicsRootDescriptorTable(0, self.tables[odd]);
                            }
                            Between::Targets => {
                                l.OMSetRenderTargets(
                                    1,
                                    Some(&self.targets[odd]),
                                    false,
                                    Some(&self.depth_tested),
                                );
                            }
                            Between::Compute | Between::ComputeWithWaits => {
                                let waits = between == Between::ComputeWithWaits;
                                if waits {
                                    l.ResourceBarrier(&[super::uav_barrier()]);
                                }
                                l.SetComputeRootSignature(&self.work_root);
                                l.SetPipelineState(&self.work);
                                l.SetComputeRootUnorderedAccessView(
                                    0,
                                    self.words.GetGPUVirtualAddress(),
                                );
                                l.Dispatch(1, 1, 1);
                                if waits {
                                    l.ResourceBarrier(&[super::uav_barrier()]);
                                }
                                l.SetPipelineState(&self.pipelines[0]);
                            }
                        }
                        l.DrawInstanced(3, 1, 0, 0);
                        drawn += 1;
                    }
                    if part + 1 < lists {
                        // The next list of the batch: this one is sent on
                        // its own and the list is opened again at once
                        // (the allocator is not reset before the card is
                        // done with all of them).
                        l.Close().unwrap();
                        let run: ID3D12CommandList = l.cast().unwrap();
                        self.queue.ExecuteCommandLists(&[Some(run)]);
                        l.Reset(&self.allocator, None).unwrap();
                    } else {
                        l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                        l.ResolveQueryData(
                            &self.stamps,
                            D3D12_QUERY_TYPE_TIMESTAMP,
                            0,
                            2,
                            &self.back,
                            0,
                        );
                    }
                }
            }
            let recording = started.elapsed().as_secs_f64() * 1e3;
            self.finish();
            let mut data = std::ptr::null_mut();
            let range = D3D12_RANGE { Begin: 0, End: 16 };
            // SAFETY: a read-back buffer the finished list resolved two
            // timestamps into.
            let ticks = unsafe {
                self.back.Map(0, Some(&range), Some(&mut data)).unwrap();
                let stamps = std::slice::from_raw_parts(data.cast::<u64>(), 2).to_vec();
                self.back.Unmap(0, None);
                stamps[1].saturating_sub(stamps[0])
            };
            // SAFETY: a plain query of our queue.
            let frequency = unsafe { self.queue.GetTimestampFrequency() }
                .unwrap_or(1)
                .max(1);
            (
                ticks as f64 * 1e6 / frequency as f64 / f64::from(drawn.max(1)),
                recording,
            )
        }
    }

    #[test]
    #[ignore = "a measurement on the card: run it by name with --ignored --nocapture"]
    fn bare_command_cost() {
        let Some(mut rig) = Rig::new() else {
            eprintln!("no hardware adapter, or our shaders did not compile; skipped");
            return;
        };
        eprintln!(
            "bare command cost on {}: {DRAWS} one-triangle draws into {WIDTH}x{HEIGHT}, three batches each",
            rig.card
        );
        // The first batch pays for whatever the driver does at first use.
        rig.batch(Between::Nothing, 1);
        let variants = [
            ("(a) nothing changes between draws", Between::Nothing, 1),
            ("(b) another pipeline every draw", Between::Pipeline, 1),
            (
                "(c) a barrier pair on a second texture every draw",
                Between::BarrierPair,
                1,
            ),
            (
                "(d) the tested depth texture moved between write and read every draw",
                Between::DepthMove,
                1,
            ),
            (
                "(e) another pair of descriptor heaps every draw",
                Between::Heaps,
                1,
            ),
            ("(f) another colour target every draw", Between::Targets, 1),
            (
                "(g) nothing changes, in 100 lists run one by one",
                Between::Nothing,
                100,
            ),
            (
                "(h) a compute pass of ours of one group before every draw",
                Between::Compute,
                1,
            ),
            (
                "(i) the same pass between two waits for earlier shader writes",
                Between::ComputeWithWaits,
                1,
            ),
        ];
        let mut least = Vec::new();
        for (name, between, lists) in variants {
            let mut runs: Vec<(f64, f64)> = (0..3).map(|_| rig.batch(between, lists)).collect();
            runs.sort_by(|a, b| a.0.total_cmp(&b.0));
            eprintln!(
                "{name}: {:.2} microseconds a draw on the card (the three: {:.2}, {:.2}, {:.2}); recording took {:.1} ms",
                runs[0].0, runs[0].0, runs[1].0, runs[2].0, runs[0].1
            );
            least.push(runs[0].0);
        }
        assert!(
            least.iter().all(|us| us.is_finite() && *us > 0.0),
            "the card gave no time for a batch"
        );
    }
}
