//! Textures the GPU writes that the title's own code then reads on the CPU. On
//! the console the CPU and the GPU share memory, so what a compute pass or a
//! draw stores into a texture is in title memory for the CPU to read. Here it
//! stays in the texture's host copy. The title's ocean is one: its wave passes
//! write a 256x256 height map (R32_FLOAT) and a displacement map
//! (R32G32_FLOAT), and its CPU code samples both, which is what boats float
//! on; it read memory nothing had written, and boats sank. The phone camera's
//! photo is another: the capture is drawn into a 960x536 linear RGBA8 target,
//! and the title's CPU encodes its JPEG from title memory; it read zeros and
//! saved black photos.
//!
//! For textures of the kinds in [`kinds`], a list in which shaders write one,
//! or draw into one, copies it into a read-back buffer of ours when it closes,
//! and once the list has run the texels are tiled into the texture's title
//! memory in the console's layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// The kinds copied back: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        // The water's five compute-written kinds (including 64x64f50 flow map),
        // and the phone camera's 960x536 linear RGBA8 photo target.
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,64x64f50,128x128f36,960x536f28";
        let list = DEFAULT.to_owned();
        let kinds: Vec<(u64, u32, u32)> = list
            .split(',')
            .filter_map(|k| {
                let (size, format) = k.trim().split_once('f')?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?, format.parse().ok()?))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(
                ?kinds,
                "textures of these kinds are copied back into title memory"
            );
        }
        kinds
    })
}

/// Whether title texture `resource` is of a kind copied back.
pub(crate) fn wanted(resource: This) -> bool {
    let kinds = kinds();
    !kinds.is_empty() && crate::resource::texture_kind(resource).is_some_and(|k| kinds.contains(&k))
}

/// The phone camera draws its photo into a single-sample, one-level, linear
/// RGBA8 render target before the title's CPU encodes it from title memory.
/// In the phone-gallery reproduction that target was 960x536 and the saved
/// JPEG of the same size was black: nothing had copied the drawn texels back.
pub(crate) fn render_target_wanted(resource: This) -> bool {
    const PHOTO: (u64, u32, u32) = (960, 536, 28);
    crate::resource::linear_render_target_kind(resource) == Some(PHOTO) && kinds().contains(&PHOTO)
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
    busy: Mutex<()>,
}

static TICKETS: Mutex<Vec<Weak<Ticket>>> = Mutex::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

static KEPT: Mutex<Vec<((usize, usize, usize), Vec<u8>)>> = Mutex::new(Vec::new());

struct Pool {
    by_size: std::collections::BTreeMap<u64, Vec<ID3D12Resource>>,
    bytes: u64,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    by_size: std::collections::BTreeMap::new(),
    bytes: 0,
});

fn pooled(size: u64) -> bool {
    (1..=4 << 20).contains(&size)
}

fn ready_buffer(size: u64) -> Option<ID3D12Resource> {
    if !pooled(size) {
        return None;
    }
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let group = pool.by_size.get_mut(&size)?;
    let buffer = group.pop()?;
    if group.is_empty() {
        pool.by_size.remove(&size);
    }
    pool.bytes -= size.next_multiple_of(65536);
    Some(buffer)
}

fn recycle(size: u64, buffer: ID3D12Resource) {
    if !pooled(size) {
        return;
    }
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let charge = size.next_multiple_of(65536);
    if pool.bytes + charge <= 32 << 20 {
        pool.bytes += charge;
        pool.by_size.entry(size).or_default().push(buffer);
    }
}

static WAITING: Mutex<Vec<Back>> = Mutex::new(Vec::new());
static WAITS: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket {
        owner,
        at,
        end,
        valid: AtomicBool::new(true),
        busy: Mutex::new(()),
    });
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| weak.strong_count() != 0);
    tickets.push(Arc::downgrade(&ticket));
    TRACKING.store(true, Ordering::Relaxed);
    ticket
}

fn invalidate(matches: impl Fn(usize, usize, usize) -> bool) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    let hit: Vec<Arc<Ticket>> = {
        let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
        let mut hit = Vec::new();
        tickets.retain(|weak| {
            let Some(ticket) = weak.upgrade() else {
                return false;
            };
            if matches(ticket.owner, ticket.at, ticket.end) {
                ticket.valid.store(false, Ordering::Release);
                hit.push(ticket);
            }
            true
        });
        hit
    };
    KEPT.lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|((owner, at, end), _)| !matches(*owner, *at, *end));
    for ticket in hit {
        drop(ticket.busy.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

pub(crate) fn released(owner: usize) {
    invalidate(|of, _, _| of == owner);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|_, start, _| start == at);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|_, start, stop| at < stop && start < end);
}

pub(crate) fn remapped_batch(ranges: &[(usize, usize)]) {
    if ranges.is_empty() {
        return;
    }
    invalidate(|_, start, stop| {
        ranges
            .iter()
            .any(|&(at, len)| at < stop && start < at.saturating_add(len))
    });
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        let ticket = track(resource as usize, at, end);
        Some(Self {
            copy,
            layout,
            ticket,
        })
    }

    pub(crate) fn owner(&self) -> usize {
        self.ticket.owner
    }
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: ID3D12Resource,
    size: u64,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    mips: u32,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }
}

/// Records a host copy from a texture already in COPY_SOURCE.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    let texture = &target.copy.texture;
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let mips = u32::from(desc.MipLevels.max(1));
    let subresources = mips * u32::from(desc.DepthOrArraySize.max(1));
    let n = subresources as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        host.device.GetCopyableFootprints(
            &desc,
            0,
            subresources,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        )
    };
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    for (footprint, &rows) in footprints.iter().zip(&rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(rows))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
    }
    let buffer = ready_buffer(total).or_else(|| host.read_back_buffer(total))?;
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: *footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: i as u32,
            },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    Some(Back {
        buffer,
        size: total,
        footprints,
        rows,
        mips,
        layout: target.layout,
        ticket: target.ticket,
    })
}

impl Back {
    fn key(&self) -> (usize, usize, usize) {
        (self.ticket.owner, self.ticket.at, self.ticket.end)
    }
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(backs: Vec<Back>) {
    if backs.is_empty() {
        return;
    }
    {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        for back in backs {
            let key = back.key();
            waiting.retain(|older| older.key() != key);
            waiting.push(back);
        }
        WAITS.store(true, Ordering::Release);
    }
    flush();
}

pub(crate) fn flush() {
    if !WAITS.load(Ordering::Acquire) {
        return;
    }
    let backs = {
        let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
        WAITS.store(false, Ordering::Release);
        std::mem::take(&mut *waiting)
    };
    for back in backs {
        put(&back);
        recycle(back.size, back.buffer);
    }
}

fn put(back: &Back) {
    static COPIED: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    let _busy = back.ticket.busy.lock().unwrap_or_else(|e| e.into_inner());
    static UNTILED: AtomicU64 = AtomicU64::new(0);
    if !back.ticket.valid.load(Ordering::Acquire) {
        let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped.is_power_of_two() {
            tracing::info!(
                skipped,
                "skipping texture readbacks whose title allocation changed"
            );
        }
        return;
    }
    let (at, end) = back.range();
    let size = end - at;
    let empty_write = D3D12_RANGE { Begin: 0, End: 0 };
    // Linear single-subresource textures (e.g. the 960x536 RGBA8 phone photo)
    // need no CPU staging buffer or tiling pass: copy rows straight out of the
    // readback mapping into title memory.
    if back.layout.desc.swizzle.0 == 0
        && back.footprints.len() == 1
        && back.layout.slices == 1
        && back.layout.desc.dimension != victory_formats::texture::Dimension::Tex3d
        && let Some(mip) = back.layout.mips.first()
    {
        let elem = back.layout.desc.element_bytes as usize;
        let row_bytes = mip.width as usize * elem;
        let dst_pitch = mip.pitch as usize * elem;
        let src_pitch = back.footprints[0].Footprint.RowPitch as usize;
        let rows = mip.height as usize;
        let dst_off = mip.offset as usize;
        let src_off = back.footprints[0].Offset as usize;
        let dst_end = if rows == 0 {
            Some(dst_off)
        } else {
            (rows - 1)
                .checked_mul(dst_pitch)
                .and_then(|n| n.checked_add(row_bytes))
                .and_then(|n| n.checked_add(dst_off))
        };
        let src_end = if rows == 0 {
            Some(src_off)
        } else {
            (rows - 1)
                .checked_mul(src_pitch)
                .and_then(|n| n.checked_add(row_bytes))
                .and_then(|n| n.checked_add(src_off))
        };
        if back.rows[0] as usize >= rows
            && src_pitch >= row_bytes
            && dst_pitch >= row_bytes
            && dst_end.is_some_and(|e| e <= size)
            && src_end.is_some_and(|e| e as u64 <= back.size)
        {
            let mut data = std::ptr::null_mut();
            // SAFETY: our read-back buffer, written by the list that has run.
            unsafe {
                if back.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
                    return;
                }
            }
            // SAFETY: `src_end <= back.size`, so all copied bytes lie inside the mapping.
            let src_base = unsafe { data.cast::<u8>().add(src_off) };
            let dst_base = (at + dst_off) as *mut u8;
            if rows > 0 {
                if src_pitch == row_bytes
                    && dst_pitch == row_bytes
                    && let Some(total) = rows.checked_mul(row_bytes)
                {
                    crate::host::copy_mapped(dst_base, src_base, total, true);
                } else {
                    for y in 0..rows {
                        // SAFETY: bounds checked via `src_end`/`dst_end`.
                        let (dst_row, src_row) =
                            unsafe { (dst_base.add(y * dst_pitch), src_base.add(y * src_pitch)) };
                        crate::host::copy_mapped(dst_row, src_row, row_bytes, true);
                    }
                }
                // A snapshot from an earlier tiled write precedes this payload.
                let key = back.key();
                KEPT.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(older, _)| *older != key);
            }
            // SAFETY: mapped above; CPU read-only range.
            unsafe { back.buffer.Unmap(0, Some(&empty_write)) };
            let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
            if copied == 1 || copied.is_multiple_of(128) {
                tracing::info!(
                    copied,
                    bytes = size,
                    swizzle = 0,
                    not_tiled = UNTILED.load(Ordering::Relaxed),
                    "texture readback landed"
                );
            }
            return;
        }
    }
    let key = back.key();
    let kept = {
        let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter()
            .position(|(k, bytes)| *k == key && bytes.len() == size)
            .map(|i| kept.swap_remove(i).1)
    };
    let mut tiled = match kept {
        Some(tiled) => tiled,
        None => {
            let mut tiled = vec![0u8; size];
            if !crate::host::read_into(at as *const u8, &mut tiled) {
                return;
            }
            tiled
        }
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: our read-back buffer, written by the list that has run.
    unsafe {
        if back.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            return;
        }
    }
    for (i, (footprint, &rows)) in back.footprints.iter().zip(&back.rows).enumerate() {
        let (mip, slice) = (i as u32 % back.mips, i as u32 / back.mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * rows as usize * f.Depth as usize;
        // SAFETY: the subresource's part of the mapped buffer.
        let linear = unsafe {
            std::slice::from_raw_parts(data.cast::<u8>().add(footprint.Offset as usize), len)
        };
        if let Err(e) =
            back.layout
                .tile(&mut tiled, mip, slice, linear, pitch, pitch * rows as usize)
        {
            // Counted, not said once: a texture that never lands is one the
            // title's CPU keeps reading stale, every list that writes it.
            let failed = UNTILED.fetch_add(1, Ordering::Relaxed) + 1;
            if failed.is_power_of_two() {
                let d = &back.layout.desc;
                tracing::warn!(
                    ?e,
                    failed,
                    mip,
                    slice,
                    swizzle = d.swizzle.0,
                    width = d.width,
                    height = d.height,
                    element_bytes = d.element_bytes,
                    "a texture copied back could not be tiled; title memory keeps what it had"
                );
            }
            // SAFETY: mapped above; CPU read-only range.
            unsafe { back.buffer.Unmap(0, Some(&empty_write)) };
            return;
        }
    }
    // SAFETY: mapped above; CPU read-only range.
    unsafe { back.buffer.Unmap(0, Some(&empty_write)) };
    crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
    if back.ticket.valid.load(Ordering::Acquire) {
        KEPT.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((key, tiled));
    }
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        tracing::info!(
            copied,
            bytes = size,
            swizzle = back.layout.desc.swizzle.0,
            not_tiled = UNTILED.load(Ordering::Relaxed),
            "texture readback landed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_readback_preserves_title_row_and_allocation_padding() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

        const HEIGHT: u32 = 4;
        const PITCH: usize = 256;
        const OFFSET: u64 = 512;
        const START: usize = 37;
        const BYTES: usize = PITCH * HEIGHT as usize;
        const END: usize = START + BYTES + 29;
        const PAD: u8 = 0xa5;

        let host = crate::host::host().expect("a D3D12 device");
        let pattern: Vec<_> = (0..BYTES).map(|i| (i * 13 + i / PITCH) as u8).collect();
        let (upload, mapped) = host.upload_buffer(BYTES as u64).expect("an upload buffer");
        // SAFETY: the upload buffer holds BYTES writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), mapped, BYTES) };
        let size = OFFSET + BYTES as u64;
        let buffer = host.read_back_buffer(size).expect("a readback buffer");
        let list = host.new_list().expect("an open command list");
        // SAFETY: both buffers cover these ranges and support the copy states.
        unsafe { list.list.CopyBufferRegion(&buffer, OFFSET, &upload, 0, BYTES as u64) };
        list.close();
        host.execute(&[&list]);

        for width in [64u32, 56] {
            let mut target = vec![PAD; END];
            let base = target.as_mut_ptr() as usize;
            let row_bytes = width as usize * 4;
            let mut layout = Layout::new(&Desc {
                dimension: Dimension::Tex2d,
                width,
                height: HEIGHT,
                depth: 1,
                mips: 1,
                element_bytes: 4,
                block: 1,
                samples: 1,
                swizzle: Swizzle::LINEAR,
            })
            .expect("a linear layout");
            layout.mips[0].pitch = (PITCH / 4) as u32;
            let back = Back {
                buffer: buffer.clone(),
                size,
                footprints: vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: OFFSET,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: width,
                        Height: HEIGHT,
                        Depth: 1,
                        RowPitch: PITCH as u32,
                    },
                }],
                rows: vec![HEIGHT],
                mips: 1,
                layout,
                ticket: track(95, base + START, base + END),
            };
            put(&back);
            assert!(target[..START].iter().all(|&b| b == PAD));
            for (dst, src) in target[START..START + BYTES]
                .chunks_exact(PITCH)
                .zip(pattern.chunks_exact(PITCH))
            {
                assert_eq!(&dst[..row_bytes], &src[..row_bytes]);
                assert!(dst[row_bytes..].iter().all(|&b| b == PAD));
            }
            assert!(target[START + BYTES..].iter().all(|&b| b == PAD));
            released(95);
        }
    }

    #[test]
    fn the_phone_photo_target_is_copied_back() {
        assert!(kinds().contains(&(960, 536, 28)));
    }

    #[test]
    fn the_phone_photo_readback_buffer_is_pooled() {
        assert!(pooled(960 * 536 * 4));
    }

    #[test]
    fn only_readbacks_for_changed_allocations_are_invalidated() {
        let first = track(91, 0x1000, 0x2000);
        let next = track(92, 0x2000, 0x3000);
        let far = track(93, 0x4000, 0x5000);

        remapped(0x0f00, 0x200);
        assert!(!first.valid.load(Ordering::Acquire));
        assert!(next.valid.load(Ordering::Acquire));
        replaced(0x2000);
        assert!(!next.valid.load(Ordering::Acquire));
        assert!(far.valid.load(Ordering::Acquire));

        released(93);
        assert!(!far.valid.load(Ordering::Acquire));
        assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
    }
}
