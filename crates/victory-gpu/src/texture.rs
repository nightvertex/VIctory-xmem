//! Texture contents the title writes itself (decision 0007, "Texture
//! memory"): streamed pages, layout-library copies, movie frames, glyph
//! atlases. Such a texture lives in console memory in its tiled layout;
//! before a submission samples its host copy, the memory is detiled into a
//! staging buffer when its content changed, and the staging buffer is
//! copied into the host texture.
//!
//! "Changed" means a page of the memory was written since the last detiling
//! ([`crate::watch`]), in write-watched memory; in physical-page views,
//! which cannot be watched, a content hash of the whole memory at every
//! submission that samples it.
//!
//! shortcut: a change detiles the whole texture, not the pages written.
//! Only textures read through descriptor tables are brought up to date
//! (directly indexed views are not known per draw); plane 0 is uploaded
//! (every mip and array slice), depth and stencil planes are not.

pub(crate) mod action_memory;
pub(crate) mod ahead;
pub(crate) mod early;
pub(crate) mod ledger;
pub(crate) mod pass;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R9G9B9E5_SHAREDEXP, DXGI_FORMAT_R32_SINT, DXGI_FORMAT_R32_UINT,
};
use windows::core::Interface;

use crate::host::{HostList, host};
use crate::object::This;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A texture's upload state: the staging buffer laid out as the host
/// texture's subresources, and what was last detiled.
pub(crate) struct Staging {
    /// A buffer of its own, or the block [`Staging::piece`] is part of.
    buffer: ID3D12Resource,
    /// Where in `buffer` it begins (the footprints count from there).
    base: u64,
    /// Back in the pool with the last list that names it.
    _piece: Option<crate::pool::StagingPiece>,
    data: *mut u8,
    from_recheck: std::sync::atomic::AtomicBool,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    layout: victory_formats::texture::Layout,
    /// Mips per array slice, of the title's texture.
    mips: u32,
    /// The first of them that is read and uploaded
    /// (`crate::resource::held_only`), the one the host copy begins at, the
    /// sharpest title mip whose bytes are fully mapped (for `partly` uploads),
    /// and the bytes of title memory read.
    first: u32,
    level0: u32,
    /// Mapping-based sharpest valid mip floor (`first_whole_level` / `partly_shown`),
    /// combined on each detile with [`first_nonzero_mip`] to compute [`Self::valid_first`].
    pub(crate) partly_first: std::sync::atomic::AtomicU32,
    pub(crate) valid_first: std::sync::atomic::AtomicU32,
    read: usize,
    /// Which host copy it uploads into, and what that is told to hold.
    serial: u64,
    holds: Arc<crate::resource::Holds>,
    /// Made by the pass over textures picked by index, for one upload
    /// ([`once`]): read when the list is submitted (or before, by the pass
    /// itself: [`early`]), and never looked at again.
    once: std::sync::atomic::AtomicBool,
    /// The staging buffer's bytes (counted in `STAGED` while it lives).
    bytes: u64,
    shape: [u32; 4],
    memory: *const u8,
    last: Mutex<Last>,
    /// Whether the staging buffer was detiled since a list's prelude last
    /// uploaded it, and whether one has uploaded it at all: a list's prelude
    /// records `CopyTextureRegion` at submission time (after `refresh()`)
    /// only when `!uploaded || dirty`.
    dirty: std::sync::atomic::AtomicBool,
    dirty_levels: std::sync::atomic::AtomicU32,
    uploaded: std::sync::atomic::AtomicBool,
    /// True only once at least one valid detile has written into this staging
    /// buffer: guards both `ahead` and `PreludeUpload` against publishing
    /// uninitialized or recycled staging memory when `refresh_timed` defers
    /// (all-zero partial memory or concurrent DirectStorage write).
    pub(crate) staged: std::sync::atomic::AtomicBool,
    /// When a list last recorded a use of it (`crate::host::moment`).
    used: std::sync::atomic::AtomicU64,
    /// How many bytes of the texture's memory were mapped when a list last
    /// recorded an upload of it (0: not asked).
    expected: std::sync::atomic::AtomicU64,
}

/// What a texture's staging buffer holds: the hash of the memory detiled
/// (memory not watched), or the write-watch asking it was detiled after.
#[derive(Default)]
struct Last {
    hash: Option<Digest>,
    /// The fingerprint of the bytes `hash` is of ([`print_of`]); 0: none.
    print: u64,
    /// Small coarsest-mip / tail content key for stand-in identity verification.
    tail: Option<crate::resource::TailKey>,
    asked: u64,
    /// The frame a partly mapped texture was last read in.
    partial: Option<u64>,
    /// Last `valid_first` computed by `refresh_levels`, so repeated no-op polls
    /// after `upload()` resets `Staging::valid_first` do not double-count
    /// `SHARP_MIP_ZERO_CLAMPED`.
    valid_first: u32,
    levels: Vec<Level>,
}

enum Levels {
    Done(usize),
    Whole,
}

#[derive(Default, Clone, Copy)]
struct Level {
    version: u64,
    hash: Option<Digest>,
    checked: u64,
    blind: bool,
    /// Whether this level's bytes in title memory were all zeros when last
    /// inspected; lets `refresh_levels` know whether cached clean coarser
    /// levels hold non-zero data without re-copying them from title memory.
    blank: bool,
}

pub(crate) fn version_counts() -> [u64; 4] {
    VERSION_COUNTS
        .each_ref()
        .map(|n| n.load(std::sync::atomic::Ordering::Relaxed))
}

static VERSION_COUNTS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Frames between two hashes of a guarded texture nothing told a write of:
/// the audit of the guards. No run has found a change by it (the play logs
/// and the bench count them: `texture_unguarded_changes`, "audit misses").
const AUDIT_FRAMES: u64 = 120;

// SAFETY: the staging mapping is written only by a refresh, under `last`'s
// lock (at submission, by the uploads ahead, or by the pass that reads its
// uploads before its list is submitted, `early`); the title memory is only
// read.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

const STAGING_SHARDS: usize = 16;

type StagingMap = HashMap<usize, Arc<Staging>>;

/// Sharded by resource pointer so concurrent `staging()` readers never
/// serialize against each other or unrelated `unstage`/`forget`/`let_go_idle`
/// removals.
static STAGING: [std::sync::RwLock<Option<StagingMap>>; STAGING_SHARDS] =
    [const { std::sync::RwLock::new(None) }; STAGING_SHARDS];

#[inline]
fn staging_shard(resource: usize) -> &'static std::sync::RwLock<Option<StagingMap>> {
    let idx = ((resource >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60) as usize;
    &STAGING[idx]
}

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first.
struct Through {
    source: usize,
    buffer: Option<ID3D12Resource>,
    bytes: u64,
    used: std::sync::atomic::AtomicU64,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

fn reinterprets(written: DXGI_FORMAT, read: DXGI_FORMAT) -> bool {
    let integer = |f: DXGI_FORMAT| f == DXGI_FORMAT_R32_UINT || f == DXGI_FORMAT_R32_SINT;
    let shared = |f: DXGI_FORMAT| f == DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
    (integer(written) && shared(read)) || (shared(written) && integer(read))
}

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The copy buffers of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<HashMap<usize, Arc<Through>>>> = Mutex::new(None);

/// Retires idle alias copy buffers ([`THROUGH`]) not used for 10 s and 60 frames.
pub(crate) fn trim_through() {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_MS: u64 = 10_000;
    let gone: Vec<Arc<Through>> = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = map.as_mut() else { return };
        let idle: Vec<usize> = map
            .iter()
            .filter(|(_, t)| {
                t.buffer.is_some()
                    && Arc::strong_count(t) == 1
                    && crate::host::long_ago(t.used.load(Relaxed), IDLE_MS, 60)
            })
            .map(|(&placed, _)| placed)
            .collect();
        idle.iter().filter_map(|placed| map.remove(placed)).collect()
    };
    if !gone.is_empty() {
        let freed_mb: u64 = gone.iter().map(|t| t.bytes).sum::<u64>() >> 20;
        tracing::info!(
            count = gone.len(),
            freed_mb,
            "alias copy buffers: idle buffers returned"
        );
        for through in gone {
            crate::host::retire(through);
        }
    }
}

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are.
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    // (All of its levels: mark as GPU copy target so pool eviction never detaches it.)
    let Some(to_copy) = crate::resource::copy_target(placed) else {
        return false;
    };
    let to = &to_copy.texture;
    let Some(from) = crate::resource::host_resource(source) else {
        return false;
    };
    let Some(host) = host() else { return false };
    let through = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        match map.get(&(placed as usize)) {
            Some(through) if through.source == from.as_raw() as usize => through.clone(),
            _ => {
                // SAFETY: live textures.
                let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
                // Levels times layers (a volume's slices are one part).
                let count = |d: &D3D12_RESOURCE_DESC| {
                    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                        1
                    } else {
                        u32::from(d.DepthOrArraySize)
                    };
                    u32::from(d.MipLevels) * layers
                };
                let parts = count(&of_from);
                if parts == 0 || parts > ALIAS_PARTS || parts != count(&of_to) {
                    return false;
                }
                let mut rows = [(); 2]
                    .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
                let mut bytes = [0u64; 2];
                // SAFETY: plain queries; the out pointers are ours and
                // hold `parts` layouts each.
                unsafe {
                    host.device.GetCopyableFootprints(
                        &of_from,
                        0,
                        parts,
                        0,
                        Some(rows[0].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[0]),
                    );
                    host.device.GetCopyableFootprints(
                        &of_to,
                        0,
                        parts,
                        0,
                        Some(rows[1].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[1]),
                    );
                }
                let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                    let (fa, fb) = (a.Footprint, b.Footprint);
                    a.Offset == b.Offset
                        && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                            == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
                });
                if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                    return false;
                }
                let buffer = if reinterprets(of_from.Format, of_to.Format) {
                    None
                } else {
                    let Some(buffer) = host.uav_buffer(bytes[0]) else {
                        return false;
                    };
                    crate::host::name(&buffer, || {
                        format!(
                            "alias copy {}x{} f{} to f{}",
                            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                        )
                    });
                    Some(buffer)
                };
                tracing::info!(
                    view = ?placed,
                    texture = ?source,
                    width = of_from.Width,
                    height = of_from.Height,
                    parts,
                    written_as = of_from.Format.0,
                    read_as = of_to.Format.0,
                    direct = buffer.is_none(),
                    "a view placed in the memory of a texture the host writes, in another format: read from that texture by a copy on the host"
                );
                let [of_written, of_read] = rows;
                let through = Arc::new(Through {
                    source: from.as_raw() as usize,
                    bytes: if buffer.is_some() { bytes[0] } else { 0 },
                    used: std::sync::atomic::AtomicU64::new(crate::host::moment()),
                    buffer,
                    parts: of_written.into_iter().zip(of_read).collect(),
                });
                map.insert(placed as usize, through.clone());
                through
            }
        }
    };
    through
        .used
        .store(crate::host::moment(), std::sync::atomic::Ordering::Relaxed);
    list.first_use(placed as usize);
    let new_source = list.alias_source_changed(to, from);
    // The source's first use in the list records nothing (its prelude
    // brings it to the state); a use in another way since the last copy
    // shows as a change of state.
    let before = list
        .transition(source, COPY_SOURCE)
        .map(|(texture, before)| {
            let state = crate::host::legal_state(texture, COPY_SOURCE);
            let barrier = crate::host::transition(
                texture,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATES(state as i32),
            );
            // SAFETY: an open list and a live texture.
            unsafe { list.list.ResourceBarrier(&[barrier]) };
            before
        });
    if !new_source && before.is_none() {
        return true;
    }
    #[cfg(feature = "diagnostics")]
    let _port = crate::host::rtstamps::port(|| &list.list, "port: alias copy");
    crate::list::ensure_state(list, placed, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("alias copy of {source:?} into {placed:?}"));
    let Some(buffer) = &through.buffer else {
        unsafe {
            for index in 0..through.parts.len() {
                list.list
                    .CopyTextureRegion(&part(to, index), 0, 0, 0, &part(from, index), None);
            }
        }
        list.ran(crate::waits::COPIES);
        restore(list, source, before);
        list.note_gpu_written(placed, None);
        return true;
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, common, written)]);
        for (index, (of_written, _)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, written, read)]);
        for (index, (_, of_read)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, read, common)]);
    }
    list.ran(crate::waits::COPIES);
    list.keep(buffer);
    crate::host::HOST_BARRIERS[1].fetch_add(3, std::sync::atomic::Ordering::Relaxed);
    restore(list, source, before);
    list.note_gpu_written(placed, None);
    true
}

/// A level and layer of a title texture the host copied into and the same
/// level and layer of the texture of a view placed over it, each with its
/// rows in the buffer [`twin_copy`] copies through: (written subresource,
/// its rows, view subresource, its rows).
type TwinPart = (
    u32,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    u32,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
);

/// The buffer [`twin_copy`] copies through, with the two host copies it was
/// made for (their addresses) and every level and layer of the view's.
struct Twin {
    from: usize,
    to: usize,
    buffer: ID3D12Resource,
    parts: Vec<TwinPart>,
}

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Twin {}
// SAFETY: as above.
unsafe impl Sync for Twin {}

/// The copy buffers of [`twin_copy`], by the placed view's texture.
static TWINS: Mutex<Option<HashMap<usize, Arc<Twin>>>> = Mutex::new(None);

/// `list` has just copied into subresource `source_sub` (`None`: every one)
/// of title texture `source`: the same goes into `placed`, the texture of a
/// view of `levels` levels the title placed over it, laid out alike
/// (`crate::resource::placed_twins`, `VICTORY_PLACED_COPIED`), through a
/// buffer, since the two may be of two block formats. The first time, and
/// whenever either host copy is another than the one the buffer was made
/// for, every level of `placed` is copied, made whole first: it was filled
/// from title memory, which the copy never reached. `placed` then counts as
/// written by the host ([`host_written_view`]): no upload from title memory
/// goes over it. False if nothing was recorded.
pub(crate) fn twin_copy(
    list: &HostList,
    placed: This,
    levels: u32,
    source: This,
    source_sub: Option<u32>,
) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let first = !host_wrote(placed as usize);
    if first {
        crate::resource::want_level(placed, 0);
    }
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    let Some(host) = host() else { return false };
    let (to_key, from_key) = (to.as_raw() as usize, from.as_raw() as usize);
    let kept = {
        let map = TWINS.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref()
            .and_then(|map| map.get(&(placed as usize)))
            .filter(|twin| twin.from == from_key && twin.to == to_key)
            .cloned()
    };
    let (twin, made) = match kept {
        Some(twin) => (twin, false),
        None => {
            let Some(twin) = twin_parts(host, placed, source, from, to, levels) else {
                return false;
            };
            let twin = Arc::new(twin);
            TWINS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(HashMap::new)
                .insert(placed as usize, twin.clone());
            (twin, true)
        }
    };
    let parts: Vec<&TwinPart> = match source_sub {
        Some(sub) if !first && !made => match twin.parts.iter().find(|part| part.0 == sub) {
            Some(part) => vec![part],
            // A level the view does not show.
            None => return false,
        },
        _ => twin.parts.iter().collect(),
    };
    crate::list::ensure_state(list, source, COPY_SOURCE);
    crate::list::ensure_state(list, placed, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&twin.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "twin copy of {source:?} subresource {source_sub:?} into {placed:?} ({} parts)",
            parts.len()
        )
    });
    // SAFETY: an open list and live resources in the states set above; the
    // buffer holds every part's rows and rests in the common state between
    // copies, as in `alias`.
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, common, written)]);
        for &&(from_sub, ref of_written, _, _) in &parts {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, from_sub), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, written, read)]);
        for &&(_, _, to_sub, ref of_read) in &parts {
            list.list
                .CopyTextureRegion(&part(to, to_sub), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, read, common)]);
    }
    list.ran(crate::waits::COPIES);
    list.keep(&twin.buffer);
    host_written_view(placed);
    // The slots that show the view are made again once the copy has run:
    // its host copy may be a new one, made whole above.
    if made && let Some((at, _)) = crate::resource::texture_memory(placed) {
        crate::descriptor::host::levels_changed_after(at as u64);
    }
    true
}

/// The parts and the buffer of [`twin_copy`] for host copies `from` (of
/// title texture `source`) and `to` (of `placed`, a view of `levels`
/// levels): the same dimension and layers, `to` whole and of no more levels
/// than `from`, and each pair of parts laid out alike. `None` if not.
fn twin_parts(
    host: &crate::host::Host,
    placed: This,
    source: This,
    from: &ID3D12Resource,
    to: &ID3D12Resource,
    levels: u32,
) -> Option<Twin> {
    // SAFETY: live textures.
    let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
    // (A volume's slices are one part.)
    let layers = |d: &D3D12_RESOURCE_DESC| {
        if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            1
        } else {
            u32::from(d.DepthOrArraySize)
        }
    };
    let (from_levels, to_levels) = (u32::from(of_from.MipLevels), u32::from(of_to.MipLevels));
    let parts = to_levels * layers(&of_to);
    if of_from.Dimension != of_to.Dimension
        || layers(&of_from) != layers(&of_to)
        || to_levels != levels
        || to_levels > from_levels
        || parts == 0
        || parts > ALIAS_PARTS
    {
        return None;
    }
    // Each pair laid out apart, at the placement alignment, so the two
    // chains need not line up as wholes.
    let mut pairs = Vec::with_capacity(parts as usize);
    let mut offset = 0u64;
    for layer in 0..layers(&of_to) {
        for level in 0..to_levels {
            let (from_sub, to_sub) = (layer * from_levels + level, layer * to_levels + level);
            let mut rows = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
            let mut bytes = [0u64; 2];
            // SAFETY: plain queries; the out pointers are ours and hold one
            // layout each.
            unsafe {
                host.device.GetCopyableFootprints(
                    &of_from,
                    from_sub,
                    1,
                    0,
                    Some(&mut rows[0]),
                    None,
                    None,
                    Some(&mut bytes[0]),
                );
                host.device.GetCopyableFootprints(
                    &of_to,
                    to_sub,
                    1,
                    0,
                    Some(&mut rows[1]),
                    None,
                    None,
                    Some(&mut bytes[1]),
                );
            }
            let (fa, fb) = (rows[0].Footprint, rows[1].Footprint);
            if bytes[0] == 0
                || bytes[0] != bytes[1]
                || (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                    != (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
            {
                return None;
            }
            rows[0].Offset = offset;
            rows[1].Offset = offset;
            pairs.push((from_sub, rows[0], to_sub, rows[1]));
            offset = offset
                .checked_add(bytes[0])?
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
        }
    }
    let buffer = host.uav_buffer(offset)?;
    crate::host::name(&buffer, || {
        format!(
            "twin copy {}x{} f{} to f{}",
            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
        )
    });
    tracing::info!(
        view = ?placed,
        texture = ?source,
        width = of_from.Width,
        height = of_from.Height,
        parts,
        written_levels = from_levels,
        written_as = of_from.Format.0,
        read_as = of_to.Format.0,
        "a view placed over a texture the host copies into: the copies go into its texture too (VICTORY_PLACED_COPIED)"
    );
    Some(Twin {
        from: from.as_raw() as usize,
        to: to.as_raw() as usize,
        buffer,
        parts: pairs,
    })
}

fn restore(list: &HostList, source: This, before: Option<u32>) {
    const TARGET_OR_UNORDERED: u32 = 0x4 | 0x8;
    if let Some(before) = before
        && before & TARGET_OR_UNORDERED != 0
    {
        crate::list::ensure_state(list, source, before);
    }
}

fn cost_profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_COSTS").is_some_and(|v| v == "1"))
}

thread_local! {
    static COST: std::cell::Cell<Option<[u64; 4]>> = const { std::cell::Cell::new(None) };
    static READ_PROFILE: std::cell::Cell<[u64; 6]> = const { std::cell::Cell::new([0; 6]) };
}

#[cfg(feature = "diagnostics")]
pub(crate) struct ReadProfile(u64, usize, usize);

#[cfg(feature = "diagnostics")]
pub(crate) fn read_profile(src: usize, len: usize) -> Option<ReadProfile> {
    if len < 64 << 10 || !cost_profile() || !COST.with(|c| c.get().is_some()) {
        return None;
    }
    let pages = crate::um::card_pages(src, len);
    let class = if pages == 0 {
        0
    } else if crate::um::dedicated_vram(src, len) {
        2
    } else {
        1
    };
    let (u, k) = crate::copystat::thread_times();
    Some(ReadProfile(u + k, class, len))
}

#[cfg(feature = "diagnostics")]
impl Drop for ReadProfile {
    fn drop(&mut self) {
        let (u, k) = crate::copystat::thread_times();
        READ_PROFILE.with(|c| {
            let mut v = c.get();
            v[self.1] += self.2 as u64;
            v[self.1 + 3] += (u + k).saturating_sub(self.0);
            c.set(v);
        });
    }
}

pub(crate) struct Cost(usize, Option<crate::clock::Instant>);

pub(crate) fn cost(n: usize) -> Cost {
    Cost(
        n,
        (cost_profile() && COST.with(|v| v.get().is_some())).then(crate::clock::Instant::now),
    )
}

impl Drop for Cost {
    fn drop(&mut self) {
        if let Some(at) = self.1.as_ref() {
            let us = at.elapsed().as_micros() as u64;
            COST.with(|v| {
                v.set(v.get().map(|mut c| {
                    c[self.0] += us;
                    c
                }))
            });
        }
    }
}

/// Since the last frame-rate line, of texture refreshes on every thread, in
/// microseconds: waiting for the texture's own lock (another thread is
/// refreshing the same texture), asking the write watch and the guards,
/// and the refreshes in all.
///
/// While the world streams in, the frame line's "textures" is seconds a
/// frame in some runs and tenths in others for the same megabytes (2,566
/// ms for 110 MB in run 93, 314 ms for 132 MB in run 91; before these
/// counters, runs 81, 83, 85 and 94 each had lines of 1.5-2.9 s), and the
/// submitting thread is not running while it lasts (run 93: 240-310 ms of
/// its own time a frame beside 1,100-1,800 ms of "textures"): it waits.
/// These say for what.
pub(crate) static REFRESH_WAITS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// `f`'s result, its time added to [`REFRESH_WAITS`]' place `slot`.
fn waited<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = crate::clock::Instant::now();
    let out = f();
    REFRESH_WAITS[slot].fetch_add(
        started.elapsed().as_micros() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    out
}

thread_local! {
    /// Room to read a texture's memory into: one buffer per submitting
    /// thread. Each texture kept its own, a second copy in memory of every
    /// write-watched or partly mapped texture ever sampled, for the run.
    static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Calls `f` with `size` bytes of this thread's read buffer (their
/// contents are whatever the last texture left).
fn with_read<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    const LOCAL: usize = 64 << 10;
    if size <= LOCAL {
        return READ.with(|read| {
            let mut read = read.borrow_mut();
            if read.len() < size {
                read.resize(LOCAL, 0);
            }
            f(&mut read[..size])
        });
    }
    type Pair = std::sync::Mutex<[Option<Box<[u8]>>; 2]>;
    static BINS: [Pair; 8] = [const { Pair::new([None, None]) }; 8];
    if size > 16 << 20 {
        return f(&mut vec![0; size]);
    }
    let width = size.next_power_of_two();
    let bin = &BINS[(width.ilog2() - 17) as usize];
    let available = bin
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter_mut()
        .find_map(Option::take);
    let mut block = available.unwrap_or_else(|| vec![0; width].into_boxed_slice());
    let result = f(&mut block[..size]);
    let mut pair = bin.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = pair.iter_mut().find(|s| s.is_none()) {
        *slot = Some(block);
    }
    result
}

/// Calls `f` with the `size` bytes of title memory at `memory`, read
/// through the kernel into this thread's read buffer; pages that are not
/// there read as zeros. The bytes are those a read in place would see.
fn with_title<R>(memory: *const u8, size: usize, f: impl FnOnce(&[u8]) -> R) -> R {
    with_read(size, |read| {
        crate::host::copy_mapped(read.as_mut_ptr(), memory, size, false);
        f(read)
    })
}

/// Staging buffers alive (also those only a list still holds) and their
/// bytes.
static STAGED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The bytes of staging buffers alive ([`crate::residency`]).
pub(crate) fn live_staging_bytes() -> u64 {
    STAGED[1].load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Staging {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        STAGED[0].fetch_sub(1, Relaxed);
        STAGED[1].fetch_sub(self.bytes, Relaxed);
    }
}

/// For the memory line: staging buffers alive, their bytes, and how many
/// of them their texture still has (the others wait for a list's reset).
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let kept: u64 = STAGING
        .iter()
        .map(|shard| {
            shard
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(0, |map| map.len() as u64)
        })
        .sum();
    [STAGED[0].load(Relaxed), STAGED[1].load(Relaxed), kept]
}

/// Staging buffers let go as idle since the start, and their bytes.
static LET_GO: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// For the memory line: staging buffers let go as idle, and their bytes.
#[cfg(feature = "diagnostics")]
pub(crate) fn let_go() -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [LET_GO[0].load(Relaxed), LET_GO[1].load(Relaxed)]
}

/// Lets go of the staging buffers no list recorded a use of for `IDLE_MS`
/// and `IDLE_FRAMES` frames and no list holds: a staging buffer is system memory the size of its
/// texture, kept so that an unchanged texture is not uploaded again, and
/// those of textures no longer sampled were kept for the run (2,246 of
/// them, 2.1 GB, at the end of run 24). The next list that samples such a
/// texture makes a staging buffer anew, detiles and uploads once more.
/// Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let idle_ms = crate::host::ram_idle_ms(crate::host::available_physical_ram());
    // A list that recorded an upload or a check holds the staging until it
    // is reset: one only the table holds is named by no list, recorded or
    // running. Sweep one shard at a time and retire dropped buffers after
    // releasing each shard's lock so the sweep never needs a GPU settle or
    // stalls unrelated staging lookups.
    let mut gone = Vec::new();
    for shard in &STAGING {
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
        let Some(map) = guard.as_mut() else {
            continue;
        };
        if map.is_empty() {
            continue;
        }
        map.retain(|_, s| {
            let keep = Arc::strong_count(s) > 1
                || !crate::host::long_ago(s.used.load(Relaxed), idle_ms, IDLE_FRAMES);
            if !keep {
                gone.push(Arc::clone(s));
            }
            keep
        });
    }
    if gone.is_empty() {
        return;
    }
    let (mut went, mut bytes) = (0u64, 0u64);
    for s in gone {
        LET_GO[0].fetch_add(1, Relaxed);
        LET_GO[1].fetch_add(s.bytes, Relaxed);
        went += 1;
        bytes += s.bytes;
        crate::host::retire(s);
    }
    if went > 0 {
        crate::host::trail(|| {
            format!(
                "sweep: {went} staging buffers of textures let go ({} KiB), held by no list",
                bytes >> 10
            )
        });
    }
}

/// Textures the host GPU wrote by a copy or resolve: their contents are on
/// the host, not in title memory, which stays as it was.
static HOST_WRITTEN: Mutex<Option<std::collections::HashSet<usize>>> = Mutex::new(None);

/// A host copy or resolve writes `resource`.
pub(crate) fn host_written(resource: This) {
    let new = {
        let mut set = HOST_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        set.get_or_insert_with(Default::default)
            .insert(resource as usize)
    };
    // Diagnostics (run 177): where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe {
            std::ptr::from_ref(&desc)
                .cast::<[u32; 14]>()
                .read_unaligned()
        };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    at as u64,
                    (
                        bytes,
                        words[4],
                        words[6],
                        words[7],
                        words[8],
                        resource as usize,
                    ),
                );
        }
    }
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so once if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is filled from title
/// memory, which the copy never reached: the copied texels are on the
/// card in the other texture, where no shader that reads this view finds
/// them.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::warn!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "HERO LEAD: a placed texture view lies in the memory of a texture the host copied into: it is filled from title memory, which the copy never reached"
            );
        }
    }
}

/// `view`, the texture of a view the title placed over a texture the host
/// copied into, holds that texture's levels now ([`twin_copy`]): it counts
/// as written by the host ([`host_wrote`]), so nothing fills it from title
/// memory again. Not entered by address ([`HOST_WRITTEN_AT`]): the texture
/// at that address the title copies into stays the one the views placed
/// there read.
pub(crate) fn host_written_view(view: This) {
    let mut set = HOST_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    set.get_or_insert_with(Default::default)
        .insert(view as usize);
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory.
pub(crate) fn host_wrote(resource: usize) -> bool {
    HOST_WRITTEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(&resource))
}

/// One-lock snapshot of all resources the host GPU wrote (`HOST_WRITTEN`), for
/// background sweeps (`move_out`, `shrink_held`) so they do not lock
/// `HOST_WRITTEN` per texture across tens of thousands of members.
pub(crate) fn host_written_snapshot() -> std::collections::HashSet<usize> {
    HOST_WRITTEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned()
        .unwrap_or_default()
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    let removed = {
        let mut map = staging_shard(resource)
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.as_mut().and_then(|m| m.remove(&resource))
    };
    if let Some(s) = removed {
        crate::host::retire(s);
    }
    let mut set = HOST_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let written = set.as_mut().is_some_and(|set| set.remove(&resource));
    // Its memory may be given to other textures now (run 177: most of the
    // "HERO LEAD" lines were views in memory a released texture had held).
    if written {
        HOST_WRITTEN_AT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, d| d.5 != resource);
    }
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(through) = through.as_mut() {
        through.remove(&resource);
    }
    drop(through);
    let mut twins = TWINS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(twins) = twins.as_mut() {
        twins.remove(&resource);
    }
}

/// Whether `resource`'s host copy takes its contents from title memory:
/// a texture the host GPU does not render to or write.
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// Registers, once per list, `resource`'s staging buffer so that at submission
/// time its memory is refreshed and, if changed (or never uploaded), copied
/// into its host texture on the list's prelude command list.
pub(crate) fn upload(list: &HostList, resource: This, _texture: &ID3D12Resource) {
    upload_from(list, resource, 0);
}

thread_local! {
    /// The thread records uploads for a draw that bakes from them.
    pub(crate) static BAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The thread records the upload of a texture picked by index, of which
    /// that many bytes were found mapped just now (`u64::MAX`: not asked).
    pub(crate) static PICKING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// Sharpest fully mapped title mip level for the current `PICKING` upload
    /// (`0`: all levels from `first` onward are valid).
    pub(crate) static PICKING_VALID_FIRST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A 128-bit digest of `bytes`, to tell a texture's memory changed.
/// (Not a cryptographic one, which took 0.27 ms a megabyte, four times the
/// detiling it was to spare; nobody makes up textures to collide.)
/// The digest depends on the CPU feature tier selected at runtime (in-memory change detection only).
pub(crate) fn digest(bytes: &[u8]) -> Digest {
    digest_and_zero(bytes).0
}

fn digest_and_zero(bytes: &[u8]) -> (Digest, bool) {
    let _cost = cost(2);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("vaes")
            && std::arch::is_x86_feature_detected!("aes")
        {
            return unsafe { digest_and_zero_vaes512(bytes) };
        }
        if std::arch::is_x86_feature_detected!("aes")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            return unsafe { digest_and_zero_aesni(bytes) };
        }
    }
    digest_and_zero_scalar(bytes)
}

#[cfg(target_arch = "x86_64")]
const DIGEST_SEEDS: [[u64; 8]; 4] = [
    [
        0xc2b2_ae3d_27d4_eb4f,
        0x9e37_79b9_7f4a_7c15,
        0xeb44_acca_b455_d165,
        0x1d8e_4e27_c47d_124f,
        0x5899_65cc_7537_4cc3,
        0x8ebc_6af0_9c88_c6e3,
        0xe703_7ed1_a0b4_28db,
        0xa076_1d64_78bd_642f,
    ],
    [
        0x3f84_d5b5_b547_0917,
        0xc0ac_29b7_c97c_50dd,
        0xbe54_66cf_34e9_0c6c,
        0x4528_21e6_38d0_1377,
        0x082e_fa98_ec4e_6c89,
        0xa409_3822_299f_31d0,
        0x1319_8a2e_0370_7344,
        0x243f_6a88_85a3_08d3,
    ],
    [
        0x6369_20d8_7157_4e69,
        0x0801_f2e2_858e_fc16,
        0x24a1_9947_b391_6cf7,
        0xba7c_9045_f12c_7f99,
        0xb8e1_afed_6a26_7e96,
        0x2ffd_72db_d01a_dfb7,
        0xd131_0ba6_98df_b5ac,
        0x9216_d5d9_8979_fb1b,
    ],
    [
        0x8e79_dcb0_603a_180e,
        0xca41_7918_b8db_38ef,
        0xc5d1_b023_2860_85f0,
        0x9c30_d539_2af2_6013,
        0x7b54_a41d_c25a_59b5,
        0x718b_cd58_8215_4aee,
        0x0d95_748f_728e_b658,
        0xa458_fea3_f493_3d7e,
    ],
];

#[cfg(target_arch = "x86_64")]
#[allow(clippy::incompatible_msrv)]
#[target_feature(enable = "avx512f,vaes,aes")]
unsafe fn digest_and_zero_vaes512(bytes: &[u8]) -> (Digest, bool) {
    use std::arch::x86_64::*;

    unsafe {
        let mut v0 = _mm512_loadu_si512(DIGEST_SEEDS[0].as_ptr().cast());
        let mut v1 = _mm512_loadu_si512(DIGEST_SEEDS[1].as_ptr().cast());
        let mut v2 = _mm512_loadu_si512(DIGEST_SEEDS[2].as_ptr().cast());
        let mut v3 = _mm512_loadu_si512(DIGEST_SEEDS[3].as_ptr().cast());
        let mut or0 = _mm512_setzero_si512();
        let mut or1 = _mm512_setzero_si512();

        let mut ptr = bytes.as_ptr();
        let mut rem = bytes.len();
        while rem >= 256 {
            let d0 = _mm512_loadu_si512(ptr.cast());
            let d1 = _mm512_loadu_si512(ptr.add(64).cast());
            let d2 = _mm512_loadu_si512(ptr.add(128).cast());
            let d3 = _mm512_loadu_si512(ptr.add(192).cast());
            or0 = _mm512_or_si512(or0, _mm512_or_si512(d0, d1));
            or1 = _mm512_or_si512(or1, _mm512_or_si512(d2, d3));
            v0 = _mm512_aesenc_epi128(v0, d0);
            v1 = _mm512_aesenc_epi128(v1, d1);
            v2 = _mm512_aesenc_epi128(v2, d2);
            v3 = _mm512_aesenc_epi128(v3, d3);
            ptr = ptr.add(256);
            rem -= 256;
        }
        while rem >= 64 {
            let d = _mm512_loadu_si512(ptr.cast());
            or0 = _mm512_or_si512(or0, d);
            v0 = _mm512_aesenc_epi128(v0, d);
            ptr = ptr.add(64);
            rem -= 64;
        }
        if rem > 0 {
            let mut tail = [0u8; 64];
            std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), rem);
            let dt = _mm512_loadu_si512(tail.as_ptr().cast());
            or1 = _mm512_or_si512(or1, dt);
            v3 = _mm512_aesenc_epi128(v3, dt);
        }

        let len_v = _mm512_set1_epi64(bytes.len() as i64);
        let mut s = _mm512_aesenc_epi128(v0, len_v);
        s = _mm512_aesenc_epi128(_mm512_aesenc_epi128(s, v1), len_v);
        s = _mm512_aesenc_epi128(_mm512_aesenc_epi128(s, v2), len_v);
        s = _mm512_aesenc_epi128(_mm512_aesenc_epi128(s, v3), len_v);

        let k = _mm_loadu_si128(DIGEST_SEEDS[0].as_ptr().cast());
        let mut out = _mm_aesenc_si128(_mm512_extracti32x4_epi32::<0>(s), k);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, _mm512_extracti32x4_epi32::<1>(s)), k);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, _mm512_extracti32x4_epi32::<2>(s)), k);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, _mm512_extracti32x4_epi32::<3>(s)), k);
        out = _mm_aesenc_si128(
            out,
            _mm_set_epi64x(bytes.len() as i64, DIGEST_SEEDS[0][0] as i64),
        );

        let mut buf = [0u8; 16];
        _mm_storeu_si128(buf.as_mut_ptr().cast(), out);
        let or_all = _mm512_or_si512(or0, or1);
        (
            Digest(u128::from_le_bytes(buf)),
            _mm512_test_epi64_mask(or_all, or_all) == 0,
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "aes,sse4.1")]
unsafe fn digest_and_zero_aesni(bytes: &[u8]) -> (Digest, bool) {
    use std::arch::x86_64::*;

    unsafe {
        let mut v0 = _mm_loadu_si128(DIGEST_SEEDS[0].as_ptr().cast());
        let mut v1 = _mm_loadu_si128(DIGEST_SEEDS[0][2..].as_ptr().cast());
        let mut v2 = _mm_loadu_si128(DIGEST_SEEDS[0][4..].as_ptr().cast());
        let mut v3 = _mm_loadu_si128(DIGEST_SEEDS[0][6..].as_ptr().cast());
        let mut or0 = _mm_setzero_si128();
        let mut or1 = _mm_setzero_si128();

        let mut ptr = bytes.as_ptr();
        let mut rem = bytes.len();
        while rem >= 64 {
            let d0 = _mm_loadu_si128(ptr.cast());
            let d1 = _mm_loadu_si128(ptr.add(16).cast());
            let d2 = _mm_loadu_si128(ptr.add(32).cast());
            let d3 = _mm_loadu_si128(ptr.add(48).cast());
            or0 = _mm_or_si128(or0, _mm_or_si128(d0, d1));
            or1 = _mm_or_si128(or1, _mm_or_si128(d2, d3));
            v0 = _mm_aesenc_si128(v0, d0);
            v1 = _mm_aesenc_si128(v1, d1);
            v2 = _mm_aesenc_si128(v2, d2);
            v3 = _mm_aesenc_si128(v3, d3);
            ptr = ptr.add(64);
            rem -= 64;
        }
        while rem >= 16 {
            let d = _mm_loadu_si128(ptr.cast());
            or0 = _mm_or_si128(or0, d);
            v0 = _mm_aesenc_si128(v0, d);
            ptr = ptr.add(16);
            rem -= 16;
        }
        if rem > 0 {
            let mut tail = [0u8; 16];
            std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), rem);
            let dt = _mm_loadu_si128(tail.as_ptr().cast());
            or1 = _mm_or_si128(or1, dt);
            v3 = _mm_aesenc_si128(v3, dt);
        }

        let len_v = _mm_set_epi64x(bytes.len() as i64, DIGEST_SEEDS[0][1] as i64);
        let k = _mm_loadu_si128(DIGEST_SEEDS[1].as_ptr().cast());
        let mut out = _mm_aesenc_si128(v0, len_v);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, v1), k);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, v2), len_v);
        out = _mm_aesenc_si128(_mm_aesenc_si128(out, v3), k);

        let mut buf = [0u8; 16];
        _mm_storeu_si128(buf.as_mut_ptr().cast(), out);
        let or_all = _mm_or_si128(or0, or1);
        (
            Digest(u128::from_le_bytes(buf)),
            _mm_testz_si128(or_all, or_all) != 0,
        )
    }
}

fn digest_and_zero_scalar(bytes: &[u8]) -> (Digest, bool) {
    const K: [u64; 8] = [
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
        0x1d8e_4e27_c47d_124f,
        0xeb44_acca_b455_d165,
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
    ];
    let fold = |a: u64, b: u64| {
        let p = u128::from(a) * u128::from(b);
        p as u64 ^ (p >> 64) as u64
    };
    let word = |b: &[u8]| {
        let mut w = [0; 8];
        w[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(w)
    };
    let mut lanes = [K[0], K[1], K[2], K[3]];
    let mut or_acc = 0u64;
    let mut step = |block: &[u8; 64]| {
        for (i, lane) in lanes.iter_mut().enumerate() {
            let a = word(&block[16 * i..16 * i + 8]);
            let b = word(&block[16 * i + 8..16 * i + 16]);
            or_acc |= a | b;
            // (What went in is added again: a product with a factor of zero
            // forgets neither the lane nor the block.)
            *lane = fold(a ^ K[4 + i], b ^ *lane)
                .wrapping_add(a.rotate_left(23) ^ lane.rotate_left(41))
                ^ b;
        }
    };
    let mut blocks = bytes.chunks_exact(64);
    for block in &mut blocks {
        step(block.try_into().unwrap_or(&[0; 64]));
    }
    let rest = blocks.remainder();
    let mut last = [0u8; 64];
    last[..rest.len()].copy_from_slice(rest);
    step(&last);
    let len = bytes.len() as u64;
    let low = fold(lanes[0] ^ K[1], lanes[1] ^ len) ^ fold(lanes[2] ^ K[3], lanes[3] ^ K[5]);
    let high = fold(lanes[0].rotate_left(32) ^ K[6], lanes[2] ^ len)
        ^ fold(lanes[1].rotate_left(32) ^ K[7], lanes[3] ^ K[2]);
    (
        Digest(u128::from(low) << 64 | u128::from(high)),
        or_acc == 0,
    )
}

/// See [`digest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digest(pub(crate) u128);

/// [`upload`] of the levels from `first` on, the ones a view shows: of a
/// texture the title placed there may be no memory of the larger ones, and
/// what lies there is another texture's. (After victory-amd 4436f8f1.)
pub(crate) fn upload_from(list: &HostList, resource: This, first: u32) {
    let host_written = HOST_WRITTEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(&(resource as usize)));
    // shortcut: a texture the host copied into keeps the host's contents
    // even if the title later writes its memory too. With
    // `VICTORY_KEEP_GPU_WRITTEN` (on) level by level: the levels copies
    // write keep them, the others still come from title memory, so the
    // upload is asked for while there is such a level among those from
    // `first` on, and what it leaves out is decided when the list is
    // submitted (`PreludeUpload::finish_refresh`).
    if host_written && !(keep_gpu_written() && title_levels_left(resource, first)) {
        return;
    }
    // Once a list for each first level; not again for one that the list's
    // upload of larger ones held too.
    if !list.first_use(1 << 63 | (resource as usize) << 4 | first as usize & 15) {
        return;
    }
    if !list.first_use(resource as usize) && staged_from(resource) <= first {
        return;
    }
    let Some(copy) = crate::resource::host_copy(resource) else {
        return;
    };
    ahead::listed(&copy);
    let Some(staging) = staging(resource, &copy, first) else {
        return;
    };
    use std::sync::atomic::Ordering::Relaxed;
    let picking = PICKING.get();
    if picking.is_none() {
        // A draw samples it through a table: kept and checked from here on.
        staging.once.store(false, Relaxed);
    }
    staging.used.store(crate::host::moment(), Relaxed);
    {
        let valid = if picking.is_some() {
            PICKING_VALID_FIRST.get()
        } else {
            crate::resource::partly_shown(resource)
        }
        .max(staging.first);
        staging
            .partly_first
            .store(valid, std::sync::atomic::Ordering::Release);
        staging
            .valid_first
            .store(valid, std::sync::atomic::Ordering::Release);
    }
    {
        let there = match picking {
            Some(there) if there != u64::MAX => there,
            _ => mapped_bytes(staging.memory, staging.read),
        };
        staging.expected.store(there, Relaxed);
    }
    // At submission time, `staging.refresh()` runs first (in parallel via
    // `Batch::refresh_front` or `Batch::refresh_textures`), and only then does
    // `PreludeUpload::finish_refresh` decide whether the list's prelude must
    // record `CopyTextureRegion`. This guarantees zero frames of latency when
    // title memory changes (including 3-buffer Bink video rings) and eliminates
    // the race with submissions joined and lists translated on our threads.
    list.defer_texture(PreludeUpload {
        staging,
        copy,
        _placed: crate::resource::Placed::for_upload(resource),
        spared: 0,
        valid: 0,
    });
}

/// `VICTORY_KEEP_GPU_WRITTEN` (on; `0` turns it off): an upload from title
/// memory leaves out the levels the host GPU copied into, also when the
/// copy was recorded after the upload was asked for and submitted before it
/// ([`GpuWritten`]). Off, a texture the host copied into is not uploaded
/// again from the copy's recording on, and nothing else is kept.
pub(crate) fn keep_gpu_written() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_KEEP_GPU_WRITTEN").map_or(true, |v| v.trim() != "0");
        tracing::info!(
            on,
            "uploads over textures the host GPU wrote since they were asked for are left out (VICTORY_KEEP_GPU_WRITTEN)"
        );
        on
    })
}

/// What lists' copies and resolves write of a host copy on the host GPU, a
/// bit for each subresource: title memory never has those bytes (on the
/// console the GPU wrote that memory itself), so an upload from title
/// memory over them puts back whatever the memory held before.
///
/// Lists are recorded on many threads and submitted in the title's order,
/// so there are two times to know it at. When a list asks for an upload
/// ([`upload_from`]) the copies recorded so far are known, whichever list
/// they are in: a texture they write whole needs no upload any more. When a
/// list is submitted the copies of the lists submitted before it are known,
/// and those are the ones that run before its upload would: the upload
/// leaves their levels out ([`PreludeUpload::finish_refresh`]), though it
/// was asked for before they were recorded.
///
/// It is kept with the host copy, which the lists that name it hold: no
/// table to lock or to clear, and a texture the title makes where a
/// released one was starts with nothing written. The bits are never taken
/// back, as a texture the host copied into was never uploaded again.
///
/// shortcut: a copy into part of a level counts as the whole level. Of a
/// host copy of more than 64 subresources (long arrays) nothing is told
/// apart: it is left alone whole once a copy into it is recorded, as
/// before, and an upload asked for earlier still lands on it.
pub(crate) struct GpuWritten {
    /// The subresources recorded copies and resolves write.
    recorded: std::sync::atomic::AtomicU64,
    /// Those of them whose lists were submitted.
    submitted: std::sync::atomic::AtomicU64,
    /// The first level from which on `recorded` has every level of every
    /// layer; `levels`: none. (Asked for every use of the texture by a
    /// draw, so worked out when a copy is recorded.)
    whole_from: std::sync::atomic::AtomicU32,
    /// The levels of a layer and the layers (a volume's slices are one):
    /// level `l` of layer `a` is subresource `a * levels + l`.
    levels: u32,
    layers: u32,
}

impl GpuWritten {
    /// Of a host texture described by `d`, with nothing written.
    pub(crate) fn of(d: &D3D12_RESOURCE_DESC) -> GpuWritten {
        let levels = u32::from(d.MipLevels).max(1);
        GpuWritten {
            recorded: Default::default(),
            submitted: Default::default(),
            whole_from: std::sync::atomic::AtomicU32::new(levels),
            levels,
            layers: if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                1
            } else {
                u32::from(d.DepthOrArraySize).max(1)
            },
        }
    }

    /// Every subresource; 0 if there are more than 64.
    fn all(&self) -> u64 {
        match self.levels * self.layers {
            count @ ..=64 => low_bits(count as usize),
            _ => 0,
        }
    }

    /// A list records a copy or resolve into subresource `sub` (`None`:
    /// into every one). Returns the bits to [`GpuWritten::submit`] when
    /// that list is submitted; 0 if there is nothing to keep of it.
    pub(crate) fn record(&self, sub: Option<u32>) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let all = self.all();
        let written = match sub {
            None => all,
            Some(sub) if sub < self.levels * self.layers => {
                all & 1u64.checked_shl(sub).unwrap_or(0)
            }
            // Another plane's (a planar format's second): uploads bring
            // plane 0 only.
            Some(_) => 0,
        };
        if written == 0 {
            return 0;
        }
        let before = self.recorded.fetch_or(written, Relaxed);
        let now = before | written;
        if now != before {
            let mut from = self.levels;
            while from > 0
                && (0..self.layers).all(|a| now & (1 << (a * self.levels + from - 1)) != 0)
            {
                from -= 1;
            }
            // (Bits are only added, so the least any thread found holds.)
            self.whole_from.fetch_min(from, Relaxed);
        }
        written
    }

    /// Whether any copy or resolve has been recorded into this host copy.
    pub(crate) fn any_recorded(&self) -> bool {
        self.recorded.load(std::sync::atomic::Ordering::Acquire) != 0
    }

    /// The list that recorded copies or resolves into `written`
    /// ([`GpuWritten::record`]) is submitted. Returns the sharpest subresource
    /// mip whose tail `from..levels` is fully written across all layers on the
    /// GPU, if any.
    pub(crate) fn submit(&self, written: u64) -> Option<u32> {
        let now = self
            .submitted
            .fetch_or(written, std::sync::atomic::Ordering::AcqRel)
            | written;
        if now == 0 || self.levels == 0 || self.layers == 0 || self.levels * self.layers > 64 {
            return None;
        }
        let mut from = self.levels;
        while from > 0
            && (0..self.layers).all(|a| now & (1u64 << (a * self.levels + from - 1)) != 0)
        {
            from -= 1;
        }
        (from < self.levels).then_some(from)
    }

    /// Of the `count` subresources from `first` on, those that copies and
    /// resolves of submitted lists wrote: a bit each, the first one's bit 0.
    fn submitted_of(&self, first: u32, count: usize) -> u64 {
        let written = self.submitted.load(std::sync::atomic::Ordering::Relaxed);
        written.checked_shr(first).unwrap_or(0) & low_bits(count)
    }
}

/// The lowest `count` bits (all 64 from there on).
fn low_bits(count: usize) -> u64 {
    if count >= 64 {
        u64::MAX
    } else {
        (1 << count) - 1
    }
}

/// Whether an upload of the levels from `first` on of `resource`, a texture
/// the host copied into, still has a level to bring: one that no recorded
/// copy or resolve writes. Not where nothing is told apart ([`GpuWritten`]:
/// more than 64 subresources, or written by host work of another kind,
/// `crate::external::output_written`), and not of a host copy made in place
/// of the one copied into: those are left alone whole, as before.
fn title_levels_left(resource: This, first: u32) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    crate::resource::made_copy(resource).is_some_and(|copy| {
        let written = &copy.gpu_written;
        // (The upload begins at the host copy's first level at least.)
        let first = first.saturating_sub(copy.base).min(written.levels - 1);
        written.recorded.load(Relaxed) != 0 && written.whole_from.load(Relaxed) > first
    })
}

/// Counts an upload [`keep_gpu_written`] left `left` of `parts`
/// subresources out of, and logs the first 40 and then every 1000th: a
/// handful a minute in play (a list recorded across a bake), unless a
/// texture the host writes every frame is also read from title memory.
fn spared_upload(upload: &PreludeUpload, left: usize, parts: usize) {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n <= 40 || n.is_multiple_of(1000) {
        tracing::info!(
            n,
            memory = ?upload.staging.memory,
            left,
            levels = parts,
            "an upload from title memory over a texture the host GPU copied into since it was asked for is left out (VICTORY_KEEP_GPU_WRITTEN)"
        );
    }
}

/// Whether an upload copies its staging buffer's part `i`: one of the
/// changed `levels` (past the 32nd every part counts as changed) that is
/// not among the `spared`, those lists submitted before the upload's own
/// copied into ([`GpuWritten`]; never one past the 64th).
fn part_sent(i: usize, levels: u32, spared: u64) -> bool {
    (i >= 32 || levels & (1 << i) != 0) && (i >= 64 || spared & (1 << i) == 0)
}

/// Pure claim helper for [`PreludeUpload::finish_refresh`]: returns
/// `Some(first_upload)` when the host texture has never been uploaded or the
/// staging buffer was detiled since the last upload, and `None` when the host
/// texture already holds the staging buffer's current contents.
fn claim_upload(
    uploaded: &std::sync::atomic::AtomicBool,
    dirty: &std::sync::atomic::AtomicBool,
) -> Option<bool> {
    use std::sync::atomic::Ordering::AcqRel;
    let was_uploaded = uploaded.swap(true, AcqRel);
    let was_dirty = dirty.swap(false, AcqRel);
    (!was_uploaded || was_dirty).then_some(!was_uploaded)
}

/// A title texture deferred to submission time so `staging.refresh()` runs
/// before deciding whether `HostList::prelude` must record `CopyTextureRegion`.
#[derive(Clone)]
pub(crate) struct PreludeUpload {
    pub(crate) staging: Arc<Staging>,
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    _placed: Option<crate::resource::Placed>,
    /// The staging buffer's parts this upload leaves out, a bit each: what
    /// lists submitted before its own copied into
    /// ([`PreludeUpload::finish_refresh`], which sets it).
    spared: u64,
    /// Sharpest valid title mip for this upload (`Staging::valid_first` as read
    /// in [`PreludeUpload::finish_refresh`]); parts sharper than `valid` are
    /// skipped so unmapped or all-zero sharper mips never overwrite live VRAM.
    valid: u32,
}

impl PreludeUpload {
    /// The title memory the texture is read from: address and bytes.
    pub(crate) fn memory(&self) -> (usize, usize) {
        self.staging.memory()
    }

    /// Called on the submitting thread after `self.staging.refresh()` has
    /// completed for this submission. Returns `Some(first_upload)` when the
    /// list's prelude must record `CopyTextureRegion` into `self.copy.texture`.
    pub(crate) fn finish_refresh(&mut self) -> Option<(bool, u32)> {
        use std::sync::atomic::Ordering::Relaxed;
        // A texture the host GPU copied into after this list asked for its
        // upload, in a list submitted before this one: its title memory
        // never had what the copy wrote ([`GpuWritten`]), so the upload
        // would put back whatever the memory held before. People's baked
        // decorations (BC3 256x256, nine levels, baked and copied level by
        // level in a list recorded after the draw list that asked for
        // their upload, and submitted before it) were overwritten with
        // other textures' bytes and streaming data: coloured confetti on
        // faces, necks and shirts (clankerVI confetti-fix, 2026-11-29).
        // By level: a texture streamed bigger has its small levels copied
        // from the smaller one and its large ones read into memory, so the
        // levels earlier lists copied into are left out and the rest
        // uploaded. (This list's own copies are not told yet: its uploads
        // run before them.)
        // (With the switch off no copy is noted, and nothing is spared.)
        let parts = self.staging.footprints.len();
        let first = self.staging.first - self.staging.level0;
        self.spared = self.copy.gpu_written.submitted_of(first, parts);
        if self.spared != 0 && self.spared == low_bits(parts) {
            // (Not claimed: the staging buffer stays as it is for a host
            // copy made anew.)
            spared_upload(self, parts, parts);
            return None;
        }
        if !self.staging.staged.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let Some(first_upload) = claim_upload(&self.staging.uploaded, &self.staging.dirty) else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexSkipped, 1);
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexUploads, 1);
        if ledger::on() {
            ledger::filled(&self.staging);
        }
        self.staging.note_held();
        self.valid = self
            .staging
            .valid_first
            .load(std::sync::atomic::Ordering::Acquire)
            .max(self.staging.first);
        let levels = self
            .staging
            .dirty_levels
            .swap(0, std::sync::atomic::Ordering::AcqRel);
        let levels = if first_upload || levels == 0 {
            u32::MAX
        } else {
            levels
        };
        if self.spared != 0 || self.valid > self.staging.first {
            if self.spared != 0 {
                let left = (0..parts.min(64))
                    .filter(|&i| {
                        self.staging.part(i).0 >= self.valid
                            && self.spared & (1 << i) != 0
                            && (i >= 32 || levels & (1 << i) != 0)
                    })
                    .count();
                if left != 0 {
                    spared_upload(self, left, parts);
                }
            }
            // Every valid level that changed is already the host's own.
            if !(0..parts).any(|i| self.sent(i, levels)) {
                return None;
            }
        }
        let sharpened = self
            .copy
            .note_direct_upload(self.valid, crate::host::submissions().0);
        // A host copy that took the place of one with fewer levels, or whose
        // uploaded mip range sharpened (e.g. a partly-mapped texture whose
        // sharper mips just arrived): remake slots once this submission runs.
        if sharpened
            || (self.staging.first == self.staging.level0 && self.copy.grown.swap(false, Relaxed))
        {
            crate::descriptor::host::levels_changed_after(self.staging.memory as u64);
        }
        Some((first_upload, levels))
    }

    /// Whether [`PreludeUpload::record`] copies the staging buffer's part
    /// `i` for the changed levels `levels` ([`part_sent`]).
    fn sent(&self, i: usize, levels: u32) -> bool {
        self.staging.part(i).0 >= self.valid && part_sent(i, levels, self.spared)
    }

    /// Records `CopyTextureRegion` onto `cmd_list`
    /// (the prelude command list). `self.copy.texture` must already be in
    /// `D3D12_RESOURCE_STATE_COPY_DEST`.
    pub(crate) fn record(&self, cmd_list: &ID3D12GraphicsCommandList, levels: u32) {
        let texture = &self.copy.texture;
        if self
            .staging
            .from_recheck
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            action_memory::add(10, 1);
        }
        // The staging buffer lives as long as `self.staging`, which the list's
        // deferred steps hold until the list is reset after GPU completion.
        if ledger::on() {
            let prints = &self.staging.footprints;
            let sent = |i: &usize| self.sent(*i, levels);
            let copies = (0..prints.len()).filter(sent).count() as u64;
            let bytes: u64 = (0..prints.len())
                .filter(sent)
                .map(|i| {
                    prints
                        .get(i + 1)
                        .map_or(self.staging.bytes, |next| next.Offset)
                        .saturating_sub(prints[i].Offset)
                })
                .sum();
            ledger::recorded(ledger::STAGED, bytes, copies);
        }
        let (buffer, base) = (&self.staging.buffer, self.staging.base);
        for (i, footprint) in self.staging.footprints.iter().enumerate() {
            if !self.sent(i, levels) {
                continue;
            }
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: self.staging.first - self.staging.level0 + i as u32,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: base + footprint.Offset,
                        ..*footprint
                    },
                },
            };
            // SAFETY: an open prelude list; both locations name live resources.
            unsafe { cmd_list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// Records copies of zeros into every subresource of `texture`, which is in
/// the copy destination state.
pub(crate) fn zeros(list: &HostList, host: &crate::host::Host, texture: &ID3D12Resource) {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(d.DepthOrArraySize)
    };
    let count = u32::from(d.MipLevels) * layers;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut bytes = 0u64;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            None,
            None,
            Some(&mut bytes),
        );
    }
    if bytes == 0 || bytes == u64::MAX {
        return;
    }
    let Some((buffer, data)) = list.upload(host, bytes) else {
        return;
    };
    // SAFETY: a mapped buffer of `bytes` bytes, just made.
    unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: i as u32,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above; the list holds the buffer until it is reset.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: *footprint,
            },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    list.ran(crate::waits::COPIES);
}

struct RefreshLevelsOutcome {
    dirty: u32,
    bytes: usize,
    skipped_bytes: u64,
    blind_misses: u64,
    valid_first: u32,
    clamped: bool,
    raced: bool,
}

#[allow(clippy::too_many_arguments)]
fn refresh_levels_into(
    layout: &victory_formats::texture::Layout,
    first: u32,
    floor: u32,
    parts: &[(usize, usize, u64, bool)],
    levels: &mut [Level],
    written: &[(usize, u64)],
    start: usize,
    previous: u64,
    frame: u64,
    tiled: &mut [u8],
    mut copy_range: impl FnMut(usize, usize, &mut [u8]) -> bool,
    mut detile: impl FnMut(&[u8], usize) -> bool,
) -> RefreshLevelsOutcome {
    let n = parts.len();
    debug_assert_eq!(n, levels.len());
    debug_assert!(n <= 32);
    let floor = floor.max(first);
    let can_clamp = layout.slices == 1
        && !layout.thick
        && layout.desc.dimension == victory_formats::texture::Dimension::Tex2d
        && layout.desc.samples == 1
        && layout.desc.mips > 1
        && n > 1;
    let clamp_limit = if can_clamp {
        layout.first_tail_mip.min(layout.desc.mips - 1)
    } else {
        0
    };
    let mut dirty = 0u32;
    let mut bytes = 0usize;
    let mut skipped_bytes = 0u64;
    let mut blind_misses = 0u64;
    let mut cached: Option<(usize, usize)> = None;
    let mut cached_digest: Option<(Digest, bool)> = None;
    let mut coarser_nonzero = false;
    let mut deferred_zero = 0u32;
    let mut deferred_same = 0u32;
    let mut deferred_hashes = [Digest(0); 32];

    let flush_deferred = |deferred_zero: &mut u32,
                          deferred_same: &mut u32,
                          deferred_hashes: &[Digest; 32],
                          parts: &[(usize, usize, u64, bool)],
                          levels: &mut [Level],
                          dirty: &mut u32,
                          blind_misses: &mut u64,
                          tiled: &[u8],
                          detile: &mut dyn FnMut(&[u8], usize) -> bool| {
        let mut mask = *deferred_zero;
        while mask != 0 {
            let j = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let (_, _, version, sealed) = parts[j];
            let hash = deferred_hashes[j];
            if levels[j].hash != Some(hash) {
                if *deferred_same & (1 << j) != 0 {
                    levels[j].blind = true;
                    *blind_misses += 1;
                }
                if !detile(tiled, j) {
                    levels[j].hash = None;
                    levels[j].blank = true;
                    continue;
                }
                levels[j].hash = Some(hash);
                *dirty |= 1 << j;
            }
            levels[j].blank = true;
            levels[j].version = if sealed { version } else { 0 };
            levels[j].checked = frame;
        }
        *deferred_zero = 0;
        *deferred_same = 0;
    };

    // Walk coarser-to-sharper so:
    // 1. Consecutive mip-tail subresources still copy and digest the shared
    //    tail block at most once via `cached`.
    // 2. When evaluating a sharper non-tail mip, every coarser mip's blankness
    //    is already known from real title memory (either read in this pass or
    //    recorded in `Level::blank` on a cached clean level), never from stale
    //    leftover bytes in the recycled `with_read` buffer.
    for i in (0..n).rev() {
        let (lo, hi, version, sealed) = parts[i];
        let mip_idx = first + i as u32;
        if mip_idx < floor {
            // Below `partly_first` (unmapped sharper mip): leave hash unset so
            // it is read and detiled as soon as `partly_first` lowers.
            levels[i].hash = None;
            levels[i].blank = true;
            levels[i].version = 0;
            continue;
        }
        let page_first = (start + lo) >> 16;
        let page_end = (start + hi).div_ceil(1 << 16);
        let w = written.partition_point(|&(page, _)| page < page_first);
        let clean = previous != 0
            && written[w..]
                .iter()
                .take_while(|&&(page, _)| page < page_end)
                .all(|&(_, at)| at <= previous);
        let same = sealed
            && clean
            && !levels[i].blind
            && levels[i].version == version
            && levels[i].hash.is_some();
        if same && frame.saturating_sub(levels[i].checked) < AUDIT_FRAMES {
            skipped_bytes += (hi - lo) as u64;
            if !levels[i].blank {
                coarser_nonzero = true;
                if deferred_zero != 0 {
                    flush_deferred(
                        &mut deferred_zero,
                        &mut deferred_same,
                        &deferred_hashes,
                        parts,
                        levels,
                        &mut dirty,
                        &mut blind_misses,
                        tiled,
                        &mut detile,
                    );
                }
            }
            continue;
        }
        let (hash, blank) = if cached == Some((lo, hi))
            && let Some(cd) = cached_digest
        {
            cd
        } else {
            if !copy_range(lo, hi, &mut tiled[lo..hi]) {
                return RefreshLevelsOutcome {
                    dirty: 0,
                    bytes,
                    skipped_bytes,
                    blind_misses,
                    valid_first: floor,
                    clamped: false,
                    raced: true,
                };
            }
            bytes += hi - lo;
            let cd = digest_and_zero(&tiled[lo..hi]);
            cached = Some((lo, hi));
            cached_digest = Some(cd);
            cd
        };
        if !blank {
            coarser_nonzero = true;
            if deferred_zero != 0 {
                flush_deferred(
                    &mut deferred_zero,
                    &mut deferred_same,
                    &deferred_hashes,
                    parts,
                    levels,
                    &mut dirty,
                    &mut blind_misses,
                    tiled,
                    &mut detile,
                );
            }
        } else if can_clamp
            && mip_idx < clamp_limit
            && layout.mips[mip_idx as usize].tail.is_none()
            && coarser_nonzero
        {
            // Defer detiling this all-zero non-tail mip until sharper mips have
            // been checked; if none are non-zero, it stays clamped instead of
            // overwriting live coarser mips with zeros.
            deferred_zero |= 1 << i;
            if same {
                deferred_same |= 1 << i;
            }
            deferred_hashes[i] = hash;
            continue;
        }
        if levels[i].hash != Some(hash) {
            if same {
                levels[i].blind = true;
                blind_misses += 1;
            }
            if !detile(tiled, i) {
                levels[i].hash = None;
                levels[i].blank = blank;
                continue;
            }
            levels[i].hash = Some(hash);
            dirty |= 1 << i;
        }
        levels[i].blank = blank;
        levels[i].version = if sealed { version } else { 0 };
        levels[i].checked = frame;
    }

    // Any levels still in `deferred_zero` have no non-zero sharper mip above
    // them: keep them clamped and leave their hash unset so arriving pixels
    // are picked up on the next refresh.
    let mut clamped_mask = deferred_zero;
    while clamped_mask != 0 {
        let j = clamped_mask.trailing_zeros() as usize;
        clamped_mask &= clamped_mask - 1;
        levels[j].hash = None;
        levels[j].blank = true;
        levels[j].version = 0;
        levels[j].checked = frame;
    }

    let any_nonzero = levels
        .iter()
        .enumerate()
        .any(|(i, l)| first + i as u32 >= floor && !l.blank);
    let nonzero = if can_clamp && any_nonzero {
        let mut m = floor;
        let start_i = (floor - first) as usize;
        for (i, level) in levels.iter().enumerate().skip(start_i) {
            let mip_idx = first + i as u32;
            if mip_idx >= clamp_limit || layout.mips[mip_idx as usize].tail.is_some() {
                break;
            }
            if !level.blank {
                break;
            }
            m = mip_idx + 1;
        }
        m
    } else {
        floor
    };
    let valid_first = floor.max(nonzero);
    let clamped = deferred_zero != 0 || valid_first > floor;

    RefreshLevelsOutcome {
        dirty,
        bytes,
        skipped_bytes,
        blind_misses,
        valid_first,
        clamped,
        raced: false,
    }
}

impl Staging {
    fn refresh_levels(
        &self,
        last: &mut Last,
        written: &[(usize, u64)],
        previous: u64,
        coming_before: u64,
    ) -> Levels {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        if self.layout.slices != 1
            || self.layout.desc.dimension != victory_formats::texture::Dimension::Tex2d
            || self.layout.desc.samples != 1
            || self.footprints.len() > 32
            || self.read < 4096
        {
            return Levels::Whole;
        }
        let start = self.memory as usize;
        let frame = crate::frame::current();
        let n = self.footprints.len();
        let mut parts = [(0, 0, 0, false); 32];
        for (i, dst) in parts.iter_mut().enumerate().take(n) {
            let mip = &self.layout.mips[self.first as usize + i];
            let lo = mip.offset as usize;
            let bytes = if mip.tail.is_some() {
                self.layout.alignment
            } else {
                u64::from(mip.pitch)
                    * u64::from(mip.rows)
                    * u64::from(self.layout.desc.element_bytes)
            } as usize;
            let Some(hi) = lo
                .checked_add(bytes)
                .map(|hi| hi.min(self.read))
                .filter(|&hi| hi > lo)
            else {
                return Levels::Whole;
            };
            let Some((version, sealed)) = crate::inplace::texture_stamp(start + lo, start + hi)
            else {
                return Levels::Whole;
            };
            *dst = (lo, hi, version, sealed);
        }
        last.levels.resize(n, Level::default());
        let floor = self.partly_first.load(Acquire).max(self.first);
        let end_addr = start.saturating_add(self.read);
        let outcome = with_read(self.read, |tiled| {
            refresh_levels_into(
                &self.layout,
                self.first,
                floor,
                &parts[..n],
                &mut last.levels,
                written,
                start,
                previous,
                frame,
                tiled,
                |lo, hi, dst| {
                    crate::host::copy_mapped(
                        dst.as_mut_ptr(),
                        self.memory.wrapping_add(lo),
                        hi - lo,
                        false,
                    );
                    !(crate::watch::coming_waits()
                        && crate::watch::coming_since(start, end_addr, coming_before))
                },
                |tiled, i| self.detile_part(tiled, i, &self.footprints[i], self.rows[i]),
            )
        });
        if outcome.skipped_bytes != 0 {
            VERSION_COUNTS[0].fetch_add(outcome.skipped_bytes, Relaxed);
        }
        if outcome.blind_misses != 0 {
            VERSION_COUNTS[2].fetch_add(outcome.blind_misses, Relaxed);
        }
        if outcome.raced {
            crate::watch::note_coming_deferred();
            last.asked = 0;
            last.valid_first = 0;
            last.levels.clear();
            crate::descriptor::host::remapped(start, self.read);
            return Levels::Done(0);
        }
        last.hash = if n == 1 && parts[0].0 == 0 && parts[0].1 == self.read {
            last.levels[0].hash
        } else {
            None
        };
        last.print = 0;
        last.tail = None;
        last.partial = None;
        let prev_valid = last.valid_first.max(self.first);
        self.valid_first.store(outcome.valid_first, Release);
        last.valid_first = outcome.valid_first;
        if outcome.clamped && (outcome.dirty != 0 || outcome.valid_first != prev_valid) {
            SHARP_MIP_ZERO_CLAMPED.fetch_add(1, Relaxed);
        }
        if outcome.dirty != 0 {
            if outcome.dirty.count_ones() < n as u32 {
                VERSION_COUNTS[1].fetch_add(1, Relaxed);
            }
            self.dirty_levels.fetch_or(outcome.dirty, Release);
            self.staged.store(true, Release);
            self.dirty.store(true, Release);
        }
        VERSION_COUNTS[3].fetch_add(outcome.bytes as u64, Relaxed);
        Levels::Done(outcome.bytes)
    }

    /// The title memory the texture is read from: address and bytes.
    pub(crate) fn memory(&self) -> (usize, usize) {
        (self.memory as usize, self.read)
    }

    /// Whether this is a staging buffer made for one upload ([`Staging::once`])
    /// that nothing was read into yet: its first refresh reads the texture
    /// whole and detiles it, and no later one does anything
    /// (`VICTORY_PASS_REFRESH`, [`early`]).
    pub(crate) fn unread(&self) -> bool {
        self.once.load(std::sync::atomic::Ordering::Relaxed)
            && self
                .last
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hash
                .is_none()
    }

    /// The title's level and the array slice of the staging buffer's part
    /// `i`.
    pub(crate) fn part(&self, i: usize) -> (u32, u32) {
        let mips = self.mips - self.first;
        (self.first + i as u32 % mips, i as u32 / mips)
    }

    /// The host copy holds what the staging buffer was filled from
    /// ([`unchanged`], [`held_print`]).
    fn note_held(&self) {
        let (hash, print, tail) = {
            let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            (last.hash, last.print, last.tail)
        };
        let valid_first = self
            .valid_first
            .load(std::sync::atomic::Ordering::Acquire)
            .max(self.first);
        *self.holds.lock().unwrap_or_else(|e| e.into_inner()) =
            hash.map(|hash| crate::resource::Held {
                first: self.first,
                valid_first,
                bytes: self.read as u64,
                hash,
                print,
                tail,
            });
    }

    /// Detiles the texture memory into the staging buffer if it changed
    /// since the last time (and is mapped at all).
    pub(crate) fn refresh(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let (read, us) = self.refresh_told();
        let preparing = &crate::host::PREPARING;
        preparing[2].fetch_add(us, Relaxed);
        preparing[3].fetch_add(read as u64, Relaxed);
    }

    /// [`Staging::refresh`] by a thread that prepares no submission (the
    /// pass that reads its uploads before its list is submitted, [`early`]):
    /// the same reading, under the same lock, its time not counted with the
    /// preparing. Returns the bytes of title memory read and the
    /// microseconds it took. (The uploads ahead's
    /// [`Staging::refresh_background`] is counted the same way; this one also
    /// returns what [`early`] counts.)
    ///
    /// Why: `crate::host::PREPARING` is "of the preparing", the frame line's
    /// and the long frame line's `texture_ms`, and the submission's batches
    /// take the time added while they ran back out of it as theirs
    /// (`Batch::refresh_spans`, `Batch::refresh_textures`). The pass's
    /// threads added their own sum there: all of it when no submission was
    /// refreshing, none of what fell inside one. In one run
    /// (`VICTORY_PASS_REFRESH=3`) `texture_ms` was more than
    /// `preparing_ms` in 106 of its 217 long frame lines and more than the
    /// frame itself in 24; the mean of the frame lines was 1.66 ms where a
    /// run without the switch had 0.31. The bytes stay in `texture_mb`, which
    /// nothing takes back out and which is read as what was read of
    /// textures in a frame, by whichever thread (the uploads ahead's are in
    /// it too).
    pub(crate) fn refresh_aside(&self) -> (usize, u64) {
        let (read, us) = self.refresh_told();
        crate::host::PREPARING[3].fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        (read, us)
    }

    /// The refresh itself: the bytes of title memory read and the
    /// microseconds it took.
    fn refresh_told(&self) -> (usize, u64) {
        let started = crate::clock::Instant::now();
        let _texture = crate::timeline::span("a texture's refresh");
        let read = self.refresh_now();
        (read, started.elapsed().as_micros() as u64)
    }

    /// Like [`Staging::refresh`], called by the uploads ahead's workers
    /// ([`ahead`]) ahead of submission so `victory-submit` does not pay the
    /// detile cost; records bytes without touching `PREPARING[2]` (which
    /// `Batch::refresh_spans` deltas on `victory-submit`). (The
    /// `texture pass` thread called it too, for every texture its list
    /// uploads; that pass now reads its uploads by [`early`] instead,
    /// `VICTORY_PASS_REFRESH`.)
    pub(crate) fn refresh_background(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let _texture = crate::timeline::span("a texture's background refresh");
        let read = self.refresh_now();
        crate::host::PREPARING[3].fetch_add(read as u64, Relaxed);
    }

    /// Returns the bytes of title memory read.
    fn refresh_now(&self) -> usize {
        let whole = crate::clock::Instant::now();
        if cost_profile() {
            COST.with(|v| v.set(Some([0; 4])));
            READ_PROFILE.set([0; 6]);
        }
        let read = self.refresh_timed();
        let us = whole.elapsed().as_micros() as u64;
        if self.from_recheck.load(std::sync::atomic::Ordering::Relaxed) {
            action_memory::add(8, us);
            action_memory::add(9, read as u64);
        }
        REFRESH_WAITS[2].fetch_add(us, std::sync::atomic::Ordering::Relaxed);
        if cost_profile() {
            let parts = COST.with(|v| v.take().unwrap_or_default());
            let reads = READ_PROFILE.get();
            ledger::costs(us, parts, reads);
            if us >= 4_000 {
                tracing::info!(us, ?parts, ?reads, read, addr = ?self.memory, span = self.read, format = ?self.layout.desc,
                    card = crate::um::dedicated_vram(self.memory as usize, self.read), "slow texture refresh");
            }
        }
        read
    }

    fn refresh_timed(&self) -> usize {
        let size = self.read;
        let start = self.memory as usize;
        let end = start.saturating_add(size);
        let mut last = waited(0, || self.last.lock().unwrap_or_else(|e| e.into_inner()));
        let last = &mut *last;
        let alone = self.once.load(std::sync::atomic::Ordering::Relaxed);
        if alone && last.hash.is_some() {
            return 0;
        }
        if crate::watch::coming_waits()
            && (crate::watch::coming(start, end) || crate::watch::queued(start, end))
        {
            crate::watch::note_coming_deferred();
            last.asked = 0;
            crate::descriptor::host::remapped(start, size);
            return 0;
        }
        let coming_before = crate::watch::coming_seq();
        let raced_coming = |last: &mut Last| -> bool {
            if crate::watch::coming_waits() && crate::watch::coming_since(start, end, coming_before)
            {
                crate::watch::note_coming_deferred();
                last.asked = 0;
                crate::descriptor::host::remapped(start, size);
                true
            } else {
                false
            }
        };
        if !alone
            && let Some((now, written)) =
                waited(1, || crate::watch::writes(start, start + size, false))
        {
            if !last.levels.is_empty() {
                *last = Last::default();
            }
            if last.asked != 0 && written.iter().all(|&(_, w)| w <= last.asked) {
                return 0;
            }
            last.asked = now;
            // Read through the copy, which stands unmapped pages: memory of
            // big pools is too slow to ask page by page.
            let detiled = with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                if raced_coming(last) {
                    return false;
                }
                let watch_blank = all_zero(read);
                if watch_blank && crate::watch::queued(start, end) {
                    last.asked = 0;
                    crate::descriptor::host::remapped(start, size);
                    return false;
                }
                self.detile_nonblank(read, watch_blank);
                self.staged
                    .store(true, std::sync::atomic::Ordering::Release);
                true
            });
            if !detiled {
                return 0;
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
            return size;
        }
        // View memory has no write-watch, and a texture there was hashed whole
        // at every check: 229 MB and 51 ms a frame in a gameplay view where two
        // textures change (run 58). It is guarded now, as buffers in view
        // memory are: a write of the title's to it faults once and is noted, a
        // mapping is announced by the runtime. While neither happened the
        // texture is as it was. The guards cover every view of its pages; as
        // an audit of them the hash is still taken now and then
        // (`AUDIT_FRAMES`), by the texture's address, so the textures take
        // turns. The guard saw no write: a change the hash finds came another
        // way.
        #[cfg(feature = "diagnostics")]
        let mut blind = false;
        if !alone
            && let Some((now, written)) =
                waited(1, || crate::watch::writes(start, start + size, true))
        {
            match self.refresh_levels(last, &written, last.asked, coming_before) {
                Levels::Done(0) if last.asked == 0 => return 0,
                Levels::Done(bytes) => {
                    last.asked = now;
                    return bytes;
                }
                Levels::Whole => {}
            }
            if !last.levels.is_empty() {
                *last = Last::default();
            }
            let unwritten = last.asked != 0 && written.iter().all(|&(_, w)| w <= last.asked);
            last.asked = now;
            let frame = crate::frame::current();
            let turn = frame
                .wrapping_add((start >> 16) as u64)
                .is_multiple_of(AUDIT_FRAMES);
            if unwritten && !turn {
                return 0;
            }
            #[cfg(feature = "diagnostics")]
            {
                blind = unwritten;
            }
        }
        if !last.levels.is_empty() {
            *last = Last::default();
        }
        // A change the guard did not see.
        let found_blind = || {
            #[cfg(feature = "diagnostics")]
            if blind {
                crate::copystat::add(crate::copystat::C::TexHot, 1);
            }
        };
        if !committed(self.memory, size) {
            // Partly mapped: a streamed texture with only some mips' pages
            // there, the usual state while it streams in. Read through the
            // copy, which stands unmapped pages (zeros), and upload what
            // is there; nothing at all mapped changes nothing.
            // shortcut: read again at most every 6 frames (~170 ms at 35 fps)
            // so newly arriving mip pages on tabled partial textures are not
            // delayed by ~1 s.
            let frame = crate::frame::current();
            if last.partial.is_some_and(|at| frame < at + 6) {
                return 0;
            }
            last.partial = Some(frame);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
            let changed = with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                if raced_coming(last) {
                    last.partial = None;
                    return false;
                }
                let (hash, blank) = digest_and_zero(read);
                if last.hash == Some(hash) {
                    return false;
                }
                last.hash = Some(hash);
                last.print = print_of(read, Some((hash, blank))).0;
                if blank {
                    last.tail = None;
                    return false;
                }
                last.tail = tail_key_of(&self.layout, self.first, read);
                self.detile_nonblank(read, false);
                self.staged
                    .store(true, std::sync::atomic::Ordering::Release);
                true
            });
            #[cfg(feature = "diagnostics")]
            if changed {
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
            }
            if changed {
                found_blind();
            }
            return size;
        }
        let window = crate::um::lazy::linear(start, size);
        let scattered = window.is_none() && crate::um::lazy::there(start, size).is_some();
        if scattered || crate::um::touches_card(start, size) {
            return with_title(self.memory, size, |tiled| {
                if raced_coming(last) {
                    return 0;
                }
                let (hash, blank) = digest_and_zero(tiled);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
                if last.hash == Some(hash) {
                    return size;
                }
                if blank && crate::watch::queued(start, end) {
                    crate::descriptor::host::remapped(start, size);
                    return 0;
                }
                last.hash = Some(hash);
                last.print = print_of(tiled, Some((hash, blank))).0;
                last.tail = if blank {
                    None
                } else {
                    tail_key_of(&self.layout, self.first, tiled)
                };
                found_blind();
                self.detile_nonblank(tiled, blank);
                self.staged
                    .store(true, std::sync::atomic::Ordering::Release);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
                size
            });
        }
        // The window's pages held while read: a page that moves meanwhile
        // would show its old frame until its move ends.
        let _held = window.map(|window| crate::um::hold_window(window, size));
        // SAFETY: committed memory of the texture's layout size: the pool's
        // window, or the title's own memory, which mapping pages leaves be.
        let tiled = unsafe {
            std::slice::from_raw_parts(
                window.map_or(self.memory, |window| window as *const u8),
                size,
            )
        };
        let (hash, blank) = digest_and_zero(tiled);
        if raced_coming(last) {
            return 0;
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        if last.hash == Some(hash) {
            return size;
        }
        if blank && crate::watch::queued(start, end) {
            crate::descriptor::host::remapped(start, size);
            return 0;
        }
        self.detile_nonblank(tiled, blank);
        if raced_coming(last) {
            self.dirty
                .store(false, std::sync::atomic::Ordering::Release);
            return 0;
        }
        last.hash = Some(hash);
        last.print = print_of(tiled, Some((hash, blank))).0;
        last.tail = if blank {
            None
        } else {
            tail_key_of(&self.layout, self.first, tiled)
        };
        self.staged
            .store(true, std::sync::atomic::Ordering::Release);
        found_blind();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        size
    }

    /// Detiles `tiled` (the texture's memory) into the staging buffer, clamping
    /// `valid_first` past any all-zero sharper non-tail mips when coarser mips
    /// already hold non-zero pixels (newly committed zero pages waiting for
    /// DirectStorage / CPU streaming).
    fn detile_nonblank(&self, tiled: &[u8], whole_blank: bool) {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        let nonzero = if whole_blank {
            self.first
        } else {
            let nz = first_nonzero_mip(&self.layout, self.first, tiled);
            if nz > self.first {
                SHARP_MIP_ZERO_CLAMPED.fetch_add(1, Relaxed);
            }
            nz
        };
        let floor = self.partly_first.load(Acquire).max(self.first);
        let valid = floor.max(nonzero);
        self.valid_first.store(valid, Release);
        self.detile_from(tiled, valid);
    }

    /// Detiles `tiled` (the texture's memory) into the staging buffer for all
    /// subresources whose mip level is at least `from_mip`.
    fn detile_from(&self, tiled: &[u8], from_mip: u32) {
        #[cfg(feature = "diagnostics")]
        if tiled.iter().all(|&b| b == 0) {
            tracing::debug!(
                memory = ?self.memory,
                desc = ?self.layout.desc,
                "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
            );
        }
        let mut mask = 0u32;
        for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
            if self.part(i).0 < from_mip {
                continue;
            }
            if !self.detile_part(tiled, i, footprint, rows) {
                return;
            }
            if i < 32 {
                mask |= 1u32 << i;
            }
        }
        self.dirty_levels.store(
            if mask == 0 { u32::MAX } else { mask },
            std::sync::atomic::Ordering::Release,
        );
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
    }

    fn detile_part(
        &self,
        tiled: &[u8],
        i: usize,
        footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: u32,
    ) -> bool {
        let _cost = cost(3);
        let (mip, slice) = self.part(i);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        // The last row of the last subresource is not padded to its pitch
        // (VIctory 4fc9d70): to the end of the buffer at most, where a
        // block of the pool goes on with another texture's.
        let len = (pitch * rows as usize * f.Depth as usize)
            .min(self.bytes.saturating_sub(footprint.Offset) as usize);
        // SAFETY: the subresource's part of the mapped staging buffer.
        let linear = unsafe {
            std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len)
        };
        if let Err(e) = self
            .layout
            .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
        {
            tracing::warn!(?e, mip, slice, "texture not detiled");
            return false;
        }
        true
    }
}

/// Uploads whose sharpest non-tail mip(s) read all zeros while coarser mips held
/// data, clamped to the sharpest non-zero mip so live views never sample black.
pub(crate) static SHARP_MIP_ZERO_CLAMPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sharpest mip level from `first` onward whose bytes in `tiled` are not all
/// zeros, for a single-slice 2D non-thick multi-mip texture whose `tiled` slice
/// as a whole is non-zero. Short-circuits on the first non-zero 8-byte word of
/// `mip[first]` in the common case.
pub(crate) fn first_nonzero_mip(
    layout: &victory_formats::texture::Layout,
    first: u32,
    tiled: &[u8],
) -> u32 {
    if layout.slices != 1
        || layout.thick
        || layout.desc.dimension != victory_formats::texture::Dimension::Tex2d
        || layout.desc.samples != 1
        || layout.desc.mips <= 1
    {
        return first;
    }
    let limit = layout.first_tail_mip.min(layout.desc.mips - 1);
    let mut mip_idx = first;
    while mip_idx < limit {
        let Some(mip) = layout.mips.get(mip_idx as usize) else {
            break;
        };
        if mip.tail.is_some() {
            break;
        }
        let lo = mip.offset as usize;
        let bytes = (u64::from(mip.pitch)
            * u64::from(mip.rows)
            * u64::from(layout.desc.element_bytes)) as usize;
        let hi = lo.saturating_add(bytes).min(tiled.len());
        if hi <= lo || !all_zero(&tiled[lo..hi]) {
            return mip_idx;
        }
        mip_idx += 1;
    }
    mip_idx
}

/// Maximum bytes probed from a texture's coarsest mip / mip tail for stand-in
/// content verification (`tail_probe_span` / `matches_tail`).
const TAIL_PROBE_MAX: usize = 4096;

/// Byte range `(mip, offset, len)` within slice 0 of `layout` belonging strictly
/// to one coarse mip level (`first_tail_mip` when in the tail and `first <= first_tail_mip`,
/// else the coarsest mip included in `[first .. mips)`), capped at `TAIL_PROBE_MAX`
/// and guaranteed to lie inside `[0 .. read)`.
pub(crate) fn tail_probe_span(
    layout: &victory_formats::texture::Layout,
    first: u32,
    read: usize,
) -> Option<(u32, u32, u32)> {
    let mips = layout.desc.mips;
    if mips == 0 || read == 0 {
        return None;
    }
    let (mip_idx, lo, avail) = if layout.first_tail_mip < mips {
        let mip_idx = layout.first_tail_mip.max(first).min(mips - 1);
        let mip = layout.mips.get(mip_idx as usize)?;
        let tail = mip.tail?;
        let base = usize::try_from(mip.offset).ok()?;
        let lo = base.checked_add(tail.offset as usize)?;
        let next_tail_off = if mip_idx == layout.first_tail_mip {
            usize::try_from(layout.alignment).ok()?
        } else {
            layout
                .mips
                .get(mip_idx as usize - 1)
                .and_then(|m| m.tail)
                .map(|t| t.offset as usize)
                .unwrap_or(layout.alignment as usize)
        };
        let hi_bound = base.saturating_add(next_tail_off).min(read);
        (mip_idx, lo, hi_bound.saturating_sub(lo))
    } else {
        let mip_idx = mips - 1;
        let mip = layout.mips.get(mip_idx as usize)?;
        let lo = usize::try_from(mip.offset).ok()?;
        let mip_bytes = (u64::from(mip.pitch)
            * u64::from(mip.rows)
            * u64::from(layout.desc.element_bytes)
            * u64::from(mip.depth_pitch.max(1))) as usize;
        let hi_bound = lo.saturating_add(mip_bytes).min(read);
        (mip_idx, lo, hi_bound.saturating_sub(lo))
    };
    let len = avail.min(TAIL_PROBE_MAX);
    if len == 0 {
        return None;
    }
    Some((mip_idx, u32::try_from(lo).ok()?, len as u32))
}

/// Non-zero 64-bit content hash for a stand-in tail probe slice; returns `None`
/// when `bytes` is empty or all zeros (so unstreamed zero pages never match).
pub(crate) fn tail_hash_of(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let (d, blank) = digest_and_zero(bytes);
    if blank {
        return None;
    }
    Some((d.0 as u64 ^ (d.0 >> 64) as u64) | 1)
}

/// Computes the [`crate::resource::TailKey`] of `tiled` for `layout` starting at
/// `first`, or `None` if the probed tail bytes are empty or all zeros.
pub(crate) fn tail_key_of(
    layout: &victory_formats::texture::Layout,
    first: u32,
    tiled: &[u8],
) -> Option<crate::resource::TailKey> {
    let (mip, offset, len) = tail_probe_span(layout, first, tiled.len())?;
    let slice = tiled.get(offset as usize..offset as usize + len as usize)?;
    let hash = tail_hash_of(slice)?;
    Some(crate::resource::TailKey {
        mip,
        offset,
        len,
        hash,
    })
}

/// Returns true iff title memory at `at + tail.offset` (`tail.len` bytes) is
/// CPU-readable (not on VRAM), non-zero, and matches `tail.hash`.
pub(crate) fn matches_tail(at: u64, tail: crate::resource::TailKey) -> bool {
    let len = tail.len as usize;
    if at == 0 || len == 0 || len > TAIL_PROBE_MAX {
        return false;
    }
    let Some(start) = (at as usize).checked_add(tail.offset as usize) else {
        return false;
    };
    if crate::um::touches_card(start, len) {
        return false;
    }
    if let Some(window) = crate::um::lazy::linear(start, len) {
        let _held = crate::um::hold_window(window, len);
        // SAFETY: `window` is a mapped linear RAM window of at least `len`
        // bytes pinned by `_held` for the duration of this read.
        let slice = unsafe { std::slice::from_raw_parts(window as *const u8, len) };
        return tail_hash_of(slice) == Some(tail.hash);
    }
    let mut buf = [0u8; TAIL_PROBE_MAX];
    crate::host::copy_mapped(buf.as_mut_ptr(), start as *const u8, len, false);
    tail_hash_of(&buf[..len]) == Some(tail.hash)
}

/// Fast check for whether committed CPU-accessible memory `[at, at + len)` reads
/// all zeros. Checks only the first 64 bytes first (short-circuiting in ~50 ns
/// for >99% of textures whose mip tail starts at offset 0), and only samples the
/// 3x16 KiB fingerprint windows when the leading 64 bytes are zero.
pub(crate) fn is_all_zero_quick(at: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    let len = len as usize;
    if crate::um::touches_card(at as usize, len) {
        return false;
    }
    let mut head = [0u8; 64];
    let head_len = len.min(head.len());
    crate::host::copy_mapped(head.as_mut_ptr(), at as *const u8, head_len, false);
    if !all_zero(&head[..head_len]) {
        return false;
    }
    if len <= head.len() {
        return true;
    }
    const WINDOW: usize = 16 << 10;
    thread_local! {
        static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    READ.with(|buf| {
        let mut buf = buf.borrow_mut();
        if buf.len() < WINDOW {
            buf.resize(WINDOW, 0);
        }
        let mut check = |from: usize, bytes: usize| -> bool {
            buf[..bytes].fill(0);
            crate::host::copy_mapped(
                buf.as_mut_ptr(),
                (at as usize + from) as *const u8,
                bytes,
                false,
            );
            all_zero(&buf[..bytes])
        };
        if len <= 3 * WINDOW {
            let mut off = 0;
            while off < len {
                let n = (len - off).min(WINDOW);
                if !check(off, n) {
                    return false;
                }
                off += n;
            }
            true
        } else {
            check(0, WINDOW)
                && check((len / 2) & !0xfff, WINDOW)
                && check(len - WINDOW, WINDOW)
        }
    })
}

/// Sharpest valid mip recorded in `resource`'s last uploaded `Held` snapshot,
/// or `None` if no upload has been recorded yet.
pub(crate) fn held_valid_first(resource: This) -> Option<u32> {
    let copy = crate::resource::made_copy(resource)?;
    let held = (*copy.holds.lock().unwrap_or_else(|e| e.into_inner()))?;
    Some(held.valid_first)
}

/// Whether `view`'s host copy currently clamps out sharper mips (e.g. an
/// all-zero mip 0 awaiting streaming completion).
pub(crate) fn view_sharp_clamped(view: &crate::descriptor::View) -> bool {
    let first = match view {
        crate::descriptor::View::Placed(_, _, desc) => crate::resource::first_mip(desc),
        _ => 0,
    };
    crate::descriptor::host::shown_copy(view)
        .and_then(|copy| copy.landed_first_mip())
        .is_some_and(|landed| landed > first)
}

/// Lets go of a title texture's staging buffer (lists that recorded an
/// upload from it hold it until they have run); the next upload makes one
/// anew.
pub(crate) fn unstage(resource: This) {
    let key = resource as usize;
    let removed = {
        let mut map = staging_shard(key)
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.as_mut().and_then(|m| m.remove(&key))
    };
    if let Some(s) = removed {
        crate::host::retire(s);
    }
}

/// Where a staged title texture's memory is: address and bytes.
pub(crate) fn track_resend(resource: This) {
    let key = resource as usize;
    let map = staging_shard(key)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(s) = map.as_ref().and_then(|m| m.get(&key)) {
        s.from_recheck
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) fn staged_memory(resource: This) -> Option<(u64, u64)> {
    let key = resource as usize;
    let map = staging_shard(key)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let (at, len) = map.as_ref()?.get(&key)?.memory();
    Some((at as u64, len as u64))
}

/// [`fingerprint`], and whether every byte it read was zero: memory the
/// title has mapped but not filled yet (a texture's pages are committed,
/// then streamed or decompressed into later). Such a texture is shown
/// black for as long as its host copy keeps those zeros.
pub(crate) fn fingerprint_blank(at: u64, len: u64) -> (u64, bool) {
    use crate::texture::action_memory::PRINT_PARTS_LONGEST_US as PARTS;
    use std::sync::atomic::Ordering::Relaxed;
    let began = crate::clock::Instant::now();
    let _ = crate::inplace::texture_stamp(at as usize, at.saturating_add(len) as usize);
    let stamped = crate::clock::Instant::now();
    crate::inplace::follow_texture(at as usize, at.saturating_add(len) as usize, false);
    let followed = crate::clock::Instant::now();
    PARTS[0].fetch_max((stamped - began).as_micros() as u64, Relaxed);
    PARTS[1].fetch_max((followed - stamped).as_micros() as u64, Relaxed);
    const WINDOW: usize = 16 << 10;
    thread_local! {
        static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let len = len as usize;
    let mut print = 0u128;
    let mut blank = true;
    READ.with(|read| {
        let mut read = read.borrow_mut();
        read.resize(3 * WINDOW, 0);
        let mut take = |from: usize, bytes: usize| {
            read[..bytes].fill(0);
            crate::host::copy_mapped(
                read.as_mut_ptr(),
                (at as usize + from) as *const u8,
                bytes,
                false,
            );
            let (d, is_zero) = digest_and_zero(&read[..bytes]);
            blank &= is_zero;
            print = print.rotate_left(37) ^ d.0;
        };
        if len <= 3 * WINDOW {
            take(0, len);
        } else {
            take(0, WINDOW);
            take((len / 2) & !0xfff, WINDOW);
            take(len - WINDOW, WINDOW);
        }
    });
    PARTS[2].fetch_max(followed.elapsed().as_micros() as u64, Relaxed);
    let first = (print as u64 ^ (print >> 64) as u64).to_le_bytes();
    (u64::from_le_bytes(first) | 1, blank)
}

/// The fingerprint [`fingerprint_blank`] takes of memory, of `bytes` read
/// from it already (`full`: their digest and all-zero flag, if known), and
/// whether what it looks at is all zero.
fn print_of(bytes: &[u8], full: Option<(Digest, bool)>) -> (u64, bool) {
    const WINDOW: usize = 16 << 10;
    let len = bytes.len();
    let (print, blank) = if len <= 3 * WINDOW {
        match full {
            Some((d, is_zero)) => (d.0, is_zero),
            None => {
                let (d, is_zero) = digest_and_zero(bytes);
                (d.0, is_zero)
            }
        }
    } else {
        let mut print = 0u128;
        let mut blank = true;
        for from in [0, (len / 2) & !0xfff, len - WINDOW] {
            let window = &bytes[from..from + WINDOW];
            let (d, is_zero) = digest_and_zero(window);
            blank &= is_zero;
            print = print.rotate_left(37) ^ d.0;
        }
        (print, blank)
    };
    ((print as u64 ^ (print >> 64) as u64) | 1, blank)
}

/// Whether every byte is zero (eight at a time).
fn all_zero(bytes: &[u8]) -> bool {
    let (words, rest) = bytes.as_chunks::<8>();
    words.iter().all(|w| u64::from_ne_bytes(*w) == 0) && rest.iter().all(|&b| b == 0)
}

/// The [`fingerprint`] of `len` bytes that all read zero.
pub(crate) fn blank_print(len: u64) -> u64 {
    const WINDOW: usize = 16 << 10;
    static ZEROS: [u8; 3 * WINDOW] = [0; 3 * WINDOW];
    let len = len as usize;
    let mut print = 0u128;
    let mut take = |bytes: usize| print = print.rotate_left(37) ^ digest(&ZEROS[..bytes]).0;
    if len <= 3 * WINDOW {
        take(len);
    } else {
        take(WINDOW);
        take(WINDOW);
        take(WINDOW);
    }
    let first = (print as u64 ^ (print >> 64) as u64).to_le_bytes();
    u64::from_le_bytes(first) | 1
}

/// Whether a title texture has a staging buffer: a list recorded its
/// upload, and the lists that sample it check it at submission.
/// For the frame listing: whether a list has uploaded `resource`'s staging
/// buffer, and whether it was detiled since. None: it has none.
#[cfg(feature = "diagnostics")]
pub(crate) fn staged_state(resource: This) -> Option<(bool, bool)> {
    use std::sync::atomic::Ordering::Relaxed;
    let key = resource as usize;
    let map = staging_shard(key)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let staging = map.as_ref()?.get(&key)?;
    Some((staging.uploaded.load(Relaxed), staging.dirty.load(Relaxed)))
}

/// The first level a title texture's staging buffer holds; `u32::MAX`
/// without one.
fn staged_from(resource: This) -> u32 {
    let key = resource as usize;
    let map = staging_shard(key)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.as_ref()
        .and_then(|map| map.get(&key))
        .map_or(u32::MAX, |s| s.first)
}

/// Whether the levels from `first` on of `resource`'s host copy were filled
/// from the bytes title memory holds now: an upload would bring nothing new.
/// (Of 787 repeated uploads of a frame that streams 398 were equal in every
/// byte, and a texture uploaded again costs a staging buffer, a detiling and
/// a copy more than this look.)
pub(crate) fn unchanged(resource: This, first: u32) -> bool {
    compare_source(resource, first).0
}

/// Where the bytes a look is to read lie (address, bytes), their
/// fingerprint and whether they are all zero.
pub(crate) type SourcePrint = ((u64, u64), (u64, bool));

/// Whether the host copy of `resource` was filled from the bytes title
/// memory holds now (its levels from `first` on), and, if so, the
/// fingerprint of those bytes for the looks that follow, from this very
/// read.
pub(crate) fn compare_source(resource: This, first: u32) -> (bool, Option<SourcePrint>) {
    let Some(copy) = crate::resource::made_copy(resource) else {
        return (false, None);
    };
    let Some(crate::resource::Held {
        first: from,
        hash: held,
        ..
    }) = *copy.holds.lock().unwrap_or_else(|e| e.into_inner())
    else {
        return (false, None);
    };
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else {
        return (false, None);
    };
    let Some(layout) = crate::resource::texture_layout(&desc) else {
        return (false, None);
    };
    let layout = &layout.planes[0].layout;
    if from > crate::resource::read_from(layout, first).max(copy.base) {
        return (false, None);
    }
    let size = layout.bytes_from(from) as usize;
    if crate::um::touches_card(memory as usize, size) {
        return (false, None);
    }
    let looked = layout.bytes_from(crate::resource::read_from(layout, first).max(copy.base)) as usize;
    with_read(size, |read| {
        let got = crate::host::read_there(memory, read);
        if got == 0 {
            return (false, None);
        }
        let (hash, blank) = digest_and_zero(read);
        if hash != held {
            return (false, None);
        }
        let print = (got == size && looked != 0 && looked <= size).then(|| {
            (
                (memory as u64, looked as u64),
                print_of(&read[..looked], (looked == size).then_some((hash, blank))),
            )
        });
        (true, print)
    })
}

/// The fingerprint of the bytes the host copy `view` shows was filled
/// from, if it was filled from the `bytes` at the start of the texture's
/// memory that a look reads and that is known: what the memory has to
/// show for the copy to hold it. (The fingerprint a slot keeps is of the
/// memory when the upload was asked for; the upload reads it later, when
/// its list is submitted or a thread of [`ahead`] gets to it, and the
/// title may write in between and again afterwards: tint palettes it
/// rewrites every few frames came back to the bytes of the asking while
/// the copy had been filled from what lay there in the middle of the
/// rewriting, and no look found anything to do for the rest of the run.)
pub(crate) fn held_print(view: &crate::descriptor::View, bytes: u64) -> Option<u64> {
    let held = (*crate::descriptor::host::shown_copy(view)?
        .holds
        .lock()
        .unwrap_or_else(|e| e.into_inner()))?;
    (held.print != 0 && held.bytes == bytes).then_some(held.print)
}

/// Where the levels from `first` on of a title texture are: address and
/// bytes.
pub(crate) fn title_span(resource: This, first: u32) -> Option<(u64, u64)> {
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let layout = crate::resource::texture_layout(&desc)?;
    let layout = &layout.planes[0].layout;
    Some((
        memory as u64,
        layout.bytes_from(crate::resource::read_from(layout, first)),
    ))
}

pub(crate) fn is_staged(resource: This) -> bool {
    let key = resource as usize;
    let map = staging_shard(key)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.as_ref().is_some_and(|map| map.contains_key(&key))
}

/// The bytes of a title texture's memory, and whether all of it is mapped,
/// if the texture has been staged for upload.
/// (Whether it is mapped is asked only if `ask`; else it counts as mapped.)
pub(crate) fn staged(resource: This, ask: bool) -> Option<(u64, bool)> {
    let key = resource as usize;
    let s = {
        let map = staging_shard(key)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.as_ref()?.get(&key)?.clone()
    };
    Some((s.read as u64, !ask || gpu_mapped(s.memory, s.read)))
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
/// It says whether the backing exists, not that a CPU load of it will
/// succeed: a physical VRAM alias can be absent from the CPU working set
/// while resident, and its bits in the table go just after its mapping does.
/// `Memory::land` asks it before it reads a header all the same: a read of a
/// page gone by then gives zeros, which is no structure (see there).
pub(crate) fn gpu_mapped(at: *const u8, len: usize) -> bool {
    (crate::um::resident(at as usize, len)) || committed(at, len)
}

#[track_caller]
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    let _cost = cost(0);
    if len == 0 {
        return true;
    }
    if let Some(there) = crate::um::lazy::there(at as usize, len) {
        return there;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
#[track_caller]
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    const KERNEL_PAGE: usize = 4096;
    if !crate::um::lazy::touches(at, len) {
        return readable_plain(at, len, all);
    }
    let of = at.saturating_add(len - 1) / KERNEL_PAGE - at / KERNEL_PAGE + 1;
    let (mut there, mut done) = (0, 0);
    while done < len {
        let (piece, n) = crate::um::lazy::run(at + done, len - done);
        let pages = (at + done + n - 1) / KERNEL_PAGE - (at + done) / KERNEL_PAGE + 1;
        match piece {
            crate::um::lazy::Piece::Through(_) => there += pages,
            crate::um::lazy::Piece::Hole => {
                if all {
                    return (there, of);
                }
            }
            crate::um::lazy::Piece::Plain => {
                let (found, asked) = readable_plain(at + done, n, all);
                there += found;
                if all && found != asked {
                    return (there, of);
                }
            }
        }
        done += n;
    }
    (there.min(of), of)
}

#[track_caller]
fn readable_plain(at: usize, len: usize, all: bool) -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const KERNEL_PAGE: usize = 4096;
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            // Bit 0 of the answer: the page is in the working set.
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(((page + i) * KERNEL_PAGE) as *const u8, &mut byte) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries for the
/// slots whose texture is away, which are asked again and again).
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    let end = start.saturating_add(len);
    if crate::um::resident(start, len) {
        return len as u64;
    }
    // Streamed textures lie in views of physical pages, of which the runtime
    // knows which are there: one look, where the host was asked for every
    // 64 KiB of the texture (and once more for each that is not there).
    if let Some(there) = crate::inplace::shown_bytes(start, len) {
        return there;
    }
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    // By 64 KiB block, one page asked of each: the title's memory is mapped in
    // blocks of that size (the console's page), and the answer is a measure of
    // how much of a texture has arrived, not a promise that every byte can be
    // read (the upload reads through the kernel). By page, a texture half there
    // cost a failed kernel read for each of its missing pages, every frame it
    // stayed due: 1,663 textures "uploaded in part" kept the pass over the
    // heap's views at 90-160 ms a frame (run 81).
    const BLOCK: usize = 64 << 10;
    let mut there = 0u64;
    let mut block = start & !(BLOCK - 1);
    while block < end {
        let (lo, hi) = (block.max(start), block.saturating_add(BLOCK).min(end));
        if readable(lo, 1, true).0 == 1 {
            there += (hi - lo) as u64;
        }
        block = block.saturating_add(BLOCK);
    }
    there
}

/// The staging state of a title texture, made on first use.
fn staging(
    resource: This,
    copy: &crate::resource::HostTexture,
    first: u32,
) -> Option<Arc<Staging>> {
    let texture = &copy.texture;
    // Fast-path hit check under STAGING, then drop the lock before computing
    // footprints and allocating a host staging buffer / pool block (which can
    // take 15-27 ms in Wine/vkd3d/RADV and previously stalled `unstage` under
    // `TEXTURES.read()` in the sweep, cascading into `Drop for Resource`).
    let key = resource as usize;
    let shard = staging_shard(key);
    {
        let map = shard.read().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = map.as_ref().and_then(|m| m.get(&key))
            && s.first <= first.max(copy.base)
            && s.serial == copy.serial
        {
            return Some(s.clone());
        }
    }
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let Some(layout) = crate::resource::texture_layout(&desc).map(|t| t.planes[0].layout.clone())
    else {
        once!(
            ?desc,
            "texture contents without a console layout not uploaded"
        );
        return None;
    };
    if !layout.addressable() {
        once!(?desc, "texture contents in an unaddressable mode not uploaded");
        return None;
    }
    let host = host()?;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let level0 = copy.base;
    let mips = level0 + u32::from(d.MipLevels);
    let first = crate::resource::read_from(&layout, first)
        .max(level0)
        .min(mips - 1);
    let read = layout.bytes_from(first) as usize;
    let count = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips - first
    } else {
        (mips - first) * u32::from(d.DepthOrArraySize)
    };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            first - level0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    let (piece, buffer, base, data) = match crate::pool::staging(host, total) {
        Some((piece, buffer, base, data)) => (Some(piece), buffer, base, data),
        None => {
            if crate::residency::upload_refused() {
                crate::residency::note_staging_deferred();
                return None;
            }
            let (buffer, data) = host.texture_staging(total)?;
            crate::host::name(&buffer, || {
                format!(
                    "staging of {resource:?} {}x{}x{} f{}",
                    d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                )
            });
            (None, buffer, 0, data)
        }
    };
    tracing::debug!(?desc, total, "texture contents uploaded from title memory");
    STAGED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    STAGED[1].fetch_add(total, std::sync::atomic::Ordering::Relaxed);
    let s = Arc::new(Staging {
        buffer,
        base,
        from_recheck: Default::default(),
        _piece: piece,
        data,
        footprints,
        rows,
        layout,
        mips,
        first,
        level0,
        partly_first: std::sync::atomic::AtomicU32::new(first),
        valid_first: std::sync::atomic::AtomicU32::new(first),
        read,
        serial: copy.serial,
        holds: copy.holds.clone(),
        once: std::sync::atomic::AtomicBool::new(PICKING.get().is_some()),
        bytes: total,
        shape: desc.shape(),
        memory,
        last: Mutex::default(),
        dirty: std::sync::atomic::AtomicBool::new(true),
        dirty_levels: std::sync::atomic::AtomicU32::new(u32::MAX),
        uploaded: std::sync::atomic::AtomicBool::new(false),
        staged: std::sync::atomic::AtomicBool::new(false),
        used: std::sync::atomic::AtomicU64::new(crate::host::moment()),
        expected: std::sync::atomic::AtomicU64::new(0),
    });
    let (chosen, retired) = {
        let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(existing) = map.get(&key)
            && existing.first <= first
            && existing.serial == copy.serial
        {
            (existing.clone(), Some(s))
        } else {
            let prev = map.insert(key, s.clone());
            (s, prev)
        }
    };
    if let Some(old) = retired {
        crate::host::retire(old);
    }
    Some(chosen)
}

#[cfg(test)]
mod title_memory_tests {
    use super::with_title;

    /// Title memory whose tail is reserved and not committed reads through
    /// the copy as its bytes and then zeros, without a fault; so does
    /// memory a page of which is taken away between two reads, and the
    /// zeros are zeros whatever the read buffer held before.
    #[test]
    fn an_uncommitted_tail_reads_as_zeros() {
        use windows_sys::Win32::System::Memory::*;
        const HEAD: usize = 0xb_0000;
        const SIZE: usize = 0x20_0000;
        // SAFETY: a private reservation of our own; only committed pages
        // are written in place, and nothing else reads them in place.
        unsafe {
            // The read buffer holds something else first.
            let other = vec![0x77u8; SIZE];
            with_title(other.as_ptr(), SIZE, |bytes| {
                assert!(bytes.iter().all(|&b| b == 0x77))
            });
            let base =
                VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            assert_eq!(
                VirtualAlloc(base.cast(), HEAD, MEM_COMMIT, PAGE_READWRITE),
                base.cast()
            );
            base.write_bytes(0x5a, HEAD);
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..HEAD].iter().all(|&b| b == 0x5a), "what is mapped");
                assert!(bytes[HEAD..].iter().all(|&b| b == 0), "what is not: zeros");
            });
            // The title takes a page in the middle away: zeros from then
            // on, the rest as before.
            assert_ne!(
                VirtualFree(base.add(0x4_0000).cast(), 0x1_0000, MEM_DECOMMIT),
                0
            );
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..0x4_0000].iter().all(|&b| b == 0x5a));
                assert!(bytes[0x4_0000..0x5_0000].iter().all(|&b| b == 0));
                assert!(bytes[0x5_0000..HEAD].iter().all(|&b| b == 0x5a));
                assert!(bytes[HEAD..].iter().all(|&b| b == 0));
            });
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// The texture both device-loss runs named last (16 texels wide, 4 or 8
    /// high, format 10, layout 0x100, console flags 0x300000; its memory
    /// began 0x300 into a page in run 73 and 0x700 in run 72, and here also
    /// 0xf00, so that a page line runs through it): what the detiling is
    /// given and what it writes are the same read in place and read through
    /// the copy, and the rows it writes end where the staging buffer the
    /// host sizes for it ends (896 bytes for 4 rows of 128 bytes 256 apart,
    /// 1,920 for 8).
    #[test]
    fn the_small_texture_of_runs_72_and_73_detiles_the_same_both_ways() {
        use windows_sys::Win32::System::Memory::*;
        for (height, within) in [(4u32, 0x300usize), (8, 0x700), (4, 0xf00), (8, 0xf00)] {
            // The description as the log printed it, word for word.
            let words: [u32; 14] = [
                3, 0, 0, 0, 16, 0, height, 65537, 10, 1, 0, 256, 3_145_728, 0,
            ];
            // SAFETY: fourteen words are a resource description (56 bytes,
            // plain numbers).
            let desc: crate::resource::ResourceDesc = unsafe { std::mem::transmute(words) };
            let layout = crate::resource::texture_layout(&desc)
                .expect("a console layout")
                .planes[0]
                .layout
                .clone();
            let size = layout.size as usize;
            let (row, pitch) = (16 * 8, 256usize);
            assert!(
                size >= row * height as usize,
                "the layout holds every texel"
            );
            // Committed pages and a reserved one after them; the texture
            // begins `within` bytes into the first, as the title placed it.
            // SAFETY: our own reservation; the committed part is written
            // and read in place, by this thread alone.
            unsafe {
                let pages = size.div_ceil(4096) + 1;
                let base = VirtualAlloc(
                    std::ptr::null(),
                    (pages + 1) * 4096,
                    MEM_RESERVE,
                    PAGE_NOACCESS,
                )
                .cast::<u8>();
                assert!(!base.is_null());
                assert_eq!(
                    VirtualAlloc(base.cast(), pages * 4096, MEM_COMMIT, PAGE_READWRITE),
                    base.cast()
                );
                for i in 0..pages * 4096 {
                    base.add(i).write((i * 7 + i / 251) as u8);
                }
                let memory = base.add(within);
                let in_place = std::slice::from_raw_parts(memory, size);
                // The bytes: the same in place and through the copy.
                with_title(memory, size, |copied| assert_eq!(copied, in_place));
                // What the detiling writes: the same, and inside the bytes
                // the host's staging buffer for this texture has.
                let staged = (height as usize - 1) * pitch + row;
                assert_eq!(staged, if height == 4 { 896 } else { 1920 });
                let detile = |tiled: &[u8]| {
                    // The slice `Staging::detile` hands over: whole rows.
                    let mut linear = vec![0xeeu8; pitch * height as usize];
                    layout
                        .detile(tiled, 0, 0, &mut linear, pitch, pitch * height as usize)
                        .expect("detiled");
                    linear
                };
                let direct = detile(in_place);
                let through = with_title(memory, size, |copied| detile(copied));
                assert_eq!(direct, through);
                for y in 0..height as usize {
                    assert!(
                        direct[y * pitch..][..row].iter().any(|&b| b != 0xee),
                        "row {y} written"
                    );
                    assert!(
                        direct[y * pitch + row..(y + 1) * pitch]
                            .iter()
                            .all(|&b| b == 0xee),
                        "nothing past row {y}"
                    );
                }
                // A buffer of exactly the staged bytes is enough.
                let mut exact = vec![0u8; staged];
                layout
                    .detile(in_place, 0, 0, &mut exact, pitch, pitch * height as usize)
                    .expect("the staging buffer's bytes are enough");
                assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
            }
        }
    }
}

#[cfg(test)]
mod prelude_upload_tests {
    use super::claim_upload;
    use std::sync::atomic::{AtomicBool, Ordering::Release};

    #[test]
    fn first_upload_clean_skip_and_immediate_same_frame_reupload() {
        let uploaded = AtomicBool::new(false);
        let dirty = AtomicBool::new(true);

        // Frame 1: first upload runs after refresh() detiled into staging.
        assert_eq!(claim_upload(&uploaded, &dirty), Some(true));
        // Second list in the same submission skips redundant copy.
        assert_eq!(claim_upload(&uploaded, &dirty), None);

        // Frame 2: texture unchanged — refresh() does not detile, prelude skips.
        assert_eq!(claim_upload(&uploaded, &dirty), None);

        // Frame 3: texture changed — refresh()/detile() runs BEFORE claim_upload,
        // so upload is claimed on the exact same frame (0 frames late).
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));

        // Frame 4: consecutive change (e.g. refresh_front() on every frame)
        // must also upload immediately, never alternating upload/skip.
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
    }

    #[test]
    fn three_buffer_ring_never_displays_stale_frame() {
        let ring: [(AtomicBool, AtomicBool); 3] =
            std::array::from_fn(|_| (AtomicBool::new(false), AtomicBool::new(true)));
        let mut gpu_frame = [0u32; 3];

        // 12 decoded frames cycling through the 3-buffer ring (like Bink intro),
        // with frame 5 repeated once to exercise the clean-frame transition.
        let schedule = [
            (0, 1, true),
            (1, 2, true),
            (2, 3, true),
            (0, 4, true),
            (1, 5, true),
            (1, 5, false), // held frame: unchanged
            (2, 6, true),
            (0, 7, true),
            (1, 8, true), // immediately after held frame: must NOT be stale!
            (2, 9, true),
            (0, 10, true),
            (1, 11, true),
        ];

        for (slot, video_frame, changed) in schedule {
            let (uploaded, dirty) = &ring[slot];
            if changed {
                dirty.store(true, Release);
            }
            if claim_upload(uploaded, dirty).is_some() {
                gpu_frame[slot] = video_frame;
            }
            assert_eq!(
                gpu_frame[slot], video_frame,
                "slot {slot} displayed stale frame {} instead of {video_frame}",
                gpu_frame[slot]
            );
        }
    }
}

#[cfg(test)]
mod gpu_written_tests {
    use super::{GpuWritten, low_bits, part_sent};
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;

    fn texture(levels: u16, layers: u16) -> GpuWritten {
        GpuWritten::of(&D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: layers,
            MipLevels: levels,
            ..Default::default()
        })
    }

    /// The baked decoration (256x256, nine levels): a draw list asks for
    /// its upload, a bake list recorded after it copies level after level
    /// and is submitted first. While the bake is being recorded there are
    /// still levels for an upload to bring; once it is recorded there are
    /// none; and only once it is submitted does the draw list's upload
    /// leave the levels out, all of them.
    #[test]
    fn a_bake_recorded_later_and_submitted_first_keeps_every_level() {
        let written = texture(9, 1);
        assert_eq!(written.submitted_of(0, 9), 0);
        let mut of_the_list = 0;
        for level in 0..9 {
            assert_eq!(written.whole_from.load(Relaxed), 9, "level {level}");
            of_the_list |= written.record(Some(level));
        }
        assert_eq!(of_the_list, 0x1ff);
        assert_eq!(written.whole_from.load(Relaxed), 0);
        // Recorded, not submitted: an upload submitted now runs before it.
        assert_eq!(written.submitted_of(0, 9), 0);
        assert_eq!(written.submit(of_the_list), Some(0));
        assert_eq!(written.submitted_of(0, 9), low_bits(9));
        assert!((0..9).all(|i| !part_sent(i, u32::MAX, low_bits(9))));
    }

    /// A texture streamed bigger (twelve levels): the title reads the three
    /// large levels into memory and copies the nine small ones from the
    /// smaller texture. The upload is still asked for, for a view of every
    /// level and for one of the small levels with a large one; it brings
    /// the large levels and leaves the copied ones out.
    #[test]
    fn a_texture_streamed_bigger_is_uploaded_but_for_its_copied_levels() {
        let written = texture(12, 1);
        let mut of_the_list = 0;
        for level in (3..12).rev() {
            of_the_list |= written.record(Some(level));
        }
        assert_eq!(written.whole_from.load(Relaxed), 3);
        assert_eq!(written.submit(of_the_list), Some(3));
        let spared = written.submitted_of(0, 12);
        assert_eq!(spared, 0xff8);
        let sent: Vec<usize> = (0..12)
            .filter(|&i| part_sent(i, u32::MAX, spared))
            .collect();
        assert_eq!(sent, [0, 1, 2]);
        // A staging buffer that begins at the host copy's level 2: its
        // part 0 is that level, its part 1 the first copied one.
        assert_eq!(written.submitted_of(2, 10), 0x3fe);
        // Only a copied level changed: nothing is left to send.
        assert!((0..12).all(|i| !part_sent(i, 1 << 5, spared)));
    }

    /// Layers: whole from a level on only when every layer has it; a copy
    /// of the whole texture writes every subresource; another plane's
    /// subresources are no upload's.
    #[test]
    fn layers_planes_and_whole_copies() {
        let cube = texture(3, 6);
        for layer in 0..6 {
            assert_eq!(cube.whole_from.load(Relaxed), 3);
            assert_eq!(cube.record(Some(layer * 3 + 2)), 1 << (layer * 3 + 2));
        }
        assert_eq!(cube.whole_from.load(Relaxed), 2);
        assert_eq!(cube.record(Some(18)), 0, "the second plane's first");
        assert_eq!(cube.record(None), low_bits(18));
        assert_eq!(cube.whole_from.load(Relaxed), 0);
        let whole = texture(7, 1);
        assert_eq!(whole.record(None), 0x7f);
        let most = texture(8, 8);
        assert_eq!(most.record(Some(63)), 1 << 63);
        assert_eq!(most.record(None), u64::MAX);
        assert_eq!(most.whole_from.load(Relaxed), 0);
    }

    /// More than 64 subresources are not told apart: nothing is recorded,
    /// so nothing is spared (the texture is left alone whole once a copy
    /// is recorded, as it was: `title_levels_left`).
    #[test]
    fn a_long_array_is_not_told_apart() {
        let long = texture(9, 8);
        assert_eq!(long.record(Some(3)), 0);
        assert_eq!(long.record(Some(70)), 0);
        assert_eq!(long.record(None), 0);
        assert_eq!(long.recorded.load(Relaxed), 0);
        assert_eq!(long.whole_from.load(Relaxed), 9);
        assert_eq!(long.submitted_of(0, 72), 0);
    }

    #[test]
    fn gpu_written_submit_only_reports_complete_mip_tail() {
        let written = texture(6, 1);
        assert!(!written.any_recorded());
        // Copying mip 0 alone does not cover the mip tail 1..6.
        let mip0 = written.record(Some(0));
        assert!(written.any_recorded());
        assert_eq!(written.submit(mip0), None);
        // Once mips 3..6 are submitted, the sharpest complete tail starts at 3.
        let mut tail = 0;
        for level in 3..6 {
            tail |= written.record(Some(level));
        }
        assert_eq!(written.submit(tail), Some(3));
        // Filling the remaining gap 1..3 makes the whole texture complete from 0.
        let gap = written.record(Some(1)) | written.record(Some(2));
        assert_eq!(written.submit(gap), Some(0));
    }

    /// Past the 32nd part every part counts as changed, and one a list
    /// copied into is still left out; past the 64th none is.
    #[test]
    fn parts_past_the_changed_levels_mask() {
        assert!(part_sent(40, 0, 0));
        assert!(!part_sent(40, 0, 1 << 40));
        assert!(part_sent(3, 1 << 3, 1 << 40));
        assert!(!part_sent(3, 1 << 4, 0));
        assert!(part_sent(64, 0, u64::MAX));
    }
}

/// How long this PC's card takes to make the allocations a staged texture needs, for
/// `cargo test -p victory-gpu allocation_costs -- --ignored --nocapture`.
#[cfg(test)]
mod allocation_costs {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn texture(size: u32) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size),
            Height: size,
            DepthOrArraySize: 1,
            MipLevels: 0,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        }
    }

    fn buffer(size: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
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
            ..Default::default()
        }
    }

    fn committed(
        device: &ID3D12Device,
        kind: D3D12_HEAP_TYPE,
        flags: D3D12_HEAP_FLAGS,
        desc: &D3D12_RESOURCE_DESC,
    ) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: kind,
            ..Default::default()
        };
        let state = if kind == D3D12_HEAP_TYPE_UPLOAD {
            D3D12_RESOURCE_STATE_GENERIC_READ
        } else {
            D3D12_RESOURCE_STATE_COMMON
        };
        let mut out = None;
        // SAFETY: plain creation.
        unsafe { device.CreateCommittedResource(&heap, flags, desc, state, None, &mut out) }
            .expect("committed");
        out.unwrap()
    }

    fn timed(
        what: &str,
        n: usize,
        threads: usize,
        make: &(dyn Fn(usize) -> ID3D12Resource + Sync),
    ) {
        let began = crate::clock::Instant::now();
        let all: Vec<_> = std::thread::scope(|s| {
            (0..threads)
                .map(|t| s.spawn(move || (t..n).step_by(threads).map(make).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let took = began.elapsed().as_secs_f64() * 1e3;
        println!(
            "{what}, {threads} thread(s): {n} in {took:.1} ms, {:.0} us each",
            took * 1e3 / n as f64
        );
        drop(all);
    }

    /// What a look at how much of a texture is there costs: by questions to
    /// the host, and by the runtime's record of its views.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn look_costs() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        const BLOCK: usize = 64 << 10;
        for (name, blocks, there) in [
            ("350 KB, all there", 6, 6),
            ("22 MB, all there", 350, 350),
            ("22 MB, 1 MB there", 350, 16),
        ] {
            let make = || {
                // SAFETY: a reservation of our own, of which the first part
                // is committed and touched.
                unsafe {
                    let at = VirtualAlloc(
                        std::ptr::null(),
                        blocks * BLOCK,
                        MEM_RESERVE,
                        PAGE_READWRITE,
                    );
                    VirtualAlloc(at, there * BLOCK, MEM_COMMIT, PAGE_READWRITE);
                    std::ptr::write_bytes(at.cast::<u8>(), 1, there * BLOCK);
                    at as usize
                }
            };
            let (asked, noted) = (make(), make());
            for block in 0..there {
                crate::title_memory_view(noted + block * BLOCK, BLOCK, 9, 0);
            }
            for (how, at) in [("asking the host", asked), ("by the views", noted)] {
                const N: u32 = 200;
                let began = crate::clock::Instant::now();
                for _ in 0..N {
                    assert_eq!(
                        super::mapped_bytes(at as *const u8, blocks * BLOCK),
                        (there * BLOCK) as u64
                    );
                }
                println!(
                    "{name}, {how}: {:.1} us a look",
                    began.elapsed().as_secs_f64() * 1e6 / f64::from(N)
                );
            }
            crate::inplace::views_gone(noted, blocks * BLOCK);
        }
    }

    /// The digest tells every length and every changed byte apart, zeros
    /// among them.
    #[test]
    fn a_digest_tells_bytes_apart() {
        use super::digest;
        let zeros = [0u8; 400];
        let mut seen: Vec<super::Digest> = (0..400).map(|n| digest(&zeros[..n])).collect();
        for at in 0..400 {
            for value in [1u8, 0x80, 0xff] {
                let mut bytes = zeros;
                bytes[at] = value;
                seen.push(digest(&bytes));
            }
        }
        let text: Vec<u8> = (0..400u32).map(|i| ((i * 37) >> 2) as u8).collect();
        for at in 0..399 {
            let mut bytes = text.clone();
            bytes.swap(at, at + 1);
            if bytes != text {
                seen.push(digest(&bytes));
            }
        }
        seen.push(digest(&text));
        let n = seen.len();
        seen.sort_unstable_by_key(|d| d.0);
        seen.dedup();
        assert_eq!(seen.len(), n);
        assert_eq!(digest(&text), digest(&text.clone()));
    }

    #[test]
    fn digest_and_zero_across_tiers() {
        let check = |f: fn(&[u8]) -> (super::Digest, bool)| {
            let zeros = vec![0u8; 600];
            for n in [0, 1, 15, 16, 17, 63, 64, 65, 128, 255, 256, 257, 600] {
                assert!(f(&zeros[..n]).1);
            }
            for &n in &[1usize, 15, 16, 63, 64, 65, 255, 256, 257, 513] {
                for pos in [0, n / 2, n - 1] {
                    let mut buf = vec![0u8; n];
                    buf[pos] = 0x40;
                    let (d, zero) = f(&buf);
                    assert!(!zero && d != f(&zeros[..n]).0);
                }
            }
            let text: Vec<u8> = (0..300u32).map(|i| ((i * 37) >> 2) as u8).collect();
            let mut seen: Vec<u128> = (0..300).map(|n| f(&zeros[..n]).0.0).collect();
            for at in 0..299 {
                let mut b = text.clone();
                b.swap(at, at + 1);
                if b != text {
                    seen.push(f(&b).0.0);
                }
            }
            seen.push(f(&text).0.0);
            let total = seen.len();
            seen.sort_unstable();
            seen.dedup();
            assert_eq!(seen.len(), total);
        };
        check(super::digest_and_zero);
        check(super::digest_and_zero_scalar);
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("aes")
                && std::arch::is_x86_feature_detected!("sse4.1")
            {
                check(|b| unsafe { super::digest_and_zero_aesni(b) });
            }
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("vaes")
                && std::arch::is_x86_feature_detected!("aes")
            {
                check(|b| unsafe { super::digest_and_zero_vaes512(b) });
            }
        }
    }

    /// What a texture met for the first time costs, by step, in
    /// milliseconds a megabyte on one thread: for whether a store of
    /// detiled copies on disk could be worth it (its key is a hash of the
    /// title's bytes, so reading and hashing them stay; `VICTORY_BENCH_FILE`
    /// is a big file to read past the system's cache).
    #[test]
    #[ignore = "a measurement, not a check"]
    fn cold_texture_costs() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let desc = [
            3u32, 0, 0, 0, 1024, 0, 1024, 0xb_0001, 98, 1, 0, 0x105, 0, 0,
        ];
        // SAFETY: 56 bytes in the description's layout.
        let desc = unsafe {
            desc.as_ptr()
                .cast::<crate::resource::ResourceDesc>()
                .read_unaligned()
        };
        let layout = crate::resource::texture_layout(&desc).unwrap().planes[0]
            .layout
            .clone();
        let size = layout.size as usize;
        let title: Vec<u8> = (0..size)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let (_buffer, up) = host.upload_buffer(2 * layout.size).unwrap();
        // SAFETY: the mapping.
        let up = unsafe { std::slice::from_raw_parts_mut(up, 2 * size) };
        let mut read = vec![0u8; size];
        const N: u32 = 200;
        let per_mb =
            |t: std::time::Duration| t.as_secs_f64() * 1e3 / (f64::from(N) * size as f64 / 1e6);
        let timed = |what: &str, f: &mut dyn FnMut()| {
            f();
            let started = crate::clock::Instant::now();
            (0..N).for_each(|_| f());
            println!("{what}: {:.3} ms/MB", per_mb(started.elapsed()));
        };
        timed("read through the kernel or a safe copy", &mut || {
            std::hint::black_box(crate::host::read_into(title.as_ptr(), &mut read));
        });
        timed("blake3", &mut || {
            std::hint::black_box(blake3::hash(&title));
        });
        timed("digest", &mut || {
            std::hint::black_box(super::digest(&title));
        });
        timed("detiled into upload memory", &mut || {
            let mut at = 0;
            for (mip, m) in layout.mips.iter().enumerate() {
                let pitch = (m.width as usize * 16).next_multiple_of(256);
                let len = pitch * m.height as usize;
                layout
                    .detile(&title, mip as u32, 0, &mut up[at..at + len], pitch, len)
                    .unwrap();
                at += len.next_multiple_of(512);
            }
        });
        timed("copied into upload memory", &mut || {
            up[..size].copy_from_slice(&title)
        });
        if let Some(file) = std::env::var_os("VICTORY_BENCH_FILE") {
            use std::os::windows::fs::{FileExt, OpenOptionsExt};
            const NO_BUFFERING: u32 = 0x2000_0000;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(NO_BUFFERING)
                .open(file)
                .unwrap();
            let len = file.metadata().unwrap().len();
            let mut block = vec![0u8; size + 4096];
            let skew = block.as_ptr().align_offset(4096);
            let n = size / 4096 * 4096;
            let mut at = 0u64;
            timed("read from the disk, one request at a time", &mut || {
                at = (at + 7919 * 4096 * 64) % (len - n as u64) / 4096 * 4096;
                file.seek_read(&mut block[skew..skew + n], at).unwrap();
            });
        }
    }

    #[test]
    #[ignore = "a measurement, not a check"]
    fn allocation_costs() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let device = &host.device;
        let not_zeroed = D3D12_HEAP_FLAG_CREATE_NOT_ZEROED;
        const N: usize = 1000;
        for size in [128u32, 512, 1024] {
            let (t, b) = (
                texture(size),
                buffer(u64::from(size * size) * 4 / 3 + 65536),
            );
            println!("-- BC7 {size}x{size}");
            for threads in [1, 4, 8] {
                timed("texture committed", N, threads, &|_| {
                    committed(device, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_NONE, &t)
                });
                timed("texture committed not zeroed", N, threads, &|_| {
                    committed(device, D3D12_HEAP_TYPE_DEFAULT, not_zeroed, &t)
                });
                let mapped = |flags| {
                    let b = &b;
                    move |_| {
                        let r = committed(device, D3D12_HEAP_TYPE_UPLOAD, flags, b);
                        let mut data = std::ptr::null_mut();
                        // SAFETY: a live upload buffer.
                        unsafe { r.Map(0, None, Some(&mut data)) }.unwrap();
                        // SAFETY: the first byte of the mapping (its first touch).
                        unsafe { data.cast::<u8>().write_volatile(1) };
                        r
                    }
                };
                timed(
                    "staging committed and mapped",
                    N,
                    threads,
                    &mapped(D3D12_HEAP_FLAG_NONE),
                );
                timed(
                    "staging committed and mapped, not zeroed",
                    N,
                    threads,
                    &mapped(not_zeroed),
                );
            }
            // SAFETY: plain query.
            let info = unsafe { device.GetResourceAllocationInfo(0, &[t]) };
            let per_heap = ((64u64 << 20) / info.SizeInBytes).max(1) as usize;
            let heaps: Vec<ID3D12Heap> = (0..N.div_ceil(per_heap))
                .map(|_| {
                    let desc = D3D12_HEAP_DESC {
                        SizeInBytes: per_heap as u64 * info.SizeInBytes,
                        Properties: D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        },
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | not_zeroed,
                        ..Default::default()
                    };
                    let mut heap = None;
                    // SAFETY: plain creation.
                    unsafe { device.CreateHeap(&desc, &mut heap) }.expect("heap");
                    heap.unwrap()
                })
                .collect();
            let place = |i: usize| {
                let mut out: Option<ID3D12Resource> = None;
                let at = (i % per_heap) as u64 * info.SizeInBytes;
                // SAFETY: a part of a live heap no other texture has.
                unsafe {
                    device.CreatePlacedResource(
                        &heaps[i / per_heap],
                        at,
                        &t,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut out,
                    )
                }
                .expect("placed");
                out.unwrap()
            };
            timed("texture placed in 64 MB heaps", N, 1, &place);
            timed("texture placed in 64 MB heaps", N, 8, &place);
        }
    }

    #[test]
    fn first_nonzero_mip_clamps_zero_sharper_mips_until_filled() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        let desc = Desc {
            dimension: Dimension::Tex2d,
            width: 512,
            height: 512,
            depth: 1,
            mips: 9,
            element_bytes: 8, // BC1
            block: 4,
            samples: 1,
            swizzle: Swizzle(5),
        };
        let layout = Layout::new(&desc).expect("BC1 512x512 layout");
        assert!(layout.first_tail_mip >= 2);
        let mut tiled = vec![0u8; layout.size as usize];

        // Non-zero coarse mip tail only (offset 0..alignment) while mips 0..tail are zero.
        tiled[16] = 0x5A;
        assert_eq!(
            super::first_nonzero_mip(&layout, 0, &tiled),
            layout.first_tail_mip
        );
        assert_eq!(
            super::first_nonzero_mip(&layout, 1, &tiled),
            layout.first_tail_mip
        );

        // Once mip 1 receives pixels while mip 0 is still zero, clamp stops at mip 1.
        let mip1_off = layout.mips[1].offset as usize;
        tiled[mip1_off + 8] = 0xAB;
        assert_eq!(super::first_nonzero_mip(&layout, 0, &tiled), 1);
        assert_eq!(super::first_nonzero_mip(&layout, 1, &tiled), 1);

        // Once mip 0 receives pixels, clamp lifts cleanly to mip 0.
        let mip0_off = layout.mips[0].offset as usize;
        tiled[mip0_off + 32] = 0xFF;
        assert_eq!(super::first_nonzero_mip(&layout, 0, &tiled), 0);
    }

    #[test]
    fn tail_key_distinguishes_relocated_texture_from_unrelated_and_blank_memory() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        // 1024x1024 BC7 9-mip 64KB_S (standard streamed world road / decal texture).
        let desc = Desc {
            dimension: Dimension::Tex2d,
            width: 1024,
            height: 1024,
            depth: 1,
            mips: 9,
            element_bytes: 16, // BC7
            block: 4,
            samples: 1,
            swizzle: Swizzle(9), // SW_64KB_S
        };
        let layout = Layout::new(&desc).expect("BC7 1024x1024 layout");
        assert!(layout.first_tail_mip < desc.mips);
        let read_fm3 = layout.bytes_from(3) as usize;
        let read_fm0 = layout.bytes_from(0) as usize;

        // All-zero texture must never produce a TailKey.
        let zero_buf = vec![0u8; read_fm0];
        assert_eq!(super::tail_key_of(&layout, 3, &zero_buf), None);

        // Fill texture A ("manhole atlas") and texture B ("asphalt road") with distinct bytes.
        let mut buf_a = vec![0u8; read_fm0];
        let mut buf_b = vec![0u8; read_fm0];
        for (i, b) in buf_a.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37)) ^ 0xA5) as u8;
        }
        for (i, b) in buf_b.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(73)) ^ 0x3C) as u8;
        }

        // TailKey computed from fm=3 must match TailKey computed from fm=0 (invariant across
        // streaming sharper mips) and match a relocated copy of texture A.
        let key_fm3 = super::tail_key_of(&layout, 3, &buf_a[..read_fm3]).expect("non-zero tail");
        let key_fm0 = super::tail_key_of(&layout, 0, &buf_a[..read_fm0]).expect("non-zero tail");
        assert_eq!(key_fm3, key_fm0);
        assert_eq!(key_fm3.mip, layout.first_tail_mip);
        assert!(key_fm3.len > 0 && key_fm3.len <= 4096);

        let buf_a_relocated = buf_a.clone();
        assert!(super::matches_tail(
            buf_a_relocated.as_ptr() as u64,
            key_fm3
        ));
        assert!(!super::matches_tail(buf_b.as_ptr() as u64, key_fm3));
        assert!(!super::matches_tail(zero_buf.as_ptr() as u64, key_fm3));

        // Single-mip (no mip tail) texture also probes cleanly.
        let single_desc = Desc {
            mips: 1,
            width: 64,
            height: 64,
            swizzle: Swizzle(5), // SW_4KB_S
            ..desc
        };
        let single_layout = Layout::new(&single_desc).expect("single mip layout");
        let mut single_a = vec![0x42u8; single_layout.size as usize];
        let mut single_b = vec![0x99u8; single_layout.size as usize];
        let single_key = super::tail_key_of(&single_layout, 0, &single_a).expect("single tail");
        assert_eq!(single_key.mip, 0);
        assert!(super::matches_tail(single_a.as_ptr() as u64, single_key));
        assert!(!super::matches_tail(single_b.as_ptr() as u64, single_key));
        single_a[single_key.offset as usize] ^= 1;
        assert!(!super::matches_tail(single_a.as_ptr() as u64, single_key));
        let _ = &mut single_b;
    }

    #[test]
    fn refresh_levels_ignores_recycled_read_buffer_and_tracks_valid_first() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        let desc = Desc {
            dimension: Dimension::Tex2d,
            width: 512,
            height: 512,
            depth: 1,
            mips: 9,
            element_bytes: 8, // BC1
            block: 4,
            samples: 1,
            swizzle: Swizzle(5),
        };
        let layout = Layout::new(&desc).expect("BC1 512x512 layout");
        let n = desc.mips as usize;
        assert!(layout.first_tail_mip >= 2);
        let read_len = layout.size as usize;
        let make_parts = |version: u64, sealed: bool| -> Vec<(usize, usize, u64, bool)> {
            (0..n)
                .map(|i| {
                    let mip = &layout.mips[i];
                    let lo = mip.offset as usize;
                    let bytes = if mip.tail.is_some() {
                        layout.alignment
                    } else {
                        u64::from(mip.pitch) * u64::from(mip.rows) * u64::from(desc.element_bytes)
                    } as usize;
                    let hi = (lo + bytes).min(read_len);
                    (lo, hi, version, sealed)
                })
                .collect()
        };
        let parts = make_parts(1, true);
        let all_mask = (1u32 << n) - 1;

        // 1. Genuinely all-zero texture with a dirty/recycled `with_read` buffer:
        //    must NOT falsely clamp mip 0 using leftover garbage in `tiled`.
        let title_blank = vec![0u8; read_len];
        let mut recycled = vec![0xDEu8; read_len];
        let mut levels = vec![super::Level::default(); n];
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            0,
            10,
            &mut recycled,
            |lo, hi, dst| {
                dst.copy_from_slice(&title_blank[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(!out.raced);
        assert!(!out.clamped);
        assert_eq!(out.valid_first, 0);
        assert_eq!(out.dirty, all_mask);
        assert_eq!(detiled.len(), n);

        // 2. Zero sharper mips 0..first_tail_mip with non-zero tail, starting from
        //    an all-zero recycled buffer: must clamp all leading zero non-tail mips,
        //    skip detiling them, and report `valid_first == first_tail_mip`.
        let mut title = vec![0u8; read_len];
        title[16] = 0x5A; // tail block at offset 0
        let mut recycled_zero = vec![0u8; read_len];
        let mut levels = vec![super::Level::default(); n];
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            0,
            20,
            &mut recycled_zero,
            |lo, hi, dst| {
                dst.copy_from_slice(&title[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(!out.raced);
        assert!(out.clamped);
        assert_eq!(out.valid_first, layout.first_tail_mip);
        let expected_tail_mask = all_mask & !((1u32 << layout.first_tail_mip) - 1);
        assert_eq!(out.dirty, expected_tail_mask);
        assert!(detiled.iter().all(|&i| i >= layout.first_tail_mip as usize));
        for i in 0..layout.first_tail_mip as usize {
            assert!(levels[i].hash.is_none());
            assert!(levels[i].blank);
        }

        // 3. Incremental refresh: coarser tail mips are cached clean (`same`),
        //    mip 1 arrives non-zero while mip 0 is still zero (and any interior
        //    non-tail mips `2..first_tail_mip` are still zero). Must NOT re-read
        //    cached tail mips, must detile mip 1 plus flush interior zero mips
        //    `2..first_tail_mip`, and must keep mip 0 clamped.
        let mip1_off = layout.mips[1].offset as usize;
        title[mip1_off + 8] = 0xAB;
        let mut recycled_garbage = vec![0x77u8; read_len];
        let mut copied_ranges = Vec::new();
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            1,
            21,
            &mut recycled_garbage,
            |lo, hi, dst| {
                copied_ranges.push((lo, hi));
                dst.copy_from_slice(&title[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(out.clamped);
        assert_eq!(out.valid_first, 1);
        let expected_step3_mask = ((1u32 << layout.first_tail_mip) - 1) & !1u32;
        assert_eq!(out.dirty, expected_step3_mask);
        detiled.sort_unstable();
        assert_eq!(detiled, (1..layout.first_tail_mip as usize).collect::<Vec<_>>());
        let tail_range = (
            parts[layout.first_tail_mip as usize].0,
            parts[layout.first_tail_mip as usize].1,
        );
        assert!(!copied_ranges.contains(&tail_range));
        assert!(out.skipped_bytes > 0);
        assert!(levels[0].hash.is_none());

        // 4. Mip 0 arrives non-zero: clamp lifts cleanly to 0 and only mip 0 detiles.
        let mip0_off = layout.mips[0].offset as usize;
        title[mip0_off + 32] = 0xFF;
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            1,
            22,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&title[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(!out.clamped);
        assert_eq!(out.valid_first, 0);
        assert_eq!(out.dirty, 1 << 0);
        assert_eq!(detiled, vec![0]);

        // 5. Interior zero mip (mip 0 non-zero, mip 1 all-zero, tail non-zero):
        //    mip 1 is NOT a leading zero mip and must be flushed/detiled rather
        //    than left uninitialized under `valid_first == 0`.
        let mut interior = vec![0u8; read_len];
        interior[16] = 0x5A;
        interior[mip0_off + 32] = 0xEE;
        let mut levels = vec![super::Level::default(); n];
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            0,
            30,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&interior[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(!out.clamped);
        assert_eq!(out.valid_first, 0);
        assert_eq!(out.dirty, all_mask);
        assert!(detiled.contains(&1));

        // 5b. Cached-clean non-zero mip 0 while mip 1 zeroes out in an incremental
        //     refresh: cached mip 0 must still flush deferred zero mip 1.
        let mut full = title.clone();
        let mut levels = vec![super::Level::default(); n];
        let _ = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            0,
            31,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&full[lo..hi]);
                true
            },
            |_, _| true,
        );
        let (mip1_lo, mip1_hi, _, _) = parts[1];
        full[mip1_lo..mip1_hi].fill(0);
        let mut parts_v2 = parts.clone();
        parts_v2[1].2 = 2; // mip 1 version bumped; mip 0 stays version 1 (cached clean)
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts_v2,
            &mut levels,
            &[],
            0x1000_0000,
            1,
            32,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&full[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert!(!out.clamped);
        assert_eq!(out.valid_first, 0);
        assert_eq!(out.dirty, 1 << 1);
        assert_eq!(detiled, vec![1]);
        assert!(levels[1].hash.is_some());
        assert!(levels[1].blank);

        // 6. `partly_first` floor > `first`: skips mips below floor, keeps
        //    `valid_first >= floor`, and refreshes skipped mips once floor lowers.
        let mut title_all = title.clone();
        for mip_i in 0..layout.first_tail_mip as usize {
            let off = layout.mips[mip_i].offset as usize;
            title_all[off + 4] = 0x33;
        }
        let mut levels = vec![super::Level::default(); n];
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            2,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            0,
            40,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&title_all[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert_eq!(out.valid_first, 2);
        assert_eq!(out.dirty, all_mask & !0b11);
        assert!(!detiled.contains(&0) && !detiled.contains(&1));
        let mut detiled = Vec::new();
        let out = super::refresh_levels_into(
            &layout,
            0,
            0,
            &parts,
            &mut levels,
            &[],
            0x1000_0000,
            1,
            41,
            &mut recycled_garbage,
            |lo, hi, dst| {
                dst.copy_from_slice(&title_all[lo..hi]);
                true
            },
            |_, i| {
                detiled.push(i);
                true
            },
        );
        assert_eq!(out.valid_first, 0);
        assert_eq!(out.dirty, 0b11);
        assert!(detiled.contains(&0) && detiled.contains(&1));
    }
}
