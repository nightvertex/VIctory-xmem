//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{VIEW_TAG, View, view_at};
use crate::host::host;

/// A set of a heap's slots, a bit for each: no lock (a pass that went through
/// a set of 70,000 under its lock kept everyone who writes slots waiting for
/// 5 ms of a frame, timeline thin-6).
struct Slots(Vec<std::sync::atomic::AtomicU64>);

impl Slots {
    fn new(count: usize) -> Self {
        let mut bits = Vec::new();
        bits.resize_with(count.div_ceil(64), Default::default);
        Slots(bits)
    }

    fn put(&self, slot: u32) {
        if let Some(bits) = self.0.get(slot as usize / 64) {
            bits.fetch_or(1 << (slot % 64), std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Whether it was there.
    fn remove(&self, slot: u32) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let bit = 1 << (slot % 64);
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
        })
    }

    fn of(n: usize, mut bits: u64, out: &mut Vec<u32>) {
        while bits != 0 {
            out.push(n as u32 * 64 + bits.trailing_zeros());
            bits &= bits - 1;
        }
    }

    /// The set slots selected by the same mask in each 64-slot word, in order.
    fn all(&self, mask: u64) -> Vec<u32> {
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            Self::of(
                n,
                bits.load(std::sync::atomic::Ordering::Acquire) & mask,
                &mut out,
            );
        }
        out
    }

    /// One part of a round-robin scan. The pattern repeats at every word boundary.
    fn part<const PARTS: u32>(&self, part: u32) -> Vec<u32> {
        const { assert!(PARTS > 0 && u64::BITS % PARTS == 0) };
        if part >= PARTS {
            return Vec::new();
        }
        let mask = (part..u64::BITS)
            .step_by(PARTS as usize)
            .fold(0, |mask, bit| mask | (1 << bit));
        self.all(mask)
    }

    /// All of them, and none is left.
    fn take(&self) -> Vec<u32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            if bits.load(Acquire) != 0 {
                Self::of(n, bits.swap(0, AcqRel), &mut out);
            }
        }
        out
    }
}

/// The record each slot of a heap was last made from, and a lock for every
/// few thousandth of the slots: whoever makes a slot holds its lock, and no
/// other.
///
/// One lock for the heap was what everything of a frame waited for once the
/// lists were translated by threads of ours: half of what those did, two
/// thirds of the heaps' records and half of the pass over the buffer views
/// (profile thin-2).
struct Made {
    keys: Vec<std::sync::atomic::AtomicU64>,
    locks: MadeLocks,
}

// Keep independent hot stripes on different cache lines (including adjacent
// line prefetch). Small heaps retain the original compact allocation.
#[repr(align(128))]
struct PaddedMadeLock(Mutex<()>);

enum MadeLocks {
    Compact(Box<[Mutex<()>]>),
    Padded(Box<[PaddedMadeLock]>),
}

impl MadeLocks {
    fn new(padded: bool) -> Self {
        if padded {
            Self::Padded(
                (0..Made::LOCKS)
                    .map(|_| PaddedMadeLock(Mutex::new(())))
                    .collect(),
            )
        } else {
            Self::Compact((0..Made::LOCKS).map(|_| Mutex::new(())).collect())
        }
    }

    fn at(&self, stripe: usize) -> &Mutex<()> {
        match self {
            Self::Compact(locks) => &locks[stripe],
            Self::Padded(locks) => &locks[stripe].0,
        }
    }
}

impl Made {
    const LOCKS: usize = 1 << 14;

    fn new(count: usize) -> Self {
        let mut keys = Vec::new();
        keys.resize_with(count, Default::default);
        Made {
            keys,
            locks: MadeLocks::new(count >= Self::LOCKS),
        }
    }

    /// The lock slot `index` is made under. Neighbours have different ones,
    /// and so have the slots that threads which go through parts of a heap in
    /// step are at (with one of 512 by the slot's lowest bits, they stood 2 to
    /// 4 ms a frame of each in each other's way, run b5-small).
    fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
        let lock = index.wrapping_mul(0x9E37_79B1) as usize >> (32 - 14);
        self.locks.at(lock).lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, index: u32) -> Option<u64> {
        Some(
            self.keys
                .get(index as usize)?
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Under the slot's lock.
    fn set(&self, index: u32, key: u64) {
        if let Some(k) = self.keys.get(index as usize) {
            k.store(key, std::sync::atomic::Ordering::Release);
        }
    }
}

pub(crate) struct HostHeap {
    pub(crate) materials: crate::material_demand::Demand,
    pub(crate) buffer_sweep: Mutex<crate::draw::BufferSweep>,
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count`: [`DYNAMIC`] in view heaps, none in
    /// sampler heaps. (Upstream falls back to 2^16 on a capped host heap;
    /// ours keeps 2^18 there: 2^16 and 2^17 both ran out in this title.)
    dynamic: u32,
    sampler: bool,
    /// True only on `Canon::host` when `records_tsharp()` is active so
    /// [`HostHeap::copy_to`] mirrors canonical 32-byte `T#` updates into
    /// `records::on_canon_descriptor_write`.
    canon_tsharp: std::sync::atomic::AtomicBool,
    /// Where the raw twins of the title's slots start
    /// (`victory_shader::emit::raw_views`; 0: there are none), and which of
    /// them are not null.
    raw: u32,
    twins: Vec<std::sync::atomic::AtomicBool>,
    /// When each slot was written last (with `crate::book`; else empty).
    #[cfg(feature = "diagnostics")]
    written: Vec<std::sync::atomic::AtomicU32>,
    /// The record (view index and generation) each slot was last made from.
    made: Made,
    /// The same for a slot whose descriptor is made and stays (else 0): what
    /// [`HostHeap::mirror`] asks first, without the lock. Changed under it.
    quick: Vec<std::sync::atomic::AtomicU64>,
    /// The slots made from a texture whose memory was found away, with what
    /// they were made from and when that was
    /// ([`HostHeap::texture_slot_gone`]).
    away: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    ///
    /// A lock for each slot: one for the heap was what the recording threads
    /// waited for most (5.6 % of their time, profile waits-1: each descriptor
    /// made for a draw takes it, and lets go of what the slot held under it).
    kept: Box<[Mutex<Option<ID3D12Resource>>]>,
    /// Where the search for free dynamic slots starts, and which are taken
    /// (by lists not yet reset).
    next: Mutex<(u32, Vec<bool>)>,
    /// How many dynamic slots are free (changed under `next`'s lock): with
    /// fewer than a table needs, the search is not made. Once the world
    /// had taken them all, every later table of the frame searched every
    /// slot before it was refused.
    free: std::sync::atomic::AtomicU32,
    /// The shortest table that found no run of free slots since slots were
    /// last given back (changed under `next`'s lock; `u32::MAX`: none).
    /// Until something is given back the free runs only shrink, so a table
    /// of that length or longer is refused without the search. Enough
    /// slots were free, but in pieces, and every such table walked the
    /// whole ring before it was refused: 0.33 ms each with 131,072 slots,
    /// 1.0 s of the recording threads in a frame that refused 3,143 (run
    /// 45), under the lock all of them need. (A free run that lies across
    /// the place the search starts from is seen by neither.)
    too_long: std::sync::atomic::AtomicU32,
    /// View heaps: the bytes per element of the buffer view at each title
    /// slot, for shaders that pick a buffer by an index they compute
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords, its GPU address and its mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    /// Title slots holding buffer views. Such a view gets its host slot
    /// (and its memory a host copy) only when something reads it: a draw
    /// through a table, or [`HostHeap::buffer_slots`] for shaders that pick
    /// buffers from the whole heap.
    buffers: Slots,
    /// Of those and of the slots that left the set: the ones written since
    /// [`HostHeap::buffer_changes`] last took them.
    changed: Slots,
    /// Title slots holding a view of a texture the title may fill itself (a
    /// placed texture, a texture object), with the frame from which they
    /// are due: such a texture is uploaded when a draw reads it through a
    /// table; one a shader picks by a computed index is brought up to date
    /// from here ([`HostHeap::texture_slots_due`]).
    textures: Mutex<TextureQueue>,
    /// Lock-free mirror of `TextureQueue::writes` for `material_stamp()` and
    /// `texture_news()`, avoiding contention with `texture pass` holding
    /// `textures.lock()`.
    texture_writes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Its slots ([`Queued`]).
    queued: std::sync::Arc<Queued>,
    /// Per title slot, the frame (plus one; 0: never) in which a draw last
    /// read it through a table, or made a table it lies in (with
    /// [`TABLED_READ`] set if the draw read it). The draw that
    /// reads such a slot brings its texture up to date itself and the slot
    /// then leaves `textures`; a write of a slot that was a table's within
    /// the last [`TABLED_FRAMES`] frames is due only [`TABLED_GRACE`]
    /// frames later, by when its draw has read it. A title that builds a
    /// table per draw writes thousands of texture views a frame into slots
    /// only tables read (the title: some 2,500 a frame in its
    /// opening cutscene, a few hundred textures over and over), and every
    /// one of them stood in the queue of textures picked by index, ahead
    /// of or behind the ones shaders do pick by index.
    tabled: Vec<std::sync::atomic::AtomicU32>,
    /// The title memory each placed texture view of this heap describes,
    /// by slot and by address ([`Spans`]): which slots a newer view of
    /// other memory there makes stale, and which to look at again when the
    /// runtime maps, unmaps or writes memory ([`remapped`]).
    placed: std::sync::Arc<Mutex<Spans>>,
    /// The slots that may be in `placed` (a slot noted there is put here
    /// under its lock, and taken out when it is forgotten there; a slot
    /// another's view made stale stays, which says only "may"): a write of
    /// any other view needs nothing of `placed`.
    spanned: Slots,
    content: std::sync::Arc<ContentWrites>,
    /// Hardware ray tracing (`VICTORY_HW_RT=1`): the slots holding a view of
    /// a host structure, by the console structure's address, so
    /// [`HostHeap::refresh_tlas`] points them at its host structure when it
    /// is made again elsewhere. Empty without the switch; any other write
    /// of a slot takes it out ([`HostHeap::keep`]). (After VIctory-NVIDIA
    /// PR #3706.)
    has_tlas_slots: std::sync::atomic::AtomicBool,
    tlas_slots: Mutex<std::collections::HashMap<u32, (u64, Option<crate::hwrt::TlasKeep>)>>,
}

/// The spans of every view heap made ([`HostHeap::placed`]), for the
/// texture code, which has no heap at hand ([`first_viewed`]).
static PLACED_SPANS: Mutex<Vec<std::sync::Weak<Mutex<Spans>>>> = Mutex::new(Vec::new());

/// The lowest level that a view of the placed texture at `start` shows,
/// over the slots shaders pick by index that hold one now. The title
/// views a texture from the first level it holds. `None`: no such slot.
pub(crate) fn first_viewed(start: u64) -> Option<u32> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| {
            spans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .first_viewed(start)
        })
        .min()
}

/// Snapshot of every currently viewed placed texture start address whose lowest
/// viewed mip level across all view heaps is `> 0`. Acquires `PLACED_SPANS` and
/// each heap's `Spans` lock once instead of per texture.
pub(crate) fn first_viewed_positive() -> std::collections::HashMap<u64, u32> {
    let mut out = std::collections::HashMap::new();
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    for spans in heaps.iter().filter_map(std::sync::Weak::upgrade) {
        spans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .collect_first_viewed(&mut out);
    }
    out.retain(|_, &mut first| first > 0);
    out
}

/// Where the placed textures start whose host copy changed for one with
/// more levels since a texture pass last took them
/// ([`HostHeap::texture_views_remade`]).
static RESHOWN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The slots that show `start` are looked at again ([`RESHOWN`]) on the next
/// texture pass (used when a partly mapped placed texture clamps or unclamps
/// its shown mip level).
pub(crate) fn levels_changed(start: u64) {
    RESHOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(start);
}

/// The slots that show `start` are looked at again ([`RESHOWN`]) once the
/// submissions begun so far (that of the list whose step calls this among
/// them) have run.
pub(crate) fn levels_changed_after(start: u64) {
    let after = crate::host::submissions().0;
    levels_changed_at(start, after);
}

/// The slots that show `start` are looked at again once submission `after` has
/// finished (or immediately if `after <= finished`).
pub(crate) fn levels_changed_at(start: u64, after: u64) {
    if after > crate::host::submissions().1 {
        RESHOWN_AFTER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((after, start));
    } else {
        levels_changed(start);
    }
}

static RESHOWN_AFTER: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
/// Per-slot rebuilds deferred because `begun_before(&view)` was still in flight:
/// `(after_submission, heap_ptr, slot_index, record_key)`.
static REFRESH_AFTER: Mutex<Vec<(u64, usize, u32, u64)>> = Mutex::new(Vec::new());

/// Starts of placed textures whose host copy was let go to move it out of a
/// texture block being emptied (`crate::resource` `move_out`): their slots are
/// made due at the next texture pass ([`HostHeap::texture_slots_remapped`]).
static MOVED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub(crate) fn moved(starts: Vec<u64>) {
    MOVED.lock().unwrap_or_else(|e| e.into_inner()).extend(starts);
}

/// Slots that show a placed texture from another level than the title's view
/// in them says now, and are made from that view when the upload it needs
/// has run ([`HostHeap::texture_slot_flip`]).
struct Flip {
    /// The submission to wait for.
    after: u64,
    /// The heap (its address), the slot, where its record is and which
    /// record it was.
    heap: usize,
    index: u32,
    handle: u64,
    key: u64,
    /// The frame it was asked in, of a slot that shows nothing of the
    /// texture until then ([`HostHeap::texture_slot_show_after`]).
    late: Option<u64>,
    /// When it was asked (`crate::host::now_ms`), for `crate::texlate`.
    asked: u64,
}

/// Slots held back now, until the lists sent before their texture was made
/// have run: heap, slot, record.
static NEW_PENDING: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, u32, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Slots held back so since the start.
pub(crate) static NEW_LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The submissions begun when the host texture `view` shows was made, if
/// one begun before that may still run ([`crate::pool::begun_before`]). The
/// host texture is made here if it is not yet, as [`make`] would.
fn begun_before(view: &View) -> Option<u64> {
    // (Resolved first: the texture made here, a moment ago, is the case.)
    let placed = placed_texture(view);
    let View::Shader(resource, _) = placed.as_deref().unwrap_or(view) else {
        return None;
    };
    let resource = *resource as crate::object::This;
    let view_resource = crate::resource::direct_alias_of(resource).unwrap_or(resource);
    // Hold the `Arc<HostTexture>` directly across `pool::begun_before` instead of
    // borrowing an unbound reference from `resource::host_resource`.
    let copy = crate::resource::host_copy(view_resource)?;
    crate::pool::begun_before(&copy.texture)
}

/// Slots shown late, the frames they waited, the longest;
/// those that were given the neutral texture meanwhile; those not shown any
/// more when their time came.
static LATE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// What a texture slot showed before its last write: its record (0: null or
/// the neutral texture), when (ms), and the submissions begun and finished.
#[cfg(feature = "diagnostics")]
static BEFORE: Mutex<std::collections::BTreeMap<u32, (u64, u64, (u64, u64), &'static str)>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
fn note_before(index: u32, was: u64, by: &'static str) {
    if crate::book::on() {
        let entry = (was, crate::host::now_ms(), crate::host::submissions(), by);
        BEFORE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(index, entry);
    }
}

/// The slices [`neutral_array`] has, for a 2D array's view: one slice would
/// leave every slice after the first reading zeros (a null), which a title's
/// colour transforms turn green (issue 37). More than any view observed (4095
/// in the log, 64 in the resource); a load past it is still a zero.
const NEUTRAL_SLICES: u32 = 256;

/// Creates a 1x1 `R8G8B8A8_UNORM` texture with `slices` array slices filled
/// with `0x80` grey, in the place of a title-filled colour texture not there
/// yet. `Texture2D` SRVs use 1 slice ([`neutral`]); `Texture2DArray` SRVs use
/// [`NEUTRAL_SLICES`] ([`neutral_array`]), matching D3D12 SRV dimension rules.
fn make_neutral(slices: u32) -> Option<ID3D12Resource> {
    let host = host()?;
    let device = &host.device;
    let (from, data) = host.upload_buffer(256)?;
    // SAFETY: the buffer's mapping; plain creation and recording,
    // waited for before what it names goes.
    unsafe {
        std::ptr::write_bytes(data, 0x80, 256);
        let mut made: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 1,
                    Height: 1,
                    DepthOrArraySize: slices as u16,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
            .ok()?;
        let made = made?;
        let _ = crate::host::resident(&made);
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })
            .ok()?;
        let allocator: ID3D12CommandAllocator = device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
            .ok()?;
        let list: ID3D12GraphicsCommandList = device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)
            .ok()?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Width: 1,
                Height: 1,
                Depth: 1,
                RowPitch: 256,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&from),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        for slice in 0..slices {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&made),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: slice,
                },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
        }
        list.Close().ok()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).ok()?)]);
        queue.Signal(&fence, 1).ok()?;
        // (Without an event: this waits.)
        fence
            .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
            .ok()?;
        crate::host::image_fence::before(&made);
        Some(made)
    }
}

/// A 1-slice 1x1 gray texture, for `Texture2D` stand-in views.
fn neutral() -> Option<&'static ID3D12Resource> {
    static TEXTURE: std::sync::OnceLock<Option<ID3D12Resource>> = std::sync::OnceLock::new();
    TEXTURE.get_or_init(|| make_neutral(1)).as_ref()
}

/// A 256-slice 1x1 gray texture array, for `Texture2DArray` stand-in views.
fn neutral_array() -> Option<&'static ID3D12Resource> {
    static TEXTURE: std::sync::OnceLock<Option<ID3D12Resource>> = std::sync::OnceLock::new();
    TEXTURE
        .get_or_init(|| make_neutral(NEUTRAL_SLICES))
        .as_ref()
}

/// The title's CPU occlusion image (`CS_InitDepthPyramidWithCpuOcclusion3x3`
/// reads it: 128x72 R32_FLOAT, linear depths ~1 to 2,300 m). When a slot of it
/// waits or is unmade, a null view reads 0.0 and the grey neutral texture reads
/// ~0.5 — both nearer than every scene object, causing GPU occlusion culling to
/// drop trees, buildings, vehicles and distant lights for a frame. With
/// `VICTORY_OCCLUSION_FAR` (on by default; `0` off) those slots instead receive
/// a full 128x72 R32_FLOAT texture filled with `1.0e6` (no CPU occluders that
/// frame).
const OCCLUSION_SIZE: (u64, u32) = (128, 72);
const OCCLUSION_FAR_DEPTH: f32 = 1.0e6;

static OCCLUSION_NULLS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

fn occlusion_far_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OCCLUSION_FAR").is_none_or(|v| v != "0"))
}

fn note_occlusion_null(far: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let n = OCCLUSION_NULLS[usize::from(!far)].fetch_add(1, Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(
            far = OCCLUSION_NULLS[0].load(Relaxed),
            null = OCCLUSION_NULLS[1].load(Relaxed),
            "views of the CPU occlusion image made while its texture waited: given far depth, left null (VICTORY_OCCLUSION_FAR)"
        );
    }
}

/// Whether `view` is a 2D `R32_FLOAT` SRV of the `128x72` CPU occlusion image.
fn is_occlusion_image(view: &View) -> bool {
    const TEXTURE2D: u32 = 4;
    match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => {
            if desc[1] != TEXTURE2D {
                return false;
            }
            let fmt = if desc[0] != 0 { desc[0] } else { resource[8] };
            DXGI_FORMAT(crate::resource::pc_format(fmt) as i32) == DXGI_FORMAT_R32_FLOAT
                && crate::resource::placed_size(resource) == Some(OCCLUSION_SIZE)
        }
        View::Shader(resource, desc) if *resource != 0 => {
            let Some((dimension, format, layers, width, height)) =
                crate::resource::texture_info(*resource as crate::object::This)
            else {
                return false;
            };
            let (fmt, dim) = match desc {
                Some(desc) => (if desc[0] != 0 { desc[0] } else { format }, desc[1]),
                None => (
                    format,
                    if dimension == 3 && layers == 1 {
                        TEXTURE2D
                    } else {
                        0
                    },
                ),
            };
            dim == TEXTURE2D
                && DXGI_FORMAT(crate::resource::pc_format(fmt) as i32) == DXGI_FORMAT_R32_FLOAT
                && (width, height) == OCCLUSION_SIZE
        }
        _ => false,
    }
}

static FAR_OCCLUSION: std::sync::OnceLock<Option<ID3D12Resource>> = std::sync::OnceLock::new();

fn far_occlusion() -> Option<&'static ID3D12Resource> {
    FAR_OCCLUSION.get_or_init(make_far_occlusion).as_ref()
}

fn make_far_occlusion() -> Option<ID3D12Resource> {
    let host = host()?;
    let device = &host.device;
    let (width, height) = (OCCLUSION_SIZE.0 as u32, OCCLUSION_SIZE.1);
    // 128 * 4 = 512 bytes per row, a multiple of D3D12's 256-byte row pitch.
    let pitch = 4 * width;
    let (from, data) = host.upload_buffer(u64::from(pitch) * u64::from(height))?;
    // SAFETY: mapped upload buffer of `pitch * height` bytes; plain creation
    // and copy waited for before return.
    unsafe {
        let bytes = OCCLUSION_FAR_DEPTH.to_le_bytes();
        for texel in 0..(width * height) as usize {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.add(4 * texel), 4);
        }
        let mut made: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(width),
                    Height: height,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R32_FLOAT,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
            .ok()?;
        let made = made?;
        let _ = crate::host::resident(&made);
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })
            .ok()?;
        let allocator: ID3D12CommandAllocator = device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
            .ok()?;
        let list: ID3D12GraphicsCommandList = device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)
            .ok()?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&made),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&from),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R32_FLOAT,
                        Width: width,
                        Height: height,
                        Depth: 1,
                        RowPitch: pitch,
                    },
                },
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
        list.Close().ok()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).ok()?)]);
        queue.Signal(&fence, 1).ok()?;
        fence
            .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
            .ok()?;
        crate::host::image_fence::before(&made);
        Some(made)
    }
}

/// If `view` is the CPU occlusion image, binds [`far_occlusion`] at `at`
/// instead of a null or grey stand-in.
fn occlusion_far_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    if !is_occlusion_image(view) {
        return None;
    }
    let far = if occlusion_far_on() {
        far_occlusion().zip(host())
    } else {
        None
    };
    note_occlusion_null(far.is_some());
    let (texture, host) = far?;
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_FLOAT,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap, a live texture.
    unsafe {
        host.device
            .CreateShaderResourceView(texture, Some(&desc), at)
    };
    Some(texture.clone())
}

/// Whether a view in `format` reads as colour, which [`neutral`]'s grey
/// stands in for. Integer views read the grey bytes as an integer (a
/// garbage value where a null gave zero, which a title may use as an index
/// or a mask), and depth/stencil views are compared against a reference
/// rather than sampled as colour (the devices disagree on what a grey
/// RGBA8 comparison gives), so both keep their null.
fn neutral_format(format: u32) -> bool {
    use crate::resource::{DEPTH_FORMATS, pc_format};
    let format = pc_format(format);
    // The depth plane of the console's 16-bit depth-stencil formats (118-120
    // become 45-47) and the R24G8 family's planes.
    const DEPTH_VIEWS: [u32; 10] = [19, 20, 21, 22, 40, 44, 45, 46, 47, 55];
    if DEPTH_FORMATS.iter().any(|&(typed, _)| typed == format) || DEPTH_VIEWS.contains(&format) {
        return false;
    }
    // DXGI's *_UINT and *_SINT formats: 22 and 47 are stencil planes.
    !matches!(
        format,
        3 | 4 | 7 | 8 | 12 | 14 | 17 | 18 | 22 | 25 | 30 | 32 | 36 | 38 | 42 | 43 | 47 | 50 | 52
            | 57 | 59 | 62 | 64
    )
}

/// Whether `view` is an eligible title-filled 2D / 2DArray texture SRV for a
/// grey stand-in, returning `(format, dimension, array_size, is_depth)`.
///
/// Rejects explicit D3D12 null SRVs (`View::Shader(0, _)`) as well as buffers,
/// render targets, depth/stencil textures, and UAV textures (`!title_fills` /
/// `!placed_title_fills`) so unbound overlay masks and unrendered RTs keep
/// reading `(0, 0, 0, 0)` instead of `0x80` grey (which turns dark materials
/// white or flickers shadows).
fn standin_target(view: &View) -> Option<(u32, u32, u32, bool)> {
    match view {
        View::Shader(0, _) => None,
        View::Shader(r, Some(desc)) => {
            let this = *r as crate::object::This;
            crate::resource::title_fills(this)
                .then(|| (desc[0], desc[1], desc[7], crate::resource::is_depth(this)))
        }
        View::Placed(false, resource, desc) => crate::resource::placed_title_fills(resource)
            .then(|| {
                (
                    desc[0],
                    desc[1],
                    desc[7],
                    crate::resource::placed_is_depth(resource),
                )
            }),
        _ => None,
    }
}

/// Binds [`neutral`] (1-slice `Texture2D`) or [`neutral_array`] (256-slice
/// `Texture2DArray`) at `at` if `format` reads as colour and `depth` is false.
/// Returns the bound stand-in resource, or `None` if nothing was written.
fn neutral_at(
    format: u32,
    dimension: u32,
    array_size: u32,
    depth: bool,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> Option<&'static ID3D12Resource> {
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    if depth || !neutral_format(format) {
        return None;
    }
    let (texture, desc) = match dimension {
        TEXTURE2D => (
            neutral()?,
            D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MipLevels: 1,
                        ..Default::default()
                    },
                },
            },
        ),
        TEXTURE2D_ARRAY => (
            neutral_array()?,
            D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MipLevels: 1,
                        ArraySize: array_size.clamp(1, NEUTRAL_SLICES),
                        ..Default::default()
                    },
                },
            },
        ),
        _ => return None,
    };
    let host = host()?;
    // SAFETY: a slot of our heap, a live `'static` texture.
    unsafe {
        host.device
            .CreateShaderResourceView(texture, Some(&desc), at)
    };
    Some(texture)
}

/// Makes the descriptor of [`neutral`] / [`neutral_array`] for a slot of `view`
/// at `at`, if `view` is a title-filled 2D or 2D-array colour texture; else a
/// raw null view of its kind.
fn neutral_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    if let Some(far) = occlusion_far_for(view, at) {
        return Some(far);
    }
    if let Some((format, dimension, array_size, depth)) = standin_target(view)
        && let Some(texture) = neutral_at(format, dimension, array_size, depth, at)
    {
        return Some(texture.clone());
    }
    write_raw_null(view, at);
    None
}

static FLIPS: Mutex<Vec<Flip>> = Mutex::new(Vec::new());

/// Makes the slots whose new texture's upload has run
/// ([`HostHeap::texture_slots_flip`]); on any thread. Not if the heap is at
/// something else: the next texture pass does.
pub(crate) fn flip_now() {
    let _ = super::with_view_heap(HostHeap::texture_slots_flip);
}

/// Since the start: slots made from their new view after its upload had run,
/// and those the title had written again by then.
pub(crate) static FLIPPED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The key of the record at `handle`, a view's descriptor slot; 0: none.
fn record_key(handle: u64) -> u64 {
    let [tag, i, generation, _] = super::read_head(handle);
    if tag == VIEW_TAG {
        u64::from(generation) << 32 | u64::from(i)
    } else {
        0
    }
}

/// Title memory by the placed texture views that describe it: per span of
/// memory (its start, its end at full size) the title slots holding a
/// view of a texture that takes exactly that span. A console title need
/// not clear a descriptor when it streams a texture out, so a newer view
/// that cannot be there together with an older one is all that says the
/// older one is stale ([`Spans::note`] says when that is). Views of one span with
/// different descriptions (the formats of one family, say) are one
/// texture's.
///
/// Spans may overlap: a texture's smallest levels lie at the start of its
/// memory, and a title that holds only those puts the next texture where
/// the larger ones would be (the title: three 512x256 textures
/// of 0x2c000 bytes each whose starts are 0x2000 and 0x4000 apart, all
/// three read by the same frame's draws, run 188). What is there of a
/// texture ends where the next one starts.
/// No host heap is needed, so it is tested without one.
#[derive(Default)]
pub(crate) struct Spans {
    by_start: std::collections::BTreeMap<u64, (u64, [u32; 12], std::collections::BTreeSet<u32>)>,
    by_slot: std::collections::HashMap<u32, u64>,
    /// The level each slot's view starts at, and where what it is read from
    /// ends ([`Spans::shows`]).
    first: std::collections::HashMap<u32, (u32, u64)>,
    /// The bytes a placed texture takes, by resource description: worked
    /// out once for each (a title writes the views of a few thousand
    /// descriptions, thousands of times a frame).
    sizes: std::collections::HashMap<[u32; 14], Option<u64>>,
}

/// Normalized identity of a placed texture resource description for [`Spans`]:
/// drops padding words (`[1]`, `[13]`) and normalizes format (`[8]`) to its
/// DXGI format family so UNORM/sRGB views of the same texture coexist while
/// same-byte-size textures of different dimensions/formats (e.g. 512x512 BC7 vs
/// 1024x512 BC1) immediately mark older slots stale.
fn placed_identity(resource: &[u32; 14]) -> [u32; 12] {
    [
        resource[0],
        resource[2],
        resource[3],
        resource[4],
        resource[5],
        resource[6],
        resource[7],
        crate::resource::family(resource[8]),
        resource[9],
        resource[10],
        resource[11],
        resource[12],
    ]
}

/// Upper bound on the first bytes of a placed texture that are its own: the
/// 4 KiB block a tiled texture's smallest levels share, capped at each
/// texture's own byte span so smaller linear textures packed back-to-back
/// inside a 4 KiB page (such as 256-byte-aligned 1D tint LUTs) do not clash
/// with disjoint neighbours. (Of 129 pairs of overlapping tiled neighbours in
/// the listings of runs 188 and 189, none starts closer than 0x2000 to the
/// one before it.)
const HEAD: u64 = 4096;

impl Spans {
    /// The bytes of title memory a placed texture with the resource
    /// description `desc` takes (`crate::resource::placed_bytes`).
    fn bytes(&mut self, desc: &[u32; 14]) -> Option<u64> {
        if let Some(&known) = self.sizes.get(desc) {
            return known;
        }
        let bytes = crate::resource::placed_bytes(desc);
        self.sizes.insert(*desc, bytes);
        bytes
    }

    /// The starts of the spans that overlap `[start, end)`, each taken to
    /// end where the next one starts: the last span that starts before
    /// `start`, if it reaches past it at full size, and every span that
    /// starts inside.
    fn overlapping(&self, start: u64, end: u64) -> Vec<u64> {
        let before = self
            .by_start
            .range(..start)
            .next_back()
            .filter(|(_, span)| span.0 > start)
            .map(|(at, _)| *at);
        before
            .into_iter()
            .chain(self.by_start.range(start..end).map(|(at, _)| *at))
            .collect()
    }

    /// Slot `index` holds a view of a texture in `[start, end)`. `newer`:
    /// the title wrote it now, so the slots whose views cannot be there
    /// with it are stale: they are returned, and forgotten. Those are the
    /// views whose own first block (at most [`HEAD`] bytes, capped at the
    /// texture's byte length) overlaps `[start, end.min(start + HEAD))`, at
    /// another address or with another length/identity: no two textures share
    /// the block of their smallest levels, contiguous sub-4 KiB linear
    /// textures coexist without evicting one another, and a view that only
    /// reaches into the address range of an older tiled texture's larger
    /// levels says nothing. (Any overlap at full size was the rule until run
    /// 188, where it made null the slots of textures packed that way: each
    /// view written took its neighbours out of the queue and off the card,
    /// for good.) Otherwise (a draw made the slot from what it held) a view
    /// that clashes with other spans is left out.
    #[cfg(test)]
    fn note(&mut self, index: u32, start: u64, end: u64, newer: bool) -> Vec<u32> {
        self.note_with_id(index, start, end, [0; 12], newer)
    }

    fn note_with_id(
        &mut self,
        index: u32,
        start: u64,
        end: u64,
        identity: [u32; 12],
        newer: bool,
    ) -> Vec<u32> {
        let same = |span: Option<&(u64, [u32; 12], std::collections::BTreeSet<u32>)>| {
            span.is_some_and(|s| s.0 == end && s.1 == identity)
        };
        if self.by_slot.get(&index) == Some(&start) && same(self.by_start.get(&start)) {
            return Vec::new();
        }
        self.forget(index);
        if end <= start {
            return Vec::new();
        }
        // The spans whose own first block (at most `HEAD` bytes) overlaps
        // `[start, head_end)`.
        let head_end = end.min(start.saturating_add(HEAD));
        let clashing: Vec<u64> = self
            .by_start
            .range(start.saturating_sub(HEAD - 1)..head_end)
            .filter(|&(&at, &(old_end, _, _))| old_end.min(at.saturating_add(HEAD)) > start)
            .map(|(&at, _)| at)
            .collect();
        let mut stale = Vec::new();
        for at in clashing {
            if at == start && same(self.by_start.get(&at)) {
                continue;
            }
            if !newer {
                return stale;
            }
            if let Some((old_end, _, slots)) = self.by_start.remove(&at) {
                crate::um::lazy::tex_span(at, old_end, false);
                // The first of them are said with both spans, to tell a
                // replacement from a neighbour in one launch's log.
                static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
                    tracing::info!(
                        slot = index,
                        start = format_args!("{start:#x}"),
                        end = format_args!("{end:#x}"),
                        stale_start = format_args!("{at:#x}"),
                        stale_end = format_args!("{old_end:#x}"),
                        stale_slots = slots.len(),
                        "a placed texture view makes older views of other memory stale"
                    );
                }
                for slot in slots {
                    self.by_slot.remove(&slot);
                    stale.push(slot);
                }
            }
        }
        self.by_start
            .entry(start)
            .or_insert_with(|| {
                crate::um::lazy::tex_span(start, end, true);
                (end, identity, Default::default())
            })
            .2
            .insert(index);
        self.by_slot.insert(index, start);
        stale
    }

    /// The view in slot `index` starts at level `first` of its texture; the
    /// memory of that and the smaller levels ends at `end`.
    fn shows(&mut self, index: u32, first: u32, end: u64) {
        self.first.insert(index, (first, end));
    }

    /// Whether slot `index`'s view is read from memory at or past `start`.
    fn reaches(&self, index: u32, start: u64) -> bool {
        self.first.get(&index).is_none_or(|&(_, end)| end > start)
    }

    /// The lowest level a view of the texture at `start` starts at.
    fn first_viewed(&self, start: u64) -> Option<u32> {
        self.by_start
            .get(&start)?
            .2
            .iter()
            .filter_map(|slot| self.first.get(slot))
            .map(|&(first, _)| first)
            .min()
    }

    /// Merges the lowest viewed mip level of every texture in `self` into `out`.
    fn collect_first_viewed(&self, out: &mut std::collections::HashMap<u64, u32>) {
        for (&start, (_, _, slots)) in &self.by_start {
            if let Some(first) = slots
                .iter()
                .filter_map(|slot| self.first.get(slot))
                .map(|&(first, _)| first)
                .min()
            {
                out.entry(start)
                    .and_modify(|prev| *prev = (*prev).min(first))
                    .or_insert(first);
            }
        }
    }

    /// The slots that hold a view of the texture at `start`.
    fn slots_at(&self, start: u64) -> Vec<u32> {
        self.by_start
            .get(&start)
            .map(|span| span.2.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Slot `index` holds no placed texture view any more.
    fn forget(&mut self, index: u32) {
        self.first.remove(&index);
        let Some(start) = self.by_slot.remove(&index) else {
            return;
        };
        if let Some(span) = self.by_start.get_mut(&start) {
            span.2.remove(&index);
            if span.2.is_empty()
                && let Some((old_end, _, _)) = self.by_start.remove(&start)
            {
                crate::um::lazy::tex_span(start, old_end, false);
            }
        }
    }

    /// The slots whose texture's memory overlaps `[start, end)`.
    fn slots_in(&self, start: u64, end: u64) -> Vec<u32> {
        self.overlapping(start, end)
            .iter()
            .filter_map(|at| self.by_start.get(at))
            .flat_map(|span| span.2.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }

    /// The slots of the textures that hold bytes of `[start, end)`, for a
    /// write there: as [`Spans::slots_in`], but when a texture starts at
    /// `start` itself the one before it is left out (it ends where that
    /// one starts, and a request that fills a texture begins at its first
    /// byte: `slots_in` would name its neighbour with every such write).
    fn slots_holding(&self, start: u64, end: u64) -> Vec<u32> {
        if end <= start {
            return Vec::new();
        }
        let before = if self.by_start.contains_key(&start) {
            None
        } else {
            self.by_start
                .range(..start)
                .next_back()
                .filter(|(_, span)| span.0 > start)
                .map(|(_, span)| span)
        };
        before
            .into_iter()
            .chain(self.by_start.range(start..end).map(|(_, span)| span))
            .flat_map(|span| span.2.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }
}

impl Drop for Spans {
    fn drop(&mut self) {
        for (&start, &(end, _, _)) in &self.by_start {
            crate::um::lazy::tex_span(start, end, false);
        }
    }
}

type ContentWrites = Mutex<std::collections::BTreeMap<u64, u64>>;
static INBOXES: Mutex<Vec<std::sync::Weak<ContentWrites>>> = Mutex::new(Vec::new());

pub(crate) fn may_hold_texture(start: usize, end: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    (end as u64) > SPANNED[0].load(Relaxed) && (start as u64) < SPANNED[1].load(Relaxed)
}

pub(crate) fn texture_writes(mut ranges: Vec<(u64, u64)>, writer: &'static str) {
    if ranges.is_empty() {
        return;
    }
    join(&mut ranges);
    static TRACE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let trace = TRACE.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_TRACE")
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
    });
    for &(start, end) in &ranges {
        if trace.is_some_and(|at| start <= at && at < end) {
            tracing::info!(writer, start, end, "texture content written");
        }
    }
    let sinks = INBOXES.lock().unwrap_or_else(|e| e.into_inner());
    for inbox in sinks.iter().filter_map(std::sync::Weak::upgrade) {
        let mut pending = inbox.lock().unwrap_or_else(|e| e.into_inner());
        for &(mut start, mut end) in &ranges {
            if let Some((&a, &b)) = pending.range(..=start).next_back()
                && b >= start
            {
                if b >= end {
                    continue;
                }
                pending.remove(&a);
                start = a;
            }
            while let Some((&a, &b)) = pending.range(start..=end).next() {
                pending.remove(&a);
                end = end.max(b);
            }
            pending.insert(start, end);
            if pending.len() >= 32768 {
                let low = *pending.first_key_value().unwrap().0;
                let high = *pending.last_key_value().unwrap().1;
                pending.clear();
                pending.insert(low, high);
            }
        }
    }
}

/// Since the last frame line: slots of placed textures that held bytes of
/// content written under them ([`texture_writes`]) when a pass took the
/// ranges, and of those the slots whose texture had been uploaded before
/// the write, which are uploaded again.
pub(crate) static CONTENT_SLOTS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Title memory the runtime mapped, unmapped or is about to write since a
/// texture pass last took the ranges ([`remapped`]).
static REMAPPED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Newly mapped or DirectStorage-targeted ranges whose head (offset 0) may
/// reuse a virtual address previously occupied by an already-made canonical
/// placed texture slot ([`HostHeap::invalidate_reused`]).
static REUSED_HEADS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
static REUSED_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the start: made placed slots checked on VA head remap/stream that
/// kept their tail (same texture), dead slots (`refs == 0`) unmade and removed
/// from `Spans`/`TextureQueue`, and live slots (`refs > 0`) unmade and re-queued
/// immediately at `frame`.
pub(crate) static REUSED_STATS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Records `[at, at + len)` as newly mapped or targeted by DirectStorage so
/// already-made canonical slots starting inside `[at, at + len)` are verified
/// against their mip-tail hash / queued state before `records::round` or
/// `picked_textures` hands them out to draws.
pub(crate) fn reused_heads(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    reused_heads_batch(&[(at, len)]);
}

pub(crate) fn reused_heads_batch(batch: &[(usize, usize)]) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    const MOST: usize = 1 << 15;
    if batch.is_empty() {
        return;
    }
    let lo = SPANNED[0].load(Relaxed);
    let hi = SPANNED[1].load(Relaxed);
    let any = batch.iter().any(|&(at, len)| {
        len != 0 && (at.saturating_add(len) as u64) > lo && (at as u64) < hi
    });
    if !any {
        return;
    }
    let mut ranges = REUSED_HEADS.lock().unwrap_or_else(|e| e.into_inner());
    for &(at, len) in batch {
        if len == 0 {
            continue;
        }
        let (start, end) = (at as u64, at.saturating_add(len) as u64);
        if end <= lo || start >= hi {
            continue;
        }
        if let Some(last) = ranges.last_mut()
            && last.1 == start
        {
            last.1 = end;
            continue;
        }
        if ranges.len() >= MOST {
            ranges.clear();
        }
        ranges.push((start, end));
    }
    if !ranges.is_empty() {
        REUSED_PENDING.store(true, Release);
    }
}

/// The lowest start and the highest end of any span of [`Spans`] so far
/// (the start is `u64::MAX` until there is one): what the runtime does to
/// memory outside is none of the texture pass's business.
static SPANNED: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(u64::MAX),
    std::sync::atomic::AtomicU64::new(0),
];

/// Since the start: slots whose view a newer view of other memory there
/// made stale; ranges of memory noted as mapped, unmapped or written;
/// ranges dropped because no pass took them; slots made due by such
/// ranges; and made slots whose memory was found unmapped (made null).
pub(crate) static STALE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// The runtime mapped or unmapped title memory `[at, at + len)`, or is
/// about to write it through the kernel (`crate::watch`): the placed
/// textures there may have arrived, gone, or changed with no descriptor
/// written. The range is kept for the next texture pass
/// ([`HostHeap::texture_slots_remapped`]). Called with the runtime's own
/// locks held: this locks one mutex of its own and calls nothing.
pub(crate) fn remapped(at: usize, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    /// Ranges kept until a pass takes them.
    const MOST: usize = 1 << 15;
    let (start, end) = (at as u64, at.saturating_add(len) as u64);
    if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
        return;
    }
    let mut ranges = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
    STALE[1].fetch_add(1, Relaxed);
    // Pages are mapped one after the other.
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    if ranges.len() >= MOST {
        // No pass runs (no shader that picks textures by index is bound):
        // the slots there are looked at when they are due, as before.
        STALE[2].fetch_add(ranges.len() as u64, Relaxed);
        ranges.clear();
    }
    ranges.push((start, end));
}

pub(crate) fn remapped_batch(batch: &[(usize, usize)]) {
    use std::sync::atomic::Ordering::Relaxed;
    const MOST: usize = 1 << 15;
    if batch.is_empty() {
        return;
    }
    let lo = SPANNED[0].load(Relaxed);
    let hi = SPANNED[1].load(Relaxed);
    let any = batch.iter().any(|&(at, len)| {
        len != 0 && (at.saturating_add(len) as u64) > lo && (at as u64) < hi
    });
    if !any {
        return;
    }
    let mut ranges = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
    for &(at, len) in batch {
        if len == 0 {
            continue;
        }
        let (start, end) = (at as u64, at.saturating_add(len) as u64);
        if end <= lo || start >= hi {
            continue;
        }
        STALE[1].fetch_add(1, Relaxed);
        if let Some(last) = ranges.last_mut()
            && last.1 == start
        {
            last.1 = end;
            continue;
        }
        if ranges.len() >= MOST {
            STALE[2].fetch_add(ranges.len() as u64, Relaxed);
            ranges.clear();
        }
        ranges.push((start, end));
    }
}

/// Ranges of memory, those that touch made one (DexNom/VIctory 921d8d3b:
/// several threads map and write, some 5,000 ranges a frame, the same
/// textures' over and over, and each was looked up).
fn join(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        if next.0 > last.1 {
            return false;
        }
        last.1 = last.1.max(next.1);
        true
    });
}

/// Frames for which a slot a draw read through a table counts as a table's
/// slot ([`HostHeap::tabled`]).
const TABLED_FRAMES: u64 = 240;

/// Frames a write of a table's slot waits in the queue for the draw that
/// reads it, before the slot is taken for one shaders pick by index.
/// Frames as `crate::frame::current` counts them: in its opening cutscene
/// The title begins two or three of them per frame it presents
/// (435 begun in the 353 s of run 52's, for some 140 presented).
const TABLED_GRACE: u64 = 8;

/// Frames for which a record copied into a slot a draw read through a
/// table is left to such a draw ([`HostHeap::copied_tabled`]).
const COPIED_FRAMES: u32 = 8;

/// In [`HostHeap::tabled`]: a draw read the slot in that frame.
const TABLED_READ: u32 = 1 << 31;

/// Since the start: writes of texture views into slots that count as a
/// table's (due later), and slots that left the queue because a draw read
/// them through a table.
pub(crate) static TABLED_WRITES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the queue of textures picked by index knows of a title slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Waiting {
    /// The frame from which the slot is due.
    due: u64,
    /// The frame it was written in.
    written: u64,
    /// Which write of the queue put it here: the pass hands it back with
    /// what it did, so a slot written again meanwhile stays as written.
    write: u64,
    /// Looks in a row that found nothing to upload (its memory not mapped,
    /// or no more of it than at the last upload).
    looks: u8,
    /// Consecutive looks that found committed all-zero memory and deferred
    /// inside the blank-memory grace window.
    blank_looks: u8,
    /// Wall-clock timestamp (`crate::host::now_ms`, non-zero) when this write
    /// first deferred for all-zero committed memory, so the grace window does
    /// not shrink at higher frame rates.
    blank_since: u64,
    /// Bytes of its memory that were mapped when it was last uploaded
    /// without all of it there; 0: not uploaded yet.
    mapped: u64,
    /// For a slot uploaded whole and looked at again
    /// ([`TextureQueue::recheck`]): where its memory is (address, bytes),
    /// the fingerprint it had at the upload, how many looks found it
    /// unchanged, and the frame of the upload. A fingerprint of 0: none.
    checked: (u64, u64, u64, u8, u64, Option<u64>),
    /// When the slot first waited for this (`crate::host::now_ms`), for
    /// `crate::texlate`: kept over writes until it is brought up to date;
    /// and whether it waited for its memory meanwhile.
    since: u64,
    waited: bool,
    /// When a look last found its memory away (or no more of it): 0 none.
    away: u64,
}

/// The queue of title slots whose texture view waits to be brought up to
/// date for shaders that pick textures by index: which are due, and in
/// which order (no host heap needed, so it is tested without one).
#[derive(Default)]
pub(crate) struct TextureQueue {
    slots: std::collections::BTreeMap<u32, Waiting>,
    writes: u64,
    writes_atomic: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Maintained O(1) census counts over `slots`: `mapped > 0` (`c[3]`) and
    /// `mapped == 0 && looks > 0` (`c[2]`), so `due_and_census` only visits
    /// `by_due.range(..=(frame, u32::MAX))` instead of scanning all queued slots.
    mapped_count: u64,
    waiting_mem_count: u64,
    /// Slots held back because the card had no room for the host copy
    /// they need ([`TextureQueue::hold`]), each with the write it was
    /// held as.
    held: std::collections::BTreeMap<u32, u64>,
    sleepers: std::collections::BTreeSet<(u64, u32)>,
    active: std::collections::HashSet<u32>,
    release_frame: Option<u64>,
    last_woken: (u64, u32),
    /// Which slots are in `slots`, for those who only want one out
    /// ([`Queued`]).
    queued: std::sync::Arc<Queued>,
    /// The slots by the frame they are due from: those whose frame came
    /// since the last walk ([`TextureQueue::hand_again`]).
    by_due: std::collections::BTreeSet<(u64, u32)>,
    /// The order the last walk of the queue made ([`Handed`]).
    handed: Handed,
}

/// The slots a walk of a [`TextureQueue`] put in order, handed out again to
/// the passes that follow for [`HANDED_MS`], with the census the walk made.
/// Every pass walked the queue: some 23,000 slots, 22,000 of them due, about
/// 2 ms under its lock for each of some four passes a frame, which left the
/// passes no time for the slots (run `play-20261201-211407`).
#[derive(Default)]
struct Handed {
    order: Vec<(u32, u64)>,
    at_ms: u64,
    /// The frame the order is for: slots due from a later one are put in.
    frame: u64,
    /// The most the walk was asked for: a pass asking for more walks again.
    max: usize,
    census: [u64; 5],
    /// Slots written or due sooner since the walk (at most one more than
    /// [`HANDED_MOST`]: more and the queue is walked again).
    since: Vec<u32>,
}

impl Handed {
    fn changed(&mut self, index: u32) {
        if self.since.len() <= HANDED_MOST {
            self.since.push(index);
        }
    }
}

/// How long the order of a walk of the queue is handed out again.
const HANDED_MS: u64 = 250;

/// The most slots of a walk's order kept to hand out again: each pass looks
/// up all it keeps, to leave out those served or changed since.
const HANDED_MOST: usize = 1024;

/// Walks asked for more than this many slots (a bake's) do not replace the
/// order handed out again.
const HANDED_ASK: usize = 4096;

/// A bit for each slot of a heap's [`TextureQueue`], changed under its lock
/// and read without it: most of the 50,000 descriptors a frame written,
/// looked at and made are not textures, and all of them took that lock to
/// take nothing out of the queue (12 ms a frame of waiting, run city1).
/// Empty: not known.
#[derive(Default)]
pub(crate) struct Queued(Box<[std::sync::atomic::AtomicU64]>);

impl Queued {
    fn new(slots: u32) -> Queued {
        Queued(
            (0..slots.div_ceil(64))
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
        )
    }

    fn set(&self, slot: u32, there: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        if let Some(word) = self.0.get(slot as usize / 64) {
            let bit = 1 << (slot % 64);
            if there {
                word.fetch_or(bit, SeqCst);
            } else {
                word.fetch_and(!bit, SeqCst);
            }
        }
    }

    /// Whether `slot` may be in the queue.
    fn may(&self, slot: u32) -> bool {
        let word = self.0.get(slot as usize / 64);
        word.is_none_or(|w| w.load(std::sync::atomic::Ordering::SeqCst) >> (slot % 64) & 1 != 0)
    }
}

/// Slots due of a [`TextureQueue`], of those looked at before and of the
/// others: the frame each was written in, the slot and its write's number.
type Due = [Vec<(u64, u32, u64)>; 2];

pub(crate) struct TextureLease<'a>(&'a HostHeap, u32);
impl Drop for TextureLease<'_> {
    fn drop(&mut self) {
        self.0
            .textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(&self.1);
    }
}

/// Keeps the earlier `due` frame when a tabled texture slot is rewritten while
/// still queued (`VICTORY_TABLED_FIRST_DUE`, on by default; `0` off), so
/// slots rewritten every frame do not starve indefinitely.
fn tabled_first_due() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_FIRST_DUE").is_none_or(|v| v != "0"))
}

impl TextureQueue {
    #[inline]
    fn census_counts(w: &Waiting) -> (u64, u64) {
        if w.mapped > 0 {
            (1, 0)
        } else if w.looks > 0 {
            (0, 1)
        } else {
            (0, 0)
        }
    }

    fn forget_hold(&mut self, index: u32) {
        if let Some(write) = self.held.remove(&index) {
            self.sleepers.remove(&(write, index));
        }
    }

    fn insert(&mut self, index: u32, waiting: Waiting) {
        self.forget_hold(index);
        let due = waiting.due;
        let (add_m, add_w) = Self::census_counts(&waiting);
        match self.slots.insert(index, waiting) {
            Some(old) => {
                let (sub_m, sub_w) = Self::census_counts(&old);
                self.mapped_count = self.mapped_count + add_m - sub_m;
                self.waiting_mem_count = self.waiting_mem_count + add_w - sub_w;
                self.by_due.remove(&(old.due, index));
            }
            None => {
                self.mapped_count += add_m;
                self.waiting_mem_count += add_w;
                self.queued.set(index, true);
            }
        }
        self.by_due.insert((due, index));
        self.handed.changed(index);
    }

    fn take_out(&mut self, index: u32) -> bool {
        self.forget_hold(index);
        let old = self.slots.remove(&index);
        let was = old.is_some();
        if let Some(old) = old {
            let (sub_m, sub_w) = Self::census_counts(&old);
            self.mapped_count -= sub_m;
            self.waiting_mem_count -= sub_w;
            self.by_due.remove(&(old.due, index));
            self.queued.set(index, false);
        }
        was
    }

    /// A texture view was written into slot `index` in `frame`, due from
    /// frame `due`. `seen`: it was not written, a draw or the pass made
    /// the host slot from a view the queue may hold already, which then
    /// stays as it is.
    fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
        if seen && self.slots.contains_key(&index) {
            return;
        }
        self.writes += 1;
        let write = self.writes;
        self.writes_atomic
            .store(write, std::sync::atomic::Ordering::Release);
        let due = if due != 0 && tabled_first_due() {
            self.slots
                .get(&index)
                .filter(|w| w.due != 0)
                .map_or(due, |w| w.due.min(due))
        } else {
            due
        };
        let (since, waited, away) = self.kept(index);
        self.insert(
            index,
            Waiting {
                due,
                written: frame,
                write,
                looks: 0,
                blank_looks: 0,
                blank_since: 0,
                mapped: 0,
                checked: (0, 0, 0, 0, 0, None),
                since,
                waited,
                away,
            },
        );
    }

    /// What a slot written again keeps of its wait.
    fn kept(&self, index: u32) -> (u64, bool, u64) {
        self.slots.get(&index).map_or_else(
            || (crate::host::now_ms(), false, 0),
            |w| (w.since, w.waited || w.looks > 0 || w.mapped > 0, w.away),
        )
    }

    /// When slot `index` began to wait, whether it waited for its memory, and
    /// when a look last found that away.
    fn since(&self, index: u32) -> Option<(u64, bool, u64)> {
        self.slots
            .get(&index)
            .map(|w| (w.since, w.waited || w.looks > 0 || w.mapped > 0, w.away))
    }

    fn remove(&mut self, index: u32) {
        self.take_out(index);
    }

    #[cfg(test)]
    fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
        Self::in_order(self.all_due(frame), max, frame)
    }

    /// The slots due at `frame`, for [`TextureQueue::in_order`].
    #[cfg(test)]
    fn all_due(&self, frame: u64) -> Due {
        self.due_and_census(frame, true).0
    }

    /// The slots due at `frame` (none unless `want`), and the queue's census
    /// for the frame line, in one walk of the queue: every pass walked it
    /// twice under its lock, some tens of thousands of slots.
    fn due_and_census(&self, frame: u64, want: bool) -> (Due, [u64; 5]) {
        let mut due = Due::default();
        let mut c = [
            self.slots.len() as u64,
            0,
            self.waiting_mem_count,
            self.mapped_count,
            0,
        ];
        for &(_, index) in self.by_due.range(..=(frame, u32::MAX)) {
            let Some(w) = self.slots.get(&index) else {
                continue;
            };
            c[1] += 1;
            c[4] = c[4].max(frame.saturating_sub(w.written));
            if want {
                due[usize::from(w.looks == 0 && w.mapped == 0)]
                    .push((w.written, index, w.write));
            }
        }
        (due, c)
    }

    /// What [`TextureQueue::due`] says of `due` (with nothing held: some
    /// ten thousand slots). Only the `max` it can hand out are ordered: the
    /// newest of those looked at before, the newest and the oldest of the
    /// others; picked out first in linear time, not all of them sorted for
    /// every pass.
    fn in_order([mut again, mut fresh]: Due, max: usize, frame: u64) -> Vec<(u32, u64)> {
        if max == 0 {
            return Vec::new();
        }
        if again.len() > max {
            let cut = again.len() - max;
            again.select_nth_unstable_by_key(cut, |v| v.2);
            again.drain(..cut);
        }
        if fresh.len() > 2 * max {
            let n = fresh.len();
            fresh.select_nth_unstable_by_key(max, |v| v.2);
            fresh[max..].select_nth_unstable_by_key(n - 2 * max, |v| v.2);
            fresh.drain(max..n - max);
        }
        again.sort_unstable_by_key(|v| v.2);
        fresh.sort_unstable_by_key(|v| v.2);
        let count = max.min(again.len() + fresh.len());
        let mut newest = again.is_empty() || frame & 2 == 0;
        let mut retry = frame & 1 == 0;
        let mut fresh = fresh.into_iter();
        let mut order = Vec::with_capacity(count);
        while order.len() < count {
            let (_, index, write) = if !again.is_empty() && (retry || fresh.len() == 0) {
                again.pop().unwrap()
            } else {
                let next = if newest {
                    fresh.next_back()
                } else {
                    fresh.next()
                };
                newest = !newest;
                next.unwrap()
            };
            order.push((index, write));
            retry = !retry;
        }
        order
    }

    /// The entry of `index` if it is still the write the pass was handed.
    fn same(&mut self, index: u32, write: u64) -> Option<&mut Waiting> {
        self.slots.get_mut(&index).filter(|w| w.write == write)
    }

    fn edit_wait(&mut self, index: u32, write: u64, edit: impl FnOnce(&mut Waiting)) -> bool {
        let TextureQueue {
            slots,
            by_due,
            handed,
            mapped_count,
            waiting_mem_count,
            ..
        } = self;
        let Some(w) = slots.get_mut(&index).filter(|w| w.write == write) else {
            return false;
        };
        let was = w.due;
        let (sub_m, sub_w) = Self::census_counts(w);
        edit(w);
        let (add_m, add_w) = Self::census_counts(w);
        *mapped_count = *mapped_count + add_m - sub_m;
        *waiting_mem_count = *waiting_mem_count + add_w - sub_w;
        if w.due != was {
            by_due.remove(&(was, index));
            by_due.insert((w.due, index));
            if w.due < was {
                handed.changed(index);
            }
        }
        true
    }

    /// The order of the last walk ([`Handed`]) to hand out at `frame`, up to
    /// `max` slots, while it is young and has slots left: the slots due
    /// since the walk (written, or due sooner, or their frame come), newest
    /// write first, ahead of those of the walk still due as they were.
    fn hand_again(&mut self, frame: u64, max: usize, now: u64) -> Option<Vec<(u32, u64)>> {
        let TextureQueue {
            slots,
            by_due,
            handed,
            ..
        } = self;
        if max > handed.max
            || frame < handed.frame
            || now.saturating_sub(handed.at_ms) >= HANDED_MS
            || handed.since.len() > HANDED_MOST
        {
            return None;
        }
        let come = (frame > handed.frame)
            .then(|| by_due.range((handed.frame + 1, 0)..=(frame, u32::MAX)))
            .into_iter()
            .flatten()
            .map(|&(_, index)| index);
        // Of the slots looked at before (`looks`, `mapped`: their backoff
        // ran out) and the others, as `in_order` has them.
        let mut new: Vec<(bool, u64, u32)> = handed
            .since
            .drain(..)
            .chain(come)
            .filter_map(|index| {
                let w = slots.get(&index)?;
                (w.due <= frame).then_some((w.looks == 0 && w.mapped == 0, w.write, index))
            })
            .collect();
        new.sort_unstable();
        new.dedup();
        let put_in: std::collections::HashSet<u32> = new.iter().map(|v| v.2).collect();
        handed.order.retain(|&(index, write)| {
            !put_in.contains(&index)
                && slots
                    .get(&index)
                    .is_some_and(|w| w.write == write && w.due <= frame)
        });
        // New writes in front, newest first; slots looked at before, whose
        // backoffs come due every frame, behind the walk's order.
        let fresh = new.partition_point(|v| !v.0);
        let to = |&(_, write, index): &(bool, u64, u32)| (index, write);
        handed.order.splice(0..0, new[fresh..].iter().rev().map(to));
        handed.order.extend(new[..fresh].iter().rev().map(to));
        handed.order.truncate(HANDED_MOST);
        handed.frame = frame;
        (!handed.order.is_empty()).then(|| handed.order[..handed.order.len().min(max)].to_vec())
    }

    /// Slot `index` is up to date: out of the queue until written again.
    fn done(&mut self, index: u32, write: u64) {
        if self.same(index, write).is_some() {
            self.take_out(index);
        }
    }

    /// Nothing to upload at slot `index` now: looked at again after 1, 2,
    /// 4, ... frames, at most `most`. Returns true if this was the first look.
    fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) -> bool {
        let mut first = false;
        self.edit_wait(index, write, |w| {
            first = w.looks == 0;
            w.due = frame + (1u64 << w.looks.min(16)).min(most.max(1));
            w.looks = w.looks.saturating_add(1);
            w.away = crate::host::now_ms();
        });
        first
    }

    /// The card has no room for the host copy slot `index` needs: it is
    /// not handed out again before the card has room again
    /// ([`TextureQueue::room`]). Nothing else of it changes: it
    /// is not a slot "waiting for its memory", and when it is due it has
    /// its old place among the slots never looked at. (It stayed due, so
    /// every pass on a full card looked at the same few hundred slots
    /// again and stopped there, and the slots behind them were never
    /// reached: the ones whose host copy exists and only wants bringing up
    /// to date, and the ones whose memory went, which is what lets host
    /// copies go and makes room.)
    fn hold(&mut self, index: u32, write: u64) {
        if self.edit_wait(index, write, |w| w.due = u64::MAX) {
            self.held.insert(index, write);
            self.sleepers.insert((write, index));
        }
    }

    /// The card has room again at `frame`: the slots held back for lack of
    /// it are due now, as if they had never been held. Returns how many.
    fn room(&mut self, frame: u64) -> usize {
        self.sleepers.clear();
        let held = std::mem::take(&mut self.held);
        let mut back = 0;
        for (index, write) in held {
            if self.edit_wait(index, write, |w| w.due = w.due.min(frame)) {
                back += 1;
            }
        }
        back
    }

    fn wake(&mut self, frame: u64, room: bool, wanted: &[(u32, u64)]) {
        for &(index, observed) in wanted {
            if let Some(&write) = self.held.get(&index)
                && write <= observed
            {
                self.forget_hold(index);
                self.edit_wait(index, write, |w| w.due = frame);
            }
        }
        if self.release_frame.replace(frame) == Some(frame) {
            return;
        }
        const WAKE_ROOM: usize = 1024;
        const WAKE_FULL: usize = 32;
        let limit = if room { WAKE_ROOM } else { WAKE_FULL };
        for _ in 0..limit {
            use std::ops::Bound::{Excluded, Unbounded};
            let next = self
                .sleepers
                .range((Excluded(self.last_woken), Unbounded))
                .next()
                .or_else(|| self.sleepers.first())
                .copied();
            let Some((write, index)) = next else { break };
            self.last_woken = (write, index);
            self.sleepers.remove(&(write, index));
            self.held.remove(&index);
            self.edit_wait(index, write, |w| w.due = frame);
        }
    }

    /// Defers a slot whose committed memory currently reads all zeros, polling
    /// every `step` frames while wall-clock elapsed time since the first blank
    /// poll is under `max_ms` (`u64::MAX` for unlimited deferral). Returns
    /// `true` if deferred, or `false` once the wall-clock grace window has
    /// elapsed so genuinely blank masks and emissive maps upload promptly.
    fn defer_blank(
        &mut self,
        index: u32,
        write: u64,
        frame: u64,
        step: u64,
        max_ms: u64,
    ) -> bool {
        self.defer_blank_at(index, write, frame, step, max_ms, crate::host::now_ms())
    }

    fn defer_blank_at(
        &mut self,
        index: u32,
        write: u64,
        frame: u64,
        step: u64,
        max_ms: u64,
        now_ms: u64,
    ) -> bool {
        let Some(w) = self.slots.get(&index) else {
            return false;
        };
        if w.write != write {
            return false;
        }
        if max_ms != u64::MAX
            && w.blank_since != 0
            && now_ms.saturating_sub(w.blank_since) >= max_ms
        {
            return false;
        }
        self.edit_wait(index, write, |w| {
            w.due = frame + step.max(1);
            if max_ms != u64::MAX {
                if w.blank_since == 0 {
                    w.blank_since = now_ms.max(1);
                }
                w.blank_looks = w.blank_looks.saturating_add(1);
            }
        })
    }

    /// Whether a queued slot should wake immediately at `frame` when title
    /// memory under it is written (`written_slots`): already uploaded (partly
    /// or whole), or sleeping after a prior `later` or `defer_blank` poll.
    #[inline]
    fn should_wake_on_write(w: &Waiting, frame: u64) -> bool {
        w.mapped > 0 || w.checked.2 != 0 || (w.due > frame && (w.looks > 0 || w.blank_looks > 0))
    }

    /// Slot `index` was uploaded with `mapped` bytes of its memory there,
    /// not all of it: looked at again from frame `due`.
    fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
        self.edit_wait(index, write, |w| {
            (w.due, w.looks, w.blank_looks, w.blank_since, w.mapped) = (due, 0, 0, 0, mapped.max(1));
        });
    }

    /// Slot `index` was uploaded whole from memory `at` (address, bytes)
    /// with fingerprint `print`: looked at again from frame `due`, for a
    /// title that fills a texture's memory after it wrote the view (the
    /// `looks`-th such look; `uploaded` is the upload's frame).
    #[allow(clippy::too_many_arguments)]
    fn recheck(
        &mut self,
        index: u32,
        write: u64,
        due: u64,
        at: (u64, u64),
        print: u64,
        looks: u8,
        uploaded: u64,
        watch: Option<u64>,
    ) {
        self.edit_wait(index, write, |w| {
            (w.due, w.looks, w.blank_looks, w.blank_since, w.mapped) = (due, 1, 0, 0, 0);
            w.checked = (at.0, at.1, print, looks, uploaded, watch);
        });
    }

    /// What [`TextureQueue::recheck`] noted of slot `index`, if it is
    /// waiting for such a look.
    fn checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64, Option<u64>)> {
        self.slots
            .get(&index)
            .map(|w| w.checked)
            .filter(|c| c.2 != 0)
    }

    /// The memory slot `index`'s texture lies in was mapped, unmapped or
    /// written in `frame`: the slot is looked at from frame `due` as one
    /// written now, whatever was known of it (a pass at work on it does
    /// not take it out).
    fn changed(&mut self, index: u32, frame: u64, due: u64) {
        self.writes += 1;
        let write = self.writes;
        self.writes_atomic
            .store(write, std::sync::atomic::Ordering::Release);
        let due = self.slots.get(&index).map_or(due, |w| w.due.min(due));
        let (since, waited, away) = self.kept(index);
        self.insert(
            index,
            Waiting {
                due,
                written: frame,
                write,
                looks: 0,
                blank_looks: 0,
                blank_since: 0,
                mapped: 0,
                checked: (0, 0, 0, 0, 0, None),
                since,
                waited,
                away,
            },
        );
    }

    /// Bytes of slot `index`'s memory that were mapped at its last upload
    /// (0: not uploaded, or all of it was).
    fn mapped(&self, index: u32) -> u64 {
        self.slots.get(&index).map_or(0, |w| w.mapped)
    }

    /// For the frame line: slots in the queue; of them due at `frame`;
    /// waiting for their memory (looked at, never uploaded); uploaded in
    /// part; and the frames the oldest due one has waited since its write.
    #[cfg(test)]
    fn census(&self, frame: u64) -> [u64; 5] {
        self.due_and_census(frame, false).1
    }
}

/// Whether `view` is of a texture the title may fill itself: a texture it
/// placed in memory, or a texture object.
pub(crate) fn is_texture_view(view: &View) -> bool {
    match view {
        View::Placed(false, resource, _) => resource[0] != 1,
        View::Shader(r, _) => crate::resource::buffer_bytes(*r as crate::object::This).is_none(),
        _ => false,
    }
}

/// Buffer views left null because the host would refuse them
/// ([`buffer_view_ok`]), since the start.
pub(crate) static REFUSED_VIEWS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Whether the host device is gone, and why (the first time it is asked
/// after that): for passes that make many views, to name the one that did
/// it.
pub(crate) fn device_removed() -> Option<String> {
    let host = host()?;
    // SAFETY: a plain query.
    let reason = unsafe { host.device.GetDeviceRemovedReason() };
    reason.err().map(|e| e.to_string())
}

/// Writes of title view-heap slots with a placed texture view and with a
/// view of a texture object, since the start (diagnostic counts).
pub(crate) static PLACED_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(crate) static OBJECT_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Bytes per element of a buffer view, as the console's descriptor holds
/// them for indexed reads (structured: the stride; raw: 1, the index is the
/// byte; typed: the format's); `None` if `view` is not a buffer view.
fn view_stride(view: &View) -> Option<u32> {
    let (stride, raw, format) = view_elements(view)?;
    Some(if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    })
}

/// What else the table of strides says of a typed buffer view of an integer
/// format (`victory_shader::emit::VIEW_INTEGER`); 0 for any other view.
fn view_kind(view: &View) -> u32 {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    match view_elements(view) {
        Some((0, false, 3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62)) => VIEW_INTEGER,
        Some((0, false, 4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64)) => {
            VIEW_INTEGER | VIEW_SIGNED
        }
        _ => 0,
    }
}

fn raw_half_word(view: &View) -> u32 {
    if matches!(view, View::Unordered(..) | View::Placed(true, ..))
        && matches!(
            view_elements(view),
            Some((0, false, 12 | 14 | 36 | 38 | 57 | 59))
        )
        && buffer_range(view)
            .is_some_and(|(at, len)| at.is_multiple_of(RAW_ALIGN) && len.is_multiple_of(4))
    {
        victory_shader::emit::VIEW_RAW_HALF
    } else {
        0
    }
}

pub(crate) fn slot_word(view: &View) -> u32 {
    view_stride(view).unwrap_or(0) | view_kind(view) | raw_half_word(view)
}

/// A buffer view's structure stride, whether it is raw, and its format;
/// `None` if `view` is not a buffer view.
pub(crate) fn view_elements(view: &View) -> Option<(u32, bool, u32)> {
    const BUFFER: u32 = 1;
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(_, Some(d)) if d[1] == BUFFER => (d, false),
        View::Unordered(_, _, Some(d)) if d[1] == BUFFER => (d, true),
        View::Placed(unordered, resource, d) if resource[0] == BUFFER => {
            (d[..10].try_into().ok()?, *unordered)
        }
        _ => return None,
    };
    // SAFETY: buffer views' union members.
    Some(unsafe {
        if unordered {
            let d = uav_desc(words);
            let b = d.Anonymous.Buffer;
            (
                b.StructureByteStride,
                b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0,
                d.Format.0 as u32,
            )
        } else {
            let d = srv_desc(words);
            let b = d.Anonymous.Buffer;
            (
                b.StructureByteStride,
                b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0,
                d.Format.0 as u32,
            )
        }
    })
}

/// Whether a buffer view that begins `offset` bytes into its host copy begins
/// where no host view can: raw views begin on 16 bytes, others on a multiple
/// of their elements (`stride` of a structured one, which is made raw where it
/// can be, `element` of a typed one). The console's begin on any dword, and
/// the title puts parameter blocks at ring positions: a raw view of 128 bytes
/// at 8 (the colour table bakes'), structured ones of elements that are no
/// divisor of their place (the culling's 456-byte constants). A typed one is
/// made on the same memory from further in ([`crate::shadow::phase`]); the
/// others are refused. With no raw twin, an untyped structured view also
/// has to begin on the raw alignment. A typed view of 12-byte elements is off
/// them when its start is a multiple of 16 but not a multiple of 12.
fn off_elements(offset: u64, stride: u32, raw: bool, element: u64, has_raw_twins: bool) -> bool {
    let align = RAW_ALIGN;
    let needs_raw = stride > 0 && stride.is_multiple_of(4) && !has_raw_twins;
    if raw || needs_raw {
        !offset.is_multiple_of(align)
    } else if stride > 0 {
        !offset.is_multiple_of(align) && !offset.is_multiple_of(u64::from(stride))
    } else {
        element > 0 && !offset.is_multiple_of(element)
    }
}

pub(crate) const RAW_ALIGN: u64 = 4;

/// Whether `view` has a raw twin when its host slot is made:
/// a buffer view or a constant buffer's.
fn twinned(view: &View) -> bool {
    matches!(view, View::Constant(..)) || view_elements(view).is_some()
}

/// The buffer the view at `start` is made on: `shadow`, the one its buffer
/// has, or the same memory from further in where the view is off that one's
/// elements ([`off_elements`]).
fn view_home(
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    start: u64,
    (stride, raw, format): (u32, bool, u32),
) -> std::sync::Arc<crate::shadow::Shadow> {
    let Some(offset) = shadow.offset_in(start).map(|_| shadow.offset(start)) else {
        return shadow;
    };
    let element = crate::resource::element(format).map_or(0, |(bytes, _)| bytes);
    // Pick the same copy when creating the descriptor and when refreshing it,
    // even if the latter lookup comes before the title creates its view heap.
    if stride > 0 {
        probe_view_limit();
    }
    let has_raw_twins = victory_shader::emit::raw_views() != 0;
    if !off_elements(offset, stride, raw, element, has_raw_twins) {
        return shadow;
    }
    if stride == 0
        && !raw
        && shadow.in_place()
        && let Some(phase) = crate::shadow::phase(&shadow, element, offset)
    {
        return phase;
    }
    shadow
}

/// For device-removed reports: what the slots of the title's view heap that
/// the words of user data may name hold now ([`crate::host::indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slots(words: &[u32]) -> Vec<(usize, u32, String)> {
    super::with_view_heap(|host| {
        crate::host::indirects::slots(words, host.count, 6)
            .into_iter()
            .take(24)
            .map(|(word, slot)| (word, slot, host.describe_slot(slot).unwrap_or_default()))
            .collect()
    })
    .unwrap_or_default()
}

/// For `crate::book`: the bytes of up to `n` descriptors of the view heap from
/// slot `at` on (from the first twin on, where `at` lies before it and past
/// the others), as the card's heap has them: the first slot, the bytes, and
/// the slot behind the last one worth reading.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_bytes(at: u32, n: u32) -> Option<(u32, Vec<u8>, u32)> {
    super::with_view_heap(|host| {
        let own = host.count + host.dynamic;
        let end = if host.raw == 0 { own } else { host.raw + own };
        let at = if at >= own && at < host.raw {
            host.raw
        } else {
            at
        };
        let stop = if at < own { own } else { end };
        let n = n.min(stop.saturating_sub(at));
        if n == 0 || host.step != 32 {
            return None;
        }
        let mut bytes = vec![0u8; n as usize * 32];
        crate::host::read_into(host.cpu(at).ptr as *const u8, &mut bytes)
            .then_some((at, bytes, end))
    })?
}

/// For `crate::book`: what our books say of a slot of the view heap.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_story(slot: u32) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;
    super::with_view_heap(|host| {
        let (index, twin) = if host.raw != 0 && slot >= host.raw { (slot - host.raw, true) } else { (slot, false) };
        let mut text = if index < host.count {
            format!("title slot {index}, made from {}", host.describe_slot(index).unwrap_or_default())
        } else {
            let taken = host.next.lock().unwrap_or_else(|e| e.into_inner()).1.get((index - host.count) as usize).copied();
            format!("dynamic slot {} (taken {taken:?})", index - host.count)
        };
        if twin {
            let made = host.twins.get(index as usize).map(|t| t.load(Relaxed));
            text.push_str(&format!(", its raw twin (made {made:?})"));
        }
        if let Some(at) = host.written.get(slot as usize) {
            text.push_str(&format!(", written last at {:.1} s", f64::from(at.load(Relaxed)) / 1e3));
        }
        let before = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).get(&index).copied();
        if let Some((was, at, (started, finished), by)) = before {
            let what = match view_at(was as u32, (was >> 32) as u32) {
                _ if was == 0 => "nothing (or the neutral texture)".into(),
                None => "a view that is gone".into(),
                Some(view) => format!("{view:?}").chars().take(160).collect::<String>(),
            };
            text.push_str(&format!(
                ", changed ({by}) at {:.3} s with submissions {started} begun and {finished} finished, showed before: {what}",
                at as f64 / 1e3
            ));
        }
        let kept = host.kept_in(index);
        match kept {
            None => text.push_str(", holds nothing"),
            Some(resource) => {
                // SAFETY: a resource the slot holds.
                let d = unsafe { resource.GetDesc() };
                let gpu = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    // SAFETY: as above.
                    unsafe { resource.GetGPUVirtualAddress() }
                } else {
                    0
                };
                text.push_str(&format!(
                    ", holds {:#x}: dimension {} {}x{}x{} levels {} f{} at {gpu:#x}, {} references",
                    resource.as_raw() as usize,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::references(&resource)
                ));
            }
        }
        text
    })
    .unwrap_or_default()
}

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!(
                "{:#x} past its end (slot {})",
                va - start - bytes,
                (va - start) / step
            )
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// The size of every host view heap, more than the 1,000,000 views of
/// resource binding tiers 1 and 2 (a host that stops there does not run the
/// title, [`probe_view_limit`]): the title's heap (a little over 1,000,000
/// views in the retail game) plus [`DYNAMIC`] fits with room to spare, and
/// the last slot is the null slot every view index at or past it reads.
const VIEWS: u32 = 1 << 21;

/// The smaller heap a host that cannot hold [`VIEWS`] takes instead: the
/// title's own heap (its highest seen slot is about 720,000) plus the
/// dynamic slots, and the null slot at the end. Ported from the
/// delacor/VIctory fork's `PORTABLE_VIEWS` fallback, which runs the same
/// title on a Navi 14 with a 256 MiB BAR that refuses a 2^21-view heap.
const PORTABLE_VIEWS: u32 = 1_000_000;

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator now (`set_view_heap_limit`) instead of when the title's
/// heap is made: a shader keeps the limit it was translated with, and the
/// title makes 25 pipelines (their shaders translated at once) before it
/// makes its view heap. Called before a shader is translated and before a
/// view heap is made.
///
/// Every host clamps. A host that caps view heaps at 1,000,000 views
/// (NVIDIA) hung on a view index past the heap; one that does not (AMD
/// RDNA3, RX 7900 XT) took a page fault and removed the device on entering
/// the world: a compute program read view slot 16,777,088 (0xffff80) of a
/// heap of 1,507,328, past its end. Unclamped, that index is undefined on
/// any host.
/// Hardware raw buffer `V#` descriptor template `(dw1_hi, dw3)` probed once
/// from RADV's `VK_EXT_descriptor_heap` layout when [`probe_view_limit`] runs.
static VSHARP_TEMPLATE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
static TSHARP_NULL_DESC: std::sync::OnceLock<[u32; 8]> = std::sync::OnceLock::new();

/// Probed `(dw1_hi, dw3)` fields for writing 16-byte raw buffer `V#`
/// descriptors directly into `HostHeap[slot] + 16` (`records_vsharp()`).
pub(crate) fn vsharp_template() -> Option<(u32, u32)> {
    VSHARP_TEMPLATE.get().copied()
}

/// Probed 32-byte null texture `T#` descriptor (`null_view`) written to unused
/// slots in the `TSHARP_BASE..TSHARP_TOTAL_SLOTS` mirror (`records_tsharp()`).
pub(crate) fn tsharp_null_desc() -> [u32; 8] {
    TSHARP_NULL_DESC.get().copied().unwrap_or([0; 8])
}

fn vsharp_wanted() -> bool {
    crate::records::copy_wanted()
        && victory_shader::emit::records_carry_ranges()
        && std::env::var_os("VICTORY_RECORDS_VSHARP").is_none_or(|v| v != "0")
}

fn tsharp_wanted() -> bool {
    victory_shader::emit::records_vsharp()
        && std::env::var_os("VICTORY_RECORDS_TSHARP").is_none_or(|v| v != "0")
}

/// Verifies at startup that CPU staging descriptor handles `(ptr & !31)` hold
/// the exact 32-byte hardware `T#` descriptor copied by `CopyDescriptorsSimple`
/// into a shader-visible `HostHeap` (`VK_EXT_descriptor_heap` on RADV), and
/// returns the exact 8-dword null texture `T#` descriptor.
fn probe_records_tsharp(host: &crate::host::Host) -> Option<[u32; 8]> {
    const PROBE_SLOTS: u32 = 2;
    // SAFETY: plain D3D12 queries and temporary resources dropped on return.
    unsafe {
        let step = host
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        if step != 32 {
            return None;
        }
        let cpu_heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: PROBE_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok()?;
        let gpu_heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: PROBE_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let cpu0 = cpu_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let gpu0 = gpu_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        if gpu0 & 31 != 0 {
            return None;
        }
        let cpu_at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: cpu0 + (i * step) as usize,
        };
        let gpu_at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: gpu0 + (i * step) as usize,
        };
        let read8 = |ptr: usize| -> Option<[u32; 8]> {
            let mut b = [0u8; 32];
            crate::host::read_into(ptr as *const u8, &mut b).then(|| {
                let mut w = [0u32; 8];
                for i in 0..8 {
                    w[i] = u32::from_le_bytes([
                        b[i * 4],
                        b[i * 4 + 1],
                        b[i * 4 + 2],
                        b[i * 4 + 3],
                    ]);
                }
                w
            })
        };
        // Slot 0: null 2D texture SRV (`null_view`).
        let null_desc_in = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        host.device.CreateShaderResourceView(
            None::<&ID3D12Resource>,
            Some(&null_desc_in),
            cpu_at(0),
        );
        host.device.CopyDescriptorsSimple(
            1,
            gpu_at(0),
            cpu_at(0),
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        );
        let null_cpu = read8(cpu_at(0).ptr & !31)?;
        let null_gpu = read8(gpu_at(0).ptr)?;
        if null_cpu != null_gpu {
            return None;
        }
        // Slot 1: real 4x4 RGBA8 Texture2D SRV.
        let mut tex: Option<ID3D12Resource> = None;
        host.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 4,
                    Height: 4,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut tex,
            )
            .ok()?;
        let tex = tex?;
        host.device
            .CreateShaderResourceView(&tex, Some(&null_desc_in), cpu_at(1));
        host.device.CopyDescriptorsSimple(
            1,
            gpu_at(1),
            cpu_at(1),
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        );
        let tex_cpu = read8(cpu_at(1).ptr & !31)?;
        let tex_gpu = read8(gpu_at(1).ptr)?;
        if tex_cpu != tex_gpu || tex_gpu == [0; 8] || tex_gpu == null_gpu {
            return None;
        }
        Some(null_gpu)
    }
}

/// Verifies at startup that shader-visible `CBV_SRV_UAV` heaps use 32-byte
/// persistently mapped slots with a 16-byte raw buffer `V#` at `+16`
/// (identical for raw SRV and raw UAV), an all-zero null `V#`, and a
/// self-referencing heap SSBO `V#` in the `-64` redzone (vkd3d-proton
/// `VK_EXT_descriptor_heap` on RADV). Returns `Some((dw1_hi, dw3))` only when
/// every check passes cleanly.
fn probe_records_vsharp(host: &crate::host::Host) -> Option<(u32, u32)> {
    const PROBE_SLOTS: u32 = 8;
    // SAFETY: plain D3D12 queries and temporary resources dropped on return.
    unsafe {
        let step = host
            .device
            .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        if step != 32 {
            return None;
        }
        let heap: ID3D12DescriptorHeap = host
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: PROBE_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let cpu0 = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        if cpu0 < 64 {
            return None;
        }
        let mut redzone_bytes = [0u8; 16];
        if !crate::host::read_into((cpu0 - 64) as *const u8, &mut redzone_bytes) {
            return None;
        }
        let words4 = |b: [u8; 16]| -> [u32; 4] {
            [
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
            ]
        };
        let redzone = words4(redzone_bytes);
        if redzone[2] != PROBE_SLOTS * step {
            return None;
        }
        let (srv_buf, _) = host.upload_buffer(512)?;
        let uav_buf = host.uav_buffer(512)?;
        let srv_va = srv_buf.GetGPUVirtualAddress() & 0xFFFF_FFFF_FFFF;
        let uav_va = uav_buf.GetGPUVirtualAddress() & 0xFFFF_FFFF_FFFF;
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: cpu0 + (i * step) as usize,
        };
        let raw_srv = |first: u64, elems: u32| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: elems,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        let raw_uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 8,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        host.device
            .CreateShaderResourceView(&srv_buf, Some(&raw_srv(0, 8)), at(1));
        host.device
            .CreateShaderResourceView(&srv_buf, Some(&raw_srv(64, 8)), at(2));
        host.device
            .CreateUnorderedAccessView(&uav_buf, None, Some(&raw_uav), at(3));
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&raw_srv(0, 0)), at(4));

        let read_hi = |slot: u32| -> Option<[u32; 4]> {
            let mut b = [0u8; 16];
            crate::host::read_into((at(slot).ptr + 16) as *const u8, &mut b).then(|| words4(b))
        };
        let (w1, w2, w3, w4) = (read_hi(1)?, read_hi(2)?, read_hi(3)?, read_hi(4)?);
        let va_of = |w: [u32; 4]| u64::from(w[0]) | (u64::from(w[1] & 0xFFFF) << 32);
        let dw1_hi = w1[1] & !0xFFFF;
        let dw3 = w1[3];
        if va_of(w1) != srv_va
            || va_of(w2) != srv_va + 256
            || va_of(w3) != uav_va
            || w1[2] != 32
            || w2[2] != 32
            || w3[2] != 32
            || (w2[1] & !0xFFFF) != dw1_hi
            || (w3[1] & !0xFFFF) != dw1_hi
            || dw3 == 0
            || w2[3] != dw3
            || w3[3] != dw3
            || redzone[3] != dw3
            || w4 != [0, 0, 0, 0]
        {
            return None;
        }
        Some((dw1_hi, dw3))
    }
}

pub(crate) fn probe_view_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(host) = host() else { return };
        let fits = |count: u32| {
            // SAFETY: plain heap creation; the heap is released at once.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            };
            made.is_ok()
        };
        // A host that cannot hold VIEWS (its descriptor allocation fails) may
        // still hold PORTABLE_VIEWS: on such a host the title's heap fills
        // most of the slots, and a view index past the null slot reads the
        // null slot (never an address past the heap). Checked from the first
        // shader on, before the title makes its heap.
        let views = if fits(VIEWS) {
            VIEWS
        } else if fits(PORTABLE_VIEWS) {
            PORTABLE_VIEWS
        } else {
            crate::host::fail(format_args!(
                "the host makes no view heap of {PORTABLE_VIEWS} views: the title's view records are read through one"
            ))
        };
        tracing::info!(
            views,
            "host view heaps hold {views} views; view indices are clamped to the null slot at the end from the first shader on"
        );
        victory_shader::emit::set_view_heap_limit(views - 1);
        victory_shader::emit::set_records(views - 1 - crate::records::RESERVED);
        victory_shader::emit::set_records_copy(crate::records::copy_wanted());
        if fits(2 * victory_shader::emit::RECORD_TWINS) {
            victory_shader::emit::set_record_twins(victory_shader::emit::RECORD_TWINS);
            if views == VIEWS
                && vsharp_wanted()
                && fits(victory_shader::emit::VSHARP_TOTAL_SLOTS)
            {
                if let Some((dw1_hi, dw3)) = probe_records_vsharp(host) {
                    let _ = VSHARP_TEMPLATE.set((dw1_hi, dw3));
                    victory_shader::emit::set_records_vsharp(true);
                    tracing::info!(
                        slots = victory_shader::emit::VSHARP_TOTAL_SLOTS,
                        mb = (victory_shader::emit::VSHARP_TOTAL_SLOTS as u64 * 32) >> 20,
                        dw1_hi = format_args!("{dw1_hi:#010x}"),
                        dw3 = format_args!("{dw3:#010x}"),
                        "records: direct hardware V# buffer descriptors inside HostHeap"
                    );
                    if tsharp_wanted() && fits(victory_shader::emit::TSHARP_TOTAL_SLOTS) {
                        if let Some(null_desc) = probe_records_tsharp(host) {
                            let _ = TSHARP_NULL_DESC.set(null_desc);
                            victory_shader::emit::set_records_tsharp(true);
                            tracing::info!(
                                slots = victory_shader::emit::TSHARP_TOTAL_SLOTS,
                                mb = (victory_shader::emit::TSHARP_TOTAL_SLOTS as u64 * 32) >> 20,
                                null_w0 = format_args!("{:#010x}", null_desc[0]),
                                null_w3 = format_args!("{:#010x}", null_desc[3]),
                                "records: direct hardware T# texture/typed-buffer descriptors inside HostHeap"
                            );
                        } else {
                            tracing::info!(
                                "records: direct hardware T# probe declined; using record_slot fallback"
                            );
                        }
                    }
                } else {
                    tracing::info!(
                        "records: direct hardware V# probe declined; using carried-range fallback"
                    );
                }
            }
        } else {
            tracing::warn!("records: no room for integer twins of typed buffer views; shaders that move their 16-bit channels as integers read them converted");
        }
    });
}

/// Slot counts `(view_slots, sampler_slots)` backed by every shader-visible
/// [`HostHeap`] on this device. Matches [`HostHeap::new`] so translated title
/// root signatures can report exact descriptor-heap bounds for statically
/// bounded SMEM descriptor speculation without ever affecting third-party
/// shaders on smaller heaps.
pub(crate) fn preclamped_heap_slots() -> (u32, u32) {
    probe_view_limit();
    let null = victory_shader::emit::view_heap_limit();
    let raw = victory_shader::emit::record_twins();
    let view_slots = if null == 0 {
        0
    } else {
        let vsharp = raw != 0 && victory_shader::emit::records_vsharp();
        let tsharp = vsharp && victory_shader::emit::records_tsharp();
        if tsharp {
            victory_shader::emit::TSHARP_TOTAL_SLOTS
        } else if vsharp {
            victory_shader::emit::VSHARP_TOTAL_SLOTS
        } else if raw == 0 {
            null + 1
        } else {
            2 * raw
        }
    };
    (view_slots, 2048)
}

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out in the world ("no free dynamic descriptor slots", run 11;
/// upstream PR #336 takes 2^18).
pub(crate) const DYNAMIC: u32 = 1 << 18;

/// [`DYNAMIC`] for a heap of `count` title slots whose null slot is `null` (0:
/// none): up to four times as many where the host heap has the room. 2^18 ran
/// out in the title's bigger places (session play-1125-0127: 27,000 to 35,000
/// tables a frame, up to 3,285 of them refused, with 2,639 indirect draws and
/// dispatches).
fn dynamic_slots(count: u32, null: u32) -> u32 {
    let most = 1048576;
    null.saturating_sub(count).min(most).max(DYNAMIC)
}

impl HostHeap {
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
        let host = host()?;
        let kind = if sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
            // SAFETY: plain heap creation.
            unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            }
        };
        // A view heap ends at the null slot shaders clamp view indices to
        // (`probe_view_limit`), whatever the title's own count: the title's
        // slots, then the dynamic ones, then null up to and with that slot.
        // Sampler heaps always back the full 2,048 hardware limit and reserve
        // slot 2,047 as a permanent null point sampler so `umin(index, 2047)`
        // in `victory-shader` never reads past smaller title sampler heaps.
        const SAMPLERS: u32 = 2048;
        if !sampler {
            probe_view_limit();
        }
        let null = if sampler {
            SAMPLERS - 1
        } else {
            victory_shader::emit::view_heap_limit()
        };
        let raw = if sampler {
            0
        } else {
            victory_shader::emit::record_twins()
        };
        let extra = if sampler {
            0
        } else {
            dynamic_slots(count, null).saturating_sub(crate::records::RESERVED)
        };
        let (heap, count, size) = if sampler {
            let fitted = count.min(SAMPLERS - 1);
            match make(SAMPLERS) {
                Ok(heap) => (heap, fitted, SAMPLERS),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else if null == 0 {
            match make(count + extra) {
                Ok(heap) => (heap, count, count + extra),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else {
            let vsharp = raw != 0 && victory_shader::emit::records_vsharp();
            let tsharp = vsharp && victory_shader::emit::records_tsharp();
            let size = if tsharp {
                victory_shader::emit::TSHARP_TOTAL_SLOTS
            } else if vsharp {
                victory_shader::emit::VSHARP_TOTAL_SLOTS
            } else if raw == 0 {
                null + 1
            } else {
                2 * raw
            };
            let fitted = if count + extra <= null {
                count
            } else {
                // shortcut: descriptors past the host's limit are left out; a title that reaches
                // them needs remapping. They read the null slot instead.
                tracing::warn!(
                    count,
                    "host view heap capped at {size}; views past it read a null slot"
                );
                null - extra
            };
            match make(size) {
                Ok(heap) => (heap, fitted, size),
                Err(e) => {
                    tracing::warn!(error = %e, count, size, "no host view heap");
                    return None;
                }
            }
        };
        // SAFETY: a live heap.
        let (cpu, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind),
            )
        };
        tracing::debug!(count, sampler, "host descriptor heap");
        // SAFETY: a live shader-visible heap.
        let gpu = unsafe { heap.GetGPUDescriptorHandleForHeapStart().ptr };
        GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
            gpu,
            u64::from(size) * u64::from(step),
            u64::from(step),
            sampler,
        ));
        let strides = (!sampler)
            .then(|| {
                // The strides, then the views' title addresses
                // (`victory_shader::emit::VIEW_ADDRESSES`).
                let bytes = u64::from(victory_shader::emit::SLOT_STRIDES_BYTES);
                let (buffer, data) = host.upload_buffer(bytes)?;
                // SAFETY: the buffer's whole mapping; a live buffer.
                let gpu = unsafe {
                    std::ptr::write_bytes(data, 0, bytes as usize);
                    buffer.GetGPUVirtualAddress()
                };
                crate::host::name(&buffer, || "element strides by view heap slot".to_owned());
                Some((buffer, gpu, data as usize))
            })
            .flatten();
        let queued = std::sync::Arc::new(Queued::new(if sampler { 0 } else { count }));
        let texture_writes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let h = HostHeap {
            materials: Default::default(),
            buffer_sweep: Mutex::default(),
            heap,
            cpu,
            step,
            count,
            dynamic: extra,
            sampler,
            canon_tsharp: std::sync::atomic::AtomicBool::new(false),
            raw,
            twins: (0..if raw == 0 { 0 } else { count + extra })
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect(),
            #[cfg(feature = "diagnostics")]
            written: (0..if sampler || !crate::book::on() {
                0
            } else {
                size
            })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            made: Made::new(count as usize),
            quick: (0..count)
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
            away: Mutex::default(),
            kept: (0..count + extra).map(|_| Mutex::new(None)).collect(),
            next: Mutex::new((0, vec![false; extra as usize])),
            free: std::sync::atomic::AtomicU32::new(extra),
            too_long: std::sync::atomic::AtomicU32::new(u32::MAX),
            strides,
            buffers: Slots::new(count as usize),
            changed: Slots::new(count as usize),
            textures: Mutex::new(TextureQueue {
                writes_atomic: texture_writes.clone(),
                queued: queued.clone(),
                ..Default::default()
            }),
            texture_writes,
            queued,
            tabled: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            has_tlas_slots: std::sync::atomic::AtomicBool::new(false),
            tlas_slots: Mutex::default(),
            placed: {
                let spans = std::sync::Arc::<Mutex<Spans>>::default();
                if !sampler {
                    PLACED_SPANS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(std::sync::Arc::downgrade(&spans));
                }
                spans
            },
            content: {
                let inbox = std::sync::Arc::<ContentWrites>::default();
                if !sampler {
                    let mut sinks = INBOXES.lock().unwrap_or_else(|e| e.into_inner());
                    sinks.retain(|weak| weak.strong_count() != 0);
                    sinks.push(std::sync::Arc::downgrade(&inbox));
                }
                inbox
            },
            spanned: Slots::new((count + extra) as usize),
        };
        // A slot never written is undefined: shaders reading one (a slot
        // the title wrote in a way we do not know, or a table entry no
        // used-resource entry names) read a wild address. Every slot starts
        // null instead.
        let started = crate::clock::Instant::now();
        if let Err(e) = h.fill_null(kind, size) {
            tracing::warn!(error = %e, "host descriptor heap not made null");
        }
        if !sampler
            && (size == victory_shader::emit::VSHARP_TOTAL_SLOTS
                || size == victory_shader::emit::TSHARP_TOTAL_SLOTS)
        {
            let self_slot =
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS + 2;
            let mut redzone = [0u8; 16];
            let ok = h.cpu >= 64
                && crate::host::read_into((h.cpu - 64) as *const u8, &mut redzone)
                && u32::from_le_bytes([redzone[8], redzone[9], redzone[10], redzone[11]])
                    == size * h.step;
            if ok {
                // SAFETY: `self_slot` is reserved in `HostHeap` and `h.step == 32`;
                // copying vkd3d-proton's 16-byte redzone SSBO `V#` at `+16` binds
                // `RECORDS_SELF` to `HostHeap`'s own backing memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        redzone.as_ptr(),
                        (h.cpu(self_slot).ptr + 16) as *mut u8,
                        16,
                    );
                }
            } else {
                tracing::error!(
                    size,
                    "records: HostHeap redzone descriptor mismatch; self-referencing records handle not bound"
                );
            }
        }
        tracing::debug!(
            ms = started.elapsed().as_millis(),
            "host descriptor heap made null"
        );
        Some(h)
    }

    /// Makes the first `total` slots null: one null slot in a CPU-side heap,
    /// doubled by copies to a block, the block copied over the heap.
    fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        let block_size = total.min(1 << 16);
        if block_size == 0 {
            return Ok(());
        }
        let Some(host) = host() else { return Ok(()) };
        let vsharp = !self.sampler && self.raw != 0 && victory_shader::emit::records_vsharp();
        let tsharp = vsharp && victory_shader::emit::records_tsharp();
        let vsharp_start = if vsharp {
            victory_shader::emit::VSHARP_BASE.min(total)
        } else {
            total
        };
        let tsharp_start = if tsharp {
            victory_shader::emit::TSHARP_BASE.min(total)
        } else {
            total
        };
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: block_size,
                        ..Default::default()
                    })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i * self.step) as usize,
            };
            // (The twins are null buffer views.)
            let ends = if self.raw == 0 {
                [vsharp_start, vsharp_start]
            } else {
                [self.raw.min(vsharp_start), vsharp_start]
            };
            let mut done = 0;
            for (twin, end) in ends.into_iter().enumerate() {
                if done == end {
                    continue;
                }
                if self.sampler {
                    null_sampler(start);
                } else if twin == 1 {
                    null_buffer_view(start);
                } else {
                    null_view(start);
                }
                let mut filled = 1;
                while filled < block_size {
                    let n = filled.min(block_size - filled);
                    host.device
                        .CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                while done < end {
                    let n = block_size.min(end - done);
                    host.device
                        .CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                    done += n;
                }
            }
            if vsharp_start < tsharp_start {
                let bytes = (tsharp_start - vsharp_start) as usize * self.step as usize;
                std::ptr::write_bytes(self.cpu(vsharp_start).ptr as *mut u8, 0, bytes);
            }
            if tsharp_start < total {
                null_view(start);
                let mut filled = 1;
                while filled < block_size {
                    let n = filled.min(block_size - filled);
                    host.device
                        .CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                let mut done = tsharp_start;
                while done < total {
                    let n = block_size.min(total - done);
                    host.device
                        .CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                    done += n;
                }
            }
        }
        Ok(())
    }

    /// Marks this heap as `Canon::host` so canonical descriptor writes mirror
    /// their 32-byte `T#` into `records::on_canon_descriptor_write`.
    pub(crate) fn enable_canon_tsharp(&self) {
        if !self.sampler && victory_shader::emit::records_tsharp() {
            self.canon_tsharp
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// A plain point sampler at slot `index`, for sampler slots without a
    /// view.
    fn null_sampler(&self, index: u32) {
        null_sampler(self.at(index));
        self.put(index);
    }
}

/// A plain point sampler at `at`.
fn null_sampler(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    // SAFETY: a slot of a sampler heap of ours.
    unsafe { host.device.CreateSampler(&desc, at) };
}

impl HostHeap {
    /// `n` consecutive free dynamic slots (view heaps only), taken until
    /// [`HostHeap::release`]: the first's index.
    pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
        if self.sampler || n == 0 || n > self.dynamic {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        let started = crate::clock::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicAsked, 1);
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let (next, taken) = &mut *guard;
        let enough = self.free.load(std::sync::atomic::Ordering::Relaxed) >= n
            && n < self.too_long.load(std::sync::atomic::Ordering::Relaxed);
        let n = n as usize;
        // Search from `next` on, then from the start (extending past cursor by
        // n - 1 so contiguous runs crossing the cursor are not missed).
        let cursor = *next as usize;
        let end = self.dynamic as usize;
        let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
        let starts = (cursor..end).chain(0..second_end);
        let mut run = 0;
        let mut found = None;
        let mut last = usize::MAX;
        for at in starts.take(if enough { usize::MAX } else { 0 }) {
            // A run cannot wrap past the end.
            if at != last.wrapping_add(1) {
                run = 0;
            }
            last = at;
            run = if taken[at] { 0 } else { run + 1 };
            if run == n {
                found = Some(at + 1 - n);
                break;
            }
        }
        let Some(first) = found else {
            if enough {
                self.too_long
                    .fetch_min(n as u32, std::sync::atomic::Ordering::Relaxed);
            }
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(n, "no free dynamic descriptor slots: a table is not made")
            });
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::DynamicRefused, 1);
                add(C::DynamicNs, started.elapsed().as_nanos() as u64);
            }
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::DynamicNs,
            started.elapsed().as_nanos() as u64,
        );
        taken[first..first + n].fill(true);
        self.free
            .fetch_sub(n as u32, std::sync::atomic::Ordering::Relaxed);
        *next = ((first + n) % end) as u32;
        let first = self.count + first as u32;
        for index in first..first + n as u32 {
            self.table_word(index, 0);
        }
        Some(first)
    }

    fn table_word(&self, index: u32, word: u32) {
        if let Some((_, _, data)) = &self.strides
            && index >= self.count
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
        }
    }

    /// The title slots this heap has host slots for; fewer than the title's
    /// when the host caps its size.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// The GPU address of the table of element strides by title slot (view
    /// heaps).
    pub(crate) fn strides_gpu(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.1)
    }

    /// The table's buffer, for a list to hold.
    pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
        self.strides.as_ref().map(|s| &s.0)
    }

    /// Up to `max` title slots whose texture view is due at `frame`, each
    /// with its write number, in the order to serve them
    /// ([`TextureQueue::due`]), and the queue's counts
    /// ([`TextureQueue::census`]).
    pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 5]) {
        self.texture_slots_wanted(frame, max, &[])
    }

    pub(crate) fn wake_texture_stream(&self, frame: u64, room: bool, wanted: &[(u32, u64)]) {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake(frame, room, wanted);
    }

    pub(crate) fn lease_texture(
        &self,
        frame: u64,
        index: u32,
        write: u64,
    ) -> Option<TextureLease<'_>> {
        let mut q = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if !q
            .slots
            .get(&index)
            .is_some_and(|w| w.write == write && w.due <= frame)
            || !q.active.insert(index)
        {
            return None;
        }
        Some(TextureLease(self, index))
    }

    pub(crate) fn material_stamp(&self) -> u64 {
        self.texture_writes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn texture_slots_wanted(
        &self,
        frame: u64,
        max: usize,
        wanted: &[(u32, u64)],
    ) -> (Vec<(u32, u64)>, [u64; 5]) {
        enum Got {
            Kept(Vec<(u32, u64)>),
            Walked(Due, u64),
        }
        let (due, census, mut priority) = {
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            let priority: Vec<_> = wanted
                .iter()
                .filter_map(|&(slot, stamp)| {
                    let w = textures.slots.get(&slot)?;
                    (w.due <= frame && w.write <= stamp && !textures.held.contains_key(&slot))
                        .then_some((slot, w.write))
                })
                .collect();
            // The order the last walk made, while it is young: no walk.
            let now = crate::host::now_ms();
            if let Some(kept) = textures.hand_again(frame, max, now) {
                (Got::Kept(kept), textures.handed.census, priority)
            } else {
                // What changes from here on is put in the order this walk
                // makes, once it is kept.
                if max <= HANDED_ASK {
                    textures.handed.since.clear();
                }
                let (due, census) = textures.due_and_census(frame, max > 0);
                (Got::Walked(due, now), census, priority)
            }
        };
        let mut order = match due {
            Got::Kept(kept) => kept,
            Got::Walked(due, at_ms) => {
                let order = TextureQueue::in_order(due, max, frame);
                if max <= HANDED_ASK {
                    let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
                    let since = std::mem::take(&mut textures.handed.since);
                    textures.handed = Handed {
                        order: order[..order.len().min(HANDED_MOST)].to_vec(),
                        at_ms,
                        frame,
                        max,
                        census,
                        since,
                    };
                }
                order
            }
        };
        if !priority.is_empty() {
            let mut at = (frame % 4) as usize;
            for item in priority.drain(..) {
                if at >= order.len() {
                    break;
                }
                match order.iter().position(|v| *v == item) {
                    Some(pos) if pos <= at => continue,
                    Some(pos) => order[at..=pos].rotate_right(1),
                    None => {
                        order[at..].rotate_right(1);
                        order[at] = item;
                    }
                }
                static PROMOTED: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = PROMOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!(
                        frame,
                        slot = item.0,
                        promoted = n,
                        "material textures prioritized in the upload queue"
                    );
                }
                at += 4;
            }
        }
        (order, census)
    }

    /// A number that changes when a slot is written or made due anew, and
    /// whether memory was noted since a pass last took the notes.
    pub(crate) fn texture_news(&self) -> (u64, bool) {
        let writes = self
            .texture_writes
            .load(std::sync::atomic::Ordering::Acquire);
        let noted = |ranges: &Mutex<Vec<(u64, u64)>>| {
            !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
        };
        (
            writes,
            noted(&REMAPPED)
                || !self
                    .content
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty(),
        )
    }

    /// Every title slot of the queue that is due at `frame`, and whether
    /// it was uploaded before (in part, or whole and waiting for another
    /// look): for the card accounting line
    /// (`crate::resource::card_accounting`).
    pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures
            .by_due
            .range(..=(frame, u32::MAX))
            .filter_map(|&(_, index)| {
                let w = textures.slots.get(&index)?;
                Some((index, w.mapped > 0 || w.checked.2 != 0))
            })
            .collect()
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: due again from frame `again` (uploaded with
    /// that many bytes of its memory there, not all), or not until the
    /// slot is written again.
    pub(crate) fn texture_slot_since(&self, index: u32) -> Option<(u64, bool, u64)> {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since(index)
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: see [`HostHeap::texture_slot_done`].
    pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match again {
            Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
            None => textures.done(index, write),
        }
    }

    /// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn texture_slot_recheck(
        &self,
        index: u32,
        write: u64,
        due: u64,
        at: (u64, u64),
        print: u64,
        looks: u8,
        uploaded: u64,
        watch: Option<u64>,
    ) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.recheck(index, write, due, at, print, looks, uploaded, watch);
    }

    /// See [`TextureQueue::checked`].
    pub(crate) fn texture_slot_checked(
        &self,
        index: u32,
    ) -> Option<(u64, u64, u64, u8, u64, Option<u64>)> {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .checked(index)
    }

    /// Nothing to upload at title slot `index` now (its memory is not
    /// mapped, or no more of it than before): looked at again after 1, 2,
    /// 4, ... frames, at most `most`. Returns true if this was the first look.
    pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) -> bool {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.later(index, write, frame, most)
    }

    /// Defers a slot whose committed memory currently reads all zeros
    /// ([`TextureQueue::defer_blank`]).
    pub(crate) fn texture_slot_defer_blank(
        &self,
        index: u32,
        write: u64,
        frame: u64,
        step: u64,
        max_ms: u64,
    ) -> bool {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.defer_blank(index, write, frame, step, max_ms)
    }

    /// Unmakes `index` to its safe neutral stand-in when `view` is a
    /// title-filled texture with no landed GPU upload yet (for example after a
    /// deferred or refused synchronous bake upload), so recycled pool VRAM is
    /// never sampled.
    pub(crate) fn unmake_if_unready(&self, index: u32, view: &View) {
        if !self.sampler && needs_upload_retry(view) {
            let _made = self.made.lock(index);
            self.unmake(index);
        }
    }

    /// Ensures slot `index` shows a safe stand-in while waiting on deferred
    /// all-zero committed memory: keeps a compatible existing texture view, or
    /// binds the neutral stand-in once if unmade.
    pub(crate) fn texture_slot_wait_neutral(&self, index: u32, handle: u64) {
        let key = record_key(handle);
        if key == 0 {
            return;
        }
        let Some(shown) = self.made.get(index) else {
            return;
        };
        if shown == key {
            return;
        }
        if shown == 0 && self.kept_in(index).is_some() {
            return;
        }
        let _ = self.show_later(index, handle);
    }

    /// See [`TextureQueue::hold`].
    pub(crate) fn texture_slot_held(&self, index: u32, write: u64) {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hold(index, write);
    }

    /// See [`TextureQueue::room`].
    pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .room(frame)
    }

    /// Bytes of title slot `index`'s memory that were mapped when it was
    /// last uploaded in part (0: not uploaded, or whole).
    pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
        self.textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mapped(index)
    }

    /// Unmakes already-made placed texture slots whose base address (offset 0,
    /// the mip tail) lies inside a newly mapped or DirectStorage-written range
    /// whenever the tail bytes no longer match the uploaded copy or a
    /// DirectStorage write to the tail is still queued.
    ///
    /// Called at the start of `records::round` (before `told_at` resolves title
    /// descriptors) and at the start of `picked_textures` so same-VA texture
    /// reuse never renders a previous texture's stale `HostTexture` for 1 frame.
    pub(crate) fn invalidate_reused(&self, frame: u64) {
        self.invalidate_reused_with(frame, |slot| crate::records::canon_ref_count(slot) > 0);
    }

    fn invalidate_reused_with(&self, frame: u64, is_live: impl Fn(u32) -> bool) {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        if self.sampler || !REUSED_PENDING.load(Acquire) {
            return;
        }
        let mut ranges = {
            let mut pending = REUSED_HEADS.lock().unwrap_or_else(|e| e.into_inner());
            REUSED_PENDING.store(false, Release);
            std::mem::take(&mut *pending)
        };
        if ranges.is_empty() {
            return;
        }
        join(&mut ranges);
        let candidates: Vec<(u64, Vec<u32>)> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for &(start, end) in &ranges {
                for (&tex_start, span) in placed.by_start.range(start..end) {
                    out.push((tex_start, span.2.iter().copied().collect()));
                }
            }
            out
        };
        for (tex_start, slots) in candidates {
            let mut invalidated: Vec<crate::resource::Placed> = Vec::new();
            let mut any_kept = false;
            for slot in slots {
                if self.made.get(slot).unwrap_or(0) == 0 {
                    continue;
                }
                let _made = self.made.lock(slot);
                let Some(key) = self.made.get(slot).filter(|&k| k != 0) else {
                    continue;
                };
                if self.tabled_lately(slot, frame) {
                    any_kept = true;
                    continue;
                }
                let Some(View::Placed(false, resource, desc)) =
                    view_at(key as u32, (key >> 32) as u32)
                else {
                    continue;
                };
                let addr = u64::from(desc[10]) | (u64::from(desc[11]) << 32);
                if addr != tex_start || !crate::resource::placed_title_fills(&resource) {
                    any_kept = true;
                    continue;
                }
                let tex = crate::resource::texture_at_made(tex_start, &resource);
                if tex
                    .as_ref()
                    .is_some_and(|t| crate::texture::host_wrote(t.this() as usize))
                {
                    any_kept = true;
                    continue;
                }
                let tail_still_valid = if let Some(t) = &tex
                    && let Some(tail) = crate::resource::texture_tail(t.this())
                {
                    let probe_lo = (tex_start as usize).saturating_add(tail.offset as usize);
                    let probe_hi = probe_lo.saturating_add(tail.len as usize);
                    !crate::watch::queued(probe_lo, probe_hi)
                        && !crate::watch::coming(probe_lo, probe_hi)
                        && crate::texture::matches_tail(tex_start, tail)
                } else {
                    let head_end = (tex_start as usize).saturating_add(4096);
                    !crate::watch::queued(tex_start as usize, head_end)
                        && !crate::watch::coming(tex_start as usize, head_end)
                };
                if tail_still_valid {
                    REUSED_STATS[0].fetch_add(1, Relaxed);
                    any_kept = true;
                    continue;
                }
                self.unmake(slot);
                if is_live(slot) {
                    self.textures
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .changed(slot, frame, frame);
                    REUSED_STATS[2].fetch_add(1, Relaxed);
                } else {
                    self.textures
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(slot);
                    self.placed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .forget(slot);
                    self.spanned.remove(slot);
                    REUSED_STATS[1].fetch_add(1, Relaxed);
                }
                if let Some(t) = tex
                    && !invalidated.iter().any(|existing| existing.this() == t.this())
                {
                    invalidated.push(t);
                }
            }
            if !any_kept {
                for tex in invalidated {
                    crate::resource::invalidate_uploaded(tex.this());
                }
            }
        }
    }

    /// Takes the ranges of title memory the runtime mapped, unmapped or
    /// wrote since the last call ([`remapped`]) and makes the slots whose
    /// placed texture lies there due from the next frame (by when a write
    /// under way has landed): memory that arrived is uploaded, memory that
    /// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
    /// texture streamed into the place of another of the same description
    /// is uploaded although no descriptor says so. Slots tables read are
    /// left to their draws. Returns how many slots it made due.
    /// shortcut: the ranges are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let written = std::mem::take(&mut *self.content.lock().unwrap_or_else(|e| e.into_inner()));
        let mut ready = if written.is_empty() {
            0
        } else {
            self.written_slots(written.into_iter(), frame)
        };
        // Slots of textures moved out of a block being emptied ([`moved`]).
        let moved = std::mem::take(&mut *MOVED.lock().unwrap_or_else(|e| e.into_inner()));
        if !moved.is_empty() {
            let mut slots: Vec<u32> = {
                let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
                moved.iter().flat_map(|&start| placed.slots_at(start)).collect()
            };
            slots.sort_unstable();
            slots.dedup();
            slots.retain(|&slot| !self.tabled_lately(slot, frame));
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for &slot in &slots {
                textures.changed(slot, frame, frame + 1);
            }
            ready += slots.len();
        }
        let mut ranges = std::mem::take(&mut *REMAPPED.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return ready;
        }
        join(&mut ranges);
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges
                .iter()
                .flat_map(|&(start, end)| placed.slots_in(start, end))
                .collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        STALE[3].fetch_add(slots.len() as u64, Relaxed);
        slots.len() + ready
    }

    /// The slots whose placed texture holds bytes of `ranges` (start, end),
    /// content written under them ([`Spans::slots_holding`]): those
    /// uploaded before the write show the bytes from before and are made
    /// due at `frame`; one still waiting for its first upload is left as it
    /// is (that upload takes the bytes that are there by then). Slots
    /// tables read are left to their draws. Returns how many it made due.
    fn written_slots(&self, ranges: impl Iterator<Item = (u64, u64)>, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges
                .flat_map(|(start, end)| placed.slots_holding(start, end))
                .collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let held = slots.len();
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        // Uploaded before: out of the queue, or in it after an upload (in
        // part, or whole and being looked at again), or previously deferred
        // waiting on queued DirectStorage/mapping so it wakes on the same frame.
        slots.retain(|slot| {
            textures
                .slots
                .get(slot)
                .is_none_or(|w| TextureQueue::should_wake_on_write(w, frame))
        });
        CONTENT_SLOTS[0].fetch_add(held as u64, Relaxed);
        CONTENT_SLOTS[1].fetch_add(slots.len() as u64, Relaxed);
        for &slot in &slots {
            textures.changed(slot, frame, frame);
        }
        slots.len()
    }

    /// Whether host slot `index` is made from the very record the title
    /// has at `handle` now. Its host texture then exists (a slot keeps what
    /// it views), so bringing that texture up to date takes no memory of
    /// the card.
    pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
        if index >= self.count {
            return false;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        if tag != VIEW_TAG {
            return false;
        }
        // And the slot holds a host resource: a slot is also noted as made
        // from a view the host could not make (`make` gave nothing, the
        // slot is null and keeps nothing). The host copy of such a
        // texture is held by no slot, may have been let go, and would be
        // made anew here, with the card full.
        if key == 0 || self.made.get(index) != Some(key) {
            return false;
        }
        let _made = self.made.lock(index);
        self.made.get(index) == Some(key) && self.kept_in(index).is_some()
    }

    /// Makes again the host slots of the placed textures whose host copy
    /// changed for one with more levels since the last call
    /// ([`levels_changed_after`]), each from the view it was made from
    /// ([`make`]). Only slots that are made; a slot draws read through a
    /// table is made by its draw. Returns how many it made.
    /// shortcut: the starts are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    pub(crate) fn texture_views_remade(&self) -> usize {
        if self.sampler {
            return 0;
        }
        let finished = crate::host::submissions().1;
        let mut remade = 0;
        {
            let own = std::ptr::from_ref(self) as usize;
            let ready_slots: Vec<(u32, u64)> = {
                let mut pending = REFRESH_AFTER.lock().unwrap_or_else(|e| e.into_inner());
                if pending.is_empty() {
                    Vec::new()
                } else {
                    let mut ready = Vec::new();
                    pending.retain(|&(at, heap, slot, key)| {
                        if heap == own && at <= finished {
                            ready.push((slot, key));
                            false
                        } else {
                            true
                        }
                    });
                    ready
                }
            };
            for (slot, key) in ready_slots {
                if self.refresh_slot_remade(slot, key) {
                    remade += 1;
                }
            }
        }
        {
            let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
            if !after.is_empty() {
                let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
                after.retain(|&(at, start)| {
                    if at <= finished {
                        now.push(start);
                    }
                    at > finished
                });
            }
        }
        let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
        if starts.is_empty() {
            return remade;
        }
        let slots: Vec<(u32, u64)> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts
                .iter()
                .flat_map(|&start| placed.slots_at(start).into_iter().map(move |s| (s, start)))
                .collect()
        };
        let mut redefer: Vec<(u64, u64)> = Vec::new();
        for (slot, start) in slots {
            let _made = self.made.lock(slot);
            let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
                continue;
            };
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                continue;
            };
            if !self.sampler && sampler_in_views(&view, "a slot made again") {
                continue;
            }
            if let Some(after) = begun_before(&view) {
                redefer.push((after, start));
                continue;
            }
            let mut unseen = None;
            if let Some(kept) = make_descriptor(
                &view,
                self.at(slot),
                None,
                true,
                true,
                None,
                Some(&mut unseen),
            ) {
                self.put(slot);
                self.keep(slot, kept);
                remade += 1;
            } else if let Some(after) = unseen {
                redefer.push((after, start));
            }
        }
        if !redefer.is_empty() {
            redefer.sort_unstable();
            redefer.dedup();
            RESHOWN_AFTER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(redefer);
        }
        remade
    }

    /// The memory of the texture title slot `index` views is not mapped
    /// (any more): a host slot made from it becomes null again, so that
    /// the host copy can be let go (`crate::resource::let_go_idle`; a slot
    /// keeps what it views). True if the slot was made.
    ///
    /// Not at the first look: a title that moves a texture in its streaming
    /// memory unmaps it before it maps it again, and what was shown went black
    /// for the pictures in between (session play-1125-0127: faces, books,
    /// posters and sleeves for 0.3 to 2 s). Only when it is still away
    /// `AWAY_MS` after it was first found away.
    pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
        const AWAY_MS: u64 = 3000;
        let wait = AWAY_MS;
        let _made = self.made.lock(index);
        let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
            return false;
        };
        let now = crate::host::now_ms();
        {
            let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
            match away.get(&index) {
                Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => {
                    return false;
                }
                Some(&(was, _)) if was == key => {
                    away.remove(&index);
                }
                _ if wait == 0 => {}
                _ => {
                    away.insert(index, (key, now));
                    return false;
                }
            }
        }
        self.unmake(index);
        STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Rebuilds (`remake == true`) or unmakes (`remake == false`) host slot
    /// `index` if it is currently made from `key`.
    pub(crate) fn refresh_slot(&self, index: u32, key: u64, remake: bool) {
        if self.sampler || key == 0 {
            return;
        }
        if !remake {
            let _made = self.made.lock(index);
            if self.made.get(index) == Some(key) {
                self.unmake(index);
            }
            return;
        }
        let _ = self.refresh_slot_remade(index, key);
    }

    fn refresh_slot_remade(&self, index: u32, key: u64) -> bool {
        let _made = self.made.lock(index);
        if self.made.get(index) != Some(key) {
            return false;
        }
        let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
            self.unmake(index);
            return false;
        };
        if is_texture_view(&view)
            && let Some(after) = begun_before(&view)
        {
            REFRESH_AFTER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((after, std::ptr::from_ref(self) as usize, index, key));
            return false;
        }
        let mut tlas_hold = None;
        let mut unseen = None;
        if let Some(kept) = make_descriptor(
            &view,
            self.at(index),
            self.twin(index),
            true,
            true,
            Some(&mut tlas_hold),
            Some(&mut unseen),
        ) {
            let structure = tlas_view_va(&view);
            self.put(index);
            self.twin_made(index, twinned(&view));
            self.keep(index, kept);
            self.note_tlas_slot(index, structure, tlas_hold);
            true
        } else if let Some(after) = unseen {
            REFRESH_AFTER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((after, std::ptr::from_ref(self) as usize, index, key));
            false
        } else {
            self.unmake(index);
            if needs_upload_retry(&view) {
                let frame = crate::frame::current();
                if !self.tabled_lately(index, frame) {
                    self.textures
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .changed(index, frame, frame + 1);
                }
            }
            false
        }
    }

    /// Rebuilds (`remake == true`) or unmakes (`remake == false`) every made
    /// host slot currently viewing a placed texture starting at `start`.
    pub(crate) fn refresh_placed_at(&self, start: u64, remake: bool) {
        if self.sampler {
            return;
        }
        let slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            placed.slots_at(start)
        };
        let mut defer_after = 0u64;
        for slot in slots {
            let _made = self.made.lock(slot);
            let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
                continue;
            };
            if !remake {
                self.unmake(slot);
                continue;
            }
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                self.unmake(slot);
                continue;
            };
            if is_texture_view(&view)
                && let Some(after) = begun_before(&view)
            {
                defer_after = defer_after.max(after);
                continue;
            }
            let mut unseen = None;
            if let Some(kept) = make_descriptor(
                &view,
                self.at(slot),
                self.twin(slot),
                true,
                true,
                None,
                Some(&mut unseen),
            ) {
                self.put(slot);
                self.twin_made(slot, twinned(&view));
                self.keep(slot, kept);
            } else if let Some(after) = unseen {
                defer_after = defer_after.max(after);
            } else {
                self.unmake(slot);
                if needs_upload_retry(&view) {
                    let frame = crate::frame::current();
                    if !self.tabled_lately(slot, frame) {
                        self.textures
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .changed(slot, frame, frame + 1);
                    }
                }
            }
        }
        if defer_after != 0 {
            levels_changed_at(start, defer_after);
        }
    }

    /// Whether host slot `index` shows the placed texture the title's record
    /// at `handle` views, by an earlier view of it.
    pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
        let key = record_key(handle);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if key == 0 || shown == 0 || shown == key {
            return false;
        }
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
    }

    /// Slot `index` is made from the record at `handle` (what it is now)
    /// when `list`, which holds the upload of what that view shows, has run:
    /// until then it shows what it showed. (Made at once, the frames on the
    /// card read the new view before its levels were filled.)
    pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        self.flip(list, index, handle, None);
    }

    /// The same of a slot that shows nothing of the texture the record at
    /// `handle` views, or something else: until then it shows the neutral
    /// texture.
    pub(crate) fn texture_slot_show_after(
        &self,
        list: &crate::host::HostList,
        index: u32,
        handle: u64,
    ) {
        if self.show_later(index, handle) {
            self.flip(list, index, handle, Some(crate::frame::current()));
        }
    }

    /// What slot `index` shows until the texture the record at `handle` views
    /// is shown. False: it shows it, or there is none.
    fn show_later(&self, index: u32, handle: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let key = record_key(handle);
        let view = view_at(key as u32, (key >> 32) as u32);
        let (true, Some(view)) = (key != 0, view) else {
            return false;
        };
        let stale = {
            let _made = self.made.lock(index);
            let Some(shown) = self.made.get(index) else {
                return false;
            };
            if shown == key {
                return false;
            }
            // (As `mirror`.)
            let stale = self.note_buffer(index, Some(&view), true);
            let old = view_at(shown as u32, (shown >> 32) as u32);
            let kept = old.is_some_and(|old| can_stand_in(&old, &view));
            if shown == 0 || !kept {
                #[cfg(feature = "diagnostics")]
                note_before(index, shown, "neutral");
                self.quick_is(index, 0);
                self.made.set(index, 0);
                let kept = neutral_for(&view, self.at(index));
                self.put(index);
                self.clear_twin(index);
                LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
                self.keep(index, kept);
            }
            stale
        };
        self.unmake_stale(index, stale);
        true
    }

    /// [`HostHeap::texture_slot_flip`] for a texture whose upload `job` runs on
    /// the async copy queue: keeps showing the earlier view until `job` lands,
    /// then flips the slot to `handle`.
    pub(crate) fn texture_slot_flip_ahead(
        &self,
        job: &crate::texture::ahead::Job,
        index: u32,
        handle: u64,
    ) {
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let after = job.begun_before();
        let asked = crate::host::now_ms();
        job.then(move || {
            let flip = Flip {
                after,
                heap,
                index,
                handle,
                key,
                late: None,
                asked,
            };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
    /// makes: shown when that has run.
    pub(crate) fn texture_slot_show_ahead(
        &self,
        job: &crate::texture::ahead::Job,
        index: u32,
        handle: u64,
    ) {
        if !self.show_later(index, handle) {
            return;
        }
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let after = job.begun_before();
        let late = Some(crate::frame::current());
        let asked = crate::host::now_ms();
        job.then(move || {
            let flip = Flip {
                after,
                heap,
                index,
                handle,
                key,
                late,
                asked,
            };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, late: Option<u64>) {
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let asked = crate::host::now_ms();
        list.defer_host(move || {
            let after = crate::host::submissions().0;
            let flip = Flip {
                after,
                heap,
                index,
                handle,
                key,
                late,
                asked,
            };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// Makes the slots whose new view's upload has run
    /// ([`HostHeap::texture_slot_flip`]); returns how many.
    pub(crate) fn texture_slots_flip(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let finished = crate::host::submissions().1;
        let ready: Vec<Flip> = {
            let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.is_empty() {
                return 0;
            }
            let own = std::ptr::from_ref(self) as usize;
            let (ready, wait): (Vec<Flip>, Vec<Flip>) = flips
                .drain(..)
                .partition(|f| f.after <= finished && f.heap == own);
            *flips = wait;
            ready
        };
        {
            let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.is_empty() {
                for f in &ready {
                    pending.remove(&(f.heap, f.index, f.key));
                }
            }
        }
        let mut flipped = 0;
        let mut requeue = Vec::new();
        for f in ready {
            let _made = self.made.lock(f.index);
            let Some(shown) = self.made.get(f.index) else {
                continue;
            };
            if shown == f.key {
                continue;
            }
            // Written again since, or made null: that write is in the queue.
            // (A slot shown late is null until now.)
            let view = view_at(f.key as u32, (f.key >> 32) as u32);
            let there = shown != 0 || f.late.is_some();
            let (true, true, Some(view)) =
                (f.key != 0 && record_key(f.handle) == f.key, there, view)
            else {
                FLIPPED[1].fetch_add(1, Relaxed);
                LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
                continue;
            };
            // Its memory went meanwhile: the texture pass finds that.
            if f.late.is_some()
                && let View::Placed(_, resource, desc) = &view
            {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    LATE[4].fetch_add(1, Relaxed);
                    continue;
                }
            }
            if !self.sampler && sampler_in_views(&view, "a slot flipped") {
                continue;
            }
            if is_texture_view(&view)
                && let Some(new_after) = begun_before(&view)
            {
                if f.late.is_some() {
                    NEW_PENDING
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((f.heap, f.index, f.key));
                }
                FLIPS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Flip { after: new_after, ..f });
                continue;
            }
            let mut unseen = None;
            if let Some(kept) = make_descriptor(
                &view,
                self.at(f.index),
                None,
                true,
                true,
                None,
                Some(&mut unseen),
            ) {
                #[cfg(feature = "diagnostics")]
                note_before(
                    f.index,
                    shown,
                    if f.late.is_some() {
                        "shown after its upload"
                    } else {
                        "flip"
                    },
                );
                self.put(f.index);
                #[cfg(feature = "diagnostics")]
                let was = shown;
                self.quick_is(f.index, 0);
                self.made.set(f.index, f.key);
                self.keep(f.index, kept);
                #[cfg(feature = "diagnostics")]
                if f.late.is_some() && was != 0 {
                    same_bytes(was, f.key);
                }
                crate::texlate::note(
                    if f.late.is_some() {
                        crate::texlate::Kind::New
                    } else {
                        crate::texlate::Kind::Sharper
                    },
                    f.asked,
                );
                if let Some(since) = f.late {
                    let frames = crate::frame::current().saturating_sub(since);
                    let n = LATE[0].fetch_add(1, Relaxed) + 1;
                    let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                    let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                    if n == 1 || n.is_multiple_of(5000) {
                        tracing::info!(
                            "slots shown after their texture's upload, since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                            all as f64 / n as f64,
                            LATE[3].load(Relaxed),
                            LATE[4].load(Relaxed)
                        );
                    }
                } else {
                    flipped += 1;
                }
            } else if let Some(new_after) = unseen {
                if f.late.is_some() {
                    NEW_PENDING
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((f.heap, f.index, f.key));
                }
                FLIPS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Flip {
                        after: new_after,
                        ..f
                    });
            } else if needs_upload_retry(&view) {
                // Host copy was replaced/evicted before this flip ran and its
                // replacement has not finished uploading yet: keep the current
                // safe descriptor and re-queue the slot for the texture pass.
                requeue.push(f.index);
            }
        }
        if !requeue.is_empty() {
            let frame = crate::frame::current();
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for slot in requeue {
                textures.changed(slot, frame, frame + 1);
            }
        }
        FLIPPED[0].fetch_add(flipped as u64, Relaxed);
        flipped
    }

    /// The memory of the texture title slot `index` views is there (again):
    /// see [`HostHeap::texture_slot_gone`].
    pub(crate) fn texture_slot_here(&self, index: u32) {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        if !away.is_empty() {
            away.remove(&index);
        }
    }

    /// Makes host slot `index` read nothing again, as it is before its view
    /// is made: the neutral texture for a 2D colour texture's view or an
    /// array's (as the waiting paths show), a null view of the kind it held
    /// for the others. Under its lock ([`Made`]).
    fn unmake(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        let kept = match view_at(key as u32, (key >> 32) as u32) {
            // (`neutral_for` handles `occlusion_far_for` first and writes a
            // null itself for every non-2D/non-colour kind.)
            Some(view) => neutral_for(&view, self.at(index)),
            None => {
                null_view(self.at(index));
                None
            }
        };
        if kept.is_some() {
            UNMADE_NEUTRAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.put(index);
        self.clear_twin(index);
        self.keep(index, kept);
    }

    /// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
    /// what they were made from then, become null. None of their locks is
    /// held here; one made from another record meanwhile is left as it is.
    fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
        for (slot, key) in stale {
            if slot == index || key == 0 {
                continue;
            }
            let _made = self.made.lock(slot);
            if self.made.get(slot) == Some(key) {
                self.unmake(slot);
            }
        }
    }

    /// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
    /// draw read it through the table and brought what it views up to
    /// date, so the slot leaves the queue of textures picked by index; the
    /// caller makes the host slot in place ([`HostHeap::mirror`]), as the
    /// pass would have, for a shader that picks it by index all the same.
    pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
        self.tabled_in(index, read, crate::frame::current());
    }

    /// [`HostHeap::texture_slot_tabled`] in frame `frame`.
    fn tabled_in(&self, index: u32, read: bool, frame: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(stamp) = self.tabled.get(index as usize) else {
            return;
        };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        let old = stamp.load(Relaxed);
        if !read {
            if old & !TABLED_READ != now {
                stamp.store(now, Relaxed);
            }
            return;
        }
        // Once per slot and frame: tables are read by every draw.
        if old != now | TABLED_READ {
            stamp.store(now | TABLED_READ, Relaxed);
            if self.queued.may(index) {
                let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
                if textures.take_out(index) {
                    TABLED_WRITES[1].fetch_add(1, Relaxed);
                }
            }
        }
    }

    /// Whether title slot `index` was a table's within the last
    /// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
    /// to be queued as any other).
    fn tabled_lately(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
    }

    /// What `tabled` holds for title slot `index`; 0: never a table's.
    fn tabled_stamp(&self, index: u32) -> u32 {
        self.tabled
            .get(index as usize)
            .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The queue's part of a write of title slot `index` in `frame`:
    /// `texture`, whether it now holds a view of a texture the title may
    /// fill; `seen` as for [`HostHeap::note_buffer`].
    fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
        let stamp = self.tabled_stamp(index);
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        // A table's slot lately: the draw that reads it uploads its
        // texture, so its write waits for that draw.
        let lately =
            stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
        // Made now by a draw of this frame that read it through a table:
        // up to date.
        let read_now = seen && stamp == now | TABLED_READ;
        // (A slot is written by one thread at a time.)
        if !(texture && !read_now) && !self.queued.may(index) {
            return;
        }
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if texture && !read_now {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            textures.written(index, frame, due, seen);
        } else {
            textures.remove(index);
        }
    }

    /// Title slot `index` lies in a table a draw reads or had made afresh:
    /// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
    pub(crate) fn slot_tabled(&self, index: u32) {
        self.tabled_in(index, false, crate::frame::current());
    }

    /// The title slots that hold buffer views.
    pub(crate) fn buffer_slots(&self) -> Vec<u32> {
        self.buffers.all(u64::MAX)
    }

    /// Of [`HostHeap::buffer_slots`], those of one of `PARTS` parts: every
    /// slot is in the same part each time.
    pub(crate) fn buffer_slots_of<const PARTS: u32>(&self, part: u32) -> Vec<u32> {
        self.buffers.part::<PARTS>(part)
    }

    /// The title slots whose buffer view was written, or went, since the
    /// last call.
    pub(crate) fn buffer_changes(&self) -> Vec<u32> {
        self.changed.take()
    }

    /// Records what title slot `index` now holds for shaders that pick
    /// buffers from the heap: its element stride in the table, and whether
    /// it is a buffer view at all.
    /// `seen`: the slot was not written now, a draw or a pass made its
    /// host slot from what it held.
    /// Returns the title slots whose placed texture view the write made
    /// stale ([`Spans`]), each with the record its host slot is made from:
    /// out of the queue of textures already, their host slots are the
    /// caller's to make null when it has let go of its own slot's lock
    /// ([`HostHeap::unmake_stale`]).
    fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
        if self.sampler {
            return Vec::new();
        }
        // Measured for the texture side of the same gap (textures a shader
        // picks by a computed index are neither made, if placed, nor
        // uploaded): slots written with a placed texture view, and with a
        // view of a texture object.
        let texture = match view {
            Some(View::Placed(false, resource, _)) if resource[0] != 1 => {
                PLACED_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            Some(View::Shader(r, _))
                if crate::resource::buffer_bytes(*r as crate::object::This).is_none() =>
            {
                OBJECT_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            _ => false,
        };
        self.queue_texture(index, texture, seen, crate::frame::current());
        // The memory a placed texture view describes. Not for a slot
        // tables read (thousands of writes a frame, each read by its
        // draw): no pass looks at it, and the same texture's view in a
        // slot shaders pick by index says what it says.
        let placed_view = match view {
            Some(View::Placed(false, resource, desc))
                if resource[0] != 1 && !self.tabled_lately(index, crate::frame::current()) =>
            {
                // (And the level the view starts at: word 4 of a texture
                // view's description, after format, dimension, mapping
                // and a pad.)
                let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                // Views at address 0 have no memory yet: indexing them in
                // `Spans` poisons `SPANNED[0] = 0` and makes address-0 views
                // mark earlier address-0 slots stale (black).
                // A view that is no texture (`VICTORY_ODD_VIEWS=3`, the
                // default, `crate::resource::odd_view_claims_nothing`; never
                // with 0, 1 or 2) describes no memory either: as a slot
                // written with something that is no placed texture, it is
                // forgotten below if it was in the spans, makes no view of a
                // texture that does lie near its number stale, and is not
                // made due by what is mapped or written there. It stays in
                // the texture queue (above), as before: the pass that looks
                // at it makes the slot the null it shows
                // (`State::heap_textures`: no texture behind the view, the
                // slot is made at once).
                if at == 0 || crate::resource::odd_view_claims_nothing(at, resource) {
                    None
                } else {
                    let held = crate::resource::placed_bytes_from(
                        resource,
                        crate::resource::first_mip(desc),
                    );
                    Some((
                        resource,
                        at,
                        desc[4],
                        held.map_or(u64::MAX, |held| at.saturating_add(held)),
                    ))
                }
            }
            _ => None,
        };
        // (Under the slot's lock, as every write of it: whether it is in
        // `spanned` changes only here.)
        let in_spans = |index: u32| {
            let bit = 1u64 << (index % 64);
            self.spanned
                .0
                .get(index as usize / 64)
                .is_none_or(|w| w.load(std::sync::atomic::Ordering::Acquire) & bit != 0)
        };
        let stale = if placed_view.is_none() && !in_spans(index) {
            Vec::new()
        } else {
            use std::sync::atomic::Ordering::Relaxed;
            let mut placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            let span = placed_view.and_then(|(resource, start, first, held)| {
                Some((
                    start,
                    start.saturating_add(placed.bytes(resource)?),
                    placed_identity(resource),
                    first,
                    held,
                ))
            });
            match span {
                Some((start, end, identity, first, held)) => {
                    SPANNED[0].fetch_min(start, Relaxed);
                    SPANNED[1].fetch_max(end, Relaxed);
                    self.spanned.put(index);
                    let stale = placed.note_with_id(index, start, end, identity, !seen);
                    placed.shows(index, first, held);
                    // (Under the lock of `placed`: a later write of one of
                    // them comes by here before it makes the slot.)
                    stale
                        .into_iter()
                        .map(|slot| (slot, self.made.get(slot).unwrap_or(0)))
                        .collect()
                }
                None => {
                    placed.forget(index);
                    self.spanned.remove(index);
                    Vec::new()
                }
            }
        };
        if !stale.is_empty() {
            STALE[0].fetch_add(stale.len() as u64, std::sync::atomic::Ordering::Relaxed);
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for &(slot, _) in &stale {
                textures.remove(slot);
            }
        }
        let stride = view.and_then(view_stride);
        let kind = view.map_or(0, view_kind);
        if let Some((_, _, data)) = &self.strides
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            // SAFETY: inside the mapping; shaders read it while we write (a
            // dword, either value is one the slot had).
            unsafe {
                (*data as *mut u32)
                    .add(index as usize)
                    .write_volatile(stride.unwrap_or(0) | kind | view.map_or(0, raw_half_word))
            };
            write_view_address(*data, index, view);
        }
        let was = if stride.is_some() {
            self.buffers.put(index);
            true
        } else {
            self.buffers.remove(index)
        };
        if was {
            self.changed.put(index);
        }
        stale
    }

    /// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
    /// returned).
    ///
    /// [`dynamic`]: HostHeap::dynamic
    pub(crate) fn release(&self, first: u32, n: u32) {
        let Some(at) = first.checked_sub(self.count) else {
            return;
        };
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let end = (at + n).min(self.dynamic) as usize;
        if let Some(slots) = guard.1.get_mut(at as usize..end) {
            let given = slots.iter().filter(|taken| **taken).count() as u32;
            self.free
                .fetch_add(given, std::sync::atomic::Ordering::Relaxed);
            self.too_long
                .store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
            slots.fill(false);
        }
    }

    /// Makes slot `index` read nothing: a null view, or a plain sampler.
    pub(crate) fn make_null(&self, index: u32) {
        if self.sampler {
            self.null_sampler(index);
        } else {
            null_view(self.at(index));
            self.put(index);
        }
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// Where the raw twin of slot `index` is made.
    fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        (index < self.twins.len() as u32)
            .then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
    }

    /// The raw twin of slot `index` was made by this thread, or is a null view
    /// if it was not.
    fn twin_made(&self, index: u32, made: bool) {
        if !made {
            return self.clear_twin(index);
        }
        if let Some(shown) = self.twins.get(index as usize) {
            self.put_twin(index);
            shown.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Notes (or forgets) a slot holding a host structure's view, for
    /// [`HostHeap::refresh_tlas`], retiring any replaced `TlasKeep` (`Arc<HostAs>`
    /// + `BlasRefs`) through `crate::host::retire` so BLAS buffers referenced by
    /// the prior TLAS stay alive while in-flight shaders traverse it.
    fn note_tlas_slot(
        &self,
        index: u32,
        console_va: Option<u64>,
        hold: Option<crate::hwrt::TlasKeep>,
    ) {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let old = if let Some(va) = console_va.filter(|_| crate::hwrt::active()) {
            let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            let prev = slots.insert(index, (va, hold.clone())).and_then(|(_, h)| h);
            self.has_tlas_slots.store(true, Release);
            prev.filter(|p| hold.as_ref().is_none_or(|n| !p.ptr_eq(n)))
        } else if self.has_tlas_slots.load(Acquire) {
            let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            let prev = slots.remove(&index).and_then(|(_, h)| h);
            if slots.is_empty() {
                self.has_tlas_slots.store(false, Release);
            }
            prev
        } else {
            None
        };
        if let Some(old) = old {
            crate::host::retire(old);
        }
    }

    /// Makes every slot whose view names the console structure at
    /// `console_va` a view of its host structure at `host_va` (just made, or
    /// made again in a larger buffer), holding `kept` and `hold`.
    pub(crate) fn refresh_tlas(
        &self,
        console_va: u64,
        host_va: u64,
        kept: &ID3D12Resource,
        hold: &crate::hwrt::TlasKeep,
    ) {
        if self.sampler || !self.has_tlas_slots.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let matching: Vec<u32> = {
            let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .iter()
                .filter_map(|(&idx, &(va, _))| (va == console_va).then_some(idx))
                .collect()
        };
        if matching.is_empty() {
            return;
        }
        let Some(host) = host() else { return };
        crate::host::image_fence::before(kept);
        let desc = tlas_srv(host_va);
        for index in matching {
            let _held = self.made.lock(index);
            let still = self
                .tlas_slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&index)
                .is_some_and(|&(va, _)| va == console_va);
            if !still {
                continue;
            }
            // SAFETY: a slot of this heap and a live host structure.
            unsafe {
                host.device
                    .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), self.at(index))
            };
            self.put(index);
            self.keep(index, Some(kept.clone()));
            self.note_tlas_slot(index, Some(console_va), Some(hold.clone()));
        }
    }

    /// The raw twin of slot `index` is a null view again.
    fn clear_twin(&self, index: u32) {
        if let Some(made) = self.twins.get(index as usize)
            && made.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            null_buffer_view(self.at(self.raw + index));
            self.put(self.raw + index);
        }
    }

    /// Slot `index` now views `resource` (a borrowed ref): skips the COM
    /// `AddRef`/`Release` when the slot already keeps the same host resource.
    fn keep_shown(&self, index: u32, resource: &ID3D12Resource) {
        if index < self.count {
            crate::host::image_fence::published(Some(resource));
        }
        let Some(slot) = self.kept.get(index as usize) else {
            return;
        };
        let old = {
            use windows::core::Interface;
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().map(Interface::as_raw) == Some(resource.as_raw()) {
                return;
            }
            #[cfg(feature = "diagnostics")]
            if crate::gpuvm::on() {
                crate::gpuvm::publish(std::ptr::from_ref(self) as usize, index, Some(resource));
            }
            slot.replace(resource.clone())
        };
        if let Some(old) = old {
            crate::host::retire_resource(old);
        }
    }

    /// Slot `index` now views `resource` (or nothing of the host's).
    fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
        // (Whatever it views now, no structure the host may make again; the
        // path that makes a structure's view notes it after this.)
        self.note_tlas_slot(index, None, None);
        if index < self.count {
            crate::host::image_fence::published(resource.as_ref());
        }
        let Some(slot) = self.kept.get(index as usize) else {
            return;
        };
        let old = {
            use windows::core::Interface;
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            // The same again: nothing to retire.
            if slot.as_ref().map(Interface::as_raw) == resource.as_ref().map(Interface::as_raw) {
                return;
            }
            #[cfg(feature = "diagnostics")]
            if crate::gpuvm::on() {
                crate::gpuvm::publish(std::ptr::from_ref(self) as usize, index, resource.as_ref());
            }
            std::mem::replace(&mut *slot, resource)
        };
        // A running submission may still read the old resource through
        // this slot.
        if let Some(old) = old {
            crate::host::retire_resource(old);
        }
    }

    pub(crate) fn rest(&self, index: u32) {
        if index >= self.count || self.sampler {
            return;
        }
        let _made = self.made.lock(index);
        self.quick_is(index, 0);
        self.made.set(index, 0);
        self.make_null(index);
        let _ = self.note_buffer(index, None, false);
    }

    pub(crate) fn rests(&self, index: u32) -> bool {
        self.made.get(index).unwrap_or(0) == 0 && !self.queued.may(index)
    }

    pub(crate) fn quick_key(&self, index: u32) -> u64 {
        self.quick
            .get(index as usize)
            .map_or(0, |key| key.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Atomically reads the canonical 32-byte `T#` descriptor and clones its
    /// backing `ID3D12Resource` (plus any `TlasKeep` holding `Arc<HostAs>` +
    /// `BlasRefs`) under `self.made.lock(index)` so a concurrent `rest` /
    /// `unmake` / `mirror` cannot retire the resource between reading the
    /// descriptor words and retaining it on a command list.
    pub(crate) fn read_tsharp_and_kept(
        &self,
        index: u32,
        null_desc: [u32; 8],
    ) -> ([u32; 8], Option<ID3D12Resource>, Option<crate::hwrt::TlasKeep>) {
        if index == 0 || index >= self.count {
            return (null_desc, None, None);
        }
        let _made = self.made.lock(index);
        let desc = crate::records::read_canon_desc_locked(index, null_desc);
        let kept = self
            .kept
            .get(index as usize)
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
        let tlas = if self
            .has_tlas_slots
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.tlas_slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&index)
                .and_then(|(_, hold)| hold.clone())
        } else {
            None
        };
        (desc, kept, tlas)
    }

    pub(crate) fn stand_in(&self, to: u32, from: u32) -> bool {
        if to >= self.count || from >= self.count || self.sampler {
            return false;
        }
        // Reject already-made destination slots first (99.8% of changed slots)
        // before touching `self.made[from]`, halving random DRAM misses.
        if self.made.get(to).unwrap_or(0) != 0 {
            return false;
        }
        let shown = self.made.get(from).unwrap_or(0);
        if shown == 0 {
            return false;
        }
        let Some(key) = self.cell_key(to) else {
            return false;
        };
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        let (Some(old), Some(new)) = (view(shown), view(key)) else {
            return false;
        };
        if !is_texture_view(&old) || !can_stand_in(&old, &new) {
            return false;
        }
        let _made = self.made.lock(to);
        if self.made.get(to).unwrap_or(0) != 0 {
            return false;
        }
        if begun_before(&old).is_some() {
            return false;
        }
        let mut unseen = None;
        let Some(kept) = make_descriptor(
            &old,
            self.at(to),
            None,
            true,
            true,
            None,
            Some(&mut unseen),
        ) else {
            return false;
        };
        self.put(to);
        self.made.set(to, shown);
        self.keep(to, kept);
        true
    }

    fn cell_key(&self, index: u32) -> Option<u64> {
        let c = crate::records::canon();
        Some(record_key(c.handle(index))).filter(|&key| key != 0)
    }

    /// What slot `index` views.
    pub(crate) fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
        self.kept
            .get(index as usize)?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn camera_depth_at(
        &self,
        index: u32,
        resource: &ID3D12Resource,
        format: DXGI_FORMAT,
    ) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        crate::host::image_fence::before(resource);
        unsafe {
            host()
                .unwrap()
                .device
                .CreateShaderResourceView(resource, Some(&desc), self.at(index));
        }
        self.put(index);
        self.clear_twin(index);
        self.keep_shown(index, resource);
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view of `len` bytes
    /// of `buffer` from byte `offset` (a multiple of 16): a root SRV with a
    /// size, whose reads past it return zeros instead of reaching whatever
    /// the host placed after the buffer.
    pub(crate) fn raw_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let elements = (len / 4).clamp(1, u64::from(u32::MAX)) as u32;
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: offset / 4,
                    NumElements: elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        crate::host::image_fence::before(buffer);
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device
                .CreateShaderResourceView(buffer, Some(&desc), self.at(index))
        };
        self.put(index);
        // (Bound by its handle, not read by index.)
        self.clear_twin(index);
        self.keep_shown(index, buffer);
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view that reads
    /// zeros.
    pub(crate) fn null_raw_at(&self, index: u32) {
        null_buffer_view(self.at(index));
        self.put(index);
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// `len` bytes of `buffer` from byte `offset` (a multiple of 16): a
    /// root UAV with a size, whose accesses past it do nothing instead of
    /// reaching whatever the host placed after the buffer.
    pub(crate) fn raw_uav_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let elements = (len / 4).clamp(1, u64::from(u32::MAX)) as u32;
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: offset / 4,
                    NumElements: elements,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        crate::host::image_fence::before(buffer);
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device.CreateUnorderedAccessView(
                buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.keep_shown(index, buffer);
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// nothing: reads give zeros, writes are dropped.
    pub(crate) fn null_raw_uav_at(&self, index: u32) {
        let Some(host) = host() else { return };
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    NumElements: 1,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: a slot of our heap; a null resource is allowed with a desc.
        unsafe {
            host.device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.keep(index, None);
    }

    /// The shader-visible handle of slot `index`.
    pub(crate) fn gpu_handle(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a live shader-visible heap.
        let start = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart().ptr };
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: start + u64::from(index) * u64::from(self.step),
        }
    }

    /// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
    /// a slot of this thread's in a heap the card does not see
    /// ([`staged`]), or the slot itself.
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
    }

    /// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
    /// `index`.
    fn put(&self, index: u32) {
        self.copy_to(index, 0);
    }

    /// The raw twin this thread made last goes to that of slot `index`.
    fn put_twin(&self, index: u32) {
        if self.twin(index).is_some() {
            self.copy_to(self.raw + index, 1);
        }
    }

    fn copy_to(&self, to: u32, which: u32) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(to as usize) {
            written.store(
                crate::host::coarse_ms() as u32,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let mirror_tsharp = which == 0
            && !self.sampler
            && self.canon_tsharp.load(std::sync::atomic::Ordering::Relaxed)
            && to < crate::records::SLOTS;
        let (Some(from), Some(host)) = (staged(self.sampler, which), host()) else {
            if mirror_tsharp {
                // SAFETY: descriptor was made in place at `self.cpu(to)`.
                let desc = unsafe { ((self.cpu(to).ptr & !31) as *const [u32; 8]).read() };
                crate::records::on_canon_descriptor_write(to, desc);
            }
            return; // made in place
        };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe {
            host.device
                .CopyDescriptorsSimple(1, self.cpu(to), from, kind)
        };
        if mirror_tsharp {
            // SAFETY: `probe_records_tsharp` verified `(from.ptr & !31)` holds the
            // exact 32-byte hardware descriptor copied by `CopyDescriptorsSimple`.
            let desc = unsafe { ((from.ptr & !31) as *const [u32; 8]).read() };
            crate::records::on_canon_descriptor_write(to, desc);
        }
    }

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu + index as usize * self.step as usize,
        }
    }

    /// Direct persistently mapped CPU pointer to 32-byte slot `index` inside
    /// `HostHeap` (used when `records_vsharp()` maps `heap_copy`, `uav_aside`,
    /// and `aside` directly into `HostHeap`).
    pub(crate) fn slot_cpu_ptr(&self, index: u32) -> usize {
        self.cpu + index as usize * self.step as usize
    }

    /// Reads the 16-byte raw buffer `V#` at `slot * 32 + 16` from `HostHeap`.
    pub(crate) fn read_raw_vsharp(&self, index: u32) -> Option<[u32; 4]> {
        let mut b = [0u8; 16];
        crate::host::read_into((self.cpu(index).ptr + 16) as *const u8, &mut b).then(|| {
            [
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
            ]
        })
    }

    /// Whether a draw read title slot `index` through a table within the
    /// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
    /// is such a draw's to make.
    pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
    }

    /// Makes host slot `index` from the record the title has at `handle`
    /// if it changed since, and returns the view recorded there. Buffer
    /// views are made only for draws (`for_draw`), which also copy their
    /// data: a host copy of a buffer is made on first use.
    pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        if index >= self.count {
            // Diagnostic (NVIDIA heap cap): the highest title slot past the
            // host heap seen so far.
            static HIGHEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if HIGHEST.fetch_max(index, std::sync::atomic::Ordering::Relaxed) < index {
                tracing::warn!(
                    index,
                    count = self.count,
                    for_draw,
                    "title slot past the host heap"
                );
            }
            return None;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        // Generations start at 1, so a made slot's key is never 0.
        let key = u64::from(generation) << 32 | u64::from(i);
        // Made from this record, and nothing has changed it: most of the
        // asks, from five recording threads, behind one lock while another
        // held it to make a descriptor (15 % of a recording thread's time in
        // the opening, profile cpu-1).
        if tag == VIEW_TAG
            && self
                .quick
                .get(index as usize)
                .is_some_and(|k| k.load(std::sync::atomic::Ordering::Acquire) == key)
            && let Some(view) = view_at(i, generation)
        {
            return Some(view);
        }
        // Pre-materialize missing texture host copies OUTSIDE `self.made.lock(index)`
        // so slow Vulkan pool/committed resource allocations (up to 40-58 ms) never
        // block unrelated slots sharing this stripe lock. Keeping `_premade` alive on
        // the stack prevents the sweep from evicting it before `make_descriptor`.
        let _premade = if for_draw && tag == VIEW_TAG {
            match view_at(i, generation) {
                Some(View::Shader(r, _) | View::Unordered(r, _, _)) => {
                    let target = r as crate::object::This;
                    let view_r = crate::resource::direct_alias_of(target).unwrap_or(target);
                    crate::resource::host_waits(view_r)
                        .then(|| crate::resource::host_copy(view_r))
                        .flatten()
                }
                _ => None,
            }
        } else {
            None
        };
        let waited = crate::clock::Instant::now();
        let held = self.made.lock(index);
        crate::texture::action_memory::LOCK_WAIT_LONGEST_US[1].fetch_max(
            waited.elapsed().as_micros() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let shown = self.made.get(index).unwrap_or(0);
        let view = (tag == VIEW_TAG).then(|| view_at(i, generation)).flatten();
        let Some(view) = view else {
            // Not a view of ours (never written, or of a resource the
            // title released): nothing to read.
            if shown != 0 {
                self.quick_is(index, 0);
                self.made.set(index, 0);
                self.make_null(index);
                let _ = self.note_buffer(index, None, false);
            } else if for_draw {
                // Left for later and stale since: out of the sets and the stride table.
                let _ = self.note_buffer(index, None, false);
            }
            return None;
        };
        if shown != key {
            // Views of other textures in the memory this one describes
            // are stale: their host slots read nothing from here on, and
            // let go of the host copies they held.
            // (When this slot's lock is let go: a lock at a time.)
            let stale = self.note_buffer(index, Some(&view), for_draw);
            // A view of a texture object that has no host copy yet waits
            // for it, as buffer views wait for a draw: the slot is made
            // when the texture is first used (`super::make_waiting`), or
            // here when a draw reads the slot through a table.
            let waiting = if for_draw {
                None
            } else {
                view.waiting_texture()
            };
            let eager_make = waiting.and_then(|texture| super::wait_for(texture, handle));
            let later = !for_draw && (view.is_buffer() || waiting.is_some());
            // Another view of the placed texture the slot shows already (a
            // title that streams a texture in writes its view again with
            // more mips each time some arrive): the slot goes on showing
            // the old view until a draw or the texture pass makes the new
            // one and uploads what it shows. Made null here, the texture
            // read as nothing for as long as it waited in the queue, every
            // time it got sharper.
            if later && let Some(old) = view_at(shown as u32, (shown >> 32) as u32) {
                let kin = kin(&old, &view);
                if kin == Kin::Same {
                    KEPT_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    drop(held);
                    if let Some(t) = eager_make {
                        let _ = crate::resource::host_copy(t);
                    }
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                // And of another texture that can stand for it: black, then
                // grey for a frame or two is what popped. Only allow a moved
                // texture to stand in when its coarsest mip tail matches the
                // new address's bytes so recycled descriptor slots never flash
                // an unrelated texture (e.g. manhole atlas or crosswalk on a road).
                if is_texture_view(&old) {
                    let kept = can_stand_in(&old, &view);
                    rewritten(kin, kept);
                    if kept {
                        drop(held);
                        if let Some(t) = eager_make {
                            let _ = crate::resource::host_copy(t);
                        }
                        self.unmake_stale(index, stale);
                        return Some(view);
                    }
                }
            }
            let defer_unseen_mirror = |after: u64| {
                // Asked again (each draw that reads the slot, each pass)
                // while it waits: nothing more to do.
                let own = (std::ptr::from_ref(self) as usize, index, key);
                if !NEW_PENDING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(own)
                {
                    return;
                }
                let old = view_at(shown as u32, (shown >> 32) as u32);
                let kept = old.is_some_and(|old| can_stand_in(&old, &view));
                if shown == 0 || !kept {
                    #[cfg(feature = "diagnostics")]
                    note_before(index, shown, "neutral, new texture");
                    self.quick_is(index, 0);
                    self.made.set(index, 0);
                    let kept = neutral_for(&view, self.at(index));
                    self.put(index);
                    self.clear_twin(index);
                    self.keep(index, kept);
                }
                let late = Some(crate::frame::current());
                let flip = Flip {
                    after,
                    heap: std::ptr::from_ref(self) as usize,
                    index,
                    handle,
                    key,
                    late,
                    asked: crate::host::now_ms(),
                };
                FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
                NEW_LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            };
            // A texture made while lists sent before it may still run: those
            // read this slot by index, and must not find it.
            // The slot shows what it showed (or the neutral texture), and the
            // new view when they have all run.
            if !later
                && !self.sampler
                && is_texture_view(&view)
                && let Some(after) = begun_before(&view)
            {
                defer_unseen_mirror(after);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            let skip = later || (!self.sampler && sampler_in_views(&view, "a title slot mirrored"));
            let mut tlas_hold = None;
            let mut unseen = None;
            let kept = if skip {
                None
            } else {
                make_descriptor(
                    &view,
                    self.at(index),
                    self.twin(index),
                    true,
                    false,
                    Some(&mut tlas_hold),
                    (!self.sampler).then_some(&mut unseen),
                )
            };
            // Close the TOCTOU window where `shrink_held`/`move_out`/`want_level`
            // detached `T_old` between `begun_before(&view)` and `make_descriptor`
            // so `host_copy` allocated a brand-new `UNSEEN` pooled texture: defer
            // publication instead of writing it into a live bindless slot.
            if let Some(after) = unseen {
                defer_unseen_mirror(after);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            #[cfg(feature = "diagnostics")]
            if !self.sampler && is_texture_view(&view) {
                note_before(index, shown, if later { "null, waits" } else { "at once" });
            }
            self.quick_is(index, 0);
            self.made.set(index, if skip { 0 } else { key });
            let kept = if kept.is_none() && !self.sampler {
                if let Some(far) = occlusion_far_for(&view, self.at(index)) {
                    Some(Some(far))
                } else {
                    null_for(&view, self.at(index));
                    None
                }
            } else {
                kept
            };
            if kept.is_some() || !self.sampler {
                self.put(index);
            }
            let unmade = !skip
                && kept.is_none()
                && view_elements(&view).is_some()
                && crate::records::unmade(&view);
            if unmade {
                self.made.set(index, 0);
            }
            self.twin_made(index, kept.is_some() && twinned(&view));
            let structure = kept.is_some().then(|| tlas_view_va(&view)).flatten();
            self.keep(index, kept.flatten());
            self.note_tlas_slot(index, structure, tlas_hold);
            self.quick_is(index, if skip || unmade { 0 } else { key });
            drop(held);
            if let Some(t) = eager_make {
                let _ = crate::resource::host_copy(t);
            }
            self.unmake_stale(index, stale);
        } else {
            self.quick_is(index, key);
        }
        Some(view)
    }

    /// Slot `index` is made from record `key` and stays so (0: not). Under
    /// the lock of `made`.
    fn quick_is(&self, index: u32, key: u64) {
        if let Some(quick) = self.quick.get(index as usize) {
            quick.store(key, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether host slot `index` shows `buffer`; `None` if it shows no
    /// resource (diagnostics: a buffer view's slot must show the host copy
    /// that is brought up to date for it).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn shows(&self, index: u32, buffer: &ID3D12Resource) -> Option<bool> {
        let shown = self.kept_in(index)?;
        Some(windows::core::Interface::as_raw(&shown) == windows::core::Interface::as_raw(buffer))
    }

    /// What the queue of textures picked by index knows of title slot
    /// `index` at `frame`, in a few words (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn texture_slot_state(&self, index: u32, frame: u64) -> String {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match textures.slots.get(&index) {
            None => "not queued".into(),
            Some(w) => format!(
                "queued due={} written@{} looks={} part_mapped={} recheck={}",
                if w.due <= frame {
                    "now".to_string()
                } else {
                    format!("@{}", w.due)
                },
                w.written,
                w.looks,
                w.mapped,
                w.checked.2 != 0
            ),
        }
    }

    /// The view host slot `index` was made from, in a few words, with the
    /// title and host addresses of a buffer view (diagnostics). "null" for
    /// a slot never made or left null.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
        let key = self.made.get(index)?;
        if key == 0 {
            return Some("null".into());
        }
        let view = view_at(key as u32, (key >> 32) as u32)?;
        let mut text: String = format!("{view:?}").chars().take(120).collect();
        if let Some((address, len)) = buffer_range(&view) {
            let host = crate::shadow::find(address, len.max(1)).map(|s| s.gpu(address));
            text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
        }
        Some(text)
    }
}

/// Slots of this thread's own in heaps the card does not see, two of views
/// and two of samplers (`which` 0 or 1): descriptors are made there and
/// copied whole into the heaps it does see. Made in place they are seen half
/// written: an RX 7900 XTX saw a texture of no size in 4 % of its reads of
/// slots whose views a thread made over and over (the driver clears the
/// descriptor and fills it step by step), and none in 8,500 million with the
/// same descriptors copied, three times as fast
/// (`indirect::tests::descriptors_written_under_readers`). Title threads and
/// our passes rewrite slots while submissions run whose shaders pick them;
/// three device losses of 2026-11-25 (play-1125-0203, n02, n03) were reads of
/// memory no view names.
fn staged(sampler: bool, which: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    /// Threads at a time that have slots; more make views in place.
    const THREADS: u32 = 4096;
    struct Stage {
        starts: [usize; 2],
        steps: [usize; 2],
        _heaps: [ID3D12DescriptorHeap; 2],
    }
    // SAFETY: descriptor heaps are free-threaded; each thread has slots of
    // its own.
    unsafe impl Send for Stage {}
    // SAFETY: as above.
    unsafe impl Sync for Stage {}
    static STAGE: std::sync::OnceLock<Option<Stage>> = std::sync::OnceLock::new();
    /// Places given back, and how many were ever given out.
    static PLACES: Mutex<(Vec<u32>, u32)> = Mutex::new((Vec::new(), 0));
    struct Place(Option<u32>);
    impl Drop for Place {
        fn drop(&mut self) {
            if let Some(place) = self.0 {
                PLACES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .push(place);
            }
        }
    }
    thread_local! {
        static PLACE: Place = {
            let mut places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
            Place(places.0.pop().or_else(|| {
                (places.1 < THREADS).then(|| {
                    places.1 += 1;
                    places.1 - 1
                })
            }))
        };
    }
    let stage = STAGE
        .get_or_init(|| {
            let host = host()?;
            let make = |kind: D3D12_DESCRIPTOR_HEAP_TYPE| -> Option<ID3D12DescriptorHeap> {
                // SAFETY: plain heap creation.
                unsafe {
                    host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 2 * THREADS,
                        ..Default::default()
                    })
                }
                .inspect_err(|e| tracing::warn!(error = %e, "no heap to make views in: they are made in place"))
                .ok()
            };
            let kinds = [D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER];
            let heaps = [make(kinds[0])?, make(kinds[1])?];
            // SAFETY: live heaps, plain queries.
            let (starts, steps) = unsafe {
                (
                    [0, 1].map(|i: usize| heaps[i].GetCPUDescriptorHandleForHeapStart().ptr),
                    kinds.map(|kind| host.device.GetDescriptorHandleIncrementSize(kind) as usize),
                )
            };
            Some(Stage { starts, steps, _heaps: heaps })
        })
        .as_ref()?;
    // (A thread that is ending has none any more.)
    let place = PLACE.try_with(|p| p.0).ok().flatten()?;
    let kind = usize::from(sampler);
    Some(D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: stage.starts[kind] + (2 * place + which) as usize * stage.steps[kind],
    })
}

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A view description from its words, with the format as the host has it.
fn srv_desc(words: &[u32; 10]) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
            .read_unaligned()
    }
}

pub(crate) fn half_format(format: u32) -> Option<u32> {
    match format {
        10 | 14 => Some(12),
        34 | 38 => Some(36),
        54 | 59 => Some(57),
        _ => None,
    }
}

fn uav_desc(words: &[u32; 10]) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
            .read_unaligned()
    }
}

/// A buffer view of title memory at `address` on its host copy: the first
/// element moves by the copy's offset.
/// Bytes per element of a buffer view.
fn element_size(desc: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> u64 {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    }
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length.
pub(crate) fn buffer_range(view: &View) -> Option<(u64, u64)> {
    let (base, words): (u64, &[u32; 10]) = match view {
        View::Shader(r, Some(desc)) => (
            crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64,
            desc,
        ),
        View::Placed(false, resource, desc) if resource[0] == 1 => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            desc[..10].try_into().ok()?,
        ),
        View::Unordered(r, _, Some(desc)) => {
            let base = crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64;
            return unordered_range(base, desc);
        }
        View::Placed(true, resource, desc) if resource[0] == 1 => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            return unordered_range(base, desc[..10].try_into().ok()?);
        }
        _ => return None,
    };
    let desc = srv_desc(words);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The console structure's address in a ray-tracing structure's view (an
/// SRV of no resource whose description holds it), or none for any other
/// view (hardware ray tracing, `crate::hwrt`).
fn tlas_view_va(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    match view {
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => {
            Some(u64::from(desc[4]) | u64::from(desc[5]) << 32).filter(|&va| va != 0)
        }
        _ => None,
    }
}

/// A view of the host structure at `host_va`.
fn tlas_srv(host_va: u64) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_UNKNOWN,
        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: host_va },
        },
    }
}

/// The address a shader finds in a descriptor of title memory: where a
/// buffer view starts, or the ray-tracing structure of a structure's view
/// (no resource: the view's description holds the address, and the shader
/// walks the structure from there itself).
pub(crate) fn view_address(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    match view {
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => {
            Some(u64::from(desc[4]) | u64::from(desc[5]) << 32)
        }
        _ => buffer_range(view).map(|range| range.0),
    }
}

/// Enters the title address of `view` (0 for none, or a view that is no
/// buffer's or structure's) at title slot `index` of the view addresses
/// after the strides in the mapping at `data`
/// (`victory_shader::emit::VIEW_ADDRESSES`): shaders that pick a view at a
/// computed index and read its address as a pointer read it there.
fn write_view_address(data: usize, index: u32, view: Option<&View>) {
    use victory_shader::emit::{SLOT_STRIDES_COUNT, VIEW_ADDRESSES};
    if index >= SLOT_STRIDES_COUNT {
        return;
    }
    let address = view.and_then(view_address).unwrap_or(0);
    crate::um::cpu_pointer(address, 1, "descriptor shader pointer");
    let at = (data + VIEW_ADDRESSES as usize) as *mut u32;
    // SAFETY: inside the mapping (`SLOT_STRIDES_BYTES`); shaders read it
    // while we write (each dword is one the slot had or has).
    unsafe {
        at.add(2 * index as usize).write_volatile(address as u32);
        at.add(2 * index as usize + 1)
            .write_volatile((address >> 32) as u32);
    }
}

/// The title memory the host slot of buffer view `view` is made on
/// (address, bytes): the whole buffer the view is of, which is what
/// [`make`] finds the host copy by. [`buffer_range`] is the part of it the
/// view reads.
pub(crate) fn buffer_extent(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Shader(r, Some(_)) | View::Unordered(r, _, Some(_)) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        View::Placed(_, resource, desc) if resource[0] == 1 => {
            let width = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            Some((
                u64::from(desc[10]) | u64::from(desc[11]) << 32,
                if width == 0 { placed_width(view) } else { width },
            ))
        }
        _ => None,
    }
}

/// Derives buffer width from `buffer_range(view)` when a placed buffer
/// resource description leaves width as 0 (`VICTORY_PLACED_BY_VIEW`, on by
/// default; `0` off). `CS_Prop_BatchCull`, `CS_Tree_BatchCull`, and
/// `CS_Tree_BatchCull_ImposterOnly` write culled instance records into such a
/// typed UAV; leaving it null drops records while keeping counts, causing
/// props, plants and trees to vanish depending on camera angle.
fn placed_width(view: &View) -> u64 {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SEEN: [std::sync::atomic::AtomicU64; 2] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 2];
    let View::Placed(unordered, resource, desc) = view else {
        return 0;
    };
    let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let width = buffer_range(view)
        .filter(|&(start, bytes)| bytes != 0 && start >= base)
        .map_or(0, |(start, bytes)| start - base + bytes);
    use std::sync::atomic::Ordering::Relaxed;
    let seen = SEEN[usize::from(width != 0)].fetch_add(1, Relaxed) + 1;
    let on = *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PLACED_BY_VIEW").is_none_or(|v| v != "0")
    });
    if seen.is_power_of_two() {
        tracing::info!(
            unordered,
            address = format_args!("{base:#x}"),
            width,
            on,
            without_elements = SEEN[0].load(Relaxed),
            with_elements = SEEN[1].load(Relaxed),
            "placed buffer views with zero resource width (VICTORY_PLACED_BY_VIEW): resource {resource:?}, view {:?}",
            &desc[..10]
        );
    }
    if on { width } else { 0 }
}

/// Rejects a sampler record placed in a non-sampler view heap: calling
/// `CreateSampler` on a CBV/SRV/UAV descriptor heap corrupts the driver's view
/// table entry.
fn sampler_in_views(view: &View, place: &'static str) -> bool {
    if !matches!(view, View::Sampler(_) | View::ConsoleSampler(_)) {
        return false;
    }
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seen = SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if seen <= 16 || seen.is_power_of_two() {
        tracing::warn!(
            seen,
            place,
            "a sampler's record in a heap of views: a null view there instead"
        );
    }
    true
}

/// The host copy buffer view `view` reads, and the title range (address,
/// bytes) it reads there; `None` for other views and empty ranges.
///
/// The copy is the one the view's slot shows: [`make`] finds it by the
/// whole buffer the view is of ([`buffer_extent`]). Looked up by the range
/// the view reads, as it was, the copy is another one wherever the two
/// lookups differ: for memory outside buffer objects, a view of a part of a
/// buffer that crosses a window line (the buffer's window is two cells, the
/// part's one), and for buffer objects, a part that also lies in a smaller
/// buffer object. The slot then showed a copy nothing brought up to date,
/// and what shaders wrote through it was looked for in the other copy.
pub(crate) fn buffer_copy(
    view: &View,
) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let (address, len) = buffer_range(view)?;
    if len == 0 {
        return None;
    }
    if let Some((base, width)) = buffer_extent(view)
        // (The console is lax: a view may begin past its buffer's end.)
        && address >= base
        && address - base < width.max(1)
        && let Some(shadow) = crate::shadow::find(base, width)
    {
        return Some((
            view_home(shadow, address, view_elements(view)?),
            address,
            len,
        ));
    }
    let shadow = crate::shadow::find(address, len)?;
    Some((
        view_home(shadow, address, view_elements(view)?),
        address,
        len,
    ))
}

/// [`buffer_range`] of an unordered access view of memory at `base`.
fn unordered_range(base: u64, words: &[u32; 10]) -> Option<(u64, u64)> {
    let desc = uav_desc(words);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32)?.0
    };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The host resource a slot made by [`make`] views, if any.
type Kept = Option<ID3D12Resource>;

/// A structured buffer view (`first`, `count` elements of `stride` bytes,
/// `offset` bytes into its host copy) as a raw view of the same bytes:
/// its first dword and its dwords. Translated shaders read untyped buffers
/// as raw bytes at `element * stride + offset` (the stride from the
/// used-resource entry, or from the table by heap slot for a buffer picked
/// by index), and a raw read through a structured view gives zeros on
/// NVIDIA (reported upstream with PR #193; structured reads through raw
/// views were right there). So the host's view is raw whenever it can be:
/// the bytes must start on 16 (the host's raw view alignment) and be whole
/// dwords. A view that cannot stays structured.
fn raw_window(offset: u64, first: u64, count: u32, stride: u32) -> Option<(u64, u32)> {
    if stride == 0 {
        return None;
    }
    let start = first.checked_mul(u64::from(stride))?.checked_add(offset)?;
    let bytes = u64::from(count) * u64::from(stride);
    (start % RAW_ALIGN == 0 && bytes % 4 == 0)
        .then(|| {
            u32::try_from(bytes / 4)
                .ok()
                .map(|dwords| (start / 4, dwords))
        })
        .flatten()
}

/// Whether the host accepts a buffer view with these fields of a buffer of
/// `width` bytes. It removes the device for one it does not (view creation
/// returns nothing), and the console is laxer: the title's heap holds
/// views past their memory's end, of no elements, of typeless formats
/// without the raw flag, with strides the host has no structured buffers
/// for. Since every buffer view of the heap is made for shaders that pick
/// them by index, one such view ended the run (2026-11-24, run 10).
fn buffer_view_ok(
    format: DXGI_FORMAT,
    first: u64,
    count: u32,
    stride: u32,
    raw: bool,
    width: u64,
) -> bool {
    use crate::resource::family;
    let f = format.0 as u32;
    let element = if raw {
        // raw: R32 typeless, counted in dwords, starting on 16 bytes
        if format != DXGI_FORMAT_R32_TYPELESS
            || stride != 0
            || !(first * 4).is_multiple_of(RAW_ALIGN)
        {
            return false;
        }
        4
    } else if stride > 0 {
        // structured: no format, a stride the host takes
        if format != DXGI_FORMAT_UNKNOWN || stride > 2048 || !stride.is_multiple_of(4) {
            return false;
        }
        u64::from(stride)
    } else {
        // typed: a format with a size that is not typeless
        let typeless = family(f) == f && family(f + 1) == f;
        match crate::resource::element(f) {
            Some((bytes, 1)) if f != 0 && !typeless && bytes > 0 => bytes,
            _ => return false,
        }
    };
    count > 0
        && first
            .checked_add(u64::from(count))
            .and_then(|end| end.checked_mul(element))
            .is_some_and(|end| end <= width)
}

/// Raw twins made since the last frame line, and those of them that
/// do not begin on 16 bytes, as a raw view must ([`move_raw`]), and those of
/// these that could not be moved there (null).
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Moves the raw view at `at`, a slot of our heaps the card does not see,
/// which shows `bytes` from `start` on (GPU address), `by` bytes on: for a
/// twin whose view begins between two multiples of 16, where the host makes
/// no raw view. An AMD descriptor of a raw buffer is its address (48 bits),
/// its bytes and flags; only one that says just that is changed, and only
/// where what the handle points at is the descriptor. False: not moved.
#[cfg(test)]
pub(crate) fn move_raw(at: D3D12_CPU_DESCRIPTOR_HANDLE, start: u64, bytes: u32, by: u32) -> bool {
    // (Off dwords too, as the typed view it stands for begins there: a view
    // of 16 bit values at an odd one.)
    if by >= bytes {
        return false;
    }
    let mut words = [0u8; 16];
    if !crate::host::read_into(at.ptr as *const u8, &mut words) {
        return false;
    }
    let word = |i: usize| {
        u32::from_le_bytes([
            words[4 * i],
            words[4 * i + 1],
            words[4 * i + 2],
            words[4 * i + 3],
        ])
    };
    let address = u64::from(word(0)) | u64::from(word(1)) << 32;
    if address != start || word(2) != bytes || start >> 48 != 0 {
        return false;
    }
    let moved = start + u64::from(by);
    // SAFETY: this thread's own slot (it has slots of its own: the caller
    // asks only for those), read just now.
    unsafe {
        let words = at.ptr as *mut u32;
        words.write(moved as u32);
        words.add(1).write((moved >> 32) as u32);
        words.add(2).write(bytes - by);
    }
    true
}

/// The bytes a buffer view the host takes ([`buffer_view_ok`]) shows as a raw
/// view (first dword, dwords, and the bytes past that dword it begins: a raw
/// view begins on 16 bytes); of a buffer of `width` bytes.
#[cfg(test)]
fn twin_window(
    format: DXGI_FORMAT,
    first: u64,
    count: u32,
    stride: u32,
    raw: bool,
    width: u64,
) -> Option<(u64, u32, u32)> {
    use std::sync::atomic::Ordering::Relaxed;
    TWINS[0].fetch_add(1, Relaxed);
    let element = if raw {
        4
    } else if stride > 0 {
        u64::from(stride)
    } else {
        crate::resource::element(format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let (start, end) = (
        first * element,
        ((first + u64::from(count)) * element).next_multiple_of(4),
    );
    let end = end.min(width & !3);
    let from = start & !(RAW_ALIGN - 1);
    if end <= start {
        return None;
    }
    let dwords = u32::try_from((end - from) / 4).ok()?;
    if from != start {
        TWINS[1].fetch_add(1, Relaxed);
    }
    Some((from / 4, dwords, (start - from) as u32))
}

fn mirrored_srv(
    address: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    // SAFETY: a buffer view's union member.
    let own = unsafe { desc.Anonymous.Buffer };
    if own.StructureByteStride != 0 || own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        return None;
    }
    let element = crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes);
    if element == 0 || own.NumElements == 0 {
        return None;
    }
    let start = address + own.FirstElement * element;
    if crate::um::cpu_ask(start, u64::from(own.NumElements) * element, "typed SRV") {
        return None;
    }
    let (buffer, offset) = crate::um::mirror_at(start, u64::from(own.NumElements) * element)?;
    if !offset.is_multiple_of(element) {
        return None;
    }
    // SAFETY: a live buffer.
    let width = unsafe { buffer.GetDesc() }.Width;
    if !buffer_view_ok(
        desc.Format,
        offset / element,
        own.NumElements,
        0,
        false,
        width,
    ) {
        return None;
    }
    desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
        FirstElement: offset / element,
        NumElements: own.NumElements,
        StructureByteStride: 0,
        Flags: D3D12_BUFFER_SRV_FLAG_NONE,
    };
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    let host = host()?;
    crate::host::image_fence::before(&buffer);
    // SAFETY: a live buffer and slots of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&buffer, Some(&desc), at);
        if let Some(twin) = twin {
            if let Some(format) = half_format(desc.Format.0 as u32) {
                desc.Format = DXGI_FORMAT(format as i32);
            }
            host.device
                .CreateShaderResourceView(&buffer, Some(&desc), twin);
        }
    }
    Some(Some(buffer))
}

fn mirrored_uav(
    address: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> Option<Kept> {
    // SAFETY: a buffer view's union member.
    let own = unsafe { desc.Anonymous.Buffer };
    if own.StructureByteStride != 0 || own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        return None;
    }
    let element = crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes);
    if element == 0 || own.NumElements == 0 {
        return None;
    }
    let start = address + own.FirstElement * element;
    if crate::um::cpu_ask(start, u64::from(own.NumElements) * element, "typed UAV") {
        return None;
    }
    let (buffer, offset) = crate::um::mirror_at(start, u64::from(own.NumElements) * element)?;
    if !offset.is_multiple_of(element) {
        return None;
    }
    // SAFETY: a live buffer.
    let made = unsafe { buffer.GetDesc() };
    if made.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0
        || !buffer_view_ok(
            desc.Format,
            offset / element,
            own.NumElements,
            0,
            false,
            made.Width,
        )
    {
        return None;
    }
    desc.Anonymous.Buffer = D3D12_BUFFER_UAV {
        FirstElement: offset / element,
        NumElements: own.NumElements,
        StructureByteStride: 0,
        CounterOffsetInBytes: 0,
        Flags: D3D12_BUFFER_UAV_FLAG_NONE,
    };
    let host = host()?;
    crate::host::image_fence::before(&buffer);
    // SAFETY: a live buffer and slots of our heap.
    unsafe {
        host.device
            .CreateUnorderedAccessView(&buffer, None::<&ID3D12Resource>, Some(&desc), at);
        if let Some(twin) = twin {
            if let Some(format) = half_format(desc.Format.0 as u32) {
                desc.Format = DXGI_FORMAT(format as i32);
            }
            host.device.CreateUnorderedAccessView(
                &buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                twin,
            );
        }
    }
    Some(Some(buffer))
}

/// How many of `count` elements of `element` bytes from `first` on lie in
/// `width` bytes: the console lets a view reach past its buffer's end, the
/// host refuses one (and the slot was left null: every read of it zero). A
/// view with no element inside keeps its count (and is refused).
fn elements_inside(first: u64, count: u32, element: u64, width: u64) -> u32 {
    let room = (width / element.max(1)).saturating_sub(first);
    match u32::try_from(room) {
        Ok(0) | Err(_) => count,
        Ok(room) => count.min(room),
    }
}

/// The typed format a typed shader view of a typeless 32-bit-channel format is
/// made in: its float counterpart. The host refuses typeless typed views, while
/// translated shaders declare typed buffers with float channels and a 32-bit
/// load converts nothing regardless of number format.
fn typeless_as_float(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format {
        DXGI_FORMAT_R32G32B32A32_TYPELESS => DXGI_FORMAT_R32G32B32A32_FLOAT,
        DXGI_FORMAT_R32G32B32_TYPELESS => DXGI_FORMAT_R32G32B32_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R32_TYPELESS => DXGI_FORMAT_R32_FLOAT,
        _ => return None,
    })
}

fn buffer_srv(
    address: u64,
    len: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    shared: bool,
) -> Option<Kept> {
    if let Some(kept) = mirrored_srv(address, desc, at, twin) {
        return Some(kept);
    }
    let mut shadow = crate::shadow::find(address, len)?;
    let mut offset = shadow.offset(address);
    let unit = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let kind = (
        own.StructureByteStride,
        own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0,
        desc.Format.0 as u32,
    );
    let home = view_home(shadow.clone(), start, kind);
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        offset = if home.in_place() {
            home.offset(start)
        } else {
            0
        };
        shadow = home;
        own.FirstElement = 0;
    }
    // A structured view as a raw view of the same bytes (see `raw_window`).
    // SAFETY: a buffer view's union member.
    let structured = unsafe { desc.Anonymous.Buffer };
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| {
            raw_window(
                offset,
                structured.FirstElement,
                structured.NumElements,
                structured.StructureByteStride,
            )
        })
        .flatten();
    if let Some((first, count)) = window {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
            FirstElement: first,
            NumElements: count,
            StructureByteStride: 0,
            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
        };
    }
    let typed = window.is_none() && {
        // SAFETY: a buffer view's union member.
        let b = unsafe { desc.Anonymous.Buffer };
        b.StructureByteStride == 0 && b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 == 0
    };
    if typed && let Some(float) = typeless_as_float(desc.Format) {
        desc.Format = float;
    }
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    if window.is_none() {
        if element == 0 || offset % element != 0 {
            once!(
                offset,
                element,
                "buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    let width = shadow.width();
    let unit = if window.is_some() { 4 } else { element };
    buffer.NumElements = elements_inside(buffer.FirstElement, buffer.NumElements, unit, width);
    let (first, count, stride) = (
        buffer.FirstElement,
        buffer.NumElements,
        buffer.StructureByteStride,
    );
    let raw = buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0;
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "buffer view the host would refuse left null"
        );
        return None;
    }
    // The console has no component mapping; one the host does not know is the default's.
    if desc.Shader4ComponentMapping != D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING {
        desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    }
    let host = host()?;
    if !shadow.in_place() {
        crate::records::apart(address, len, desc.Format.0 as u32, false);
    }
    if shared {
        crate::host::image_fence::before(&shadow.buffer);
    }
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&shadow.buffer, Some(&desc), at)
    };
    if let Some(twin) = twin {
        if let Some(format) = half_format(desc.Format.0 as u32) {
            desc.Format = DXGI_FORMAT(format as i32);
        }
        // SAFETY: a live buffer and a slot of our heap.
        unsafe {
            host.device
                .CreateShaderResourceView(&shadow.buffer, Some(&desc), twin)
        };
    }
    Some(Some(shadow.buffer.clone()))
}

/// An unordered access view of title buffer memory at `address` (`len`
/// bytes) on its host copy, as [`buffer_srv`]; false if the copy cannot be
/// written by shaders (upload memory).
/// shortcut: what shaders write stays in the host copy; title memory (and
/// so the CPU, and copies run on the CPU) does not see it.
fn buffer_uav(
    address: u64,
    len: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    shared: bool,
) -> Option<Kept> {
    if let Some(kept) = mirrored_uav(address, desc, at, twin) {
        return Some(kept);
    }
    let mut shadow = crate::shadow::find(address, len)?;
    let unit = {
        // SAFETY: a buffer view's union member.
        let b = unsafe { desc.Anonymous.Buffer };
        if b.StructureByteStride > 0 {
            u64::from(b.StructureByteStride)
        } else if b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
            4
        } else {
            crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
        }
    };
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let kind = (
        own.StructureByteStride,
        own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0,
        desc.Format.0 as u32,
    );
    let home = view_home(shadow.clone(), start, kind);
    let mut address = address;
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        (shadow, address) = (home, start);
        own.FirstElement = 0;
    }
    // SAFETY: a live buffer.
    let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
    if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
        once!("unordered access to a buffer whose host copy shaders cannot write");
        return None;
    }
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let offset = shadow.offset(address);
    // A structured view as a raw view of the same bytes (see `raw_window`).
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| {
            raw_window(
                offset,
                buffer.FirstElement,
                buffer.NumElements,
                buffer.StructureByteStride,
            )
        })
        .flatten();
    if let Some((first, count)) = window {
        buffer.FirstElement = first;
        buffer.NumElements = count;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    } else {
        if element == 0 || offset % element != 0 {
            once!(
                offset,
                element,
                "unordered buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    buffer.CounterOffsetInBytes = 0;
    // SAFETY: a live buffer.
    let width = unsafe { shadow.buffer.GetDesc() }.Width;
    let unit = if window.is_some() { 4 } else { element };
    buffer.NumElements = elements_inside(buffer.FirstElement, buffer.NumElements, unit, width);
    let (first, count, stride) = (
        buffer.FirstElement,
        buffer.NumElements,
        buffer.StructureByteStride,
    );
    let raw = buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0;
    if window.is_some() {
        // (Left out at first: every structured unordered access view was then
        // refused by `buffer_view_ok` and left null, runs 15 and 16.)
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
    }
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "unordered buffer view the host would refuse left null"
        );
        return None;
    }
    let host = host()?;
    if !shadow.in_place() {
        crate::records::apart(address, len, desc.Format.0 as u32, true);
    }
    if shared {
        crate::host::image_fence::before(&shadow.buffer);
    }
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device.CreateUnorderedAccessView(
            &shadow.buffer,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
    if let Some(twin) = twin {
        if let Some(format) = half_format(desc.Format.0 as u32) {
            desc.Format = DXGI_FORMAT(format as i32);
        }
        // SAFETY: a live buffer and a slot of our heap.
        unsafe {
            host.device.CreateUnorderedAccessView(
                &shadow.buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                twin,
            )
        };
    }
    Some(Some(shadow.buffer.clone()))
}

/// Pure mip/slice bounds check for [`in_texture`].
fn in_texture_bounds(mips: u32, depth: u32, words: &[u32; 10], at: usize, unordered: bool) -> bool {
    let within =
        |first: u32, count: u32, of: u32| first < of && (count == u32::MAX || (count > 0 && count <= of - first));
    let dimension = words[1];
    if unordered {
        let mip = words[at];
        match dimension {
            // Texture1D, Texture2D.
            2 | 4 => mip < mips,
            // Their arrays.
            3 | 5 => mip < mips && within(words[at + 1], words[at + 2], depth),
            // Texture3D: slices of the mip.
            8 => mip < mips && within(words[at + 1], words[at + 2], (depth >> mip.min(31)).max(1)),
            _ => true,
        }
    } else {
        match dimension {
            // Texture1D, Texture2D, Texture3D, a cube.
            2 | 4 | 8 | 9 => within(words[at], words[at + 1], mips),
            // Texture1D and Texture2D arrays.
            3 | 5 => within(words[at], words[at + 1], mips) && within(words[at + 2], words[at + 3], depth),
            _ => true,
        }
    }
}

/// Whether the mips and slices a view names are ones `texture` has.
/// The console accepts views past a texture's mip/slice count, whereas the host
/// maps them onto foreign memory and triggers GPU MMU faults on access.
fn in_texture(texture: &ID3D12Resource, words: &[u32; 10], at: usize, unordered: bool) -> bool {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let mips = u32::from(d.MipLevels).max(1);
    let depth = u32::from(d.DepthOrArraySize).max(1);
    let ok = in_texture_bounds(mips, depth, words, at, unordered);
    if !ok {
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
            tracing::warn!(
                unordered,
                view = ?words,
                width = d.Width,
                height = d.Height,
                depth_or_array = d.DepthOrArraySize,
                mips = d.MipLevels,
                format = d.Format.0,
                "texture view of a mip or slice its host texture does not have left null"
            );
        }
    }
    ok
}

/// A view's description as dwords.
fn view_words<T>(desc: &T) -> [u32; 10] {
    let mut words = [0u32; 10];
    let n = std::mem::size_of::<T>().min(40);
    // SAFETY: plain data of at most 40 bytes copied into ten dwords.
    unsafe {
        std::ptr::copy_nonoverlapping(
            std::ptr::from_ref(desc).cast::<u8>(),
            words.as_mut_ptr().cast::<u8>(),
            n,
        )
    };
    words
}

/// Whether the host supports typed unordered access views in `format`.
fn typed_store(format: u32) -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    // Fast lock-free cache for standard DXGI formats (0..160):
    // 0 = unknown, 1 = unsupported, 2 = supported.
    static FAST: [AtomicU8; 160] = [const { AtomicU8::new(0) }; 160];
    if let Some(cell) = FAST.get(format as usize) {
        let cached = cell.load(Ordering::Relaxed);
        if cached != 0 {
            return cached == 2;
        }
    }
    static KNOWN: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, ok)) = known.iter().find(|(f, _)| *f == format) {
        if let Some(cell) = FAST.get(format as usize) {
            cell.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
        }
        return ok;
    }
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: DXGI_FORMAT(format as i32),
        ..Default::default()
    };
    let ok = host().is_some_and(|h| {
        // SAFETY: a plain query into a struct of its size.
        unsafe {
            h.device.CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                (&raw mut support).cast(),
                size_of_val(&support) as u32,
            )
        }
        .is_ok()
            && support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0
    });
    known.push((format, ok));
    if let Some(cell) = FAST.get(format as usize) {
        cell.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
    }
    ok
}

/// Whether an unordered view in `format` can be made (any other view can):
/// a host without typed stores to that format removes the device for one.
fn stores(format: u32, unordered: bool) -> bool {
    if !unordered || typed_store(format) {
        return true;
    }
    once!(
        format,
        "unordered texture view in a format the host cannot store: writes dropped"
    );
    false
}

/// Whether the host can make a shader (or unordered access) view of
/// `texture` in `format` (none: the texture's own). The console allows any
/// view; the host refuses (and removes the device for) views without the
/// resource's permission, of typed depth, and in another format than a
/// typed resource's. A view in a format the texture was made castable to
/// (`casts`) keeps it. A view of a typed texture in another format of its
/// family takes the texture's format.
/// shortcut: such a view (sRGB of UNORM, say) reads without its
/// conversion; cast with castable formats if colors come out wrong.
fn fits(
    texture: &ID3D12Resource,
    mut format: Option<&mut DXGI_FORMAT>,
    unordered: bool,
    castable_r9g9b9e5: bool,
    casts: &[u32],
) -> bool {
    use crate::resource::{DEPTH_FORMATS, family};
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let allowed = if unordered {
        d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
    } else {
        d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
    };
    let own = d.Format.0 as u32;
    if !allowed || DEPTH_FORMATS.iter().any(|&(typed, _)| typed == own) {
        if unordered {
            crate::resource::DEPTH_UNORDERED[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        once!(
            unordered,
            format = own,
            flags = d.Flags.0,
            "view the host does not allow"
        );
        return false;
    }
    // Every family has more than one format, its typeless one first.
    let typeless = family(own) == own && family(own + 1) == own;
    if let Some(format) = format.as_deref_mut()
        && unordered
        && let Some(&(_, linear)) = crate::resource::SRGB
            .iter()
            .find(|&&(s, _)| s == format.0 as u32)
    {
        format.0 = linear as i32;
    }
    let view = format.as_ref().map_or(0, |f| f.0 as u32);
    if view == 0 {
        return !typeless && stores(own, unordered);
    }
    // Relaxed format casting: R32_UINT / R32_TYPELESS UAV texture viewed
    // directly as R9G9B9E5_SHAREDEXP SRV, or any castable format passed to
    // CreateCommittedResource3.
    if !unordered && castable_r9g9b9e5 && view == 67 && (own == 42 || own == 39) {
        return true;
    }
    if view != own && casts.contains(&view) {
        return stores(view, unordered);
    }
    // A view of a target whose format the host refuses, in the title's
    // format: in the stand-in the host copy has.
    if view != own && crate::resource::target_format(view) == own {
        if let Some(format) = format {
            *format = d.Format;
        }
        return stores(own, unordered);
    }
    if family(view) != family(own) {
        once!(view, own, "view format of another family");
        return false;
    }
    if let Some(format) = format
        && !typeless
    {
        *format = d.Format;
        return stores(own, unordered);
    }
    stores(view, unordered)
}

/// The title's unordered access view of a depth texture, as a view of the
/// texture's colour twin `twin` ([`crate::resource::Twin`]): the same mip
/// and slices, in the colour format of the twin's family for a depth or
/// typeless format (R16_UNORM for 16-bit depth, R32_FLOAT for 32-bit; the
/// bits are the same). Without a description: mip 0 of every slice.
/// The twin of a stencil plane (R8) stands for the views of that plane
/// only, which become R8_UINT views of its one plane; `None` for a view of
/// the depth plane, which the twin does not stand for. The depth plane has
/// a twin of its own, viewed as a depth texture's without stencil: a view
/// in the format of the depth plane of a depth-stencil format (21, 46)
/// takes the twin's colour format too.
fn twin_uav(
    twin: &ID3D12Resource,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
) -> Option<D3D12_UNORDERED_ACCESS_VIEW_DESC> {
    // SAFETY: a live resource.
    let d = unsafe { twin.GetDesc() };
    let mut desc = desc.cloned().unwrap_or_else(|| {
        let mut all = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if d.DepthOrArraySize > 1 {
            all.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            all.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: u32::from(d.DepthOrArraySize),
                ..Default::default()
            };
        }
        all
    });
    // A stencil plane's twin (R8 typeless, 60): the title's view is of the
    // stencil plane if it names plane 1 or a stencil view format (22, 47).
    if d.Format.0 == 60 {
        let mut plane = 0;
        match desc.ViewDimension {
            D3D12_UAV_DIMENSION_TEXTURE2D => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2D };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2D = view;
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2DArray };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2DArray = view;
            }
            _ => {}
        }
        if plane != 1 && !matches!(desc.Format.0, 22 | 47) {
            return None;
        }
        desc.Format.0 = 62;
        return Some(desc);
    }
    // None, typeless and depth formats (R16: 0, 53, 55; R32: 0, 39, 40),
    // and those of a depth-stencil format's depth plane (19 to 21, 44 to
    // 46), for the twin of such a plane.
    desc.Format.0 = match (desc.Format.0, d.Format.0) {
        (0 | 53 | 55 | 19..=21 | 44..=46, 53) => 56,
        (0 | 39 | 40 | 19..=21 | 44..=46, 39) => 41,
        (other, _) => other,
    };
    Some(desc)
}

/// The bytes of the host's constant buffer view for a title's of `size`:
/// whole 256s, and at most the 64 KiB a shader can index. The host removes
/// the device for a larger view, and the title's heap holds such sizes in
/// slots it does not use.
fn constant_bytes(size: u32) -> u32 {
    const LARGEST: u32 = 64 << 10;
    size.min(LARGEST).next_multiple_of(256)
}

/// Renderer port 5 ([`crate::port_cbv`]): the constant buffer of `size` bytes
/// at `gpu` of `buffer` as a constant buffer view at `at` where it can be (on
/// 256 bytes; else a null one) and a raw view of its bytes at `twin`, which
/// translated shaders read. `false` (nothing made): not on 16 bytes.
fn constant_twinned(
    buffer: &ID3D12Resource,
    gpu: u64,
    size: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    shared: bool,
) -> bool {
    let Some(host) = host() else { return false };
    if shared {
        crate::host::image_fence::before(buffer);
    }
    // SAFETY: a live buffer.
    let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
    let Some(offset) = gpu
        .checked_sub(base)
        .filter(|&o| o < width && crate::port_cbv::raw_ok(o))
    else {
        return false;
    };
    let room = width - offset;
    let cbv = if gpu.is_multiple_of(256) && room >= 256 {
        D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: constant_bytes(size).min((room & !255) as u32),
        }
    } else {
        D3D12_CONSTANT_BUFFER_VIEW_DESC::default()
    };
    let bytes = u64::from(constant_bytes(size)).min(room) & !3;
    // SAFETY: slots of our heaps; the ranges lie in the live buffer.
    unsafe {
        host.device.CreateConstantBufferView(Some(&cbv), at);
        if let Some(twin) = twin {
            let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: offset / 4,
                        NumElements: (bytes / 4) as u32,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            if bytes == 0 {
                null_buffer_view(twin);
            } else {
                host.device
                    .CreateShaderResourceView(buffer, Some(&raw), twin);
            }
            crate::port_cbv::twinned();
        }
    }
    true
}

fn make_descriptor(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    shared: bool,
    ready_only: bool,
    tlas_hold: Option<&mut Option<crate::hwrt::TlasKeep>>,
    defer_unseen: Option<&mut Option<u64>>,
) -> Option<Kept> {
    let host = host()?;
    let device = &host.device;
    match view {
        &View::Constant(address, size) => {
            let shadow = crate::shadow::find(address, u64::from(size))?;
            let gpu = shadow.gpu(address);
            // Renderer port 5: shaders read constant buffers as raw bytes
            // through the twin; a constant buffer view there would be read
            // raw, with no end on AMD.
            return constant_twinned(&shadow.buffer, gpu, size, at, twin, shared)
                .then(|| Some(shadow.buffer.clone()));
            // SAFETY: slots of our heap; the range lies in the host copy.
        }
        View::Shader(resource, desc) => {
            let resource = *resource as crate::object::This;
            // Hardware ray tracing: the view of a console structure is a
            // view of its host structure (the empty one until it is built,
            // then made again, `HostHeap::refresh_tlas`), which a lifted
            // ray query picks from the heap. Without the switch such a view
            // is made as before.
            if crate::hwrt::requested()
                && let Some(console_va) = tlas_view_va(view)
                && let Some((host_va, kept, hold)) = crate::hwrt::tlas_for_descriptor(console_va)
            {
                if shared {
                    crate::host::image_fence::before(&kept);
                }
                // SAFETY: a slot of our heap and a live host structure.
                unsafe {
                    device.CreateShaderResourceView(
                        None::<&ID3D12Resource>,
                        Some(&tlas_srv(host_va)),
                        at,
                    )
                };
                if let Some(out) = tlas_hold {
                    *out = hold;
                }
                return Some(Some(kept));
            }
            let direct_source = crate::resource::direct_alias_of(resource);
            let view_resource = direct_source.unwrap_or(resource);
            let copy = if ready_only
                && direct_source.is_none()
                && crate::resource::title_fills(view_resource)
                && crate::resource::alias_of(view_resource).is_none()
            {
                crate::resource::made_copy(view_resource)
            } else {
                crate::resource::host_copy(view_resource)
            };
            if let Some(copy) = copy {
                let uploaded = if copy.is_title_filled() {
                    let landed = copy.landed_first_mip();
                    if ready_only
                        && landed.is_none()
                        && !(!copy.gpu_written.any_recorded()
                            && crate::texture::host_wrote(view_resource as usize))
                    {
                        return None;
                    }
                    landed
                } else {
                    None
                };
                let texture = &copy.texture;
                if let Some(unseen_out) = defer_unseen
                    && let Some(after) = crate::pool::begun_before(texture)
                {
                    *unseen_out = Some(after);
                    return None;
                }
                let cast_r9g9b9e5 = direct_source.is_some();
                if shared {
                    crate::host::image_fence::before(texture);
                }
                // The title's views of textures with a stencil plane, as it
                // describes them (format, dimension, component mapping, a
                // pad, then first level, levels, plane): each distinct one
                // once. They say how its shaders read the stencil plane
                // (the lighting takes each pixel's material class and its
                // "inside a room" bit from it).
                #[cfg(feature = "diagnostics")]
                {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() }.Format.0;
                    if matches!(own, 19..=22 | 44..=47) {
                        static SEEN: Mutex<Vec<(i32, Option<[u32; 10]>)>> = Mutex::new(Vec::new());
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.len() < 64 && !seen.contains(&(own, *desc)) {
                            seen.push((own, *desc));
                            tracing::info!(
                                ?resource,
                                texture_format = own,
                                view = ?desc,
                                "shader view of a depth-stencil texture"
                            );
                        }
                    }
                }
                let mut desc = desc.as_ref().map(srv_desc);
                if cast_r9g9b9e5 {
                    match &mut desc {
                        Some(d) => {
                            if d.Format.0 == 0 {
                                d.Format = DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
                            }
                        }
                        None => {
                            // SAFETY: a live resource.
                            let own = unsafe { texture.GetDesc() };
                            let mut whole = D3D12_SHADER_RESOURCE_VIEW_DESC {
                                Format: DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
                                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                                ..Default::default()
                            };
                            if own.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                                whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
                                whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture3D: D3D12_TEX3D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: u32::MAX,
                                        ResourceMinLODClamp: 0.0,
                                    },
                                };
                            } else if own.DepthOrArraySize > 1 {
                                whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                                whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: u32::MAX,
                                        FirstArraySlice: 0,
                                        ArraySize: u32::from(own.DepthOrArraySize),
                                        PlaneSlice: 0,
                                        ResourceMinLODClamp: 0.0,
                                    },
                                };
                            } else {
                                whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
                                whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D12_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: u32::MAX,
                                        PlaneSlice: 0,
                                        ResourceMinLODClamp: 0.0,
                                    },
                                };
                            }
                            desc = Some(whole);
                        }
                    }
                }
                if !fits(
                    texture,
                    desc.as_mut().map(|d| &mut d.Format),
                    false,
                    cast_r9g9b9e5,
                    &copy.casts,
                ) {
                    return None;
                }
                // A host copy that begins at a later level than the title's
                // texture is shown from there.
                if copy.base > 0
                    && let Some(desc) = &mut desc
                {
                    // SAFETY: a live resource.
                    let own_mips = u32::from(unsafe { texture.GetDesc() }.MipLevels);
                    from_base(desc, copy.base, own_mips);
                }
                // Partly mapped placed textures (`VICTORY_PARTLY_CLAMP`) and
                // host copies whose sharpest uploaded mip is coarser than
                // `copy.base`: clamp `MostDetailedMip` up to `floor` so
                // unmapped or unuploaded sharper levels cannot sample stale
                // reused pool VRAM.
                let shown = crate::resource::partly_shown(resource);
                let floor = shown.max(uploaded.unwrap_or(0));
                if floor > copy.base {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() };
                    if desc.is_none() {
                        desc = default_texture_srv(&own);
                    }
                    if let Some(d) = &mut desc {
                        clamp_from(d, floor - copy.base, u32::from(own.MipLevels));
                    }
                }
                if let Some(d) = &desc
                    && !in_texture(texture, &view_words(d), 4, false)
                {
                    return None;
                }
                // SAFETY: a live texture and a slot of our heap.
                unsafe {
                    device.CreateShaderResourceView(
                        texture,
                        desc.as_ref().map(std::ptr::from_ref),
                        at,
                    )
                };
                Some(Some(texture.clone()))
            } else if let (Some((data, len)), Some(desc)) =
                (crate::resource::buffer_bytes(resource), desc)
            {
                buffer_srv(data as u64, len, srv_desc(desc), at, twin, shared)
            } else {
                None
            }
        }
        View::Unordered(resource, _counter, desc) => {
            let resource = *resource as crate::object::This;
            let Some(copy) = crate::resource::host_copy(resource) else {
                return match (crate::resource::buffer_bytes(resource), desc) {
                    (Some((data, len)), Some(desc)) => {
                        buffer_uav(data as u64, len, uav_desc(desc), at, twin, shared)
                    }
                    _ => None,
                };
            };
            // The first such views of depth textures are logged as the
            // title describes them (format, dimension, then mip, slices and
            // plane): they say which planes shaders write, and as what.
            if crate::resource::depth_and_unordered(resource) {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 512 {
                    tracing::info!(
                        ?resource,
                        view = ?desc,
                        "unordered access view of a depth texture"
                    );
                }
            }
            let mut desc = desc.as_ref().map(uav_desc);
            // A depth texture's unordered access is its colour twin's: the
            // host gives a depth texture none.
            let twin = crate::resource::twin_resource(resource)
                .and_then(|twin| Some((twin, twin_uav(twin, desc.as_ref())?)))
                // A view of the depth plane of a texture with a stencil
                // plane: of that plane's own twin.
                .or_else(|| {
                    let twin = crate::resource::twin_plane_resource(resource)?;
                    Some((twin, twin_uav(twin, desc.as_ref())?))
                });
            let (texture, casts): (ID3D12Resource, &[u32]) = match twin {
                Some((twin, view)) => {
                    desc = Some(view);
                    (twin.clone(), &[])
                }
                None => (copy.texture.clone(), &copy.casts),
            };
            if let Some(unseen_out) = defer_unseen
                && let Some(after) = crate::pool::begun_before(&texture)
            {
                *unseen_out = Some(after);
                return None;
            }
            if shared {
                crate::host::image_fence::before(&texture);
            }
            if !fits(&texture, desc.as_mut().map(|d| &mut d.Format), true, false, casts) {
                return None;
            }
            if let Some(d) = &desc
                && !in_texture(&texture, &view_words(d), 2, true)
            {
                return None;
            }
            // SAFETY: a live texture and a slot of our heap.
            unsafe {
                device.CreateUnorderedAccessView(
                    &texture,
                    None::<&ID3D12Resource>,
                    desc.as_ref().map(std::ptr::from_ref),
                    at,
                )
            };
            Some(Some(texture))
        }
        View::Sampler(words) => {
            // SAFETY: 13 words in the host's layout.
            let desc = unsafe {
                std::ptr::from_ref(words)
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned()
            };
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::ConsoleSampler(words) => {
            let desc = crate::sampler::console(words);
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::Placed(unordered, resource, desc) => {
            const BUFFER: u32 = 1;
            if !*unordered
                && resource[0] != BUFFER
                && ready_only
                && crate::resource::placed_title_fills(resource)
            {
                let view = placed_texture_existing(view)?;
                return make_descriptor(&view, at, None, shared, true, None, defer_unseen);
            }
            if let Some(view) = placed_texture(view) {
                return make_descriptor(&view, at, None, shared, ready_only, None, defer_unseen);
            }
            let memory = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            if resource[0] != BUFFER && !*unordered {
                return unmade_shader_texture(view, resource, desc, memory, at);
            }
            if resource[0] != BUFFER {
                // shortcut: unordered access to a texture the title placed
                // itself is not mirrored; give it a resource as shader
                // views of such textures get when a dispatch writes one.
                // Each texture is said once (the first 64), with how many times
                // such a view was asked for so far: what shaders write through
                // them is lost.
                static SAID: Mutex<std::collections::BTreeSet<u64>> =
                    Mutex::new(std::collections::BTreeSet::new());
                static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let times = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                if (said.len() < 64 && said.insert(memory)) || times.is_power_of_two() {
                    tracing::warn!(
                        address = format_args!("{memory:#x}"),
                        times,
                        "placed unordered texture view not mirrored (null: writes through it are lost): resource {resource:?}, view {:?}",
                        &desc[..10]
                    );
                }
                return None;
            }
            // The resource description's width, after the alignment.
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let len = if len == 0 { placed_width(view) } else { len };
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            // An empty title buffer: nothing to view, and no host copy to
            // look for (#70: such views were in flight at device removals).
            if len == 0 {
                return None;
            }
            if *unordered {
                buffer_uav(address, len, uav_desc(words), at, twin, shared)
            } else {
                buffer_srv(address, len, srv_desc(words), at, twin, shared)
            }
        }
    }
}

/// Shader views of placed textures [`placed_texture`] made nothing for,
/// since the start: at address 0 (no memory given yet), and elsewhere.
pub(crate) static UNMADE_SHADER_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A shader view of a texture the title placed whose host resource could
/// not be made. Shader views write nothing, so nothing is lost: the slot
/// reads as the neutral texture (address 0) or as zeros.
///
/// The title writes thousands of these at address 0 (BC1/BC5/BC7 2D
/// textures with full mip chains, 2026-11-26): views written before the
/// streamer gives the texture memory. A slot a draw reads before the view is
/// written again read as black; it now reads as grey, as a texture still
/// uploading does. The log gives all sixteen view words, should the address
/// turn out to be somewhere else in them.
fn unmade_shader_texture(
    view: &View,
    resource: &[u32; 14],
    desc: &[u32; 16],
    memory: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> Option<Kept> {
    use std::sync::atomic::Ordering::Relaxed;
    let unplaced = memory == 0;
    let times = UNMADE_SHADER_TEXTURES[usize::from(!unplaced)].fetch_add(1, Relaxed) + 1;
    if unplaced {
        if times.is_power_of_two() {
            tracing::info!(
                times,
                neutral = true,
                "placed shader texture view at address 0 (no memory yet): resource {resource:?}, view {desc:?}"
            );
        }
        return neutral_for(view, at).map(Some);
    }
    static SAID: Mutex<std::collections::BTreeSet<u64>> =
        Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if (said.len() < 64 && said.insert(memory)) || times.is_power_of_two() {
        tracing::warn!(
            address = format_args!("{memory:#x}"),
            times,
            "placed shader texture view the host could not make (a null: reads zeros, or the neutral texture for a 2D colour view): resource {resource:?}, view {desc:?}"
        );
    }
    None
}

/// The view `desc` of a texture, of a host copy of its levels from `base`
/// on (`crate::resource::held_only`). What it shows of larger ones, if any,
/// is left out.
fn from_base(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, base: u32, own_mips: u32) {
    let clamp_mips = |most: &mut u32, levels: &mut u32, lod: &mut f32| {
        let lost = base.saturating_sub(*most);
        *most = most.saturating_sub(base);
        if own_mips > 0 {
            *most = (*most).min(own_mips - 1);
        }
        if *levels != u32::MAX {
            *levels = levels.saturating_sub(lost).max(1);
            if own_mips > 0 {
                *levels = (*levels).min(own_mips.saturating_sub(*most)).max(1);
            }
        }
        *lod = (*lod - base as f32).max(0.0);
    };
    match desc.ViewDimension {
        D3D12_SRV_DIMENSION_TEXTURE2D => {
            // SAFETY: the member its dimension says.
            let t = unsafe { &mut desc.Anonymous.Texture2D };
            clamp_mips(
                &mut t.MostDetailedMip,
                &mut t.MipLevels,
                &mut t.ResourceMinLODClamp,
            );
        }
        D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
            // SAFETY: the member its dimension says.
            let t = unsafe { &mut desc.Anonymous.Texture2DArray };
            clamp_mips(
                &mut t.MostDetailedMip,
                &mut t.MipLevels,
                &mut t.ResourceMinLODClamp,
            );
        }
        _ => {}
    }
}

/// Builds an explicit whole-texture SRV description matching `own` so
/// [`clamp_from`] can clamp `MostDetailedMip` even when the title passed a null
/// SRV desc.
fn default_texture_srv(own: &D3D12_RESOURCE_DESC) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    let mut whole = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: own.Format,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        ..Default::default()
    };
    match own.Dimension {
        D3D12_RESOURCE_DIMENSION_TEXTURE3D => {
            whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
            whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                    ResourceMinLODClamp: 0.0,
                },
            };
        }
        D3D12_RESOURCE_DIMENSION_TEXTURE2D if own.DepthOrArraySize > 1 => {
            whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
            whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                    FirstArraySlice: 0,
                    ArraySize: u32::from(own.DepthOrArraySize),
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            };
        }
        D3D12_RESOURCE_DIMENSION_TEXTURE2D => {
            whole.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
            whole.Anonymous = D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: u32::MAX,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            };
        }
        _ => return None,
    }
    Some(whole)
}

/// Clamps `desc`'s `MostDetailedMip` up to at least `clamp` (without shifting
/// views that already start at or past `clamp`), keeping `MipLevels` within
/// `own_mips`.
fn clamp_from(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, clamp: u32, own_mips: u32) {
    if clamp == 0 || own_mips == 0 {
        return;
    }
    let target = clamp.min(own_mips - 1);
    let raise = |most: &mut u32, levels: &mut u32, lod: &mut f32| {
        if *most < target {
            let skipped = target - *most;
            *most = target;
            if *levels != u32::MAX {
                *levels = levels.saturating_sub(skipped).max(1);
            }
            *lod = (*lod - skipped as f32).max(0.0);
        }
        if *levels != u32::MAX {
            *levels = (*levels).min(own_mips.saturating_sub(*most)).max(1);
        }
    };
    match desc.ViewDimension {
        D3D12_SRV_DIMENSION_TEXTURE2D => {
            // SAFETY: matches `ViewDimension`.
            let t = unsafe { &mut desc.Anonymous.Texture2D };
            raise(&mut t.MostDetailedMip, &mut t.MipLevels, &mut t.ResourceMinLODClamp);
        }
        D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
            // SAFETY: matches `ViewDimension`.
            let t = unsafe { &mut desc.Anonymous.Texture2DArray };
            raise(&mut t.MostDetailedMip, &mut t.MipLevels, &mut t.ResourceMinLODClamp);
        }
        D3D12_SRV_DIMENSION_TEXTURECUBE => {
            // SAFETY: matches `ViewDimension`.
            let t = unsafe { &mut desc.Anonymous.TextureCube };
            raise(&mut t.MostDetailedMip, &mut t.MipLevels, &mut t.ResourceMinLODClamp);
        }
        D3D12_SRV_DIMENSION_TEXTURECUBEARRAY => {
            // SAFETY: matches `ViewDimension`.
            let t = unsafe { &mut desc.Anonymous.TextureCubeArray };
            raise(&mut t.MostDetailedMip, &mut t.MipLevels, &mut t.ResourceMinLODClamp);
        }
        D3D12_SRV_DIMENSION_TEXTURE3D => {
            // SAFETY: matches `ViewDimension`.
            let t = unsafe { &mut desc.Anonymous.Texture3D };
            raise(&mut t.MostDetailedMip, &mut t.MipLevels, &mut t.ResourceMinLODClamp);
        }
        _ => {}
    }
}

/// Writes of a slot with another view of the placed texture it showed,
/// since the start: the slot kept showing the old view.
pub(crate) static KEPT_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Slots unmade because their memory was found to be another texture's or
/// gone ([`HostHeap::unmake`]), since the start, that show the neutral
/// texture until their new view is made (the others: a null of their kind).
pub(crate) static UNMADE_NEUTRAL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// 2D texture and array views whose host view could not be made
/// ([`null_for`]), since the start, shown as the neutral texture instead of
/// a null (zeros).
pub(crate) static NULL_NEUTRAL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// What the texture view a slot is written with has to do with the one it
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kin {
    /// A view of the same placed texture ([`same_placed_texture`]).
    Same,
    /// A texture of the same description placed elsewhere (moved, or one of
    /// its kind).
    Moved,
    /// One of the same format and shape in another size: the same texture
    /// with more or fewer levels, as a title streams it.
    Sized,
    /// A view of the same dimension, of another texture.
    Other,
    /// A view no shader that reads the one can read.
    None,
}

#[cfg(test)]
impl Kin {
    /// Whether the slot goes on showing what it shows: `keep` 1 where the
    /// new view is of the same texture, 2 of another that can stand for it.
    fn kept(self, keep: u8) -> bool {
        match self {
            Kin::Same => true,
            Kin::Moved | Kin::Sized => keep >= 1,
            Kin::Other => keep >= 2,
            Kin::None => false,
        }
    }
}

/// [`Kin`] of the view `old`, which a slot shows, and `new`.
fn kin(old: &View, new: &View) -> Kin {
    if same_placed_texture(old, new) {
        return Kin::Same;
    }
    if let (View::Placed(false, a, from), View::Placed(false, b, to)) = (old, new) {
        if a[0] == 1 || b[0] == 1 || from[1] != to[1] {
            return Kin::None;
        }
        // (Width, 64 bits, height, depth and levels, format: words 4 to 8.)
        if a[0] == b[0] && a[2..13] == b[2..13] && from[0] == to[0] && from[2] == to[2] {
            return Kin::Moved;
        }
        let (wide, high) = ([a[4], b[4]].map(u64::from), [a[6], b[6]].map(u64::from));
        return if from[0] == to[0]
            && from[2] == to[2]
            && a[0] == b[0]
            && wide[0] * high[1] == wide[1] * high[0]
        {
            Kin::Sized
        } else {
            Kin::Other
        };
    }
    let dimension = |view: &View| match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        View::Shader(r, Some(desc))
            if crate::resource::buffer_bytes(*r as crate::object::This).is_none() =>
        {
            desc[1]
        }
        _ => 0,
    };
    match (dimension(old), dimension(new)) {
        (0, _) | (_, 0) => Kin::None,
        (a, b) if a == b => Kin::Other,
        _ => Kin::None,
    }
}

/// Whether `old` (already uploaded) may stand in for `new` while `new` uploads:
/// - `Kin::Same` (same placed texture address and description, e.g. sharper mip
///   range at the same address): always safe.
/// - `Kin::Moved` (same description at another address): only when `old`'s
///   uploaded coarsest mip tail matches `new`'s current bytes in title memory,
///   proving the title relocated/streamed the same texture rather than recycling
///   a descriptor slot for an unrelated texture.
/// - `Kin::Sized` / `Kin::Other` / `Kin::None`: never.
fn can_stand_in(old: &View, new: &View) -> bool {
    match kin(old, new) {
        Kin::Same => true,
        Kin::Moved => moved_same_tail(old, new),
        Kin::Sized | Kin::Other | Kin::None => false,
    }
}

/// Checks whether a `Kin::Moved` pair (`old`, `new`) shares identical non-zero
/// coarsest-mip / tail bytes between `old`'s last uploaded host copy and `new`'s
/// current title memory.
fn moved_same_tail(old: &View, new: &View) -> bool {
    let (View::Placed(false, old_res, old_desc), View::Placed(false, _, new_desc)) = (old, new)
    else {
        return false;
    };
    let old_addr = u64::from(old_desc[10]) | (u64::from(old_desc[11]) << 32);
    let new_addr = u64::from(new_desc[10]) | (u64::from(new_desc[11]) << 32);
    if old_addr == 0 || new_addr == 0 {
        return false;
    }
    let Some(old_tex) = crate::resource::texture_at_made(old_addr, old_res) else {
        return false;
    };
    let Some(tail) = crate::resource::texture_tail(old_tex.this()) else {
        return false;
    };
    let new_first = crate::resource::first_mip(new_desc);
    if new_first > tail.mip {
        return false;
    }
    let probe_lo = (new_addr as usize).saturating_add(tail.offset as usize);
    let probe_hi = probe_lo.saturating_add(tail.len as usize);
    if crate::watch::queued(probe_lo, probe_hi) || crate::watch::coming(probe_lo, probe_hi) {
        return false;
    }
    crate::texture::matches_tail(new_addr, tail)
}

/// Slots that showed a texture and were written with a view of another,
/// since the start, by [`Kin`] (moved, sized, other, none), and those of
/// them that kept what they showed.
static REWRITTEN: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

fn rewritten(kin: Kin, kept: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let class = match kin {
        Kin::Moved | Kin::Same => 0,
        Kin::Sized => 1,
        Kin::Other => 2,
        Kin::None => 3,
    };
    REWRITTEN[class].fetch_add(1, Relaxed);
    REWRITTEN[4].fetch_add(u64::from(kept), Relaxed);
    let n: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(5000) {
        tracing::info!(
            "slots that showed a texture and were written with another, since the start: {} of the same kind elsewhere, {} of another size, {} others, {} of another dimension; {} of them kept what they showed meanwhile",
            REWRITTEN[0].load(Relaxed),
            REWRITTEN[1].load(Relaxed),
            REWRITTEN[2].load(Relaxed),
            REWRITTEN[3].load(Relaxed),
            REWRITTEN[4].load(Relaxed)
        );
    }
}

/// Diagnostics: whether a texture that a slot showed until its new one came
/// holds the new one's bytes (the title moved it), by the bytes their host
/// copies were filled from: equal, different, not known.
#[cfg(feature = "diagnostics")]
fn same_bytes(old: u64, new: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [std::sync::atomic::AtomicU64; 6] =
        [const { std::sync::atomic::AtomicU64::new(0) }; 6];
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    let (Some(old), Some(new)) = (view(old), view(new)) else {
        return;
    };
    let held = |view: &View| {
        let View::Placed(false, resource, desc) = view else {
            return None;
        };
        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        crate::resource::texture_held(crate::resource::texture_at_made(address, resource)?.this())
    };
    let class = match kin(&old, &new) {
        Kin::Moved => 0,
        Kin::Same | Kin::None => return,
        _ => 3,
    };
    let which = match (held(&old), held(&new)) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(a), Some(b)) if a.0 == b.0 => 1,
        _ => 2,
    };
    SEEN[class + which].fetch_add(1, Relaxed);
    let n: u64 = SEEN.iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(1000) {
        let seen: Vec<u64> = SEEN.iter().map(|n| n.load(Relaxed)).collect();
        tracing::info!(
            "slots that went on showing another texture until the new one came, since the start: of one of the same kind elsewhere {} had the new one's bytes, {} others, {} not known; of others {}, {}, {}",
            seen[0],
            seen[1],
            seen[2],
            seen[3],
            seen[4],
            seen[5]
        );
    }
}

/// For `crate::popwatch`, since the start: slots made null as they were
/// written with another texture, such that kept the old one, slots given the
/// neutral texture, slots made null as their memory was another's.
#[cfg(feature = "diagnostics")]
pub(crate) fn pop_causes() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    let all: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    let kept = REWRITTEN[4].load(Relaxed);
    [
        all.saturating_sub(kept),
        kept,
        LATE[3].load(Relaxed),
        STALE[0].load(Relaxed),
    ]
}

// SAFETY: the bytes are reached through `changes` alone, whose callers take
// parts apart from one another; the guard stays with the thread that has it.

#[cfg(test)]
mod changed_records_tests {}

/// Whether both are shader views of one texture the title placed in
/// memory: the same address and the same resource description, whatever
/// part of it each shows.
fn same_placed_texture(a: &View, b: &View) -> bool {
    match (a, b) {
        (View::Placed(false, resource, desc), View::Placed(false, other, other_desc)) => {
            // (Words 1 and 13 are the filler of the description's layout, not
            // part of what a texture is: `crate::resource::texture_at`.)
            let same = |from: usize, to: usize| resource[from..to] == other[from..to];
            resource[0] != 1
                && resource[0] == other[0]
                && same(2, 13)
                && desc[10..12] == other_desc[10..12]
        }
        _ => false,
    }
}

/// A shader view of a texture the title placed in memory itself, as a view
/// of the resource made for that memory (on first use).
pub(crate) struct PlacedView {
    view: View,
    _lease: crate::resource::Placed,
}

impl std::ops::Deref for PlacedView {
    type Target = View;
    fn deref(&self) -> &Self::Target {
        &self.view
    }
}

/// The host copy of the title texture `view` shows, if both have been
/// made: nothing is made here (a look at an uploaded texture is no use of
/// it).
pub(crate) fn shown_copy(view: &View) -> Option<std::sync::Arc<crate::resource::HostTexture>> {
    const BUFFER: u32 = 1;
    match view {
        View::Placed(false, resource, desc) if resource[0] != BUFFER => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let texture = crate::resource::texture_at_made(address, resource)?;
            crate::resource::made_copy(texture.this())
        }
        View::Shader(resource, _) => crate::resource::made_copy(*resource as crate::object::This),
        _ => None,
    }
}

/// Like [`placed_texture`], without creating a new placed resource or calling
/// `want_level` (used on `ready_only` paths that must never allocate or tear
/// down a host copy while binding a descriptor).
fn placed_texture_existing(view: &View) -> Option<PlacedView> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let texture = crate::resource::texture_at_made(address, resource)?;
    Some(PlacedView {
        view: View::Shader(texture.this() as usize, desc[..10].try_into().ok()),
        _lease: texture,
    })
}

/// Whether `view` names a title-filled texture whose current host copy does not
/// yet have any confirmed landed upload (so a rejected `Flip` must re-queue its
/// slot for the texture pass instead of dropping it).
fn needs_upload_retry(view: &View) -> bool {
    const BUFFER: u32 = 1;
    let resource = match view {
        View::Placed(false, resource, desc) if resource[0] != BUFFER => {
            if !crate::resource::placed_title_fills(resource) {
                return false;
            }
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let Some(placed) = crate::resource::texture_at_made(address, resource) else {
                return true;
            };
            placed.this()
        }
        View::Shader(resource, _) => *resource as crate::object::This,
        _ => return false,
    };
    if crate::resource::direct_alias_of(resource).is_some()
        || !crate::resource::title_fills(resource)
        || crate::resource::alias_of(resource).is_some()
    {
        return false;
    }
    match crate::resource::made_copy(resource) {
        None => true,
        Some(copy) => {
            copy.is_title_filled()
                && copy.landed_first_mip().is_none()
                && !(!copy.gpu_written.any_recorded()
                    && crate::texture::host_wrote(resource as usize))
        }
    }
}

/// Diagnostics: the words of placed texture views whose address is two small
/// numbers (the high word 0x20 at most, the low word under 0x1000:
/// 0xe00000000, 0xe00000003, 0x1000000009), once for each address and
/// description, 160 at most (48 were all used early in one run). They
/// should say whether the title marks such views somewhere else, also those
/// with a low byte of zero, which `VICTORY_ODD_VIEWS=1` leaves be.
#[cfg(feature = "diagnostics")]
fn small_address_view(address: u64, resource: &[u32; 14], desc: &[u32; 16]) {
    if address == 0 || address >> 32 > 0x20 || address & 0xffff_ffff >= 0x1000 {
        return;
    }
    static SAID: Mutex<std::collections::BTreeSet<(u64, [u32; 14])>> =
        Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() >= 160 || !said.insert((address, *resource)) {
        return;
    }
    drop(said);
    tracing::info!(
        address = format_args!("{address:#x}"),
        odd = crate::resource::odd_view(address, resource),
        "a placed texture view at an address of two small numbers: resource {resource:?}, view {desc:?}"
    );
}

pub(crate) fn placed_texture(view: &View) -> Option<PlacedView> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    #[cfg(feature = "diagnostics")]
    small_address_view(address, resource, desc);
    let texture = crate::resource::texture_at(address, resource)?;
    crate::resource::want_level(texture.this(), crate::resource::first_mip(desc));
    Some(PlacedView {
        view: View::Shader(texture.this() as usize, desc[..10].try_into().ok()),
        _lease: texture,
    })
}

/// A fallback view of the kind `view` is, for a slot whose host view cannot
/// be made yet: the occlusion far plane for the CPU occlusion image, the
/// neutral grey texture for an eligible title-filled 2D / 2DArray colour view
/// (preventing YCoCg/BC5 lime-green flashes), or a raw all-zero null view for
/// everything else (including explicit null `Shader(0, _)`, render targets,
/// depth buffers, UAVs, integer formats, buffers, 3D, and cubes).
fn null_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    if occlusion_far_for(view, at).is_some() {
        return;
    }
    if let Some((format, dimension, array_size, depth)) = standin_target(view)
        && neutral_at(format, dimension, array_size, depth, at).is_some()
    {
        NULL_NEUTRAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    write_raw_null(view, at);
}

/// Writes a raw null descriptor of `view`'s kind at `at` (writes dropped,
/// reads return zeros; never binds a grey stand-in).
fn write_raw_null(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    // Unordered views: whether a buffer, and the title's view dimension.
    let (buffer, dimension) = match view {
        View::Unordered(r, _, desc) => (
            is_buffer(r) || desc.is_some_and(|d| d[1] == 1),
            desc.map(|d| d[1]),
        ),
        View::Placed(true, resource, desc) => (resource[0] == 1, Some(desc[1])),
        // Shader views of buffers read nothing through a null buffer view:
        // a null 2D view where the shader expects a buffer is a mismatch
        // the hardware does not survive in general (GPU-based validation
        // reports it).
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            return null_buffer_view(at);
        }
        View::Placed(false, resource, _) if resource[0] == 1 => return null_buffer_view(at),
        // Textures: a null view of the title's dimension (1D, arrays, 3D,
        // cubes), not always 2D.
        View::Shader(_, Some(desc)) => return null_like(desc, at),
        View::Placed(false, _, desc) => {
            return null_like(desc[..10].try_into().unwrap_or(&[0; 10]), at);
        }
        View::Constant(..) => {
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
            // SAFETY: a slot of our heap; a zero location makes a null view.
            return unsafe { host.device.CreateConstantBufferView(Some(&desc), at) };
        }
        _ => return null_view(at),
    };
    let desc = if buffer {
        D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            ..Default::default()
        }
    } else {
        null_uav_desc(dimension)
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
}

/// A null texture UAV of the title's view dimension (1D, 1D or 2D arrays,
/// 3D), 2D if it names none: a 2D null view where the shader writes a 3D
/// texture is a mismatch GPU-based validation reports (the world's wind
/// field, CS_CopyWindFieldBeforeUpdateWithSmooth, 2026-11-24).
fn null_uav_desc(dimension: Option<u32>) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    match dimension.map(|d| D3D12_UAV_DIMENSION(d as i32)) {
        Some(D3D12_UAV_DIMENSION_TEXTURE1D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
            desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE3D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
            desc.Anonymous.Texture3D = D3D12_TEX3D_UAV {
                WSize: u32::MAX,
                ..Default::default()
            };
        }
        _ => {}
    }
    desc
}

/// A buffer view that reads zeros (raw, as translated shaders mostly read
/// buffers).
fn null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A texture view that reads zeros with the dimension (and mip and array
/// counts) of the title's description `words`; 2D if it names none.
fn null_like(words: &[u32; 10], at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    const TEXTURES: std::ops::RangeInclusive<u32> = 2..=10;
    if !TEXTURES.contains(&words[1]) {
        return null_view(at);
    }
    let Some(host) = host() else { return };
    // One mip, one slice or cube, plane 0: fields a null view still checks.
    let mut w = [0u32; 10];
    w[1] = words[1];
    match words[1] {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    let mut desc = srv_desc(&w);
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A view that reads zeros, for slots whose view the host cannot make.
/// shortcut: slots with no view at all (kind unknown) get this null 2D
/// view; null buffer views there did not stop the world's low-address
/// page faults (2026-11-24, run w10), so they are not the cause.
fn null_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every host sampler heap backs all 2,048 hardware descriptors and
    /// reserves slot 2,047 as a null sentinel so `umin(index, 2047)` in
    /// `victory-shader` never reads past smaller title sampler heaps.
    #[test]
    fn sampler_heaps_back_2048_slots_and_reserve_null_sentinel() {
        let Some(small) = HostHeap::new(true, 16) else {
            return;
        };
        // SAFETY: live heap query.
        assert_eq!(unsafe { small.heap.GetDesc().NumDescriptors }, 2048);
        assert_eq!(small.count, 16);
        let Some(full) = HostHeap::new(true, 2048) else {
            return;
        };
        // SAFETY: live heap query.
        assert_eq!(unsafe { full.heap.GetDesc().NumDescriptors }, 2048);
        assert_eq!(full.count, 2047);
    }

    /// A view of a host copy that begins at a later level shows the same
    /// levels of it.
    #[test]
    fn views_count_from_the_first_level_of_the_host_copy() {
        let view = |first, levels, clamp| {
            let mut desc = srv_desc(&[98, 4, 5768, 0, first, levels, 0, 0, 0, 0]);
            desc.Anonymous.Texture2D.ResourceMinLODClamp = clamp;
            from_base(&mut desc, 3, 10);
            // SAFETY: the member its dimension says.
            let t = unsafe { desc.Anonymous.Texture2D };
            (t.MostDetailedMip, t.MipLevels, t.ResourceMinLODClamp)
        };
        assert_eq!(view(3, 4, 0.0), (0, 4, 0.0));
        assert_eq!(view(5, u32::MAX, 5.5), (2, u32::MAX, 2.5));
        // (Two levels the copy has not.)
        assert_eq!(view(1, 4, 0.0), (0, 2, 0.0));
    }

    /// 2D textures and arrays have a neutral stand-in, others a null view.
    #[test]
    fn a_texture_not_there_yet_has_a_neutral_stand_in() {
        let Some(host) = host() else { return };
        // SAFETY: plain heap creation and queries.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let at = heap.GetCPUDescriptorHandleForHeapStart();
            let mut ok_res = [0u32; 14];
            ok_res[0] = 3; // Texture2D, flags = 0 (title-filled)
            ok_res[8] = 98; // BC7_UNORM
            let placed = |dimension| {
                View::Placed(
                    false,
                    ok_res,
                    [98, dimension, 5768, 0, 0, 1, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0],
                )
            };
            let flat = neutral_for(&placed(4), at).expect("2D stand-in");
            assert_eq!(flat.GetDesc().DepthOrArraySize, 1);
            let arr = neutral_for(&placed(5), at).expect("2DArray stand-in");
            assert_eq!(arr.GetDesc().DepthOrArraySize, NEUTRAL_SLICES as u16);
            assert!(neutral_for(&placed(9), at).is_none());
            assert!(neutral_for(&placed(8), at).is_none());
            // Explicit null Shader(0, _) stays raw null (never grey).
            let explicit_null = View::Shader(0, Some([98, 4, 5768, 0, 0, 1, 0, 1, 0, 0]));
            assert!(neutral_for(&explicit_null, at).is_none());
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    /// Memory past the levels a slot's view shows is not its texture's.
    #[test]
    fn a_view_of_smaller_levels_is_not_told_of_memory_past_them() {
        let mut spans = Spans::default();
        spans.note(1, 0x10000, 0x50000, true);
        spans.shows(1, 3, 0x12000);
        spans.note(2, 0x10000, 0x50000, true);
        spans.shows(2, 0, 0x50000);
        assert_eq!(spans.slots_holding(0x11000, 0x11800), vec![1, 2]);
        assert_eq!(spans.slots_holding(0x20000, 0x21000), vec![2]);
        assert_eq!(spans.slots_in(0x20000, 0x21000), vec![2]);
        spans.forget(2);
        assert!(spans.slots_in(0x20000, 0x21000).is_empty());
        assert_eq!(spans.slots_in(0x0, 0x10001), vec![1]);
    }

    /// A null texture UAV keeps the title's dimension (3D for the world's
    /// wind field), and is 2D when the title names none.
    #[test]
    fn null_uavs_keep_the_titles_dimension() {
        let d = null_uav_desc(Some(8));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE3D);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture3D.WSize }, u32::MAX);
        let d = null_uav_desc(Some(5));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE2DARRAY);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture2DArray.ArraySize }, 1);
        let dimension = |d| null_uav_desc(d).ViewDimension;
        assert_eq!(dimension(Some(2)), D3D12_UAV_DIMENSION_TEXTURE1D);
        assert_eq!(dimension(Some(4)), D3D12_UAV_DIMENSION_TEXTURE2D);
        assert_eq!(dimension(None), D3D12_UAV_DIMENSION_TEXTURE2D);
        // Multisampled UAVs need a cap; they stay 2D.
        assert_eq!(dimension(Some(6)), D3D12_UAV_DIMENSION_TEXTURE2D);
    }

    /// Views of one placed texture are told from views of others by the
    /// address and the resource description, not by what they show.
    #[test]
    fn views_of_one_placed_texture_are_told_by_address_and_description() {
        let texture = [3, 0, 0, 0, 512, 0, 512, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], first_mip: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[4], desc[5], desc[10], desc[11]) =
                (98, 4, first_mip, 8 - first_mip, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let low = view(texture, 3, 0x1000_0000);
        // more mips of the same texture
        assert!(same_placed_texture(&low, &view(texture, 0, 0x1000_0000)));
        // another address, another description, a buffer, an unordered view
        assert!(!same_placed_texture(&low, &view(texture, 3, 0x2000_0000)));
        let mut wider = texture;
        wider[4] = 1024;
        assert!(!same_placed_texture(&low, &view(wider, 3, 0x1000_0000)));
        let mut buffer = texture;
        buffer[0] = 1;
        assert!(!same_placed_texture(
            &view(buffer, 3, 0x1000_0000),
            &view(buffer, 3, 0x1000_0000)
        ));
        let View::Placed(_, resource, desc) = low.clone() else {
            unreachable!()
        };
        assert!(!same_placed_texture(
            &low,
            &View::Placed(true, resource, desc)
        ));
        assert!(!same_placed_texture(&low, &View::Shader(0, None)));
    }

    #[test]
    fn ranges_that_touch_are_one() {
        let mut ranges = vec![
            (40, 50),
            (30, 40),
            (35, 40),
            (10, 20),
            (45, 60),
            (60, 61),
            (1, 1),
        ];
        join(&mut ranges);
        assert_eq!(ranges, [(1, 1), (10, 20), (30, 61)]);
        join(&mut ranges);
        assert_eq!(ranges.len(), 3);
    }

    /// A view's title address goes after the strides, at two dwords per
    /// slot; a view that is no buffer's, and none, enter 0.
    #[test]
    fn view_addresses_follow_the_strides() {
        use victory_shader::emit::{SLOT_STRIDES_BYTES, SLOT_STRIDES_COUNT, VIEW_ADDRESSES};
        let mut table = vec![0xdead_beefu32; SLOT_STRIDES_BYTES as usize / 4];
        let data = table.as_mut_ptr() as usize;
        // A ray-tracing structure's view: its address in words 4 and 5.
        const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
        let mut desc = [0u32; 10];
        (desc[1], desc[4], desc[5]) = (STRUCTURE, 0x1234_5600, 0x42);
        let view = View::Shader(0, Some(desc));
        assert_eq!(view_address(&view), Some(0x42_1234_5600));
        write_view_address(data, 7, Some(&view));
        write_view_address(data, 8, None);
        write_view_address(data, SLOT_STRIDES_COUNT - 1, Some(&view));
        // Past the table: nothing written.
        write_view_address(data, SLOT_STRIDES_COUNT, Some(&view));
        let at = VIEW_ADDRESSES as usize / 4;
        assert_eq!(table[at + 14..at + 18], [0x1234_5600, 0x42, 0, 0]);
        assert_eq!(
            table[at + 12..at + 14],
            [0xdead_beef; 2],
            "slot 6 untouched"
        );
        let last = at + 2 * (SLOT_STRIDES_COUNT as usize - 1);
        assert_eq!(table[last..], [0x1234_5600, 0x42]);
        assert_eq!(
            table[..at].iter().filter(|&&w| w != 0xdead_beef).count(),
            0,
            "the strides untouched"
        );
    }

    /// Typed buffer views of integer formats are marked in the table of
    /// strides; float, normalized, raw and structured ones are not.
    #[test]
    fn integer_typed_buffer_views_are_marked_in_the_table_of_strides() {
        use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
        // Format, dimension (buffer), first element, count, stride, counter, flags.
        let uav = |format, stride, flags| {
            View::Unordered(0, 0, Some([format, 1, 0, 0, 64, stride, 0, 0, flags, 0]))
        };
        assert_eq!(view_kind(&uav(12, 0, 0)), VIEW_INTEGER, "R16G16B16A16_UINT");
        assert_eq!(
            view_kind(&uav(59, 0, 0)),
            VIEW_INTEGER | VIEW_SIGNED,
            "R16_SINT"
        );
        assert_eq!(view_kind(&uav(10, 0, 0)), 0, "R16G16B16A16_FLOAT");
        assert_eq!(view_kind(&uav(58, 0, 0)), 0, "R16_SNORM");
        assert_eq!(view_kind(&uav(39, 0, 1)), 0, "raw");
        assert_eq!(view_kind(&uav(0, 16, 0)), 0, "structured");
        assert_eq!(view_stride(&uav(12, 0, 0)), Some(8));
    }

    /// What may stand for a texture that is not there yet: one of its kind in
    /// another place or size; another one only if asked; nothing a shader
    /// cannot read in its place.
    #[test]
    fn a_slot_shows_on_what_can_stand_for_its_new_texture() {
        let texture = [3, 0, 0, 0, 512, 0, 256, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], format: u32, dimension: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[10], desc[11]) = (format, dimension, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let old = view(texture, 98, 4, 0x1000_0000);
        let mut twice = texture;
        (twice[4], twice[6], twice[7]) = (1024, 512, 0x9_0001);
        let mut square = texture;
        square[6] = 512;
        let mut buffer = texture;
        buffer[0] = 1;
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x1000_0000)), Kin::Same);
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x2000_0000)), Kin::Moved);
        assert_eq!(kin(&old, &view(texture, 99, 4, 0x2000_0000)), Kin::Other);
        let mut swizzled = view(texture, 98, 4, 0x2000_0000);
        if let View::Placed(_, _, ref mut d) = swizzled {
            d[2] = 0x1000 | (4 << 3) | (4 << 6) | (5 << 9);
        }
        assert_eq!(kin(&old, &swizzled), Kin::Other);
        assert_eq!(kin(&old, &view(twice, 98, 4, 0x2000_0000)), Kin::Sized);
        assert_eq!(kin(&old, &view(square, 98, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(twice, 83, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(texture, 98, 9, 0x2000_0000)), Kin::None);
        assert_eq!(kin(&old, &view(buffer, 98, 1, 0x2000_0000)), Kin::None);
        for (kin, kept) in [
            (Kin::Same, [true; 3]),
            (Kin::Moved, [false, true, true]),
            (Kin::Sized, [false, true, true]),
            (Kin::Other, [false, false, true]),
            (Kin::None, [false; 3]),
        ] {
            assert_eq!([0, 1, 2].map(|keep| kin.kept(keep)), kept, "{kin:?}");
        }
        // `can_stand_in` allows `Kin::Same`, rejects `Kin::Sized` / `Kin::Other` /
        // `Kin::None`, and rejects `Kin::Moved` without a verified matching tail.
        assert!(can_stand_in(&old, &view(texture, 98, 4, 0x1000_0000)));
        assert!(!can_stand_in(&old, &view(texture, 98, 4, 0x2000_0000)));
        assert!(!can_stand_in(&old, &view(twice, 98, 4, 0x2000_0000)));
        assert!(!can_stand_in(&old, &view(square, 98, 4, 0x2000_0000)));
        assert!(!can_stand_in(&old, &view(texture, 98, 9, 0x2000_0000)));
    }

    /// A null 3D UAV made on the real device leaves it alive.
    #[test]
    fn null_3d_uav_is_accepted_by_the_device() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let view = View::Unordered(0, 0, Some([28, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
        null_for(&view, heap.cpu(0));
        // SAFETY: a plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Dynamic slots stay taken until given back, and runs do not wrap.
    #[test]
    fn a_structured_view_made_raw_passes_the_host_check() {
        // 100 elements of 20 bytes from element 8, in a copy that starts 32
        // bytes before the view's memory: bytes 192..2192.
        let (first, count) = raw_window(32, 8, 100, 20).unwrap();
        assert_eq!((first, count), (48, 500));
        assert!(buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            first,
            count,
            0,
            true,
            4096
        ));
        // the format a raw view must name; the structured one's is refused
        assert!(!buffer_view_ok(
            DXGI_FORMAT_UNKNOWN,
            first,
            count,
            0,
            true,
            4096
        ));
        // past the buffer, off a dword boundary, no elements
        assert!(!buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            first,
            count,
            0,
            true,
            2000
        ));
        assert_eq!(raw_window(4, 0, 100, 20), Some((1, 500)));
        assert!(raw_window(2, 0, 100, 20).is_none());
        assert!(!buffer_view_ok(
            DXGI_FORMAT_R32_TYPELESS,
            0,
            0,
            0,
            true,
            4096
        ));
        // a structured view the host takes as it is
        assert!(buffer_view_ok(DXGI_FORMAT_UNKNOWN, 1, 10, 12, false, 4096));
    }

    /// The raw twin of a view shows the same bytes: typed and structured ones
    /// beginning on or between dwords, with no dword past the buffer.
    #[test]
    fn raw_twins_show_the_views_bytes() {
        let (u16s, u32s, none) = (DXGI_FORMAT(57), DXGI_FORMAT(42), DXGI_FORMAT_UNKNOWN);
        assert_eq!(twin_window(u32s, 4, 10, 0, false, 4096), Some((4, 10, 0)));
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 4096), Some((4, 4, 0)));
        // the last dword would reach past the buffer
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 30), Some((4, 3, 0)));
        assert_eq!(twin_window(none, 2, 3, 24, false, 4096), Some((12, 18, 0)));
        assert_eq!(
            twin_window(DXGI_FORMAT_R32_TYPELESS, 8, 5, 0, true, 4096),
            Some((8, 5, 0))
        );
        // A dword-aligned start needs no adjustment. The second u16
        // starts two bytes into the first dword.
        assert_eq!(twin_window(none, 1, 3, 24, false, 4096), Some((6, 18, 0)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4096), Some((1, 10, 0)));
        assert_eq!(twin_window(u16s, 1, 3, 0, false, 4096), Some((0, 2, 2)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4), None);
    }

    #[test]
    fn buffer_view_clamping_and_typeless_float_conversion() {
        assert_eq!(elements_inside(2, 10, 4, 32), 6);
        assert_eq!(elements_inside(0, 4, 4, 32), 4);
        assert_eq!(elements_inside(8, 4, 4, 32), 4);
        assert_eq!(
            typeless_as_float(DXGI_FORMAT_R32G32B32A32_TYPELESS),
            Some(DXGI_FORMAT_R32G32B32A32_FLOAT)
        );
        assert_eq!(
            typeless_as_float(DXGI_FORMAT_R32_TYPELESS),
            Some(DXGI_FORMAT_R32_FLOAT)
        );
        assert_eq!(typeless_as_float(DXGI_FORMAT_R8G8B8A8_TYPELESS), None);
    }

    #[test]
    fn texture_view_mip_and_slice_bounds_reject_oob() {
        // SRV Texture2D: dimension 4, most_detailed_mip at [4], mip_levels at [5].
        let mut srv = [0u32; 10];
        srv[1] = 4;
        srv[4] = 1;
        srv[5] = 3;
        assert!(in_texture_bounds(4, 1, &srv, 4, false));
        assert!(!in_texture_bounds(3, 1, &srv, 4, false));
        srv[5] = u32::MAX;
        assert!(in_texture_bounds(2, 1, &srv, 4, false));
        // UAV Texture2DArray: dimension 5, mip at [2], first_slice at [3], size at [4].
        let mut uav = [0u32; 10];
        uav[1] = 5;
        uav[2] = 0;
        uav[3] = 2;
        uav[4] = 4;
        assert!(in_texture_bounds(1, 6, &uav, 2, true));
        assert!(!in_texture_bounds(1, 5, &uav, 2, true));
        // UAV Texture3D: depth shrinks per mip.
        let mut uav3d = [0u32; 10];
        uav3d[1] = 8;
        uav3d[2] = 2;
        uav3d[3] = 0;
        uav3d[4] = 2;
        assert!(in_texture_bounds(4, 8, &uav3d, 2, true));
        uav3d[4] = 3;
        assert!(!in_texture_bounds(4, 8, &uav3d, 2, true));
    }

    /// What a slot is made as is made beside the heap and copied in whole: the
    /// slot's descriptor is the one the view has, and each thread makes its
    /// own.
    #[test]
    fn views_are_made_beside_the_heap_and_copied_in() {
        let Some(host) = host() else {
            return; // no host GPU here
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let (Some(a), Some(b)) = (staged(false, 0), staged(false, 1)) else {
            return;
        };
        assert_ne!(a.ptr, b.ptr);
        assert_ne!(
            Some(a.ptr),
            std::thread::spawn(|| staged(false, 0).map(|h| h.ptr))
                .join()
                .unwrap()
        );
        use windows::Win32::Graphics::Direct3D::{Fxc::D3DCompile, ID3DBlob};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::core::{Interface, s};

        // Native D3D12 descriptors are opaque. Read their contents through
        // a real shader instead of comparing implementation-private bytes.
        const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors=1)), UAV(u0)"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
[RootSignature(RS)]
[numthreads(1,1,1)]
void main() {
    uint n;
    src.GetDimensions(n);
    dst.Store4(0, uint4(n, src.Load(0), src.Load(1020), src.Load(1024)));
}
"#;
        let (buffer, data) = host.shared_buffer(1 << 16).unwrap();
        let (out, result) = host.shared_buffer(256).unwrap();
        let index = heap.dynamic(1).unwrap();
        // SAFETY: the two mapped buffers, heap and device stay live until
        // the private queue has completed every dispatch.
        unsafe {
            for i in 0..(1 << 14) {
                data.cast::<u32>().add(i).write(0x1234_0000 + i as u32);
            }
            let mut blob: Option<ID3DBlob> = None;
            D3DCompile(
                SOURCE.as_ptr().cast(), SOURCE.len(), s!("descriptor_test"),
                None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut blob, None,
            ).unwrap();
            let blob = blob.unwrap();
            let code = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize(),
            );
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, code).unwrap();
            let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(
                &D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                },
            ).unwrap();
            let queue: ID3D12CommandQueue = host.device.CreateCommandQueue(
                &D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                },
            ).unwrap();
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            let table = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: heap.heap.GetGPUDescriptorHandleForHeapStart().ptr
                    + u64::from(index) * u64::from(heap.step),
            };
            let run = |epoch: u64| {
                result.cast::<[u32; 4]>().write([u32::MAX; 4]);
                let allocator: ID3D12CommandAllocator = host.device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                    0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None,
                ).unwrap();
                list.SetDescriptorHeaps(&[Some(heap.heap.clone())]);
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetComputeRootDescriptorTable(0, table);
                list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
                list.Dispatch(1, 1, 1);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                queue.Signal(&fence, epoch).unwrap();
                fence.SetEventOnCompletion(epoch, event).unwrap();
                assert_eq!(WaitForSingleObject(event, 30_000), WAIT_OBJECT_0);
                assert!(host.device.GetDeviceRemovedReason().is_ok());
                result.cast::<[u32; 4]>().read()
            };

            // Nonzero, distinguishable values detect a wrong offset or range.
            let expected = [1024, 0x1234_0010, 0x1234_010f, 0];
            heap.raw_at(index, &buffer, 64, 1024);
            assert_eq!(run(1), expected, "staged SRV");
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 16,
                        NumElements: 256,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            host.device.CreateShaderResourceView(&buffer, Some(&desc), heap.cpu(index));
            assert_eq!(run(2), expected, "direct SRV");
            heap.null_raw_at(index);
            assert_eq!(run(3)[1..], [0, 0, 0], "null SRV");
            heap.raw_at(index, &buffer, 128, 1024);
            assert_eq!(run(4), [1024, 0x1234_0020, 0x1234_011f, 0], "rewritten SRV");
            CloseHandle(event).unwrap();
            println!("DESCRIPTOR_SEMANTIC_PASS: four real dispatches");
        }
    }

    /// A kept order handed out again: a new write leads, the walk's slots
    /// follow, and a slot whose backoff ran out (looked at before) comes
    /// after them, not ahead of the new write.
    #[test]
    fn a_kept_order_puts_new_writes_first_and_backoffs_behind() {
        let mut q = TextureQueue::default();
        q.written(1, 1, 1, false); // write 1
        q.written(2, 1, 1, false); // write 2
        q.later(2, 2, 1, 4); // nothing there: due again at frame 2
        let now = crate::host::now_ms();
        q.handed = Handed {
            order: vec![(1, 1)],
            at_ms: now,
            frame: 1,
            max: 8,
            ..Handed::default()
        };
        q.written(3, 2, 2, false); // write 3
        assert_eq!(q.hand_again(2, 8, now), Some(vec![(3, 3), (1, 1), (2, 2)]));
        // Served: out of what is handed out next.
        q.done(3, 3);
        assert_eq!(q.hand_again(2, 8, now), Some(vec![(1, 1), (2, 2)]));
    }

    /// A raw view moved on by some dwords says so in its descriptor, on a
    /// card whose descriptors are what we take them for; on another nothing
    /// is changed.
    #[test]
    fn a_raw_view_is_moved_only_where_its_descriptor_says_where_it_is() {
        let (Some(host), Some(at)) = (host(), staged(false, 1)) else {
            return; // no host GPU here
        };
        let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 8,
                    NumElements: 100,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: this thread's slot, a live buffer.
        let start = unsafe {
            host.device
                .CreateShaderResourceView(&buffer, Some(&desc), at);
            buffer.GetGPUVirtualAddress() + 32
        };
        let words = || {
            let mut bytes = [0u8; 32];
            assert!(crate::host::read_into(at.ptr as *const u8, &mut bytes));
            bytes
        };
        let before = words();
        assert!(!move_raw(at, start + 16, 400, 8), "another address");
        assert!(!move_raw(at, start, 404, 8), "another size");
        assert!(!move_raw(at, start, 400, 400), "nothing left");
        assert_eq!(words(), before);
        if move_raw(at, start, 400, 8) {
            let moved = words();
            assert_eq!(moved[..8], (start + 8).to_le_bytes());
            assert_eq!(moved[8..12], 392u32.to_le_bytes());
            assert_eq!(moved[12..], before[12..]);
        } else {
            assert_eq!(words(), before);
        }
    }

    /// On RADV with `VK_EXT_descriptor_heap`, `probe_records_vsharp` verifies
    /// the 32-byte slot / `+16` raw buffer `V#` / `-64` redzone layout and
    /// `HostHeap::new` binds `RECORDS_SELF` to the heap's own redzone `V#`.
    #[test]
    fn records_vsharp_probe_and_self_binding() {
        let Some(_host) = host() else {
            return; // no host GPU here
        };
        probe_view_limit();
        if let Some((dw1_hi, dw3)) = vsharp_template() {
            assert_ne!(dw3, 0);
            assert_eq!(dw1_hi & 0xFFFF, 0);
            assert!(victory_shader::emit::records_vsharp());
            let heap = HostHeap::new(false, 4).expect("vsharp HostHeap");
            let self_slot =
                victory_shader::emit::records() + 2 * victory_shader::emit::RECORDS_CHUNKS + 2;
            let self_vsharp = heap.read_raw_vsharp(self_slot).expect("RECORDS_SELF V#");
            let expected_slots = if victory_shader::emit::records_tsharp() {
                victory_shader::emit::TSHARP_TOTAL_SLOTS
            } else {
                victory_shader::emit::VSHARP_TOTAL_SLOTS
            };
            assert_eq!(self_vsharp[2], expected_slots * 32);
            assert_eq!(self_vsharp[3], dw3);
            let null_vsharp = heap
                .read_raw_vsharp(victory_shader::emit::VSHARP_NULL)
                .expect("VSHARP_NULL");
            assert_eq!(null_vsharp, [0, 0, 0, 0]);
        }
    }

    /// On RADV with `VK_EXT_descriptor_heap`, `probe_records_tsharp` verifies
    /// CPU staging `(ptr & !31)` matches `HostHeap` 32-byte `T#` descriptors
    /// and `HostHeap::fill_null` fills `TSHARP_NULL..TSHARP_TOTAL_SLOTS` with
    /// the probed `tsharp_null_desc()`.
    #[test]
    fn records_tsharp_probe_and_null_descriptor_safe() {
        let Some(_host) = host() else {
            return; // no host GPU here
        };
        probe_view_limit();
        if victory_shader::emit::records_tsharp() {
            let expected_null = tsharp_null_desc();
            let heap = HostHeap::new(false, 4).expect("tsharp HostHeap");
            // SAFETY: `TSHARP_NULL` is inside the mapped `TSHARP_TOTAL_SLOTS` heap.
            let got = unsafe {
                (heap.slot_cpu_ptr(victory_shader::emit::TSHARP_NULL) as *const [u32; 8]).read()
            };
            assert_eq!(got, expected_null);
            let got_tail = unsafe {
                (heap.slot_cpu_ptr(victory_shader::emit::TSHARP_TOTAL_SLOTS - 1)
                    as *const [u32; 8])
                    .read()
            };
            assert_eq!(got_tail, expected_null);
        }
    }

    /// Views that begin where no host view can: raw ones off dwords,
    /// structured ones off their elements (and off dwords, where they are
    /// made raw), typed ones off theirs.
    #[test]
    fn views_off_their_elements_are_told() {
        // the colour table bakes' parameter block: raw, 8 bytes into its window
        assert!(!off_elements(8, 0, true, 4, true));
        assert!(off_elements(6, 0, true, 4, true));
        assert!(!off_elements(0, 0, true, 4, true));
        assert!(!off_elements(48, 0, true, 4, true));
        // 456-byte elements: at one of them, on a dword, at neither
        assert!(!off_elements(456, 456, false, 0, true));
        assert!(!off_elements(32, 456, false, 0, true));
        assert!(!off_elements(100, 456, false, 0, true));
        assert!(off_elements(102, 456, false, 0, true));
        // A typed view of 12-byte elements on 16 bytes and not on an element.
        assert!(off_elements(23_702_896, 0, false, 12, true));
        assert!(!off_elements(48, 0, false, 12, true));
        assert!(!off_elements(12, 0, false, 4, true));
        assert!(off_elements(12, 0, false, 8, true));
        // With no raw twin, a structured view is read as raw at its own slot.
        assert!(!off_elements(56, 56, false, 0, false));
        assert!(off_elements(58, 56, false, 0, false));
        assert!(!off_elements(56, 56, false, 0, true));
        assert!(!off_elements(112, 56, false, 0, false));
    }

    /// Picking out the slots a pass can take gives the order sorting all of
    /// them gave, whatever is due and however many are asked for.
    #[test]
    fn the_queue_hands_out_what_sorting_everything_did() {
        fn sorted([mut again, mut fresh]: Due, max: usize, frame: u64) -> Vec<(u32, u64)> {
            again.sort_unstable_by_key(|v| v.2);
            fresh.sort_unstable_by_key(|v| v.2);
            let count = max.min(again.len() + fresh.len());
            let mut newest = again.is_empty() || frame & 2 == 0;
            let mut retry = frame & 1 == 0;
            let mut fresh = fresh.into_iter();
            let mut order = Vec::with_capacity(count);
            while order.len() < count {
                let (_, index, write) = if !again.is_empty() && (retry || fresh.len() == 0) {
                    again.pop().unwrap()
                } else {
                    let next = if newest {
                        fresh.next_back()
                    } else {
                        fresh.next()
                    };
                    newest = !newest;
                    next.unwrap()
                };
                order.push((index, write));
                retry = !retry;
            }
            order
        }
        // Writes all different, in a scrambled order.
        let mut x = 12345u64;
        let mut next = || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            x >> 33
        };
        for (again, fresh) in [(0, 0), (3, 0), (0, 5), (700, 9000), (5000, 40), (2, 3000)] {
            let mut writes: Vec<u64> = (0..(again + fresh) as u64).collect();
            for i in (1..writes.len()).rev() {
                writes.swap(i, next() as usize % (i + 1));
            }
            let due: Due = [
                (0..again).map(|i| (1, i as u32, writes[i])).collect(),
                (0..fresh)
                    .map(|i| (1, (again + i) as u32, writes[again + i]))
                    .collect(),
            ];
            for max in [0, 1, 2, 7, 100, 4096, 1 << 16] {
                for frame in 0..4 {
                    assert_eq!(
                        TextureQueue::in_order(due.clone(), max, frame),
                        sorted(due.clone(), max, frame),
                        "{again} looked at before, {fresh} not, {max} asked for, frame {frame}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_texture_queue_serves_the_newest_writes_first() {
        let mut q = TextureQueue::default();
        // Slots 10..18 written in frames 1..9, slot 5 last.
        for i in 0..8u32 {
            q.written(10 + i, u64::from(i) + 1, 0, false);
        }
        q.written(5, 9, 0, false);
        let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
        // newest, oldest, newest, oldest, and so on
        assert_eq!(order, [5, 10, 17, 11, 16, 12, 15, 13, 14]);
        assert_eq!(q.due(9, 2).len(), 2);
        assert_eq!(q.census(9), [9, 9, 0, 0, 8]);
        // Slot 17's memory is not mapped: again next frame, then in 2, 4, 4.
        let write = |q: &TextureQueue, index: u32| {
            q.due(u64::MAX, 100)
                .iter()
                .find(|d| d.0 == index)
                .unwrap()
                .1
        };
        let w17 = write(&q, 17);
        let mut frame = 9;
        for wait in [1, 2, 4, 4] {
            q.later(17, w17, frame, 4);
            assert!(!q.due(frame + wait - 1, 100).iter().any(|d| d.0 == 17));
            frame += wait;
            assert_eq!(q.due(frame, 2)[(frame & 1) as usize].0, 17);
        }
        assert_eq!(q.census(9)[2], 1);
        q.done(17, w17);
        assert!(!q.due(u64::MAX, 100).iter().any(|d| d.0 == 17));
        // Uploaded with part of its memory there: kept, with what was there.
        let w16 = write(&q, 16);
        q.partly(16, w16, 12, 4096);
        assert_eq!(q.mapped(16), 4096);
        assert_eq!(q.due(12, 100)[0].0, 16);
        // The title writes slot 16 again while the pass works on it: what
        // the pass then says about the old write changes nothing.
        q.written(16, 13, 0, false);
        q.done(16, w16);
        q.later(16, w16, 13, 4);
        assert_eq!(q.mapped(16), 0);
        assert_eq!(q.due(13, 100)[0].0, 16);
        // A draw that makes the host slot (`seen`) keeps what the queue knows,
        let w15 = write(&q, 15);
        q.partly(15, w15, 20, 8192);
        q.written(15, 14, 0, true);
        assert_eq!(q.mapped(15), 8192);
        // and queues a slot the queue did not hold.
        q.written(99, 14, 0, true);
        assert!(q.due(14, 100).iter().any(|d| d.0 == 99));
        // A write due later (a table's slot) is not handed out before.
        q.written(98, 14, 16, false);
        assert!(!q.due(15, 100).iter().any(|d| d.0 == 98));
        assert!(q.due(16, 100).iter().any(|d| d.0 == 98));
    }

    /// Slots held back for lack of room on the card are not handed out
    /// until their frame, keep their place, are not counted as waiting
    /// for their memory, and all come back at once when the card has room;
    /// a slot written again meanwhile is the title's new write.
    #[test]
    fn slots_held_for_lack_of_room_come_back_when_there_is_room() {
        let mut q = TextureQueue::default();
        for i in 0..4u32 {
            q.written(20 + i, 1, 0, false);
        }
        let due = q.due(1, 100);
        assert_eq!(due.len(), 4);
        // The card is full: slots 20 and 21 wait for a wake or room.
        for &(index, write) in due.iter().filter(|d| d.0 < 22) {
            q.hold(index, write);
        }
        let now: Vec<u32> = q.due(2, 100).into_iter().map(|d| d.0).collect();
        assert!(!now.contains(&20) && !now.contains(&21));
        assert!(now.contains(&22) && now.contains(&23));
        assert_eq!(q.census(2)[2], 0, "held slots do not wait for their memory");
        // Time alone does not release held slots.
        assert_eq!(q.due(101, 100), q.due(2, 100));
        // Slot 21 is written again while held: due as written.
        q.written(21, 3, 0, false);
        assert!(q.due(3, 100).iter().any(|d| d.0 == 21));
        // Room again at frame 5: slot 20 is due at once, and only it was
        // still held as it was.
        assert_eq!(q.room(5), 1);
        assert!(q.due(5, 100).iter().any(|d| d.0 == 20));
        assert_eq!(q.room(6), 0);
    }

    #[test]
    fn held_texture_slots_wake_once_per_frame_and_on_material_demand() {
        let mut q = TextureQueue::default();
        let total = 1072u32;
        for i in 0..total {
            q.written(i, 1, 0, false);
            q.hold(i, q.writes);
        }
        q.wake(2, false, &[]);
        assert_eq!(q.held.len(), (total - 32) as usize);
        q.wake(2, true, &[(total - 1, u64::from(total - 1))]);
        assert_eq!(
            q.held.len(),
            (total - 32) as usize,
            "stale request and same frame"
        );
        q.wake(2, false, &[(total - 1, u64::from(total))]);
        assert!(!q.held.contains_key(&(total - 1)));
        q.wake(3, true, &[]);
        assert_eq!(q.held.len(), (total - 33 - 1024) as usize);
        q.wake(4, false, &[]);
        assert!(q.held.is_empty());
        assert!(q.sleepers.is_empty());
        assert_eq!(q.due(4, total as usize).len(), total as usize);
    }

    /// Textures of which only the smallest levels are held, packed into
    /// one another's address range (the three of run 188: 0x2c000 bytes
    /// each at full size, their starts 0x2000 and 0x4000 apart): writing
    /// any of them, in any order and again, leaves the others.
    #[test]
    fn packed_neighbours_stay() {
        let mut spans = Spans::default();
        let at = 0xb_86bf_8000u64;
        let (a, b, c) = (at, at + 0x2000, at + 0x6000);
        assert!(spans.note(105_998, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        assert!(spans.note(108_521, c, c + 0x2c000, true).is_empty());
        // The first written again (as a title does when levels arrive),
        // from another slot too: its span reaches over the other two.
        assert!(spans.note(7, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [7, 105_998, 106_004, 108_521]);
        // A draw makes a slot of the second texture: it is one of them.
        assert!(spans.note(9, b, b + 0x2c000, false).is_empty());
        assert_eq!(spans.by_slot.get(&9), Some(&b));
    }

    /// A texture written where another starts replaces it: at the same
    /// address with another length, or inside the block of its smallest
    /// levels. The packed neighbours of the one replaced stay.
    #[test]
    fn a_texture_written_at_the_start_of_another_replaces_it() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        // Another length from the same start: slot 1 is stale, slot 2 not.
        assert_eq!(spans.note(3, at, at + 0xb000, true), [1]);
        // A start inside the first 4 KiB of slot 3's texture: stale too.
        assert_eq!(spans.note(4, at + 0x800, at + 0x1800, true), [3]);
        // And the other way: a texture that starts just before one.
        assert_eq!(spans.note(5, at + 0x1800, at + 0x4800, true), [2]);
        let mut left = spans.slots_in(0, u64::MAX);
        left.sort_unstable();
        assert_eq!(left, [4, 5]);
        // Exactly 4 KiB apart: both there.
        assert!(spans.note(6, at + 0x2800, at + 0x3800, true).is_empty());
        // A draw's view that clashes is left out, and nothing is stale.
        assert!(spans.note(8, at + 0x900, at + 0x2900, false).is_empty());
        assert_eq!(spans.by_slot.get(&8), None);
        assert_eq!(spans.by_slot.len(), 3);
    }

    /// Small linear textures packed back-to-back inside a 4 KiB page (such as
    /// 256-byte-aligned 1D building tint LUTs) have disjoint byte spans and
    /// must not mark one another stale; genuine overlaps still replace only
    /// the clashing textures.
    #[test]
    fn sub_page_contiguous_textures_coexist_without_false_eviction() {
        let mut spans = Spans::default();
        let at = 0xd_6249_8600u64;
        // Back-to-back 256 B, 512 B, and 2560 B linear 1D textures sharing 4 KiB pages.
        assert!(spans.note(1, at, at + 0x100, true).is_empty());
        assert!(spans.note(2, at + 0x100, at + 0x300, true).is_empty());
        assert!(spans.note(3, at + 0x300, at + 0xd00, true).is_empty());
        assert!(spans.note(4, at + 0xd00, at + 0x1700, true).is_empty());
        // A draw's view of an already-present 1D texture also coexists cleanly.
        assert!(spans.note(5, at + 0x100, at + 0x300, false).is_empty());
        assert_eq!(spans.by_slot.get(&5), Some(&(at + 0x100)));
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3, 4, 5]);
        // A sub-4 KiB texture ending right where a >= 4 KiB tiled texture starts coexists too.
        let page = 0xd_7000_0000u64;
        assert!(spans.note(10, page + 0x1000, page + 0x2d000, true).is_empty());
        assert!(spans.note(11, page + 0x0f00, page + 0x1000, true).is_empty());
        assert_eq!(spans.by_slot.get(&10), Some(&(page + 0x1000)));
        assert_eq!(spans.by_slot.get(&11), Some(&(page + 0x0f00)));
        // Genuine overlap: replacing slot 2/5 and reaching into slot 3 evicts only [2, 3, 5].
        let mut stale = spans.note(6, at + 0x100, at + 0x400, true);
        stale.sort_unstable();
        assert_eq!(stale, [2, 3, 5]);
        assert_eq!(spans.by_slot.get(&1), Some(&at));
        assert_eq!(spans.by_slot.get(&4), Some(&(at + 0xd00)));
        assert_eq!(spans.by_slot.get(&6), Some(&(at + 0x100)));
        // A new texture starting inside slot 4's bytes evicts slot 4 only.
        assert_eq!(spans.note(7, at + 0xe00, at + 0xf00, true), [4]);
        assert_eq!(spans.by_slot.get(&6), Some(&(at + 0x100)));
        // A draw's view overlapping slot 6 is rejected without evicting slot 6.
        assert!(spans.note(8, at + 0x200, at + 0x300, false).is_empty());
        assert_eq!(spans.by_slot.get(&8), None);
        assert_eq!(spans.by_slot.get(&6), Some(&(at + 0x100)));
    }

    /// A slot written with another texture leaves its old span; the same
    /// view written again changes nothing.
    #[test]
    fn a_slot_rewritten_moves_to_its_new_span() {
        let mut spans = Spans::default();
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert!(spans.note(2, 0x12000, 0x3e000, true).is_empty());
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [1]);
        // Slot 1 now views a texture far away.
        assert!(spans.note(1, 0x90000, 0x91000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [] as [u32; 0]);
        assert_eq!(spans.slots_in(0x12000, 0x12001), [2]);
        assert_eq!(spans.slots_in(0x90000, 0x90001), [1]);
        spans.forget(1);
        spans.forget(2);
        assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
    }

    /// Memory the runtime maps, unmaps or writes names the textures that
    /// are there: among packed neighbours the one whose held levels the
    /// range lies in (it ends where the next one starts), and the ones
    /// that start inside the range.
    #[test]
    fn memory_changed_under_packed_neighbours_names_the_ones_there() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // Inside the first one's held levels.
        assert_eq!(spans.slots_in(at + 0x1000, at + 0x2000), [1]);
        // Inside the second's: not the first, which ends where it starts.
        assert_eq!(spans.slots_in(at + 0x3000, at + 0x4000), [2]);
        // Past the last start: the last one.
        assert_eq!(spans.slots_in(at + 0x20000, at + 0x21000), [3]);
        // A range over all of them.
        assert_eq!(spans.slots_in(at, at + 0x8000), [1, 2, 3]);
        // Past the end of all: none.
        assert_eq!(spans.slots_in(at + 0x32000, at + 0x33000), [] as [u32; 0]);
    }

    /// A write names the textures that hold its bytes: the one that
    /// starts where the write starts, not the neighbour before it, whose
    /// held levels end there.
    #[test]
    fn a_write_at_the_start_of_a_packed_texture_names_it_alone() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // A request that fills the second texture's held levels.
        assert_eq!(spans.slots_in(at + 0x2000, at + 0x6000), [1, 2]);
        assert_eq!(spans.slots_holding(at + 0x2000, at + 0x6000), [2]);
        // From inside the first one's held levels on: both.
        assert_eq!(spans.slots_holding(at + 0x1000, at + 0x3000), [1, 2]);
        // A whole 64 KiB page: every texture that starts in it.
        assert_eq!(spans.slots_holding(at, at + 0x10000), [1, 2, 3]);
        // Past the last start, the last one; past all, or no bytes, none.
        assert_eq!(spans.slots_holding(at + 0x20000, at + 0x21000), [3]);
        assert_eq!(
            spans.slots_holding(at + 0x32000, at + 0x33000),
            [] as [u32; 0]
        );
        assert_eq!(
            spans.slots_holding(at + 0x2000, at + 0x2000),
            [] as [u32; 0]
        );
    }

    /// Content written under a placed texture: a slot waiting for its first
    /// upload is left alone, one uploaded before is due again.
    #[test]
    fn content_written_under_an_uploaded_texture_slot_makes_it_due() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fed_0000_0000u64;
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        let view = View::Placed(
            false,
            [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
            desc,
        );
        assert!(heap.note_buffer(1, Some(&view), false).is_empty());
        let written = [(at, at + 0x1000)];
        // Waiting for its first upload: nothing done.
        assert_eq!(heap.written_slots(written.into_iter(), 50), 0);
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Uploaded and out of the queue. Memory elsewhere: nothing.
        assert_eq!(
            heap.written_slots([(at + 0x10_0000, at + 0x10_1000)].into_iter(), 60),
            0
        );
        // Under it: due again.
        assert_eq!(heap.written_slots(written.into_iter(), 60), 1);
        assert_eq!(slots(u64::MAX), [1]);
    }

    /// Memory the runtime maps under a slot's texture makes the slot due
    /// again from the next frame; a stale slot leaves the queue.
    #[test]
    fn remapped_memory_makes_its_texture_slots_due() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fee_0000_0000u64;
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(
                false,
                [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
                desc,
            )
        };
        let len = crate::resource::placed_bytes(&[
            3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0,
        ])
        .unwrap();
        assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Memory elsewhere: nothing. Under the texture: due from the next frame.
        remapped((at + 2 * len) as usize, 0x1000);
        remapped(at as usize, 0x1000);
        assert_eq!(heap.texture_slots_remapped(50), 1);
        assert_eq!(slots(50), []);
        assert_eq!(slots(51), [1]);
        // A wider texture written at the same address: slot 1 is stale.
        assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
        assert_eq!(slots(u64::MAX), [2]);
    }

    /// A write of no placed texture view forgets the slot in the spans
    /// whether it goes by their lock or not (`spans_quick`): slots that are
    /// in them stay marked, also one another's view made stale.
    #[test]
    fn writes_of_other_views_leave_the_spans_as_under_their_lock() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let marked = |slot: u32| heap.spanned.all(u64::MAX).contains(&slot);
        let at = 0x7fed_0000_0000u64;
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(
                false,
                [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0],
                desc,
            )
        };
        assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
        assert!(marked(1) && !marked(2));
        // Slot 1 made stale by slot 2: out of `by_slot`, still in `first`.
        assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
        assert!(marked(1) && marked(2));
        assert!(heap.placed.lock().unwrap().first.contains_key(&1));
        // Written with no view: forgotten, under the lock, and unmarked.
        assert!(heap.note_buffer(1, None, false).is_empty());
        assert!(!marked(1) && !heap.placed.lock().unwrap().first.contains_key(&1));
        // A slot never in the spans: nothing there to change.
        assert!(heap.note_buffer(3, None, false).is_empty());
        assert!(heap.note_buffer(2, None, false).is_empty());
        let spans = heap.placed.lock().unwrap();
        assert!(spans.by_slot.is_empty() && spans.by_start.is_empty() && spans.first.is_empty());
        assert!(heap.spanned.all(u64::MAX).is_empty());
    }

    #[test]
    fn a_set_of_slots_holds_what_was_put_in() {
        let set = Slots::new(200);
        for slot in [199, 0, 64, 63, 130, 64] {
            set.put(slot);
        }
        assert_eq!(set.all(u64::MAX), [0, 63, 64, 130, 199]);
        assert_eq!(set.part::<2>(0), [0, 64, 130]);
        assert!(set.remove(64) && !set.remove(64) && !set.remove(5));
        assert_eq!(set.take(), [0, 63, 130, 199]);
        assert!(set.take().is_empty());
    }

    #[test]
    fn spread_scan_visits_each_live_slot_in_its_original_part() {
        let set = Slots::new(201);
        let live: Vec<u32> = (0..201).filter(|slot| slot % 5 != 2).collect();
        for &slot in &live {
            set.put(slot);
        }
        for part in 0..16 {
            let expected: Vec<_> = live
                .iter()
                .copied()
                .filter(|slot| slot % 16 == part)
                .collect();
            assert_eq!(set.part::<16>(part), expected);
        }
        assert!(set.part::<16>(16).is_empty());
        assert_eq!(set.take(), live);
    }

    /// A slot a draw read through a table leaves the queue; the title's
    /// next write of it waits for its draw, and is due after the grace
    /// frames if none reads it.
    #[test]
    fn slots_read_through_tables_leave_the_texture_queue() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let frame = 100;
        let slots = |at: u64| -> Vec<u32> {
            heap.texture_slots_due(at, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect()
        };
        let texture = View::Placed(
            false,
            [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 28, 1, 0, 0x105, 0, 0],
            [0; 16],
        );
        assert!(is_texture_view(&texture));
        heap.queue_texture(2, true, false, frame);
        heap.queue_texture(3, true, false, frame);
        assert_eq!(slots(frame), [3, 2]);
        heap.tabled_in(3, true, frame);
        assert_eq!(slots(frame), [2]);
        // Made in place by the draw that read it: still out.
        heap.queue_texture(3, true, true, frame);
        assert_eq!(slots(frame), [2]);
        // Written again in the next frame: due once the grace frames have
        // passed without a draw that reads it.
        heap.queue_texture(3, true, false, frame + 1);
        assert_eq!(slots(frame + TABLED_GRACE), [2]);
        assert_eq!(slots(frame + 1 + TABLED_GRACE), [3, 2]);
        // The draw comes after all: out again.
        heap.tabled_in(3, true, frame + 1);
        assert_eq!(slots(u64::MAX), [2]);
        // A slot of a table no draw read stays queued; its next write waits.
        heap.tabled_in(2, false, frame + 1);
        assert_eq!(slots(frame + 1), [2]);
        heap.queue_texture(2, true, false, frame + 2);
        assert_eq!(slots(frame + 2), []);
        // Long after the last table, a write is due at once.
        heap.queue_texture(2, true, false, frame + 3 + TABLED_FRAMES);
        assert_eq!(slots(frame + 3 + TABLED_FRAMES), [2]);
    }

    #[test]
    fn dynamic_slots_are_held_until_released() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let a = heap.dynamic(heap.dynamic - 100).unwrap();
        let b = heap.dynamic(60).unwrap();
        assert_eq!((a, b), (4, 4 + heap.dynamic - 100));
        // 40 left at the end: 50 do not fit until something is given back.
        assert_eq!(heap.dynamic(50), None);
        heap.release(a, 50);
        assert_eq!(heap.dynamic(50), Some(4));
        assert_eq!(heap.dynamic(40), Some(4 + heap.dynamic - 40));
    }

    #[test]
    fn dynamic_search_can_find_a_run_across_the_cursor() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("no host descriptor heap; skipped");
            return;
        };
        let first = heap.dynamic(1).unwrap();
        let left = heap.dynamic(2).unwrap();
        let right = heap.dynamic(2).unwrap();
        let rest = heap.dynamic(heap.dynamic - 5).unwrap();
        assert_eq!((first, left, right, rest), (4, 5, 7, 9));

        // Reallocating the left half puts the cursor back in the middle.
        heap.release(left, 2);
        assert_eq!(heap.dynamic(2), Some(left));
        heap.release(left, 2);
        heap.release(right, 2);
        assert_eq!(heap.dynamic(4), Some(left));
        assert_eq!(heap.dynamic(1), None);

        // A free slot at each physical end does not form a two-slot range.
        heap.release(first, 1);
        let last = first + heap.dynamic - 1;
        heap.release(last, 1);
        assert_eq!(heap.dynamic(2), None);
    }

    #[test]
    fn address_zero_placed_views_do_not_stale_each_other() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let view = |width: u32| {
            let mut resource = [0u32; 14];
            resource[0] = 3; // Texture2D
            resource[4] = width;
            resource[6] = width;
            resource[7] = (1 << 16) | 1;
            resource[8] = 98; // BC7
            let mut desc = [0u32; 16];
            desc[0] = 98;
            desc[1] = 4; // Texture2D SRV
            View::Placed(false, resource, desc)
        };
        assert!(heap.note_buffer(1, Some(&view(64)), false).is_empty());
        assert!(heap.note_buffer(2, Some(&view(128)), false).is_empty());
        assert!(heap.note_buffer(1, None, false).is_empty());
        assert!(heap.note_buffer(2, None, false).is_empty());
    }

    #[test]
    fn collect_first_viewed_merges_min_across_heaps() {
        let mut a = Spans::default();
        let mut b = Spans::default();
        // Texture 0x1000: mip 0 in heap A, mip 2 in heap B -> global min is 0 (filtered out).
        a.by_start
            .insert(0x1000, (0x2000, [0; 12], [1].into_iter().collect()));
        a.shows(1, 0, 0x2000);
        b.by_start
            .insert(0x1000, (0x2000, [0; 12], [2].into_iter().collect()));
        b.shows(2, 2, 0x2000);
        // Texture 0x4000: mip 3 in heap A, mip 2 in heap B -> global min is 2.
        a.by_start
            .insert(0x4000, (0x5000, [0; 12], [3].into_iter().collect()));
        a.shows(3, 3, 0x5000);
        b.by_start
            .insert(0x4000, (0x5000, [0; 12], [4].into_iter().collect()));
        b.shows(4, 2, 0x5000);
        let mut out = std::collections::HashMap::new();
        a.collect_first_viewed(&mut out);
        b.collect_first_viewed(&mut out);
        out.retain(|_, &mut first| first > 0);
        assert_eq!(out.get(&0x1000), None);
        assert_eq!(out.get(&0x4000), Some(&2));
    }

    #[test]
    fn occlusion_image_detection_matches_only_128x72_r32_float_2d_srv() {
        let mut res = [0u32; 14];
        res[0] = 3; // Texture2D
        res[4] = 128;
        res[6] = 72;
        res[7] = (1 << 16) | 1;
        res[8] = 41; // R32_FLOAT
        let mut desc = [0u32; 16];
        desc[0] = 41;
        desc[1] = 4; // TEXTURE2D SRV
        assert!(is_occlusion_image(&View::Placed(false, res, desc)));
        // UAV or different format or different size must NOT match.
        assert!(!is_occlusion_image(&View::Placed(true, res, desc)));
        let mut bc7_desc = desc;
        bc7_desc[0] = 98;
        assert!(!is_occlusion_image(&View::Placed(false, res, bc7_desc)));
        let mut big_res = res;
        big_res[4] = 256;
        assert!(!is_occlusion_image(&View::Placed(false, big_res, desc)));
    }

    #[test]
    fn placed_width_recovers_zero_width_typed_uav_extent() {
        let mut res = [0u32; 14];
        res[0] = 1; // BUFFER, width words [4..6] left 0
        let mut desc = [0u32; 16];
        desc[0] = 2; // R32G32B32A32_UINT (16 bytes/element)
        desc[1] = 1; // BUFFER
        desc[2] = 4; // FirstElement = 4 (offset 64; UAV has no component-mapping word)
        desc[4] = 100; // NumElements = 100 (1600 bytes)
        desc[10] = 0x1000_0000;
        let view = View::Placed(true, res, desc);
        assert_eq!(placed_width(&view), 1664);
        assert_eq!(buffer_extent(&view), Some((0x1000_0000, 1664)));
    }

    #[test]
    fn clamp_from_raises_mip_without_double_shifting_after_from_base() {
        let mut srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_BC7_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 9,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        // Host copy starts at title mip 1 (own_mips = 8); partly_shown = 3 -> clamp = 2.
        from_base(&mut srv, 1, 8);
        clamp_from(&mut srv, 2, 8);
        let t = unsafe { srv.Anonymous.Texture2D };
        assert_eq!((t.MostDetailedMip, t.MipLevels), (2, 6));
        // A view already starting at mip 4 stays at mip 4.
        let mut coarse = srv;
        coarse.Anonymous.Texture2D.MostDetailedMip = 4;
        coarse.Anonymous.Texture2D.MipLevels = 4;
        clamp_from(&mut coarse, 2, 8);
        let c = unsafe { coarse.Anonymous.Texture2D };
        assert_eq!((c.MostDetailedMip, c.MipLevels), (4, 4));
    }

    #[test]
    fn tabled_queue_preserves_earliest_due_when_rewritten() {
        let mut q = TextureQueue::default();
        q.written(7, 10, 18, false);
        q.written(7, 15, 23, false);
        assert_eq!(q.slots.get(&7).map(|w| w.due), Some(18));
    }

    #[test]
    fn made_lock_padding_preserves_stripes_and_small_heap_layout() {
        let small = Made::new(2048);
        let large = Made::new(Made::LOCKS);
        assert!(matches!(&small.locks, MadeLocks::Compact(_)));
        assert!(matches!(&large.locks, MadeLocks::Padded(_)));
        assert_eq!(std::mem::size_of::<PaddedMadeLock>(), 128);
        for i in 0..Made::LOCKS - 1 {
            let a = large.locks.at(i) as *const _ as usize;
            let b = large.locks.at(i + 1) as *const _ as usize;
            assert_eq!(a % 128, 0);
            assert_eq!(b - a, 128);
        }
        for index in [0u32, 1, 2047, 16383, 65535, u32::MAX] {
            let stripe = index.wrapping_mul(0x9E37_79B1) as usize >> (32 - 14);
            let held = large.lock(index);
            assert!(matches!(
                large.locks.at(stripe).try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            drop(held);
        }
    }

    #[test]
    fn made_lock_padding_serializes_concurrent_updates() {
        for padded in [false, true] {
            let mut made = Made::new(1);
            made.locks = MadeLocks::new(padded);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    let made = &made;
                    scope.spawn(move || {
                        for _ in 0..1000 {
                            let _held = made.lock(0);
                            made.set(0, made.get(0).unwrap() + 1);
                        }
                    });
                }
            });
            assert_eq!(made.get(0), Some(4000));
        }
    }

    #[test]
    fn null_for_gives_colour_2d_and_array_views_the_neutral_texture() {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(host) = host() else { return };
        let Some(heap) = HostHeap::new(false, 12) else {
            return;
        };
        let res = |format, flags| {
            let mut r = [0u32; 14];
            r[0] = 3; // Texture2D
            r[8] = format;
            r[12] = flags;
            r
        };
        let placed = |r: [u32; 14], format, dimension| {
            View::Placed(
                false,
                r,
                [format, dimension, 5768, 0, 0, 1, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0],
            )
        };
        let ok = res(98, 0);
        let neutral = NULL_NEUTRAL.load(Relaxed);
        null_for(&placed(ok, 98, 4), heap.cpu(0));
        null_for(&placed(ok, 98, 5), heap.cpu(1));
        assert_eq!(NULL_NEUTRAL.load(Relaxed), neutral + 2);
        // 3D, cube, and buffer views stay raw null.
        null_for(&placed(ok, 98, 8), heap.cpu(2));
        null_for(&placed(ok, 98, 9), heap.cpu(3));
        null_for(&placed(ok, 98, 1), heap.cpu(4));
        assert_eq!(NULL_NEUTRAL.load(Relaxed), neutral + 2);
        // Integer and depth views stay raw null.
        null_for(&placed(ok, 42, 4), heap.cpu(5));
        null_for(&placed(ok, 40, 4), heap.cpu(6));
        // Depth-flagged, typeless-depth, RT, UAV, and explicit null views stay raw null.
        null_for(&placed(res(98, 2), 98, 4), heap.cpu(7));
        null_for(&placed(res(44, 0), 98, 4), heap.cpu(8));
        null_for(&placed(res(28, 1), 28, 4), heap.cpu(9));
        null_for(&placed(res(28, 4), 28, 4), heap.cpu(10));
        let explicit_null = View::Shader(0, Some([98, 4, 5768, 0, 0, 1, 0, 1, 0, 0]));
        null_for(&explicit_null, heap.cpu(11));
        assert_eq!(NULL_NEUTRAL.load(Relaxed), neutral + 2);
        // SAFETY: plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    fn defer_blank_polls_within_grace_and_releases_after_limit() {
        let mut q = TextureQueue::default();
        q.written(7, 10, 10, false);
        let due = q.due(10, 8);
        assert_eq!(due.len(), 1);
        let (slot, write) = due[0];
        assert_eq!(slot, 7);

        // Inside a 1000 ms wall-clock grace window, high-FPS polls keep
        // deferring regardless of poll count until 1000 ms have elapsed.
        assert!(q.defer_blank_at(slot, write, 10, 2, 1000, 5000));
        assert!(q.due(11, 8).is_empty());
        // A write arriving under a blank-deferred slot wakes it immediately
        // even though `looks == 0`.
        assert!(TextureQueue::should_wake_on_write(
            q.slots.get(&slot).unwrap(),
            11
        ));
        assert_eq!(q.due(12, 8), vec![(7, write)]);

        // Still inside 1000 ms after 50 frames (e.g. 60+ FPS -> 850 ms elapsed).
        assert!(q.defer_blank_at(slot, write, 60, 2, 1000, 5850));
        assert_eq!(q.due(62, 8), vec![(7, write)]);

        // Once wall-clock elapsed time reaches 1000 ms, release so genuinely
        // blank textures upload.
        assert!(!q.defer_blank_at(slot, write, 62, 2, 1000, 6000));

        // Unlimited deferral (`u64::MAX`) keeps deferring past the grace window.
        assert!(q.defer_blank_at(slot, write, 62, 2, u64::MAX, 9999));
        assert_eq!(q.due(64, 8), vec![(7, write)]);

        // A remap/stream_completed (`changed`) resets blank_since cleanly.
        q.changed(slot, 64, 65);
        let (_, write2) = q.due(65, 8)[0];
        assert!(q.defer_blank_at(slot, write2, 65, 2, 500, 7000));
        assert!(!q.defer_blank_at(slot, write2, 67, 2, 500, 7500));
    }

    #[test]
    fn spans_distinguishes_same_size_different_geometry_and_keeps_same_family() {
        let mut spans = Spans::default();
        let at = 0x7_5000_0000u64;
        let end = at + 0x60000; // 384 KiB for both 512x512 BC7 and 1024x512 BC1
        let bc7_512 = [3, 0, 0, 0, 512, 0, 512, (8 << 16) | 1, 98, 1, 0, 0x105, 0, 0];
        let bc1_1024_unorm = [3, 0, 0, 0, 1024, 0, 512, (8 << 16) | 1, 71, 1, 0, 0x105, 0, 0];
        let bc1_1024_srgb = [3, 0, 0, 0, 1024, 0, 512, (8 << 16) | 1, 72, 1, 0, 0x105, 0, 0];

        assert!(spans.note_with_id(1, at, end, placed_identity(&bc7_512), true).is_empty());
        // Different geometry/format with the exact same byte length marks slot 1 stale.
        assert_eq!(
            spans.note_with_id(2, at, end, placed_identity(&bc1_1024_unorm), true),
            vec![1]
        );
        // Same texture viewed in another format of the same family (UNORM + sRGB) coexists.
        assert!(
            spans
                .note_with_id(3, at, end, placed_identity(&bc1_1024_srgb), true)
                .is_empty()
        );
        assert_eq!(spans.slots_at(at), vec![2, 3]);
    }

    #[test]
    fn invalidate_reused_unmakes_stale_and_wakes_deferred_slots() {
        let Some(heap) = HostHeap::new(false, 16) else {
            return; // no host GPU
        };
        let at = 0x7fed_4000_0000u64;
        let res = [3, 0, 0, 0, 256, 0, 256, (7 << 16) | 1, 98, 1, 0, 0x105, 0, 0];
        let mut desc = [0u32; 16];
        desc[0] = 98;
        desc[1] = 4; // TEXTURE2D
        desc[2] = 5768;
        desc[5] = 7;
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        let view = View::Placed(false, res, desc);
        let [i, generation] = crate::descriptor::words_for(view.clone());
        let key = (u64::from(generation) << 32) | u64::from(i);

        // Register two slots at `at`: slot 1 (dead: refs == 0) and slot 2 (live: refs > 0).
        assert!(heap.note_buffer(1, Some(&view), false).is_empty());
        assert!(heap.note_buffer(2, Some(&view), false).is_empty());
        {
            let _l1 = heap.made.lock(1);
            heap.made.set(1, key);
            heap.quick_is(1, key);
        }
        {
            let _l2 = heap.made.lock(2);
            heap.made.set(2, key);
            heap.quick_is(2, key);
        }

        // A remap past `at` (sharper mips at offset +64 KiB) must not unmake either slot.
        reused_heads((at + 0x10000) as usize, 0x10000);
        heap.invalidate_reused_with(50, |s| s == 2);
        assert_eq!(heap.made.get(1), Some(key));
        assert_eq!(heap.made.get(2), Some(key));

        // DirectStorage queued at `at` triggers head reuse invalidation:
        // slot 1 (dead) is unmade and removed from Spans/TextureQueue;
        // slot 2 (live) is unmade and made due immediately at frame 50.
        let guard = crate::watch::title_memory_queued(&[(at as usize, 4096)]);
        heap.invalidate_reused_with(50, |s| s == 2);
        assert_eq!(heap.made.get(1), Some(0));
        assert_eq!(heap.quick_key(1), 0);
        assert_eq!(heap.made.get(2), Some(0));
        assert_eq!(heap.quick_key(2), 0);
        assert_eq!(heap.placed.lock().unwrap().slots_at(at), vec![2]);
        let due: Vec<(u32, u64)> = heap.texture_slots_due(50, 8).0;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, 2);
        let write = due[0].1;

        // Deferring slot 2 (`looks = 1, due = 51`) while queued, then completing
        // DirectStorage wakes slot 2 immediately on frame 50 via `written_slots`.
        assert!(heap.texture_slot_later(2, write, 50, 1));
        assert!(heap.texture_slots_due(50, 8).0.is_empty());
        drop(guard);
        assert_eq!(heap.written_slots([(at, at + 4096)].into_iter(), 50), 1);
        assert_eq!(
            heap.texture_slots_due(50, 8)
                .0
                .into_iter()
                .map(|d| d.0)
                .collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn texture_queue_due_and_census_matches_full_scan() {
        let mut q = TextureQueue::default();
        let check = |q: &TextureQueue, frame: u64| {
            let (mut fast_due, fast_c) = q.due_and_census(frame, true);
            let mut ref_due: Due = Due::default();
            let mut ref_c = [q.slots.len() as u64, 0, 0, 0, 0];
            for (&index, w) in &q.slots {
                if w.mapped > 0 {
                    ref_c[3] += 1;
                } else if w.looks > 0 {
                    ref_c[2] += 1;
                }
                if w.due <= frame {
                    ref_c[1] += 1;
                    ref_c[4] = ref_c[4].max(frame.saturating_sub(w.written));
                    ref_due[usize::from(w.looks == 0 && w.mapped == 0)]
                        .push((w.written, index, w.write));
                }
            }
            assert_eq!(fast_c, ref_c, "census mismatch at frame {frame}");
            for i in 0..2 {
                fast_due[i].sort_unstable();
                ref_due[i].sort_unstable();
                assert_eq!(fast_due[i], ref_due[i], "due[{i}] mismatch at frame {frame}");
            }
            assert_eq!(
                q.writes_atomic.load(std::sync::atomic::Ordering::Acquire),
                q.writes
            );
        };

        q.written(1, 10, 10, false);
        q.written(2, 10, 15, false);
        q.written(3, 12, 12, false);
        q.written(4, 12, 12, false);
        check(&q, 12);

        let w1 = q.slots[&1].write;
        assert!(q.later(1, w1, 12, 64));
        check(&q, 12);
        check(&q, 20);

        let w3 = q.slots[&3].write;
        q.partly(3, w3, 18, 4096);
        check(&q, 12);
        check(&q, 20);

        let w4 = q.slots[&4].write;
        q.recheck(4, w4, 16, (0x1000, 4096), 99, 1, 12, None);
        check(&q, 12);
        check(&q, 16);

        // Transition mapped -> waiting_mem -> fresh -> removed.
        q.recheck(3, w3, 25, (0x2000, 4096), 77, 1, 18, None);
        check(&q, 20);
        q.changed(1, 21, 21);
        check(&q, 21);
        let w2 = q.slots[&2].write;
        q.hold(2, w2);
        check(&q, 25);
        assert_eq!(q.room(25), 1);
        check(&q, 25);
        q.done(4, w4);
        q.remove(3);
        check(&q, 25);
    }

    #[test]
    fn levels_changed_at_defers_unseen_submissions_to_reshown_after() {
        let finished = crate::host::submissions().1;
        let deferred_addr = 0xDEAD_BEEF_1000u64;
        let ready_addr = 0xDEAD_BEEF_2000u64;
        levels_changed_at(deferred_addr, finished + 5);
        levels_changed_at(ready_addr, finished);
        {
            let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                after.iter().any(|&(at, s)| at == finished + 5 && s == deferred_addr),
                "future submission must defer to RESHOWN_AFTER"
            );
            after.retain(|&(_, s)| s != deferred_addr);
        }
        {
            let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                now.contains(&ready_addr),
                "already-finished submission must publish to RESHOWN immediately"
            );
            now.retain(|&s| s != ready_addr);
        }
    }

    #[test]
    fn make_descriptor_defers_unseen_pooled_texture_without_publishing() {
        let Some(_host) = host() else {
            return;
        };
        let heap = HostHeap::new(false, 1).expect("host heap");
        let title_tex = crate::resource::test_texture_2d(64, 64, 28, 0);
        let copy = crate::resource::host_copy(title_tex).expect("host texture copy");
        let view = View::Shader(title_tex as usize, None);
        let finished = crate::host::submissions().1;
        let future_cut = finished.saturating_add(10);
        crate::pool::note_unseen_for_test(&copy.texture, future_cut);

        let mut unseen = None;
        let made = make_descriptor(
            &view,
            heap.at(0),
            None,
            true,
            false,
            None,
            Some(&mut unseen),
        );
        assert!(
            made.is_none(),
            "make_descriptor must refuse to publish an UNSEEN pooled texture"
        );
        assert_eq!(
            unseen,
            Some(future_cut),
            "make_descriptor must report the exact unseen submission cut for deferral"
        );

        // Once the unseen mark clears, publication succeeds cleanly.
        crate::pool::clear_unseen_for_test(&copy.texture);
        let mut unseen2 = None;
        let made2 = make_descriptor(
            &view,
            heap.at(0),
            None,
            true,
            false,
            None,
            Some(&mut unseen2),
        );
        assert!(made2.is_some());
        assert_eq!(unseen2, None);
        crate::resource::release_test_resource(title_tex);
    }
}
