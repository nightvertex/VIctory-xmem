//! Heaps, committed and placed resources, and resource sizes.
//!
//! Heaps and resources are host memory and a resource's GPU address is its
//! CPU address, as on the console; textures also get a host copy, and
//! buffers a host copy when a draw reads them (`shadow`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use std::ptr::NonNull;

use victory_formats::texture;

use crate::object::{
    self, E_INVALIDARG, E_OUTOFMEMORY, HEAP, HRESULT, Iid, Object, RESOURCE, S_OK, Table, This,
    guid,
};

/// The interfaces every device child also answers for.
pub(crate) const PAGEABLE_IIDS: [Iid; 3] = [
    guid(
        0x63ee58fb,
        0x1268,
        0x4835,
        [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
    ),
    guid(
        0x905db94b,
        0xa00c,
        0x4140,
        [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
    ),
    guid(
        0xc4fec28f,
        0x7966,
        0x4e95,
        [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
    ),
];
const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x6b3b2502,
        0x6e51,
        0x45b3,
        [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];
const RESOURCE_IIDS: [Iid; 4] = [
    guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const KIB_64: u64 = 64 << 10;
const MIB_4: u64 = 4 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapProperties {
    kind: u32,
    cpu_pages: u32,
    pool: u32,
    creation_nodes: u32,
    visible_nodes: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapDesc {
    size: u64,
    properties: HeapProperties,
    alignment: u64,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

#[cfg(windows)]
impl ResourceDesc {
    pub(crate) fn shape(&self) -> [u32; 4] {
        [
            self.width as u32,
            self.height,
            self.format,
            u32::from(self.mip_levels),
        ]
    }

    /// The texture of this one's levels from `base` on.
    #[allow(clippy::wrong_self_convention)]
    fn from_level(&self, base: u32) -> ResourceDesc {
        let mut d = *self;
        if base > 0 {
            d.width = (d.width >> base).max(1);
            d.height = (d.height >> base).max(1);
            d.mip_levels -= base as u16;
        }
        d
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo {
    size: u64,
    alignment: u64,
}

const _: () = assert!(size_of::<HeapProperties>() == 20);
const _: () = assert!(size_of::<HeapDesc>() == 48);
const _: () = assert!(size_of::<ResourceDesc>() == 56);

const BUFFER: u32 = 1;
const TEXTURE_3D: u32 = 4;

/// Bytes per element and the element's width in texels (4 for block
/// compression), by DXGI format number. `None` for 1-bit and video
/// formats. The console adds 116/117 (10-bit float color), 118-120 (16-bit
/// depth with 8-bit stencil, two planes: 3 bytes per texel), 189 (signed
/// 10-bit color), 190 (two 4-bit channels) and 191 (24/8 color).
pub(crate) fn element(format: u32) -> Option<(u64, u64)> {
    Some(match format {
        1..=4 => (16, 1),
        5..=8 => (12, 1),
        9..=22 => (8, 1),
        23..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1),
        118..=120 => (3, 1),
        48..=59 | 68 | 69 | 85 | 86 | 115 => (2, 1),
        60..=65 | 190 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return None,
    })
}

/// A texture's layout in console memory, as the console's layout library
/// gives it (`victory-hle`'s `xg` serves the same): the description's
/// layout field is `0x100 | swizzle mode`, 1 linear, 0 the library's pick.
pub(crate) fn texture_layout(desc: &ResourceDesc) -> Option<texture::Texture> {
    use texture::{Dimension, Resource, Texture};
    const TEXTURE_1D: u32 = 2;
    const TEXTURE_2D: u32 = 3;
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        TEXTURE_2D => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    Texture::of(
        &Resource {
            dimension,
            width: u32::try_from(desc.width).ok()?,
            height: desc.height,
            depth_or_array: u32::from(desc.depth_or_array_size),
            mips: u32::from(desc.mip_levels),
            format: desc.format,
            samples: desc.sample_count,
            layout: desc.layout,
            flags: desc.flags,
        },
        crate::console::current().pipes(),
    )
    .ok()
}

/// Bytes and alignment a resource takes: buffers their width (64 KiB
/// aligned), textures their console layout (formats it does not know:
/// every mip of every array slice and sample, packed, 64 KiB aligned),
/// rounded up to the alignment.
fn footprint(desc: &ResourceDesc) -> Option<AllocationInfo> {
    if desc.dimension != BUFFER
        && let Some(t) = texture_layout(desc)
    {
        // As the console: the layout's own alignment unless more is asked
        // (4 KiB for 4 KiB modes, where PC says 64 KiB).
        // The title keeps these sizes in its texture tables, and its streaming
        // asserts when they disagree with the streamed layout.
        let alignment = desc.alignment.max(t.alignment);
        if !alignment.is_power_of_two() {
            return None;
        }
        return Some(AllocationInfo {
            size: t.size.checked_next_multiple_of(alignment)?,
            alignment,
        });
    }
    let bytes = if desc.dimension == BUFFER {
        desc.width
    } else {
        let (element, block) = element(desc.format)?;
        let (depth, slices) = if desc.dimension == TEXTURE_3D {
            (u64::from(desc.depth_or_array_size), 1)
        } else {
            (1, u64::from(desc.depth_or_array_size))
        };
        let height = u64::from(desc.height);
        let mips = mip_count(desc);
        let mut chain = 0u64;
        for mip in 0..mips.min(64) {
            let w = (desc.width >> mip).max(1).div_ceil(block);
            let h = (height >> mip).max(1).div_ceil(block);
            let d = (depth >> mip).max(1);
            chain = chain.checked_add(w.checked_mul(h)?.checked_mul(d)?.checked_mul(element)?)?;
        }
        chain
            .checked_mul(slices)?
            .checked_mul(u64::from(desc.sample_count.max(1)))?
    };
    if bytes == 0 {
        return None;
    }
    let minimum = if desc.sample_count > 1 { MIB_4 } else { KIB_64 };
    let alignment = desc.alignment.max(minimum);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some(AllocationInfo {
        size: bytes.checked_next_multiple_of(KIB_64)?,
        alignment,
    })
}

/// A format as the host has it. The console's 16-bit depth with stencil
/// (and its typeless views) has no PC format: the 24-bit ones stand in.
pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// The format of a texture the host GPU renders to or writes as unordered
/// access, for the title's `format`. The console's GPU does both with the
/// 16-bit colour formats B5G5R5A1 (86) and B4G4R4A4 (115), and
/// the title has full-screen targets in both; a host that refuses either use
/// (NVIDIA) refused the whole texture, so every pass that wrote it drew
/// nothing. There 8-bit RGBA stands in: the same channels in the same
/// order, every 4-bit level exact and every 5-bit level within 1/510.
/// The title also renders to R9G9B9E5 (67), which no PC GPU does: 16-bit
/// float RGBA stands in, with at least R9G9B9E5's precision and range.
/// The title's pipelines and views of such targets name the stand-in too
/// ([`view_format`], the host view checks).
/// shortcut: copies between such a target and a texture the title fills
/// itself in the 16-bit format are skipped ([`stands_in`]); convert them
/// if a pass turns out to need one.
pub(crate) fn target_format(format: u32) -> u32 {
    const STAND_INS: [(u32, u32); 3] = [(86, 28), (115, 28), (67, 10)];
    let Some(i) = STAND_INS.iter().position(|&(f, _)| f == format) else {
        return format;
    };
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::*;
        static REFUSED: std::sync::OnceLock<[bool; 3]> = std::sync::OnceLock::new();
        let refused = REFUSED.get_or_init(|| {
            STAND_INS.map(|(f, to)| {
                let Some(host) = crate::host::host() else {
                    return false;
                };
                let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(f as i32),
                    ..Default::default()
                };
                // SAFETY: a plain query into our own structure.
                let asked = unsafe {
                    host.device.CheckFeatureSupport(
                        D3D12_FEATURE_FORMAT_SUPPORT,
                        (&raw mut support).cast(),
                        size_of_val(&support) as u32,
                    )
                };
                let both = D3D12_FORMAT_SUPPORT1_RENDER_TARGET.0
                    | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0;
                let refused = asked.is_err() || support.Support1.0 & both != both;
                if refused {
                    tracing::info!(
                        format = f,
                        stand_in = to,
                        "the host does not render to this format: a stand-in is used"
                    );
                }
                refused
            })
        });
        if refused[i] {
            return STAND_INS[i].1;
        }
    }
    format
}

/// Returns `(width, height, sample_count)` of a title resource for live VRS safety checks.
#[cfg(windows)]
pub(crate) fn target_info(this: This) -> Option<(u64, u32, u32)> {
    if this.is_null() {
        return None;
    }
    let d = &resource(this).desc;
    Some((d.width, d.height, d.sample_count.max(1)))
}

/// Whether the host copy of the title texture `this` is in a stand-in
/// format ([`target_format`]): its texels are not laid out as the title's.
#[cfg(windows)]
pub(crate) fn stands_in(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    let own = pc_format(resource(this).desc.format);
    target_format(own) != own
        && host_resource(this)
            // SAFETY: a live resource.
            .is_some_and(|host| unsafe { host.GetDesc() }.Format.0 as u32 == target_format(own))
}

/// Depth textures the title also asks unordered access for (the console
/// allows both; the host copy loses the unordered access): how many were
/// made, and how often such a texture was bound as the depth target,
/// cleared as depth, and asked for an unordered access view the host could
/// not give. Measured to decide what such textures need (a colour twin, or
/// to be colour textures altogether).
pub(crate) static DEPTH_UNORDERED: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Whether a resource description is depth/stencil-backed (by flag or
/// depth/typeless-depth format).
#[cfg(windows)]
fn is_depth_desc(d: &ResourceDesc) -> bool {
    const ALLOW_DEPTH_STENCIL: u32 = 0x2;
    if d.flags & ALLOW_DEPTH_STENCIL != 0 {
        return true;
    }
    matches!(pc_format(d.format), 19..=22 | 40 | 44..=47 | 55)
}

/// Whether the title resource `this` is a depth texture. Views of one are
/// compared, not sampled as colour, so they take no neutral stand-in.
#[cfg(windows)]
pub(crate) fn is_depth(this: This) -> bool {
    !this.is_null() && is_depth_desc(&resource(this).desc)
}

/// Whether a placed texture description `desc` is depth/stencil-backed.
#[cfg(windows)]
pub(crate) fn placed_is_depth(desc: &[u32; 14]) -> bool {
    // SAFETY: 56 bytes in the description's layout (as `placed_size`).
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    is_depth_desc(&d)
}

/// Whether the title asked for both depth and unordered access for `this`.
#[cfg(windows)]
pub(crate) fn depth_and_unordered(this: This) -> bool {
    !this.is_null() && resource(this).desc.flags & 6 == 6
}

/// The colour twin of a depth texture the title also writes as unordered
/// access. The console allows both on one texture; the host gives a depth
/// texture no unordered access, so shaders write a colour texture of the
/// same size and format family instead, and one is copied into the other
/// when a side is used after the other was written
/// (`HostList::twin_use`).
/// shortcut: whole textures are copied, not the mips and slices written.
/// A depth texture with a stencil plane gets a twin for each plane (
/// the title's tiled lighting writes each pixel's material class into
/// the depth plane and masks into the stencil plane, then draws each class
/// with the depth test "equal"): the stencil plane's is copied through a
/// buffer, the depth plane's is drawn into the plane by a pass of ours
/// (`HostList::pass_plane`). Unordered access views of a multisampled
/// texture stay null.
#[cfg(windows)]
pub(crate) struct Twin {
    /// The colour texture and the state it is in, as a host copy's.
    pub(crate) colour: std::sync::Arc<HostTexture>,
    /// Which side lacks what the other was written last, after the lists
    /// submitted so far: bit 0 the depth texture, bit 1 the twin.
    pub(crate) behind: std::sync::atomic::AtomicU32,
    /// For a depth texture with a stencil plane, `colour` is the twin of
    /// that plane (8 bits a texel) and this the buffer the two are copied
    /// through: no colour format shares a family with a depth-stencil
    /// format, but the host copies between a buffer and one plane.
    pub(crate) through: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
    /// For a depth texture with a stencil plane: the twin of its depth
    /// plane, 16 bits a texel for the console's 16-bit depth-stencil
    /// formats and a 32-bit float otherwise. No host colour format holds
    /// the bits of a 24-bit depth plane, so the two are not copied: a pass
    /// draws the twin into the plane.
    pub(crate) plane: Option<std::sync::Arc<HostTexture>>,
}

#[cfg(windows)]
impl Drop for Twin {
    fn drop(&mut self) {
        TWINS[0].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Colour twins alive, depth textures with unordered access left without
/// one, and the copies recorded into depth textures and into twins since
/// the last frame-rate line.
#[cfg(windows)]
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Depth planes drawn from their twins by the pass since the last
/// frame-rate line; and since the start, how often a depth plane's twin
/// lacked what was written to the plane (not given to it), and how often a
/// depth plane was used in the list that had written its twin, before the
/// pass (which runs when the list closes).
#[cfg(windows)]
pub(crate) static PLANES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The colour twin of title texture `this`, if it has one.
#[cfg(windows)]
pub(crate) fn twin(this: This) -> Option<std::sync::Arc<Twin>> {
    if this.is_null() {
        return None;
    }
    hosted(this, true).and_then(|made| made.1)
}

/// The twin's texture, for the unordered access views of `this`.
#[cfg(windows)]
pub(crate) fn twin_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (_, twin) = hosted(this, true)?;
    // SAFETY: as in `host_resource`: the twin lives as long as the host
    // copy, which a depth texture keeps until the title releases it.
    twin.map(|t| unsafe { &*std::ptr::from_ref(&t.colour.texture) })
}

/// The texture of the twin of the depth plane of `this`, a depth texture
/// with a stencil plane, for the unordered access views of that plane.
#[cfg(windows)]
pub(crate) fn twin_plane_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (_, twin) = hosted(this, true)?;
    let twin = twin?;
    // SAFETY: as in `twin_resource`.
    twin.plane
        .as_ref()
        .map(|p| unsafe { &*std::ptr::from_ref(&p.texture) })
}

/// The colour twin for a texture described by `desc` whose host copy is
/// `depth`, if the title asks for depth and unordered access both and the host
/// can copy between the two: the same size, mips and slices in the depth
/// format's typeless family (R16 for 16-bit depth, R32 for 32-bit), or R8 for
/// the stencil plane of a format that has one, with unordered access only. A
/// format with a stencil plane gets a twin for its depth plane too, R16 for the
/// console's 16-bit depth-stencil formats and R32 otherwise.
#[cfg(windows)]
fn twin_texture(
    desc: &ResourceDesc,
    depth: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) -> Option<std::sync::Arc<Twin>> {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    const DEPTH_AND_UNORDERED: u32 = 6;
    const UNORDERED: u32 = 4;
    const UNORDERED_ACCESS: u32 = 0x8;
    // R32 and R16 typeless: the families of the depth formats of one plane.
    const ONE_PLANE: [u32; 2] = [39, 53];
    if desc.dimension == BUFFER || desc.flags & DEPTH_AND_UNORDERED != DEPTH_AND_UNORDERED {
        return None;
    }
    // R32G8X24 and R24G8 typeless: depth with a stencil plane, whose twin
    // is R8 typeless.
    const WITH_STENCIL: [u32; 2] = [19, 44];
    const R8_TYPELESS: u32 = 60;
    let typeless = family(pc_format(desc.format));
    let stencil = WITH_STENCIL.contains(&typeless);
    if !(stencil || ONE_PLANE.contains(&typeless)) || desc.sample_count > 1 {
        TWINS[1].fetch_add(1, Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags = UNORDERED;
    d.format = if stencil { R8_TYPELESS } else { typeless };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: the description has the host layout, as in `host_texture`;
    // the out pointer is ours.
    let made = unsafe {
        host.device.CreateCommittedResource(
            &heap,
            crate::host::not_resident(),
            (&raw const d).cast(),
            D3D12_RESOURCE_STATES(UNORDERED_ACCESS as i32),
            None,
            &mut texture,
        )
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, desc = ?d, "no colour twin for a depth texture");
    }
    let Some(texture) = texture else {
        TWINS[1].fetch_add(1, Relaxed);
        return None;
    };
    let _ = crate::host::resident(&texture);
    crate::host::name(&texture, || {
        format!("depth twin {}x{} f{}", d.width, d.height, d.format)
    });
    // The buffer a stencil plane and its twin are copied through: as big
    // as the plane's mips and slices laid out for a copy (they follow the
    // depth plane's in the texture's subresources).
    let through = if stencil {
        // SAFETY: a live texture.
        let of = unsafe { depth.GetDesc() };
        let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
        let mut bytes = 0;
        // SAFETY: a plain query; the out pointer is ours.
        unsafe {
            host.device.GetCopyableFootprints(
                &of,
                planes,
                planes,
                0,
                None,
                None,
                None,
                Some(&mut bytes),
            );
        }
        let Some(buffer) = host.uav_buffer(bytes) else {
            TWINS[1].fetch_add(1, Relaxed);
            return None;
        };
        Some(buffer)
    } else {
        None
    };
    // The twin of the depth plane of a format with a stencil plane: R16
    // typeless (53) for the console's 16-bit depth-stencil formats (118 to
    // 120), whose shaders write 16-bit steps, R32 typeless (39) otherwise.
    let plane = if stencil {
        d.format = if (118..=120).contains(&desc.format) {
            53
        } else {
            39
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: as for the first twin.
        let made = unsafe {
            host.device.CreateCommittedResource(
                &heap,
                crate::host::not_resident(),
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(UNORDERED_ACCESS as i32),
                None,
                &mut texture,
            )
        };
        if let Err(e) = made {
            tracing::warn!(error = %e, desc = ?d, "no twin for a depth plane");
        }
        texture.map(|texture| {
            let _ = crate::host::resident(&texture);
            crate::host::name(&texture, || {
                format!("depth plane twin {}x{} f{}", d.width, d.height, d.format)
            });
            std::sync::Arc::new(HostTexture::new(texture, UNORDERED_ACCESS))
        })
    } else {
        None
    };
    TWINS[0].fetch_add(1, Relaxed);
    Some(std::sync::Arc::new(Twin {
        colour: std::sync::Arc::new(HostTexture::new(texture, UNORDERED_ACCESS)),
        behind: std::sync::atomic::AtomicU32::new(0),
        through,
        plane,
    }))
}

/// The typeless format of a format's family (itself if it has none).
pub(crate) fn family(format: u32) -> u32 {
    const FAMILIES: [(u32, u32); 22] = [
        (1, 4),
        (5, 8),
        (9, 14),
        (15, 18),
        (19, 22),
        (23, 25),
        (27, 32),
        (33, 38),
        (39, 43),
        (44, 47),
        (48, 52),
        (53, 59),
        (60, 64),
        (70, 72),
        (73, 75),
        (76, 78),
        (79, 81),
        (82, 84),
        (90, 91),
        (92, 93),
        (94, 96),
        (97, 99),
    ];
    match format {
        87 => 90,
        88 => 92,
        f => FAMILIES
            .iter()
            .find(|&&(first, last)| (first..=last).contains(&f))
            .map_or(f, |&(first, _)| first),
    }
}

/// sRGB formats and their linear twins.
pub(crate) const SRGB: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// The format a view of a title texture must name when its host copy is
/// typeless (see [`DEPTH_FORMATS`], [`SRGB`]): the title's own; `None` if
/// the host copy is typed.
pub(crate) fn view_format(this: This) -> Option<u32> {
    // First: a view of no resource (a typed null view) has none.
    let host = host_resource(this)?;
    let own = pc_format(resource(this).desc.format);
    // SAFETY: a live resource.
    let format = unsafe { host.GetDesc() }.Format.0 as u32;
    // A stand-in target is typed.
    (format != own && format != target_format(own)).then_some(own)
}

/// Depth formats with their typeless family: depth textures that shaders
/// read are made typeless on the host, which only allows views of
/// typeless depth resources.
pub(crate) const DEPTH_FORMATS: [(u32, u32); 4] = [(20, 19), (40, 39), (45, 44), (55, 53)];

/// Mip levels, the full chain for 0.
fn mip_count(desc: &ResourceDesc) -> u32 {
    let depth = if desc.dimension == TEXTURE_3D {
        u64::from(desc.depth_or_array_size)
    } else {
        1
    };
    match desc.mip_levels {
        0 => {
            64 - desc
                .width
                .max(u64::from(desc.height))
                .max(depth)
                .max(1)
                .leading_zeros()
        }
        n => u32::from(n),
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedFootprint {
    pub(crate) offset: u64,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

pub(crate) struct ReadBackLayout {
    pub(crate) row: usize,
    pub(crate) rows: usize,
    pub(crate) depth: usize,
    pub(crate) title_bytes: usize,
    host_pitch: usize,
    title_pitch: usize,
    title_slice_pitch: usize,
}

impl ReadBackLayout {
    /// Copies the written rows out of a mapped host readback.
    ///
    /// SAFETY: `source` holds the host footprint and `title` holds at least
    /// `title_bytes` writable bytes. The two ranges do not overlap.
    pub(crate) unsafe fn copy_rows(&self, source: *const u8, title: *mut u8) {
        for slice in 0..self.depth {
            let host_slice = slice * self.host_pitch * self.rows;
            let title_slice = slice * self.title_slice_pitch;
            for row in 0..self.rows {
                // SAFETY: both pitches and the covered extent were checked
                // when the readback was recorded.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        source.add(host_slice + row * self.host_pitch),
                        title.add(title_slice + row * self.title_pitch),
                        self.row,
                    );
                }
            }
        }
    }
}

impl PlacedFootprint {
    /// The bytes it spans in a buffer: every row pitched but the last.
    pub(crate) fn bytes(&self) -> Option<u64> {
        let (element, block) = element(self.format)?;
        let lines = u64::from(self.height).div_ceil(block) * u64::from(self.depth);
        let last = u64::from(self.width).div_ceil(block) * element;
        Some(u64::from(self.row_pitch) * lines.saturating_sub(1) + last)
    }

    /// The host buffer need only hold the copied region. The title still
    /// addresses it with the original footprint's row and slice pitches.
    pub(crate) fn host_rows(
        &self,
        source_box: Option<(u32, [u32; 3])>,
    ) -> Option<(PlacedFootprint, u64, ReadBackLayout)> {
        let (block_bytes, block) = element(self.format)?;
        // A copy between compressed and uncompressed formats uses different
        // block grids. It keeps the title's declared destination footprint.
        let [width, height, depth] = source_box
            .filter(|&(format, _)| element(format) == Some((block_bytes, block)))
            .map_or([self.width, self.height, self.depth], |(_, extent)| extent);
        if [width, height, depth].contains(&0)
            || width > self.width
            || height > self.height
            || depth > self.depth
        {
            return None;
        }
        let row = usize::try_from(u64::from(width).div_ceil(block) * block_bytes).ok()?;
        let rows = usize::try_from(u64::from(height).div_ceil(block)).ok()?;
        let title_rows = usize::try_from(u64::from(self.height).div_ceil(block)).ok()?;
        let title_pitch = self.row_pitch as usize;
        if title_pitch < row {
            return None;
        }
        let slices = depth as usize;
        let host_pitch = row.checked_next_multiple_of(256)?;
        let size = host_pitch.checked_mul(rows)?.checked_mul(slices)?;
        let title_slice_pitch = title_pitch.checked_mul(title_rows)?;
        let title_bytes = title_slice_pitch
            .checked_mul(slices - 1)?
            .checked_add(title_pitch.checked_mul(rows - 1)?)?
            .checked_add(row)?;
        let host = PlacedFootprint {
            offset: 0,
            width,
            height,
            depth,
            row_pitch: u32::try_from(host_pitch).ok()?,
            ..*self
        };
        let layout = ReadBackLayout {
            row,
            rows,
            depth: slices,
            title_bytes,
            host_pitch,
            title_pitch,
            title_slice_pitch,
        };
        Some((host, size as u64, layout))
    }
}
const _: () = assert!(size_of::<PlacedFootprint>() == 32);

#[cfg(test)]
mod readback_layout_tests {
    use super::PlacedFootprint;

    #[test]
    fn boxed_readback_preserves_title_rows_slices_and_padding() {
        let title = PlacedFootprint {
            offset: 1024,
            format: 28,
            width: 80,
            height: 5,
            depth: 3,
            row_pitch: 384,
        };
        let (host, size, layout) = title.host_rows(Some((28, [3, 2, 2]))).unwrap();
        assert_eq!(
            (host.offset, host.width, host.height, host.depth),
            (0, 3, 2, 2)
        );
        assert_eq!(size, 1024);
        assert_eq!(layout.title_bytes, 2316);
        let mut mapped = vec![0u8; size as usize];
        let mut destination = vec![0xa5u8; title.bytes().unwrap() as usize];
        let mut expected = destination.clone();
        for (row, start) in [0, 384, 1920, 2304].into_iter().enumerate() {
            let value = row as u8 + 1;
            mapped[row * 256..row * 256 + 12].fill(value);
            expected[start..start + 12].fill(value);
        }
        // SAFETY: the two independent test allocations hold the full
        // mapped host footprint and the title footprint.
        unsafe { layout.copy_rows(mapped.as_ptr(), destination.as_mut_ptr()) };
        assert_eq!(destination, expected);
        assert!(title.host_rows(Some((28, [81, 5, 3]))).is_none());

        let (host, size, layout) = title.host_rows(None).unwrap();
        assert_eq!((host.row_pitch, size), (512, 7680));
        assert_eq!(layout.title_bytes as u64, title.bytes().unwrap());
    }

    #[test]
    fn boxed_bc_readback_counts_block_rows() {
        let title = PlacedFootprint {
            offset: 0,
            format: 71,
            width: 16,
            height: 16,
            depth: 1,
            row_pitch: 256,
        };
        let (_, size, layout) = title.host_rows(Some((71, [8, 8, 1]))).unwrap();
        assert_eq!(
            (layout.row, layout.rows, size, layout.title_bytes),
            (16, 2, 512, 272)
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "copies a box from a nonzero mip and array slice on D3D12"]
    fn boxed_readback_uses_the_copied_gpu_extent() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

        let host = crate::host::host().expect("a D3D12 device");
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 16,
            Height: 8,
            DepthOrArraySize: 2,
            MipLevels: 2,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: the initialized description defines a 2D array.
        unsafe {
            host.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &texture_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut texture,
            )
        }
        .unwrap();
        let texture = texture.unwrap();
        let (upload, mapped) = host.upload_buffer(1024).unwrap();
        let pixel = |x: u8, y: u8| [x, y, 0x7e, 0xff];
        for y in 0..4 {
            for x in 0..8 {
                // SAFETY: each four-byte pixel fits within the mapped row.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        pixel(x as u8, y as u8).as_ptr(),
                        mapped.add(y * 256 + x * 4),
                        4,
                    );
                }
            }
        }

        let title = PlacedFootprint {
            offset: 0,
            format: DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32,
            width: 8,
            height: 4,
            depth: 1,
            row_pitch: 64,
        };
        let (footprint, bytes, layout) = title.host_rows(Some((title.format, [3, 2, 1]))).unwrap();
        let readback = host.read_back_buffer(bytes).unwrap();
        let subresource = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: the location borrows a live resource for recording.
            pResource: unsafe { std::mem::transmute_copy(&texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 3,
            },
        };
        let rows = |buffer: &ID3D12Resource, footprint: PlacedFootprint| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: the location borrows a live resource for recording.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: footprint.offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: footprint.width,
                        Height: footprint.height,
                        Depth: footprint.depth,
                        RowPitch: footprint.row_pitch,
                    },
                },
            },
        };
        let upload_rows = rows(
            &upload,
            PlacedFootprint {
                row_pitch: 256,
                ..title
            },
        );
        let readback_rows = rows(&readback, footprint);
        let crop = D3D12_BOX {
            left: 2,
            top: 1,
            front: 0,
            right: 5,
            bottom: 3,
            back: 1,
        };
        let list = host.new_list().unwrap();
        // SAFETY: all three resources are live with enough space and the
        // texture is transitioned between the two copies.
        unsafe {
            list.list.CopyTextureRegion(&subresource, 0, 0, 0, &upload_rows, None);
            list.list.ResourceBarrier(&[crate::host::transition(
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyTextureRegion(&readback_rows, 0, 0, 0, &subresource, Some(&crop));
        }

        let mut actual = [0xa5; 256];
        list.defer_read_back(readback, actual.as_mut_ptr(), layout);
        list.close();
        host.execute(&[&list]);
        let mut expected = [0xa5; 256];
        for y in 0..2 {
            for x in 0..3 {
                let at = y * 64 + x * 4;
                expected[at..at + 4].copy_from_slice(&pixel((x + 2) as u8, (y + 1) as u8));
            }
        }
        assert_eq!(actual, expected);
    }
}

const NO_FOOTPRINT: PlacedFootprint = PlacedFootprint {
    offset: u64::MAX,
    format: 0,
    width: 0,
    height: 0,
    depth: 0,
    row_pitch: 0,
};

/// One subresource's upload footprint (offset 0), row count and unpadded row size.
fn subresource(desc: &ResourceDesc, index: u32) -> Option<(PlacedFootprint, u32, u64)> {
    const PITCH: u64 = 256;
    if desc.dimension == BUFFER {
        let footprint = PlacedFootprint {
            offset: 0,
            format: 0,
            width: u32::try_from(desc.width).ok()?,
            height: 1,
            depth: 1,
            row_pitch: u32::try_from(desc.width.next_multiple_of(PITCH)).ok()?,
        };
        return (index == 0).then_some((footprint, 1, desc.width));
    }
    let mips = mip_count(desc);
    let slices = if desc.dimension == TEXTURE_3D {
        1
    } else {
        u32::from(desc.depth_or_array_size).max(1)
    };
    let mip = index % mips;
    let plane = index / mips / slices;
    let depth_stencil = matches!(desc.format, 19..=22 | 44..=47);
    // Each plane contains all the mip levels and array slices. Depth and
    // stencil copies use separate formats and 512-byte row alignment.
    let (format, pitch_alignment) = match (depth_stencil, plane) {
        (true, 0) => (39, 512), // DXGI_FORMAT_R32_TYPELESS
        (true, 1) => (60, 512), // DXGI_FORMAT_R8_TYPELESS
        (false, 0) => (desc.format, PITCH),
        _ => return None,
    };
    let (element, block) = element(format)?;
    let width = (desc.width >> mip).max(1).next_multiple_of(block);
    let height = (u64::from(desc.height) >> mip)
        .max(1)
        .next_multiple_of(block);
    let depth = if desc.dimension == TEXTURE_3D {
        (u32::from(desc.depth_or_array_size) >> mip).max(1)
    } else {
        1
    };
    let row_size = width / block * element;
    let footprint = PlacedFootprint {
        offset: 0,
        format,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        depth,
        row_pitch: u32::try_from(row_size.next_multiple_of(pitch_alignment)).ok()?,
    };
    Some((footprint, u32::try_from(height / block).ok()?, row_size))
}

/// Places subresources at 512-byte boundaries in an upload buffer.
/// Row pitch is aligned to 512 bytes for depth/stencil planes and 256 bytes
/// otherwise. Unknown sizes give the documented all-ones values.
pub(crate) extern "system" fn copyable_footprints(
    _: This,
    desc: *const ResourceDesc,
    first: u32,
    count: u32,
    base: u64,
    layouts: *mut PlacedFootprint,
    rows: *mut u32,
    row_sizes: *mut u64,
    total: *mut u64,
) {
    const PLACEMENT: u64 = 512;
    // SAFETY: the title passes a description (null is tolerated).
    let desc = unsafe { desc.as_ref() };
    let mut end = base;
    let mut known = desc.is_some();
    for i in 0..count {
        let one = desc.and_then(|d| subresource(d, first + i));
        let (layout, row_count, row_size) = match one {
            Some((mut footprint, row_count, row_size)) => {
                footprint.offset = end.next_multiple_of(PLACEMENT);
                let pitch = u64::from(footprint.row_pitch);
                let lines = u64::from(row_count) * u64::from(footprint.depth);
                end = footprint.offset + pitch * lines.saturating_sub(1) + row_size;
                (footprint, row_count, row_size)
            }
            None => {
                known = false;
                (NO_FOOTPRINT, u32::MAX, u64::MAX)
            }
        };
        let i = i as usize;
        // SAFETY: each output is null or holds `count` entries.
        unsafe {
            if !layouts.is_null() {
                layouts.add(i).write(layout);
            }
            if !rows.is_null() {
                rows.add(i).write(row_count);
            }
            if !row_sizes.is_null() {
                row_sizes.add(i).write(row_size);
            }
        }
    }
    if !known {
        tracing::warn!(?desc, "no footprint for this resource");
    }
    if !total.is_null() {
        // SAFETY: checked non-null.
        unsafe { total.write(if known { end - base } else { u64::MAX }) };
    }
}

/// Device method: the footprint of resources placed one after another.
/// Returns a 16-byte value, through a hidden first argument. Invalid input
/// gives the documented size `u64::MAX`.
pub(crate) extern "system" fn allocation_info(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc,
) -> *mut AllocationInfo {
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the title passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    // SAFETY: the caller passes room for the value.
    unsafe { out.write(place(descs.iter().copied(), |_, _| ())) };
    out
}

/// The newer description (`D3D12_RESOURCE_DESC1`): the plain one's fields,
/// then a sampler feedback mip region (width, height, depth). The region
/// starts in the four bytes of padding the plain description ends with, so
/// this one is 64 bytes and those of a row lie 64 bytes apart. (Not the
/// plain one with the region after it, which is 72: as that,
/// [`allocation_info2`] read every description after the first 8 bytes
/// further on than it lies, for each one before it.)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc1 {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
    mip_region: [u32; 3],
}
const _: () = assert!(size_of::<ResourceDesc1>() == 64);
// Field for field the host's own type.
#[cfg(windows)]
const _: () = {
    use std::mem::offset_of;
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC1 as Host;
    assert!(size_of::<ResourceDesc1>() == size_of::<Host>());
    assert!(align_of::<ResourceDesc1>() == align_of::<Host>());
    assert!(offset_of!(ResourceDesc1, dimension) == offset_of!(Host, Dimension));
    assert!(offset_of!(ResourceDesc1, alignment) == offset_of!(Host, Alignment));
    assert!(offset_of!(ResourceDesc1, width) == offset_of!(Host, Width));
    assert!(offset_of!(ResourceDesc1, height) == offset_of!(Host, Height));
    assert!(offset_of!(ResourceDesc1, depth_or_array_size) == offset_of!(Host, DepthOrArraySize));
    assert!(offset_of!(ResourceDesc1, mip_levels) == offset_of!(Host, MipLevels));
    assert!(offset_of!(ResourceDesc1, format) == offset_of!(Host, Format));
    assert!(offset_of!(ResourceDesc1, sample_count) == offset_of!(Host, SampleDesc.Count));
    assert!(offset_of!(ResourceDesc1, sample_quality) == offset_of!(Host, SampleDesc.Quality));
    assert!(offset_of!(ResourceDesc1, layout) == offset_of!(Host, Layout));
    assert!(offset_of!(ResourceDesc1, flags) == offset_of!(Host, Flags));
    assert!(offset_of!(ResourceDesc1, mip_region) == offset_of!(Host, SamplerFeedbackMipRegion));
};

impl ResourceDesc1 {
    /// The plain description it starts with.
    fn plain(&self) -> ResourceDesc {
        ResourceDesc {
            dimension: self.dimension,
            alignment: self.alignment,
            width: self.width,
            height: self.height,
            depth_or_array_size: self.depth_or_array_size,
            mip_levels: self.mip_levels,
            format: self.format,
            sample_count: self.sample_count,
            sample_quality: self.sample_quality,
            layout: self.layout,
            flags: self.flags,
        }
    }
}

/// Where one resource goes in [`allocation_info2`]'s placement.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo1 {
    offset: u64,
    alignment: u64,
    size: u64,
}

/// Device method 0x360 (`ID3D12Device8`): [`allocation_info`] for newer
/// descriptions, also telling where each resource goes.
pub(crate) extern "system" fn allocation_info2(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut AllocationInfo {
    let count = if descs.is_null() { 0 } else { count as usize };
    // SAFETY: the title passes `count` descriptions, 64 bytes apart (read as
    // bytes: nothing here needs them aligned).
    let descs = (0..count).map(|i| unsafe { descs.add(i).read_unaligned() }.plain());
    let total = place(descs, |i, info| {
        if !each.is_null() {
            // SAFETY: the title passes room for `count` entries.
            unsafe { each.add(i).write(info) };
        }
    });
    // SAFETY: the caller passes room for the value.
    unsafe { out.write(total) };
    out
}

/// Resources placed one after another: the whole footprint, telling `each`
/// where every resource goes. Unknown sizes give the documented `u64::MAX`.
fn place(
    descs: impl Iterator<Item = ResourceDesc>,
    mut each: impl FnMut(usize, AllocationInfo1),
) -> AllocationInfo {
    let mut total = AllocationInfo {
        size: 0,
        alignment: KIB_64,
    };
    for (i, desc) in descs.enumerate() {
        let Some(one) = footprint(&desc) else {
            tracing::warn!(?desc, "no size for this resource");
            each(
                i,
                AllocationInfo1 {
                    offset: u64::MAX,
                    alignment: 0,
                    size: u64::MAX,
                },
            );
            return AllocationInfo {
                size: u64::MAX,
                alignment: 0,
            };
        };
        tracing::debug!(?desc, ?one, "allocation info");
        let offset = total.size.next_multiple_of(one.alignment);
        each(
            i,
            AllocationInfo1 {
                offset,
                alignment: one.alignment,
                size: one.size,
            },
        );
        total.size = offset + one.size;
        total.alignment = total.alignment.max(one.alignment);
    }
    total
}

/// Zeroed host memory standing in for GPU memory.
pub(crate) struct Memory {
    ptr: NonNull<u8>,
    layout: Layout,
    /// Set when the memory came from the title's allocator, with these
    /// allocation attributes (it goes back there).
    attributes: Option<u64>,
}

pub(crate) type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
pub(crate) type FreeRoutine = extern "system" fn(*mut c_void, u64);
static ALLOCATOR: std::sync::OnceLock<(AllocRoutine, FreeRoutine)> = std::sync::OnceLock::new();

/// Committed resources get their memory from the title's general
/// allocator, as on the console, where titles hook it to place graphics
/// memory themselves (the title places its back buffers in a
/// block of its own and checks they fill it). The runtime names it before
/// the device exists.
pub fn use_allocator(alloc: AllocRoutine, free: FreeRoutine) {
    let _ = ALLOCATOR.set((alloc, free));
}

/// Plans the mapping of physical pages of title memory at other addresses,
/// `(to, from, len)` each in order (`from` 0 unmaps): what it returns maps
/// them, false on failure.
pub(crate) type PagePlanner = fn(&[(u64, u64, u64)]) -> Box<dyn FnOnce() -> bool + Send>;

static PAGE_PLANNER: std::sync::OnceLock<PagePlanner> = std::sync::OnceLock::new();

/// The runtime's page planner, for the queues' page-mapping copies (memory
/// is the runtime's, as on the console).
pub fn use_page_planner(planner: PagePlanner) {
    let _ = PAGE_PLANNER.set(planner);
}

pub(crate) fn page_planner() -> Option<PagePlanner> {
    PAGE_PLANNER.get().copied()
}

/// Allocation attributes for resource memory: allocator id, page size
/// (bits 14-15: 2 MiB pages from 2 MiB up, else 64 KiB), alignment as log2
/// (bits 24-28) and memory type (bits 29-32: write-combined for GPU-only
/// heaps, cacheable for the CPU-visible ones).
/// shortcut: the console runtime's own choice of page size and memory type
/// is not known; this is the plausible one.
fn resource_attributes(info: AllocationInfo, heap_kind: u32) -> u64 {
    const GRAPHICS_ALLOCATOR: u64 = 128 << 16;
    const DEFAULT_HEAP: u32 = 1;
    let pages: u64 = if info.size >= 2 << 20 { 2 } else { 1 };
    let memory: u64 = if heap_kind == DEFAULT_HEAP { 1 } else { 3 };
    let alignment = u64::from(info.alignment.max(1).trailing_zeros());
    GRAPHICS_ALLOCATOR | pages << 14 | alignment << 24 | memory << 29
}

impl Memory {
    /// A committed resource's memory: from the title's allocator if the
    /// runtime named one, else our own; zeroed either way.
    fn for_resource(info: AllocationInfo, heap_kind: u32) -> Result<Memory, HRESULT> {
        let Some(&(alloc, _)) = ALLOCATOR.get() else {
            return Memory::new(info);
        };
        let layout = Layout::from_size_align(info.size as usize, info.alignment as usize)
            .map_err(|_| E_INVALIDARG)?;
        let attributes = resource_attributes(info, heap_kind);
        let ptr =
            NonNull::new(alloc(layout.size(), attributes).cast::<u8>()).ok_or(E_OUTOFMEMORY)?;
        // SAFETY: the allocator handed out `size` bytes.
        unsafe { ptr.as_ptr().write_bytes(0, layout.size()) };
        Ok(Memory {
            ptr,
            layout,
            attributes: Some(attributes),
        })
    }

    /// `size` zeroed bytes aligned to `alignment` (a power of two).
    pub(crate) fn zeroed(size: u64, alignment: u64) -> Result<Memory, HRESULT> {
        Memory::new(AllocationInfo { size, alignment })
    }

    pub(crate) fn address(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    fn new(info: AllocationInfo) -> Result<Memory, HRESULT> {
        let layout = usize::try_from(info.size)
            .ok()
            .zip(usize::try_from(info.alignment).ok())
            .filter(|&(size, _)| size > 0)
            .and_then(|(size, align)| Layout::from_size_align(size, align).ok())
            .ok_or(E_INVALIDARG)?;
        // SAFETY: the size is non-zero.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(E_OUTOFMEMORY)?;
        // The big ones are named in the log: the memory line counts our own
        // allocations by size, and these are the title's memory given out
        // of ours (a heap it made through the device, a descriptor heap).
        if info.size >= 32 << 20 {
            tracing::info!(mb = info.size >> 20, at = ?ptr, "memory for the title from our allocator (a heap or a descriptor heap)");
        }
        Ok(Memory {
            ptr,
            layout,
            attributes: None,
        })
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        match (self.attributes, ALLOCATOR.get()) {
            (Some(attributes), Some(&(_, free))) => free(self.ptr.as_ptr().cast(), attributes),
            // SAFETY: allocated in `new` with this layout.
            _ => unsafe { dealloc(self.ptr.as_ptr(), self.layout) },
        }
    }
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: HeapDesc,
    memory: Memory,
}

pub(crate) extern "system" fn create_heap(
    _: This,
    desc: *const HeapDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(
        size = desc.size,
        kind = desc.properties.kind,
        flags = format_args!("{:#x}", desc.flags),
        "heap"
    );
    if desc.alignment != 0 && !desc.alignment.is_power_of_two() {
        return E_INVALIDARG;
    }
    let info = AllocationInfo {
        size: desc.size,
        alignment: desc.alignment.max(KIB_64),
    };
    let memory = match Memory::new(info) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    let heap = Box::new(Heap {
        object: Object::new(&HEAP_FUNCTIONS),
        desc,
        memory,
    });
    object::hand_out(HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
}
extern "system" fn heap_release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}
extern "system" fn heap_desc(this: This, out: *mut HeapDesc) {
    if !out.is_null() {
        // SAFETY: `this` is a heap; the title passes room for a description.
        unsafe { out.write((*this.cast::<Heap>()).desc) };
    }
}

/// A resource's memory: its own, or a range of a heap it holds a reference
/// to.
enum Backing {
    Committed(Memory),
    Placed {
        heap: This,
        offset: u64,
    },
    /// Memory the title mapped itself, at this address.
    Address(*mut u8),
    #[cfg(windows)]
    Viewed(*mut u8),
}

impl Drop for Backing {
    fn drop(&mut self) {
        if let Backing::Placed { heap, .. } = *self {
            heap_release(heap);
        }
    }
}

#[repr(C)]
struct Resource {
    object: Object,
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    /// Textures also live on the host GPU (decision 0007); buffers do not
    /// yet. With, for a depth texture the title also writes as unordered
    /// access, the colour texture shaders write instead ([`Twin`]).
    #[cfg(windows)]
    host: Hosted,
}

/// A title texture's host copy and the state it is in. The title's barriers
/// name console states (looser than the host's), so we transition from this
/// one. Lists that use the texture hold it until they are reset: the title
/// may release a resource whose commands it recorded but not yet submitted
/// (console memory outlives the object; a host texture must outlive the
/// lists that name it).
#[cfg(windows)]
pub(crate) struct HostTexture {
    pub(crate) texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) state: std::sync::atomic::AtomicU32,
    /// The bytes the host gives it.
    bytes: u64,
    /// Whether its contents come from title memory ([`fills`]): counted in
    /// [`KINDS`] while it lives.
    filled: bool,
    /// The title's level its level 0 is: larger levels have
    /// no place in it.
    pub(crate) base: u32,
    /// Tells host copies apart that one texture had one after the other.
    pub(crate) serial: u64,
    /// Made in place of one with fewer levels: the slots that show that one
    /// are made again once this one was filled whole.
    pub(crate) grown: std::sync::atomic::AtomicBool,
    /// What the last submitted upload put in it.
    pub(crate) holds: std::sync::Arc<Holds>,
    /// Who makes its first upload (`crate::texture::ahead`).
    pub(crate) ahead: std::sync::atomic::AtomicU8,
    /// Sharpest title mip confirmed uploaded into this host copy on the GPU.
    uploaded: UploadedMips,
    /// The texture's flags (asked once: the runtime takes 100 ns to say, and
    /// every texture of every draw is asked about).
    flags: u32,
    /// The subresources lists' copies and resolves write on the host:
    /// uploads from title memory leave them as they are.
    pub(crate) gpu_written: crate::texture::GpuWritten,
    /// Created via `CreateCommittedResource3` with `R9G9B9E5_SHAREDEXP` in its
    /// castable format list so placed `R9G9B9E5` views can sample it directly.
    castable_r9g9b9e5: bool,
    /// Castable formats accepted by `CreateCommittedResource3` for this host
    /// texture (DXGI format numbers).
    pub(crate) casts: Vec<u32>,
    piece: Option<crate::pool::Piece>,
    leaving_alone: std::sync::atomic::AtomicBool,
}

/// Lock-free tracker for the sharpest title mip confirmed uploaded into a
/// [`HostTexture`] on the GPU: async copy-queue completions land directly in
/// `landed`, while direct-queue prelude/copy submissions record
/// `(submission << 8) | (valid_first & 0xFF)` in `direct` and become landed
/// once `crate::host::submissions().1 >= submission`.
#[cfg(any(windows, test))]
pub(crate) struct UploadedMips {
    landed: std::sync::atomic::AtomicU32,
    direct: std::sync::atomic::AtomicU64,
}

#[cfg(any(windows, test))]
impl UploadedMips {
    pub(crate) fn new() -> Self {
        Self {
            landed: std::sync::atomic::AtomicU32::new(u32::MAX),
            direct: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }

    pub(crate) fn landed_at(&self, finished: u64) -> Option<u32> {
        use std::sync::atomic::Ordering::Acquire;
        let mut best = self.landed.load(Acquire);
        let direct = self.direct.load(Acquire);
        if direct != u64::MAX && (direct >> 8) <= finished {
            best = best.min((direct & 0xFF) as u32);
        }
        (best != u32::MAX).then_some(best)
    }

    pub(crate) fn note_ahead(&self, valid_first: u32) -> bool {
        use std::sync::atomic::Ordering::AcqRel;
        let prev = self.landed.fetch_min(valid_first, AcqRel);
        prev != u32::MAX && valid_first < prev
    }

    pub(crate) fn note_direct_at(
        &self,
        valid_first: u32,
        submission: u64,
        finished: u64,
    ) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mip = valid_first.min(0xFF);
        let packed = (submission << 8) | u64::from(mip);
        let mut prev_direct = self.direct.load(Acquire);
        let prev_best = loop {
            let landed_before = self.landed.load(Acquire);
            let direct_mip = if prev_direct == u64::MAX {
                u32::MAX
            } else {
                (prev_direct & 0xFF) as u32
            };
            let prev_best = landed_before.min(direct_mip);
            if prev_direct != u64::MAX {
                let prev_sub = prev_direct >> 8;
                if prev_sub <= finished {
                    self.landed.fetch_min(direct_mip, AcqRel);
                } else if mip >= direct_mip {
                    break prev_best;
                }
            }
            let next = if prev_direct != u64::MAX && (prev_direct >> 8) > finished {
                (submission.max(prev_direct >> 8) << 8) | u64::from(mip)
            } else {
                packed
            };
            match self
                .direct
                .compare_exchange_weak(prev_direct, next, AcqRel, Acquire)
            {
                Ok(_) => break prev_best,
                Err(actual) => prev_direct = actual,
            }
        };
        prev_best != u32::MAX && mip < prev_best
    }

    /// Resets upload tracking when the texture's backing VA is reused for a
    /// different texture so stale `landed` mip levels from the previous
    /// texture cannot bypass clamping or `ready_only` checks.
    pub(crate) fn reset(&self) {
        use std::sync::atomic::Ordering::Release;
        self.landed.store(u32::MAX, Release);
        self.direct.store(u64::MAX, Release);
    }
}

/// What a host copy was filled with last.
#[cfg(windows)]
pub(crate) type Holds = std::sync::Mutex<Option<Held>>;

/// Non-zero content hash of a texture's coarsest mip (or mip tail) in title
/// memory, invariant across `first_mip` changes on the same `resource_desc`
/// (`Kin::Moved`), used to verify content identity before allowing an old
/// texture to stand in for a new one while the new texture uploads.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TailKey {
    /// Mip level whose bytes are probed (`<= first_tail_mip` when the texture
    /// has a mip tail, else `mips - 1`); valid for any view with `first <= mip`.
    pub(crate) mip: u32,
    /// Byte offset from the texture's base address.
    pub(crate) offset: u32,
    /// Number of bytes probed (`1..=4096`).
    pub(crate) len: u32,
    /// Non-zero 64-bit hash of those bytes (never computed from all-zero data).
    pub(crate) hash: u64,
}

/// The title memory a host copy was filled from: the first level of it,
/// the bytes read, their hash, their fingerprint as a look at the memory
/// takes it (`crate::texture::fingerprint_blank`; 0: not known), and a small
/// coarsest-mip content key for stand-in verification.
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct Held {
    pub(crate) first: u32,
    pub(crate) valid_first: u32,
    pub(crate) bytes: u64,
    pub(crate) hash: crate::texture::Digest,
    pub(crate) print: u64,
    pub(crate) tail: Option<TailKey>,
}

/// [`HostTexture::serial`] of the last one made.
#[cfg(windows)]
static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What a title texture has on the host: its host copy and, for a depth
/// texture shaders also write, the colour twin.
#[cfg(windows)]
type Made = (std::sync::Arc<HostTexture>, Option<std::sync::Arc<Twin>>);

/// A title texture's host side. The host copy is made when something first
/// uses the texture, not when the title creates it: the title
/// had created 3,871 textures (9.2 GB on the host) before its world's first
/// frame, of which a frame's lists name some hundreds (run 23), on a card
/// with 12 GB. A title texture is memory the title has either way; its host
/// copy is the card's.
#[cfg(windows)]
struct Hosted {
    /// The host copy (and twin) once made. Taken out again only by
    /// [`let_go_idle`] and when the title releases the resource.
    made: std::sync::Mutex<Option<Made>>,
    /// The state, clear value and castable formats the title created the texture with.
    state: u32,
    clear: Option<[u32; 5]>,
    castable: Vec<u32>,
    /// When the host copy was last asked for (`crate::host::moment`),
    /// written under `made`'s lock.
    used: std::sync::atomic::AtomicU64,
    /// The host refused to make it: not tried again.
    refused: std::sync::atomic::AtomicBool,
    /// Bytes aged out at the last idle eviction, plus one (zero: none). A
    /// quick refault means this working set actually reused that copy, not
    /// merely that a descriptor was scanned twice. Protected copies still
    /// compete when cold candidates cannot absorb pressure.
    evicted_at: std::sync::atomic::AtomicU64,
    protect_to: std::sync::atomic::AtomicU64,
    /// Its host copy was let go as idle once.
    gone: std::sync::atomic::AtomicBool,
    /// A texture of [`PLACED_TEXTURES`].
    placed: std::sync::atomic::AtomicBool,
    /// The lowest level a view asked for since it had no host copy
    /// ([`want_level`]; `u32::MAX`: none said).
    wanted: std::sync::atomic::AtomicU32,
    /// The next host copy takes the place of one with fewer levels.
    grown: std::sync::atomic::AtomicBool,
    /// The first level a partly mapped placed texture is shown from
    /// ([`show_whole_from`]; 0: from where its views say).
    shown: std::sync::atomic::AtomicU32,
    /// Marked once a GPU copy targets this texture (`copy_target`): keeps a
    /// full mip chain and prevents partial-mip clamping.
    copy_destination: std::sync::atomic::AtomicBool,
}

/// The first level a placed texture's view shows: of views of one 2D
/// texture (the others show whole textures). After victory-amd 4436f8f1.
pub(crate) fn first_mip(view: &[u32]) -> u32 {
    const TEXTURE_2D_VIEW: u32 = 4;
    match *view {
        [_, TEXTURE_2D_VIEW, _, _, first, ..] => first.min(15),
        _ => 0,
    }
}

/// The level from which on a texture of layout `layout` is read for a view
/// that starts at `first`: the smallest levels share a block and are read
/// together; 0 where the larger ones lie between the smaller ones.
pub(crate) fn read_from(layout: &victory_formats::texture::Layout, first: u32) -> u32 {
    if layout.slices != 1 || layout.mips.is_empty() {
        return 0;
    }
    let first = first
        .min(layout.first_tail_mip)
        .min(layout.mips.len() as u32 - 1);
    if layout.bytes_from(first) < layout.size {
        first
    } else {
        0
    }
}

/// The share of the card's local VRAM budget in use, in percent (cached for
/// a tenth of a second via [`crate::host::now_ms`]).
#[cfg(windows)]
fn video_memory_percent() -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = crate::host::now_ms() / 100 + 1;
    let last = LAST.load(Relaxed);
    if last >> 8 == tenth {
        return last & 0xff;
    }
    let pct = crate::host::host()
        .and_then(|h| h.video_memory())
        .and_then(|[budget, used, ..]| {
            (budget > 0).then(|| ((u128::from(used) * 100) / u128::from(budget)).min(255) as u64)
        })
        .unwrap_or(0);
    LAST.store((tenth << 8) | pct, Relaxed);
    pct
}

/// How many of a streamed placed 2D texture's largest mips to skip so no side
/// passes 1024, then 512 from 92 % of the VRAM budget and 256 from 97 % (after
/// `VIctory-vitesse` 7ada43b6).
/// Keeps 16 GB cards from filling VRAM and stalling thousands of textures.
#[cfg(windows)]
fn over_cap(desc: &ResourceDesc) -> u32 {
    let max = match video_memory_percent() {
        0..92 => 1024,
        92..97 => 512,
        _ => 256,
    };
    let mut skip = 0u32;
    while (desc.width >> skip) > max || (u64::from(desc.height) >> skip) > max {
        if skip + 1 >= u32::from(desc.mip_levels) {
            break;
        }
        skip += 1;
    }
    skip
}

/// The level a host copy begins at for views that start at `first`: one the
/// host can have as a texture's level 0 ([`read_from`], [`over_cap`];
/// block-compressed formats in whole blocks).
#[cfg(windows)]
fn base_level(desc: &ResourceDesc, first: u32) -> u32 {
    const TEXTURE_2D: u32 = 3;
    let first = first.max(over_cap(desc));
    if first == 0
        || !fills(desc)
        || desc.dimension != TEXTURE_2D
        || desc.depth_or_array_size != 1
        || desc.mip_levels <= 1
        || desc.sample_count > 1
    {
        return 0;
    }
    let Some(t) = texture_layout(desc).filter(|t| t.empty.is_none() && t.planes.len() == 1) else {
        return 0;
    };
    let layout = &t.planes[0].layout;
    if !layout.addressable() {
        return 0;
    }
    let block = u64::from(layout.desc.block.max(1));
    let mut base = read_from(layout, first).min(u32::from(desc.mip_levels) - 1);
    let whole = |side: u64| side != 0 && side.is_multiple_of(block);
    while base > 0 && !(whole(desc.width >> base) && whole(u64::from(desc.height) >> base)) {
        base -= 1;
    }
    base
}

/// Effective first mip level a placed texture's host copy will read for a view
/// starting at `first`, accounting for [`over_cap`] on single-slice 2D non-XOR
/// textures.
#[cfg(windows)]
pub(crate) fn effective_first_mip(desc: &[u32; 14], first: u32) -> u32 {
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    base_level(&d, first)
}

/// For a placed single-slice 2D non-XOR texture whose bytes from `base` on are
/// only partly mapped, finds the sharpest block-aligned mip `m >= base` whose
/// bytes `[address, address + bytes_from(m))` are all mapped (console tiled
/// layouts place the tail at offset 0 and mip 0 last).
///
/// Returns `None` if the texture is not eligible for `base_level` clamping
/// (e.g. `Texture2DArray`, 3D, MSAA, XOR swizzle), `Some(u32::MAX)` if even
/// the tail block is not completely mapped yet, or `Some(m)` otherwise.
#[cfg(windows)]
fn mapped_mip_inner(desc: &ResourceDesc, address: u64, first: u32) -> Option<(u32, u32, bool)> {
    const TEXTURE_2D: u32 = 3;
    if address == 0
        || !fills(desc)
        || desc.dimension != TEXTURE_2D
        || desc.depth_or_array_size != 1
        || desc.mip_levels <= 1
        || desc.sample_count > 1
    {
        return None;
    }
    let t = texture_layout(desc).filter(|t| t.empty.is_none() && t.planes.len() == 1)?;
    let layout = &t.planes[0].layout;
    if !layout.addressable() {
        return None;
    }
    let base = base_level(desc, first);
    let need = layout.bytes_from(base);
    if need == 0 || crate::texture::gpu_mapped(address as *const u8, need as usize) {
        return Some((base, base, true));
    }
    let tail = layout.first_tail_mip.min(u32::from(desc.mip_levels) - 1);
    let block = u64::from(layout.desc.block.max(1));
    let whole = |side: u64| side != 0 && side.is_multiple_of(block);
    let mut fallback = base;
    for m in (base + 1)..=tail {
        if !(whole(desc.width >> m) && whole(u64::from(desc.height) >> m)) {
            continue;
        }
        fallback = m;
        let bytes = layout.bytes_from(m);
        if bytes > 0 && crate::texture::gpu_mapped(address as *const u8, bytes as usize) {
            return Some((m, fallback, true));
        }
    }
    Some((u32::MAX, fallback, false))
}

/// Like [`base_level`], raising the starting level to the sharpest mapped
/// block-aligned mip when sharper levels of a placed 2D texture have not
/// finished mapping yet. Prevents destroying a valid coarse copy or uploading
/// zero-filled mip 0 before its pages arrive.
#[cfg(windows)]
fn mapped_base_level(desc: &ResourceDesc, address: u64, first: u32) -> u32 {
    match mapped_mip_inner(desc, address, first) {
        Some((m, _, true)) => m,
        Some((_, fallback, false)) => fallback,
        None => base_level(desc, first),
    }
}

/// Sharpest completely-mapped block-aligned mip for a placed 2D texture
/// (`None` for textures that cannot clamp `base_level`, `Some(u32::MAX)` when
/// not even the tail block is fully mapped yet).
#[cfg(windows)]
pub(crate) fn sharpest_mapped_mip(desc: &[u32; 14], address: u64, first: u32) -> Option<u32> {
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    mapped_mip_inner(&d, address, first).map(|(m, _, _)| m)
}

/// Current host copy's `base` level for a placed texture, if a host copy
/// already exists.
#[cfg(windows)]
pub(crate) fn current_base(address: u64, desc: &[u32; 14]) -> Option<u32> {
    let placed = texture_at_made(address, desc)?;
    made_copy(placed.this()).map(|copy| copy.base)
}

/// Whether a placed texture description is a tiny single-mip placeholder
/// (`<= 4x4`, 1 mip) that is legitimately all zeros and should upload right away
/// without waiting in the blank-memory grace window.
#[cfg(windows)]
pub(crate) fn placed_is_small_dummy(desc: &[u32; 14]) -> bool {
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    d.mip_levels <= 1 && d.width <= 4 && d.height <= 4
}

/// The bytes of title memory a placed texture with the resource description
/// `desc` is read from for a view that starts at level `first`; `None` as
/// [`placed_bytes`]. Remembered: asked for every slot that is looked at.
#[cfg(windows)]
pub(crate) fn placed_bytes_from(desc: &[u32; 14], first: u32) -> Option<u64> {
    if first == 0 {
        return placed_bytes(desc);
    }
    type Known = std::collections::HashMap<([u32; 14], u32), Option<u64>>;
    thread_local! {
        static KNOWN: std::cell::RefCell<Known> = std::cell::RefCell::default();
    }
    KNOWN.with(|known| {
        *known.borrow_mut().entry((*desc, first)).or_insert_with(|| {
            let whole = placed_bytes(desc)?;
            // SAFETY: 56 bytes in the description's layout.
            let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
            let Some(t) = texture_layout(&d).filter(|t| t.empty.is_none() && t.planes.len() == 1) else {
                return Some(whole);
            };
            let layout = &t.planes[0].layout;
            Some(layout.bytes_from(read_from(layout, first)).min(whole))
        })
    })
}

/// Host copies replaced by ones with more levels, for as long as a thread
/// that asked for one may still be about to record its use
/// ([`host_resource`]): when, and the copy.
#[cfg(windows)]
static REPLACED: std::sync::Mutex<Vec<(u64, Made)>> = std::sync::Mutex::new(Vec::new());

/// Since the start: host copies made with a first level other than the
/// title's, and their bytes; host copies replaced by one with more levels;
/// bytes of title memory such copies' textures take whole.
#[cfg(windows)]
pub(crate) static HELD: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A view of the placed texture `this` that starts at level `first` is made
/// or brought up to date: a host copy without that level is replaced by one
/// with it (made and filled at the next use; the slots that show the old
/// one go on showing it until that is done).
#[cfg(windows)]
pub(crate) fn want_level(this: This, first: u32) {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER || !r.host.placed.load(Relaxed) {
        return;
    }
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((host, _)) = made.as_ref()
        && (host.base == 0 || host.base <= base_level(&r.desc, first))
    {
        if r.desc.mip_levels > 1 {
            crate::texlate::viewed(this as usize, first);
        }
        return;
    }
    let target = mapped_base_level(&r.desc, r.data() as u64, first);
    if r.desc.mip_levels > 1 {
        crate::texlate::viewed(this as usize, target);
    }
    let Some((host, _)) = made.as_ref() else {
        r.host.wanted.fetch_min(target, Relaxed);
        return;
    };
    if host.base == 0 || host.base <= target {
        return;
    }
    // The texture of a view a copy went into holds what title memory does
    // not: made again from title memory it would lose that
    // (`VICTORY_PLACED_COPIED`, [`placed_twins`]). It is made whole before
    // it is first copied into (`crate::texture::twin_copy`), so this keeps
    // a whole one.
    if placed_copied() && crate::texture::host_wrote(this as usize) {
        return;
    }
    r.host.wanted.store(target, Relaxed);
    // Under the lock, as in `let_go_idle`.
    crate::texture::unstage(this);
    r.host.grown.store(true, Relaxed);
    HELD[2].fetch_add(1, Relaxed);
    if let Some(old) = made.take() {
        if old.0.filled {
            sweep_members().remove(&(this as usize));
        }
        REPLACED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((crate::host::moment(), old));
    }
}

/// Counts for the memory line: host copies of textures the title fills
/// alive and their bytes; such copies let go as idle since the start and
/// their bytes; made again after that and their bytes; and host copies made
/// since the start.
#[cfg(windows)]
pub(crate) static KINDS: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Every title texture alive (not buffers), by address: for the sweep and
/// the memory line. A texture leaves the table before it is freed.
#[cfg(windows)]
static TEXTURES: std::sync::RwLock<std::collections::BTreeSet<usize>> =
    std::sync::RwLock::new(std::collections::BTreeSet::new());

/// Textures made since the table ([`TEXTURES`]) was last taken: they go
/// into it then. The sweep holds the table for as long as it walks (26 ms
/// at the longest, run `play-20261201-223027`), and a texture made
/// meanwhile waited for it, in `texture_at` with the lock of the placed
/// textures held, which every pass and draw that looks one up takes (waits
/// of 18 to 21 ms for it in the same run) [inference: that chain].
#[cfg(windows)]
static TEXTURES_NEW: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Fast flag skipping `TEXTURES.write()` when `TEXTURES_NEW` is empty.
#[cfg(windows)]
static TEXTURES_NEW_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Moves any pending newly created textures into [`TEXTURES`].
#[cfg(windows)]
fn textures_drain() {
    use std::sync::atomic::Ordering::{Acquire, Release};
    if !TEXTURES_NEW_PENDING.load(Acquire) {
        return;
    }
    let added: Vec<usize> = {
        let mut new = TEXTURES_NEW.lock().unwrap_or_else(|e| e.into_inner());
        TEXTURES_NEW_PENDING.store(false, Release);
        std::mem::take(&mut *new)
    };
    if added.is_empty() {
        return;
    }
    let mut all = crate::texture::action_memory::write_timed(&TEXTURES, 3);
    all.extend(added);
}

/// Shared read guard on the table of textures ([`TEXTURES`]), draining pending
/// additions first.
#[cfg(windows)]
fn textures() -> std::sync::RwLockReadGuard<'static, std::collections::BTreeSet<usize>> {
    textures_drain();
    crate::texture::action_memory::read_timed(&TEXTURES, 3)
}

/// Shared read guard on [`TEXTURES`] without re-draining `TEXTURES_NEW`
/// (call [`textures_drain`] once at the start of a multi-chunk sweep so
/// background sweeps do not take `TEXTURES.write()` every 128 items).
#[cfg(windows)]
fn textures_read() -> std::sync::RwLockReadGuard<'static, std::collections::BTreeSet<usize>> {
    crate::texture::action_memory::read_timed(&TEXTURES, 3)
}

/// Exclusive write guard on [`TEXTURES`], draining pending additions first
/// (used only by `Drop for Resource`).
#[cfg(windows)]
fn textures_write() -> std::sync::RwLockWriteGuard<'static, std::collections::BTreeSet<usize>> {
    let added: Vec<usize> = if TEXTURES_NEW_PENDING.load(std::sync::atomic::Ordering::Acquire) {
        let mut new = TEXTURES_NEW.lock().unwrap_or_else(|e| e.into_inner());
        TEXTURES_NEW_PENDING.store(false, std::sync::atomic::Ordering::Release);
        std::mem::take(&mut *new)
    } else {
        Vec::new()
    };
    let mut all = crate::texture::action_memory::write_timed(&TEXTURES, 3);
    if !added.is_empty() {
        all.extend(added);
    }
    all
}

#[cfg(windows)]
fn sweep_members() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>> {
    static MEMBERS: std::sync::Mutex<std::collections::BTreeSet<usize>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    MEMBERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Non-CPU-filled textures (`!fills(&desc)`): targets, depth, UAVs. Kept in a
/// small dedicated set so `reap_dead_targets` never clones all 170k+ entries
/// of `TEXTURES` every 5 seconds.
#[cfg(windows)]
fn target_members() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>> {
    static MEMBERS: std::sync::Mutex<std::collections::BTreeSet<usize>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    MEMBERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title textures the host renders to or writes (targets, depth,
/// unordered access), by the address of their memory: what a view the
/// title places in that memory in another format shows ([`alias_of`]). A
/// texture leaves the table before it is freed.
#[cfg(windows)]
static TARGETS_AT: std::sync::Mutex<std::collections::BTreeMap<u64, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// For `this`, a texture made for a view the title placed in memory
/// ([`texture_at`]): the title texture the host writes that lies in the same
/// memory, if there is one of the same size, levels and layers with texels of
/// the same width. The console reads such a texture through the view as it is
/// (the title packs light as R9G9B9E5 into R32_UINT textures with compute
/// shaders, which cannot write R9G9B9E5, and samples them through R9G9B9E5
/// views placed at the textures' addresses: the sky, the sky and light probes,
/// the bounced light the lighting pass adds). On the host the two are two
/// textures and what the shaders wrote exists in one of them only: the other
/// was filled from title memory, which nothing writes, so everything read
/// through such a view was black. Textures of several levels or layers count
/// too (the screen probes' light atlas has four levels, the camera's sky light
/// cache six layers, the cloud and sky tables are volumes): only textures of
/// one level and one layer were found at first, and the programs behind the
/// others read the title's unwritten memory - the sky light cache's second
/// stage wrote all zeros from a first stage that held light (run 88).
#[cfg(windows)]
pub(crate) fn alias_of(this: This) -> Option<This> {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    // A level count of 0 asks for a full chain: not counted here.
    let one = |d: &ResourceDesc| {
        d.dimension != BUFFER
            && d.mip_levels >= 1
            && d.depth_or_array_size >= 1
            && d.sample_count <= 1
    };
    if !r.host.placed.load(Relaxed) || !fills(&r.desc) || !one(&r.desc) {
        return None;
    }
    // Under the table's lock: a texture leaves it before it is freed.
    let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
    let other = *targets.get(&(r.data() as u64))? as This;
    let o = resource(other);
    const DEPTH: u32 = 0x2;
    let same = one(&o.desc)
        && o.desc.dimension == r.desc.dimension
        && o.desc.width == r.desc.width
        && o.desc.height == r.desc.height
        && o.desc.mip_levels == r.desc.mip_levels
        && o.desc.depth_or_array_size == r.desc.depth_or_array_size
        && o.desc.flags & DEPTH == 0
        && target_format(o.desc.format) == o.desc.format
        && element(o.desc.format).is_some_and(|e| e.1 == 1 && Some(e) == element(r.desc.format));
    if !same && r.desc.sample_count <= 1 {
        // What shaders wrote there is on the card in the other texture; this
        // one is filled from title memory, which they never reached. Each
        // kind of pair is said once.
        static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 6]>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let pair = [
            r.desc.width as u32,
            r.desc.height,
            r.desc.format,
            o.desc.width as u32,
            o.desc.height,
            o.desc.format,
        ];
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() < 64 && said.insert(pair) {
            tracing::warn!(
                view = ?this,
                texture = ?other,
                "a placed texture lies where a texture the host writes does, and is not like it (width, height, format of each): {pair:?}, levels {} and {}, layers {} and {}",
                r.desc.mip_levels, o.desc.mip_levels, r.desc.depth_or_array_size, o.desc.depth_or_array_size
            );
        }
    }
    same.then_some(other)
}

/// Says (once per kind of pair, at most 64 lines) that the texture the
/// title placed at `address` ([`texture_at`]), `this`, lies inside the
/// memory of a texture the host renders to or writes without starting
/// where that texture starts. [`alias_of`] finds only a view at the very
/// start; one placed further in (a level, a layer, a corner of an atlas) is
/// filled from title memory, which the host's writes never reach: what
/// lay there before (another texture's bytes) or zeros. Diagnostics for
/// textures that read as noise or black where the title rendered them.
#[cfg(windows)]
fn placed_inside_target(address: u64, this: This) {
    let hit = {
        let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
        targets
            .range(..address)
            .next_back()
            .map(|(&start, &other)| (start, other))
    };
    let Some((start, other)) = hit else {
        return;
    };
    let (r, o) = (resource(this), resource(other as This));
    let Some(size) = footprint(&o.desc).map(|f| f.size) else {
        return;
    };
    if address >= start.saturating_add(size) {
        return;
    }
    static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 8]>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let pair = [
        r.desc.width as u32,
        r.desc.height,
        r.desc.format,
        u32::from(r.desc.mip_levels),
        o.desc.width as u32,
        o.desc.height,
        o.desc.format,
        u32::from(o.desc.mip_levels),
    ];
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 64 && said.insert(pair) {
        tracing::warn!(
            view = ?this,
            texture = ?other,
            offset = format_args!("{:#x}", address - start),
            target_bytes = size,
            target_flags = format_args!("{:#x}", o.desc.flags),
            "a placed texture lies inside the memory of a texture the host writes, not at its start: it is filled from title memory, which the host's writes never reach (width, height, format, levels of each): {pair:?}"
        );
    }
}

/// Whether a texture described by `desc` takes its contents from title
/// memory: one the host neither renders to nor writes (no target, depth or
/// unordered access flag). Its host copy can be made again from that
/// memory; any other texture's contents exist on the host alone.
#[cfg(windows)]
fn fills(desc: &ResourceDesc) -> bool {
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    desc.dimension != BUFFER && desc.flags & TARGET_DEPTH_UNORDERED == 0
}

/// Whether the title fills texture `this` itself ([`fills`]).
#[cfg(windows)]
pub(crate) fn title_fills(this: This) -> bool {
    !this.is_null() && fills(&resource(this).desc)
}

/// Whether a placed texture description `desc` is title-filled ([`fills`]):
/// excludes buffers, render targets, depth/stencil targets, and UAV textures.
#[cfg(windows)]
pub(crate) fn placed_title_fills(desc: &[u32; 14]) -> bool {
    // SAFETY: 56 bytes in the description's layout (as `placed_size`).
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    fills(&d)
}

/// Whether the host supports `D3D12_FEATURE_D3D12_OPTIONS12::RelaxedFormatCastingSupported`
/// and `ID3D12Device10::CreateCommittedResource3`, allowing `R32_UINT` /
/// `R32_TYPELESS` UAV textures to be sampled directly as `R9G9B9E5_SHAREDEXP`
/// without a duplicate host texture or copy (`VICTORY_DIRECT_ALIAS=0`: off).
#[cfg(windows)]
fn relaxed_format_casting() -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("VICTORY_DIRECT_ALIAS").is_some_and(|v| v == "0") {
            return false;
        }
        let Some(host) = crate::host::host() else {
            return false;
        };
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let ok = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        let supported = ok.is_ok()
            && o.RelaxedFormatCastingSupported.as_bool()
            && windows::core::Interface::cast::<ID3D12Device10>(&host.device).is_ok();
        tracing::info!(
            relaxed_format_casting = supported,
            "zero-copy R32_UINT -> R9G9B9E5_SHAREDEXP alias casting"
        );
        supported
    })
}

/// Whether a texture with `desc` is eligible for zero-copy `R32_UINT` /
/// `R32_TYPELESS` -> `R9G9B9E5_SHAREDEXP` relaxed format casting via
/// `CreateCommittedResource3`.
#[cfg(windows)]
fn can_cast_r9g9b9e5(desc: &ResourceDesc) -> bool {
    const TARGET: u32 = 1;
    const DEPTH: u32 = 2;
    const UNORDERED: u32 = 4;
    if desc.dimension == BUFFER || desc.sample_count > 1 || desc.flags & DEPTH != 0 {
        return false;
    }
    if desc.flags & (TARGET | UNORDERED) == 0 {
        return false;
    }
    let fmt = target_format(pc_format(desc.format));
    fmt == 42 || fmt == 39
}

/// Direct zero-copy `R9G9B9E5_SHAREDEXP` alias resolutions since start.
#[cfg(windows)]
static DIRECT_ALIASES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Non-materializing check used by [`host_waits`]: true if `this` already has
/// a materialized castable `R32_UINT` / `R32_TYPELESS` alias source.
#[cfg(windows)]
fn direct_alias_ready(this: This) -> bool {
    const R9G9B9E5_SHAREDEXP: u32 = 67;
    if !relaxed_format_casting() {
        return false;
    }
    let Some(source) = alias_of(this) else {
        return false;
    };
    pc_format(resource(this).desc.format) == R9G9B9E5_SHAREDEXP
        && host_copy_with(source, |t| t.castable_r9g9b9e5) == Some(true)
}

/// If `this` is a placed `R9G9B9E5_SHAREDEXP` view aliasing a written
/// `R32_UINT` / `R32_TYPELESS` target created with relaxed format casting,
/// returns that target so callers can create the SRV directly on `source`
/// without allocating a duplicate host texture or copying.
///
/// Materializes `source` on demand if it is castable and has not been created
/// yet, preventing first-read temporal aliases from falling back to a duplicate
/// `R9G9B9E5` copy.
#[cfg(windows)]
pub(crate) fn direct_alias_of(this: This) -> Option<This> {
    use std::sync::atomic::Ordering::Relaxed;
    const R9G9B9E5_SHAREDEXP: u32 = 67;
    if !relaxed_format_casting() {
        return None;
    }
    let source = alias_of(this)?;
    if pc_format(resource(this).desc.format) != R9G9B9E5_SHAREDEXP {
        return None;
    }
    let castable = match host_copy_with(source, |t| t.castable_r9g9b9e5) {
        Some(v) => v,
        None if can_cast_r9g9b9e5(&resource(source).desc) => {
            hosted(source, true).is_some_and(|(h, _)| h.castable_r9g9b9e5)
        }
        None => false,
    };
    if castable {
        let n = DIRECT_ALIASES.fetch_add(1, Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            tracing::info!(
                view = ?this,
                source = ?source,
                count = n,
                "zero-copy R9G9B9E5_SHAREDEXP direct alias cast"
            );
        }
        Some(source)
    } else {
        None
    }
}

/// Runs `f` on `this`'s existing [`HostTexture`] under its lock without
/// allocating a new host copy or cloning the `Arc`.
#[cfg(windows)]
fn host_copy_with<R>(this: This, f: impl FnOnce(&HostTexture) -> R) -> Option<R> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    made.as_ref().map(|(h, _)| f(h))
}

/// Whether `this` is a texture whose host copy is not made yet (and may
/// still be): a descriptor slot written with a view of it waits
/// (`crate::descriptor::make_waiting`).
#[cfg(windows)]
pub(crate) fn host_waits(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    if direct_alias_ready(this) {
        return false;
    }
    let r = resource(this);
    r.desc.dimension != BUFFER
        && !r.host.refused.load(std::sync::atomic::Ordering::Relaxed)
        && r.host
            .made
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
}

/// The host side of title texture `this`: made now if it is not there and
/// `make` says so. `None` for buffers and for textures the host refuses.
#[cfg(windows)]
fn hosted(this: This, make: bool) -> Option<Made> {
    hosted_for(this, make, None)
}

#[cfg(windows)]
fn hosted_for(this: This, make: bool, fit: Option<(u32, &std::cell::Cell<bool>)>) -> Option<Made> {
    use std::sync::atomic::Ordering::Relaxed;
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let mut made = crate::texture::action_memory::lock_timed(&r.host.made, 2);
    if let Some((first, new)) = fit {
        new.set(made.is_none());
        if !fills(&r.desc) {
            return None;
        }
        let target = mapped_base_level(&r.desc, r.data() as u64, first);
        if let Some((h, _)) = &*made {
            if h.base > target {
                return None;
            }
        } else {
            r.host.wanted.fetch_min(target, Relaxed);
        }
    }
    if made.is_none() {
        if !make || r.host.refused.load(Relaxed) {
            return None;
        }
        let clear = r
            .host
            .clear
            .as_ref()
            .map_or(std::ptr::null(), |c| std::ptr::from_ref(c).cast::<c_void>());
        const TEXTURE_2D: u32 = 3;
        let shape_fits = fills(&r.desc)
            && r.desc.dimension == TEXTURE_2D
            && r.desc.depth_or_array_size == 1
            && r.desc.mip_levels > 1
            && r.desc.sample_count <= 1;
        // The levels views show, those of the slots shaders
        // pick by index among them.
        let is_alias = r.host.placed.load(Relaxed) && alias_of(this).is_some();
        let title_filled = can_pool_or_evict_as_title_filled(fills(&r.desc), is_alias);
        let mut base = 0;
        if shape_fits
            && r.host.placed.load(Relaxed)
            && !is_alias
            && !r.host.copy_destination.load(std::sync::atomic::Ordering::Acquire)
        {
            let wanted = r.host.wanted.load(Relaxed);
            let viewed = crate::descriptor::host::first_viewed(r.data() as u64).unwrap_or(u32::MAX);
            let first = wanted.min(viewed);
            base = mapped_base_level(
                &r.desc,
                r.data() as u64,
                if first == u32::MAX { 0 } else { first },
            );
        }
        let texture = match fit {
            Some(_) => host_texture_in(
                &r.desc.from_level(base),
                r.host.state,
                clear,
                false,
                false,
                !is_alias,
                &r.host.castable,
            ),
            None => host_texture_in(
                &r.desc.from_level(base),
                r.host.state,
                clear,
                false,
                true,
                !is_alias,
                &r.host.castable,
            ),
        };
        let Some((texture, castable_r9g9b9e5, casts, override_state)) = texture else {
            // Do not permanently poison `r.host.refused` on transient OOM
            // (`upload_refused()`), otherwise the texture stays stuck on its
            // neutral grey/white fallback forever even after VRAM recovers.
            if fit.is_none() && !crate::residency::upload_refused() {
                r.host.refused.store(true, Relaxed);
            }
            return None;
        };
        let twin = twin_texture(&r.desc, &texture);
        // One line per depth texture with unordered access: its address is
        // the one target dumps and the captured frame's list of commands
        // name.
        if r.desc.flags & 6 == 6 {
            tracing::info!(
                resource = ?this,
                desc = ?r.desc,
                twin = twin.is_some(),
                "depth texture with unordered access"
            );
        }
        let state = override_state.unwrap_or_else(|| {
            crate::host::legal_state(&texture, crate::host::texture_state(r.host.state))
        });
        let mut host = HostTexture::new(texture, state);
        host.castable_r9g9b9e5 = castable_r9g9b9e5;
        host.casts = casts;
        host.base = base;
        host.grown.store(r.host.grown.swap(false, Relaxed), Relaxed);
        if base > 0 {
            HELD[0].fetch_add(1, Relaxed);
            HELD[1].fetch_add(host.bytes, Relaxed);
            HELD[3].fetch_add(footprint(&r.desc).map_or(0, |f| f.size), Relaxed);
        }
        host.filled = title_filled;
        if host.filled {
            sweep_members().insert(this as usize);
            KINDS[0].fetch_add(1, Relaxed);
            KINDS[1].fetch_add(host.bytes, Relaxed);
        }
        if r.host.gone.load(Relaxed) {
            {
                let seen = r.host.evicted_at.swap(0, Relaxed);
                let age = KINDS[3].load(Relaxed);
                let space = KINDS[1].load(Relaxed);
                if seen != 0 && age.saturating_sub(seen - 1) < space {
                    r.host.protect_to.store(age.saturating_add(space), Relaxed);
                    REFAULT[0].fetch_add(1, Relaxed);
                    REFAULT[1].fetch_add(host.bytes, Relaxed);
                }
            }
            KINDS[4].fetch_add(1, Relaxed);
            KINDS[5].fetch_add(host.bytes, Relaxed);
        }
        KINDS[6].fetch_add(1, Relaxed);
        *made = Some((std::sync::Arc::new(host), twin));
        // Slots the title wrote with views of it while it had no host copy
        // are made before the next submission runs.
        crate::descriptor::texture_made(this as usize);
    }
    let now = crate::host::moment();
    if r.host.used.load(Relaxed) != now {
        r.host.used.store(now, Relaxed);
    }
    made.clone()
}

/// The host copy of title texture `this` if it is made, without making it
/// (for diagnostics, which must not count as a use).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_made<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (host, _) = hosted(this, false)?;
    // SAFETY: as in `host_resource`.
    Some(unsafe { &*std::ptr::from_ref(&host.texture) })
}

/// Unconditional host-texture floor for a given local VRAM budget (`None` when
/// the adapter does not report one): up to 2 GiB, capped at a quarter of the
/// reported budget so 4–6 GiB cards do not bypass the budget check early.
#[cfg(any(windows, test))]
fn texture_floor_bytes(vram_budget: Option<u64>) -> u64 {
    const MAX_FLOOR: u64 = 2 << 30;
    match vram_budget {
        Some(budget) => MAX_FLOOR.min(budget / 4),
        None => MAX_FLOOR,
    }
}

/// Whether more host copies of textures the title fills may be made for shaders
/// that pick textures by index (`draw.rs` `heap_textures`): always up to
/// [`texture_floor_bytes`] bytes of them, beyond that while the card's memory
/// in use by this process is under [`room_cap_percent`] of the budget the
/// system gives it, and under [`room_percent`] with the free space of texture
/// blocks taken off. Past the budget the system moves the card's memory into
/// the PC's, which ended runs 20 and 24.
#[cfg(windows)]
pub(crate) fn room(memory: Option<[u64; 4]>) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const WITHOUT_BUDGET: u64 = 4 << 30;
    let filled = KINDS[1].load(Relaxed);
    if let Some([budget, ..]) = memory {
        LAST_BUDGET.store(budget, Relaxed);
    }
    let floor = texture_floor_bytes(memory.map(|[budget, ..]| budget));
    if filled < floor {
        return true;
    }
    match memory {
        // What is kept for the render targets a world makes in its first
        // frame ([`targets_room_kept`]) counts as used.
        Some([budget, used, ..]) => {
            used < budget / 100 * effective_room_cap_percent(budget)
                && used.saturating_sub(crate::pool::texture_room()) + targets_room_kept()
                    < budget / 100 * effective_room_percent(budget)
        }
        None => filled < WITHOUT_BUDGET,
    }
}

/// The bytes of the card's memory the texture queue leaves free for
/// render targets and other host copies the host itself writes that are
/// not made yet: 3,072 MB less what such copies hold now.
///
/// Measured (runs 193, 197, 198): 652 MB of them before the world, 2,255
/// to 2,352 MB right after its first frame, 2,800 to 3,100 MB two minutes
/// on, none of them idle (run 198's census). They are made with no room
/// test, in the same frame as the card copies of title buffers (762 MB),
/// after the texture queue has filled the card to its line with textures
/// written while the world loaded (7.3 GB of them at the first world frame
/// of run 193, of which 2.3 GB were let go again within 13 seconds). The
/// card then stood at 99 to 100.5 % of its budget, buffer copies were
/// turned down for good (31 of 95 made: the frame 355 ms where 95 give
/// 238), and the queue was refused from the first world frame on. With
/// their room kept, the queue stops that much earlier while the world
/// loads and gets it back as the targets are made.
#[cfg(any(windows, test))]
const TARGETS_ROOM_MOST: u64 = 3221225472;
#[cfg(any(windows, test))]
const TARGETS_SETTLE_MS: u64 = 20_000;
#[cfg(any(windows, test))]
const TARGETS_SETTLE_STEP: u64 = 64 << 20;
/// Lower settle floor once the world is actively drawing: above the ~652 MiB
/// pre-world footprint and below Series S 720p (~1.0-1.25 GiB) and Series X
/// 1080p (~1.45-1.53 GiB) in-world footprints (neither of which reaches
/// `TARGETS_ROOM_MOST / 2` = 1,536 MiB).
#[cfg(any(windows, test))]
const TARGETS_WORLD_FLOOR: u64 = 768 << 20;
/// Average draws per frame that distinguish an active world from menus,
/// pause/map screens, and loading transitions (~7-85 draws/frame in menus,
/// ~250-420 in pause/reload screens, vs 1,050-7,500+ in gameplay).
#[cfg(any(windows, test))]
const WORLD_DRAWS_PER_FRAME: u64 = 1_000;
/// Duration below [`WORLD_DRAWS_PER_FRAME`] before treating the title as
/// having left the world (restoring the full pre-world reserve for the next load,
/// unless it has latched: [`TargetsRoomTracker::latched`]).
#[cfg(any(windows, test))]
const WORLD_LEAVE_MS: u64 = 5_000;
/// Minimum frames between draw-rate samples to avoid single-frame jitter.
#[cfg(any(windows, test))]
const WORLD_SAMPLE_FRAMES: u64 = 10;

#[cfg(any(windows, test))]
struct TargetsRoomTracker {
    last_targets: u64,
    grew_at: u64,
    sample_frames: u64,
    sample_drawn: u64,
    world_since: Option<u64>,
    non_world_since: Option<u64>,
    in_world: bool,
    /// Set when [`Self::kept`] first gives 0 because the targets have settled
    /// (upstream 0627ba69's `SETTLED`). From then on `kept` gives 0 whatever the
    /// targets and the draws do: a later growth during play, and a return to a
    /// menu or a reload, do not bring the reserve back.
    latched: bool,
}

#[cfg(any(windows, test))]
impl TargetsRoomTracker {
    const fn new() -> Self {
        Self {
            last_targets: 0,
            grew_at: 0,
            sample_frames: 0,
            sample_drawn: 0,
            world_since: None,
            non_world_since: None,
            in_world: false,
            latched: false,
        }
    }

    fn kept(&mut self, targets: u64, frames: u64, drawn: u64, now: u64) -> u64 {
        if self.latched {
            return 0;
        }
        if targets >= self.last_targets.saturating_add(TARGETS_SETTLE_STEP) {
            self.last_targets = targets;
            self.grew_at = now;
        } else if targets.saturating_add(TARGETS_SETTLE_STEP) <= self.last_targets {
            self.last_targets = targets;
        }

        let df = frames.saturating_sub(self.sample_frames);
        if df >= WORLD_SAMPLE_FRAMES {
            let avg_draws = drawn.saturating_sub(self.sample_drawn) / df;
            self.sample_frames = frames;
            self.sample_drawn = drawn;
            if avg_draws >= WORLD_DRAWS_PER_FRAME {
                self.non_world_since = None;
                let ws = *self.world_since.get_or_insert(now);
                if now.saturating_sub(ws) >= TARGETS_SETTLE_MS {
                    self.in_world = true;
                }
            } else {
                self.world_since = None;
                let nws = *self.non_world_since.get_or_insert(now);
                if now.saturating_sub(nws) >= WORLD_LEAVE_MS {
                    self.in_world = false;
                }
            }
        }

        let settled = now.saturating_sub(self.grew_at) >= TARGETS_SETTLE_MS;
        let above_legacy = targets >= TARGETS_ROOM_MOST / 2;
        let above_world = self.in_world && targets >= TARGETS_WORLD_FLOOR;
        if settled && (above_legacy || above_world) {
            self.latched = true;
            0
        } else {
            TARGETS_ROOM_MOST.saturating_sub(targets)
        }
    }
}

/// The reserve [`TargetsRoomTracker::kept`] gives for what the targets hold
/// now. Once it has latched to 0 it stays 0, and callers read that without
/// the tracker's lock: [`room`] asks at each pass of `heap_textures` and every
/// 32 MiB it uploads, not only through [`room_flags_lately`]'s 100 ms cache.
#[cfg(windows)]
pub(crate) fn targets_room_kept() -> u64 {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    // `TargetsRoomTracker::latched` as stored under the lock, where it is set
    // and never cleared; nothing else is read with it. Seen set, 0 is what the
    // tracker would give; seen clear late, the lock is taken and it gives 0.
    static LATCHED: AtomicBool = AtomicBool::new(false);
    if LATCHED.load(Relaxed) {
        return 0;
    }
    // Every host texture's bytes less those of the copies the title fills.
    let targets = HOST_TEXTURES[1]
        .load(Relaxed)
        .saturating_sub(KINDS[1].load(Relaxed));
    // Once render targets have settled (no >= 64 MiB growth for `TARGETS_SETTLE_MS`),
    // return the unused reserve back to the texture budget (Vertex / HotScarlett), and
    // latch it there for good (0627ba69) so later small RT resizes during play do not
    // re-impose a ~1.2 GiB phantom reserve and trigger full-table eviction sweeps while
    // gigabytes of VRAM remain free.
    static TRACKER: std::sync::Mutex<TargetsRoomTracker> =
        std::sync::Mutex::new(TargetsRoomTracker::new());
    let mut tracker = TRACKER.lock().unwrap_or_else(|e| e.into_inner());
    let kept = tracker.kept(
        targets,
        crate::frame::current(),
        crate::draw::drawn(),
        crate::host::now_ms(),
    );
    if tracker.latched {
        LATCHED.store(true, Relaxed);
    }
    kept
}

/// [`room`] as it was at most a tenth of a second ago, for a question
/// asked of many textures a frame ([`room`] asks the system each time).
///
/// Packs two booleans per 100 ms tick: bit 0 = [`room`] (new textures may grow
/// the pool), bit 1 = [`stand_in_room`] (card is still below its hard cap so
/// keeping an existing stand-in texture on a rewritten slot is safe).
#[cfg(windows)]
fn room_flags_lately() -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    // The tenth of a second of the last asking, counted from 1, and its
    // two answer bits in the lowest two bits.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = crate::host::now_ms() / 100 + 1;
    let last = LAST.load(Relaxed);
    if last >> 2 == tenth {
        return last & 3;
    }
    let memory = crate::host::host().and_then(|h| h.video_memory());
    let open = room(memory);
    let stand_in = stand_in_room(memory);
    let flags = (u64::from(stand_in) << 1) | u64::from(open);
    LAST.store((tenth << 2) | flags, Relaxed);
    flags
}

/// Whether new host copies may grow the card's texture pool, cached per 100 ms.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn room_lately() -> bool {
    room_flags_lately() & 1 != 0
}

/// Whether keeping an already-resident stand-in texture on a rewritten slot
/// (which allocates no new VRAM) is safe, cached per 100 ms: true while VRAM
/// stays under [`effective_room_cap_percent`], so soft admission pauses at
/// [`effective_room_percent`] do not blank rewritten slots to grey/black.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn stand_in_room_lately() -> bool {
    room_flags_lately() & 2 != 0
}

/// True when the card is below its hard cap ([`effective_room_cap_percent`]).
#[cfg(windows)]
pub(crate) fn stand_in_room(memory: Option<[u64; 4]>) -> bool {
    match memory {
        Some([budget, used, ..]) => used < budget / 100 * effective_room_cap_percent(budget),
        None => true,
    }
}

/// The share of the card's budget, in percent, up to which host copies of
/// textures picked by index are made ([`room`]). On cards with a DXGI budget
/// of 16 GiB or more (e.g. 20-24 GB cards), `86%` leaves ~2.5 GiB idle while
/// choking high-speed streaming and forcing heavy eviction churn; `90%` / `94%`
/// still leaves ~1.1-1.8 GiB headroom below DXGI budget.
#[cfg(windows)]
const ROOM_PERCENT: u64 = 86;
#[cfg(windows)]
const ROOM_CAP_PERCENT: u64 = 92;
#[cfg(windows)]
const HIGH_VRAM_BUDGET: u64 = 16 << 30;
#[cfg(windows)]
const HIGH_VRAM_ROOM_PERCENT: u64 = 90;
#[cfg(windows)]
const HIGH_VRAM_ROOM_CAP_PERCENT: u64 = 94;
#[cfg(windows)]
const HWRT_HIGH_VRAM_ROOM_PERCENT: u64 = 86;
#[cfg(windows)]
const HWRT_HIGH_VRAM_ROOM_CAP_PERCENT: u64 = 90;

/// Last DXGI local budget seen by [`room`] (bytes; 0 before first query).
#[cfg(windows)]
static LAST_BUDGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn env_percent(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|percent| percent.clamp(50, 97))
}

#[cfg(windows)]
fn room_percent_for(override_pct: Option<u64>, budget: u64) -> u64 {
    room_percent_for_mode(override_pct, budget, crate::hwrt::rt_active())
}

#[cfg(windows)]
fn room_percent_for_mode(override_pct: Option<u64>, budget: u64, hwrt: bool) -> u64 {
    override_pct.unwrap_or(if budget >= HIGH_VRAM_BUDGET {
        if hwrt {
            HWRT_HIGH_VRAM_ROOM_PERCENT
        } else {
            HIGH_VRAM_ROOM_PERCENT
        }
    } else {
        ROOM_PERCENT
    })
}

#[cfg(windows)]
fn room_cap_percent_for(override_pct: Option<u64>, budget: u64) -> u64 {
    room_cap_percent_for_mode(override_pct, budget, crate::hwrt::rt_active())
}

#[cfg(windows)]
fn room_cap_percent_for_mode(override_pct: Option<u64>, budget: u64, hwrt: bool) -> u64 {
    override_pct.unwrap_or(if budget >= HIGH_VRAM_BUDGET {
        if hwrt {
            HWRT_HIGH_VRAM_ROOM_CAP_PERCENT
        } else {
            HIGH_VRAM_ROOM_CAP_PERCENT
        }
    } else {
        ROOM_CAP_PERCENT
    })
}

#[cfg(windows)]
fn room_percent_override() -> Option<u64> {
    static ON: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_percent("VICTORY_TEXTURE_ROOM_PERCENT"))
}

#[cfg(windows)]
fn room_cap_percent_override() -> Option<u64> {
    static ON: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_percent("VICTORY_TEXTURE_ROOM_CAP_PERCENT"))
}

/// Effective soft room line for `budget`: `VICTORY_TEXTURE_ROOM_PERCENT` if
/// set, else `90` on >=16 GiB budgets and `86` below.
#[cfg(windows)]
pub(crate) fn effective_room_percent(budget: u64) -> u64 {
    room_percent_for(room_percent_override(), budget)
}

/// Effective hard room cap for `budget`: `VICTORY_TEXTURE_ROOM_CAP_PERCENT` if
/// set, else `94` on >=16 GiB budgets and `92` below.
#[cfg(windows)]
pub(crate) fn effective_room_cap_percent(budget: u64) -> u64 {
    room_cap_percent_for(room_cap_percent_override(), budget)
}

/// Effective eviction line for `vram_plan_at`: follows `effective_room_percent`
/// when `VICTORY_TEXTURE_KEEP=line` OR when `VICTORY_TEXTURE_ROOM_PERCENT` is
/// unset (so >=16 GiB cards align eviction with their `90%` room line), else
/// keeps the legacy `86%` line.
#[cfg(windows)]
pub(crate) fn effective_keep_line(budget: u64) -> u64 {
    static FOLLOW_LINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let follow = *FOLLOW_LINE.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_KEEP").is_ok_and(|v| v.trim() == "line")
    });
    if follow || room_percent_override().is_none() {
        effective_room_percent(budget)
    } else {
        ROOM_PERCENT
    }
}

/// The card's memory in use, less the free space of texture blocks, under
/// which [`room`] lets new textures be made: `VICTORY_TEXTURE_ROOM_PERCENT`
/// (50 to 97), else `90` on >=16 GiB budgets and [`ROOM_PERCENT`] below.
#[cfg(windows)]
pub(crate) fn room_percent() -> u64 {
    effective_room_percent(LAST_BUDGET.load(std::sync::atomic::Ordering::Relaxed))
}

/// The card's memory in use, all of it, under which [`room`] lets new
/// textures be made: `VICTORY_TEXTURE_ROOM_CAP_PERCENT` (50 to 97), else `94`
/// on >=16 GiB budgets and [`ROOM_CAP_PERCENT`] below.
/// Past the budget the kernel does not refuse memory: it moves what does not
/// fit to the PC's memory, which the card then reads over the bus. Raised,
/// fewer textures wait; too high, frames stall at random.
#[cfg(windows)]
pub(crate) fn room_cap_percent() -> u64 {
    effective_room_cap_percent(LAST_BUDGET.load(std::sync::atomic::Ordering::Relaxed))
}

/// For the card accounting line ([`card_accounting`]): the title texture
/// made for a view of memory at `address` with the resource description
/// `desc`, if there is one ([`texture_at`] makes it; this does not).
#[cfg(windows)]
pub(crate) fn placed_known(address: u64, desc: &[u32; 14]) -> Option<Placed> {
    // Without the filler words and with them: whichever `texture_at` keeps.
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let map = placed_shard(address)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.get(&(address, key))
        .or_else(|| map.get(&(address, *desc)))
        .map(|&r| Placed::retain(r as This))
}

/// Whether a texture uploaded while only part of its memory is mapped is shown
/// from its first whole level (`VICTORY_PARTLY_CLAMP=0`: off, as before). On
/// by default: a placed texture's smaller levels lie first in its memory and
/// arrive first, while views name sharper unmapped levels that read as black.
#[cfg(windows)]
pub(crate) fn partly_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PARTLY_CLAMP").is_none_or(|v| v != "0"))
}

/// The most detailed level, from `first` on, of a placed texture described by
/// `desc` whose memory lies inside the first `mapped` bytes of what a view from
/// `first` reads; `first` where levels cannot be told apart.
#[cfg(windows)]
pub(crate) fn first_whole_level(desc: &[u32; 14], first: u32, mapped: u64) -> u32 {
    let levels = (desc[7] >> 16).clamp(1, 16);
    first_whole_of(first, levels, mapped, |level| placed_bytes_from(desc, level))
}

#[cfg(any(windows, test))]
fn first_whole_of(
    first: u32,
    levels: u32,
    mapped: u64,
    bytes_from: impl Fn(u32) -> Option<u64>,
) -> u32 {
    let Some(all) = bytes_from(first) else {
        return first;
    };
    if mapped >= all || first + 1 >= levels {
        return first;
    }
    if bytes_from(first + 1).is_none_or(|next| next >= all) {
        return first;
    }
    (first + 1..levels)
        .find(|&level| bytes_from(level).is_some_and(|bytes| bytes <= mapped))
        .unwrap_or(levels - 1)
}

/// The first level a partly mapped placed texture `this` is shown from
/// ([`show_whole_from`]); 0: from where its views say.
#[cfg(windows)]
pub(crate) fn partly_shown(this: This) -> u32 {
    if this.is_null() {
        return 0;
    }
    resource(this)
        .host
        .shown
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// Shows placed texture `this` from `level` on (0: as its views say), for a
/// texture that arrived in part. Returns whether that changed.
#[cfg(windows)]
pub(crate) fn show_whole_from(this: This, level: u32) -> bool {
    !this.is_null()
        && resource(this)
            .host
            .shown
            .swap(level, std::sync::atomic::Ordering::Relaxed)
            != level
}

/// For the card accounting line: whether title texture `this` has a host
/// copy now (2), had one that was let go and not made again (1), or never
/// had one (0); the bytes (its host copy's on the card, or without one
/// what its console layout takes in title memory); and where its title
/// memory is. `None` for buffers. Not a use of the texture.
#[cfg(windows)]
pub(crate) fn copy_state(this: This) -> Option<(u8, u64, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let memory = r.data() as u64;
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    Some(match made.as_ref() {
        Some((host, _)) => (2, host.bytes, memory),
        None => (
            u8::from(r.host.gone.load(Relaxed)),
            footprint(&r.desc).map_or(0, |f| f.size),
            memory,
        ),
    })
}

/// One line of where the card's memory is and what the queue of textures
/// picked by index would need (`VICTORY_CARD_ACCOUNTING=1`; `draw.rs`
/// `card_accounting` says when, and hands over the queue's side: `room`
/// as the pass found it, `due` its counts, `never` and `gone` the memory
/// of the due textures without a host copy). The line holds
/// - the host copies of textures the title fills that are alive: how
///   many, their bytes, and the bytes of the levels whose title memory is
///   not mapped (a host copy is made with every level of the description;
///   a texture streaming in has its small levels only). A copy's bytes
///   are shared out to its levels by their texels, so that part is an
///   estimate;
/// - the due slots: how many, and their textures by what they have on
///   the card (a host copy alive: no card memory needed; never one; one
///   that was let go), with the bytes the last two would need and how
///   much of their memory is mapped now;
/// - the host copies let go, made again and made since the line before.
///
/// The textures are noted under the table's lock (their memory, their
/// description, their copy's bytes: about a millisecond for 18,000) and
/// the kernel is asked about their memory on a thread of its own, after
/// the lock is given back: one question for a texture that is all there
/// (up to 256 pages each; 18,000 textures of 5.5 GB are 1.4 million
/// pages, some 20,000 questions), one per level and array slice more for
/// one that is not. Not measured: a tenth to half a second is expected,
/// and the line says what it took. No line is begun while one is walking.
#[cfg(windows)]
pub(crate) fn card_accounting(
    room: bool,
    due: [u64; 5],
    never: Vec<(u64, u64)>,
    gone: Vec<(u64, u64)>,
) {
    use std::sync::atomic::Ordering::Relaxed;
    static WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Host copies let go and their bytes, made again and their bytes, and
    // made in all, at the line before.
    static BEFORE: [std::sync::atomic::AtomicU64; 5] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 5];
    if WALKING.swap(true, Relaxed) {
        return;
    }
    let began = crate::clock::Instant::now();
    let mut copies: Vec<(usize, ResourceDesc, u64)> = Vec::new();
    // Textures the title fills without a host copy: never one, one let go.
    let mut without = [0u64; 2];
    {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: as in `let_go_idle`.
            let r = unsafe { &*(at as *const Resource) };
            if !fills(&r.desc) {
                continue;
            }
            let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
            match made.as_ref() {
                Some((host, _)) => copies.push((r.data() as usize, r.desc, host.bytes)),
                None => without[usize::from(r.host.gone.load(Relaxed))] += 1,
            }
        }
    }
    let kinds = KINDS.each_ref().map(|k| k.load(Relaxed));
    let mut since = [0u64; 5];
    for ((slot, now), before) in since
        .iter_mut()
        .zip([kinds[2], kinds[3], kinds[4], kinds[5], kinds[6]])
        .zip(&BEFORE)
    {
        *slot = now.saturating_sub(before.swap(now, Relaxed));
    }
    let video = crate::host::host().and_then(|h| h.video_memory());
    let noted_us = began.elapsed().as_micros() as u64;
    let walk = move || {
        fn texels(m: &texture::Mip) -> u64 {
            u64::from(m.width) * u64::from(m.height) * u64::from(m.depth)
        }
        let began = crate::clock::Instant::now();
        // Copies; their bytes; the bytes of levels not mapped; copies with
        // a level not mapped; with the largest level not mapped; with no
        // level mapped; copies without a console layout (not asked).
        let mut c = [0u64; 7];
        for &(memory, desc, bytes) in &copies {
            c[0] += 1;
            c[1] += bytes;
            let Some(layout) = texture_layout(&desc)
                .filter(|t| t.empty.is_none())
                .map(|t| t.planes[0].layout.clone())
            else {
                c[6] += 1;
                continue;
            };
            if layout.size == 0
                || crate::texture::gpu_mapped(memory as *const u8, layout.size as usize)
            {
                continue;
            }
            c[3] += 1;
            // Every slice holds the whole chain: the levels of the tail in
            // its first block, the others after it from the smallest up
            // (`victory_formats::texture::Layout`).
            let mips = &layout.mips;
            let tail = (layout.first_tail_mip as usize).min(mips.len());
            let there = |from: u64, to: u64| {
                (0..u64::from(layout.slices)).all(|slice| {
                    let at = memory as u64 + slice * layout.slice_size + from;
                    crate::texture::gpu_mapped(at as *const u8, (to - from) as usize)
                })
            };
            let all: u64 = mips.iter().map(texels).sum::<u64>().max(1);
            let (mut missing, mut any) = (0u64, false);
            for (level, m) in mips.iter().enumerate().take(tail) {
                let end = if level == 0 {
                    layout.slice_size
                } else {
                    mips[level - 1].offset
                };
                if end <= m.offset {
                    continue;
                }
                if there(m.offset, end) {
                    any = true;
                } else {
                    missing += texels(m);
                    c[4] += u64::from(level == 0);
                }
            }
            if tail < mips.len() {
                if there(0, layout.alignment.min(layout.slice_size).max(1)) {
                    any = true;
                } else {
                    missing += mips[tail..].iter().map(texels).sum::<u64>();
                }
            }
            c[2] += (u128::from(bytes) * u128::from(missing) / u128::from(all)) as u64;
            c[5] += u64::from(!any);
        }
        // Of the due textures without a host copy: how many; the bytes of
        // their memory; with all of it mapped, and those bytes; with part
        // of it mapped, and the bytes that are; with none of it mapped.
        let mapped = |list: &[(u64, u64)]| {
            let mut n = [0u64; 7];
            for &(at, len) in list {
                n[0] += 1;
                n[1] += len;
                let there = crate::texture::mapped_bytes(at as *const u8, len as usize);
                if len > 0 && there >= len {
                    n[2] += 1;
                    n[3] += len;
                } else if there > 0 {
                    n[4] += 1;
                    n[5] += there;
                } else {
                    n[6] += 1;
                }
            }
            n
        };
        let (never, gone) = (mapped(&never), mapped(&gone));
        let [budget_mb, used_mb] = video.map_or([0, 0], |v| [v[0] >> 20, v[1] >> 20]);
        let [
            copies_n,
            copies_mb,
            unmapped_mb,
            partly,
            largest,
            nothing,
            unknown,
        ] = [c[0], c[1] >> 20, c[2] >> 20, c[3], c[4], c[5], c[6]];
        let [without_never, without_gone] = without;
        let [due_slots, due_uploaded, due_other, alive_n, alive_mb] =
            [due[0], due[1], due[2], due[3], due[4] >> 20];
        let [
            never_n,
            never_mb,
            never_whole,
            never_whole_mb,
            never_part,
            never_part_mb,
            never_none,
        ] = [
            never[0],
            never[1] >> 20,
            never[2],
            never[3] >> 20,
            never[4],
            never[5] >> 20,
            never[6],
        ];
        let [
            gone_n,
            gone_mb,
            gone_whole,
            gone_whole_mb,
            gone_part,
            gone_part_mb,
            gone_none,
        ] = [
            gone[0],
            gone[1] >> 20,
            gone[2],
            gone[3] >> 20,
            gone[4],
            gone[5] >> 20,
            gone[6],
        ];
        let [let_go, let_go_mb, again, again_mb, made] =
            [since[0], since[1] >> 20, since[2], since[3] >> 20, since[4]];
        let walk_ms = began.elapsed().as_millis() as u64;
        tracing::info!(
            "card accounting: room {room}, the card {used_mb} MB in use of a budget of {budget_mb} MB; host copies of textures the title \
             fills: {copies_n} alive {copies_mb} MB, of which {unmapped_mb} MB are levels whose title memory is not mapped ({partly} copies \
             with such a level, {largest} of them the largest level, {nothing} with no level mapped; {unknown} without a console layout, not \
             asked); title textures without a host copy: {without_never} never had one, {without_gone} had one let go; due slots: \
             {due_slots} ({due_uploaded} uploaded before, {due_other} of nothing the title fills), their textures: {alive_n} with a host \
             copy alive ({alive_mb} MB, no card memory needed); {never_n} that never had one ({never_mb} MB of title memory: {never_whole} \
             all mapped {never_whole_mb} MB, {never_part} in part {never_part_mb} MB mapped, {never_none} not mapped); {gone_n} whose host \
             copy was let go ({gone_mb} MB: {gone_whole} all mapped {gone_whole_mb} MB, {gone_part} in part {gone_part_mb} MB mapped, \
             {gone_none} not mapped); since the line before: {let_go} host copies let go {let_go_mb} MB, {again} made again {again_mb} MB, \
             {made} made in all; noting took {noted_us} us on the frame's thread, the walk {walk_ms} ms on its own"
        );
        WALKING.store(false, Relaxed);
    };
    if std::thread::Builder::new()
        .name("card accounting".into())
        .spawn(move || {
            crate::cores::pin_background_worker("card accounting");
            crate::cores::set_background_priority(true);
            walk();
        })
        .is_err()
    {
        WALKING.store(false, Relaxed);
    }
}

#[cfg(windows)]
static REFAULT: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

#[cfg(windows)]
static LEAVING_ALONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
pub(crate) static LET_GO_FOR: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

#[cfg(windows)]
const IDLE_FRAMES: u64 = 4;

#[cfg(windows)]
static QUIET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn quiet(may: bool) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    may && QUIET
        .fetch_update(Relaxed, Relaxed, |left| left.checked_sub(1))
        .is_ok()
}

#[cfg(windows)]
struct Idle {
    order: u64,
    at: usize,
    bytes: u64,
    piece: Option<crate::pool::Piece>,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Fate {
    Kept,
    WaitedOut,
    Emptied,
}

#[cfg(windows)]
fn block_fates(
    blocks: &[Option<crate::pool::Standing>],
    idle_in: &[u64],
    wanted_back: u64,
) -> (Vec<Fate>, u64) {
    let staying = |block: usize| blocks[block].map_or(0, |b| b.staying());
    let mut fate = vec![Fate::Kept; blocks.len()];
    let mut whole: Vec<(u64, usize)> = (0..blocks.len())
        .filter(|&block| staying(block) > 0 && idle_in[block] == staying(block))
        .map(|block| (staying(block), block))
        .collect();
    whole.sort_unstable();
    let mut back = 0u64;
    for (_, block) in whole {
        if back >= wanted_back {
            break;
        }
        back += crate::pool::BLOCK;
        fate[block] = Fate::Emptied;
    }
    let waited = wanted_back
        .saturating_sub(back)
        .div_ceil(crate::pool::BLOCK) as usize;
    let mut pinned: Vec<(bool, u64, usize)> = (0..blocks.len())
        .filter(|&block| fate[block] == Fate::Kept)
        .filter_map(|block| {
            let b = blocks[block]?;
            if b.stuck {
                return None;
            }
            let pinned = b.staying().checked_sub(idle_in[block])?;
            (pinned > 0).then_some((!b.draining, pinned, block))
        })
        .collect();
    pinned.sort_unstable();
    for (_, _, block) in pinned.into_iter().take(waited) {
        fate[block] = Fate::WaitedOut;
    }
    (fate, back)
}

/// Whether textures still in use are moved out of the texture blocks the sweep waits out
/// (`VICTORY_POOL_MOVE=0` to disable; on by default), and how many MiB a second (`VICTORY_POOL_MOVE_MB`, 128).
/// After crbns/victory-tapin's `drain_moves` (r30-r35), reimplemented on this tree's sweep.
fn pool_move_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_MOVE").is_none_or(|v| v != "0"))
}

fn pool_move_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_POOL_MOVE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .clamp(8, 4096)
    }) << 20
}

/// Since the start: textures moved out of waited-out blocks ([`move_out`]), their bytes, passes.
#[cfg(windows)]
pub(crate) static MOVED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Once a second, lets go of the host copies of textures the title fills whose piece lies in one of the
/// `waited` blocks (draining, so no new piece goes there), up to `budget` bytes, as [`want_level`] replaces a
/// copy: the next use makes it anew in another block from title memory, and the slots that show the old one go on
/// showing it until the new one is filled (`grown`). Their slots are made due ([`crate::descriptor::host::moved`]) so
/// the texture pass does that soon. Only mapped textures placed in title memory, with no twin, the card never wrote into.
#[cfg(windows)]
fn move_out(
    waited: &[usize],
    budget: u64,
    members: &[usize],
    written: &std::collections::HashSet<usize>,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const CHUNK: usize = 128;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < NEXT.load(Relaxed) {
        return false;
    }
    NEXT.store(now + 1000, Relaxed);
    // Phase 1 (under `textures_read()`, zero syscalls): find filled placed textures in `waited` blocks.
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for chunk in members.chunks(CHUNK) {
        let all = textures_read();
        for &at in chunk {
            if !all.contains(&at) {
                continue;
            }
            // SAFETY: `all` (`textures_read()`) is held and contains `at`.
            let r = unsafe { &*(at as *const Resource) };
            if !fills(&r.desc) || !r.host.placed.load(Relaxed) || written.contains(&at) {
                continue;
            }
            let Ok(made) = r.host.made.try_lock() else {
                continue;
            };
            let inside = made.as_ref().is_some_and(|(host, twin)| {
                twin.is_none() && host.piece.is_some_and(|p| waited.contains(&p.block()))
            });
            if inside {
                candidates.push((at, r.data() as usize));
            }
        }
    }
    // Phase 2 (outside `textures_read()`): filter to those whose backing is still mapped.
    let mapped: Vec<(usize, usize)> = candidates
        .into_iter()
        .filter(|&(_, addr)| crate::texture::gpu_mapped(addr as *const u8, 1))
        .collect();
    let (mut bytes, mut n) = (0u64, 0u64);
    let mut starts = Vec::new();
    for chunk in mapped.chunks(CHUNK) {
        if bytes >= budget {
            break;
        }
        {
            let all = textures_read();
            for &(at, addr) in chunk {
                if bytes >= budget {
                    break;
                }
                if !all.contains(&at) {
                    continue;
                }
                // SAFETY: `all` (`textures_read()`) is held and contains `at`.
                let r = unsafe { &*(at as *const Resource) };
                if !fills(&r.desc)
                    || !r.host.placed.load(Relaxed)
                    || r.data() as usize != addr
                    || written.contains(&at)
                {
                    continue;
                }
                let Ok(mut made) = r.host.made.try_lock() else {
                    continue;
                };
                let inside = made.as_ref().is_some_and(|(host, twin)| {
                    twin.is_none() && host.piece.is_some_and(|p| waited.contains(&p.block()))
                });
                if !inside {
                    continue;
                }
                // Under the lock, as in `want_level`. Do not call `pool::leaving`
                // here: live descriptor slots (`HostHeap::kept`) still hold COM
                // references to `old.0.texture` until their views flip, so marking
                // it leaving prematurely would count pinned blocks as `coming_back`
                // and blind `vram_plan_at`.
                crate::texture::unstage(at as This);
                r.host.grown.store(true, Relaxed);
                if let Some(old) = made.take() {
                    bytes += old.0.bytes;
                    if old.0.filled {
                        sweep_members().remove(&at);
                    }
                    REPLACED
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((crate::host::moment(), old));
                }
                n += 1;
                starts.push(r.data() as u64);
            }
        }
    }
    if n == 0 {
        return false;
    }
    MOVED[0].fetch_add(n, Relaxed);
    MOVED[1].fetch_add(bytes, Relaxed);
    let passes = MOVED[2].fetch_add(1, Relaxed) + 1;
    crate::descriptor::host::moved(starts);
    if passes == 1 || passes.is_multiple_of(10) {
        tracing::info!(
            frame = crate::frame::current(),
            moved = n,
            mb = bytes >> 20,
            blocks = waited.len(),
            total = MOVED[0].load(Relaxed),
            total_mb = MOVED[1].load(Relaxed) >> 20,
            given_back = crate::pool::drains()[3],
            "texture pool: textures in use moved out of blocks being emptied (VICTORY_POOL_MOVE)"
        );
    }
    true
}

/// Guest backing byte extent for `desc` starting at mip `first` (matching
/// [`placed_bytes_from`] directly on [`ResourceDesc`]).
#[cfg(windows)]
fn desc_bytes_from(desc: &ResourceDesc, first: u32) -> Option<u64> {
    let whole = footprint(desc)?.size;
    if first == 0 {
        return Some(whole);
    }
    let Some(t) = texture_layout(desc).filter(|t| t.empty.is_none() && t.planes.len() == 1) else {
        return Some(whole);
    };
    let layout = &t.planes[0].layout;
    Some(layout.bytes_from(read_from(layout, first)).min(whole))
}

/// Whether a placed texture at `addr` with `desc` and host copy `base` has
/// zero mapped bytes left in guest RAM (`Backing::Gone`). Fast-paths mapped
/// textures in O(log V) via `um::resident` / `inplace::shown_bytes` before
/// computing layout extents or querying the kernel.
#[cfg(windows)]
fn backing_gone_raw(addr: usize, desc: &ResourceDesc, base: u32) -> bool {
    if addr == 0 {
        return false;
    }
    if crate::um::resident(addr, 1)
        || crate::inplace::shown_bytes(addr, 1).is_some_and(|n| n > 0)
    {
        return false;
    }
    let bytes = desc_bytes_from(desc, base).unwrap_or(0);
    bytes > 0 && crate::texture::mapped_bytes(addr as *const u8, bytes as usize) == 0
}

/// Proactive unmapped-backing evictions below the pressure line (count, bytes).
#[cfg(windows)]
static GONE_EVICTED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

#[cfg(windows)]
const GONE_IDLE_MS: u64 = 15_000;

/// Fast in-lock check for [`take_gone_verified`]: returns `(addr, base, desc)`
/// if `at` is an idle placed filled texture eligible for an out-of-lock
/// [`backing_gone_raw`] probe.
#[cfg(windows)]
fn gone_candidate(
    at: usize,
    written: &std::collections::HashSet<usize>,
) -> Option<(usize, u32, ResourceDesc)> {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: caller holds `textures_read()`.
    let r = unsafe { &*(at as *const Resource) };
    let used = r.host.used.load(Relaxed);
    if used == 0
        || !fills(&r.desc)
        || !r.host.placed.load(Relaxed)
        || !crate::host::long_ago(used, GONE_IDLE_MS, IDLE_FRAMES)
        || written.contains(&at)
    {
        return None;
    }
    let addr = r.data() as usize;
    if addr == 0 {
        return None;
    }
    let made = r.host.made.try_lock().ok()?;
    if !sole_idle(r, &made, GONE_IDLE_MS) {
        return None;
    }
    let (h, _) = made.as_ref()?;
    Some((addr, h.base, r.desc))
}

/// Evicts a placed filled texture previously verified as [`backing_gone_raw`]
/// outside `textures()`, re-checking `sole_idle` and `(addr, base)` under the
/// resource lock.
#[cfg(windows)]
fn take_gone_verified(
    at: usize,
    addr: usize,
    base: u32,
    age: u64,
    written: &std::collections::HashSet<usize>,
) -> Option<std::sync::Arc<HostTexture>> {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: caller holds `textures_read()`.
    let r = unsafe { &*(at as *const Resource) };
    let used = r.host.used.load(Relaxed);
    if used == 0
        || !fills(&r.desc)
        || !r.host.placed.load(Relaxed)
        || r.data() as usize != addr
        || !crate::host::long_ago(used, GONE_IDLE_MS, IDLE_FRAMES)
        || written.contains(&at)
    {
        return None;
    }
    // Cheap re-check in case guest memory was remapped between passes.
    if crate::um::resident(addr, 1)
        || crate::inplace::shown_bytes(addr, 1).is_some_and(|n| n > 0)
    {
        return None;
    }
    let (host, _) = {
        let Ok(mut made) = r.host.made.try_lock() else {
            return None;
        };
        if !sole_idle(r, &made, GONE_IDLE_MS) {
            return None;
        }
        let (h, _) = made.as_ref()?;
        if h.base != base {
            return None;
        }
        let cost = h.bytes;
        crate::texture::unstage(at as This);
        r.host.wanted.store(u32::MAX, Relaxed);
        let before = KINDS[3].load(Relaxed);
        r.host.evicted_at.store(before.saturating_add(1), Relaxed);
        if r.host.protect_to.swap(0, Relaxed) > age {
            REFAULT[2].fetch_add(1, Relaxed);
            REFAULT[3].fetch_add(cost, Relaxed);
        }
        r.host.used.store(0, Relaxed);
        sweep_members().remove(&at);
        r.host.gone.store(true, Relaxed);
        made.take()?
    };
    KINDS[2].fetch_add(1, Relaxed);
    KINDS[3].fetch_add(host.bytes, Relaxed);
    GONE_EVICTED[0].fetch_add(1, Relaxed);
    GONE_EVICTED[1].fetch_add(host.bytes, Relaxed);
    Some(host)
}

/// True when the coarse mip tail `[addr, addr + rest)` is fully mapped while
/// the sharper top mips within `[addr, addr + bytes)` are no longer fully
/// mapped. Uses `inplace::shown_bytes` (zero syscalls) for streamed physical
/// views before falling back to `gpu_mapped`.
#[cfg(windows)]
fn top_mips_unmapped(addr: usize, rest: u64, bytes: u64) -> bool {
    if addr == 0 || bytes <= rest {
        return false;
    }
    if let Some(coarse) = crate::inplace::shown_bytes(addr, rest as usize) {
        if coarse < rest {
            return false;
        }
        return crate::inplace::shown_bytes(addr, bytes as usize).is_some_and(|all| all < bytes);
    }
    let ptr = addr as *const u8;
    crate::texture::gpu_mapped(ptr, rest as usize)
        && !crate::texture::gpu_mapped(ptr, bytes as usize)
}

/// Pure geometry/size check for [`title_excess`] given a pre-looked-up `first`
/// viewed mip level (no locks or syscalls). Returns `(base, without, rest, bytes)`.
#[cfg(windows)]
fn title_excess_plan(
    desc: &ResourceDesc,
    host_base: u32,
    host_bytes: u64,
    first: u32,
) -> Option<(u32, u64, u64, u64)> {
    const TEXTURE_2D: u32 = 3;
    if first <= host_base
        || !fills(desc)
        || desc.dimension != TEXTURE_2D
        || desc.depth_or_array_size != 1
        || desc.mip_levels <= 1
        || desc.sample_count > 1
        || host_bytes < (64 << 10)
    {
        return None;
    }
    let t = texture_layout(desc).filter(|t| t.empty.is_none() && t.planes.len() == 1)?;
    let layout = &t.planes[0].layout;
    if !layout.addressable() {
        return None;
    }
    let first_eff = first.max(over_cap(desc));
    let block = u64::from(layout.desc.block.max(1));
    let mut base = read_from(layout, first_eff).min(u32::from(desc.mip_levels) - 1);
    let whole_side = |side: u64| side != 0 && side.is_multiple_of(block);
    while base > 0
        && !(whole_side(desc.width >> base) && whole_side(u64::from(desc.height) >> base))
    {
        base -= 1;
    }
    if base <= host_base {
        return None;
    }
    let align = desc.alignment.max(t.alignment);
    if !align.is_power_of_two() {
        return None;
    }
    let whole = t.size.checked_next_multiple_of(align)?;
    let bytes = if host_base == 0 {
        whole
    } else {
        layout.bytes_from(read_from(layout, host_base)).min(whole)
    };
    let rest = layout.bytes_from(read_from(layout, base)).min(whole);
    if bytes <= rest {
        return None;
    }
    let without = footprint(&desc.from_level(base))?.size;
    let saved = host_bytes.saturating_sub(without);
    (saved >= (64 << 10) && without.saturating_mul(2) <= host_bytes)
        .then_some((base, without, rest, bytes))
}

/// Held textures shrunk after the title unmapped their top mips (count, bytes saved).
#[cfg(windows)]
static SHRUNK: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Rebuilds still-held placed textures without top mip levels the title already
/// unmapped ([`title_excess`]), once two looks >= 1 s apart agree, up to `most`
/// bytes saved per second. Slots continue showing the old copy until the smaller
/// copy uploads.
#[cfg(windows)]
fn shrink_held(
    most: u64,
    members: &[usize],
    written: &std::collections::HashSet<usize>,
) {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering::Relaxed;
    const INTERVAL_MS: u64 = 3_000;
    const SETTLE_MS: u64 = 1_000;
    const CHUNK: usize = 128;
    const TEXTURE_2D: u32 = 3;
    const PROBE_BUDGET_MS: u128 = 3;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static SEEN: std::sync::LazyLock<std::sync::Mutex<HashMap<usize, (u32, u64)>>> =
        std::sync::LazyLock::new(Default::default);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + INTERVAL_MS {
        return;
    }
    LAST.store(now, Relaxed);
    // Snapshot every viewed texture with first_viewed > 0 in a single lock pass
    // over PLACED_SPANS instead of acquiring it per texture under `textures()`.
    let viewed = crate::descriptor::host::first_viewed_positive();
    if viewed.is_empty() {
        SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        return;
    }
    // Phase 1 (under `textures_read()`, zero syscalls): collect viewed textures whose
    // geometry would save >= 64 KiB and >= 50%.
    let mut to_probe: Vec<(usize, usize, u32, u64, u64, u64, u64)> = Vec::new();
    for chunk in members.chunks(CHUNK) {
        let all = textures_read();
        for &at in chunk {
            if !all.contains(&at) {
                continue;
            }
            // SAFETY: `all` (`textures_read()`) is held and contains `at`.
            let r = unsafe { &*(at as *const Resource) };
            if r.host.used.load(Relaxed) == 0
                || !r.host.placed.load(Relaxed)
                || r.desc.dimension != TEXTURE_2D
                || r.desc.depth_or_array_size != 1
                || r.desc.mip_levels <= 1
                || r.desc.sample_count > 1
                || !fills(&r.desc)
            {
                continue;
            }
            let addr = r.data() as u64;
            let Some(&first) = viewed.get(&addr) else {
                continue;
            };
            if written.contains(&at) {
                continue;
            }
            let Ok(made) = r.host.made.try_lock() else {
                continue;
            };
            let Some((host, twin)) = made.as_ref() else {
                continue;
            };
            if twin.is_some() || first <= host.base || host.bytes < (64 << 10) {
                continue;
            }
            if let Some((base, without, rest, bytes)) =
                title_excess_plan(&r.desc, host.base, host.bytes, first)
            {
                to_probe.push((
                    at,
                    addr as usize,
                    base,
                    host.bytes.saturating_sub(without),
                    without,
                    rest,
                    bytes,
                ));
            }
        }
    }
    // Phase 2 (outside `textures_read()`, zero locks held): check biggest
    // savings first within a bounded wall-clock probe budget.
    to_probe.sort_unstable_by(|a, b| b.3.cmp(&a.3));
    let probe_start = crate::clock::Instant::now();
    let mut candidates: Vec<(u64, usize, u32, u64)> = Vec::new();
    for (idx, (at, addr, base, saved, without, rest, bytes)) in to_probe.into_iter().enumerate() {
        if idx > 0 && idx % 16 == 0 && probe_start.elapsed().as_millis() >= PROBE_BUDGET_MS {
            break;
        }
        if top_mips_unmapped(addr, rest, bytes) {
            candidates.push((saved, at, base, without));
        }
    }
    let settled: Vec<(u64, usize, u32)> = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let mut keep = HashMap::with_capacity(candidates.len());
        let mut ready = Vec::new();
        for &(saved, at, base, _) in &candidates {
            match seen.get(&at).copied() {
                Some((prev_base, since)) if prev_base == base => {
                    if now.saturating_sub(since) >= SETTLE_MS {
                        ready.push((saved, at, base));
                    } else {
                        keep.insert(at, (base, since));
                    }
                }
                _ => {
                    keep.insert(at, (base, now));
                }
            }
        }
        *seen = keep;
        ready
    };
    if settled.is_empty() {
        return;
    }
    let mut settled = settled;
    settled.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut saved_total = 0u64;
    let mut shrunk_count = 0u64;
    let mut starts: Vec<u64> = Vec::new();
    for chunk in settled.chunks(CHUNK) {
        if saved_total >= most {
            break;
        }
        {
            let all = textures_read();
            for &(_, at, expected_base) in chunk {
                if saved_total >= most {
                    break;
                }
                if !all.contains(&at) || alias_of(at as This).is_some() {
                    continue;
                }
                // SAFETY: `all` (`textures()`) is held and contains `at`.
                let r = unsafe { &*(at as *const Resource) };
                let Ok(mut made) = r.host.made.try_lock() else {
                    continue;
                };
                // Phase 2 already proved `top_mips_unmapped` outside `textures()`;
                // re-check plan geometry without invoking `VirtualQuery` under the lock.
                let Some((base, without)) = made.as_ref().and_then(|(h, t)| {
                    if t.is_some() || !r.host.placed.load(Relaxed) {
                        return None;
                    }
                    let first = viewed.get(&(r.data() as u64)).copied()?;
                    let (base, without, _, _) =
                        title_excess_plan(&r.desc, h.base, h.bytes, first)?;
                    (base == expected_base).then_some((base, without))
                }) else {
                    continue;
                };
                let Some(old) = made.take() else {
                    continue;
                };
                let saved = old.0.bytes.saturating_sub(without);
                crate::texture::unstage(at as This);
                r.host.wanted.store(base, Relaxed);
                r.host.grown.store(true, Relaxed);
                if old.0.filled {
                    sweep_members().remove(&at);
                }
                // Do not call `pool::leaving` while descriptor slots still hold
                // COM references to `old.0.texture` (see `move_out` and `let_go_idle`).
                REPLACED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((crate::host::moment(), old));
                drop(made);
                saved_total += saved;
                shrunk_count += 1;
                starts.push(r.data() as u64);
            }
        }
    }
    if !starts.is_empty() {
        crate::descriptor::host::moved(starts);
    }
    if shrunk_count > 0 {
        let total = SHRUNK[0].fetch_add(shrunk_count, Relaxed) + shrunk_count;
        let total_bytes = SHRUNK[1].fetch_add(saved_total, Relaxed) + saved_total;
        tracing::info!(
            shrunk = shrunk_count,
            saved_mb = saved_total >> 20,
            total,
            total_saved_mb = total_bytes >> 20,
            "held textures shrunk after title unmapped top mips"
        );
    }
}

/// Picks up to 2 sparse non-empty blocks (`< 35 %` occupied) to drain gently
/// below the pressure line once fragmented holes across non-empty blocks reach
/// at least 4 blocks (`256 MiB`).
#[cfg(windows)]
fn sparse_blocks_to_drain(blocks: &[Option<crate::pool::Standing>]) -> Vec<usize> {
    let mut holes = 0u64;
    let mut sparse: Vec<(bool, u64, usize)> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let Some(b) = b else { continue };
        let stay = b.staying();
        if stay == 0 {
            continue;
        }
        holes += crate::pool::BLOCK.saturating_sub(stay);
        if !b.stuck && stay < crate::pool::BLOCK * 35 / 100 {
            sparse.push((!b.draining, stay, i));
        }
    }
    if holes < crate::pool::BLOCK * 4 || sparse.is_empty() {
        return Vec::new();
    }
    sparse.sort_unstable();
    sparse.into_iter().take(2).map(|(.., i)| i).collect()
}

#[cfg(windows)]
fn sole_idle(r: &Resource, made: &Option<Made>, idle_ms: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    made.as_ref().is_some_and(|(host, _)| {
        crate::host::long_ago(r.host.used.load(Relaxed), idle_ms, IDLE_FRAMES)
            && std::sync::Arc::strong_count(host) == 1
            && crate::host::references(&host.texture) == 1
    })
}

#[cfg(windows)]
fn take_idle(
    at: usize,
    idle_ms: u64,
    age: u64,
    grace: &mut u64,
    written: &std::collections::HashSet<usize>,
) -> Option<std::sync::Arc<HostTexture>> {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: a texture leaves the table before it is freed, under the
    // lock the caller holds (`Drop for Resource`).
    let r = unsafe { &*(at as *const Resource) };
    // (Without its lock first: most were used lately or have none.)
    let used = r.host.used.load(Relaxed);
    if used == 0
        || !fills(&r.desc)
        || !crate::host::long_ago(used, idle_ms, IDLE_FRAMES)
        || written.contains(&at)
    {
        return None;
    }
    let (host, _) = {
        let Ok(mut made) = r.host.made.try_lock() else {
            return None;
        };
        if !sole_idle(r, &made, idle_ms) {
            return None;
        }
        let cost = made.as_ref()?.0.bytes;
        if *grace != 0 && r.host.protect_to.load(Relaxed) > age && cost > 0 && cost <= *grace {
            *grace -= cost;
            return None;
        }
        // Under the lock: the next use must not find the staging
        // state of the texture let go (it says "uploaded").
        crate::texture::unstage(at as This);
        r.host.wanted.store(u32::MAX, Relaxed);
        // Publish the ghost while still holding made. A concurrent
        // rebuild must not race with the eviction bookkeeping.
        let before = KINDS[3].load(Relaxed);
        r.host.evicted_at.store(before.saturating_add(1), Relaxed);
        if r.host.protect_to.swap(0, Relaxed) > age {
            REFAULT[2].fetch_add(1, Relaxed);
            REFAULT[3].fetch_add(cost, Relaxed);
        }
        // No resident copy remains to visit or sort on the next
        // sweep. hosted() sets this again on reconstruction.
        r.host.used.store(0, Relaxed);
        sweep_members().remove(&at);
        r.host.gone.store(true, Relaxed);
        made.take()?
    };
    KINDS[2].fetch_add(1, Relaxed);
    KINDS[3].fetch_add(host.bytes, Relaxed);
    Some(host)
}

/// Lets go of the host copies of textures the title fills that nothing
/// names any more: placed textures were never released (one host texture
/// per address and description ever viewed: 18,639 of them, 2.5 GB, after
/// nine minutes of run 24), nor those of texture objects before the title
/// released them. A host copy goes when
/// - the title fills the texture ([`fills`]) and the host never copied
///   into it: its contents are in title memory;
/// - only the resource holds it: no list not yet reset names it (a list
///   holds the copies of the textures it uses, `HostList::transition`);
/// - only the host copy holds the host texture: no descriptor slot views
///   it (a slot keeps what it views, `HostHeap::kept`), so no shader can
///   read it through a slot made earlier, by a table or by an index;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next use makes the host copy anew and uploads the title's memory again
/// (its staging state goes with it). The title resource stays: its address is
/// what views and lists name. shortcut: [`host_resource`] hands out the host
/// texture without holding it; a thread that asked for it and has not yet
/// recorded its use (which makes the list or the slot hold it) is protected by
/// that idle time alone. Every caller uses it at once, within the title's call.
/// Called before a submission starts, by the thread that submits.
#[cfg(windows)]
pub(crate) fn let_go_idle() {
    use std::sync::atomic::Ordering::Relaxed;
    let measured = crate::texture::action_memory::room_on().then(crate::clock::Instant::now);
    // Copies replaced by ones with more levels, as any let go.
    {
        let mut replaced = REPLACED.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, keep): (Vec<_>, Vec<_>) = replaced
            .drain(..)
            .partition(|(at, _)| crate::host::long_ago(*at, 1000, IDLE_FRAMES));
        *replaced = keep;
        drop(replaced);
        for (_, made) in gone {
            // Only mark a replaced pooled copy `leaving` once no live descriptor
            // slot or command list holds any reference besides this retired copy.
            if made.0.piece.is_some()
                && std::sync::Arc::strong_count(&made.0) == 1
                && crate::host::references(&made.0.texture) == 1
            {
                crate::pool::leaving(&made.0.texture);
            }
            crate::host::retire(made);
        }
    }
    let memory = crate::host::host().and_then(|h| h.video_memory());
    let (blocks, going) = crate::pool::texture_blocks();
    let open = room(memory);
    let keep = match memory {
        Some([budget, used, ..]) => {
            let coming_back = going
                + LEAVING_ALONE.load(Relaxed)
                + blocks
                    .iter()
                    .flatten()
                    .filter(|b| b.draining && b.staying() == 0)
                    .count() as u64
                    * crate::pool::BLOCK;
            let free = blocks
                .iter()
                .flatten()
                .filter(|b| !b.draining)
                .map(|b| crate::pool::BLOCK.saturating_sub(b.staying()))
                .sum();
            crate::host::vram_plan_at(
                budget,
                used,
                targets_room_kept(),
                coming_back,
                free,
                open,
                effective_keep_line(budget),
            )
        }
        None => {
            let (idle_ms, room) = crate::host::vram_keep(0, 0);
            crate::host::Keep {
                idle_ms,
                back: 0,
                room,
                room_ms: idle_ms,
            }
        }
    };
    let idle_ms = keep.idle_ms;
    // For the trail (`crate::host::trail`): how many went, their bytes,
    // and the first one.
    let (mut went, mut bytes, mut first) = (0u64, 0u64, None);
    let mut emptied = 0u64;
    let mut waiting = 0u64;
    let mut looked = 0;
    let mut sorted = 0;
    let age = KINDS[3].load(Relaxed);
    let began = crate::clock::Instant::now();
    let mut gone = |host: std::sync::Arc<HostTexture>, at: usize, why: usize| {
        if host.piece.is_some() {
            crate::pool::leaving(&host.texture);
        } else if !host.leaving_alone.swap(true, Relaxed) {
            LEAVING_ALONE.fetch_add(host.bytes, Relaxed);
        }
        LET_GO_FOR[why].fetch_add(1, Relaxed);
        LET_GO_FOR[why + 1].fetch_add(host.bytes, Relaxed);
        went += 1;
        bytes += host.bytes;
        first.get_or_insert(at);
        let cost = host.bytes;
        crate::host::retire(host);
        cost
    };
    // Drain newly created textures into `TEXTURES` ONCE per sweep tick so
    // chunk loops use `textures_read()` without acquiring `TEXTURES.write()`
    // every 128 items (issue #948).
    textures_drain();
    let mut shared_snapshot: Option<(Vec<usize>, std::collections::HashSet<usize>)> = None;
    let mut skipped_quiet = false;
    const MAX_GONE_PROBES: usize = 256;
    const MAX_GONE_PROBE_MS: u128 = 3;
    if keep.room == u64::MAX {
        // Below the pressure line: evict aged copies AND proactively reap
        // placed textures whose guest backing is already completely unmapped
        // (15 s idle, `mapped_bytes == 0`). Walk `sweep_members()` in short
        // locked chunks so every live filled texture is visited promptly.
        const PART: usize = 8192;
        const CHUNK: usize = 128;
        static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let part = if idle_ms < 60_000 { usize::MAX } else { PART };
        let mut cursor = if part == PART { FROM.load(Relaxed) } else { 0 };
        let (members, written) = shared_snapshot.get_or_insert_with(|| {
            (
                sweep_members().iter().copied().collect(),
                crate::texture::host_written_snapshot(),
            )
        });
        let start_idx = if cursor == 0 {
            0
        } else {
            members.partition_point(|&a| a < cursor)
        };
        let mut visited = 0usize;
        let mut idx = if start_idx >= members.len() { 0 } else { start_idx };
        let total_members = members.len();
        let mut check_gone: Vec<(usize, usize, u32, ResourceDesc)> = Vec::new();
        while visited < part && visited < total_members {
            let take = CHUNK.min(part - visited).min(total_members - visited);
            let mut evicted: Vec<(std::sync::Arc<HostTexture>, usize)> = Vec::new();
            {
                let all = textures_read();
                for _ in 0..take {
                    let at = members[idx];
                    idx += 1;
                    if idx >= total_members {
                        idx = 0;
                    }
                    visited += 1;
                    looked += 1;
                    cursor = at.saturating_add(1);
                    if !all.contains(&at) {
                        continue;
                    }
                    if let Some(host) = take_idle(at, idle_ms, age, &mut 0, written) {
                        evicted.push((host, at));
                    } else if let Some((addr, base, desc)) = gone_candidate(at, written) {
                        check_gone.push((at, addr, base, desc));
                    }
                }
            }
            for (host, at) in evicted {
                gone(host, at, 2);
            }
        }
        // Probe guest mappings completely outside `textures_read()` within a
        // bounded budget so `picked_textures` never waits behind VirtualQuery.
        let probe_start = crate::clock::Instant::now();
        let mut confirmed_gone: Vec<(usize, usize, u32)> = Vec::new();
        for (p_idx, (at, addr, base, desc)) in check_gone.into_iter().take(MAX_GONE_PROBES).enumerate() {
            if p_idx > 0 && p_idx % 16 == 0 && probe_start.elapsed().as_millis() >= MAX_GONE_PROBE_MS {
                break;
            }
            if backing_gone_raw(addr, &desc, base) {
                confirmed_gone.push((at, addr, base));
            }
        }
        for chunk in confirmed_gone.chunks(128) {
            let mut evicted: Vec<(std::sync::Arc<HostTexture>, usize)> = Vec::new();
            {
                let all = textures_read();
                for &(at, addr, base) in chunk {
                    if all.contains(&at)
                        && let Some(host) = take_gone_verified(at, addr, base, age, written)
                    {
                        evicted.push((host, at));
                    }
                }
            }
            for (host, at) in evicted {
                gone(host, at, 2);
            }
        }
        if part == PART {
            FROM.store(if idx == 0 { 0 } else { cursor }, Relaxed);
        }
        if went > 0 {
            static LAST_GONE_LOG: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let now = crate::host::now_ms();
            if GONE_EVICTED[0].load(Relaxed) > 0 && now >= LAST_GONE_LOG.load(Relaxed) + 10_000 {
                LAST_GONE_LOG.store(now, Relaxed);
                tracing::info!(
                    gone_total = GONE_EVICTED[0].load(Relaxed),
                    gone_mb = GONE_EVICTED[1].load(Relaxed) >> 20,
                    "unmapped placed textures reclaimed below pressure line"
                );
            }
        }
        // Gently compact <= 2 very sparse blocks (< 35% full) when non-empty
        // holes exceed 256 MiB and VRAM usage is genuinely approaching the
        // room line (within 4% of `effective_room_percent`: 82% under HWRT or
        // 86% without HWRT on >=16 GiB cards, matching `pool::spares()`).
        let vram_tight = memory.is_none_or(|[budget, used, ..]| {
            let line = effective_room_percent(budget).saturating_sub(4);
            budget == 0 || used.saturating_mul(100) >= budget.saturating_mul(line)
        });
        let draining = if vram_tight && pool_move_on() {
            sparse_blocks_to_drain(&blocks)
        } else {
            Vec::new()
        };
        crate::pool::drain(&draining);
        if !draining.is_empty() {
            let _ = move_out(&draining, 64 << 20, members, written);
        }
    } else if !quiet(true) {
        // Snapshot the sweep membership set without holding `textures()`, then
        // inspect in short locked chunks (zero syscalls under `textures_read()`)
        // with a rotating cursor cap (`MAX_PRESSURE_SCAN`) and bounded
        // `backing_gone_raw()` probe budget so large tables (issue #948:
        // 350k-410k textures) never trigger 60-580 ms sweeps.
        const SCAN_CHUNK: usize = 128;
        const EVICT_CHUNK: usize = 128;
        const MAX_PRESSURE_SCAN: usize = 32_768;
        static PRESSURE_FROM: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let (members, written) = shared_snapshot.get_or_insert_with(|| {
            (
                sweep_members().iter().copied().collect(),
                crate::texture::host_written_snapshot(),
            )
        });
        let total_members = members.len();
        let scanned_all = total_members <= MAX_PRESSURE_SCAN;
        let scan_limit = total_members.min(MAX_PRESSURE_SCAN);
        let mut cursor = if scanned_all {
            0
        } else {
            PRESSURE_FROM.load(Relaxed)
        };
        let start_idx = if cursor == 0 {
            0
        } else {
            members.partition_point(|&a| a < cursor)
        };
        let mut idx = if start_idx >= total_members { 0 } else { start_idx };
        let mut visited = 0usize;
        let mut candidates: Vec<(usize, usize, u32, ResourceDesc, bool, u64, u64, Option<crate::pool::Piece>)> =
            Vec::new();
        while visited < scan_limit {
            let take = SCAN_CHUNK.min(scan_limit - visited);
            let all = textures_read();
            for _ in 0..take {
                let at = members[idx];
                idx += 1;
                if idx >= total_members {
                    idx = 0;
                }
                visited += 1;
                cursor = at.saturating_add(1);
                if !all.contains(&at) {
                    continue;
                }
                // SAFETY: `all` (`textures_read()`) is held and contains `at`, so
                // the `Resource` cannot be freed while inspected.
                let r = unsafe { &*(at as *const Resource) };
                let used = r.host.used.load(Relaxed);
                if used == 0
                    || !fills(&r.desc)
                    || !crate::host::long_ago(used, idle_ms, IDLE_FRAMES)
                    || written.contains(&at)
                {
                    continue;
                }
                let Ok(made) = r.host.made.try_lock() else {
                    continue;
                };
                if !sole_idle(r, &made, idle_ms) {
                    continue;
                }
                let Some((host, _)) = made.as_ref() else {
                    continue;
                };
                let second = r.host.protect_to.load(Relaxed) > age;
                let probe_addr = if r.host.placed.load(Relaxed) {
                    r.data() as usize
                } else {
                    0
                };
                candidates.push((
                    at,
                    probe_addr,
                    host.base,
                    r.desc,
                    second,
                    used,
                    host.bytes,
                    host.piece,
                ));
            }
        }
        if !scanned_all {
            PRESSURE_FROM.store(if idx == 0 { 0 } else { cursor }, Relaxed);
        }
        // Sort coldest/unprotected first so our bounded VirtualQuery probe
        // budget checks the best unmapped eviction candidates first.
        candidates.sort_unstable_by_key(|c| (c.4, c.5 & 0xffff_ffff));
        let probe_start = crate::clock::Instant::now();
        let mut probed = 0usize;
        let mut probe_budget_open = true;
        let mut idle: Vec<Idle> = candidates
            .into_iter()
            .map(|(at, addr, base, desc, second, used, bytes, piece)| {
                let dead = if addr != 0 && probe_budget_open && probed < MAX_GONE_PROBES {
                    if probed > 0 && probed % 16 == 0 && probe_start.elapsed().as_millis() >= MAX_GONE_PROBE_MS {
                        probe_budget_open = false;
                        false
                    } else {
                        probed += 1;
                        backing_gone_raw(addr, &desc, base)
                    }
                } else {
                    false
                };
                Idle {
                    order: (u64::from(!dead) << 33)
                        | (u64::from(second) << 32)
                        | (used & 0xffff_ffff),
                    at,
                    bytes,
                    piece,
                }
            })
            .collect();
        idle.sort_unstable_by_key(|i| i.order);
        looked = visited;
        sorted = idle.len();
        waiting = idle.iter().map(|i| i.bytes).sum();
        LET_GO_FOR[4].store(waiting, Relaxed);
        let mut idle_in = vec![0u64; blocks.len()];
        for piece in idle.iter().filter_map(|i| i.piece) {
            if let Some(sum) = idle_in.get_mut(piece.block()) {
                *sum += piece.bytes();
            }
        }
        let (fate, mut back) = block_fates(&blocks, &idle_in, keep.back);
        emptied = fate.iter().filter(|&&f| f == Fate::Emptied).count() as u64;
        let draining: Vec<usize> = (0..blocks.len())
            .filter(|&block| fate[block] != Fate::Kept)
            .collect();
        crate::pool::drain(&draining);
        let fate_of = |i: &Idle| {
            i.piece
                .and_then(|p| fate.get(p.block()).copied())
                .unwrap_or(Fate::Kept)
        };
        // Evict idle textures from `Fate::Emptied` blocks always, and from
        // `Fate::WaitedOut` blocks only when admission is closed (`!open`),
        // avoiding premature eviction/re-upload churn on 8 GiB VRAM systems.
        let to_empty: Vec<usize> = idle
            .iter()
            .filter(|i| {
                let f = fate_of(i);
                f == Fate::Emptied || (!open && f == Fate::WaitedOut)
            })
            .map(|i| i.at)
            .collect();
        for chunk in to_empty.chunks(EVICT_CHUNK) {
            let mut evicted: Vec<(std::sync::Arc<HostTexture>, usize)> = Vec::new();
            {
                let all = textures_read();
                for &at in chunk {
                    if all.contains(&at)
                        && let Some(host) = take_idle(at, idle_ms, age, &mut 0, written)
                    {
                        evicted.push((host, at));
                    }
                }
            }
            for (host, at) in evicted {
                gone(host, at, 0);
            }
        }
        let unpooled: Vec<usize> = idle
            .iter()
            .filter(|i| i.piece.is_none())
            .map(|i| i.at)
            .collect();
        for chunk in unpooled.chunks(EVICT_CHUNK) {
            if back >= keep.back {
                break;
            }
            let mut evicted: Vec<(std::sync::Arc<HostTexture>, usize)> = Vec::new();
            {
                let all = textures_read();
                for &at in chunk {
                    if back >= keep.back {
                        break;
                    }
                    if all.contains(&at)
                        && let Some(host) = take_idle(at, idle_ms, age, &mut 0, written)
                    {
                        back += host.bytes;
                        evicted.push((host, at));
                    }
                }
            }
            for (host, at) in evicted {
                gone(host, at, 0);
            }
        }
        // Reserve-driven trimming may start while admissions are still open.
        // Give quickly reused contents one further turn only with real and
        // policy headroom. At a closed admission line all unpinned entries
        // remain candidates in cold -> refault order. Never pin a new byte.
        let mut grace = if open && memory.is_some_and(|[budget, used, ..]| used < budget / 100 * 90)
        {
            KINDS[1].load(Relaxed) / 4
        } else {
            0
        };
        let mut room = 0u64;
        // `idle` is sorted dead-first (`order >> 33 == 0`), so always evict
        // confirmed-unmapped (`dead`) textures even when `keep.room == 0`.
        let kept: Vec<(usize, bool)> = idle
            .iter()
            .filter(|i| fate_of(i) == Fate::Kept)
            .map(|i| (i.at, i.order >> 33 == 0))
            .collect();
        for chunk in kept.chunks(EVICT_CHUNK) {
            if room >= keep.room && chunk.first().is_none_or(|&(_, dead)| !dead) {
                break;
            }
            let mut evicted: Vec<(std::sync::Arc<HostTexture>, usize)> = Vec::new();
            {
                let all = textures_read();
                for &(at, dead) in chunk {
                    if !dead && room >= keep.room {
                        break;
                    }
                    // For room, only what was idle as long as the textures' own
                    // share of the card asks (`host::vram_plan`): the list is in
                    // the order of the last use, the longest idle first.
                    let wait_ms = if dead { idle_ms } else { keep.room_ms };
                    if all.contains(&at)
                        && let Some(host) = take_idle(at, wait_ms, age, &mut grace, written)
                    {
                        if !dead {
                            room += host.bytes;
                        }
                        evicted.push((host, at));
                    }
                }
            }
            for (host, at) in evicted {
                gone(host, at, 2);
            }
        }
        // `VICTORY_POOL_MOVE`: the blocks waited out still hold textures in use, so they never empty while
        // the world streams (issue #21: "8 emptying", none returned). Move those textures out.
        let mut moved_any = false;
        if pool_move_on() {
            let waited: Vec<usize> = (0..blocks.len()).filter(|&b| fate[b] == Fate::WaitedOut).collect();
            if !waited.is_empty() {
                moved_any = move_out(&waited, pool_move_bytes(), members, written);
            }
        }
        QUIET.store(
            if scanned_all && went == 0 && emptied == 0 && !moved_any {
                2
            } else {
                0
            },
            Relaxed,
        );
    } else {
        skipped_quiet = true;
    }
    let shrink_needed = !skipped_quiet
        && (keep.room != u64::MAX
            || memory.is_none_or(|[budget, used, ..]| {
                let pct = if budget >= HIGH_VRAM_BUDGET {
                    effective_room_percent(budget).saturating_sub(2)
                } else {
                    78
                };
                budget == 0 || used.saturating_mul(100) >= budget.saturating_mul(pct)
            }));
    if shrink_needed {
        let (members, written) = shared_snapshot.get_or_insert_with(|| {
            (
                sweep_members().iter().copied().collect(),
                crate::texture::host_written_snapshot(),
            )
        });
        shrink_held(64 << 20, members, written);
    }
    reap_dead_targets();
    if let Some(start) = measured {
        let whole_us = start.elapsed().as_micros() as u64;
        let [budget, used, ..] = memory.unwrap_or_default();
        let reuse = REFAULT.each_ref().map(|n| n.load(Relaxed));
        tracing::info!(
            frame = crate::frame::current(),
            ?reuse,
            us = whole_us,
            walked = looked,
            sorted,
            went,
            bytes,
            idle_ms,
            room_ms = keep.room_ms,
            back = keep.back,
            room = keep.room,
            emptied,
            waiting,
            used,
            budget,
            free_heap = crate::pool::texture_room(),
            targets = targets_room_kept(),
            "texture sweep end"
        );
    }
    SWEPT_US[0].fetch_add(1, Relaxed);
    SWEPT_US[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    SWEPT_US[2].fetch_max(began.elapsed().as_micros() as u64, Relaxed);
    if went > 0 {
        crate::host::trail(|| {
            format!(
                "sweep: {went} host copies of textures the title fills let go ({} KiB), each held by its title texture alone (no list, no slot); the first: title texture {:#x}",
                bytes >> 10,
                first.unwrap_or(0)
            )
        });
    }
}

/// Dead unmapped placed targets/depth/twins reaped since start (count, bytes).
#[cfg(windows)]
static REAPED_TARGETS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Reaps placed host-written textures (render targets, depth buffers, UAVs and
/// their colour twins) whose guest virtual memory has already been unmapped by
/// the title, that have been idle for >= 10 s and >= 60 frames, and that no
/// command list or descriptor slot still references.
#[cfg(windows)]
fn reap_dead_targets() {
    use std::sync::atomic::Ordering::Relaxed;
    const INTERVAL_MS: u64 = 5_000;
    const IDLE_MS: u64 = 10_000;
    const IDLE_FRAMES: u64 = 60;
    const CHUNK: usize = 64;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + INTERVAL_MS {
        return;
    }
    LAST.store(now, Relaxed);
    let target_addrs: Vec<usize> = target_members().iter().copied().collect();
    if target_addrs.is_empty() {
        return;
    }
    // Phase 1 (under shared `textures()`, zero syscalls): gather idle placed targets.
    let mut to_probe: Vec<(usize, usize)> = Vec::new();
    for chunk in target_addrs.chunks(CHUNK) {
        let all = textures();
        for &at in chunk {
            if !all.contains(&at) {
                continue;
            }
            // SAFETY: `all` (`textures()`) is held and contains `at`.
            let r = unsafe { &*(at as *const Resource) };
            if fills(&r.desc) || !r.host.placed.load(Relaxed) {
                continue;
            }
            let used = r.host.used.load(Relaxed);
            if used == 0 || !crate::host::long_ago(used, IDLE_MS, IDLE_FRAMES) {
                continue;
            }
            to_probe.push((at, r.data() as usize));
        }
    }
    // Phase 2 (zero locks held): filter to targets whose guest memory is unmapped.
    let unmapped: Vec<(usize, usize)> = to_probe
        .into_iter()
        .filter(|&(_, addr)| !crate::texture::gpu_mapped(addr as *const u8, 1))
        .collect();
    // Phase 3 (short locked chunks, try_lock on `made`): verify and reap.
    let (mut count, mut bytes) = (0u64, 0u64);
    for chunk in unmapped.chunks(CHUNK) {
        let mut retired: Vec<Made> = Vec::new();
        {
            let all = textures();
            for &(at, addr) in chunk {
                if !all.contains(&at) {
                    continue;
                }
                // SAFETY: `all` (`textures()`) is held and contains `at`.
                let r = unsafe { &*(at as *const Resource) };
                if fills(&r.desc) || !r.host.placed.load(Relaxed) || r.data() as usize != addr {
                    continue;
                }
                let Ok(mut made) = r.host.made.try_lock() else {
                    continue;
                };
                let Some((host, twin)) = made.as_ref() else {
                    continue;
                };
                if !crate::host::long_ago(r.host.used.load(Relaxed), IDLE_MS, IDLE_FRAMES)
                    || std::sync::Arc::strong_count(host) != 1
                    || crate::host::references(&host.texture) != 1
                {
                    continue;
                }
                if let Some(t) = twin {
                    let twin_sole = std::sync::Arc::strong_count(t) == 1
                        && std::sync::Arc::strong_count(&t.colour) == 1
                        && crate::host::references(&t.colour.texture) == 1
                        && t.plane.as_ref().is_none_or(|p| {
                            std::sync::Arc::strong_count(p) == 1
                                && crate::host::references(&p.texture) == 1
                        })
                        && t.through
                            .as_ref()
                            .is_none_or(|b| crate::host::references(b) == 1);
                    if !twin_sole {
                        continue;
                    }
                }
                if crate::texture::gpu_mapped(addr as *const u8, 1) {
                    continue;
                }
                let Some(gone) = made.take() else {
                    continue;
                };
                let b = gone.0.bytes
                    + gone.1.as_ref().map_or(0, |t| {
                        t.colour.bytes + t.plane.as_ref().map_or(0, |p| p.bytes)
                    });
                r.host.used.store(0, Relaxed);
                r.host.gone.store(true, Relaxed);
                crate::texture::forget(at);
                count += 1;
                bytes += b;
                retired.push(gone);
            }
        }
        for gone in retired {
            crate::host::retire(gone);
        }
    }
    if count > 0 {
        let total = REAPED_TARGETS[0].fetch_add(count, Relaxed) + count;
        let total_bytes = REAPED_TARGETS[1].fetch_add(bytes, Relaxed) + bytes;
        tracing::info!(
            reaped = count,
            mb = bytes >> 20,
            total,
            total_mb = total_bytes >> 20,
            "dead unmapped placed targets reaped"
        );
    }
}

/// Since the start: looks of [`let_go_idle`], their microseconds, and the
/// longest one's.
#[cfg(windows)]
pub(crate) static SWEPT_US: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// For the memory line: the host copies the sweep never lets go
/// ([`let_go_idle`] takes only copies of textures the title fills that the
/// host never copied into), by what would say they are dead weight. A
/// count and the bytes (twins included) of: the copies the host renders to
/// or writes; of them, those whose title memory is not mapped now (its
/// first page); those nothing has used for 30 seconds and 60 frames and
/// that no list and no slot holds; those that are both; the copies of
/// textures the title fills that the host copied into; and, of the first,
/// the placed ones. Render-target copies grew from 2,319 MB at the world's
/// first frame to 3,075 MB 150 s later in run 197 and never shrank, while
/// 26,517 copies of filled textures were let go to stay under the card's
/// line.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn targets_census() -> [u64; 12] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut c = [0u64; 12];
    let all = textures();
    for &at in all.iter() {
        // SAFETY: as in `let_go_idle`.
        let r = unsafe { &*(at as *const Resource) };
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let Some((host, twin)) = made.as_ref() else {
            continue;
        };
        let copied_into = host.filled && crate::texture::host_wrote(at);
        if host.filled && !copied_into {
            continue;
        }
        let bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
        let mut add = |i: usize| {
            c[i] += 1;
            c[i + 1] += bytes;
        };
        if copied_into {
            add(8);
            continue;
        }
        add(0);
        let placed = r.host.placed.load(Relaxed);
        // Its first page: what is there of a texture starts there.
        let unmapped = placed && !crate::texture::gpu_mapped(r.data().cast_const(), 1);
        let idle = crate::host::long_ago(r.host.used.load(Relaxed), 30_000, 60)
            && std::sync::Arc::strong_count(host) == 1
            && crate::host::references(&host.texture) == 1;
        if unmapped {
            add(2);
        }
        if idle {
            add(4);
        }
        if unmapped && idle {
            add(6);
        }
        if placed {
            add(10);
        }
    }
    c
}

/// For the memory line: title textures with a host copy the host renders
/// to or writes and those copies' bytes (twins included); title textures
/// without a host copy and the bytes of title memory they are; host copies
/// of textures the title fills and their bytes; of all title textures,
/// the placed ones with a host copy; the bytes of the twins alone (the
/// layer's own: the console has no second texture for a depth texture
/// shaders write); and, of the host copies of placed textures the title
/// fills, the bytes of those whose title memory is not mapped any more and
/// of those a descriptor slot still shows (the card holds a texture the
/// title has given up for as long as a slot shows it). The last two are
/// estimates from every 16th such texture: asking Windows about the memory
/// of all 16,000 takes too long.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn census() -> [u64; 10] {
    const EVERY: u64 = 16;
    let mut count = [0u64; 10];
    let mut placed_filled = 0u64;
    let all = textures();
    for &at in all.iter() {
        // SAFETY: as in `let_go_idle`.
        let r = unsafe { &*(at as *const Resource) };
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        match made.as_ref() {
            Some((host, twin)) => {
                let kind = if host.filled { 4 } else { 0 };
                count[kind] += 1;
                count[kind + 1] += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                count[7] += twin.as_ref().map_or(0, |t| t.colour.bytes);
                let placed = r.host.placed.load(std::sync::atomic::Ordering::Relaxed);
                if placed {
                    count[6] += 1;
                }
                if placed && host.filled {
                    placed_filled += 1;
                    // Its first page: a texture's smallest mips lie there,
                    // and are mapped first and unmapped last.
                    if placed_filled.is_multiple_of(EVERY)
                        && !crate::texture::gpu_mapped(r.data().cast_const(), 1)
                    {
                        count[8] += host.bytes * EVERY;
                        if crate::host::references(&host.texture) > 1 {
                            count[9] += host.bytes * EVERY;
                        }
                    }
                }
            }
            None => {
                count[2] += 1;
                count[3] += footprint(&r.desc).map_or(0, |f| f.size);
            }
        }
    }
    count
}

/// Host textures alive (the title's and the twins) and the bytes the host
/// gives them, for the memory line.
#[cfg(windows)]
pub(crate) static HOST_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The bytes the host allocates for `texture`.
#[cfg(windows)]
fn host_bytes(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> u64 {
    let Some(host) = crate::host::host() else {
        return 0;
    };
    // SAFETY: plain queries on a live resource and device.
    unsafe {
        let desc = texture.GetDesc();
        crate::pool::allocation_info(&host.device, desc).SizeInBytes
    }
}

#[cfg(windows)]
impl HostTexture {
    pub(crate) fn flags(&self) -> u32 {
        self.flags
    }

    pub(crate) fn is_title_filled(&self) -> bool {
        self.filled
    }

    /// Sharpest title mip confirmed landed on the GPU in this host copy, or
    /// `None` if no upload has completed on the GPU yet.
    pub(crate) fn landed_first_mip(&self) -> Option<u32> {
        self.uploaded.landed_at(crate::host::submissions().1)
    }

    /// Records that an async copy-queue upload covering title mips from
    /// `valid_first` onward has completed on the GPU. Returns `true` when this
    /// sharpens a copy that already had coarser mips uploaded.
    pub(crate) fn note_ahead_upload(&self, valid_first: u32) -> bool {
        self.uploaded.note_ahead(valid_first)
    }

    /// Records that a direct-queue upload covering title mips from
    /// `valid_first` onward was submitted as `submission`. Returns `true` when
    /// this sharpens a copy that already had coarser mips uploaded or pending.
    pub(crate) fn note_direct_upload(&self, valid_first: u32, submission: u64) -> bool {
        self.uploaded
            .note_direct_at(valid_first, submission, crate::host::submissions().1)
    }

    fn new(
        texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        state: u32,
    ) -> HostTexture {
        use std::sync::atomic::Ordering::Relaxed;
        let bytes = host_bytes(&texture);
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        let flags = desc.Flags.0 as u32;
        let piece = crate::pool::piece_of(&texture);
        HOST_TEXTURES[0].fetch_add(1, Relaxed);
        HOST_TEXTURES[1].fetch_add(bytes, Relaxed);
        HostTexture {
            texture,
            state: std::sync::atomic::AtomicU32::new(state),
            bytes,
            filled: false,
            base: 0,
            serial: SERIAL.fetch_add(1, Relaxed) + 1,
            grown: Default::default(),
            holds: Default::default(),
            ahead: crate::texture::ahead::fresh(),
            uploaded: UploadedMips::new(),
            flags,
            gpu_written: crate::texture::GpuWritten::of(&desc),
            castable_r9g9b9e5: false,
            casts: Vec::new(),
            piece,
            leaving_alone: Default::default(),
        }
    }
}

#[cfg(windows)]
impl Drop for HostTexture {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        HOST_TEXTURES[0].fetch_sub(1, Relaxed);
        HOST_TEXTURES[1].fetch_sub(self.bytes, Relaxed);
        if self.leaving_alone.load(Relaxed) {
            LEAVING_ALONE.fetch_sub(self.bytes, Relaxed);
        }
        if self.filled {
            KINDS[0].fetch_sub(1, Relaxed);
            KINDS[1].fetch_sub(self.bytes, Relaxed);
            if crate::texture::ledger::on() {
                crate::texture::ledger::gone(self.serial);
            }
        }
    }
}

/// How many textures placed in title memory have a resource of ours
/// (never released), for the memory line.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn placed_textures() -> u64 {
    PLACED_COUNT.load(std::sync::atomic::Ordering::Relaxed) as u64
}

/// Moves the host texture to `wanted` (a host texture state); the host
/// resource and the state it leaves, if that is a change.
#[cfg(windows)]
pub(crate) fn host_transition(this: This, wanted: u32) -> Option<(*mut c_void, u32)> {
    use windows::core::Interface;
    let (host, _) = hosted(this, true)?;
    let before = host
        .state
        .swap(wanted, std::sync::atomic::Ordering::Relaxed);
    (before != wanted).then(|| (host.texture.as_raw(), before))
}

/// The host GPU's copy of a title resource, if it has one: made now if
/// this is the texture's first use ([`Hosted`]). Asking is a use; what must
/// not count as one asks `host_made`.
#[cfg(windows)]
pub(crate) fn host_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (host, _) = hosted(this, true)?;
    // SAFETY: the resource holds the host copy until the title releases it
    // (lists and slots that name the texture hold it past that), or until
    // `let_go_idle` takes it: only from a texture the title fills, that no
    // list and no slot holds and that nothing asked for in seconds (the
    // asking just made is noted under the same lock).
    Some(unsafe { &*std::ptr::from_ref(&host.texture) })
}

/// Whether `this` is a valid title resource created by this runtime.
#[cfg(windows)]
pub(crate) fn is_resource(this: This) -> bool {
    let mut table = [0; size_of::<usize>()];
    crate::host::read_into(this.cast(), &mut table)
        && usize::from_ne_bytes(table) == RESOURCE_FUNCTIONS.0.as_ptr() as usize
}

/// A title texture's host copy, shared, for a list to hold.
#[cfg(windows)]
pub(crate) fn host_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, true).map(|made| made.0)
}

#[cfg(windows)]
pub(crate) fn in_existing_heap(
    v: crate::descriptor::View,
) -> Option<(std::sync::Arc<HostTexture>, bool)> {
    use crate::descriptor::View;
    let placed;
    let (this, first) = match v {
        View::Placed(false, d, v) if d[0] != BUFFER => {
            let address = u64::from(v[10]) | u64::from(v[11]) << 32;
            placed = texture_at(address, &d)?;
            (placed.this(), first_mip(&v))
        }
        View::Shader(r, _) if r != 0 => (r as This, 0),
        _ => return None,
    };
    let new = std::cell::Cell::new(false);
    hosted_for(this, true, Some((first, &new))).map(|v| (v.0, new.get()))
}

/// Whether the texture named by `v` already has a live host copy (`r.host.made`).
/// Used when `!room` so a slot whose copy was detached by `move_out`,
/// `shrink_held`, or `want_level` does not bypass `in_existing_heap(grow = false)`.
#[cfg(windows)]
pub(crate) fn view_has_host_copy(v: crate::descriptor::View) -> bool {
    use crate::descriptor::View;
    match v {
        View::Placed(false, d, v) if d[0] != BUFFER => {
            let address = u64::from(v[10]) | u64::from(v[11]) << 32;
            let Some(placed) = placed_known(address, &d) else {
                return false;
            };
            made_copy(placed.this()).is_some()
        }
        View::Shader(r, _) if r != 0 => made_copy(r as This).is_some(),
        _ => false,
    }
}

/// A title texture's host copy if it is made; not made here.
#[cfg(windows)]
pub(crate) fn made_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, false).map(|made| made.0)
}

/// A GPU write needs a whole copy before it records any commands. Once the
/// GPU owns any mip, growing from title memory would lose written texels.
/// If a placed view was allocated from the CPU-filled texture pool, marked
/// title-filled, or created with a partial mip chain (`base > 0`) before its
/// aliased source target was registered (view-first order), detach the old
/// copy onto `REPLACED` BEFORE `want_level()`, allocate a full-mip private
/// copy, and queue descriptor slot rebuilding for `make_waiting()`.
#[cfg(windows)]
pub(crate) fn copy_target(this: This) -> Option<std::sync::Arc<HostTexture>> {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    if this.is_null() || resource(this).desc.dimension == BUFFER {
        return None;
    }
    let r = resource(this);
    r.host.copy_destination.store(true, Release);
    let mut detached = false;
    if r.host.placed.load(Relaxed) && alias_of(this).is_some() {
        let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let needs_detach = made.as_ref().is_some_and(|(host, _)| {
            copy_target_needs_detach(true, host.piece.is_some(), host.filled, host.base > 0)
        });
        if needs_detach {
            r.host.wanted.store(0, Relaxed);
            crate::texture::unstage(this);
            if let Some(old) = made.take() {
                if old.0.filled {
                    sweep_members().remove(&(this as usize));
                }
                REPLACED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((crate::host::moment(), old));
                detached = true;
            }
        }
    }
    want_level(this, 0);
    let fresh = host_copy(this);
    if detached {
        crate::descriptor::queue_texture_replaced(this as usize, r.data() as u64, fresh.is_some());
    }
    fresh
}

/// Whether a texture may be treated as CPU-filled (eligible for texture-pool
/// sub-allocation and idle eviction). Placed views that alias a GPU render
/// target or UAV are filled by GPU copies, never CPU uploads.
fn can_pool_or_evict_as_title_filled(fills_desc: bool, is_alias: bool) -> bool {
    fills_desc && !is_alias
}

/// Whether an existing host copy must be detached and replaced with a private,
/// full-mip, non-pooled allocation when a placed alias view becomes a GPU copy
/// target (view-first creation order, including partial-mip `base > 0` views).
fn copy_target_needs_detach(
    is_alias: bool,
    is_pooled: bool,
    is_title_filled: bool,
    has_partial_mips: bool,
) -> bool {
    is_alias && (is_pooled || is_title_filled || has_partial_mips)
}

#[cfg(windows)]
fn host_texture_in(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    reserved: bool,
    grow: bool,
    allow_pool: bool,
    casts: &[u32],
) -> Option<(
    windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    bool,
    Vec<u32>,
    Option<u32>,
)> {
    use windows::Win32::Graphics::Direct3D12::*;
    const PC_FLAGS: u32 = 0xf; // render target, depth, UAV, no shader access
    if desc.dimension == BUFFER {
        return None;
    }
    let host = crate::host::host()?;
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags &= PC_FLAGS;
    // PC refuses depth targets that are also unordered-access (the console
    // allows both; the title's shadow maps ask for it).
    // The host copy loses the unordered access: shaders write a colour
    // twin instead ([`Twin`]).
    const DEPTH: u32 = 2;
    const UNORDERED: u32 = 4;
    if d.flags & DEPTH != 0 {
        if d.flags & UNORDERED != 0 {
            DEPTH_UNORDERED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        d.flags &= !UNORDERED;
    }
    d.format = pc_format(d.format);
    const TARGET: u32 = 1;
    if d.flags & (TARGET | UNORDERED) != 0 {
        d.format = target_format(d.format);
    }
    const DENY_SHADER_RESOURCE: u32 = 8;
    if d.flags & DENY_SHADER_RESOURCE == 0
        && let Some(&(_, typeless)) = DEPTH_FORMATS.iter().find(|&&(f, _)| f == d.format)
    {
        d.format = typeless;
    }
    // The host has no sRGB unordered access: such textures are typeless,
    // their unordered access views plain UNORM.
    if d.flags & UNORDERED != 0 && SRGB.iter().any(|&(srgb, _)| srgb == d.format) {
        d.format = family(d.format);
    }
    // The clear value names the format too: format, then color or depth
    // and stencil (5 words).
    let clear_value = (!clear.is_null()).then(|| {
        // SAFETY: the title passes a whole clear value.
        let mut value = unsafe { clear.cast::<[u32; 5]>().read_unaligned() };
        value[0] = pc_format(value[0]);
        if d.flags & (TARGET | UNORDERED) != 0 {
            value[0] = target_format(value[0]);
        }
        value
    });
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // A texture the title fills, whose every subresource is uploaded before
    // anything reads it: cut from a block (what the piece held before shows
    // in no texel).
    if allow_pool
        && fills(desc)
        && casts.is_empty()
        && d.sample_count <= 1
        && clear_value.is_none()
        && texture_layout(desc).is_some_and(|t| t.empty.is_none() && t.planes[0].layout.addressable())
        // SAFETY: the description has the host layout, as below.
        && let Some(t) = unsafe {
            crate::pool::texture_with_growth(
                &host.device,
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32),
                grow,
            )
        }
    {
        crate::host::name(&t, || {
            format!(
                "texture {}x{} f{} flags {:#x} (in a block)",
                d.width, d.height, d.format, d.flags
            )
        });
        return Some((t, false, Vec::new(), None));
    }
    if !grow {
        return None;
    }
    let mut texture: Option<ID3D12Resource> = None;
    let mut castable_r9g9b9e5 = false;
    let mut applied_casts: Vec<u32> = Vec::new();
    let mut override_state = None;
    let made = if reserved {
        // The card's own layout of 64 KiB tiles, which a reserved texture
        // must have.
        d.layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE.0 as u32;
        // SAFETY: as below; a texture the title fills has no clear value.
        unsafe {
            host.device.CreateReservedResource(
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(crate::host::legal_for(
                    d.flags,
                    crate::host::texture_state(state),
                ) as i32),
                None,
                &mut texture,
            )
        }
    } else {
        // Try CreateCommittedResource3 with RelaxedFormatCasting for R32_UINT /
        // R32_TYPELESS target/UAV textures (so R9G9B9E5_SHAREDEXP placed views
        // can sample them directly with zero copy) and for title-supplied
        // castable formats from CreateCommittedResource3.
        let mut tried_cast = None;
        let wants_r9g9b9e5 = (d.format == 42 || d.format == 39)
            && d.flags & (TARGET | UNORDERED) != 0
            && d.flags & DEPTH == 0
            && d.sample_count <= 1;
        if (wants_r9g9b9e5 || !casts.is_empty())
            && relaxed_format_casting()
            && let Ok(device10) = windows::core::Interface::cast::<ID3D12Device10>(&host.device)
        {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
            let is_typeless = |f: u32| f == 0 || (family(f) == f && family(f + 1) == f);
            let mut formats: Vec<DXGI_FORMAT> = Vec::new();
            let mut push_unique = |f: u32| {
                if !is_typeless(f) && !formats.iter().any(|existing| existing.0 as u32 == f) {
                    formats.push(DXGI_FORMAT(f as i32));
                }
            };
            if wants_r9g9b9e5 {
                if d.format == 39 {
                    for f in [42u32, 41, 43, 67] {
                        push_unique(f);
                    }
                } else {
                    for f in [42u32, 67] {
                        push_unique(f);
                    }
                }
            }
            if !casts.is_empty() {
                push_unique(d.format);
                for &f in casts {
                    let mut pf = pc_format(f);
                    if d.flags & (TARGET | UNORDERED) != 0 {
                        pf = target_format(pf);
                    }
                    push_unique(pf);
                }
            }
            if !formats.is_empty() {
                // SAFETY: ResourceDesc has the exact same layout as D3D12_RESOURCE_DESC.
                let base_desc: D3D12_RESOURCE_DESC = unsafe { std::ptr::read((&raw const d).cast()) };
                let desc1 = D3D12_RESOURCE_DESC1 {
                    Dimension: base_desc.Dimension,
                    Alignment: base_desc.Alignment,
                    Width: base_desc.Width,
                    Height: base_desc.Height,
                    DepthOrArraySize: base_desc.DepthOrArraySize,
                    MipLevels: base_desc.MipLevels,
                    Format: base_desc.Format,
                    SampleDesc: base_desc.SampleDesc,
                    Layout: base_desc.Layout,
                    Flags: base_desc.Flags,
                    SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
                };
                // SAFETY: valid D3D12_RESOURCE_DESC1 and castable format slice;
                // InitialLayout is COMMON (state 0), matching override_state.
                let res = unsafe {
                    device10.CreateCommittedResource3(
                        &heap,
                        crate::host::not_resident(),
                        &desc1,
                        D3D12_BARRIER_LAYOUT_COMMON,
                        clear_value.as_ref().map(|v| std::ptr::from_ref(v).cast()),
                        None,
                        Some(&formats),
                        &mut texture,
                    )
                };
                if res.is_ok() && texture.is_some() {
                    applied_casts = formats.iter().map(|f| f.0 as u32).collect();
                    castable_r9g9b9e5 = wants_r9g9b9e5 && applied_casts.contains(&67);
                    override_state = Some(0);
                    tried_cast = Some(Ok(()));
                } else {
                    texture = None;
                    static WARNED: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    if WARNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                        tracing::warn!(
                            error = ?res.err(),
                            desc = ?d,
                            clear = clear_value.is_some(),
                            "CreateCommittedResource3 castable fallback"
                        );
                    }
                }
            }
        }
        match tried_cast {
            Some(ok) => ok,
            None => {
                // SAFETY: the description has the host layout (checked size, same
                // fields); the out pointer is ours.
                unsafe {
                    host.device.CreateCommittedResource(
                        &heap,
                        crate::host::not_resident(),
                        (&raw const d).cast(),
                        D3D12_RESOURCE_STATES(crate::host::legal_for(
                            d.flags,
                            crate::host::texture_state(state),
                        ) as i32),
                        // The same layout: format, then color or depth and stencil.
                        clear_value.as_ref().map(|v| std::ptr::from_ref(v).cast()),
                        &mut texture,
                    )
                }
            }
        }
    };
    if let Err(e) = &made {
        crate::residency::allocation_error(e);
        tracing::warn!(error = %e, desc = ?d, reserved, "no host texture");
    }
    if !reserved
        && made.is_ok()
        && let Some(t) = &texture
        && let Err(e) = crate::host::resident(t)
    {
        tracing::warn!(error = %e, desc = ?d, "a host texture is not resident");
        texture = None;
    }
    if let Some(t) = &texture {
        // Committed and reserved sampled textures bypass `pool::texture_with_growth`
        // (e.g. >32 MiB streamed textures, castable sampled textures, sparse/reserved
        // resources, or pool fallbacks), so they also need UTCL2 publication deferral
        // while submissions begun before their VA/PTE allocation may still run.
        if reserved || d.flags & (TARGET | DEPTH | UNORDERED | DENY_SHADER_RESOURCE) == 0 {
            crate::pool::made_now(t);
        }
        crate::host::name(t, || {
            format!(
                "texture {}x{} f{} flags {:#x}",
                d.width, d.height, d.format, d.flags
            )
        });
    }
    texture.map(|t| (t, castable_r9g9b9e5, applied_casts, override_state))
}

/// A texture's console memory and description; `None` for buffers.
pub(crate) fn texture_memory(this: This) -> Option<(*const u8, ResourceDesc)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    (r.desc.dimension != BUFFER).then(|| (r.data().cast_const(), r.desc))
}

/// A texture's `(dimension, format, depth_or_array_size, width, height)`; `None`
/// for buffers.
#[cfg(windows)]
pub(crate) fn texture_info(this: This) -> Option<(u32, u32, u16, u64, u32)> {
    let (_, d) = texture_memory(this)?;
    Some((d.dimension, d.format, d.depth_or_array_size, d.width, d.height))
}

/// [`texture_size`] of a texture placed with the description `desc`.
#[cfg(windows)]
pub(crate) fn placed_size(desc: &[u32; 14]) -> Option<(u64, u32)> {
    // SAFETY: 56 bytes in the description's layout (as `placed_bytes`).
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    (d.dimension != BUFFER).then_some((d.width, d.height))
}

/// A buffer's host memory and size; `None` for textures.
pub(crate) fn buffer_bytes(this: This) -> Option<(*mut u8, u64)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    (r.desc.dimension == BUFFER).then(|| (r.data(), r.desc.width))
}

/// Whether `this` is a texture that may be bound as a CB/DB render or depth
/// target (or null/buffer -> conservative `true`). Non-renderable UAV textures
/// only ever go through GL2-coherent shader/transfer clients and never need
/// `tcc_rb_non_coherent` `WB_L2` flushes on `CmdBeginRendering`.
pub(crate) fn texture_may_be_renderable(this: This) -> bool {
    if this.is_null() {
        return true;
    }
    const ALLOW_RENDER_TARGET: u32 = 0x1;
    const ALLOW_DEPTH_STENCIL: u32 = 0x2;
    let d = &resource(this).desc;
    if d.dimension == BUFFER {
        return true;
    }
    if d.flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        return true;
    }
    #[cfg(windows)]
    if is_depth_desc(d) {
        return true;
    }
    false
}

impl Resource {
    fn data(&self) -> *mut u8 {
        match self.backing {
            Backing::Committed(ref memory) => memory.ptr.as_ptr(),
            // SAFETY: placement checked the range lies inside the heap.
            Backing::Placed { heap, offset } => unsafe {
                (*heap.cast::<Heap>())
                    .memory
                    .ptr
                    .as_ptr()
                    .add(offset as usize)
            },
            Backing::Address(at) => at,
            #[cfg(windows)]
            Backing::Viewed(at) => at,
        }
    }
}

fn resource<'a>(this: This) -> &'a Resource {
    // SAFETY: called from resource methods only.
    unsafe { &*this.cast::<Resource>() }
}

// The creation methods' own arguments, passed on.
#[allow(clippy::too_many_arguments)]
fn hand_out_resource(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    hand_out_resource_castable(desc, heap, heap_flags, backing, state, clear, Vec::new(), iid, out)
}

#[allow(clippy::too_many_arguments)]
fn hand_out_resource_castable(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    state: u32,
    clear: *const c_void,
    castable: Vec<u32>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    #[cfg(not(windows))]
    let _ = (state, clear, castable);
    let resource = Box::new(Resource {
        object: Object::new(&RESOURCE_FUNCTIONS),
        desc,
        heap,
        heap_flags,
        backing,
        #[cfg(windows)]
        host: Hosted {
            made: std::sync::Mutex::new(None),
            state,
            // SAFETY: the title passes a whole clear value (the format,
            // then color or depth and stencil: 5 words) or null.
            clear: (!clear.is_null()).then(|| unsafe { clear.cast::<[u32; 5]>().read_unaligned() }),
            castable,
            used: std::sync::atomic::AtomicU64::new(0),
            refused: std::sync::atomic::AtomicBool::new(false),
            evicted_at: Default::default(),
            protect_to: Default::default(),
            gone: std::sync::atomic::AtomicBool::new(false),
            placed: std::sync::atomic::AtomicBool::new(false),
            wanted: std::sync::atomic::AtomicU32::new(u32::MAX),
            grown: std::sync::atomic::AtomicBool::new(false),
            shown: std::sync::atomic::AtomicU32::new(0),
            copy_destination: std::sync::atomic::AtomicBool::new(false),
        },
    });
    // The host copy waits for the texture's first use ([`Hosted`]).
    #[cfg(windows)]
    if desc.dimension != BUFFER {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        {
            TEXTURES_NEW
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(at);
            TEXTURES_NEW_PENDING.store(true, std::sync::atomic::Ordering::Release);
        }
        if !matches!(resource.backing, Backing::Viewed(_)) {
            crate::texback::replaced(resource.data() as usize);
        }
        if !fills(&desc) {
            target_members().insert(at);
            TARGETS_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(resource.data() as u64, at);
        }
    }
    #[cfg(windows)]
    if desc.dimension == BUFFER {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        crate::shadow::register(at, resource.data() as u64, desc.width);
    }
    object::hand_out(RESOURCE, resource, iid, &RESOURCE_IIDS, out)
}

#[cfg(windows)]
impl Drop for Resource {
    fn drop(&mut self) {
        // Out of the table of textures first: the sweep looks at the ones
        // in it, under its lock.
        if self.desc.dimension != BUFFER {
            let address = std::ptr::from_ref::<Resource>(self) as usize;
            crate::texback::released(address);
            crate::texlate::gone(address);
            {
                let mut all = textures_write();
                all.remove(&address);
            }
            if fills(&self.desc) {
                sweep_members().remove(&address);
            } else {
                target_members().remove(&address);
            }
            if !fills(&self.desc) {
                let mut targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
                let at = self.data() as u64;
                if targets.get(&at) == Some(&(std::ptr::from_ref::<Resource>(self) as usize)) {
                    targets.remove(&at);
                }
            }
        }
        let made = self
            .host
            .made
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        #[cfg(feature = "diagnostics")]
        if made
            .as_ref()
            .is_some_and(|(h, _)| std::sync::Arc::strong_count(h) > 1)
        {
            // Before lists held their textures, this freed a texture that
            // lists not yet run still named (a GPU page fault).
            static OUTLIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = OUTLIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    n,
                    desc = ?self.desc,
                    "a title texture was released while a list not yet reset names its host copy"
                );
            }
        }
        // A running submission may still read the host copy (and a depth
        // texture's colour twin).
        if let Some((host, twin)) = made {
            crate::host::retire(host);
            if let Some(twin) = twin {
                crate::host::retire(twin);
            }
        }
        crate::texture::forget(std::ptr::from_ref::<Resource>(self) as usize);
        crate::descriptor::forget(std::ptr::from_ref::<Resource>(self) as usize);
        if self.desc.dimension == BUFFER {
            crate::shadow::unregister(
                std::ptr::from_ref::<Resource>(self) as usize,
                self.data() as u64,
            );
        }
    }
}

pub(crate) extern "system" fn create_committed(
    _: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_committed_castable(heap, heap_flags, desc, state, clear, Vec::new(), iid, out)
}

#[allow(clippy::too_many_arguments)]
fn create_committed_castable(
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    castable: Vec<u32>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes both descriptions (null is tolerated).
    let (Some(&heap), Some(&desc)) = (unsafe { (heap.as_ref(), desc.as_ref()) }) else {
        return E_INVALIDARG;
    };
    let Some(info) = footprint(&desc) else {
        tracing::warn!(?desc, "no size for this resource");
        return E_INVALIDARG;
    };
    tracing::debug!(
        dimension = desc.dimension,
        size = info.size,
        heap = heap.kind,
        "committed resource"
    );
    let memory = match Memory::for_resource(info, heap.kind) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    hand_out_resource_castable(
        desc,
        heap,
        heap_flags,
        Backing::Committed(memory),
        state,
        clear,
        castable,
        iid,
        out,
    )
}

/// Device method 0x3f8, inferred from the title's calls
/// (title+0x193e1b4: its back buffers, heap flag "allow display"): the
/// committed resource creation of the enhanced-barrier interfaces,
/// `(heap, heap flags, desc1, initial layout, clear value, protected
/// session, castable format count, castable formats, iid, out)`. The host
/// copy starts in the common state, as layouts are not tracked.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(crate) extern "system" fn create_committed3(
    _this: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    _layout: u32,
    clear: *const c_void,
    _protected: This,
    castable_count: u32,
    castable: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    const COMMON: u32 = 0;
    let mut casts = Vec::new();
    if castable_count > 0 && !castable.is_null() {
        // SAFETY: the title passes `castable_count` DXGI format words.
        let raw = unsafe { std::slice::from_raw_parts(castable, (castable_count as usize).min(64)) };
        for &f in raw {
            let pf = pc_format(f);
            if pf != 0 && !casts.contains(&pf) {
                casts.push(pf);
            }
        }
    }
    create_committed_castable(heap, heap_flags, desc, COMMON, clear, casts, iid, out)
}

/// Registered page pools (64 KiB pages the title maps into tiled
/// resources by page index): first address and page count; a handle is an
/// index plus one, a removed pool leaves `None`.
static PAGE_POOLS: std::sync::Mutex<Vec<Option<(u64, u32)>>> = std::sync::Mutex::new(Vec::new());

fn page_pools() -> std::sync::MutexGuard<'static, Vec<Option<(u64, u32)>>> {
    PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method 0x250: `(address, page count, handle out)`.
pub(crate) extern "system" fn register_page_pool(
    _: This,
    address: u64,
    pages: u32,
    out: *mut usize,
) -> HRESULT {
    if out.is_null() || pages == 0 || !address.is_multiple_of(KIB_64) {
        return E_INVALIDARG;
    }
    tracing::debug!(address = format_args!("{address:#x}"), pages, "page pool");
    let mut pools = page_pools();
    pools.push(Some((address, pages)));
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(pools.len()) };
    S_OK
}

/// Device method 0x258.
pub(crate) extern "system" fn unregister_page_pool(_: This, handle: usize) -> HRESULT {
    match page_pools().get_mut(handle.wrapping_sub(1)) {
        Some(pool @ Some(_)) => {
            *pool = None;
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

/// Device method 0x428, one of the `ID3D12Device9` to `ID3D12Device11`
/// additions. From the title's call: a resource at a virtual
/// address the title mapped itself, `(address, desc1, initial barrier
/// layout, clear value, iid, out)`, as `CreatePlacedResourceX` with
/// enhanced barriers. GPU addresses are CPU addresses, so the resource is
/// a view of that memory. `D3D12_RESOURCE_DESC1` starts like the plain
/// description; its sampler feedback region is not needed.
pub(crate) extern "system" fn create_at_address(
    _: This,
    address: u64,
    desc: *const ResourceDesc,
    layout: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if address == 0 {
        return E_INVALIDARG;
    }
    tracing::debug!(
        address = format_args!("{address:#x}"),
        dimension = desc.dimension,
        width = desc.width,
        layout,
        "resource at an address"
    );
    hand_out_at(desc, Backing::Address(address as *mut u8), clear, iid, out)
}

fn hand_out_at(
    desc: ResourceDesc,
    backing: Backing,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    const DEFAULT: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 1,
        visible_nodes: 1,
    };
    hand_out_resource(desc, DEFAULT, 0, backing, 0, clear, iid, out)
}

/// Textures the title placed in its own memory and views without a
/// resource object (device 0x230, the title's streamed and
/// interface textures), by address and description: a resource at that
/// address, made the first time a draw reads one.
/// Sharded by virtual address so background collection and concurrent
/// `texture_at` inserts only lock 1/64th of the table instead of stalling
/// `victory-list-*` readers across the entire map.
#[cfg(windows)]
const PLACED_SHARDS: usize = 64;

#[cfg(windows)]
type PlacedMap = std::collections::BTreeMap<(u64, [u32; 14]), usize>;

#[cfg(windows)]
static PLACED_TEXTURES: [std::sync::RwLock<PlacedMap>; PLACED_SHARDS] =
    [const { std::sync::RwLock::new(std::collections::BTreeMap::new()) }; PLACED_SHARDS];

#[cfg(windows)]
static PLACED_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
#[inline]
fn placed_shard(address: u64) -> &'static std::sync::RwLock<PlacedMap> {
    let idx = ((address >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize;
    &PLACED_TEXTURES[idx]
}

#[cfg(windows)]
pub(crate) struct Placed(usize);

#[cfg(windows)]
impl Placed {
    pub(crate) fn retain(this: This) -> Self {
        object::add_ref(this);
        Self(this as usize)
    }

    pub(crate) fn for_upload(this: This) -> Option<Self> {
        (resource(this)
            .host
            .placed
            .load(std::sync::atomic::Ordering::Relaxed))
        .then(|| Self::retain(this))
    }

    pub(crate) fn this(&self) -> This {
        self.0 as This
    }
}

#[cfg(windows)]
impl Clone for Placed {
    fn clone(&self) -> Self {
        Self::retain(self.this())
    }
}

#[cfg(windows)]
impl Drop for Placed {
    fn drop(&mut self) {
        object::release_boxed::<Resource>(self.this());
    }
}

#[cfg(windows)]
fn trim_placed_later(length: usize) {
    use std::sync::mpsc::{SyncSender, sync_channel};
    const KEEP: usize = 65536;
    static MISSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static WORKER: std::sync::OnceLock<Option<SyncSender<()>>> = std::sync::OnceLock::new();
    if length <= KEEP || MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 32 != 0 {
        return;
    }
    if let Some(sender) = WORKER.get_or_init(|| {
        let (sender, receiver) = sync_channel(1);
        std::thread::Builder::new()
            .name("placed texture collection".into())
            .spawn(move || {
                use std::ops::Bound::{Excluded, Unbounded};
                use std::sync::atomic::Ordering::Relaxed;
                let mut cursors: [Option<(u64, [u32; 14])>; PLACED_SHARDS] = [None; PLACED_SHARDS];
                let mut shard_idx = 0usize;
                let mut candidates = Vec::with_capacity(64);
                let mut removed = Vec::with_capacity(64);
                while receiver.recv().is_ok() {
                    if PLACED_COUNT.load(Relaxed) <= KEEP {
                        continue;
                    }
                    // Snapshot `HOST_WRITTEN` once per wake outside any shard
                    // lock so collection never nests `HOST_WRITTEN` under a
                    // `PLACED_TEXTURES` lock.
                    let written = crate::texture::host_written_snapshot();
                    for _ in 0..32 {
                        if PLACED_COUNT.load(Relaxed) <= KEEP {
                            break;
                        }
                        let s = shard_idx;
                        shard_idx = (shard_idx + 1) % PLACED_SHARDS;
                        let shard = &PLACED_TEXTURES[s];
                        candidates.clear();
                        {
                            let map = shard.read().unwrap_or_else(|e| e.into_inner());
                            let mut cursor = cursors[s];
                            for _ in 0..64 {
                                let next = cursor
                                    .and_then(|k| map.range((Excluded(k), Unbounded)).next())
                                    .or_else(|| map.first_key_value());
                                let Some((&k, &v)) = next else {
                                    cursor = None;
                                    break;
                                };
                                cursor = Some(k);
                                let r = resource(v as This);
                                if r.object.owners() == 1
                                    && fills(&r.desc)
                                    && r.host.made.try_lock().is_ok_and(|m| m.is_none())
                                    && !written.contains(&v)
                                {
                                    candidates.push((k, v));
                                }
                            }
                            cursors[s] = cursor;
                        }
                        if candidates.is_empty() {
                            continue;
                        }
                        {
                            let mut map = shard.write().unwrap_or_else(|e| e.into_inner());
                            for &(k, v) in &candidates {
                                if PLACED_COUNT.load(Relaxed) <= KEEP {
                                    break;
                                }
                                if map.get(&k) != Some(&v) {
                                    continue;
                                }
                                let r = resource(v as This);
                                if r.object.owners() == 1
                                    && fills(&r.desc)
                                    && r.host.made.try_lock().is_ok_and(|m| m.is_none())
                                    && !written.contains(&v)
                                {
                                    map.remove(&k);
                                    PLACED_COUNT.fetch_sub(1, Relaxed);
                                    removed.push(Placed(v));
                                }
                            }
                        }
                        removed.clear();
                    }
                }
            })
            .ok()?;
        Some(sender)
    }) {
        let _ = sender.try_send(());
    }
}

/// Width, height and format of texture `this` (`None` for a buffer), for
/// `crate::texback`'s kinds.
#[cfg(windows)]
pub(crate) fn texture_kind(this: This) -> Option<(u64, u32, u32)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    const TEXTURE_2D: u32 = 3;
    (r.desc.dimension == TEXTURE_2D && r.desc.sample_count <= 1).then_some((
        r.desc.width,
        r.desc.height,
        r.desc.format,
    ))
}

/// Whether `desc` is a linear 2D texture with one mip, one slice and no
/// MSAA: the form of the phone camera's photo target.
fn is_linear_render_target(desc: &ResourceDesc) -> bool {
    const TEXTURE_2D: u32 = 3;
    const LINEAR: u32 = 0x100;
    desc.dimension == TEXTURE_2D
        && desc.layout == LINEAR
        && desc.sample_count == 1
        && desc.depth_or_array_size == 1
        && desc.mip_levels == 1
}

/// The kind of a linear 2D texture with one mip, one slice and no MSAA: the
/// form of the phone camera's photo target.
#[cfg(windows)]
pub(crate) fn linear_render_target_kind(this: This) -> Option<(u64, u32, u32)> {
    let (_, desc) = texture_memory(this)?;
    is_linear_render_target(&desc).then_some((desc.width, desc.height, desc.format))
}

/// Texture `this`'s console layout (one plane), where it lies in title
/// memory and the bytes that layout takes, for `crate::texback`; `None` for
/// a buffer or a texture with planes.
#[cfg(windows)]
pub(crate) fn title_texture(
    this: This,
) -> Option<(victory_formats::texture::Layout, usize, usize)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let t = texture_layout(&r.desc)?;
    if t.empty.is_some() {
        return None;
    }
    let [plane] = &t.planes[..] else {
        return None;
    };
    Some((plane.layout.clone(), r.data() as usize, t.size as usize))
}

/// The bytes of title memory a texture with the resource description
/// `desc` (as words) takes where the title placed it; `None` for a buffer
/// and for a description without a size.
#[cfg(windows)]
pub(crate) fn placed_bytes(desc: &[u32; 14]) -> Option<u64> {
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER {
        return None;
    }
    footprint(&d).map(|f| f.size)
}

/// The resource [`texture_at`] made for a texture placed at `address` with
/// the description `desc`, if it has made one: never made here (for the
/// frame listing and the looks at uploaded textures, which must not count
/// as a use).
#[cfg(windows)]
pub(crate) fn texture_at_made(address: u64, desc: &[u32; 14]) -> Option<Placed> {
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let map = crate::texture::action_memory::read_timed(placed_shard(address), 0);
    let found = map
        .get(&(address, key))
        .or_else(|| map.get(&(address, *desc)))?;
    Some(Placed::retain(*found as This))
}

/// Whether a copy into a title texture also goes into the textures of the
/// views placed over it before (`VICTORY_PLACED_COPIED=1`; off by default).
///
/// The title's decoration bake copies its result (a character's make-up,
/// stubble, tattoos, the prints on its clothes) into a block-compressed
/// texture and samples it through a view placed at the same address, often
/// in another block format (a BC3 texture written, a BC7 view sampled). On
/// the console those are the same bytes. Here the view has a texture of its
/// own ([`texture_at`]), filled from title memory, which the copy never
/// reaches: the face or the garment showed zeros, or whatever lay in that
/// memory before, where the bake's result belongs.
///
/// With the switch each copy into a title texture is made into the textures
/// of the views placed over it that are laid out alike ([`placed_twins`],
/// `crate::texture::twin_copy`), those are never filled from title memory
/// again, and the slots that show them are made again once the copy has
/// run. After trustno1-coder/VIctory-NVIDIA `e530c003`
/// (aventureroestelar-source, from ScarlettPort) and `523485ba` (mikey: the
/// twin's own level); the copy goes through a buffer, since the host copies
/// between two block formats in no other way.
#[cfg(windows)]
pub(crate) fn placed_copied() -> bool {
    #[cfg(test)]
    match PLACED_COPIED_IN_TEST.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_COPIED"))
}

/// A test's choice for [`placed_copied`]: 0 the switch, 1 off, 2 on.
#[cfg(all(windows, test))]
pub(crate) static PLACED_COPIED_IN_TEST: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

/// The levels of a view's texture with description words `view` if it is
/// laid out as the texture with words `written` at the same address, so
/// that a copy into a level of that one is a copy into the same level of
/// this one: the same dimension, width, height and layers, elements or
/// blocks of the same size, and no more levels. `None` if not.
fn twin_levels(view: &[u32; 14], written: &[u32; 14]) -> Option<u32> {
    let block = |f: u32| element(pc_format(f));
    let levels = view[7] >> 16;
    (view[0] == written[0]
        && (view[4], view[5], view[6]) == (written[4], written[5], written[6])
        && view[7] & 0xFFFF == written[7] & 0xFFFF
        && (1..=written[7] >> 16).contains(&levels)
        && block(view[8]).is_some()
        && block(view[8]) == block(written[8]))
    .then_some(levels)
}

/// The textures [`texture_at`] made for views placed where title texture
/// `this` lies, laid out alike ([`twin_levels`]), each with its levels:
/// what a copy into `this` is made into as well ([`placed_copied`]; none
/// without the switch).
#[cfg(windows)]
pub(crate) fn placed_twins(this: This) -> Vec<(Placed, u32)> {
    if this.is_null() || !placed_copied() {
        return Vec::new();
    }
    let Some((at, d)) = texture_memory(this) else {
        return Vec::new();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() };
    let address = at as u64;
    let map = placed_shard(address)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.range((address, [0; 14])..=(address, [u32::MAX; 14]))
        .filter(|&(_, &r)| r != this as usize)
        .filter_map(|((_, k), &r)| {
            twin_levels(k, &words).map(|levels| (Placed::retain(r as This), levels))
        })
        .collect()
}

/// Coarsest-mip / tail content key recorded when `resource`'s host copy was
/// last uploaded, or `None` if unuploaded or all-zero.
#[cfg(windows)]
pub(crate) fn texture_tail(resource: This) -> Option<TailKey> {
    made_copy(resource)?
        .holds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .and_then(|held| held.tail)
}

/// Invalidates cached upload metadata (`holds`, `uploaded` mip range, and
/// staging buffer) on a title-filled placed texture whose backing VA has been
/// reused for new contents, unless an async `ahead` copy is currently pending.
#[cfg(windows)]
pub(crate) fn invalidate_uploaded(resource: This) {
    let Some(copy) = made_copy(resource) else {
        return;
    };
    if !copy.is_title_filled() || crate::texture::ahead::pending(resource) {
        return;
    }
    *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) = None;
    copy.uploaded.reset();
    crate::texture::unstage(resource);
}

/// From which level on the title texture's host copy was filled, and from
/// which bytes (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn texture_held(resource: This) -> Option<(u32, crate::texture::Digest)> {
    made_copy(resource)?
        .holds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|held| (held.first, held.hash))
}

/// Whether a placed texture view at `address`, of a texture described by
/// `desc` (as words), names no texture (`VICTORY_ODD_VIEWS`, `3` by
/// default; `0`: none): with `1`, an address whose low byte is not zero;
/// with `2`, also an address that is a bare 4 GiB boundary from 4 to
/// 128 GiB (0xc00000000, 0xe00000000, 0x1000000000); with `3`, an address
/// with a low byte, and of the boundaries only an R9G9B9E5 view's where no
/// texture the host writes starts.
///
/// The console's texture descriptors hold a base address in units of 256
/// bytes, and every console layout here is aligned to 0x100 or more, so no
/// texture starts at an address with a low byte. The title writes such views
/// all the same, and they are two small numbers where the address goes:
/// 0xe00000003, 0xe00000005, 0x1000000009 (in two runs such were the only
/// texture addresses with a low byte: 7 of 1,104 and 8 of 866). Taken as
/// addresses they land on the first bytes of the title's card heap, where
/// the card writes buffers every frame: each landing of those writes made
/// the slot due for an upload, which waited for the flights and read 6.6 MB
/// of the card's memory (11-25 ms, 15 a second in bursts). With the switch
/// such a view is no texture, as one the host cannot make: nothing is read,
/// and the slot shows what `crate::descriptor::host` gives such a slot
/// (`null_for`): the grey neutral texture for a 2D colour view or an array's
/// (a 1706x960 R9G9B9E5 view reads 0.5, not zero), a null of its kind, which
/// reads zeros, for the others (1D, 3D, cubes, integer and depth formats;
/// also a view whose description is of a texture the host renders to or
/// writes: `standin_target`).
///
/// Value 2 rests on what the runs showed, not on the encoding: the numbers
/// are a high word of 8, 12, 13, 14 or 16 and a low word of 0 to 11, and 0 is
/// one of those low words. The same shapes come with it and with odd ones
/// (the 1706x960 R9G9B9E5 view at 0xe00000000, 0xe00000003, 0xe00000005 and
/// 0xe00000009; the 2048x2048 one at 0x1000000000, 0x1000000006 and
/// 0x1000000009), at the same moments of a run (one burst is at
/// 0xe00000000 in each of four runs), and only the texture-slot pass made
/// textures at such a boundary there, anew a dozen times a second, as it did
/// at the odd ones. A real texture placed at the very first byte of one of
/// the title's 4 GiB ranges shows the null or neutral view with value 2.
///
/// And real textures are placed there (why value 3). The title's streamed
/// textures lie in one reservation of 24 GiB from 0x800000000 (xmem's line
/// of a run: "title memory asked for as protection 0x801, kind 0x42000,
/// flags 0x3: ... 24576 MB, last 0x800000000+0x600000000"; the window its
/// pager hands streamed resources their addresses in, which the line's page
/// mappings fill), in which 0x800000000, 0x900000000, 0xc00000000 and
/// 0xd00000000 are addresses as any other, and among the first the pager
/// hands out: the first views value 2 refused in three diagnostics runs
/// (the lines of `small_address_view`) are 2048x2048 and 1024x1024 textures
/// in BC1, BC5 and BC7, in the 64 KiB layout, shown from level 3 on (their
/// larger levels not streamed in yet), at 0xc00000000 and 0xd00000000, and
/// in two of the runs at 0x800000000, within four seconds of one another
/// (in one, a 1024x1024 BC7 at 0xd00000000 is shown from level 3 and half a
/// minute later from level 2: its levels arrive, as a streamed texture's
/// do); one run names twelve such, six of them one after the other at
/// 0xd00000000 within six minutes; and a run with the switch off has
/// 0xc00000000 (a 1024x1024 BC7 from level 1, 1.44 MB) and 0xd00000000
/// among the textures it read, each read once as any streamed texture is.
/// In seven runs fifteen descriptions in that layout came at those four
/// boundaries and none of them ever at an address with a low byte. With
/// value 2 each shows the grey neutral texture for as long as the title
/// keeps it there.
///
/// What value 2 was measured for are the title's views of light: R9G9B9E5
/// views of the R32_UINT textures its shaders pack light into
/// ([`alias_of`]), which carry one of the pairs of small numbers while
/// their texture has no memory. Every read of 4 ms or more at a boundary in
/// one run (34 at 0xe00000000, 21 at 0x1000000000: 650 ms) was of such a
/// view, as are the waits for flights for a texture that its lines name
/// (0xe00000000, 1706x960), and no other R9G9B9E5 texture filled from title
/// memory was read in that run or in two others. So value 3 refuses, of the
/// boundaries, only an R9G9B9E5 view's, and not where a texture the host
/// writes starts ([`TARGETS_AT`], which the title's texture is in from its
/// making until its release: a view of light whose texture does lie at a
/// boundary is the host's to serve from that texture, as before). What it
/// leaves as it was with value 1: the title's other pairs with a low word of
/// 0 (at 0xc00000000 small tables and arrays, 16x4 RGBA16F, 32x32x53 BC7; at
/// 0xe00000000 128x1 and 1x1 ones, 4 KiB at most, short of the card's
/// writes at 0xe00001c20) make a texture of the bytes of whatever lies
/// there.
///
/// With value 3 a view refused also claims no memory in the table of placed
/// views (`crate::descriptor::host`, `Spans`: [`odd_view_claims_nothing`]).
#[cfg(windows)]
pub(crate) fn odd_view(address: u64, desc: &[u32; 14]) -> bool {
    /// The format of the title's views of light (DXGI's number, which the
    /// console shares): word 8 of a resource description.
    const R9G9B9E5: u32 = 67;
    let mode = odd_views();
    no_texture_at(address, mode, desc[8] == R9G9B9E5)
        // (Value 3, at a boundary: asked only of what the address and the
        // format leave, a handful of views a second in the bursts.)
        && (mode != 3 || address & 0xff != 0 || !target_starts_at(address))
}

/// The value of `VICTORY_ODD_VIEWS` (1 to 3; unset: 3; anything else: 0, off).
#[cfg(windows)]
fn odd_views() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("VICTORY_ODD_VIEWS").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("2") => 2,
            Ok("3") | Err(std::env::VarError::NotPresent) => 3,
            _ => 0,
        };
        match mode {
            1 => tracing::info!(
                "placed texture views at an address with a low byte make no texture (VICTORY_ODD_VIEWS=1)"
            ),
            2 => tracing::info!(
                "placed texture views at an address with a low byte, or at a bare 4 GiB boundary from 4 to 128 GiB, make no texture (VICTORY_ODD_VIEWS=2)"
            ),
            3 => tracing::info!(
                "placed texture views at an address with a low byte, or R9G9B9E5 views at a bare 4 GiB boundary from 4 to 128 GiB where no texture the host writes starts, make no texture and claim no memory (VICTORY_ODD_VIEWS=3)"
            ),
            _ => {}
        }
        mode
    })
}

/// Whether a view [`odd_view`] refuses is also left out of the table of the
/// memory placed views describe (`crate::descriptor::host`, `Spans`): with
/// `VICTORY_ODD_VIEWS=3`, the default. With 1 and 2 it is noted there as
/// before.
///
/// Why: that table takes a view the title writes at an address to mean that
/// the views of other textures that start within 4 KiB of it are stale: it
/// forgets them, takes their slots out of the texture queue and makes them
/// null until the title writes them again (`Spans::note`,
/// `HostHeap::note_buffer`, `HostHeap::unmake_stale`). A view that is no
/// texture says nothing of the memory at the number it carries, and the
/// numbers lie where real textures do: 0xc00000001 to 0xc0000000b are within
/// 4 KiB of whatever streamed texture starts at 0xc00000000, and the title
/// writes such views a dozen times a second in its bursts. Left out, a
/// refused view's own slot is no longer made due by what the runtime maps or
/// the card writes under the number either: there is nothing to upload for
/// it. (Not measured: read from the code. No run so far tells which slots a
/// view made stale.)
#[cfg(windows)]
pub(crate) fn odd_view_claims_nothing(address: u64, desc: &[u32; 14]) -> bool {
    odd_views() == 3 && odd_view(address, desc)
}

/// Whether a title texture the host renders to or writes starts at `address`
/// ([`TARGETS_AT`]).
#[cfg(windows)]
fn target_starts_at(address: u64) -> bool {
    TARGETS_AT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&address)
}

/// [`odd_view`] by the address alone, with the switch's value `mode`;
/// `light`: the view is in R9G9B9E5. (With `3` a boundary is refused only
/// where no texture the host writes starts, which [`odd_view`] asks.)
#[cfg(windows)]
const fn no_texture_at(address: u64, mode: u8, light: bool) -> bool {
    let low_byte = address & 0xff != 0;
    let boundary = address & 0xffff_ffff == 0 && matches!(address >> 32, 1..=0x20);
    match mode {
        1 => low_byte,
        2 => low_byte || boundary,
        3 => low_byte || (boundary && light),
        _ => false,
    }
}

/// The resource for a texture placed at `address` with the resource
/// description `desc` (as words), made on first use.
#[cfg(windows)]
pub(crate) fn texture_at(address: u64, desc: &[u32; 14]) -> Option<Placed> {
    if odd_view(address, desc) {
        return None;
    }
    // Words 1 and 13 of the description are the filler of its layout
    // (after the dimension, and at the end): the title leaves there what
    // its stack held, and two views of one texture that differed only in
    // them each got a resource and a host copy of their own, on a card
    // that fills at world entry. They are not part of what a texture is.
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let desc = &key;
    let shard = placed_shard(address);
    let known = || {
        crate::texture::action_memory::read_timed(shard, 0)
            .get(&(address, *desc))
            .map(|&r| Placed::retain(r as This))
    };
    if let Some(found) = known() {
        return Some(found);
    }
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER || address == 0 {
        return None;
    }
    let mut out = std::ptr::null();
    // The resource is made outside the table's lock: the list threads look
    // up textures in it all the time, and while one was made under it they
    // all waited (a timeline of a busy scene: ~40% of the list calls of
    // 5 ms or more was waiting, most of it for this lock). Those that make
    // one take turns by `MAKING` and look again under it, so no texture is
    // made twice. (Made twice and the second let go once the table had the
    // first, as here before: the second took the first one's place in
    // `TARGETS_AT` when it was made and took the entry with it when it was
    // let go, so the texture kept was in no `TARGETS_AT`.) The wait for the
    // turn counts as the table's (`LOCK_WAIT_LONGEST_US[0]`).
    static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _making = crate::texture::action_memory::lock_timed(&MAKING, 0);
    if let Some(found) = known() {
        return Some(found);
    }
    let backing = Backing::Viewed(address as *mut u8);
    let made = hand_out_at(d, backing, std::ptr::null(), &RESOURCE_IIDS[0], &mut out);
    if made != S_OK {
        return None;
    }
    resource(out)
        .host
        .placed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (placed, length) = {
        let mut map = crate::texture::action_memory::write_timed(shard, 0);
        // (Nothing is in the table under this key: `known` said so under
        // `MAKING`, and only those holding it put textures in.)
        map.insert((address, *desc), out as usize);
        let total = PLACED_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        (Placed::retain(out), total)
    };
    crate::texture::placed_in_host_written(address, desc);
    placed_inside_target(address, out);
    trim_placed_later(length);
    Some(placed)
}

pub(crate) extern "system" fn create_placed(
    _: This,
    heap: This,
    offset: u64,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if heap.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our heaps.
    let h = unsafe { &*heap.cast::<Heap>() };
    let fits = footprint(&desc).is_some_and(|info| {
        offset.is_multiple_of(info.alignment)
            && offset
                .checked_add(info.size)
                .is_some_and(|end| end <= h.desc.size)
    });
    if !fits {
        tracing::warn!(
            ?desc,
            offset,
            heap = h.desc.size,
            "placed resource does not fit"
        );
        return E_INVALIDARG;
    }
    object::add_ref(heap);
    let backing = Backing::Placed { heap, offset };
    hand_out_resource(
        desc,
        h.desc.properties,
        h.desc.flags,
        backing,
        state,
        clear,
        iid,
        out,
    )
}

extern "system" fn resource_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        RESOURCE,
        iid,
        object::is(iid, &RESOURCE_IIDS).then_some(this),
        out,
    )
}
extern "system" fn resource_release(this: This) -> u32 {
    object::release_boxed::<Resource>(this)
}
/// Memory is always mapped (subresources are not told apart yet); a null
/// `out` only asks for residency.
extern "system" fn map(this: This, _sub: u32, _read: *const c_void, out: *mut *mut u8) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(resource(this).data()) };
    }
    S_OK
}
extern "system" fn unmap(_: This, _sub: u32, _written: *const c_void) {}
extern "system" fn resource_desc(this: This, out: *mut ResourceDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(resource(this).desc) };
    }
}
/// Device method `GetCustomHeapProperties`, returning its struct through a
/// hidden first argument: what a standard heap type is as a custom heap.
/// Memory is unified and cache-coherent (as the architecture query says),
/// so every type is in pool L0, default heaps are not CPU-visible and the
/// others are write-back.
pub(crate) extern "system" fn custom_heap_properties(
    out: *mut HeapProperties,
    _: This,
    nodes: u32,
    kind: u32,
) -> *mut HeapProperties {
    const CUSTOM: u32 = 4;
    const NOT_AVAILABLE: u32 = 1;
    const WRITE_BACK: u32 = 3;
    const L0: u32 = 1;
    let nodes = nodes.max(1);
    let cpu_pages = match kind {
        1 => NOT_AVAILABLE,
        2 | 3 => WRITE_BACK,
        _ => 0,
    };
    let properties = HeapProperties {
        kind: CUSTOM,
        cpu_pages,
        pool: if cpu_pages == 0 { 0 } else { L0 },
        creation_nodes: nodes,
        visible_nodes: nodes,
    };
    // SAFETY: the title passes room for the result (null is tolerated).
    if let Some(out) = unsafe { out.as_mut() } {
        *out = properties;
    }
    out
}

extern "system" fn gpu_address(this: This) -> u64 {
    let r = resource(this);
    let at = r.data() as u64;
    // The console's GPU addresses fit in 40 bits; its ray-tracing builder
    // refuses others (diagnostics: which memory breaks that).
    #[cfg(feature = "diagnostics")]
    if at >> 40 != 0 {
        static ONCE: [std::sync::Once; 2] = [std::sync::Once::new(), std::sync::Once::new()];
        let backing = match r.backing {
            Backing::Committed(ref m) => format!("committed, attributes {:?}", m.attributes),
            Backing::Placed { offset, .. } => format!("placed in a heap at {offset:#x}"),
            Backing::Address(_) => "at a title address".into(),
            #[cfg(windows)]
            Backing::Viewed(_) => "a view of title memory".into(),
        };
        ONCE[usize::from(r.desc.dimension == BUFFER)].call_once(|| {
            tracing::warn!(address = format_args!("{at:#x}"), backing, desc = ?r.desc, "a GPU address above 40 bits")
        });
    }
    at
}
extern "system" fn heap_properties(
    this: This,
    properties: *mut HeapProperties,
    flags: *mut u32,
) -> HRESULT {
    let r = resource(this);
    // SAFETY: either pointer may be null; otherwise the title passes room.
    unsafe {
        if let Some(p) = properties.as_mut() {
            *p = r.heap;
        }
        if let Some(f) = flags.as_mut() {
            *f = r.heap_flags;
        }
    }
    S_OK
}

/// IUnknown 3, object 4, device child 1, heap 1.
static HEAP_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<HEAP, 24>());
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};

/// IUnknown 3, object 4, device child 1, resource 10 (7 as on PC, then 3
/// console ones).
static RESOURCE_FUNCTIONS: Table<32> = {
    let mut f = object::d3d12_object(object::missing_table::<RESOURCE, 32>());
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};

#[cfg(test)]
pub(crate) fn test_buffer(width: u64) -> This {
    let heap = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };
    let desc = ResourceDesc {
        dimension: BUFFER,
        alignment: 0,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0,
        sample_count: 1,
        sample_quality: 0,
        layout: 1,
        flags: 0,
    };
    let mut out = std::ptr::null();
    let hr = create_committed(
        std::ptr::null(),
        &heap,
        0,
        &desc,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    assert_eq!(hr, S_OK);
    out
}

#[cfg(test)]
pub(crate) fn test_texture_2d(width: u64, height: u32, format: u32, flags: u32) -> This {
    let heap = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };
    let desc = ResourceDesc {
        dimension: 3, // TEXTURE2D
        alignment: 0,
        width,
        height,
        depth_or_array_size: 1,
        mip_levels: 1,
        format,
        sample_count: 1,
        sample_quality: 0,
        layout: 0,
        flags,
    };
    let mut out = std::ptr::null();
    let hr = create_committed(
        std::ptr::null(),
        &heap,
        0,
        &desc,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    assert_eq!(hr, S_OK);
    out
}

#[cfg(all(test, windows))]
pub(crate) fn release_test_resource(this: This) {
    let _ = crate::object::release(this);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn a8_unorm_is_not_in_the_r8_typeless_family() {
        // DXGI_FORMAT values: 60 R8_TYPELESS, 61 R8_UNORM, 62 R8_UINT,
        // 63 R8_SNORM, 64 R8_SINT, 65 A8_UNORM. The R8 typeless family is
        // 60..=64; A8_UNORM has no typeless family and cannot be cast to R8,
        // so it must stand alone rather than fold into R8_TYPELESS.
        assert_eq!(family(60), 60);
        for f in 61..=64 {
            assert_eq!(family(f), 60);
        }
        assert_eq!(family(65), 65);
        // Boundaries: 59 belongs to the preceding family, 66 is unmapped.
        assert_eq!(family(59), 53);
        assert_eq!(family(66), 66);
    }

    #[test]
    fn targets_room_settles_at_720p_but_not_pre_world() {
        const MIB: u64 = 1 << 20;

        // 1. High-res menu/loading/pause screen holding 1,100 MiB (between 768 and 1,536 MiB)
        //    with low menu (~80 draws/f) or pause/reload (~400 draws/f) draw counts must NOT
        //    release the reserve early.
        let mut menu = TargetsRoomTracker::new();
        assert_eq!(
            menu.kept(1_100 * MIB, 0, 0, 1_000),
            TARGETS_ROOM_MOST - 1_100 * MIB
        );
        assert_eq!(
            menu.kept(1_100 * MIB, 300, 300 * 80, 31_000),
            TARGETS_ROOM_MOST - 1_100 * MIB
        );
        assert_eq!(
            menu.kept(1_100 * MIB, 600, 300 * 80 + 300 * 400, 61_000),
            TARGETS_ROOM_MOST - 1_100 * MIB
        );

        // 2. Series S 720p in-world sequence (~1,260 MiB, ~1,200-3,500 draws/frame):
        //    stays reserved while settling, releases at 20 s and latches there (0627ba69):
        //    stays released in smaller interiors (~1,200 draws/f), after a +64 MiB growth,
        //    and after 5 s back in a menu/reload (<1,000 draws/frame).
        let mut s720 = TargetsRoomTracker::new();
        // Pre-world menu (652 MiB, 80 draws/f)
        assert_eq!(
            s720.kept(652 * MIB, 10, 800, 1_000),
            TARGETS_ROOM_MOST - 652 * MIB
        );
        // First world frame jumps to 1,260 MiB and >=1,000 draws/f
        let mut frames = 20u64;
        let mut drawn = 800 + 10 * 3_500;
        assert_eq!(
            s720.kept(1_260 * MIB, frames, drawn, 10_000),
            TARGETS_ROOM_MOST - 1_260 * MIB
        );
        // 19.999 s later: still reserved
        frames += 300;
        drawn += 300 * 3_500;
        assert_eq!(
            s720.kept(1_260 * MIB, frames, drawn, 29_999),
            TARGETS_ROOM_MOST - 1_260 * MIB
        );
        // At 20.000 s: both targets and world settled -> released to 0, and latched
        frames += 10;
        drawn += 10 * 3_500;
        assert_eq!(s720.kept(1_260 * MIB, frames, drawn, 30_000), 0);
        assert!(s720.latched);
        // Small interior (~1,200 draws/f) and slow <64 MiB creep stay released
        frames += 150;
        drawn += 150 * 1_200;
        assert_eq!(s720.kept(1_320 * MIB, frames, drawn, 36_000), 0);
        // Latched: crossing the +64 MiB step no longer re-arms the reserve
        frames += 10;
        drawn += 10 * 3_500;
        assert_eq!(s720.kept(1_324 * MIB, frames, drawn, 40_000), 0);
        frames += 10;
        drawn += 10 * 3_500;
        assert_eq!(s720.kept(1_324 * MIB, frames, drawn, 60_000), 0);
        // Latched: leaving the world to a menu/save reload (<1,000 draws/f for 5 s) no
        // longer restores the reserve either
        frames += 10;
        drawn += 10 * 400;
        assert_eq!(s720.kept(1_324 * MIB, frames, drawn, 61_000), 0);
        frames += 150;
        drawn += 150 * 80;
        assert_eq!(s720.kept(1_324 * MIB, frames, drawn, 66_000), 0);

        // 3. Legacy 1080p/1440p path (>=1,536 MiB) behaves identically to main even without world flag.
        let mut hi = TargetsRoomTracker::new();
        assert_eq!(
            hi.kept(2_350 * MIB, 0, 0, 10_000),
            TARGETS_ROOM_MOST - 2_350 * MIB
        );
        assert_eq!(hi.kept(2_350 * MIB, 0, 0, 30_000), 0);
        // and latches as upstream's `SETTLED` does: a later growth of 100 MiB keeps 0
        assert_eq!(hi.kept(2_450 * MIB, 0, 0, 31_000), 0);

        // 4. Before the reserve has latched, a +64 MiB growth still restarts the 20 s and
        //    leaving the world still takes the 768 MiB floor away.
        let mut early = TargetsRoomTracker::new();
        // In the world (3,500 draws/f) from 10 s, at 1,260 MiB
        frames = 10;
        drawn = 10 * 3_500;
        assert_eq!(
            early.kept(1_260 * MIB, frames, drawn, 10_000),
            TARGETS_ROOM_MOST - 1_260 * MIB
        );
        // +64 MiB at 25 s: the 20 s start again there
        frames += 450;
        drawn += 450 * 3_500;
        assert_eq!(
            early.kept(1_324 * MIB, frames, drawn, 25_000),
            TARGETS_ROOM_MOST - 1_324 * MIB
        );
        // 30 s: in the world for 20 s, but grown 5 s ago
        frames += 150;
        drawn += 150 * 3_500;
        assert_eq!(
            early.kept(1_324 * MIB, frames, drawn, 30_000),
            TARGETS_ROOM_MOST - 1_324 * MIB
        );
        // A menu (80 draws/f) from 40 s: out of the world at 45 s, as the targets reach
        // 20 s without growth; not released, not latched
        frames += 300;
        drawn += 300 * 80;
        assert_eq!(
            early.kept(1_324 * MIB, frames, drawn, 40_000),
            TARGETS_ROOM_MOST - 1_324 * MIB
        );
        frames += 150;
        drawn += 150 * 80;
        assert_eq!(
            early.kept(1_324 * MIB, frames, drawn, 45_000),
            TARGETS_ROOM_MOST - 1_324 * MIB
        );
        assert!(!early.latched);
        // Back in the world from 50 s: released and latched 20 s on
        frames += 150;
        drawn += 150 * 3_500;
        assert_eq!(
            early.kept(1_324 * MIB, frames, drawn, 50_000),
            TARGETS_ROOM_MOST - 1_324 * MIB
        );
        frames += 600;
        drawn += 600 * 3_500;
        assert_eq!(early.kept(1_324 * MIB, frames, drawn, 70_000), 0);
        assert!(early.latched);

        // 5. Before the world, a 1,500 MiB menu (under the 1,536 MiB legacy floor, over the
        //    768 MiB world floor) keeps the reserve however long it stays, and does not latch.
        let mut menu_hi = TargetsRoomTracker::new();
        assert_eq!(
            menu_hi.kept(1_500 * MIB, 10, 10 * 80, 1_000),
            TARGETS_ROOM_MOST - 1_500 * MIB
        );
        assert_eq!(
            menu_hi.kept(1_500 * MIB, 3_610, 3_610 * 80, 61_000),
            TARGETS_ROOM_MOST - 1_500 * MIB
        );
        assert_eq!(
            menu_hi.kept(1_500 * MIB, 7_210, 3_610 * 80 + 3_600 * 400, 121_000),
            TARGETS_ROOM_MOST - 1_500 * MIB
        );
        assert!(!menu_hi.latched);
    }

    type Release = extern "system" fn(This) -> u32;
    type Map = extern "system" fn(This, u32, *const c_void, *mut *mut u8) -> HRESULT;
    type Address = extern "system" fn(This) -> u64;

    const PROPERTIES: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };

    fn buffer(width: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: BUFFER,
            alignment: 0,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        }
    }

    fn texture(width: u64, height: u32, format: u32, mips: u16) -> ResourceDesc {
        ResourceDesc {
            dimension: 3,
            width,
            height,
            format,
            mip_levels: mips,
            layout: 0,
            ..buffer(0)
        }
    }

    #[test]
    fn only_the_phone_photo_shape_is_a_linear_render_target() {
        let photo = ResourceDesc {
            width: 960,
            height: 536,
            format: 28,
            layout: 0x100,
            ..texture(960, 536, 28, 1)
        };
        assert!(is_linear_render_target(&photo));
        assert!(!is_linear_render_target(&ResourceDesc {
            layout: 0,
            ..photo
        }));
        assert!(!is_linear_render_target(&ResourceDesc {
            mip_levels: 2,
            ..photo
        }));
        assert!(!is_linear_render_target(&ResourceDesc {
            sample_count: 2,
            ..photo
        }));
        assert!(!is_linear_render_target(&ResourceDesc {
            depth_or_array_size: 2,
            ..photo
        }));
        assert!(!is_linear_render_target(&ResourceDesc {
            dimension: BUFFER,
            ..photo
        }));
    }

    fn heap(size: u64) -> This {
        let desc = HeapDesc {
            size,
            properties: PROPERTIES,
            alignment: 0,
            flags: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap),
            S_OK
        );
        heap
    }

    #[test]
    fn heaps_are_zeroed_aligned_memory() {
        let heap = heap(1 << 20);
        // SAFETY: a heap we just made.
        let memory = unsafe { &(*heap.cast::<Heap>()).memory };
        assert_eq!(memory.ptr.as_ptr() as u64 % KIB_64, 0);
        let mut back = std::mem::MaybeUninit::<HeapDesc>::uninit();
        slot::<extern "system" fn(This, *mut HeapDesc)>(heap, 0x40)(heap, back.as_mut_ptr());
        // SAFETY: written above.
        assert_eq!(unsafe { back.assume_init() }.size, 1 << 20);
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 0);

        let bad = HeapDesc {
            size: 1 << 20,
            properties: PROPERTIES,
            alignment: 3,
            flags: 0,
        };
        let mut out = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &bad, &HEAP_IIDS[0], &mut out),
            E_INVALIDARG
        );
    }

    #[test]
    fn device_setup_heap_properties_and_resources_at_addresses() {
        let device = crate::device::device();
        // GetCustomHeapProperties (0xd0): the struct comes back through the
        // hidden first argument, which is also returned.
        type Custom =
            extern "system" fn(*mut HeapProperties, This, u32, u32) -> *mut HeapProperties;
        let mut p = PROPERTIES;
        let back = slot::<Custom>(device, 0xd0)(&mut p, device, 1, 2);
        assert_eq!(back, &raw mut p);
        assert_eq!(
            (
                p.kind,
                p.cpu_pages,
                p.pool,
                p.creation_nodes,
                p.visible_nodes
            ),
            (4, 3, 1, 1, 1),
            "upload: custom, write-back, L0"
        );
        slot::<Custom>(device, 0xd0)(&mut p, device, 1, 1);
        assert_eq!(p.cpu_pages, 1, "default: not CPU-visible");

        // 0x428: a buffer over memory the title owns, as the title asks.
        type At = extern "system" fn(
            This,
            u64,
            *const ResourceDesc,
            u32,
            *const c_void,
            *const Iid,
            *mut This,
        ) -> HRESULT;
        let memory = vec![0u8; 0x1_0000];
        let address = memory.as_ptr() as u64;
        let mut r = std::ptr::null();
        let create = slot::<At>(device, 0x428);
        let desc = buffer(0x1_0000);
        let null = std::ptr::null();
        assert_eq!(
            create(
                device,
                address,
                &desc,
                u32::MAX,
                null,
                &RESOURCE_IIDS[0],
                &mut r
            ),
            0
        );
        assert_eq!(slot::<Address>(r, 0x58)(r), address);
        assert_eq!(slot::<Release>(r, 0x10)(r), 0);
        // The title's memory is still there after the release.
        assert_eq!(memory[0xffff], 0);
        assert_ne!(
            create(device, 0, &desc, u32::MAX, null, &RESOURCE_IIDS[0], &mut r),
            0
        );
    }

    #[test]
    fn sizes_cover_every_mip() {
        let size = |d: &ResourceDesc| footprint(d).map(|i| i.size);
        assert_eq!(size(&buffer(256)), Some(KIB_64));
        // Textures take their console layout and its alignment (4 KiB
        // standard swizzle when the description leaves it to the library):
        // 512x512 BC7 with 10 mips is 0x56000 bytes, 4 KiB aligned, as on
        // the console.
        let layout = |d: &ResourceDesc| texture_layout(d).unwrap().size;
        let rgba = texture(256, 256, 28, 0);
        assert_eq!(size(&rgba), Some(layout(&rgba).next_multiple_of(4096)));
        let bc7 = footprint(&texture(512, 512, 98, 10));
        let console = AllocationInfo {
            size: 0x56000,
            alignment: 0x1000,
        };
        assert_eq!(bc7, Some(console));
        assert!(layout(&rgba) >= 4 * (256 * 256 * 4) / 3, "every mip");
        // BC1 is 8 bytes per 4x4 block: 1024x1024, one mip = 512 KiB.
        assert_eq!(size(&texture(1024, 1024, 71, 1)), Some(512 << 10));
        assert_eq!(size(&texture(16, 16, 66, 1)), None, "1-bit format");
        // Linear layout (1) and an explicit mode (64 KiB display, 0x10a).
        let linear = ResourceDesc {
            layout: 1,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&linear).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            0
        );
        let display = ResourceDesc {
            layout: 0x10a,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&display).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            10
        );

        let mut info = AllocationInfo {
            size: 0,
            alignment: 0,
        };
        let descs = [buffer(100), texture(256, 256, 28, 0)];
        allocation_info(&mut info, std::ptr::null(), 0, 2, descs.as_ptr());
        assert_eq!(
            info,
            AllocationInfo {
                size: KIB_64 + size(&descs[1]).unwrap(),
                alignment: KIB_64
            }
        );
        allocation_info(&mut info, std::ptr::null(), 0, 1, &texture(1, 1, 999, 1));
        assert_eq!(info.size, u64::MAX);
    }

    /// Newer descriptions in a row lie 64 bytes apart, the mip region of
    /// each in the plain description's last four bytes and the eight after
    /// them: they are placed as their plain descriptions are.
    #[test]
    fn newer_descriptions_lie_64_bytes_apart() {
        let plain = [buffer(100), texture(256, 256, 28, 0), buffer(3 * KIB_64)];
        // As the title's memory holds them: 16 words each, the last three
        // the region (which nothing says is zero).
        let mut memory = [[0u32; 16]; 3];
        for (words, d) in memory.iter_mut().zip(&plain) {
            words[0] = d.dimension;
            words[2] = d.alignment as u32;
            words[3] = (d.alignment >> 32) as u32;
            words[4] = d.width as u32;
            words[5] = (d.width >> 32) as u32;
            words[6] = d.height;
            words[7] = u32::from(d.depth_or_array_size) | u32::from(d.mip_levels) << 16;
            words[8] = d.format;
            words[9] = d.sample_count;
            words[10] = d.sample_quality;
            words[11] = d.layout;
            words[12] = d.flags;
            words[13..].copy_from_slice(&[0x1111_1111, 0x2222_2222, 0x3333_3333]);
        }
        assert_eq!(size_of_val(&memory), 3 * 64);
        let none = AllocationInfo {
            size: 0,
            alignment: 0,
        };
        let nowhere = AllocationInfo1 {
            offset: 0,
            alignment: 0,
            size: 0,
        };
        let mut expected = none;
        allocation_info(&mut expected, std::ptr::null(), 0, 3, plain.as_ptr());
        let (mut total, mut each) = (none, [nowhere; 3]);
        let descs = memory.as_ptr().cast::<ResourceDesc1>();
        allocation_info2(&mut total, std::ptr::null(), 0, 3, descs, each.as_mut_ptr());
        assert_eq!(total, expected);
        let second = footprint(&plain[1]).unwrap();
        assert_eq!(
            each,
            [
                AllocationInfo1 {
                    offset: 0,
                    alignment: KIB_64,
                    size: KIB_64,
                },
                AllocationInfo1 {
                    offset: KIB_64.next_multiple_of(second.alignment),
                    alignment: second.alignment,
                    size: second.size,
                },
                AllocationInfo1 {
                    offset: (KIB_64.next_multiple_of(second.alignment) + second.size)
                        .next_multiple_of(KIB_64),
                    alignment: KIB_64,
                    size: 3 * KIB_64,
                },
            ]
        );
        assert_eq!(total.size, each[2].offset + each[2].size);
        // The same at an address that is no multiple of 8, and without the
        // places asked for.
        #[repr(align(8))]
        struct Shifted([u32; 1 + 3 * 16]);
        let mut shifted = Shifted([0; 1 + 3 * 16]);
        shifted.0[1..].copy_from_slice(memory.as_flattened());
        let descs = shifted.0[1..].as_ptr().cast::<ResourceDesc1>();
        assert_eq!(descs as usize % 8, 4);
        let (mut again, mut each_again) = (none, [nowhere; 3]);
        allocation_info2(
            &mut again,
            std::ptr::null(),
            0,
            3,
            descs,
            each_again.as_mut_ptr(),
        );
        assert_eq!((again, each_again), (total, each));
        let mut alone = none;
        allocation_info2(
            &mut alone,
            std::ptr::null(),
            0,
            3,
            descs,
            std::ptr::null_mut(),
        );
        assert_eq!(alone, total);
        // None at all: nothing is read.
        let mut empty = none;
        let no_descs = std::ptr::null();
        allocation_info2(
            &mut empty,
            std::ptr::null(),
            0,
            3,
            no_descs,
            std::ptr::null_mut(),
        );
        assert_eq!(empty.size, 0);
    }

    #[test]
    fn upload_footprints_follow_the_pc_rules() {
        let null = std::ptr::null();
        let mut layouts = [NO_FOOTPRINT; 2];
        let (mut rows, mut sizes, mut total) = ([0; 2], [0; 2], 0);
        let mut footprints = |desc: &ResourceDesc, first, count| {
            let (l, r, s) = (layouts.as_mut_ptr(), rows.as_mut_ptr(), sizes.as_mut_ptr());
            copyable_footprints(null, desc, first, count, 0, l, r, s, &mut total);
            (layouts, rows, sizes, total)
        };
        // 100x60 RGBA8, 2 mips: 400-byte rows pitched to 512.
        let (l, r, s, t) = footprints(&texture(100, 60, 28, 2), 0, 2);
        assert_eq!((l[0].row_pitch, r[0], s[0]), (512, 60, 400));
        // Mip 1 (50x30, 200-byte rows) starts after 59 pitched rows and one
        // packed row, rounded up to 512.
        assert_eq!(l[1].offset, (512 * 59 + 400u64).next_multiple_of(512));
        assert_eq!((l[1].width, l[1].height, r[1]), (50, 30, 30));
        assert_eq!(t, l[1].offset + 256 * 29 + 200);
        // BC1: rows of 4x4 blocks, 8 bytes each.
        let (_, r, s, _) = footprints(&texture(64, 64, 71, 1), 0, 1);
        assert_eq!((r[0], s[0]), (16, 128));
        let (_, _, _, t) = footprints(&texture(64, 64, 71, 1), 1, 1);
        assert_eq!(t, u64::MAX, "no second subresource");
    }

    #[test]
    fn depth_stencil_footprints_follow_the_pc_plane_order() {
        // Native D3D12 reports the same layout for both depth/stencil families
        // and their view formats. Mips vary fastest, then array slices, then planes.
        let expected = [
            (512, 39, 16, 8),
            (4_608, 39, 8, 4),
            (6_656, 39, 16, 8),
            (10_752, 39, 8, 4),
            (12_800, 60, 16, 8),
            (16_896, 60, 8, 4),
            (18_944, 60, 16, 8),
            (23_040, 60, 8, 4),
        ];
        for format in (19..=22).chain(44..=47) {
            let desc = ResourceDesc {
                depth_or_array_size: 2,
                ..texture(16, 8, format, 2)
            };
            let mut layouts = [NO_FOOTPRINT; 8];
            let (mut rows, mut sizes, mut total) = ([0; 8], [0; 8], 0);
            copyable_footprints(
                std::ptr::null(),
                &desc,
                0,
                8,
                512,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                sizes.as_mut_ptr(),
                &mut total,
            );

            assert_eq!(
                layouts.map(|l| (l.offset, l.format, l.width, l.height)),
                expected,
                "format {format}"
            );
            assert!(
                layouts.iter().all(|l| l.depth == 1 && l.row_pitch == 512),
                "format {format}"
            );
            assert_eq!(rows, [8, 4, 8, 4, 8, 4, 8, 4], "format {format}");
            assert_eq!(sizes, [64, 32, 64, 32, 16, 8, 16, 8], "format {format}");
            assert_eq!(total, 24_072, "format {format}");
            assert!(subresource(&desc, 8).is_none(), "format {format}");
        }
    }

    /// A 4x4 texture filled from a title buffer through our list and queue,
    /// then read back from the host GPU.
    #[cfg(windows)]
    #[test]
    fn buffer_data_reaches_the_host_texture() {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let iid = &RESOURCE_IIDS[0];
        const COPY_DEST: u32 = 0x400;
        let (mut image, mut source) = (null, null);
        let rgba = texture(4, 4, 28, 1);
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &rgba,
                COPY_DEST,
                null.cast(),
                iid,
                &mut image
            ),
            S_OK
        );
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &buffer(1024),
                0,
                null.cast(),
                iid,
                &mut source
            ),
            S_OK
        );
        let (data, _) = buffer_bytes(source).unwrap();
        // SAFETY: the buffer holds 1024 bytes.
        let bytes = unsafe { std::slice::from_raw_parts_mut(data, 1024) };
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }

        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        let (mut queue, mut allocator, mut list) = (null, null, null);
        let queue_desc = [0u32; 4];
        assert_eq!(
            crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
            S_OK
        );
        assert_eq!(
            crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
            S_OK
        );
        assert_eq!(
            crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
            S_OK
        );

        #[repr(C)]
        struct Location {
            resource: This,
            kind: u32,
            footprint: PlacedFootprint,
        }
        let rows = PlacedFootprint {
            offset: 0,
            format: 28,
            width: 4,
            height: 4,
            depth: 1,
            row_pitch: 256,
        };
        let to = Location {
            resource: image,
            kind: 0,
            footprint: PlacedFootprint { offset: 0, ..rows },
        };
        let from = Location {
            resource: source,
            kind: 1,
            footprint: rows,
        };
        type Copy =
            extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
        slot::<Copy>(list, 0x80)(list, &to, 0, 0, 0, &from, null.cast());
        slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
        slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);

        // Read the host texture back into a readback buffer.
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        let host_image = host_resource(image).unwrap();
        let back = host.new_list().unwrap();
        let (_, before) = host_transition(image, 0x800).unwrap();
        use windows::core::Interface;
        let out_to = Location {
            resource: readback.as_raw().cast_const().cast(),
            kind: 1,
            footprint: rows,
        };
        let out_from = Location {
            resource: host_image.as_raw().cast_const().cast(),
            kind: 0,
            footprint: to.footprint,
        };
        // SAFETY: an open list, live resources, locations in the host layout.
        unsafe {
            back.list.ResourceBarrier(&[crate::host::transition(
                host_image,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            back.list.CopyTextureRegion(
                (&raw const out_to).cast(),
                0,
                0,
                0,
                (&raw const out_from).cast(),
                None,
            );
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for row in 0..4 {
            let at = row * 256;
            assert_eq!(read[at..at + 16], bytes[at..at + 16], "row {row}");
        }
        // A host list holds any texture it touches until the list is reset or
        // dropped (tested on a synchronous HostList so async thin-list flight
        // completion cannot race the refcount check).
        let holder = host.new_list().unwrap();
        let before_keep = std::sync::Arc::strong_count(&host_copy(image).unwrap());
        let _ = holder.transition(image, 0x800);
        assert!(std::sync::Arc::strong_count(&host_copy(image).unwrap()) > before_keep);
        drop(holder);
        assert_eq!(
            std::sync::Arc::strong_count(&host_copy(image).unwrap()),
            before_keep
        );
    }

    /// What the host GPU copied into a texture stays, level by level, when
    /// a list that asked for the texture's upload earlier is submitted
    /// after the copy's (`crate::texture::GpuWritten`). Two 8x8 textures of
    /// two levels the title fills, their memory one byte value all over,
    /// and a buffer of another value that the copies read.
    ///
    /// The baked one: a list reads it (which asks for its upload), a list
    /// recorded after that copies the buffer into both of its levels and
    /// is submitted first; the title memory changes; the first list is
    /// submitted. The texture holds what the copies wrote, not the memory.
    ///
    /// The streamed one: the same with a copy into the small level only.
    /// The small level holds what the copy wrote and the large one what
    /// the memory held when the first list was submitted; and a list
    /// recorded after the copy still brings the large level up to date.
    #[cfg(windows)]
    #[test]
    fn what_the_host_copied_in_is_kept_from_an_upload_asked_for_earlier() {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        if !crate::texture::keep_gpu_written() {
            return; // turned off: the upload asked for earlier lands
        }
        let null = std::ptr::null();
        let iid = &RESOURCE_IIDS[0];
        const COPY_DEST: u32 = 0x400;
        const RGBA8: u32 = 28;
        const COPIED: u8 = 0xaa;
        let committed = |desc: &ResourceDesc| {
            let mut made = null;
            assert_eq!(
                create_committed(
                    null,
                    &PROPERTIES,
                    0,
                    desc,
                    COPY_DEST,
                    null.cast(),
                    iid,
                    &mut made
                ),
                S_OK
            );
            made
        };
        let (baked, streamed, read_into) = (
            committed(&texture(8, 8, RGBA8, 2)),
            committed(&texture(8, 8, RGBA8, 2)),
            committed(&texture(8, 8, RGBA8, 1)),
        );
        let source = committed(&buffer(2048));
        let (data, _) = buffer_bytes(source).unwrap();
        // SAFETY: the buffer holds 2048 bytes.
        unsafe { data.write_bytes(COPIED, 2048) };
        // The title writes a texture's memory: every byte `value` (every
        // texel of every level then, however the layout places them).
        let fill = |image: This, value: u8| {
            let (memory, desc) = texture_memory(image).unwrap();
            let size = footprint(&desc).unwrap().size as usize;
            // SAFETY: the texture's own committed memory.
            unsafe { memory.cast_mut().write_bytes(value, size) };
        };

        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        let mut queue = null;
        let queue_desc = [0u32; 4];
        assert_eq!(
            crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
            S_OK
        );
        let new_list = || {
            let (mut allocator, mut list) = (null, null);
            assert_eq!(
                crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
                S_OK
            );
            assert_eq!(
                crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
                S_OK
            );
            list
        };
        #[repr(C)]
        struct Location {
            resource: This,
            kind: u32,
            footprint: PlacedFootprint,
        }
        let rows = |side: u32| PlacedFootprint {
            offset: 0,
            format: RGBA8,
            width: side,
            height: side,
            depth: 1,
            row_pitch: 256,
        };
        let level = |resource: This, level: u64| Location {
            resource,
            kind: 0,
            footprint: PlacedFootprint {
                offset: level,
                ..rows(0)
            },
        };
        type Copy =
            extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
        let copy = |list: This, to: &Location, from: &Location| {
            slot::<Copy>(list, 0x80)(list, to, 0, 0, 0, from, null.cast());
        };
        // Closes a list once its calls so far are translated: the order
        // the lists are recorded in here is the order our threads work
        // them out in (`crate::list::thin`).
        let close = |list: This| {
            crate::list::thin::for_external(list).unwrap();
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
        };
        // A list that reads `image`'s level 0 (into another texture): as a
        // copy's source it is brought up to date first, as for a draw.
        let reads = |image: This| {
            let list = new_list();
            copy(list, &level(read_into, 0), &level(image, 0));
            close(list);
            list
        };
        // A list that copies the buffer into `levels` of `image`.
        let copies = |image: This, levels: &[u64]| {
            let list = new_list();
            for &l in levels {
                let from = Location {
                    resource: source,
                    kind: 1,
                    footprint: rows(8 >> l),
                };
                copy(list, &level(image, l), &from);
            }
            close(list);
            list
        };
        // Submits a list and waits until it is on its way to the card:
        // what the title memory holds then is what its uploads read.
        let submit = |list: This| {
            slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);
            crate::queue::before_sync();
        };
        // The byte every texel of `image`'s level `l` holds on the host.
        let held = |image: This, l: u32| -> u8 {
            use windows::core::Interface;
            let side = 8usize >> l;
            let bytes = 256 * (side - 1) + 4 * side;
            let readback = host.read_back_buffer(bytes as u64).unwrap();
            let host_image = host_resource(image).unwrap();
            let back = host.new_list().unwrap();
            let out_to = Location {
                resource: readback.as_raw().cast_const().cast(),
                kind: 1,
                footprint: rows(side as u32),
            };
            let out_from = level(host_image.as_raw().cast_const().cast(), u64::from(l));
            // SAFETY: an open list, live resources, locations in the host
            // layout; the copy has run when the buffer is read (`execute`
            // waits), and the buffer holds `bytes` bytes.
            unsafe {
                if let Some((_, before)) = host_transition(image, 0x800) {
                    back.list.ResourceBarrier(&[crate::host::transition(
                        host_image,
                        D3D12_RESOURCE_STATES(before as i32),
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                }
                back.list.CopyTextureRegion(
                    (&raw const out_to).cast(),
                    0,
                    0,
                    0,
                    (&raw const out_from).cast(),
                    None,
                );
                back.close();
                host.execute(&[&back]);
                let mut mapped = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut mapped)).unwrap();
                let read = std::slice::from_raw_parts(mapped.cast::<u8>(), bytes);
                let first = read[0];
                for row in 0..side {
                    assert!(
                        read[row * 256..][..4 * side].iter().all(|&b| b == first),
                        "level {l}, row {row}: one value"
                    );
                }
                readback.Unmap(0, None);
                first
            }
        };

        fill(baked, 0x11);
        let draws = reads(baked);
        let bake = copies(baked, &[0, 1]);
        submit(bake);
        fill(baked, 0x22);
        submit(draws);
        assert_eq!(
            (held(baked, 0), held(baked, 1)),
            (COPIED, COPIED),
            "the upload asked for before the bake landed over it"
        );

        fill(streamed, 0x11);
        let draws = reads(streamed);
        let small = copies(streamed, &[1]);
        submit(small);
        fill(streamed, 0x22);
        submit(draws);
        assert_eq!((held(streamed, 0), held(streamed, 1)), (0x22, COPIED));
        fill(streamed, 0x33);
        submit(reads(streamed));
        assert_eq!((held(streamed, 0), held(streamed, 1)), (0x33, COPIED));
    }

    /// A 16-bit depth texture the title also asks unordered access for gets
    /// a colour twin, and the host copies one into the other, both ways: a
    /// pattern put into the twin is copied to the depth texture, the twin
    /// is overwritten with zeros, and the pattern comes back from the depth
    /// texture. A copy the host does not allow ends the test (with the
    /// debug layer's message under `VICTORY_D3D12_DEBUG=1` in a diagnostics
    /// build).
    #[cfg(windows)]
    #[test]
    fn full_depth_clear_eliminates_dead_twin_copy() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        let host = crate::host::host().expect("D3D12 host");
        let null = std::ptr::null();
        let desc = ResourceDesc { flags: 6, ..texture(512, 512, 55, 1) };
        let view = D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: DXGI_FORMAT(55),
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
            Flags: D3D12_DSV_FLAG_NONE,
            Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 },
            },
        };
        for _ in 0..2 {
        for candidate in [false, true] {
            for (earlier_read, producer) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut depth = null;
                assert_eq!(create_committed(null, &PROPERTIES, 0, &desc, 0x10,
                    null.cast(), &RESOURCE_IIDS[0], &mut depth), S_OK);
                let texture = host_resource(depth).expect("host depth");
                let twin = twin(depth).expect("depth twin");
                let copy = host_copy(depth).expect("retained depth");
                // Initialize both resources with known contents before establishing the prior state.
                use std::sync::atomic::Ordering::Relaxed;
                let setup = host.new_list().expect("prior producer");
                setup.settle(&copy, 0x10);
                unsafe { setup.list.ClearDepthStencilView(host.dsv(texture, Some(&view)),
                    D3D12_CLEAR_FLAG_DEPTH, if producer { 0.0 } else { 0.5 }, 0, None) };
                let (zero, data) = host.upload_buffer(524288).expect("prior twin upload");
                unsafe { data.write_bytes(0, 524288); }
                setup.keep(&zero);
                setup.settle(&twin.colour, 0x400);
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT(53), Width: 512, Height: 512, Depth: 1, RowPitch: 1024,
                    },
                };
                let placed = |buffer: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                };
                let sub = |buffer: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                unsafe { setup.list.CopyTextureRegion(&sub(&twin.colour.texture), 0, 0, 0, &placed(&zero), None); }
                setup.close();
                host.execute(&[&setup]);
                drop(setup);
                // Both copies agree for producer=true; otherwise the twin is authoritative.
                twin.behind.store(if producer { 0 } else { 1 }, Relaxed);
                let list = host.new_list().expect("clear list");
                let old_read = if earlier_read {
                    assert!(list.twin_use(depth, false, false));
                    let rb = host.read_back_buffer(524288).expect("prior reader readback");
                    list.settle(&copy, 0x800);
                    unsafe { list.list.CopyTextureRegion(&placed(&rb), 0, 0, 0, &sub(texture), None); }
                    Some(rb)
                } else { None };
                if producer {
                    // Actual same-list GPU producer writes known zero texels to the twin.
                    assert!(list.twin_use(depth, true, true));
                    let (upload, data) = host.upload_buffer(524288).expect("producer upload");
                    unsafe { data.write_bytes(0, 524288); }
                    list.keep(&upload);
                    list.settle(&twin.colour, 0x400);
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: unsafe { std::mem::transmute_copy(&upload) },
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: DXGI_FORMAT(53), Width: 512, Height: 512, Depth: 1, RowPitch: 1024,
                                },
                            },
                        },
                    };
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: unsafe { std::mem::transmute_copy(&twin.colour.texture) },
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None); }
                    list.twins_written();
                }
                let copies = TWINS[2].load(Relaxed);

                if candidate { assert!(list.twin_clear(depth, texture, Some(&view), 1, 1.0, 0)); } else { assert!(list.twin_use(depth, false, true)); }

                let needs = earlier_read || (!candidate && !producer);
                let recorded = TWINS[2].load(Relaxed) - copies;
                assert_eq!(recorded, u64::from(producer && !candidate));
                assert_eq!(list.test_twin_clear_state(), vec![([needs, producer], [Some(false), Some(true)])]);
                // Time real recording and submission, not the test-only state oracle above.

                list.settle(&copy, 0x10);
                unsafe { list.list.ClearDepthStencilView(host.dsv(texture, Some(&view)),
                    D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None) };
                list.close();


                host.execute(&[&list]);


                assert_eq!(twin.behind.load(std::sync::atomic::Ordering::Relaxed), 2);
                // A real read before the clear must see the old authoritative contents.
                if let Some(rb) = &old_read {
                    unsafe {
                        let mut data = std::ptr::null_mut();
                        rb.Map(0, None, Some(&mut data)).unwrap();
                        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), 524288);
                        assert!(bytes.iter().all(|&b| b == 0), "prior reader observed stale or cleared depth");
                        rb.Unmap(0, None);
                    }

                }

                // Next recording consumes the new contents of the twin.
                let next = host.new_list().expect("consumer");
                assert!(next.twin_use(depth, true, false));
                next.settle(&twin.colour, 0x800);
                let rb = host.read_back_buffer(524288).expect("readback");
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(&twin.colour.texture) },
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: unsafe { std::mem::transmute_copy(&rb) },
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0, Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT(53), Width: 512, Height: 512, Depth: 1, RowPitch: 1024,
                            },
                        },
                    },
                };
                unsafe { next.list.CopyTextureRegion(&to, 0, 0, 0, &from, None); }
                next.close();
                host.execute(&[&next]);
                unsafe {
                    let mut data = std::ptr::null_mut();
                    rb.Map(0, None, Some(&mut data)).unwrap();
                    let bytes = std::slice::from_raw_parts(data.cast::<u8>(), 524288);
                    for row in 0..512 { assert_eq!(&bytes[row*1024..row*1024+1024], &[255; 1024]); }
                    rb.Unmap(0, None);
                }


                // Partial, invalid and missing DSV cases must retain the old read need.
                for (flags, z, rects, v) in [(1, 0.5, 1, Some(&view)), (2, 0.5, 0, Some(&view)), (1, f32::NAN, 0, Some(&view)), (1, 0.5, 0, None)] {
                    let fallback = host.new_list().expect("fallback");
                    assert!(fallback.twin_clear(depth, texture, v, flags, z, rects));
                    assert_eq!(fallback.test_twin_clear_state()[0].0, [true, false]);
                }
                drop(next);
                drop(list);
                object::slot::<extern "system" fn(This)->u32>(depth,0x10)(depth);
            }
        }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_depth_texture_and_its_twin_copy_into_each_other() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 55, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let host_depth = host_resource(depth).unwrap();
        let Some(twin) = twin_resource(depth) else {
            return; // twins are turned off
        };
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
        // Both R16 typeless: one a depth texture, one with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (53, 2));
        assert_eq!((t.Format.0, t.Flags.0), (53, 4));

        // Four rows of four 16-bit texels, 256 bytes apart as copies place
        // them: the pattern, then as many zeros.
        let mut pattern = vec![0u8; 1024];
        for row in 0..4 {
            for b in 0..8 {
                pattern[row * 256 + b] = (1 + row * 8 + b) as u8;
            }
        }
        let (upload, data) = host.upload_buffer(2048).unwrap();
        // SAFETY: the buffer's mapping, 2048 bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024);
            std::ptr::write_bytes(data.add(1024), 0, 1024);
        }
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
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
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();

        // A texture's one subresource; the four rows of a buffer at `offset`.
        let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let rows = |buffer: &ID3D12Resource, offset: u64| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT(53),
                        Width: 4,
                        Height: 4,
                        Depth: 1,
                        RowPitch: 256,
                    },
                },
            },
        };
        let (written, tested, source, dest) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let moved = crate::host::transition;
        let list = host.new_list().unwrap();
        // SAFETY: an open list and live resources; the two textures are one
        // size in one format family.
        unsafe {
            let l = &list.list;
            // The pattern into the twin, the twin into the depth texture.
            l.ResourceBarrier(&[moved(twin, written, dest), moved(host_depth, tested, dest)]);
            l.CopyTextureRegion(&whole(twin), 0, 0, 0, &rows(&upload, 0), None);
            l.ResourceBarrier(&[moved(twin, dest, source)]);
            l.CopyResource(host_depth, twin);
            // Zeros over the twin, then the depth texture back into it.
            l.ResourceBarrier(&[moved(twin, source, dest)]);
            l.CopyTextureRegion(&whole(twin), 0, 0, 0, &rows(&upload, 1024), None);
            l.ResourceBarrier(&[moved(host_depth, dest, source)]);
            l.CopyResource(twin, host_depth);
            // The twin read back; both textures to the states they had.
            l.ResourceBarrier(&[moved(twin, dest, source)]);
            l.CopyTextureRegion(&rows(&readback, 0), 0, 0, 0, &whole(twin), None);
            l.ResourceBarrier(&[
                moved(twin, source, written),
                moved(host_depth, source, tested),
            ]);
        }
        list.close();
        host.execute(&[&list]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copies finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for row in 0..4 {
            let at = row * 256;
            assert_eq!(read[at..at + 8], pattern[at..at + 8], "row {row}");
        }
    }

    /// A depth texture with a stencil plane that the title also asks
    /// unordered access for gets a twin of the stencil plane, and what
    /// shaders write there is in the stencil plane once the list is closed:
    /// a pattern put into the twin is read back from the plane.
    #[cfg(windows)]
    #[test]
    fn a_stencil_planes_twin_reaches_the_plane() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 45, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let host_depth = host_resource(depth).unwrap();
        let Some(twin) = twin_resource(depth) else {
            return; // twins are turned off
        };
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
        // R24G8 typeless with depth, R8 typeless with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (44, 2));
        assert_eq!((t.Format.0, t.Flags.0), (60, 4));

        // Four rows of four texels, 256 bytes apart as copies place them.
        let mut pattern = vec![0u8; 1024];
        for row in 0..4 {
            for b in 0..4 {
                pattern[row * 256 + b] = (1 + row * 4 + b) as u8;
            }
        }
        let (upload, data) = host.upload_buffer(1024).unwrap();
        // SAFETY: the buffer's mapping, 1024 bytes.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024) };
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            // Room for the rows as the host places them (512 bytes apart
            // for the stencil plane on NVIDIA, not 256).
            Width: 4096,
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
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        // How the host lays the stencil plane (subresource 1) out in a buffer.
        let mut plane = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        // SAFETY: a plain query writing one footprint.
        unsafe {
            host.device
                .GetCopyableFootprints(&d, 1, 1, 0, Some(&mut plane), None, None, None);
        }
        let pattern_rows = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT(60),
                Width: 4,
                Height: 4,
                Depth: 1,
                RowPitch: 256,
            },
        };

        // A subresource of a texture; rows of a buffer.
        let whole = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: index,
            },
        };
        let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
            D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            }
        };
        let (written, source, dest) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let moved = crate::host::transition;

        // The pattern into the twin, where a shader would write it.
        let fill = host.new_list().unwrap();
        // SAFETY: an open list and live resources.
        unsafe {
            let l = &fill.list;
            l.ResourceBarrier(&[moved(twin, written, dest)]);
            l.CopyTextureRegion(&whole(twin, 0), 0, 0, 0, &rows(&upload, pattern_rows), None);
            l.ResourceBarrier(&[moved(twin, dest, written)]);
        }
        fill.close();
        host.execute(&[&fill]);

        // A list in which a shader writes the twin: closing it copies the
        // twin into the stencil plane.
        let list = host.new_list().unwrap();
        assert!(list.twin_use(depth, true, true));
        list.twins_written();
        list.close();
        host.execute(&[&list]);

        // The stencil plane read back from the state the list left it in.
        let state = host_copy(depth).unwrap().state.load(Relaxed);
        let state = D3D12_RESOURCE_STATES(state as i32);
        let back = host.new_list().unwrap();
        // SAFETY: an open list and live resources; a whole subresource.
        unsafe {
            let l = &back.list;
            l.ResourceBarrier(&[moved(host_depth, state, source)]);
            let (to, from) = (rows(&readback, plane), whole(host_depth, 1));
            l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            l.ResourceBarrier(&[moved(host_depth, source, state)]);
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copies finished (execute waits); the buffer is 4096 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 4096,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 4096)
        };
        let pitch = plane.Footprint.RowPitch as usize;
        for row in 0..4 {
            let (at, from) = (row * pitch, row * 256);
            assert_eq!(read[at..at + 4], pattern[from..from + 4], "row {row}");
        }
    }

    /// The depth plane of a depth-stencil texture is drawn from the plane's
    /// twin when the list that wrote the twin closes: class numbers are put
    /// into the twin of a texture in the console's 16-bit depth-stencil
    /// format, and draws with the depth test "equal" at the depth the
    /// title's lighting computes for a class (the number times the float
    /// nearest 1/65535) then cover the texels of that class and no other.
    #[cfg(windows)]
    #[test]
    fn a_depth_planes_twin_is_drawn_into_the_plane() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        use windows::core::s;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 118, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let host_depth = host_resource(depth).unwrap();
        let Some(plane) = twin_plane_resource(depth) else {
            return; // these twins are turned off
        };
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), plane.GetDesc()) };
        // R24G8 typeless with depth, R16 typeless with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (44, 2));
        assert_eq!((t.Format.0, t.Flags.0), (53, 4));

        // Four rows of four class numbers (16 bits each), 256 bytes apart
        // as copies place them. 128 and 129 are the classes whose 24-bit
        // depth lies nearest a half step.
        const CLASSES: [u16; 16] = [
            8, 65, 128, 129, 65, 8, 129, 128, 0, 255, 65, 64, 129, 130, 8, 65,
        ];
        let mut pattern = vec![0u8; 1024];
        for (i, class) in CLASSES.into_iter().enumerate() {
            let at = i / 4 * 256 + i % 4 * 2;
            pattern[at..at + 2].copy_from_slice(&class.to_le_bytes());
        }
        let (upload, data) = host.upload_buffer(1024).unwrap();
        // SAFETY: the buffer's mapping, 1024 bytes.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024) };
        let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: kind,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 1024,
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
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a buffer.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut made,
                    )
                    .unwrap();
            }
            made.unwrap()
        };
        let readback = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        // The colour target the draws cover: 4x4, 8 bits a texel.
        let target = {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 4,
                Height: 4,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(61),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a texture.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut made,
                    )
                    .unwrap();
            }
            made.unwrap()
        };
        let rows_of = |format: i32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT(format),
                Width: 4,
                Height: 4,
                Depth: 1,
                RowPitch: 256,
            },
        };
        // A texture's one subresource; rows of a buffer.
        let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
            D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            }
        };
        let (written, source, dest, tested, drawn) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        let moved = crate::host::transition;

        // The class numbers into the twin, where a shader would write them.
        let fill = host.new_list().unwrap();
        // SAFETY: an open list and live resources.
        unsafe {
            let l = &fill.list;
            l.ResourceBarrier(&[moved(plane, written, dest)]);
            l.CopyTextureRegion(&whole(plane), 0, 0, 0, &rows(&upload, rows_of(53)), None);
            l.ResourceBarrier(&[moved(plane, dest, written)]);
        }
        fill.close();
        host.execute(&[&fill]);

        // A list in which a shader writes the twins: closing it draws the
        // depth plane's twin into the plane.
        let list = host.new_list().unwrap();
        assert!(list.twin_use(depth, true, true));
        list.twins_written();
        list.close();
        host.execute(&[&list]);

        // The draws: a triangle over the target at the depth of a class,
        // as the title's lighting places its rectangles.
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants = 1, b0)"
cbuffer Drawn : register(b0) { uint number; };
[RootSignature(RS)]
float4 corner(uint i : SV_VertexID) : SV_Position {
    float z = float(number) * asfloat(0x37800080);
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, z, 1.0);
}
float4 lit() : SV_Target { return 1.0; }
"#;
        let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
        let ps = crate::host::compile(SOURCE, s!("lit"), s!("ps_5_1")).unwrap();
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
        let mut formats = [DXGI_FORMAT(0); 8];
        formats[0] = DXGI_FORMAT(61);
        // SAFETY: plain creation; the description points at live data.
        let (signature, pipeline) = unsafe {
            let signature: ID3D12RootSignature =
                host.device.CreateRootSignature(0, &vs[..]).unwrap();
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&signature),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // As the title's lighting: test "equal", nothing written.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D12_COMPARISON_FUNC_EQUAL,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                DSVFormat: DXGI_FORMAT(45),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState =
                host.device.CreateGraphicsPipelineState(&desc).unwrap();
            (signature, pipeline)
        };
        let state = host_copy(depth).unwrap().state.load(Relaxed);
        let state = D3D12_RESOURCE_STATES(state as i32);
        let colour = host.rtv(Some(&target), None);
        let depth_view = host.dsv(
            host_depth,
            Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: DXGI_FORMAT(45),
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                ..Default::default()
            }),
        );
        let back = host.new_list().unwrap();
        // SAFETY: an open list and live resources and views.
        unsafe {
            let l = &back.list;
            if state != tested {
                l.ResourceBarrier(&[moved(host_depth, state, tested)]);
            }
            l.ClearRenderTargetView(colour, &[0.0; 4], None);
            l.SetGraphicsRootSignature(&signature);
            l.SetPipelineState(&pipeline);
            l.OMSetRenderTargets(1, Some(&colour), false, Some(&depth_view));
            l.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 4.0,
                Height: 4.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            l.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            }]);
            l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(4));
            // Classes 65 and 129 are drawn; the others are not.
            for class in [65u32, 129] {
                l.SetGraphicsRoot32BitConstant(0, class, 0);
                l.DrawInstanced(3, 1, 0, 0);
            }
            l.ResourceBarrier(&[moved(&target, drawn, source)]);
            let (to, from) = (rows(&readback, rows_of(61)), whole(&target));
            l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for (i, class) in CLASSES.into_iter().enumerate() {
            let covered = read[i / 4 * 256 + i % 4] != 0;
            let drawn = matches!(class, 65 | 129);
            assert_eq!(covered, drawn, "texel {i}, class {class}");
        }
    }

    #[test]
    fn committed_and_placed_resources_map_at_their_gpu_address() {
        let null = std::ptr::null();
        let mut committed = null;
        let hr = create_committed(
            null,
            &PROPERTIES,
            0,
            &buffer(256),
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut committed,
        );
        assert_eq!(hr, S_OK);
        let mut data = std::ptr::null_mut();
        assert_eq!(
            slot::<Map>(committed, 0x40)(committed, 0, null.cast(), &mut data),
            S_OK
        );
        assert_eq!(slot::<Address>(committed, 0x58)(committed), data as u64);
        // SAFETY: the buffer is at least 256 zeroed bytes.
        assert_eq!(unsafe { *data.add(255) }, 0);
        assert_eq!(slot::<Release>(committed, 0x10)(committed), 0);

        let heap = heap(4 * KIB_64);
        let place = |offset, desc: &ResourceDesc, out: &mut This| {
            create_placed(
                null,
                heap,
                offset,
                desc,
                0,
                null.cast(),
                &RESOURCE_IIDS[0],
                out,
            )
        };
        let mut placed = null;
        assert_eq!(place(KIB_64, &buffer(KIB_64), &mut placed), S_OK);
        // SAFETY: a heap we made.
        let base = unsafe { (*heap.cast::<Heap>()).memory.ptr.as_ptr() } as u64;
        assert_eq!(slot::<Address>(placed, 0x58)(placed), base + KIB_64);
        let mut other = null;
        assert_eq!(
            place(4 * KIB_64, &buffer(1), &mut other),
            E_INVALIDARG,
            "past the end"
        );
        assert_eq!(
            place(100, &buffer(1), &mut other),
            E_INVALIDARG,
            "misaligned"
        );
        // The resource keeps the heap alive.
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 1);
        assert_eq!(slot::<Release>(placed, 0x10)(placed), 0);
    }

    #[test]
    fn texture_floor_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        assert_eq!(texture_floor_bytes(None), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(4 * GIB)), GIB);
        assert_eq!(texture_floor_bytes(Some(6 * GIB)), 6 * GIB / 4);
        assert_eq!(texture_floor_bytes(Some(8 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(12 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(24 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(32 * GIB)), 2 * GIB);
    }

    /// A placed texture viewed from a later level has a host copy of that
    /// and the smaller levels; a view from an earlier one gets another.
    #[cfg(windows)]
    #[test]
    fn a_placed_texture_is_kept_from_the_level_viewed() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        if crate::host::host().is_none() {
            return;
        }
        // 256x256 BC7, nine levels, 4 KiB blocks.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = placed_bytes(&desc).unwrap();
        let part = placed_bytes_from(&desc, 2).unwrap();
        assert!(part * 8 < whole, "{part} of {whole}");
        assert_eq!(placed_bytes_from(&desc, 0), Some(whole));
        // SAFETY: memory of our own that stays.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                whole as usize,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        let lease = texture_at(at as u64, &desc).unwrap();
        let texture = lease.this();
        want_level(texture, 2);
        let copy = host_copy(texture).unwrap();
        // SAFETY: a live texture.
        let d = unsafe { copy.texture.GetDesc() };
        assert_eq!((copy.base, d.Width, d.Height, d.MipLevels), (2, 64, 64, 7));
        want_level(texture, 5);
        assert_eq!(host_copy(texture).unwrap().serial, copy.serial);
        want_level(texture, 0);
        let more = host_copy(texture).unwrap();
        // SAFETY: as above.
        let d = unsafe { more.texture.GetDesc() };
        assert_eq!((more.base, d.Width, d.MipLevels), (0, 256, 9));
        assert!(
            more.serial != copy.serial && more.grown.load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    /// A view's texture takes a copy into the texture under it only where
    /// the two are laid out alike: the same size and layers, blocks of the
    /// same size, and no more levels than the written one
    /// (`VICTORY_PLACED_COPIED`, after VIctory-NVIDIA `e530c003`'s
    /// `placed_twins`).
    #[test]
    fn a_view_is_a_twin_of_the_texture_under_it_where_they_are_laid_out_alike() {
        // Words: dimension, .., width (4, 5), height, layers | levels << 16, format.
        let words = |width: u32, height: u32, layers: u32, levels: u32, format: u32| {
            [
                3,
                0,
                0,
                0,
                width,
                0,
                height,
                levels << 16 | layers,
                format,
                1,
                0,
                0,
                0,
                0,
            ]
        };
        // A BC3 texture of 11 levels a bake copies into (77), a BC7 view of
        // 9 levels over it (98): blocks of 16 bytes both.
        let written = words(1024, 1024, 1, 11, 77);
        assert_eq!(twin_levels(&words(1024, 1024, 1, 9, 98), &written), Some(9));
        assert_eq!(
            twin_levels(&words(1024, 1024, 1, 11, 78), &written),
            Some(11),
            "the same format's sRGB"
        );
        // Not alike: more levels than were written, none, another size,
        // other layers, blocks of 8 bytes (BC1), plain texels, a volume.
        assert_eq!(twin_levels(&words(1024, 1024, 1, 12, 98), &written), None);
        assert_eq!(twin_levels(&words(1024, 1024, 1, 0, 98), &written), None);
        assert_eq!(twin_levels(&words(512, 512, 1, 9, 98), &written), None);
        assert_eq!(twin_levels(&words(1024, 1024, 6, 9, 98), &written), None);
        assert_eq!(twin_levels(&words(1024, 1024, 1, 9, 71), &written), None);
        assert_eq!(twin_levels(&words(1024, 1024, 1, 9, 28), &written), None);
        let mut volume = words(1024, 1024, 1, 9, 98);
        volume[0] = 4;
        assert_eq!(twin_levels(&volume, &written), None);
        // A format with no known element is nobody's twin.
        assert_eq!(
            twin_levels(&words(8, 8, 1, 1, 200), &words(8, 8, 1, 1, 200)),
            None
        );
    }

    /// `VICTORY_PLACED_COPIED`'s case: the title places a one-level BC7 sRGB
    /// view over a BC7 texture of two levels **before** it copies into that
    /// texture. The view's texture is made then (and would be filled from
    /// title memory, which the copy never reaches). The copy that follows
    /// reaches it only with the switch: without it the view's texture is
    /// left as it was, for good. Synthetic blocks.
    ///
    /// `xw test --locked -p victory-gpu --lib -- --ignored placed_copied_card --nocapture --test-threads=1`
    #[cfg(windows)]
    #[test]
    #[ignore = "needs the card: records and runs a title list"]
    fn placed_copied_card() {
        use windows::Win32::Graphics::Direct3D12::*;
        let host = crate::host::host().expect("a host GPU");
        let null = std::ptr::null();
        let iid = &RESOURCE_IIDS[0];
        const COPY_DEST: u32 = 0x400;
        #[repr(C)]
        struct Location {
            resource: This,
            kind: u32,
            footprint: PlacedFootprint,
        }
        type Copy =
            extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        // What level 0 of the view's texture holds after a title copy into
        // level 0 of the texture under it, with the switch `on` or off: the
        // first 16 bytes of each of its two rows of blocks, and what the
        // copy wrote there.
        let run = |on: bool| -> (Vec<u8>, Vec<u8>) {
            PLACED_COPIED_IN_TEST
                .store(if on { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            // BC7_UNORM, 8x8, two levels: the texture the title copies into.
            let (mut baked, mut source) = (null, null);
            assert_eq!(
                create_committed(
                    null,
                    &PROPERTIES,
                    0,
                    &texture(8, 8, 98, 2),
                    COPY_DEST,
                    null.cast(),
                    iid,
                    &mut baked
                ),
                S_OK
            );
            assert_eq!(
                create_committed(
                    null,
                    &PROPERTIES,
                    0,
                    &buffer(1024),
                    0,
                    null.cast(),
                    iid,
                    &mut source
                ),
                S_OK
            );
            let (data, _) = buffer_bytes(source).unwrap();
            // SAFETY: the buffer holds 1024 bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(data, 1024) };
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = (i * 11 % 239) as u8 | 1;
            }
            let wanted = [bytes[..16].to_vec(), bytes[256..272].to_vec()].concat();
            // The view first: BC7_UNORM_SRGB, 8x8, one level, at the
            // texture's address, and its host copy made (as a slot served
            // before the copy has it).
            let (at, _) = texture_memory(baked).unwrap();
            let words = [3, 0, 0, 0, 8, 0, 8, (1 << 16) | 1, 99, 1, 0, 0, 0, 0];
            let placed = texture_at(at as u64, &words).unwrap();
            let view = placed.this();
            assert!(host_resource(view).is_some());
            assert_eq!(
                placed_twins(baked).len(),
                usize::from(on),
                "the view is the texture's twin with the switch"
            );
            // The title's copy: a buffer's blocks into level 0.
            let (mut queue, mut allocator, mut list) = (null, null, null);
            let queue_desc = [0u32; 4];
            assert_eq!(
                crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
                S_OK
            );
            assert_eq!(
                crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
                S_OK
            );
            assert_eq!(
                crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
                S_OK
            );
            let rows = PlacedFootprint {
                offset: 0,
                format: 98,
                width: 8,
                height: 8,
                depth: 1,
                row_pitch: 256,
            };
            let to = Location {
                resource: baked,
                kind: 0,
                footprint: PlacedFootprint { offset: 0, ..rows },
            };
            let from = Location {
                resource: source,
                kind: 1,
                footprint: rows,
            };
            slot::<Copy>(list, 0x80)(list, &to, 0, 0, 0, &from, null.cast());
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
            slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);
            crate::queue::before_sync();
            crate::host::settle_for_fence();
            assert_eq!(
                crate::texture::host_wrote(view as usize),
                on,
                "the view counts as written by the host with the switch"
            );
            // The view's host copy, level 0, read back.
            let back = host.new_list().unwrap();
            crate::list::ensure_state(&back, view, 0x800);
            let texture = host_resource(view).unwrap();
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 1024,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut buffer: Option<ID3D12Resource> = None;
            // SAFETY: plain creation; an open list given locations of live
            // resources; the copy has finished when the buffer is mapped.
            let read = unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut buffer,
                    )
                    .unwrap();
                let buffer = buffer.unwrap();
                let into = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&buffer),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(99),
                                Width: 8,
                                Height: 8,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                let out = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };
                back.list.CopyTextureRegion(&into, 0, 0, 0, &out, None);
                back.close();
                host.execute(&[&back]);
                let mut mapped = std::ptr::null_mut();
                buffer
                    .Map(
                        0,
                        Some(&D3D12_RANGE {
                            Begin: 0,
                            End: 1024,
                        }),
                        Some(&mut mapped),
                    )
                    .unwrap();
                let all = std::slice::from_raw_parts(mapped.cast::<u8>(), 1024);
                [all[..16].to_vec(), all[256..272].to_vec()].concat()
            };
            PLACED_COPIED_IN_TEST.store(0, std::sync::atomic::Ordering::Relaxed);
            (read, wanted)
        };
        let (with, wanted) = run(true);
        assert_eq!(
            with, wanted,
            "with the switch the copy reaches the view placed before it"
        );
        let (without, wanted) = run(false);
        assert_ne!(
            without, wanted,
            "without it the view keeps what it had: the copy never reaches it"
        );
        println!(
            "placed copied: the view placed before the copy holds its blocks with the switch, not without"
        );
    }

    #[cfg(windows)]
    #[test]
    fn high_vram_room_lines_scale_with_budget() {
        let gib = 1u64 << 30;
        // Below 16 GiB DXGI budget: legacy 86 / 92 defaults.
        assert_eq!(room_percent_for(None, 0), 86);
        assert_eq!(room_percent_for(None, 12 * gib), 86);
        assert_eq!(room_percent_for(None, 16 * gib - 1), 86);
        assert_eq!(room_cap_percent_for(None, 12 * gib), 92);
        assert_eq!(room_cap_percent_for(None, 16 * gib - 1), 92);
        // At or above 16 GiB DXGI budget (e.g. RX 7900 XT 18,037 MB): 90 / 94.
        assert_eq!(room_percent_for(None, 16 * gib), 90);
        assert_eq!(room_percent_for(None, 18 * gib), 90);
        assert_eq!(room_cap_percent_for(None, 16 * gib), 94);
        assert_eq!(room_cap_percent_for(None, 18 * gib), 94);
        // Explicit overrides always win on any budget.
        assert_eq!(room_percent_for(Some(72), 18 * gib), 72);
        assert_eq!(room_percent_for(Some(95), 12 * gib), 95);
        assert_eq!(room_cap_percent_for(Some(88), 18 * gib), 88);
    }

    #[cfg(windows)]
    #[test]
    fn stand_in_room_holds_up_to_hard_cap() {
        let gib = 1u64 << 30;
        let mem = |budget_gib: u64, used_pct: u64| {
            let budget = budget_gib * gib;
            Some([budget, budget / 100 * used_pct, 0, 0])
        };
        assert!(stand_in_room(None));
        // On a 20 GiB budget (cap 94%): stand-ins survive past the 90% soft line up to 93%.
        assert!(stand_in_room(mem(20, 86)));
        assert!(stand_in_room(mem(20, 90)));
        assert!(stand_in_room(mem(20, 93)));
        assert!(!stand_in_room(mem(20, 94)));
        assert!(!stand_in_room(mem(20, 97)));
        // On a 12 GiB budget (cap 92%): stand-ins survive past the 86% soft line up to 91%.
        assert!(stand_in_room(mem(12, 86)));
        assert!(stand_in_room(mem(12, 91)));
        assert!(!stand_in_room(mem(12, 92)));
    }

    #[cfg(windows)]
    #[test]
    fn mapped_mip_clamps_partially_mapped_placed_texture() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // 512x512 BC7 with 10 mips (Xbox tiled layout: tail at offset 0, mip 0 last).
        let desc = ResourceDesc {
            dimension: 3, // TEXTURE_2D
            alignment: 0,
            width: 512,
            height: 512,
            depth_or_array_size: 1,
            mip_levels: 10,
            format: 98, // BC7_UNORM
            sample_count: 1,
            sample_quality: 0,
            layout: 0x105, // 64 KiB tiled
            flags: 0,
        };
        let layout = texture_layout(&desc).unwrap().planes[0].layout.clone();
        let total = layout.size as usize;
        let mip1_bytes = layout.bytes_from(1) as usize;
        assert!(mip1_bytes > 0 && mip1_bytes < total);
        // SAFETY: reserve full texture span, commit only up to mip 1 (leaving mip 0 unmapped).
        let base = unsafe { VirtualAlloc(std::ptr::null(), total, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        let committed = unsafe { VirtualAlloc(base, mip1_bytes, MEM_COMMIT, PAGE_READWRITE) };
        assert_eq!(committed, base);
        let addr = base as u64;
        // With mip 0 unmapped and mips 1..9 mapped, clamping selects mip 1 instead of 0.
        assert_eq!(mapped_base_level(&desc, addr, 0), 1);
        assert_eq!(
            mapped_mip_inner(&desc, addr, 0).map(|(m, _, ok)| (m, ok)),
            Some((1, true))
        );
        // Once mip 0 is committed too, level 0 is selected immediately.
        let rest = unsafe {
            VirtualAlloc(
                base.cast::<u8>().add(mip1_bytes).cast(),
                total - mip1_bytes,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        assert!(!rest.is_null());
        assert_eq!(mapped_base_level(&desc, addr, 0), 0);
        // SAFETY: freeing our own reservation.
        unsafe { VirtualFree(base, 0, MEM_RELEASE) };
    }

    #[cfg(windows)]
    #[test]
    fn castable_r32_uav_texture_supports_r9g9b9e5_srv() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
        if !relaxed_format_casting() {
            return;
        }
        let Some(host) = crate::host::host() else {
            return;
        };
        let heap: ID3D12DescriptorHeap = unsafe {
            host.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 3,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
                .expect("descriptor heap")
        };
        let step = unsafe {
            host.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        } as usize;
        let base = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        // Verify UAV-only (4), RTV-only (1), and RTV+UAV (5) R32_UINT textures
        // all succeed with CreateCommittedResource3 and bind R9G9B9E5 SRVs.
        for (i, flags) in [4u32, 1u32, 5u32].into_iter().enumerate() {
            let desc = ResourceDesc {
                dimension: 3, // TEXTURE_2D
                alignment: 0,
                width: 64,
                height: 64,
                depth_or_array_size: 1,
                mip_levels: 1,
                format: 42, // R32_UINT
                sample_count: 1,
                sample_quality: 0,
                layout: 0,
                flags,
            };
            assert!(can_cast_r9g9b9e5(&desc));
            let (texture, castable, _casts, override_state) =
                host_texture_in(&desc, 0, std::ptr::null(), false, true, true, &[])
                    .expect("castable R32_UINT texture");
            assert!(castable, "expected CreateCommittedResource3 castable path for flags={flags}");
            assert_eq!(override_state, Some(0));
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        PlaneSlice: 0,
                        ResourceMinLODClamp: 0.0,
                    },
                },
            };
            // SAFETY: live castable resource and CPU descriptor slot.
            unsafe {
                let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base + i * step };
                host.device.CreateShaderResourceView(&texture, Some(&srv), at);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn sparse_blocks_to_drain_only_fires_past_threshold() {
        use crate::pool::{BLOCK, Standing};
        let s = |out: u64, draining: bool| {
            Some(Standing {
                out,
                leaving: 0,
                draining,
                stuck: false,
            })
        };
        // Three sparse blocks = < 4 blocks of holes: does not drain.
        let few = vec![s(10 << 20, false), s(10 << 20, false), s(10 << 20, false)];
        assert!(sparse_blocks_to_drain(&few).is_empty());
        // Six sparse blocks (> 4*BLOCK holes = 296 MiB): picks at most 2 sparsest,
        // preferring already-draining blocks first.
        let many = vec![
            s(BLOCK - (1 << 20), false), // full: ignored
            s(18 << 20, false),          // sparse
            s(12 << 20, false),          // sparse
            s(20 << 20, true),           // already draining: prioritized first!
            s(15 << 20, false),          // sparse
            s(10 << 20, false),          // sparsest non-draining
            s(14 << 20, false),          // sparse
        ];
        assert_eq!(sparse_blocks_to_drain(&many), vec![3, 5]);
    }

    #[test]
    fn a_partly_mapped_texture_begins_at_its_first_whole_level() {
        let bytes = |level: u32| {
            [85u64 << 10, 21 << 10, 5 << 10, 1 << 10, 1 << 10]
                .get(level as usize)
                .copied()
        };
        assert_eq!(first_whole_of(0, 5, 85 << 10, bytes), 0);
        assert_eq!(first_whole_of(0, 5, 64 << 10, bytes), 1);
        assert_eq!(first_whole_of(0, 5, 21 << 10, bytes), 1);
        assert_eq!(first_whole_of(0, 5, 6 << 10, bytes), 2);
        assert_eq!(first_whole_of(0, 5, 512, bytes), 4);
        assert_eq!(first_whole_of(1, 5, 21 << 10, bytes), 1);
        assert_eq!(first_whole_of(1, 5, 20 << 10, bytes), 2);
    }

    #[test]
    fn a_layout_that_does_not_tell_levels_apart_is_left_alone() {
        let bytes = |level: u32| {
            [85u64 << 10, 21 << 10, 5 << 10, 1 << 10, 1 << 10]
                .get(level as usize)
                .copied()
        };
        assert_eq!(first_whole_of(0, 5, 10 << 10, |_| Some(85 << 10)), 0);
        assert_eq!(first_whole_of(0, 1, 10 << 10, bytes), 0);
        assert_eq!(first_whole_of(0, 5, 10 << 10, |_| None), 0);
    }

    #[test]
    fn alias_views_are_not_pooled_or_evicted_as_title_filled() {
        assert!(can_pool_or_evict_as_title_filled(true, false));
        assert!(!can_pool_or_evict_as_title_filled(true, true));
        assert!(!can_pool_or_evict_as_title_filled(false, false));
        assert!(!can_pool_or_evict_as_title_filled(false, true));

        assert!(copy_target_needs_detach(true, true, true, false));
        assert!(copy_target_needs_detach(true, true, false, false));
        assert!(copy_target_needs_detach(true, false, true, false));
        assert!(copy_target_needs_detach(true, false, false, true));
        assert!(!copy_target_needs_detach(true, false, false, false));
        assert!(!copy_target_needs_detach(false, true, true, true));
        assert!(!copy_target_needs_detach(false, false, true, true));
    }

    #[test]
    fn odd_views_name_no_texture_by_the_switch_value() {
        let (odd, boundary, real) = (0xe_0000_0003u64, 0xe_0000_0000u64, 0xc_2fc0_0000u64);
        for light in [false, true] {
            for mode in [0, 4] {
                assert!(!no_texture_at(odd, mode, light) && !no_texture_at(boundary, mode, light));
            }
            assert!(no_texture_at(odd, 1, light) && !no_texture_at(boundary, 1, light));
            assert!(no_texture_at(odd, 2, light) && no_texture_at(boundary, 2, light));
            assert!(no_texture_at(0x10_0000_0000, 2, light));
            assert!(no_texture_at(0x20_0000_0000, 2, light));
            // Real textures: 256-byte aligned, not at a bare boundary, or
            // past 128 GiB; address 0 is handled before (no texture either
            // way).
            for mode in [1, 2, 3] {
                assert!(!no_texture_at(real, mode, light));
                assert!(!no_texture_at(0xc_0000_0100, mode, light));
                assert!(!no_texture_at(0x21_0000_0000, mode, light));
                assert!(!no_texture_at(0, mode, light));
            }
            // Value 3: a low byte whatever the format.
            assert!(no_texture_at(odd, 3, light) && no_texture_at(0xc_0000_000b, 3, light));
        }
        // Value 3 at a boundary: the title's views of light alone (the
        // 1706x960 one at 0xe00000000, the 2048x2048 one at 0x1000000000);
        // the streamed textures the title places at 0x800000000, 0x900000000,
        // 0xc00000000 and 0xd00000000 are textures.
        assert!(no_texture_at(boundary, 3, true) && no_texture_at(0x10_0000_0000, 3, true));
        for streamed in [
            0x8_0000_0000u64,
            0x9_0000_0000,
            0xc_0000_0000,
            0xd_0000_0000,
        ] {
            assert!(no_texture_at(streamed, 2, false));
            assert!(!no_texture_at(streamed, 3, false));
        }
        assert!(!no_texture_at(boundary, 3, false));
    }

    #[test]
    fn uploaded_mips_tracks_ahead_and_direct_submissions() {
        let mips = UploadedMips::new();
        assert_eq!(mips.landed_at(0), None);
        assert_eq!(mips.landed_at(100), None);

        // First direct upload (partial: mips 3..N) on submission 100 is not
        // landed until finished >= 100, and does not count as sharpening.
        assert!(!mips.note_direct_at(3, 100, 99));
        assert_eq!(mips.landed_at(99), None);
        assert_eq!(mips.landed_at(100), Some(3));

        // Once submission 100 has finished (finished = 105), a sharpening
        // upload of mip 0 on submission 106 promotes 3 into `landed` so live
        // views stay clamped at mip 3 (never dropping back to None) until 106
        // finishes, and reports sharpening = true so slots remake after 106.
        assert!(mips.note_direct_at(0, 106, 105));
        assert_eq!(mips.landed_at(105), Some(3));
        assert_eq!(mips.landed_at(106), Some(0));

        // An earlier sharper in-flight direct upload is not pushed later by a
        // coarser direct upload submitted before it finishes.
        let mips2 = UploadedMips::new();
        assert!(!mips2.note_direct_at(0, 110, 109));
        assert!(!mips2.note_direct_at(3, 111, 109));
        assert_eq!(mips2.landed_at(109), None);
        assert_eq!(mips2.landed_at(110), Some(0));

        // Async copy-queue uploads land immediately upon fence completion and
        // report sharpening only when tightening an already-uploaded range.
        let mips3 = UploadedMips::new();
        assert!(!mips3.note_ahead(4));
        assert_eq!(mips3.landed_at(0), Some(4));
        assert!(!mips3.note_ahead(4));
        assert!(mips3.note_ahead(1));
        assert_eq!(mips3.landed_at(0), Some(1));
        assert!(mips3.note_direct_at(0, 50, 49));
        assert_eq!(mips3.landed_at(49), Some(1));
        assert_eq!(mips3.landed_at(50), Some(0));
    }

    #[cfg(windows)]
    #[test]
    fn committed_and_reserved_sampled_textures_register_as_fresh_unlike_targets() {
        if crate::host::host().is_none() {
            return;
        }
        let sampled_desc = ResourceDesc {
            dimension: 3, // TEXTURE2D
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 28, // R8G8B8A8_UNORM
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags: 0,
        };
        let (committed, _, _, _) =
            host_texture_in(&sampled_desc, 0, std::ptr::null(), false, true, false, &[])
                .expect("committed sampled texture");
        assert!(
            crate::pool::fresh(&committed),
            "committed sampled texture must register via pool::made_now for UTCL2 deferral"
        );

        let (reserved, _, _, _) =
            host_texture_in(&sampled_desc, 0, std::ptr::null(), true, true, false, &[])
                .expect("reserved sampled texture");
        assert!(
            crate::pool::fresh(&reserved),
            "reserved sampled texture must register via pool::made_now for UTCL2 deferral"
        );

        let target_desc = ResourceDesc { flags: 1 /* TARGET */, ..sampled_desc };
        let (target, _, _, _) =
            host_texture_in(&target_desc, 0, std::ptr::null(), false, true, false, &[])
                .expect("committed render target");
        assert!(
            !crate::pool::fresh(&target),
            "render targets must not defer descriptor publication"
        );
    }

    #[cfg(windows)]
    #[test]
    fn block_fates_skips_stuck_draining_blocks_so_fresh_blocks_drain() {
        use crate::pool::{BLOCK, Standing};
        let block = |out: u64, draining: bool, stuck: bool| {
            Some(Standing {
                out,
                leaving: 0,
                draining,
                stuck,
            })
        };
        let blocks = vec![
            block(2 << 20, true, true),   // stuck draining: must rotate out
            block(8 << 20, false, false), // healthy sparse: should become WaitedOut
            block(16 << 20, false, false),
        ];
        let idle_in = vec![0, 0, 0];
        let (fates, back) = block_fates(&blocks, &idle_in, BLOCK);
        assert_eq!(back, 0);
        assert_eq!(fates[0], Fate::Kept, "stuck draining block must not lock a WaitedOut slot");
        assert_eq!(fates[1], Fate::WaitedOut);
        assert_eq!(fates[2], Fate::Kept);
    }

    #[cfg(windows)]
    #[test]
    fn room_percent_tightens_under_hwrt_unless_overridden() {
        let budget_20g = 18_814u64 << 20;
        let budget_12g = 11_200u64 << 20;
        assert_eq!(room_percent_for_mode(None, budget_20g, false), 90);
        assert_eq!(room_cap_percent_for_mode(None, budget_20g, false), 94);
        assert_eq!(room_percent_for_mode(None, budget_20g, true), 86);
        assert_eq!(room_cap_percent_for_mode(None, budget_20g, true), 90);
        // <= 12 GiB stays at 86 / 92 regardless of HWRT.
        assert_eq!(room_percent_for_mode(None, budget_12g, true), 86);
        assert_eq!(room_cap_percent_for_mode(None, budget_12g, true), 92);
        // Explicit override always wins.
        assert_eq!(room_percent_for_mode(Some(80), budget_20g, true), 80);
        assert_eq!(room_cap_percent_for_mode(Some(88), budget_20g, true), 88);
    }
}
