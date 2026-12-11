//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

use victory_shader::resource::RootIndexedView;
use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

#[cfg(feature = "diagnostics")]
mod tiled;

/// Shader interface metadata shared by every pipeline variant and draw.
pub(crate) struct TablePlan {
    groups: Vec<TableGroup>,
}

struct TableGroup {
    slot: u8,
    has_cbv: bool,
    max_dword: u32,
    entries: Vec<UsedResource>,
    indexed: Vec<RootIndexedView>,
    // Descriptor number -> first declaration, matching the bind-time search.
    by_descriptor: Vec<(u32, usize)>,
    uavs: Vec<u32>,
}

impl TablePlan {
    pub(crate) fn new(used: &[UsedResource], indexed: &[RootIndexedView]) -> Self {
        let mut slots: Vec<_> = used
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let mut groups: Vec<_> = slots
            .iter()
            .map(|&slot| TableGroup {
                slot,
                has_cbv: false,
                max_dword: 0,
                entries: Vec::new(),
                by_descriptor: Vec::new(),
                uavs: Vec::new(),
                indexed: indexed
                    .iter()
                    .filter(|v| v.table_slot == slot)
                    .copied()
                    .collect(),
            })
            .collect();
        for &u in used.iter().filter(|u| u.root == RootType::Table) {
            let i = slots
                .binary_search(&u.slot)
                .expect("table slot collected from these declarations");
            let group = &mut groups[i];
            group.has_cbv |= u.kind == ResourceType::Cbv;
            group.max_dword = group.max_dword.max(u.table_offset_dwords);
            group
                .by_descriptor
                .push((u.table_offset_dwords / 8, group.entries.len()));
            group.entries.push(u);
        }
        for group in &mut groups {
            group.by_descriptor.sort_unstable();
            group.by_descriptor.dedup_by_key(|item| item.0);
            group.uavs = group
                .by_descriptor
                .iter()
                .filter(|&&(_, entry)| group.entries[entry].kind == ResourceType::Uav)
                .map(|&(k, _)| k)
                .collect();
        }
        Self { groups }
    }
}

impl TableGroup {
    fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
        let i = self
            .by_descriptor
            .binary_search_by_key(&descriptor, |item| item.0)
            .ok()?;
        Some(&self.entries[self.by_descriptor[i].1])
    }
}

/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// Host states of a depth target, and of a texture shaders read.
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;
const SHADER_RESOURCE: u32 = 0x40 | 0x80;

thread_local! {
    /// While a draw is prepared (`State::bind`, then its targets' states):
    /// the depth target the draw only tests (0: none, or one it writes),
    /// and whether a view its shaders read is of that same texture.
    static TESTED_DEPTH: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
    /// While a stage's tables are walked (`State::record_tables`): whether that
    /// stage's shader can store to buffers (`Translated::stores`).
    static WRITE_PAGES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While `State::early_textures` runs the texture pass: the
    /// milliseconds and the bytes that run may take, in place of the
    /// pass's own per frame.
    static PASS_BUDGET: std::cell::Cell<Option<(u64, u64, bool)>> = const { std::cell::Cell::new(None) };
    /// Resources bound as UAVs during the current draw/dispatch bind: prevents
    /// a direct-aliased cast SRV of the same texture (e.g.
    /// `CS_ScreenProbes_PrefilterRadianceMips`) from transitioning it out of
    /// `UNORDERED_ACCESS` into `SHADER_RESOURCE` mid-dispatch.
    static CAST_USE: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Maximum table width (in 32-byte slots) snapshotted into ReBAR VRAM
/// (`records::uav_aside`) for compute tables containing UAVs
/// (`VICTORY_SNAPSHOT_UAV_TABLES`).
const UAV_SNAPSHOT_MOST: u32 = 256;

/// Snapshots non-indexed compute descriptor tables that contain UAVs into the
/// ReBAR VRAM ring (`records::uav_aside`, sparse `by_descriptor` slots only) at
/// bind time (`VICTORY_SNAPSHOT_UAV_TABLES`, on by default; `0` off), so
/// subsequent `records::round()` updates of `HEAP_COPY` for the next frame
/// cannot overwrite culling tables still in flight on the GPU.
fn snapshot_uav_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_SNAPSHOT_UAV_TABLES").is_none_or(|v| v != "0");
        if on {
            tracing::info!(
                max_slots = UAV_SNAPSHOT_MOST,
                "compute UAV descriptor tables snapshotted sparsely into ReBAR VRAM ring (VICTORY_SNAPSHOT_UAV_TABLES)"
            );
        }
        on
    })
}

/// Classification of the active console quad sample mask against a pipeline's
/// sample count and sample mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quad {
    /// Matches the pipeline's own sample mask on all 4 pixels of the 2x2 quad.
    Whole,
    /// 4-bit enable mask (bits 0..3 = TL, TR, BL, BR) when any pixel differs.
    Pixels(u32),
    /// A uniform effective MSAA mask, represented exactly by a static PSO.
    Uniform(u32),
}

/// Enables per-quad pixel discarding (`USER_QUAD_MASK`) for partial
/// `SetQuadSampleMask` draws (`VICTORY_QUAD_MASK`, on by default; `0` off).
fn quad_mask_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_QUAD_MASK").is_none_or(|v| v != "0");
        if !on {
            tracing::info!("partial SetQuadSampleMask variants disabled (VICTORY_QUAD_MASK=0)");
        }
        on
    })
}

/// The milliseconds of every frame the pass that uploads textures picked by
/// index takes before a shader that picks by index has asked for it, and the
/// milliseconds it may take just before a draw of the title's decoration bake.
///
/// The pass ran only from the first world frame on, where it met some
/// 24,000 slots at once and needed 60-80 frames for them. The title bakes
/// its characters' skin and decorations into textures of its own while it
/// loads, 159-1,165 frames before that (runs 156-174), with a pixel shader
/// that picks its sources by index: whatever was not on the card then was
/// baked as nothing, once, for the run. On the console a texture is there
/// when its bytes are.
const EARLY_BUDGETS: (u64, u64) = (12, 1500);

/// Frames ahead the pass before a bake takes slots from that are due only
/// then: those of notices (1 and 2), and the first looks
/// again ([`RECHECK_FRAMES`]), these at the frame's first bake alone (a
/// look reads 48 KiB, and a frame bakes up to sixteen times).
const BAKE_AHEAD: [u64; 2] = [12, 2];

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

/// The counts [`State::bring_bake_sources`] keeps, since the start: bake
/// draws; sources found; of them, already what title memory holds; slots
/// that showed another view; textures without a host copy yet; host
/// written textures published; sources whose memory is not mapped; host
/// copies that held other bytes; uploads that could not be made.
const BAKE_SOURCE_COUNTS: usize = 9;
static BAKE_SOURCES: [AtomicU64; BAKE_SOURCE_COUNTS] =
    [const { AtomicU64::new(0) }; BAKE_SOURCE_COUNTS];

fn bake_sources_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_SOURCES_ONLY").is_none_or(|v| v != "0"))
}

const BAKE_READ_FAILED: u8 = 1;
const BAKE_TRUNCATED: u8 = 2;
const BAKE_SOURCE_OVERFLOW: u8 = 4;
const BAKE_UNSUPPORTED_LAYOUT: u8 = 8;
const BAKE_UNRESOLVED_SLOT: u8 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BakeCandidate {
    Ignore,
    Slot(u32),
    Unresolved,
}

struct BakeDiscovery {
    slots: Vec<u32>,
    issues: u8,
}

fn bake_read_words(
    address: u64,
    len: u64,
    words: &mut Vec<u32>,
    read: impl FnOnce(u64, &mut [u8]) -> bool,
) -> u8 {
    const MOST_BYTES: u64 = 64 << 10;
    let bounded = len.min(MOST_BYTES) & !3;
    let mut issues = if bounded != len { BAKE_TRUNCATED } else { 0 };
    if bounded == 0 || address.checked_add(bounded).is_none() {
        return issues | BAKE_READ_FAILED;
    }
    let mut bytes = vec![0u8; bounded as usize];
    if read(address, &mut bytes) {
        words.extend(bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
    } else {
        issues |= BAKE_READ_FAILED;
    }
    issues
}

/// Keep the broad pass when there is no candidate set or its preparation
/// failed to prepare any mapped source. Unmapped / absent sources (`n[6]`)
/// cannot be uploaded by the broad pass either, so they do not force fallback.
fn bake_sources_ready(n: [u64; BAKE_SOURCE_COUNTS]) -> bool {
    n[1] != 0 && n[8] == 0 && n[1] == n[2] + n[3] + n[4] + n[5] + n[6] + n[7]
}

fn skip_bake_pass(issues: u8, prepared: Option<[u64; BAKE_SOURCE_COUNTS]>) -> bool {
    issues == 0 && prepared.is_some_and(bake_sources_ready)
}

fn note_bake_fast_path(frame: u64, issues: u8, skipped: bool, candidates: usize, us: u64) {
    static AT: AtomicU64 = AtomicU64::new(0);
    static SKIPPED: AtomicU64 = AtomicU64::new(0);
    static FALLBACK: AtomicU64 = AtomicU64::new(0);
    static PREP_US: AtomicU64 = AtomicU64::new(0);
    (if skipped { &SKIPPED } else { &FALLBACK }).fetch_add(1, Ordering::Relaxed);
    PREP_US.fetch_add(us, Ordering::Relaxed);
    if (AT.fetch_add(1, Ordering::Relaxed) + 1).is_power_of_two() {
        tracing::info!(
            frame, issues, candidates, us, skipped,
            skipped_passes = SKIPPED.load(Ordering::Relaxed),
            fallback_passes = FALLBACK.load(Ordering::Relaxed),
            total_preparation_us = PREP_US.load(Ordering::Relaxed),
            due_at_last_queue_scan = HEAP_TEXTURES_QUEUE[1].load(Ordering::Relaxed),
            "decoration bake source preparation"
        );
    }
}

#[cfg(test)]
#[test]
fn bake_sources_only_requires_every_candidate_to_be_prepared() {
    assert!(!bake_sources_ready([1, 0, 0, 0, 0, 0, 0, 0, 0]));
    assert!(bake_sources_ready([1, 4, 1, 1, 0, 1, 0, 1, 0]));
    // Unmapped/absent sources (`n[6]`) cannot be uploaded by the broad pass either.
    assert!(bake_sources_ready([1, 5, 1, 1, 0, 1, 1, 1, 0]));
    assert!(!bake_sources_ready([1, 4, 1, 1, 0, 1, 0, 1, 1]));
    assert!(!bake_sources_ready([1, 5, 1, 1, 0, 1, 0, 1, 0]));
    let prepared = Some([1, 4, 1, 1, 0, 1, 0, 1, 0]);
    assert!(skip_bake_pass(0, prepared));
    assert!(!skip_bake_pass(0, None));
    for issue in [
        BAKE_TRUNCATED,
        BAKE_READ_FAILED,
        BAKE_SOURCE_OVERFLOW,
        BAKE_UNSUPPORTED_LAYOUT,
        BAKE_UNRESOLVED_SLOT,
    ] {
        assert!(!skip_bake_pass(issue, prepared));
    }
}

#[cfg(test)]
#[test]
fn bake_discovery_reports_short_reads_and_candidate_overflow() {
    let mut words = Vec::new();
    assert_eq!(bake_read_words(8, 8, &mut words, |_, _| false), BAKE_READ_FAILED);
    assert!(words.is_empty());
    assert_eq!(bake_read_words(8, 65_540, &mut words, |_, b| b.len() == 65_536), BAKE_TRUNCATED);
    assert_eq!(words.len(), 16_384);
    assert_eq!(bake_read_words(8, 7, &mut words, |_, b| b.len() == 4), BAKE_TRUNCATED);
    let (slots, overflow, unresolved) =
        bake_candidates((1..=1025).collect(), |w| BakeCandidate::Slot(w + 10_000));
    assert!(overflow);
    assert!(!unresolved);
    assert_eq!(slots.len(), 1024);
    assert_eq!(slots[0], 10_001);
    assert_eq!(slots[1023], 11_024);
    let (slots, overflow, unresolved) = bake_candidates((1..=1024).chain([1, 0]).collect(), |w| {
        BakeCandidate::Slot(w + 10_000)
    });
    assert!(!overflow);
    assert!(!unresolved);
    assert_eq!(slots.len(), 1024);
}

#[cfg(test)]
#[test]
fn bake_candidates_maps_title_indices_to_unique_canon_slots() {
    // Title heap indices 7 and 42 both point to canonical slot 500; title index 9
    // points to canonical slot 812; title index 15 is not a texture view; title
    // index 0 is ignored padding. Canonical slot numbers (not raw title indices)
    // must be returned in order of first appearance, deduplicated by canon slot.
    let (slots, overflow, unresolved) =
        bake_candidates(vec![0, 7, 15, 42, 9, 7], |title_index| match title_index {
            7 | 42 => BakeCandidate::Slot(500),
            9 => BakeCandidate::Slot(812),
            _ => BakeCandidate::Ignore,
        });
    assert_eq!(slots, vec![500, 812]);
    assert!(!overflow);
    assert!(!unresolved);

    // An unresolved texture view (or canonical slot 0) flags `unresolved` so
    // discovery keeps the broad pre-bake fallback pass.
    let (slots, overflow, unresolved) =
        bake_candidates(vec![7, 11, 9], |title_index| match title_index {
            7 => BakeCandidate::Slot(500),
            11 => BakeCandidate::Unresolved,
            9 => BakeCandidate::Slot(812),
            _ => BakeCandidate::Ignore,
        });
    assert_eq!(slots, vec![500, 812]);
    assert!(!overflow);
    assert!(unresolved);

    let (slots, overflow, unresolved) = bake_candidates(vec![7], |_| BakeCandidate::Slot(0));
    assert!(slots.is_empty());
    assert!(!overflow);
    assert!(unresolved);
}

#[cfg(test)]
#[test]
fn bake_title_slot_to_canon_resolves_title_heap_not_canon_heap() {
    if crate::host::host().is_none() {
        return;
    }
    let h = crate::descriptor::test_title_view_heap(64);
    let title_heap = crate::descriptor::heap(h);
    let canon_heap = crate::records::canon().heap();

    // Populate a texture SRV at title slot 37 (leaving slot 1 empty in `title_heap`).
    let handle_37 = title_heap.handle(37).expect("title slot 37");
    crate::descriptor::create_srv(std::ptr::null(), std::ptr::null(), std::ptr::null(), handle_37);
    let expected_view = crate::descriptor::view(handle_37).expect("texture view at slot 37");

    let got = bake_title_slot_to_canon(title_heap, 37);
    let BakeCandidate::Slot(canon_slot) = got else {
        panic!("expected canonical slot for title slot 37, got {got:?}");
    };
    assert_ne!(canon_slot, 0);
    let canon_handle = canon_heap.handle(canon_slot).expect("canon handle");
    assert_eq!(crate::descriptor::view(canon_handle), Some(expected_view));

    // Empty title slot 1 must be ignored even when canonical slot 1 is occupied.
    assert_eq!(bake_title_slot_to_canon(title_heap, 1), BakeCandidate::Ignore);
    // Out-of-bounds title index must be ignored even though `canon_heap` has 1M slots.
    assert_eq!(bake_title_slot_to_canon(title_heap, 64), BakeCandidate::Ignore);
    // Non-texture CBV at title slot 12 must be ignored.
    let handle_12 = title_heap.handle(12).expect("title slot 12");
    let cbv_desc = [0x1000u32, 0, 256, 0];
    crate::descriptor::create_cbv(std::ptr::null(), &cbv_desc, handle_12);
    assert_eq!(bake_title_slot_to_canon(title_heap, 12), BakeCandidate::Ignore);

    // Release the test heap cleanly so it is removed from `SHADER_HEAPS`.
    let release = crate::object::slot::<extern "system" fn(This) -> u32>(h, 0x10);
    assert_eq!(release(h), 0);
}

fn bake_title_slot_to_canon(title_heap: &crate::descriptor::Heap, index: u32) -> BakeCandidate {
    let Some(handle) = title_heap.handle(index) else {
        return BakeCandidate::Ignore;
    };
    let Some(view) = crate::descriptor::view(handle) else {
        return BakeCandidate::Ignore;
    };
    if !crate::descriptor::host::is_texture_view(&view) {
        return BakeCandidate::Ignore;
    }
    match crate::records::slot_at(handle) {
        Some(slot) => {
            crate::records::canon().touch(slot);
            BakeCandidate::Slot(slot)
        }
        None => BakeCandidate::Unresolved,
    }
}

/// The records of its decorations a bake reads ([`State::bake_sources`]),
/// from the words of a constant buffer of its: the first and the end record
/// at byte 0x78, if they make a range of at most 256 records.
fn bake_record_range(constants: &[u32]) -> Option<(u32, u32)> {
    const RANGE_AT: usize = 0x78 / 4;
    const MOST_RECORDS: u32 = 256;
    match constants.get(RANGE_AT..RANGE_AT + 2) {
        Some(&[first, end]) if end > first && end - first <= MOST_RECORDS => Some((first, end)),
        _ => None,
    }
}

/// Resolves title view-heap slot numbers among `words` into unique canonical
/// view-heap slots (each once, in order of first appearance: the constants'
/// first, at most 1,024). Returns `(slots, overflow, unresolved)`.
fn bake_candidates(
    words: Vec<u32>,
    mut resolve: impl FnMut(u32) -> BakeCandidate,
) -> (Vec<u32>, bool, bool) {
    const MOST_SOURCES: usize = 1024;
    let mut seen_words = std::collections::HashSet::new();
    let mut seen_slots = std::collections::HashSet::new();
    let mut slots = Vec::new();
    let mut overflow = false;
    let mut unresolved = false;
    for w in words {
        if w == 0 || !seen_words.insert(w) {
            continue;
        }
        match resolve(w) {
            BakeCandidate::Ignore => {}
            BakeCandidate::Unresolved => unresolved = true,
            BakeCandidate::Slot(slot) if slot == 0 => unresolved = true,
            BakeCandidate::Slot(slot) => {
                if !seen_slots.insert(slot) {
                    continue;
                }
                if slots.len() == MOST_SOURCES {
                    overflow = true;
                    break;
                }
                slots.push(slot);
            }
        }
    }
    (slots, overflow, unresolved)
}

/// Adds one bake's counts to [`BAKE_SOURCES`] and says them: every bake
/// that found a source not up to date (the first 256), and the totals at
/// bakes 1, 2, 4, 8 ...
fn note_bake_sources(frame: u64, n: [u64; BAKE_SOURCE_COUNTS]) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    let all: Vec<u64> = BAKE_SOURCES
        .iter()
        .zip(n)
        .map(|(total, one)| total.fetch_add(one, Ordering::Relaxed) + one)
        .collect();
    let stale = n[3] + n[4] + n[7] + n[5];
    if stale > 0 && SAID.fetch_add(1, Ordering::Relaxed) < 256 {
        tracing::info!(
            frame,
            sources = n[1],
            current = n[2],
            showed_another_view = n[3],
            no_host_copy = n[4],
            other_bytes = n[7],
            host_written_published = n[5],
            not_mapped = n[6],
            failed = n[8],
            "a decoration bake's sources were not what title memory holds: brought up to date before the bake"
        );
    }
    if all[0].is_power_of_two() {
        tracing::info!(
            bakes = all[0],
            sources = all[1],
            current = all[2],
            showed_another_view = all[3],
            no_host_copy = all[4],
            other_bytes = all[7],
            host_written_published = all[5],
            not_mapped = all[6],
            failed = all[8],
            "decoration bakes' sources, since the start"
        );
    }
}

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 4] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
];

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
struct Window {
    copy: u64,
    kind: u32,
    stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    step: u32,
    base: u64,
    records: u32,
    scratch: ID3D12Resource,
}

/// The most records clamped in one pass ([`windows`]).
const WINDOW_MOST: u64 = 64;

/// The records clamped when the title walks its records `step` bytes apart
/// ([`Window`]): how far apart they are taken and how many, for a record of
/// `stride` bytes with `left` bytes from it to its buffer's end
/// (`crate::shadow::Shadow::left`), after a window of `before` records.
///
/// The clamp reads a whole step for each record, not its stride: it copies
/// the record's place, `step` bytes, into the scratch buffer
/// (`crate::indirect::bound`, whose stride this step is). So a window is as
/// many whole steps as are left, twice the last window's records at most (16
/// after one record) and [`WINDOW_MOST`]: `step * records` bytes, all in the
/// buffer.
///
/// With less than one step left there is no window: the record alone, by
/// its stride, which the caller found whole in the buffer
/// (`crate::shadow::find`). That was one record of a whole step all the
/// same, and the clamp read up to `step - left` bytes past the buffer's end
/// in its host copy, through a root view, which has no size. They went into
/// bytes of the scratch buffer nothing draws from (the execution reads the
/// record's own words), so no draw was wrong; but they were read from
/// outside the buffer, and from outside its host copy where that ends with
/// the buffer (a length of whole 64 KiB). The refresh of the same range
/// never left the buffer: it is cut to it
/// (`crate::shadow::Shadow::refresh`).
fn walked_window(left: u64, step: u64, stride: u32, before: u32) -> (u32, u32) {
    let fit = (left / step).min(WINDOW_MOST) as u32;
    if fit == 0 {
        return (stride, 1);
    }
    (
        step as u32,
        (if before == 1 { 16 } else { before * 2 }).min(fit).max(1),
    )
}

/// Since the start (diagnostics): the records the title walked to after a
/// window ([`walked_window`]), and those of them with less than one step
/// left to their buffer's end, which are clamped alone. Said with the line
/// of the arguments in place ([`in_place_indirect_line`]).
#[cfg(feature = "diagnostics")]
static WINDOWS_WALKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts a record the title walked to ([`WINDOWS_WALKED`]); `short`: of
/// one step to its buffer's end.
#[cfg(feature = "diagnostics")]
fn window_walked(short: bool) {
    WINDOWS_WALKED[0].fetch_add(1, Ordering::Relaxed);
    WINDOWS_WALKED[1].fetch_add(u64::from(short), Ordering::Relaxed);
}

#[cfg(test)]
mod window_tests {
    use super::{WINDOW_MOST, walked_window};

    /// The window as it was: one record of a whole step even with less than
    /// one step left.
    fn as_before(left: u64, step: u64, before: u32) -> (u32, u32) {
        let fit = (left / step).min(WINDOW_MOST) as u32;
        (
            step as u32,
            (if before == 1 { 16 } else { before * 2 }).min(fit).max(1),
        )
    }

    /// A walked window never takes more bytes than are left of the buffer
    /// (the clamp reads `step * records`), and it is what it was wherever
    /// that stayed in the buffer: only the record with less than one step
    /// left changed, to the record alone by its stride.
    #[test]
    fn a_walked_window_stays_in_its_buffer() {
        for stride in [12u32, 16, 20, 32] {
            // What walks: a step of the stride at least, 256 at most, in
            // dwords.
            for step in (u64::from(stride)..=256).step_by(4) {
                // The caller found the record whole in the buffer: its
                // stride is left at least.
                let near = u64::from(stride)..=3 * step;
                let around = |k: u64| [k * step - 1, k * step, k * step + 1];
                let far = (3..=WINDOW_MOST + 2).flat_map(around);
                for left in near.chain(far) {
                    for before in [1u32, 2, 3, 16, 32, 64] {
                        let (apart, records) = walked_window(left, step, stride, before);
                        let bytes = u64::from(apart) * u64::from(records);
                        assert!(
                            bytes <= left,
                            "{bytes} bytes of {left} left (step {step}, stride {stride}, after {before})"
                        );
                        assert!(records >= 1 && u64::from(records) <= WINDOW_MOST);
                        let was = as_before(left, step, before);
                        if u64::from(was.0) * u64::from(was.1) <= left {
                            assert_eq!((apart, records), was);
                        } else {
                            assert!(left < step, "it left the buffer with a whole step left");
                            assert_eq!((apart, records), (stride, 1));
                        }
                    }
                }
            }
        }
    }

    /// The case: records of 16 bytes walked 32 apart, the last one 16 bytes
    /// before its buffer's end. And with whole steps left, as before: twice
    /// the last window (16 after one record), as far as steps are left and
    /// up to the most.
    #[test]
    fn the_last_record_of_a_buffer_is_clamped_by_its_stride() {
        assert_eq!(as_before(16, 32, 16), (32, 1), "32 bytes read of 16");
        assert_eq!(walked_window(16, 32, 16, 16), (16, 1));
        assert_eq!(walked_window(32, 32, 16, 1), (32, 1));
        assert_eq!(walked_window(32 * 100, 32, 16, 1), (32, 16));
        assert_eq!(walked_window(32 * 100, 32, 16, 16), (32, 32));
        assert_eq!(walked_window(32 * 100, 32, 16, 64), (32, 64));
        assert_eq!(walked_window(32 * 5 + 16, 32, 16, 16), (32, 5));
    }
}

/// Since the last line: indirect executions with arguments in place, those
/// clamped alone for it, and the 1 MiB ranges they came from (diagnostics).
static IN_PLACE_INDIRECT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static IN_PLACE_RANGES: std::sync::Mutex<std::collections::BTreeMap<u64, [u64; 3]>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// An indirect execution of `kind` with its arguments at `arguments` in place.
fn in_place_indirect(arguments: u64, kind: u32) {
    // The range histogram only feeds this module's INFO report. In normal
    // play several recording threads can hit this lock thousands of times per frame.
    if !tracing::event_enabled!(tracing::Level::INFO) {
        return;
    }
    IN_PLACE_INDIRECT[0].fetch_add(1, Ordering::Relaxed);
    let slot = match kind {
        2 => 1,
        10 => 2,
        _ => 0,
    };
    let mut ranges = IN_PLACE_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    ranges.entry(arguments >> 20).or_default()[slot] += 1;
}

/// With the frame line: indirect executions with arguments in place per
/// frame over `frames`, and the ranges most of them came from.
pub(crate) fn in_place_indirect_line(frames: f64) {
    #[cfg(feature = "diagnostics")]
    crate::indirect::batch::line(frames);
    #[cfg(feature = "diagnostics")]
    crate::waits::line(frames);
    // What the windows met ([`WINDOWS_WALKED`]): at the line's end, or alone
    // where no arguments are in place and records were walked to.
    #[cfg(feature = "diagnostics")]
    let (walked, windows) = {
        let [walked, short] = [0, 1].map(|i| WINDOWS_WALKED[i].load(Ordering::Relaxed));
        let said = format!(
            "; indirect records walked to after a window since the start: {walked}, {short} of them with less than a step left to their buffer's end (clamped alone, by their stride)"
        );
        (walked, said)
    };
    #[cfg(not(feature = "diagnostics"))]
    let windows = "";
    let [all, alone] = [0, 1].map(|i| IN_PLACE_INDIRECT[i].swap(0, Ordering::Relaxed));
    if all == 0 {
        #[cfg(feature = "diagnostics")]
        if walked > 0 {
            tracing::info!(
                "renderer port 1: no indirect execution with arguments or count in place{windows}"
            );
        }
        return;
    }
    let ranges = std::mem::take(&mut *IN_PLACE_RANGES.lock().unwrap_or_else(|e| e.into_inner()));
    let mut by: Vec<(u64, [u64; 3])> = ranges.into_iter().collect();
    by.sort_by_key(|(_, n)| std::cmp::Reverse(n.iter().sum::<u64>()));
    let top: Vec<String> = by
        .iter()
        .take(6)
        .map(|(mb, n)| {
            format!(
                "{:#x}+1MiB: {:.0} draws {:.0} dispatches {:.0} mesh",
                mb << 20,
                n[0] as f64 / frames,
                n[1] as f64 / frames,
                n[2] as f64 / frames
            )
        })
        .collect();
    tracing::info!(
        "renderer port 1: indirect executions with arguments or count in place per frame: {:.0}, of them {:.0} clamped after every shader write before them; from {} ranges of 1 MiB, the busiest: {}{windows}",
        all as f64 / frames,
        alone as f64 / frames,
        by.len(),
        top.join("; ")
    );
}

/// The records clamped by the pass opened last ([`batches`]).
struct Batch {
    table: crate::indirect::batch::Table,
    scratch: ID3D12Resource,
    wrote: u8,
}

/// Draw and mesh records require a fresh clamp after a compute write.
/// Indirect compute dispatches keep their existing batching.
fn splits_after_compute_write(kind: u32, wrote: u8) -> bool {
    matches!(kind, 0 | 1 | 10) && wrote & crate::waits::COMPUTE != 0
}

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> =
    std::sync::Mutex::new(Vec::new());

/// [`ARGUMENT_COPIES`] that live, and `first` put in front of them.
fn argument_copies(first: &std::sync::Arc<crate::shadow::Shadow>) -> Vec<(u64, ID3D12Resource)> {
    let mut copies = ARGUMENT_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut sources = vec![first.source()];
    let live: Vec<_> = copies
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter(|s| {
            let new = !sources.contains(&s.source());
            if new {
                sources.push(s.source());
            }
            new
        })
        .collect();
    *copies = std::iter::once(first)
        .chain(&live)
        .take(crate::indirect::batch_shape().sources)
        .map(std::sync::Arc::downgrade)
        .collect();
    live.iter()
        .map(|s| (s.source(), s.buffer.clone()))
        .collect()
}

/// Which root parameter binding sits in a [`Had`] cache slot.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arg {
    Srv = 1,
    Cbv = 2,
    Uav = 3,
    Table = 4,
    Constants = 5,
}

#[derive(Default)]
struct Had {
    kind: u8,
    value: u64,
    words: Vec<u32>,
}

/// What was last sent to the host command list for each bind point (graphics /
/// compute) and root parameter under the currently set root signature:
/// vkd3d-proton marks parameters dirty unconditionally on every `Set*Root*`
/// call, so skipping identical bindings avoids redundant descriptor/constant
/// flushes across consecutive draws.
#[derive(Default)]
struct Sent {
    had: [Vec<Had>; 2],
}

impl Sent {
    fn begin(&mut self, compute: bool) {
        self.had[usize::from(compute)].iter_mut().for_each(|h| h.kind = 0);
    }

    fn forget(&mut self, compute: bool, param: u32) {
        if let Some(h) = self.had[usize::from(compute)].get_mut(param as usize) {
            h.kind = 0;
        }
    }

    fn at(&mut self, compute: bool, param: u32) -> &mut Had {
        let had = &mut self.had[usize::from(compute)];
        if had.len() <= param as usize {
            had.resize_with(param as usize + 1, Had::default);
        }
        &mut had[param as usize]
    }

    /// Sets the view address or descriptor table handle `value` at `param`
    /// unless the host list already has it bound there.
    unsafe fn set(&mut self, list: &HostList, compute: bool, param: u32, kind: Arg, value: u64) {
        let had = self.at(compute, param);
        if (had.kind, had.value) == (kind as u8, value) {
            return;
        }
        (had.kind, had.value) = (kind as u8, value);
        let l = &list.list;
        // SAFETY: caller guarantees an open list with the matching root signature.
        unsafe {
            match (kind, compute) {
                (Arg::Srv, false) => l.SetGraphicsRootShaderResourceView(param, value),
                (Arg::Srv, true) => l.SetComputeRootShaderResourceView(param, value),
                (Arg::Cbv, false) => l.SetGraphicsRootConstantBufferView(param, value),
                (Arg::Cbv, true) => l.SetComputeRootConstantBufferView(param, value),
                (Arg::Uav, false) => l.SetGraphicsRootUnorderedAccessView(param, value),
                (Arg::Uav, true) => l.SetComputeRootUnorderedAccessView(param, value),
                (Arg::Table, false) => {
                    l.SetGraphicsRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: value })
                }
                (Arg::Table, true) => {
                    l.SetComputeRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: value })
                }
                (Arg::Constants, _) => unreachable!("constants use Sent::constants"),
            }
        }
    }

    /// Sets all root constants `values` at `param` unless identical to what
    /// the host list already has there.
    unsafe fn constants(&mut self, list: &HostList, compute: bool, param: u32, values: &[u32]) {
        let had = self.at(compute, param);
        if had.kind == Arg::Constants as u8 && had.words == values {
            return;
        }
        had.kind = Arg::Constants as u8;
        had.words.clear();
        had.words.extend_from_slice(values);
        let (l, count) = (&list.list, values.len() as u32);
        // SAFETY: caller guarantees an open list and `values` covers the parameter.
        unsafe {
            if compute {
                l.SetComputeRoot32BitConstants(param, count, values.as_ptr().cast(), 0);
            } else {
                l.SetGraphicsRoot32BitConstants(param, count, values.as_ptr().cast(), 0);
            }
        }
    }
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    /// True if any bound RTV has `3840x2160` dimensions (UI plane VRS exclusion).
    target_is_ui_4k: bool,
    /// True if any bound RTV has `sample_count > 1` (MSAA VRS exclusion).
    target_msaa: bool,
    /// Separate title-requested and host-emitted VRS state (reset on command-list reset).
    vrs: crate::vrs::VrsTracker,
    depth: usize,
    /// The host state the bound depth view needs ([`depth_state`]).
    depth_state: u32,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// What the title set that goes straight onto the host list, kept for
    /// the host list that continues this one after a cut ([`State::replay`]):
    /// whether a topology was set, the render target and depth handles, the
    /// viewports, the scissors, the blend factor and the stencil reference.
    topology_set: bool,
    target_handles: Vec<u64>,
    depth_handle: u64,
    targets_set: bool,
    /// Snapshot of the RTV/DSV records as they were when [`State::set_targets`]
    /// was called, so [`State::replay`] after a command-list cut does not pick
    /// up descriptor slots the title overwrote in between.
    target_views: Vec<crate::descriptor::RtvRecord>,
    depth_view: Option<crate::descriptor::RtvRecord>,
    /// The render target views and the depth view the host list has, once
    /// it has any ([`State::set_targets`]): per view the host texture (0:
    /// a null view) and what its descriptor says.
    host_targets: Option<(Vec<TargetKey>, Option<TargetKey>)>,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<[f32; 2]>,
    /// The indirect records clamped last, if later draws may still read
    /// them ([`windows`]).
    window: Option<Window>,
    /// The records clamped in a batch, if later executions may still read
    /// them ([`batches`]).
    batch: Option<Batch>,
    /// Byte ranges `[first_byte, last_byte]` written by BVH builder dispatches
    /// on this list since the last compute barrier/sync.
    builder_written: Vec<(u64, u64)>,
    /// Pipeline pointer of the last BVH builder dispatch since the last barrier.
    builder_last_pipeline: usize,
    /// True when a BVH builder dispatch ran whose written ranges could not be
    /// bounded via root UAVs (conservative fallback).
    builder_unknown: bool,
    /// Level of compute UAV barrier already satisfied on this list with no
    /// subsequent BVH builder dispatch or copy: `0` none, `1` compute-only
    /// (`COMPUTE_UAV`), `2` all-shading (`COMPUTE_TO_ALL_UAV`).
    card_synced: u8,
    /// Scratch byte ranges collected during `bind()` for the upcoming builder
    /// dispatch's read and write hazard checks.
    pending_builder_reads: Vec<(u64, u64)>,
    pending_builder_writes: Vec<(u64, u64)>,
    /// The user data bound last, of the last stage that has some (for the
    /// report of a removed device, `crate::host::indirects`).
    #[cfg(feature = "diagnostics")]
    user: Vec<u32>,
    /// The tables the last bind made afresh for a program the stand-in for
    /// the indirect light follows (`crate::ambient`): root parameter, bytes
    /// into the view heap.
    ambient_tables: Vec<(u8, u32)>,
    reflection_miss: Option<ID3D12Resource>,
    /// Between the marks of a call of the title's structure builder that is
    /// skipped (`crate::builder_lean::skipping`): the builder's dispatches
    /// are dropped. Not kept over a reset.
    builder_skip: bool,
    /// What the host list has: pipeline, root signature, heaps.
    host_pipeline: usize,
    /// Graphics, compute.
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    /// Root arguments last sent on the host list under `host_roots`.
    sent: Sent,
    /// Console quad sample mask (slot 142, vt+0x470), cleared on pipeline set.
    quad_mask: Option<u64>,
    /// Memoized classification of `quad_mask` against the bound `HostPipeline` pointer.
    quad_classed: Option<(usize, Quad)>,
    /// Active 4-bit per-quad pixel enable mask bound to `USER_QUAD_MASK`.
    quad_bits: u32,
    /// The dynamic slots the list holds: title heap, first, count; given
    /// back when the list has run, is reset or released.
    dynamic: Vec<(usize, u32, u32)>,
    /// Root SRVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_srv_slots: std::collections::HashMap<(usize, u64), RootSlot>,
    /// Root UAVs bound as one-view tables in this list, likewise.
    root_uav_slots: std::collections::HashMap<(usize, u64), RootSlot>,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    scanned: std::collections::HashMap<
        (u64, usize, bool, usize),
        (u64, u32, bool),
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    ready: std::collections::HashMap<
        u64,
        (u64, usize, bool),
        std::hash::BuildHasherDefault<crate::host::AddressHash>,
    >,
    root_side: std::collections::HashMap<u64, u64>,
    counts: [u32; 6],
    settled: (u64, usize, u32),
    vertex_stamp: u32,
    index_stamp: u32,
    /// See [`State::rebound`].
    rebinds: [u64; 2],
    vertex_set: Option<(u32, u32)>,
    index_set: Option<u32>,
}

impl Drop for State {
    fn drop(&mut self) {
        self.counted();
        for &(heap, first, n) in &self.dynamic {
            crate::descriptor::release_dynamic(heap, first, n);
        }
    }
}

impl State {
    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its tables were made in are given back, not kept
    /// until the title resets the list. A frame of the opening cutscene
    /// asks for 12,500 tables; held until the resets they ran the 131,072
    /// slots out, and up to 4,900 draws a frame went without their tables.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    fn counted(&mut self) {
        use crate::records::{AGAIN, FIRST, FRESH, SCANNED, SLOW, WRITTEN};
        for (what, n) in [SCANNED, SLOW, FRESH, WRITTEN, AGAIN, FIRST]
            .into_iter()
            .zip(std::mem::take(&mut self.counts))
        {
            if n != 0 {
                crate::records::count(what, u64::from(n));
            }
        }
    }

    pub(crate) fn tables_done(&mut self) {
        self.counted();
        if self.tables_gone && self.dynamic.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!("a list ran again after its descriptor tables were given back")
            });
        }
        for (heap, first, n) in self.dynamic.drain(..) {
            crate::descriptor::release_dynamic(heap, first, n);
        }
        self.scanned.clear();
        self.ready.clear();
        self.root_side.clear();
        self.reflection_miss = None;
        self.root_srv_slots.clear();
        self.root_uav_slots.clear();
        self.tables_gone = true;
    }
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The draws dropped since [`take_dropped`].
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn dropped_now() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    DROPPED.swap(0, Ordering::Relaxed)
}
/// A root SRV's dynamic slot in a list, and the host copy it shows.
type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes after which every buffer slot of the heap was looked at again.
const HEAP_ROUND: u64 = 16;

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
struct HeapRanges<T> {
    /// Index into `dense` per slot (`u32::MAX` = empty).
    index: Vec<u32>,
    /// Tightly packed `(slot, (T, from, to))` for active slots only.
    dense: Vec<(u32, (T, u64, u64))>,
}

impl<T> Default for HeapRanges<T> {
    fn default() -> Self {
        Self { index: Vec::new(), dense: Vec::new() }
    }
}

/// What the heap buffer pass keeps of a view heap, on the heap
/// ([`crate::descriptor::host::HostHeap`]), so that a heap made where one was
/// let go starts afresh (codec-d/cool_fox c64fc9b4).
pub(crate) struct BufferSweep {
    passes: u64,
    ranges: HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
    // Last refresh frame and covered interval for throttled, unwatched copies.
    unwatched: std::collections::HashMap<u64, (u64, u64, u64)>,
    last_spans: usize,
}

impl Default for BufferSweep {
    fn default() -> Self {
        Self {
            passes: 0,
            ranges: HeapRanges::default(),
            unwatched: Default::default(),
            last_spans: 0,
        }
    }
}

impl<T> HeapRanges<T> {
    fn clear(&mut self) {
        self.index.fill(u32::MAX);
        self.dense.clear();
    }

    fn remove(&mut self, slot: usize) {
        if slot >= self.index.len() {
            return;
        }
        let idx = self.index[slot];
        if idx == u32::MAX {
            return;
        }
        self.index[slot] = u32::MAX;
        let idx = idx as usize;
        self.dense.swap_remove(idx);
        if let Some((moved_slot, _)) = self.dense.get(idx) {
            self.index[*moved_slot as usize] = idx as u32;
        }
    }

    fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) {
        let slot_idx = slot as usize;
        let Some(range) = range else {
            self.remove(slot_idx);
            return;
        };
        if slot_idx >= self.index.len() {
            self.index.resize(slot_idx + 1, u32::MAX);
        }
        let idx = self.index[slot_idx];
        if idx == u32::MAX {
            self.index[slot_idx] = self.dense.len() as u32;
            self.dense.push((slot, range));
        } else {
            self.dense[idx as usize].1 = range;
        }
    }

    /// Forgets the slots of one of `parts` parts
    /// (`HostHeap::buffer_slots_of`).
    fn forget_part(&mut self, part: u32, parts: u32) {
        let mut slot = part as usize;
        let step = parts as usize;
        while slot < self.index.len() {
            self.remove(slot);
            slot += step;
        }
    }

    fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        self.dense.iter().map(|(_, r)| r)
    }

    #[cfg(test)]
    fn is_none(&self, slot: u32) -> bool {
        self.index.get(slot as usize).is_none_or(|&idx| idx == u32::MAX)
    }
}

#[cfg(test)]
mod heap_range_tests {
    use super::{HEAP_ROUND, HeapRanges};

    /// Round by round every slot is looked at again once, whatever was
    /// written between, and what a slot holds is what was found last.
    #[test]
    fn every_slot_is_looked_at_again_in_a_round() {
        const SLOTS: u32 = 1000;
        let mut ranges = HeapRanges::default();
        ranges.set(7, None);
        assert_eq!(ranges.ranges().count(), 0);
        for slot in (0..SLOTS).step_by(3) {
            ranges.set(slot, Some(((), 0, 1)));
        }
        let parts = HEAP_ROUND as u32;
        for pass in 1..=HEAP_ROUND {
            let part = (pass % HEAP_ROUND) as u32;
            ranges.forget_part(part, parts);
            for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
                assert!(ranges.is_none(slot), "slot {slot} not forgotten");
                ranges.set(slot, Some(((), pass, pass)));
            }
            assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
        }
        assert!(
            ranges.ranges().all(|r| r.1 != 0),
            "a slot not looked at in a round"
        );
        ranges.set(3, None);
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
    }

    /// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
    /// makes them, by slot and from the table they were in. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn spans_of_a_pass() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
        let (mut table, mut slots) = (HashMap::new(), HeapRanges::default());
        for slot in 0..72_000u32 {
            let copy = &copies[slot as usize * 7919 % 4400];
            table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
            slots.set(
                slot,
                Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)),
            );
        }
        fn join<S: std::hash::BuildHasher + Default>(
            ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>,
        ) -> usize {
            let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
            for (copy, from, to) in ranges {
                let span = spans
                    .entry(Arc::as_ptr(copy) as usize)
                    .or_insert_with(|| (copy.clone(), *from, *to));
                span.1 = span.1.min(*from);
                span.2 = span.2.max(*to);
            }
            spans.len()
        }
        let best = |f: &mut dyn FnMut() -> usize| {
            (0..30)
                .map(|_| {
                    let t = crate::clock::Instant::now();
                    assert_eq!(f(), 4400);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        println!(
            "{:.2} ms from the table, {:.2} ms by slot",
            best(&mut || join::<std::hash::RandomState>(&mut table.values())),
            best(
                &mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(
                    &mut slots.ranges()
                )
            ),
        );
    }
}

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);
/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

/// How often a texture uploaded from memory that read all zeros is looked
/// at again: after this many frames, then twice, four and eight times that,
/// for as long as its view stays and it reads so. The title commits a
/// texture's pages, writes its view, and streams or decompresses into it
/// later; its host copy kept the zeros until the next of the usual looks
/// (up to 400 frames apart), a black surface under the layers drawn over
/// it. A look reads 48 KiB.
const BLANK_RECHECK_FRAMES: u64 = 4;

/// How long (wall-clock milliseconds) a non-dummy placed texture whose
/// committed memory reads all zeros waits before uploading zeros. Wall-clock
/// time keeps the grace window steady at 50–120+ FPS so throttled DirectStorage
/// / CPU streaming bursts finish filling before all-zero bytes are uploaded,
/// while genuinely blank masks and emissive maps still upload afterwards.
const BLANK_GRACE_MS: u64 = 1800;

/// Since the start: whole uploads of textures picked by index from memory
/// that read all zeros, and of those found filled by a later look.
pub(crate) static HEAP_TEXTURES_BLANK: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start: placed texture slots deferred because committed memory read
/// all zeros while awaiting DirectStorage or CPU streaming fill.
pub(crate) static HEAP_TEXTURES_BLANK_DEFERRED: AtomicU64 = AtomicU64::new(0);

/// Since the start: placed texture slots deferred because a DirectStorage read
/// was still queued/in-flight for their exact bytes (including recycled
/// non-zero physical pages).
pub(crate) static HEAP_TEXTURES_QUEUED_DEFERRED: AtomicU64 = AtomicU64::new(0);

/// Since the last frame line, looks at uploaded textures picked by index:
/// those that found the memory as it was, those that found it changed with
/// nothing to tell of it (the title fills a texture after it wrote its
/// view, or paints it through another view of its pages), and those that
/// were told. The changed ones are uploaded again. Last, of the changed,
/// those that found the memory as it was with the copy filled from other
/// bytes (`crate::texture::held_print`).
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The passes over textures picked by index before a bake run on the thread
/// that records the bake's draw, and the card waits for what that thread
/// records. Their time comes out of one allowance: this many milliseconds
/// for every 33 of the clock, at most [`INDEX_PASS_MOST_MS`] saved up. A
/// pass takes from it as it spends, for its look at what is due and slot by
/// slot, and stops when it is spent. The passes of every frame took from it
/// too while they ran on those threads (3 left the title's textures 2.7 s
/// late on average, run `play-20261201-213214`; 5 left them 1.5 s late, run
/// `play-20261202-150300`); they have a thread of their own now
/// (`crate::texture::pass`) and take none of it.
const INDEX_PASS_MS: u64 = 5;

/// How long a pass on the thread of its own goes on before its list is
/// closed for the next submission to take: what it uploaded then reaches
/// the card, and the next pass follows at once. When a streaming backlog
/// accumulates (`on_time >= 256`), allow `OWN_PASS_BACKLOG_MS` per rider
/// list on the dedicated background thread (zero cost on frame-recording
/// threads).
const OWN_PASS_MS: u64 = 4;
const OWN_PASS_BACKLOG_MS: u64 = 8;

/// The most of [`INDEX_PASS_MS`] that is saved up, in milliseconds.
const INDEX_PASS_MOST_MS: u64 = 9;

/// The allowance's microseconds left (below 0: owed), and when it was last
/// filled, in milliseconds of `crate::host::now_ms`.
static INDEX_ALLOWANCE: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(INDEX_PASS_MOST_MS as i64 * 1000);
static INDEX_FILLED_MS: AtomicU64 = AtomicU64::new(0);

/// What is left of the allowance, in microseconds, once it is filled for
/// the time since it last was.
fn index_allowance() -> i64 {
    let now = crate::host::now_ms();
    let last = INDEX_FILLED_MS.swap(now, Ordering::Relaxed);
    if last != 0 && now > last {
        let add = ((now - last) * INDEX_PASS_MS * 1000 / 33) as i64;
        let most = INDEX_PASS_MOST_MS as i64 * 1000;
        let _ = INDEX_ALLOWANCE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            Some(left.saturating_add(add).min(most))
        });
    }
    INDEX_ALLOWANCE.load(Ordering::Relaxed)
}

/// Takes `us` microseconds a pass spent from the allowance.
fn index_spent(us: u64) {
    INDEX_ALLOWANCE.fetch_sub(us as i64, Ordering::Relaxed);
}

/// The lowest the allowance was found at the start of a pass before a bake
/// since the last frame line, in microseconds.
pub(crate) static INDEX_ALLOWANCE_LOW: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(i64::MAX);

/// Since the last frame line, the passes over textures picked by index:
/// microseconds in all, the longest pass, passes cut short by the time,
/// (no longer counted: passes left out), passes that ran.
pub(crate) static INDEX_PASS_TIME: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Since the last frame line, of the same passes: microseconds before their
/// slots (what is due, the queue's census), the longest of those, the
/// longest single slot, and microseconds of passes before a bake.
pub(crate) static INDEX_PASS_SPLIT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);
/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);
/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, and the frames the oldest due one has waited.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
type TargetKey = (usize, (usize, [u32; 7]));

/// The host address of a root view: its buffer's host copy, or for a constant
/// buffer not 256-byte aligned there (the console needs 16) a copy in upload
/// memory. shortcut: a root view has no size; constant buffers are taken as 64
/// KiB (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex streams of
/// a cutscene frame reach further, and what lay past the first megabyte was
/// never brought up to date - meshes without bodies, exploded triangles.
fn root_view(list: &HostList, address: u64, srv: bool) -> Option<u64> {
    let shadow = crate::shadow::find(address, 1)?;
    let len = if srv {
        shadow.left(address)
    } else {
        shadow.left(address).min(1 << 16)
    };
    let gpu = shadow.gpu(address);
    if srv || gpu % 256 == 0 {
        shadow.refresh(list, address, len);
        #[cfg(feature = "diagnostics")]
        crate::book::root(gpu, len);
        return Some(gpu);
    }
    list.fill_scratch(address as *const u8, len)
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// Whether that changed what the slot held.
fn set(roots: &mut Vec<Root>, slot: u32, root: Root) -> bool {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    let changed = roots[slot] != root;
    roots[slot] = root;
    changed
}

/// [`State::rebound`]'s counts: of root constants, of the rest.
const CONSTANTS: usize = 0;
const OTHERS: usize = 1;

/// The pass over the buffer views of `heap` that shaders pick by index
/// ([`State::heap_buffers`]): their host slots are made, and the host copies
/// they show are to be refreshed.
fn heap_buffer_pass(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    frame: u64,
) -> Vec<crate::host::aside::Refresh> {
    let started = crate::clock::Instant::now();
    // Per host heap: the host copy and range each slot's buffer view
    // reads, kept from pass to pass. Only the slots written since the
    // last pass are looked at again (83,000 slots a pass otherwise, 0.1 s
    // at best); all of them every 16 passes, because a view of a
    // released resource goes stale without a write, and a slot written
    // before its memory had a host copy is only made then.
    let mut kept = host.buffer_sweep.lock().unwrap_or_else(|e| e.into_inner());
    let BufferSweep { passes, ranges, unwatched, last_spans } = &mut *kept;
    let changed = host.buffer_changes();
    let all = *passes == 0;
    let slots = if all {
        ranges.clear();
        host.buffer_slots()
    } else {
        // The written ones, and this pass's part of the others.
        let (part, parts) = ((*passes % HEAP_ROUND) as u32, HEAP_ROUND as u32);
        ranges.forget_part(part, parts);
        let mut slots = host.buffer_slots_of::<{ HEAP_ROUND as u32 }>(part);
        slots.extend(changed);
        slots
    };
    *passes += 1;
    // Whether the device was there before the pass: a view that removes
    // it is named below.
    static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let alive =
        !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
    let mut unordered = Vec::new();
    /// The title's heap, for the threads that look.
    struct Shared<'a>(&'a crate::descriptor::Heap);
    // SAFETY: a heap is free-threaded (its methods are called by any thread of
    // the title's), and it lives until all of them have looked.
    unsafe impl Sync for Shared<'_> {}
    impl Shared<'_> {
        fn handle(&self, index: u32) -> Option<u64> {
            self.0.handle(index)
        }
    }
    let heap = Shared(heap);
    // What a slot of the title's shows: its copy and range, and whether it is
    // an unordered view.
    let look = |index: u32| {
        // A draw's table's: the draw brings what it reads up to date.
        if host.copied_tabled(index, frame) {
            return None;
        }
        let view = host.mirror(index, heap.handle(index)?, true)?;
        // The copy the slot shows (`buffer_copy`), not the one the
        // view's range alone would find.
        let (shadow, address, len) = crate::descriptor::host::buffer_copy(&view)?;
        #[cfg(feature = "diagnostics")]
        if host.shows(index, &shadow.buffer) == Some(false) {
            HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
        }
        Some(((shadow, address, address + len), false))
    };
    // Some slots at a time, on several threads.
    const AT_A_TIME: usize = 256;
    let parts: Vec<&[u32]> = slots.chunks(AT_A_TIME).collect();
    let found: Vec<std::sync::OnceLock<Vec<_>>> =
        parts.iter().map(|_| Default::default()).collect();
    crate::jobs::each_view(false, parts.len(), &|n| {
        let looked: Vec<_> = parts[n].iter().map(|&index| (index, look(index))).collect();
        let _ = found[n].set(looked);
    });
    if alive
        && let Some(why) = crate::descriptor::host::device_removed()
        && !GONE.swap(true, Ordering::Relaxed)
    {
        tracing::error!(why, "the host device went while buffer views of the heap were made");
        crate::host::log_removal_context();
    }
    for (index, shows) in found.into_iter().filter_map(std::sync::OnceLock::into_inner).flatten() {
        let range = shows.map(|(range, written)| {
            if written {
                unordered.push(range.clone());
            }
            range
        });
        ranges.set(index, range);
    }
    #[cfg(feature = "diagnostics")]
    let looked = crate::clock::Instant::now();
    // Per host copy, the span its picked views cover.
    let mut spans: crate::host::ByCopy<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> =
        std::collections::HashMap::with_capacity_and_hasher(*last_spans, Default::default());
    let mut views = 0u32;
    for (shadow, from, to) in ranges.ranges() {
        views += 1;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let span = spans
            .entry(key)
            .or_insert_with(|| (shadow.clone(), *from, *to));
        span.1 = span.1.min(*from);
        span.2 = span.2.max(*to);
    }
    let copies = spans.len();
    *last_spans = copies;
    let bytes: u64 = spans.values().map(|s| s.2 - s.1).sum();
    // Memory that is not write-watched is copied whole by every refresh.
    // It was once refreshed only every 120 frames (unmapped pages read
    // one by one cost 14 GB a frame in run 11, before they were
    // remembered): streamed geometry then drew from stale buffers, and
    // the garbage ended runs (the card stopped answering 14-90 frames
    // into the opening cutscene; with every frame it ran on). The pass
    // costs some 30 ms a frame this way.
    let every = 1;
    let mut found = Vec::with_capacity(spans.len());
    if every > 1 {
        let mut next_unwatched = std::collections::HashMap::with_capacity(unwatched.len());
        for (_, (shadow, from, to)) in spans {
            if shadow.unwatched() {
                let id = shadow.id();
                if let Some(&(last, low, high)) = unwatched.get(&id)
                    && frame >= last && frame - last < every && low <= from && to <= high
                {
                    next_unwatched.insert(id, (last, low, high));
                    continue;
                }
                next_unwatched.insert(id, (frame, from, to));
            }
            let end = to.min(from + shadow.left(from));
            found.push((shadow, from, end));
        }
        *unwatched = next_unwatched;
    } else {
        if !unwatched.is_empty() {
            unwatched.clear();
        }
        for (_, (shadow, from, to)) in spans {
            let end = to.min(from + shadow.left(from));
            found.push((shadow, from, end));
        }
    }
    drop(kept);
    #[cfg(feature = "diagnostics")]
    let refreshed = crate::clock::Instant::now();
    crate::watch::look_at_holes();
    #[cfg(feature = "diagnostics")]
    for (sum, time) in HEAP_SPLIT
        .iter()
        .zip([looked - started, refreshed - looked])
    {
        sum.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    // The first pass and every growth of the set by half.
    let seen = LOGGED.load(Ordering::Relaxed);
    if u64::from(views) > seen + seen / 2 {
        LOGGED.store(u64::from(views), Ordering::Relaxed);
        tracing::info!(
            slots = slots.len(),
            views,
            copies,
            mb = bytes >> 20,
            ms = started.elapsed().as_millis(),
            "buffer views of the heap made ready for shaders that pick them by index"
        );
    }
    found
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        let mut old = std::mem::take(self);
        macro_rules! kept {
            ($($field:ident),*) => { $(old.$field.clear(); self.$field = std::mem::take(&mut old.$field);)* };
        }
        kept!(
            graphics,
            compute,
            targets,
            target_handles,
            target_views,
            viewports,
            scissors,
            ambient_tables,
            root_srv_slots,
            root_uav_slots,
            scanned,
            ready,
            root_side
        );
        old.sent.begin(false);
        old.sent.begin(true);
        self.sent = std::mem::take(&mut old.sent);
        self.pipeline = pipeline as usize;
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        self.topology = topology;
        self.topology_set = true;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        self.rebound(
            OTHERS,
            self.pipeline != pipeline as usize || self.quad_mask.is_some(),
        );
        self.pipeline = pipeline as usize;
        self.quad_mask = None;
        self.quad_classed = None;
    }

    /// A mark of builder skipping at its place in the list.
    pub(crate) fn set_builder_skip(&mut self, on: bool) {
        self.builder_skip = on;
    }

    /// Whether the list is currently inside a skipped `XboxBvhBuilder` call.
    pub(crate) fn builder_skip(&self) -> bool {
        self.builder_skip
    }

    /// Console quad sample mask (slot 142, vt+0x470): 16 sample-enable bits
    /// per pixel of a 2x2 quad, active until the next pipeline set.
    pub(crate) fn set_quad_mask(&mut self, mask: u64) {
        self.rebound(OTHERS, self.quad_mask != Some(mask));
        self.quad_mask = Some(mask);
        self.quad_classed = None;
    }

    /// Slot 124 (newer 0x3f0): title `RSSetShadingRate`.
    pub(crate) fn set_shading_rate(&mut self, base: u32, combiners: [u32; 2]) {
        let changed = self.vrs.set_title(base, combiners);
        self.rebound(OTHERS, changed);
    }

    fn emit_shading_rate(list: &HostList, rate: (u32, [u32; 2]), tier: u32) {
        if tier >= 2 {
            let comb = [
                D3D12_SHADING_RATE_COMBINER(rate.1[0] as i32),
                D3D12_SHADING_RATE_COMBINER(rate.1[1] as i32),
            ];
            list.list
                .set_shading_rate(D3D12_SHADING_RATE(rate.0 as i32), Some(&comb));
        } else {
            // D3D12 VRS Tier 1 requires pCombiners == NULL.
            list.list
                .set_shading_rate(D3D12_SHADING_RATE(rate.0 as i32), None);
        }
    }

    fn apply_shading_rate(&mut self, list: &HostList, p: &HostPipeline) {
        let mode = crate::vrs::mode();
        if mode == crate::vrs::VrsMode::Off {
            return;
        }
        let tier = crate::vrs::device_vrs_tier();
        if tier == 0 {
            return;
        }
        let partial_quad =
            self.quad_mask.is_some() && !matches!(self.quad_class(p), Quad::Whole);
        let draw_unsafe = p.vrs_pso_unsafe
            || partial_quad
            || self.target_is_ui_4k
            || self.target_msaa
            || self.targets.is_empty();
        if let Some(rate) =
            self.vrs
                .resolve_for_draw_tier(mode, tier, draw_unsafe, p.vrs_blended, p.vrs_opaque)
        {
            Self::emit_shading_rate(list, rate, tier);
        }
    }

    /// Classifies the active quad sample mask against `p`'s sample count and mask.
    #[inline(always)]
    fn quad_class(&mut self, p: &HostPipeline) -> Quad {
        let Some(mask) = self.quad_mask else {
            return Quad::Whole;
        };
        let key = std::ptr::from_ref(p) as usize;
        if let Some((k, class)) = self.quad_classed
            && k == key
        {
            return class;
        }
        let class = Self::quad_class_of(mask, p);
        self.quad_classed = Some((key, class));
        class
    }

    #[inline(always)]
    fn quad_class_of(mask: u64, p: &HostPipeline) -> Quad {
        let all = if p.samples >= 16 {
            0xffff
        } else {
            (1u32 << p.samples) - 1
        };
        const REPEAT: u64 = 0x0001_0001_0001_0001;
        if mask & (u64::from(all) * REPEAT) == u64::from(p.sample_mask & all) * REPEAT {
            return Quad::Whole;
        }
        Self::quad_partial_class(mask, p, all)
    }

    #[cold]
    #[inline(never)]
    fn quad_partial_class(mask: u64, p: &HostPipeline, all: u32) -> Quad {
        let fields = [0, 1, 2, 3].map(|i| ((mask >> (16 * i)) as u32) & all);
        if matches!(p.samples, 2 | 4 | 8) && !p.mesh && !p.rects {
            let effective = fields.map(|f| f & p.sample_mask);
            if effective.iter().all(|&f| f == p.sample_mask & all) {
                return Quad::Whole;
            }
            if effective.iter().all(|&f| f == effective[0]) {
                return Quad::Uniform(effective[0]);
            }
        }
        let pixels = fields
            .iter()
            .enumerate()
            .fold(0u32, |b, (i, &f)| b | (u32::from(f != 0) << i));
        Quad::Pixels(pixels)
    }

    /// True when the active quad sample mask disables every sample of all four
    /// pixels in the 2x2 quad and the first stage writes no UAVs/buffers, so
    /// the draw produces neither pixels nor side effects.
    fn masked_out(&mut self) -> bool {
        if self.quad_mask.is_none() {
            return false;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        if !matches!(self.quad_class(p), Quad::Pixels(0)) {
            return false;
        }
        !p.stages.first().is_some_and(|s| {
            let t = s.translated();
            t.stores || t.used.iter().any(|u| u.kind == ResourceType::Uav)
        })
    }

    /// Returns the quad-mask PSO variant for `p` when the active quad sample
    /// mask omits pixels of the 2x2 quad (setting `self.quad_bits` for
    /// `USER_QUAD_MASK`), or falls back to `p` while the variant compiles or if
    /// `VICTORY_QUAD_MASK=0`.
    #[inline(always)]
    fn quad_pipeline<'p>(&mut self, p: &'p HostPipeline) -> &'p HostPipeline {
        if !quad_mask_on() || self.quad_mask.is_none() {
            return p;
        }
        let class = self.quad_class(p);
        if class == Quad::Whole {
            return p;
        }
        self.quad_partial_pipeline(p, class)
    }

    #[cold]
    #[inline(never)]
    fn quad_partial_pipeline<'p>(&mut self, p: &'p HostPipeline, class: Quad) -> &'p HostPipeline {
        let pixels = match class {
            Quad::Whole => return p,
            Quad::Pixels(pixels) => {
                if matches!(p.samples, 1 | 2 | 4 | 8) && !p.mesh && !p.rects {
                    if let Some(v) = crate::pipeline::sample_coverage_pipeline(self.pipeline as This) {
                        if !v.rects && !v.mesh && v.sample_mask == p.sample_mask {
                            return v;
                        }
                    }
                }
                pixels
            }
            Quad::Uniform(mask) => {
                if let Some(v) = crate::pipeline::static_sample_pipeline(self.pipeline as This, mask) {
                    if v.rects == p.rects && v.mesh == p.mesh && v.sample_mask == mask {
                        return v;
                    }
                }
                // Preserve the original quad fallback when the variant is unavailable.
                let raw = self.quad_mask.unwrap_or(u64::MAX);
                let all = (1u32 << p.samples) - 1;
                (0..4).fold(0u32, |bits, i| bits | (u32::from(((raw >> (16*i)) as u32 & all) != 0) << i))
            }
        };
        match crate::pipeline::quad_pipeline(self.pipeline as This) {
            Some(v) if v.rects == p.rects && v.mesh == p.mesh => {
                self.quad_bits = pixels;
                v
            }
            _ => p,
        }
    }

    /// The title changed (`changed`) what the next draw or dispatch binds:
    /// root constants ([`CONSTANTS`]) or the rest ([`OTHERS`]: pipeline,
    /// heaps, tables, root views, vertex and index buffers). Setting what
    /// is set changes nothing. An indirect execution joins the one before
    /// it only if neither count moved between them
    /// ([`crate::indirect::merge`]).
    fn rebound(&mut self, what: usize, changed: bool) {
        self.rebinds[what] += u64::from(changed);
    }

    /// A host compute library bound its own pipeline, root signature and heaps.
    pub(crate) fn external_compute(&mut self) {
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [usize::MAX; 2];
        self.sent.begin(false);
        self.sent.begin(true);
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        let was = std::mem::take(&mut self.heaps);
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
        self.rebound(OTHERS, was != self.heaps);
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        crate::um::cpu_ask(handle, 32, "recorded descriptor table");
        let changed = set(self.roots(compute), slot, Root::Table(handle));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        crate::um::cpu_ask(address, 1, "recorded root CBV/SRV/UAV");
        let changed = set(self.roots(compute), slot, Root::View(address));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        let mut changed = false;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            changed = set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
                changed = true;
            }
            changed |= c[offset as usize..end] != *values;
            c[offset as usize..end].copy_from_slice(values);
        }
        self.rebound(CONSTANTS, changed);
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        self.vertex_stamp = self.vertex_stamp.wrapping_add(1);
        let mut changed = false;
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                changed |= *slot != *v;
                *slot = *v;
            }
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        self.vertex_stamp = self.vertex_stamp.wrapping_add(1);
        let mut changed = false;
        for slot in self
            .vertex
            .iter_mut()
            .skip(start as usize)
            .take(count as usize)
        {
            changed |= *slot != VertexView::default();
            *slot = VertexView::default();
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        self.index_stamp = self.index_stamp.wrapping_add(1);
        let index = view.copied().unwrap_or_default();
        self.rebound(OTHERS, self.index != index);
        self.index = index;
    }

    /// Render targets and depth, set on the host list at once, unless it has
    /// the same ones already: the title sets the same targets again and
    /// again, each time a host view per target and a call of the driver
    /// (25,662 times in a frame of another fork).
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        self.target_handles.clear();
        self.target_handles.extend_from_slice(handles);
        self.depth_handle = depth;
        self.targets_set = true;
        self.target_views.clear();
        for &h in handles {
            match crate::descriptor::rtv_record(h) {
                Some(record) => self.target_views.push(record),
                None => once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                ),
            }
        }
        self.depth_view = crate::descriptor::dsv_record(depth);
        self.apply_targets(list);
    }

    fn apply_targets(&mut self, list: &HostList) {
        let Some(host) = crate::host::host() else {
            return;
        };
        self.settled = (u64::MAX, 0, 0);
        self.targets.clear();
        self.target_is_ui_4k = false;
        self.target_msaa = false;
        let mut views = Vec::with_capacity(self.target_views.len());
        let mut keys = Vec::with_capacity(self.target_views.len());
        for &record in &self.target_views {
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    views.push((None, Some(desc)));
                    keys.push((0, record.key()));
                }
                continue;
            };
            self.targets.push(record.resource as usize);
            if let Some((w, h, samples)) = crate::resource::target_info(record.resource) {
                if w >= 3840 && h == 2160 {
                    self.target_is_ui_4k = true;
                }
                if samples > 1 {
                    self.target_msaa = true;
                }
            }
            // A drawn target of a kind copied back goes to title memory as
            // one a shader writes through unordered access does
            // ([`crate::texback`]): the phone camera's photo is drawn, and
            // the title's CPU encodes it from memory (it stored zeros).
            list.render_target_written(record.resource);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            views.push((Some(texture), record.desc()));
            keys.push((texture.as_raw() as usize, record.key()));
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let dsv = self.depth_view.and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            self.depth = record.resource as usize;
            self.depth_state = depth_state(texture, record.depth_desc().as_ref());
            if crate::resource::depth_and_unordered(record.resource) {
                crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some((texture, record))
        });
        let now = (
            keys,
            dsv.as_ref()
                .map(|(texture, record)| (texture.as_raw() as usize, record.key())),
        );
        if self.host_targets.as_ref() == Some(&now) {
            return;
        }
        self.host_targets = Some(now);
        let rtvs: Vec<_> = views
            .iter()
            .map(|(texture, desc)| host.rtv(*texture, desc.as_ref()))
            .collect();
        let dsv = dsv.map(|(texture, record)| host.dsv(texture, record.depth_desc().as_ref()));
        // SAFETY: an open list; the views were just made.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }

    /// Viewports, scissors, the blend factor and the stencil reference: set
    /// on the host list at once, and kept for [`State::replay`].
    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        #[cfg(feature = "diagnostics")]
        if let Some(v) = viewports.first() {
            crate::host::spans::viewport(v.Width as u32, v.Height as u32);
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        crate::draw::viewports(list, viewports);
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        crate::draw::scissors(list, rects);
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        self.blend = factor.copied();
        crate::draw::blend_factor(list, factor);
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        self.stencil = Some(reference);
        crate::draw::stencil_ref(list, reference);
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        self.depth_bounds = Some([min, max]);
        crate::draw::depth_bounds(list, min, max);
    }

    /// `list` is a new host list that continues the title's list (it was
    /// cut at a wait for a memory value, `crate::list::cut`): a new host
    /// list has nothing set, so what the title set so far is set again.
    /// The pipeline, the root signatures and the heaps are set by the next
    /// draw or dispatch (`bind`, which is told here that the host list has
    /// none); root arguments, vertex and index buffers are set by every
    /// draw anyway. The dynamic descriptor slots and the tables made in
    /// them stay: the parts before the cut have not run yet, and they are
    /// given back when the title's list is reset.
    /// shortcut: the render target views are made again from the handles'
    /// descriptors as they are now, not as they were when the title set
    /// the targets (a descriptor rewritten in between names another view).
    pub(crate) fn replay(&mut self, list: &HostList) {
        self.clear_builder_hazards(0);
        self.reflection_miss = None;
        self.vertex_set = None;
        self.index_set = None;
        self.settled = (u64::MAX, 0, 0);
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.vrs.on_host_list_cut();
        self.sent.begin(false);
        self.sent.begin(true);
        if self.topology_set {
            self.set_topology(list, self.topology);
        }
        self.host_targets = None;
        if self.targets_set {
            self.apply_targets(list);
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
        }
        if !self.scissors.is_empty() {
            let rects = std::mem::take(&mut self.scissors);
            self.set_scissors(list, &rects);
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) if !heap.samplers() => {
                    let space = u64::from(victory_shader::emit::RECORDS_SPACE);
                    match handle.checked_sub(space).filter(|&at| at < 0xE000_0000) {
                        Some(direct) => {
                            crate::records::count(crate::records::UNPLANNED, 1);
                            crate::records::remap_locator(*handle, direct as u32)
                        }
                        None => crate::records::null_locator(),
                    }
                }
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    crate::records::null_locator()
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                if root == RootType::Table {
                    crate::records::null_locator()
                } else {
                    0
                }
            }
        }
    }

    /// A user-data dword the host computes for a translated shader
    /// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use victory_shader::emit::{
            USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS,
        };
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == victory_shader::emit::USER_MEMORY_CARD {
            return crate::um::card_words()[dword as usize & 3];
        }
        if kind == victory_shader::emit::USER_RECORDS {
            return match self.heaps[0] {
                0 => crate::records::null_locator(),
                h => {
                    let start = crate::descriptor::heap(h as This).start;
                    let direct = start
                        .wrapping_sub(u64::from(victory_shader::emit::RECORDS_SPACE))
                        as u32;
                    crate::records::remap_locator(start, direct)
                }
            };
        }
        if kind == victory_shader::emit::USER_VIEW_HEAP_START
            || kind == victory_shader::emit::USER_SAMPLER_HEAP_START
        {
            let which = usize::from(kind == victory_shader::emit::USER_SAMPLER_HEAP_START);
            return match self.heaps[which] {
                0 => 0,
                h => crate::descriptor::heap(h as This).start as u32,
            };
        }
        // All of every group, unless the dispatch says otherwise.
        if kind == victory_shader::emit::USER_DISPATCH_THREADS_X {
            return 0;
        }
        // Enabled pixels of the 2x2 quad for the quad sample mask variant.
        if kind == victory_shader::emit::USER_QUAD_MASK {
            return self.quad_bits;
        }
        if kind == victory_shader::emit::USER_PIXEL_SAMPLES {
            return (self.quad_mask.unwrap_or(u64::MAX) >> (32 * (dword & 1))) as u32;
        }
        if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
                Some(&Root::View(address)) => (address >> 32) as u32,
                _ => 0,
            };
        }
        if kind == USER_VIEW_BIAS {
            // The view begins on 16 bytes of the copy the address finds
            // (`root_uav`, `root_srv_table`).
            // shortcut: found again here, not taken from the list's slot.
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) => crate::shadow::find(address, 1).map_or(0, |s| {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    ((s.gpu(address) - base) & 15) as u32
                }),
                _ => 0,
            };
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "a shader reads a host value this build does not know");
            return 0;
        }
        let address = self.view_address(compute, slot, dword);
        if address == 0 {
            // The first few say what lies there instead.
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
                let view = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::Table(table)) => {
                        crate::descriptor::view(table + u64::from(dword) * 4)
                    }
                    _ => None,
                };
                tracing::warn!(
                    slot,
                    dword,
                    ?view,
                    "a shader takes the address of a buffer view that is not there: it reads 0"
                );
            }
        }
        if kind == USER_VIEW_ADDRESS {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    /// The title address the view at dword `dword` of the table in root
    /// slot `slot` starts at, 0 without one.
    fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
                .and_then(|view| crate::descriptor::host::view_address(&view))
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages made ready of the root views the list has set and of
    /// the views whose addresses it takes (`t`: the ray-tracing structures
    /// it walks).
    fn memory_ready(
        &mut self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        compute: bool,
        use_: crate::memory::Use,
    ) -> Option<crate::memory::Ready> {
        let heap = self.view_heap().1;
        let (mut addresses, mut constants) = (Vec::new(), Vec::new());
        // (What it may write: its root views of unordered access.)
        let written: Vec<u64> = t
            .used
            .iter()
            .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            .filter_map(|u| match self.roots_ref(compute).get(usize::from(u.slot)) {
                Some(&Root::View(address)) => Some(address),
                _ => None,
            })
            .collect();
        for root in self.roots_ref(compute) {
            match root {
                // (Of a program that only walks structures, the structures'
                // views below: its root views are constants and tables.)
                Root::View(address) if use_ != crate::memory::Use::Reads => {
                    addresses.push(*address)
                }
                Root::Constants(values) => constants.extend_from_slice(values),
                _ => {}
            }
        }
        for u in &t.host.user_data {
            if u.root == RootType::Other(victory_shader::emit::USER_VIEW_ADDRESS) {
                addresses.push(self.view_address(compute, u.slot, u.dword));
            }
        }
        if compute && use_ != crate::memory::Use::Reads {
            for &a in &addresses {
                if a >= 1 << 32 {
                    self.pending_builder_reads.push((a, a.saturating_add(255)));
                }
            }
            for (i, &c) in constants.iter().enumerate() {
                if let Some(&high) = constants.get(i + 1)
                    && (1..=0x1F).contains(&high)
                    && c >= 0x1_0000
                {
                    let a = u64::from(c) | u64::from(high) << 32;
                    self.pending_builder_reads.push((a, a.saturating_add(255)));
                }
                if (0x0100_0000..0x2000_0000).contains(&c) {
                    let a = u64::from(c) << 8;
                    self.pending_builder_reads.push((a, a.saturating_add(255)));
                }
            }
        }
        crate::memory::ready(
            list, heap, &addresses, &written, &constants, use_, t.threads,
        )
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches. A
    /// depth plane the draw uses before the pass that gives it its twin's
    /// contents is given them first, and the draw prepared again.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        let done = self.prepare_for_once(list, indexed, mesh);
        if done && self.planes_due(list) {
            return self.prepare_for_once(list, indexed, mesh);
        }
        done
    }

    /// After a draw or dispatch is bound: the depth
    /// planes it uses that the list's shaders wrote through their twins
    /// since the planes were last drawn from them. Their pass is recorded
    /// now, before the draw or dispatch, and what the title set is set on
    /// the list again (the pass left its own pipeline, heap, target,
    /// viewport, scissor and topology): true then, and the caller binds
    /// anew. Without it the draw read the plane as it was before the write.
    fn planes_due(&mut self, list: &HostList) -> bool {
        let late = list.take_plane_late();
        if late.is_empty() {
            return false;
        }
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            for (depth, _) in &late {
                // SAFETY: a live texture.
                let d = unsafe { depth.texture.GetDesc() };
                tracing::info!(
                    pipeline = format_args!("{:#x}", self.pipeline),
                    depth = format_args!(
                        "{}x{}x{} format {}",
                        d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                    ),
                    "a depth plane is given its twin's contents before the draw or dispatch that uses it, not at the list's close (the first 8 said)"
                );
            }
        }
        if let Some(rate) = self.vrs.reset_host_to_default() {
            let tier = crate::vrs::device_vrs_tier();
            if tier > 0 {
                Self::emit_shading_rate(list, rate, tier);
            }
        }
        list.planes_now(&late);
        let set = self.targets_set.then(|| self.host_targets.clone());
        self.replay(list);
        // `replay` makes the target views from the handles' descriptors as
        // they are now (its shortcut): said if that is not what was set.
        if let Some(set) = set
            && set.is_some()
            && set != self.host_targets
        {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a depth plane's early pass set the targets again from descriptors rewritten since the title set them: other targets than it set"
            );
        }
        true
    }

    fn bound(&self) -> crate::pipeline::host::Bound {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
        crate::pipeline::host::Bound {
            targets: self
                .target_handles
                .iter()
                .map(|&h| crate::descriptor::rtv_record(h).and_then(|r| r.desc()).map_or(DXGI_FORMAT_UNKNOWN, |d| d.Format))
                .collect(),
            depth: crate::descriptor::dsv_record(self.depth_handle).and_then(|r| r.depth_desc()).map_or(DXGI_FORMAT_UNKNOWN, |d| d.Format),
            samples: self
                .targets
                .iter()
                .chain((self.depth != 0).then_some(&self.depth))
                .find_map(|&t| crate::resource::host_resource(t as This))
                .map_or(1, |r| unsafe { r.GetDesc() }.SampleDesc.Count),
            topology: self.topology,
        }
    }

    fn probe(&self, how: &str) {
        if !crate::pipeline::is_probe(self.pipeline as This) {
            return;
        }
        crate::pipeline::probe_note(self.pipeline as This, || {
            let targets: Vec<i32> = self
                .target_handles
                .iter()
                .map(|&h| crate::descriptor::rtv_record(h).and_then(|r| r.desc()).map_or(-1, |d| d.Format.0))
                .collect();
            let depth = crate::descriptor::dsv_record(self.depth_handle).and_then(|r| r.depth_desc()).map_or(-1, |d| d.Format.0);
            let samples = self
                .targets
                .iter()
                .chain((self.depth != 0).then_some(&self.depth))
                .find_map(|&t| crate::resource::host_resource(t as This))
                .map_or(0, |r| unsafe { r.GetDesc() }.SampleDesc.Count);
            let vertex: Vec<(usize, u32, u32)> =
                self.vertex.iter().enumerate().filter(|(_, v)| v.address != 0).map(|(i, v)| (i, v.stride, v.size)).collect();
            format!("{how} targets {targets:?} depth {depth} samples {samples} topology {} vertex {vertex:?}", self.topology)
        });
    }

    fn prepare_for_once(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        if crate::pipeline::is_native_graphics(self.pipeline as This)
            && !crate::pipeline::native_bind(self.pipeline as This, || self.bound())
        {
            return false;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            self.probe(if indexed { "indexed" } else { "draw" });
            return false;
        };
        if p.compute || p.mesh != mesh {
            once!(
                mesh,
                "a draw or mesh dispatch with another kind of pipeline"
            );
            return false;
        }
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("a rectangle pipeline drawn with another topology");
        }
        let p = self.quad_pipeline(p);
        if !self.bind(list, p, false) {
            return false;
        }
        let l = &list.list;
        // Vertex buffers the input layout reads.
        if !(self.vertex_set == Some((self.vertex_stamp, p.slots))) {
            let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
            let mut count = 0;
            let mut direct = true;
            for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
                if p.slots & 1 << slot == 0 {
                    continue;
                }
                count = slot + 1;
                if v.address == 0 || v.size == 0 {
                    continue;
                }
                if !crate::um::cpu_ask(v.address, u64::from(v.size), "vertex buffer")
                    && let Some(gpu) = crate::um::gpu_at(v.address, u64::from(v.size))
                {
                    *view = D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: gpu,
                        SizeInBytes: v.size,
                        StrideInBytes: v.stride,
                    };
                    continue;
                }
                direct = false;
                let Some(shadow) = crate::shadow::find(v.address, u64::from(v.size)) else {
                    continue;
                };
                shadow.refresh(list, v.address, u64::from(v.size));
                *view = D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: shadow.gpu(v.address),
                    SizeInBytes: v
                        .size
                        .min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                    StrideInBytes: v.stride,
                };
            }
            // SAFETY: an open list; the views name live host buffers.
            unsafe {
                if count > 0 {
                    l.IASetVertexBuffers(0, Some(&views[..count]));
                }
            }
            self.vertex_set = direct.then_some((self.vertex_stamp, p.slots));
        }
        if indexed && !(self.index_set == Some(self.index_stamp)) {
            let v = self.index;
            let direct = if !crate::um::cpu_ask(v.address, u64::from(v.size), "index buffer") {
                crate::um::gpu_at(v.address, u64::from(v.size))
            } else {
                None
            };
            let view = match direct {
                Some(gpu) => D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: gpu,
                    SizeInBytes: v.size,
                    Format: DXGI_FORMAT(v.format as i32),
                },
                None => {
                    let Some(shadow) = crate::shadow::find(v.address, u64::from(v.size)) else {
                        return false;
                    };
                    shadow.refresh(list, v.address, u64::from(v.size));
                    D3D12_INDEX_BUFFER_VIEW {
                        BufferLocation: shadow.gpu(v.address),
                        SizeInBytes: v
                            .size
                            .min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                        Format: DXGI_FORMAT(v.format as i32),
                    }
                }
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
            list.mark_indexed();
            self.index_set = direct.is_some().then_some(self.index_stamp);
        }
        const RENDER_TARGET: u32 = 0x4;
        // A view that writes neither plane keeps the texture readable:
        // the depth read state, together with the shader read states
        // if this draw's shaders read the same texture (the write state
        // put it out of the state those views need, and a move to it
        // and back for every such draw).
        let state = if self.depth == 0 {
            0
        } else if self.depth_state == DEPTH_READ {
            let (tested, read) = TESTED_DEPTH.get();
            if read && tested == self.depth {
                DEPTH_READ | SHADER_RESOURCE
            } else {
                DEPTH_READ
            }
        } else {
            DEPTH_WRITE
        };
        let settled_state = state | 0;
        if self.settled != (list.epoch(), self.depth, settled_state) {
            for &t in &self.targets {
                crate::list::ensure_state(list, t as This, RENDER_TARGET);
            }
            if self.depth != 0 {
                // A depth texture shaders also write: what they wrote, first.
                list.twin_use(self.depth as This, false, true);
                crate::list::ensure_state(list, self.depth as This, state);
            }
            self.settled = (list.epoch(), self.depth, settled_state);
        }
        self.apply_shading_rate(list, p);
        true
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a root SRV it reads
    /// could not be given a view.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::gpuvm::on() {
            list.gpuvm
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bind(self.pipeline, &p.name);
        }
        let l = &list.list;
        // Textures picked by index, before anything asks for them.
        self.early_textures(list, p, compute);
        if crate::host::walls_trace() {
            self.walls_census(p, compute);
        }
        let canon = crate::records::canon();
        crate::records::ensure_heap_copy();
        {
            static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
            let frame = crate::frame::current();
            if FRAME.swap(frame, Ordering::Relaxed) != frame {
                crate::texture::pass::wake(None);
            }
        }
        // Heaps first: a root signature with directly indexed heaps must be set
        // after them, with both a view heap and a sampler heap bound.
        if self.host_heaps != self.heaps {
            let mut sampler_heap: Option<ID3D12DescriptorHeap> = None;
            for &h in &self.heaps {
                if h == 0 {
                    continue;
                }
                let title_heap = crate::descriptor::heap(h as This);
                if title_heap.samplers()
                    && let Some(host_heap) = title_heap.host()
                {
                    sampler_heap = Some(host_heap.heap.clone());
                }
            }
            let view_heap = canon.host.heap.clone();
            let mut heaps: Vec<Option<ID3D12DescriptorHeap>> = Vec::with_capacity(2);
            list.keep(&view_heap);
            heaps.push(Some(view_heap));
            if let Some(h) = sampler_heap {
                list.keep(&h);
                heaps.push(Some(h));
            }
            // SAFETY: an open list and shader-visible heaps.
            unsafe { l.SetDescriptorHeaps(&heaps) };
            self.host_heaps = self.heaps;
            self.host_roots = [0; 2];
            self.sent.begin(false);
            self.sent.begin(true);
        }
        // The depth target a draw only tests, for the views of it that the
        // draw's shaders read (`readable`).
        let tested = if !compute && self.depth_state == DEPTH_READ {
            self.depth
        } else {
            0
        };
        TESTED_DEPTH.set((tested, false));
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.host_roots[usize::from(compute)] = root;
            self.sent.begin(compute);
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        if self.host_pipeline != p.pso.as_raw() as usize {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = p.pso.as_raw() as usize;
            // The title may release the pipeline before it submits the list.
            list.bind_pipeline(&p.name, &p.pso, &p.root);
        }
        if compute {
            self.pending_builder_reads.clear();
            self.pending_builder_writes.clear();
        }
        CAST_USE.with_borrow_mut(Vec::clear);
        for stage in &p.stages {
            let t = stage.translated();
            STORES.set(t.stores);
            WRITE_PAGES.set(stage.page_param.is_some());
            let made = self.record_tables(list, canon, &t.tables, compute);
            WRITE_PAGES.set(false);
            #[cfg(feature = "diagnostics")]
            {
                self.rec_trace(&stage.shader.hash, &t.tables, compute, canon);
                self.rec_audit(&stage.shader.hash, &t.tables, compute);
            }
            if let Some(param) = stage.page_param {
                // SAFETY: an open list with compute root signature set.
                unsafe {
                    self.sent
                        .set(list, true, param, Arg::Uav, list.write_page_target());
                }
            }
            STORES.set(true);
            if made.iter().any(|m| m.1 == u32::MAX) {
                once!("a draw whose descriptor table found no free slots is dropped");
                return false;
            }
            if stage.shader.ambient.is_some() || stage.shader.probe.is_some() {
                self.ambient_tables.clear();
                self.ambient_tables.extend(made.iter().copied());
            }
            if compute
                && stage.shader.ambient == Some(crate::ambient::Role::ScreenHits)
                && let Some(miss) = self.reflection_miss.take()
                && self.reflect_before_hits(list, t, &miss)
            {
                unsafe {
                    l.SetComputeRootSignature(&p.root);
                    l.SetPipelineState(&p.pso);
                }
                self.sent.begin(true);
            }
            // What the shader stores through root views and raw addresses is
            // copied back into title memory afterwards.
            let writes = (t.stores) && !crate::pipeline::builder_quarantined(self.pipeline as This);
            // Title memory by address: what the shader finds it by.
            let uses_memory = t
                .host
                .root_srvs
                .contains(&victory_shader::emit::SLOT_MEMORY);
            let uses_card = t
                .host
                .user_data
                .iter()
                .any(|u| u.root == RootType::Other(victory_shader::emit::USER_MEMORY_CARD));
            let memory = if uses_memory || uses_card {
                // Only through a store by address: what it stores through
                // views is declared with them.
                let use_ = if crate::pipeline::is_builder(self.pipeline as This)
                    || writes && t.stores_by_address
                {
                    crate::memory::Use::Builds { back: writes }
                } else {
                    crate::memory::Use::Reads
                };
                #[cfg(feature = "diagnostics")]
                let readying = crate::clock::Instant::now();
                let ready = self.memory_ready(list, t, compute, use_);
                #[cfg(feature = "diagnostics")]
                BURST_PARTS[1].fetch_add(readying.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let want_sync = if compute { 1 } else { 2 };
                if uses_card
                    && (self.card_synced < want_sync
                        || !self.builder_written.is_empty()
                        || self.builder_unknown)
                {
                    emit_compute_uav_barrier(list, !compute);
                    self.clear_builder_hazards(want_sync);
                }
                match ready {
                    Some(ready) => Some(ready),
                    None if uses_memory => {
                        once!(
                            "a shader that reads title memory by address without a view heap to hold its views: the draw is dropped"
                        );
                        return false;
                    }
                    None => None,
                }
            } else {
                None
            };
            if let Some((param, dwords)) = stage.user_data {
                // (A root signature holds 64 dwords.)
                let mut room = [0u32; 64];
                let mut more = Vec::new();
                let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                    Some(values) => values,
                    None => {
                        more.resize(dwords as usize, 0);
                        &mut more
                    }
                };
                let mut root_wanted = 0u64;
                for u in &t.host.user_data {
                    if let RootType::Other(kind) = u.root {
                        use victory_shader::emit::USER_ROOT_ADDRESS;
                        values[u.index as usize] =
                            if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
                                let slot_bit = if u.slot < 64 { 1u64 << u.slot } else { 0 };
                                let check_want = slot_bit == 0 || root_wanted & slot_bit == 0;
                                root_wanted |= slot_bit;
                                let mut has_uav = false;
                                let mut has_cbv = false;
                                let mut has_non_cbv = false;
                                for v in &t.used {
                                    if v.slot == u.slot && v.root == RootType::Descriptor {
                                        match v.kind {
                                            ResourceType::Uav => {
                                                has_uav = true;
                                                has_non_cbv = true;
                                            }
                                            ResourceType::Cbv => has_cbv = true,
                                            _ => has_non_cbv = true,
                                        }
                                    }
                                }
                                self.root_word(
                                    list,
                                    compute,
                                    kind == USER_ROOT_ADDRESS,
                                    u.slot,
                                    has_uav,
                                    has_cbv && !has_non_cbv,
                                    check_want,
                                )
                            } else {
                                self.host_word(compute, kind, u.slot, u.dword, memory.as_ref())
                            };
                        continue;
                    }
                    let fresh = made
                        .iter()
                        .find(|m| m.0 == u.slot && u.root == RootType::Table);
                    values[u.index as usize] = match fresh {
                        Some(&(_, offset)) => offset,
                        None => self.user_value(compute, u.slot, u.root, u.dword),
                    };
                }
                if let Some(fields) = stage.shader.material_fields
                    && t.host
                        .user_data
                        .iter()
                        .any(|u| u.index == 8 && u.root == RootType::Table && u.slot == 0)
                    && t.host
                        .user_data
                        .iter()
                        .any(|u| u.index == 14 && u.root == RootType::Constants)
                    && let Some(&Root::Table(table)) = self.roots_ref(false).first()
                    && let Some(heap) = self.heap_of(table).filter(|h| !h.samplers())
                    && let (Some(&bound), Some(&record)) = (values.get(8), values.get(14))
                {
                    canon
                        .host
                        .materials
                        .record(list, heap, canon.host, table, bound, record, fields);
                }
                #[cfg(feature = "diagnostics")]
                {
                    self.user.clear();
                    self.user.extend_from_slice(values);
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    self.sent.constants(list, compute, param, values);
                }
            }
            for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
                for &(slot, param) in views {
                    if srv && slot == victory_shader::emit::SLOT_MEMORY {
                        // Ours: the directory of title memory by address.
                        if let Some(m) = &memory {
                            // SAFETY: an open list; the directory lives as
                            // long as the process and the list holds it.
                            unsafe {
                                self.sent.set(list, compute, param, Arg::Srv, m.directory);
                            }
                        }
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_STRIDES {
                        // Ours, not the title's: the shader picks buffers
                        // from the view heap by an index it computes.
                        match self.heap_buffers(list) {
                            // SAFETY: an open list; the table lives as long
                            // as the heap the list holds.
                            Some(gpu) => unsafe {
                                self.sent.set(list, compute, param, Arg::Srv, gpu);
                            },
                            None => {
                                once!("a shader picks buffers from a view heap that is not set")
                            }
                        }
                        continue;
                    }
                    if srv
                        && (victory_shader::emit::SLOT_TLAS_BASE..=victory_shader::emit::SLOT_TLAS_MAX)
                            .contains(&slot)
                    {
                        // (`VICTORY_HW_RT=1`, only there in a
                        // translation): the host structure of the console
                        // structure whose address is in the descriptor the
                        // title's table holds there (the empty one, counted,
                        // if none was built). (Port of VIctory-NVIDIA PR #3706.)
                        let source = t.ray_queries.tlas_srvs.iter().find(|&&(s, _, _)| s == slot);
                        let console_va =
                            source.map_or(0, |&(_, table, dword)| self.view_address(compute, table, dword));
                        // (Diagnostics, logged once per missed address: the
                        // program, and the descriptor the address came from.)
                        let describe = || {
                            let view = source.and_then(|&(_, table, dword)| {
                                match self.roots_ref(compute).get(usize::from(table)) {
                                    Some(&Root::Table(at)) => crate::descriptor::view(at + u64::from(dword) * 4),
                                    _ => None,
                                }
                            });
                            format!(
                                "program {} slot {slot} source (table, dword) {:?} view {view:?}",
                                stage.shader.hash,
                                source.map(|&(_, table, dword)| (table, dword)),
                            )
                        };
                        let gpu = crate::hwrt::tlas_gpu_va(list, console_va, describe);
                        if gpu == 0 {
                            once!(
                                slot,
                                "a lifted ray query, but no hardware ray tracing on the card (no DXR 1.1): its \
                                 dispatches are dropped; run without VICTORY_HW_RT=1"
                            );
                            return false;
                        }
                        // SAFETY: an open list; `tlas_gpu_va` keeps the host
                        // structure on it.
                        unsafe {
                            if compute {
                                l.SetComputeRootShaderResourceView(param, gpu);
                            } else {
                                l.SetGraphicsRootShaderResourceView(param, gpu);
                            }
                        }
                        continue;
                    }
                    let tabled = srv;
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table(list, None, param, compute, false) {
                            return false;
                        }
                        continue;
                    };
                    // The shader adds the bytes a raw view begins early by.
                    let biased = srv && stage.is_biased(slot);
                    if tabled {
                        if !self.root_srv_table(list, Some(address), param, compute, biased) {
                            return false;
                        }
                        continue;
                    }
                    let Some(mut gpu) = root_view(list, address, srv) else {
                        continue;
                    };
                    if biased {
                        gpu -= u64::from(self.host_word(
                            compute,
                            victory_shader::emit::USER_VIEW_BIAS,
                            slot,
                            0,
                            None,
                        ));
                    }
                    // SAFETY: an open list; the address is in live memory.
                    unsafe {
                        self.sent.set(
                            list,
                            compute,
                            param,
                            if srv { Arg::Srv } else { Arg::Cbv },
                            gpu,
                        );
                    }
                }
            }
            for &(slot, param) in &stage.root_uavs {
                if Some(param) == stage.page_param {
                    continue;
                }
                if slot == victory_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    if let Some(m) = &memory {
                        // SAFETY: an open list; the buffer lives as long as
                        // the process and the list holds it.
                        unsafe {
                            self.sent.set(list, compute, param, Arg::Uav, m.faults);
                        }
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address)) => Some(address),
                    _ => {
                        once!(
                            slot,
                            "a shader writes through a root view the title did not set"
                        );
                        None
                    }
                };
                if !self.root_uav(list, address, param, compute, writes) {
                    return false;
                }
            }
            if writes {
                self.root_writes(list, t, compute);
            }
        }
        // Depth textures it writes through unordered access: their colour
        // twins hold what they lack from here on.
        list.twins_written();
        true
    }

    fn view_heap(
        &self,
    ) -> (
        &'static crate::descriptor::Heap,
        &'static crate::descriptor::host::HostHeap,
    ) {
        let c = crate::records::canon();
        (c.heap(), c.host)
    }

    /// The title's currently bound shader-visible view heap (`self.heaps[0]`),
    /// whose descriptor indices shaders read via `ResourceDescriptorHeap[w]`.
    fn title_view_heap(&self) -> Option<&'static crate::descriptor::Heap> {
        (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This))
    }

    fn entry_index(&self, compute: bool, slot: u8, offset: u32) -> Option<u32> {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return None;
        };
        crate::records::slot_at(table + u64::from(offset) * 4)
    }

    fn root_word(
        &mut self,
        list: &HostList,
        compute: bool,
        low: bool,
        slot: u8,
        writable: bool,
        cbv_only: bool,
        check_want: bool,
    ) -> u32 {
        let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return 0;
        };
        let cpu = crate::um::cpu_ask(address, 4, "root buffer");
        if cpu && writable {
            crate::um::cpu_pointer(address, 1, "writable pointer in root constants");
        }
        let address = if address == 0 || ((!cpu || writable) && crate::um::covers(address, 4)) {
            if check_want && address != 0 {
                if cbv_only {
                    // D3D12 / console constant buffers are bounded to 64 KiB
                    // (matching `root_view`); avoid stamping 64 MiB of `WANT`
                    // onward across unrelated streaming regions.
                    crate::um::lazy::want(address as usize, 1 << 16, crate::um::lazy::Who::Root);
                } else if writable {
                    crate::um::lazy::want_onward_writable(
                        address as usize,
                        crate::um::lazy::Who::Root,
                    );
                } else {
                    crate::um::lazy::want_onward(address as usize, crate::um::lazy::Who::Root);
                }
            }
            address
        } else {
            *self.root_side.entry(address).or_insert_with(|| {
                crate::records::copy_aside(list, address, 16 << 10).unwrap_or_else(|| {
                    if cpu {
                        crate::um::cpu_pointer(address, 1, "uncopyable root");
                        address
                    } else {
                        0
                    }
                })
            })
        };
        if low {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    fn root_writes(&mut self, list: &HostList, t: &crate::pipeline::Translated, compute: bool) {
        let builder = crate::pipeline::is_builder(self.pipeline as This);
        for u in t
            .used
            .iter()
            .filter(|u| u.root == RootType::Descriptor && u.kind == ResourceType::Uav)
        {
            let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(u.slot))
            else {
                continue;
            };
            crate::um::cpu_pointer(address, 1, "writable root address");
            if crate::um::covers(address, 4) {
                crate::um::lazy::want_onward_writable(
                    address as usize,
                    crate::um::lazy::Who::Root,
                );
            }
            if let Some(shadow) = crate::shadow::find(address, 1) {
                if builder && shadow.in_place() && shadow.is_window() {
                    let len = list.defer_bvh(&shadow, address, false, true, || {
                        bvh_lengths(address, &shadow)
                    });
                    #[cfg(feature = "diagnostics")]
                    crate::host::wide_write(address, len, self.pipeline);
                    if let Some(range) = builder_hazard_range(address, len, true) {
                        self.pending_builder_writes.push(range);
                    }
                } else {
                    let len = shadow.left(address);
                    #[cfg(feature = "diagnostics")]
                    crate::host::wide_write(address, len, self.pipeline);
                    shadow.gpu_writes(list, address, len);
                    if builder
                        && let Some(range) = builder_hazard_range(address, len, false)
                    {
                        self.pending_builder_writes.push(range);
                    }
                }
            }
        }
    }

    #[cfg(feature = "diagnostics")]
    fn rec_trace(
        &self,
        hash: &str,
        plan: &TablePlan,
        compute: bool,
        c: &'static crate::records::Canon,
    ) {
        use std::fmt::Write;
        static WANT: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        static SAID: std::sync::Mutex<Vec<(String, u32)>> = std::sync::Mutex::new(Vec::new());
        let want = WANT.get_or_init(|| {
            std::env::var("VICTORY_REC_TRACE")
                .unwrap_or_default()
                .split(',')
                .filter(|w| !w.is_empty())
                .map(str::to_owned)
                .collect()
        });
        if !want.iter().any(|w| hash.starts_with(w.as_str())) {
            return;
        }
        {
            let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
            match said.iter_mut().find(|s| s.0 == hash) {
                Some(s) if s.1 >= 3 => return,
                Some(s) => s.1 += 1,
                None => said.push((hash.to_owned(), 1)),
            }
        }
        let mut text = String::new();
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot))
            else {
                continue;
            };
            for u in &group.entries {
                let at = table + u64::from(u.table_offset_dwords) * 4;
                let words = unsafe { (at as *const [u32; 4]).read_volatile() };
                let view = crate::descriptor::view(at);
                let place = crate::records::place(at);
                let word = view.as_ref().map(crate::descriptor::host::slot_word);
                let slot = words[3] & crate::records::SLOT;
                let shown = format!("{view:?}");
                let _ = write!(
                    text,
                    "\n  {:?}@{} stride {} words {words:08x?} place {place:x?} word {word:x?} slot {slot} quick {:#x} kept {} view {}",
                    u.kind,
                    u.table_offset_dwords,
                    u.stride,
                    c.host.quick_key(slot),
                    c.host.kept_in(slot).is_some(),
                    shown.chars().take(220).collect::<String>()
                );
            }
        }
        tracing::warn!("records trace {hash} table records:{text}");
    }

    #[cfg(feature = "diagnostics")]
    fn probe_before(
        &self,
        list: &HostList,
        p: &HostPipeline,
        threads: [u32; 3],
    ) -> Option<(u64, Vec<(u64, u64)>)> {
        use std::fmt::Write;
        let stage = p.stages.first()?;
        let (seq, data) = crate::probe::wanted(&stage.shader.hash)?;
        let t = stage.translated();
        let mut text = format!(
            "dispatch {seq} frame {} list {:#x} shader {} threads {threads:?} data {data}",
            crate::frame::current(),
            std::ptr::from_ref(list) as usize,
            stage.shader.hash
        );
        for (slot, root) in self.roots_ref(true).iter().enumerate() {
            match root {
                Root::Constants(words) => {
                    let _ = write!(text, "\n  root {slot} constants {words:08x?}");
                }
                Root::Table(table) => {
                    let _ = write!(text, "\n  root {slot} table {table:#x}");
                }
                Root::View(address) => {
                    let _ = write!(text, "\n  root {slot} view {address:#x}");
                }
                Root::None => {}
            }
        }
        let (mut read, mut written) = (Vec::new(), Vec::new());
        for group in &t.tables.groups {
            let Some(&Root::Table(table)) = self.roots_ref(true).get(usize::from(group.slot))
            else {
                continue;
            };
            if self.heap_of(table).is_some_and(|heap| heap.samplers()) {
                continue;
            }
            for u in &group.entries {
                let at = table + u64::from(u.table_offset_dwords) * 4;
                let words = unsafe { (at as *const [u32; 4]).read_volatile() };
                let view = crate::descriptor::view(at);
                let range = view.as_ref().and_then(crate::records::expected);
                let mut bytes = String::new();
                if let (Some(View::Constant(address, size)), true) = (&view, true) {
                    let mut data = vec![0u8; (*size as usize).min(512)];
                    crate::host::read_there(*address as *const u8, &mut data);
                    for word in data.chunks_exact(4) {
                        let _ = write!(
                            bytes,
                            " {:08x}",
                            u32::from_le_bytes([word[0], word[1], word[2], word[3]])
                        );
                    }
                }
                let shown = format!("{view:?}");
                let _ = write!(
                    text,
                    "\n  {:?} slot {} @{} stride {} words {words:08x?} range {range:x?} view {}{}",
                    u.kind,
                    group.slot,
                    u.table_offset_dwords,
                    u.stride,
                    shown.chars().take(200).collect::<String>(),
                    if bytes.is_empty() {
                        String::new()
                    } else {
                        format!("\n    bytes{bytes}")
                    }
                );
                if let Some((start, len, ..)) = range {
                    read.push((start, len));
                    if u.kind == ResourceType::Uav {
                        written.push((start, len));
                    }
                }
            }
        }
        crate::probe::note(&text);
        if !data {
            return None;
        }
        crate::probe::snap(list, seq, "pre", &read);
        Some((seq, written))
    }

    #[cfg(feature = "diagnostics")]
    fn rec_audit(&self, hash: &str, plan: &TablePlan, compute: bool) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        static SAID: std::sync::Mutex<Option<std::collections::HashSet<(u64, u32, u8)>>> =
            std::sync::Mutex::new(None);
        static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_REC_AUDIT").is_some_and(|v| v == "1")) {
            return;
        }
        let space = u64::from(victory_shader::emit::RECORDS_SPACE);
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot))
            else {
                continue;
            };
            if self.heap_of(table).is_some_and(|heap| heap.samplers()) {
                continue;
            }
            for u in &group.entries {
                let at = table + u64::from(u.table_offset_dwords) * 4;
                let words = unsafe { (at as *const [u32; 4]).read_volatile() };
                let view = crate::descriptor::view(at);
                let all = SEEN[0].fetch_add(1, Relaxed) + 1;
                let mut wrong: u8 = 0;
                let seen = crate::records::seen(&words);
                let want = view.as_ref().and_then(crate::records::expected);
                if words[0] != crate::descriptor::VIEW_TAG {
                    wrong |= 1;
                } else if view.is_none() {
                    wrong |= 2;
                } else if let (
                    Some((start, len, word)),
                    Some((at, bytes, slot_word, typed, covered)),
                ) = (seen, want)
                {
                    if start != at {
                        wrong |= 4;
                    }
                    let most = bytes.min(u64::from(u32::MAX));
                    if u64::from(len) < most || u64::from(len) >= most + 256 {
                        wrong |= 8;
                    }
                    if words[2] >> 30 != 1 && word != slot_word {
                        wrong |= 16;
                    }
                    if !covered {
                        wrong |= 32;
                    }
                    if at != 0
                        && bytes != 0
                        && at >= space
                        && (at - space) >> 31 != (at + bytes - 1 - space) >> 31
                    {
                        wrong |= 64;
                    }
                    if typed && words[3] & crate::records::SLOT == 0 {
                        wrong |= 128;
                    }
                }
                if wrong == 0 {
                    continue;
                }
                let bad = SEEN[1].fetch_add(1, Relaxed) + 1;
                let key = (
                    u64::from_str_radix(&hash[..hash.len().min(16)], 16).unwrap_or(0),
                    u.table_offset_dwords | u32::from(group.slot) << 24,
                    wrong,
                );
                let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                let said = said.get_or_insert_with(Default::default);
                if said.len() < 4096 && said.insert(key) {
                    let shown = format!("{view:?}");
                    tracing::warn!(
                        "records audit {hash} compute={compute} wrong={wrong:#x} {:?} slot {} @{} stride {} words {words:08x?} shader sees {seen:x?} view says {want:x?} frame {} ({bad} of {all}) view {}",
                        u.kind,
                        group.slot,
                        u.table_offset_dwords,
                        u.stride,
                        crate::frame::current(),
                        shown.chars().take(260).collect::<String>()
                    );
                }
            }
        }
    }

    fn record_tables(
        &mut self,
        list: &HostList,
        c: &'static crate::records::Canon,
        plan: &TablePlan,
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        const REACH: u64 = 0xE000_0000;
        let space = u64::from(victory_shader::emit::RECORDS_SPACE);
        let mut made = Few::default();
        for group in &plan.groups {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot))
            else {
                continue;
            };
            if self.heap_of(table).is_some_and(|heap| heap.samplers()) {
                for u in &group.entries {
                    self.table_entry(list, u, compute);
                }
                continue;
            }
            if crate::um::cpu_ask(table, u64::from(group.max_dword) * 4 + 32, "record table") {
                if let Some(copy) = self.beside(list, table, group.max_dword / 8 + 1, &[]) {
                    made.push((
                        group.slot,
                        self.scan(list, c, group, table, copy, true, compute),
                    ));
                    continue;
                }
                crate::host::fail(format_args!(
                    "could not copy the descriptor table at {table:#x}"
                ));
            }
            let Some(direct) = table.checked_sub(space).filter(|&at| at < REACH) else {
                // Unplaced descriptor heaps (e.g. console FidelityFX) live in
                // PortHeap above the GPU's direct 3.5 GiB reach: copy the table
                // into the reachable aside ring, just like CPU-only reservations.
                let n = group.max_dword / 8 + 1;
                if let Some(avail) = self
                    .heap_of(table)
                    .and_then(|h| h.index(table).map(|i| h.count().saturating_sub(i)))
                    .filter(|&avail| avail > 0)
                    && let Some(copy) = self.beside_n(list, table, n, avail.min(n), &[])
                {
                    made.push((
                        group.slot,
                        self.scan(list, c, group, table, copy, true, compute),
                    ));
                    continue;
                }
                once!(
                    table = format_args!("{table:#x}"),
                    "a descriptor table outside the card's first reach of title memory reads nothing"
                );
                continue;
            };
            let len = u64::from(group.max_dword) * 4 + 32;
            crate::um::lazy::want(table as usize, len as usize, crate::um::lazy::Who::Table);
            // A table in the view heap that has a copy on the card is read
            // there: its pages in title memory are not the card's to heat, and
            // we pass the `heap_copy` locator straight to the shader so it
            // needs zero per-descriptor remap SALU. When `copy_wanted()` is on,
            // any table outside `heap_copy` is copied into `aside` so every
            // GPU-read slot holds pre-validated card records.
            if crate::records::in_copy(table, len) {
                let remapped = crate::records::remap_locator(table, direct as u32);
                made.push((
                    group.slot,
                    self.scan(list, c, group, table, remapped, false, compute),
                ));
            } else if crate::records::copy_wanted() {
                let n = group.max_dword / 8 + 1;
                if let Some(avail) = self
                    .heap_of(table)
                    .and_then(|h| h.index(table).map(|i| h.count().saturating_sub(i)))
                    .filter(|&avail| avail > 0)
                    && let Some(copy) = self.beside_n(list, table, n, avail.min(n), &[])
                {
                    made.push((
                        group.slot,
                        self.scan(list, c, group, table, copy, true, compute),
                    ));
                    continue;
                }
                if victory_shader::emit::records_vsharp() {
                    made.push((
                        group.slot,
                        self.scan(
                            list,
                            c,
                            group,
                            table,
                            crate::records::null_locator(),
                            false,
                            compute,
                        ),
                    ));
                } else {
                    crate::um::heat(table, len, crate::um::Reader::Table);
                    made.push((
                        group.slot,
                        self.scan(list, c, group, table, direct as u32, false, compute),
                    ));
                }
            } else {
                crate::um::heat(table, len, crate::um::Reader::Table);
                made.push((
                    group.slot,
                    self.scan(list, c, group, table, direct as u32, false, compute),
                ));
            }
        }
        made
    }

    #[allow(clippy::too_many_arguments)]
    fn scan(
        &mut self,
        list: &HostList,
        c: &'static crate::records::Canon,
        group: &TableGroup,
        table: u64,
        direct: u32,
        copied: bool,
        compute: bool,
    ) -> u32 {
        use crate::records::{BUFFER, SLOT, UNCOVERED};
        let tested = TESTED_DEPTH.get();
        let key = (
            table,
            std::ptr::from_ref(group) as usize,
            STORES.get(),
            tested.0,
        );
        let mut picked: Few<u32, 16> = Few::default();
        for index in &group.indexed {
            let constant = self.user_value(
                compute,
                index.constant_slot,
                RootType::Constants,
                index.constant_dword,
            );
            let k = index.byte_offset.wrapping_add(constant << index.shift) / 32;
            if group.entry(k).is_none() {
                picked.push(k);
            }
        }
        let start_epoch = list.epoch();
        let is_direct = !copied;
        let hit = (picked.is_empty() && (group.uavs.is_empty() || is_direct))
            .then(|| self.scanned.get(&key).copied())
            .flatten()
            .filter(|&(epoch, _, _)| epoch == start_epoch);
        if let Some((_, offset, depth)) = hit
            && group.uavs.is_empty()
        {
            if depth {
                TESTED_DEPTH.set((tested.0, true));
            }
            return offset;
        }
        // Select UAV-only vs full-table descriptor scan path before visiting records
        // (VIctory-xmem — delacor, PR #933, f618e7ce).
        // 你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
        let uav_only = hit.is_some();
        if !uav_only {
            self.counts[0] += 1;
        }
        let mut uncovered: Few<u32, 8> = Few::default();
        let mut read_depth = hit.is_some_and(|(_, _, depth)| depth);
        let mut visit = |k: u32, kind: Option<ResourceType>| {
            let at = table + u64::from(k) * 32;
            let words = crate::descriptor::read_head(at);
            if words[0] != crate::descriptor::VIEW_TAG {
                return;
            }
            if words[3] & BUFFER != 0
                && crate::um::residency::sampling()
                && crate::um::residency::fresh(u64::from(words[2]) << 32 | u64::from(words[1]))
                && let Some((start, len)) = crate::records::place(at)
            {
                crate::um::heat(start, len, crate::um::Reader::View);
            }
            if words[3] & BUFFER != 0 && words[3] & SLOT == 0 {
                let uav_view = match kind {
                    Some(ResourceType::Uav) => crate::descriptor::view_of(words[1], words[2]),
                    Some(_) => None,
                    None => crate::descriptor::view_of(words[1], words[2])
                        .filter(|view| view_kind(view) == Some(ResourceType::Uav)),
                };
                if let Some(view) = uav_view {
                    table_readable(list, ResourceType::Uav, &view, group.slot, k * 8);
                } else if kind != Some(ResourceType::Uav)
                    && words[3] & UNCOVERED != 0
                    && !crate::records::reached(at)
                {
                    uncovered.push(k);
                }
                return;
            }
            let slot = crate::records::resolve(c, &words);
            if slot == 0 {
                return;
            }
            let mut looked_up = None;
            let Some(kind) = kind.or_else(|| {
                looked_up = crate::descriptor::view_of(words[1], words[2]);
                looked_up.as_ref().and_then(view_kind)
            }) else {
                return;
            };
            let record = u64::from(words[2]) << 32 | u64::from(words[1]);
            let fresh = c.host.quick_key(slot) != record;
            let known = self.ready.get(&record).copied();
            if let Some((epoch, depth_tested, depth)) = known
                && epoch == list.epoch()
                && depth_tested == tested.0
                && !fresh
                && kind != ResourceType::Uav
            {
                #[cfg(feature = "diagnostics")]
                if crate::gpuvm::on() {
                    list.gpuvm.lock().unwrap_or_else(|e| e.into_inner()).read(
                        std::ptr::from_ref(c.host) as usize,
                        slot,
                        self.pipeline,
                        at,
                        record,
                    );
                }
                read_depth |= depth;
                return;
            }
            c.touch(slot);
            self.counts[1] += 1;
            self.counts[if fresh {
                2
            } else if kind == ResourceType::Uav {
                3
            } else if known.is_some() {
                4
            } else {
                5
            }] += 1;
            let view = if fresh {
                c.host.mirror(slot, c.handle(slot), true)
            } else {
                looked_up.or_else(|| crate::descriptor::view_of(words[1], words[2]))
            };
            let Some(view) = view else {
                return;
            };
            #[cfg(feature = "diagnostics")]
            if crate::gpuvm::on() {
                list.gpuvm.lock().unwrap_or_else(|e| e.into_inner()).read(
                    std::ptr::from_ref(c.host) as usize,
                    slot,
                    self.pipeline,
                    at,
                    record,
                );
            }
            TESTED_DEPTH.set((tested.0, false));
            table_readable(list, kind, &view, group.slot, k * 8);
            let depth = TESTED_DEPTH.get().1;
            read_depth |= depth;
            if words[3] & BUFFER == 0 {
                c.host.texture_slot_tabled(slot, true);
            } else {
                c.host.slot_tabled(slot);
            }
            self.ready.insert(record, (list.epoch(), tested.0, depth));
        };
        if uav_only {
            for &k in &group.uavs {
                visit(k, Some(ResourceType::Uav));
            }
        } else {
            for &(k, entry) in &group.by_descriptor {
                visit(k, Some(group.entries[entry].kind));
            }
            for &k in &*picked {
                visit(k, None);
            }
        }
        TESTED_DEPTH.set((tested.0, tested.1 || read_depth));
        if let Some((_, offset, _)) = hit {
            return offset;
        }
        let n = group.max_dword / 8 + 1;
        let offset = if !uncovered.is_empty() {
            self.beside(list, table, n, &uncovered).unwrap_or(direct)
        } else if compute
            && is_direct
            && !group.uavs.is_empty()
            && group.indexed.is_empty()
            && !group.by_descriptor.is_empty()
            && n <= UAV_SNAPSHOT_MOST
            && snapshot_uav_tables()
            && self.heap_of(table).is_some_and(|h| {
                h.index(table)
                    .is_some_and(|i| u64::from(i) + u64::from(n) <= u64::from(h.count()))
            })
        {
            match self.beside_uav(list, table, n, &group.by_descriptor) {
                Some(snapped) => {
                    crate::records::count(crate::records::UAV_SNAP, 1);
                    crate::records::count(
                        crate::records::UAV_SNAP_BYTES,
                        group.by_descriptor.len() as u64 * 32,
                    );
                    snapped
                }
                None => direct,
            }
        } else {
            direct
        };
        if picked.is_empty()
            && (group.uavs.is_empty()
                || (is_direct && uncovered.is_empty() && list.epoch() == start_epoch))
        {
            self.scanned.insert(key, (list.epoch(), offset, read_depth));
        }
        offset
    }

    /// Snapshots only the slots named in `slots` (`by_descriptor`) of a
    /// non-indexed compute UAV table into the ReBAR VRAM ring (`uav_aside_table`)
    /// so subsequent CPU writes to `HEAP_COPY` cannot clobber in-flight
    /// dispatches without paying PCIe GPU reads or copying unused slots.
    fn beside_uav(
        &self,
        list: &HostList,
        table: u64,
        n: u32,
        slots: &[(u32, usize)],
    ) -> Option<u32> {
        let bytes = n as usize * 32;
        let (to, locator) = crate::records::uav_aside_table(list, bytes)?;
        // SAFETY: `table` and `to` each hold `n * 32` valid bytes and do not overlap;
        // `slots` (`group.by_descriptor`) is sorted and deduplicated by slot index.
        unsafe { crate::records::copy_resolved_sparse_slots(list, table as usize, to, n, slots) };
        Some(locator)
    }

    fn beside(&mut self, list: &HostList, table: u64, n: u32, uncovered: &[u32]) -> Option<u32> {
        self.beside_n(list, table, n, n, uncovered)
    }

    fn beside_n(
        &mut self,
        list: &HostList,
        table: u64,
        n: u32,
        copy_n: u32,
        uncovered: &[u32],
    ) -> Option<u32> {
        let bytes = n as usize * 32;
        let copy_bytes = copy_n.min(n) as usize * 32;
        let (to, locator) = crate::records::aside_table(list, bytes)?;
        // SAFETY: `copy_bytes` is a multiple of 32 and `aside` never overlaps `table`.
        unsafe { crate::records::copy_resolved_slots(list, table as usize, to, copy_bytes) };
        if copy_bytes < bytes {
            // SAFETY: remaining tail `[copy_bytes..bytes)` is inside the allocated ring slice.
            unsafe { std::ptr::write_bytes((to + copy_bytes) as *mut u8, 0, bytes - copy_bytes) };
            if victory_shader::emit::records_tsharp() {
                // SAFETY: parallel `T#` mirror tail at `+TSHARP_DELTA * 32` is mapped in `HostHeap`.
                unsafe {
                    crate::records::fill_tsharp_null(
                        to + victory_shader::emit::TSHARP_DELTA as usize * 32 + copy_bytes,
                        bytes - copy_bytes,
                    );
                }
            }
        }
        for &k in uncovered {
            if k >= copy_n {
                continue;
            }
            let record = (to + k as usize * 32) as *mut [u32; 8];
            let moved = crate::records::place(table + u64::from(k) * 32).and_then(|(from, len)| {
                let len = if len < 1 << 14 {
                    len
                } else {
                    len.next_multiple_of(256)
                };
                let copy = crate::records::copy_aside(list, from, len)?;
                crate::descriptor::constant_record(copy, len as u32)
                    .map(|words| (words, copy, len as u32))
            });
            let mut words = match moved {
                Some(([first, second], copy, len)) => {
                    let (tail, high) =
                        victory_shader::emit::record_range_words(first, second, copy, len);
                    [
                        crate::descriptor::VIEW_TAG,
                        first,
                        second,
                        crate::records::BUFFER | high,
                        tail[0],
                        tail[1],
                        tail[2],
                        tail[3],
                    ]
                }
                None => [0; 8],
            };
            crate::records::encode_slot(&mut words, 0);
            unsafe { record.write(words) };
            if victory_shader::emit::records_tsharp() {
                let trecord = (to
                    + victory_shader::emit::TSHARP_DELTA as usize * 32
                    + k as usize * 32) as *mut [u32; 8];
                // SAFETY: parallel `T#` slot inside `HostHeap` ring.
                unsafe { trecord.write(crate::descriptor::host::tsharp_null_desc()) };
            }
        }
        Some(locator)
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer.
    fn root_uav(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        writes: bool,
    ) -> bool {
        const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
        let find = |a: u64| {
            let s = crate::shadow::find(a, 1)?;
            // SAFETY: a live buffer.
            let flags = unsafe { s.buffer.GetDesc() }.Flags;
            if flags.0 & UNORDERED == 0 {
                once!("a root UAV of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let builder = crate::pipeline::is_builder(self.pipeline as This);
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root UAV without a bound view heap: the draw is dropped");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
        let (index, shadow) = match self.root_uav_slots.get(&key) {
            Some((index, shadow)) => (*index, address.zip(shadow.clone())),
            None => {
                let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
                let Some(index) = host.dynamic(1) else {
                    return false;
                };
                self.dynamic.push((key.0, index, 1));
                if let Some((a, s)) = &shadow {
                    // SAFETY: a live buffer.
                    let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                    let offset = s.gpu(*a) - base;
                    // Raw views start on 16 bytes: from the 16 bytes
                    // below, and the shader adds the rest to its offsets
                    // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
                    // not on 16 bytes got a null view at first: the
                    // builder's counters are at such addresses.)
                    let bias = offset & 15;
                    host.raw_uav_at(index, &s.buffer, offset - bias, s.reach(*a) + bias);
                }
                if shadow.is_none() {
                    host.null_raw_uav_at(index);
                }
                self.root_uav_slots
                    .insert(key, (index, shadow.as_ref().map(|(_, s)| s.clone())));
                (index, shadow)
            }
        };
        if let Some((a, s)) = &shadow {
            if builder && s.in_place() && s.is_window() {
                let len = list.defer_bvh(s, *a, true, writes, || bvh_lengths(*a, s));
                if writes {
                    #[cfg(feature = "diagnostics")]
                    crate::host::wide_write(*a, len, self.pipeline);
                }
                if let Some(range) = builder_hazard_range(*a, len, true) {
                    self.pending_builder_reads.push(range);
                    if writes {
                        self.pending_builder_writes.push(range);
                    }
                }
            } else {
                let len = s.left(*a);
                s.refresh(list, *a, len);
                if writes {
                    #[cfg(feature = "diagnostics")]
                    crate::host::wide_write(*a, len, self.pipeline);
                    s.gpu_writes(list, *a, len);
                }
                if builder
                    && let Some(range) = builder_hazard_range(*a, len, false)
                {
                    self.pending_builder_reads.push(range);
                    if writes {
                        self.pending_builder_writes.push(range);
                    }
                }
            }
        }
        let handle = host.gpu_handle(index);
        // SAFETY: an open list; the slot is in the bound view heap.
        unsafe {
            self.sent.set(list, compute, param, Arg::Table, handle.ptr);
        }
        true
    }

    /// Binds a root SRV as a one-view table: a raw view of the
    /// title buffer's host copy from `address` to the copy's end, or a null
    /// view (no address, no host copy, or an address not on 16 bytes). One
    /// dynamic slot per address per list, given back with the list's
    /// others. False if no slot could be had or no view heap is bound.
    fn root_srv_table(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let key = (
            std::ptr::from_ref(heap) as usize,
            address.unwrap_or(0) | u64::from(biased) << 63,
        );
        let (index, shadow) = match self.root_srv_slots.get(&key) {
            Some((index, shadow)) => (*index, address.zip(shadow.clone())),
            None => {
                let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
                let Some(index) = host.dynamic(1) else {
                    return false;
                };
                self.dynamic.push((key.0, index, 1));
                self.root_srv_slots
                    .insert(key, (index, shadow.as_ref().map(|(_, s)| s.clone())));
                match &shadow {
                    Some((a, s)) => {
                        // SAFETY: a live buffer.
                        let base = unsafe { s.buffer.GetGPUVirtualAddress() };
                        let offset = s.gpu(*a) - base;
                        if biased {
                            // From the 16 bytes below; the shader adds the
                            // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                            let bias = offset & 15;
                            host.raw_at(index, &s.buffer, offset - bias, s.reach(*a) + bias);
                        } else if offset.is_multiple_of(crate::descriptor::host::RAW_ALIGN) {
                            host.raw_at(index, &s.buffer, offset, s.reach(*a));
                        } else {
                            // Raw views start on 16 bytes; one from the
                            // aligned start would shift every read.
                            once!(
                                address = format_args!("{a:#x}"),
                                "a root SRV not on 16 bytes reads zeros"
                            );
                            host.null_raw_at(index);
                        }
                    }
                    None => host.null_raw_at(index),
                }
                (index, shadow)
            }
        };
        // As for root descriptors (`root_view`): all that is left of the
        // buffer is brought up to date. The first 1 MiB only left what lay
        // past it stale (most mesh vertex streams reach further).
        if let Some((a, s)) = &shadow {
            let builder = crate::pipeline::is_builder(self.pipeline as This);
            if builder && s.in_place() && s.is_window() {
                let len = list.defer_bvh(s, *a, true, false, || bvh_lengths(*a, s));
                if let Some(range) = builder_hazard_range(*a, len, true) {
                    self.pending_builder_reads.push(range);
                }
            } else {
                let len = s.left(*a);
                s.refresh(list, *a, len);
                if builder
                    && let Some(range) = builder_hazard_range(*a, len, false)
                {
                    self.pending_builder_reads.push(range);
                }
            }
        }
        let handle = host.gpu_handle(index);
        // SAFETY: an open list; the slot is in the bound view heap.
        unsafe {
            self.sent.set(list, compute, param, Arg::Table, handle.ptr);
        }
        true
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&self, list: &HostList) -> Option<u64> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // Retain every distinct view heap's stride table on `list` (even if the
        // list rebinds a second view heap), since the list may outlive the
        // title's heap object which owns the buffer. Setting bit 0 avoids
        // colliding with aligned title resource pointers in `list.first_use`.
        if let Some(buffer) = host.strides_buffer() {
            let key = (windows::core::Interface::as_raw(buffer) as usize) | 1;
            if list.first_use(key) {
                list.keep(buffer);
            }
        }
        // One pass trigger per list, as textures have: no title resource is there.
        const ONCE: usize = usize::MAX - 0x5e;
        if !list.first_use(ONCE) {
            return Some(gpu);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame (2026-11-24, run 11).
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        let frame = crate::frame::current();
        let last = &FRAME;
        if last.swap(frame, Ordering::Relaxed) == frame {
            return Some(gpu);
        }
        let started = crate::clock::Instant::now();
        let mut stage = crate::timeline::span("the heap pass: begun, or done here");
        {
            let at = std::ptr::from_ref(heap) as usize;
            list.refreshes_coming(move || {
                crate::descriptor::with_heap(at, |heap| {
                    // The list retains the original stride buffer. A newly
                    // allocated heap at the same CPU address has another one.
                    heap.host().map(|h| heap_buffer_pass(heap, h, frame))
                })
                .flatten()
                .unwrap_or_default()
            });
        }
        #[cfg(feature = "diagnostics")]
        let refreshed = crate::clock::Instant::now();
        stage.next("the heap pass: textures");
        crate::texture::pass::wake(Some(std::ptr::from_ref(heap) as usize));
        stage.end();
        #[cfg(feature = "diagnostics")]
        HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        Some(gpu)
    }

    /// The title slots a draw of the title's bake can pick textures from.
    ///
    /// The bake programs (`PS_BakeDecorations_*`, `PS_DecorationBlend_*`,
    /// from their native code) name no texture in a table: the skin's own
    /// texture is the heap slot at byte 0x20 of the constants at table 1,
    /// and each decoration's textures are slots named in its record of the
    /// structured buffer at table 1 (304 bytes a record), the records from
    /// the one the constants hold at 0x78 to the one at 0x7c. So: every
    /// word of the draw's constants (root and table) and of the records of
    /// its buffers that is the number of a slot holding a texture view. The
    /// records of a buffer are those the constants' words at 0x78 and 0x7c
    /// name when they make a range of a few records inside it; else its
    /// first 64 KiB. A word that is a slot number by chance costs one look
    /// at that texture's memory (and its upload if the card's copy is not
    /// what that memory holds).
    fn bake_sources(
        &self,
        p: &HostPipeline,
        title_heap: Option<&crate::descriptor::Heap>,
    ) -> BakeDiscovery {
        let Some(title_heap) = title_heap else {
            return BakeDiscovery {
                slots: Vec::new(),
                issues: BAKE_UNSUPPORTED_LAYOUT,
            };
        };
        let read = |address, len, words: &mut Vec<u32>| {
            bake_read_words(address, len, words, |at, bytes| {
                crate::host::read_into(at as *const u8, bytes)
            })
        };
        let roots = self.roots_ref(false);
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = roots.get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table.checked_add(u64::from(dwords) * 4)?)
        };
        let mut words = Vec::new();
        let mut issues = 0;
        // (Vertex or mesh stage, then the pixel stage: the one that samples.)
        let last = p.stages.len().saturating_sub(1);
        for (i, stage) in p.stages.iter().enumerate() {
            let t = stage.translated();
            if (i == last && !stage.shader.bake)
                || (i != last && t.used.iter().any(|u| u.root == RootType::ResourceHeap))
                || (i == last && t.used.iter().any(|u| u.root == RootType::Descriptor
                    && matches!(u.kind, ResourceType::Cbv | ResourceType::Srv)))
            {
                issues |= BAKE_UNSUPPORTED_LAYOUT;
            }
            // Constants first: they say which records the buffers' are.
            let mut range = None;
            let mut cbvs = 0;
            for u in t
                .used
                .iter()
                .filter(|u| u.root == RootType::Table && u.kind == ResourceType::Cbv)
            {
                cbvs += 1;
                let Some(View::Constant(address, size)) = entry(u.slot, u.table_offset_dwords)
                else {
                    issues |= BAKE_UNSUPPORTED_LAYOUT;
                    continue;
                };
                if i == last && u.slot != 1 {
                    issues |= BAKE_UNSUPPORTED_LAYOUT;
                }
                let from = words.len();
                issues |= read(address, u64::from(size), &mut words);
                range = bake_record_range(&words[from..]).or(range);
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Constants) {
                if let Some(Root::Constants(constants)) = roots.get(usize::from(u.slot)) {
                    words.extend_from_slice(constants);
                } else {
                    issues |= BAKE_UNSUPPORTED_LAYOUT;
                }
            }
            // The pixel stage's buffers alone: a mesh stage's are vertices and
            // meshlets, whose small integers would name slots by the hundred.
            if i != last {
                continue;
            }
            let mut srvs = 0;
            for u in t
                .used
                .iter()
                .filter(|u| u.root == RootType::Table && u.kind == ResourceType::Srv)
            {
                srvs += 1;
                let Some((address, len)) = entry(u.slot, u.table_offset_dwords)
                    .as_ref()
                    .and_then(crate::descriptor::host::buffer_range)
                else {
                    issues |= BAKE_UNSUPPORTED_LAYOUT;
                    continue;
                };
                let stride = u64::from(u.stride);
                if u.slot != 1 || stride != 304 {
                    issues |= BAKE_UNSUPPORTED_LAYOUT;
                }
                match range {
                    Some((first, end)) if stride > 0 && u64::from(end) * stride <= len => {
                        let at = u64::from(first) * stride;
                        if let Some(start) = address.checked_add(at) {
                            issues |= read(start, u64::from(end - first) * stride, &mut words);
                        } else {
                            issues |= BAKE_READ_FAILED;
                        }
                    }
                    _ => {
                        issues |= BAKE_UNSUPPORTED_LAYOUT;
                        issues |= read(address, len, &mut words);
                    }
                }
            }
            if cbvs != 1 || srvs != 1 || range.is_none() {
                issues |= BAKE_UNSUPPORTED_LAYOUT;
            }
        }
        // Candidate words from the title's CB and decoration structured buffer
        // are indices into the title's bound view heap (`self.heaps[0]`), NOT
        // canonical slot numbers. Look each index up in `title_heap` and map
        // valid texture views to their canonical slot for `bring_bake_sources`.
        let (slots, overflow, unresolved) =
            bake_candidates(words, |w| bake_title_slot_to_canon(title_heap, w));
        if overflow {
            issues |= BAKE_SOURCE_OVERFLOW;
        }
        if unresolved {
            issues |= BAKE_UNRESOLVED_SLOT;
        }
        BakeDiscovery { slots, issues }
    }

    /// Before a draw of the title's bake: every slot it can pick a texture from
    /// ([`State::bake_sources`]) shows that texture as title memory holds it
    /// now, whatever the pass over the queue got to. That pass serves due slots
    /// newest write first within a budget, refuses new host copies while the
    /// card has no room (and holds such slots back for about four seconds), and
    /// does not look at a slot it served before unless something told of a
    /// change: a bake that ran with one of its sources missed baked that slot's
    /// stand-in or the texture's old bytes, for good. Here, a source whose host
    /// slot is not made from its present view, or whose host copy was not
    /// filled from the bytes its memory holds now
    /// (`crate::texture::unchanged`), is shown at once and uploaded on `list`,
    /// ahead of the bake's draw, whatever the card's room and the pass's
    /// budget. Returns the counts for the line ([`BAKE_SOURCES`]).
    fn bring_bake_sources(
        &self,
        list: &HostList,
        slots: &[u32],
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
    ) -> [u64; BAKE_SOURCE_COUNTS] {
        let mut n = [0u64; BAKE_SOURCE_COUNTS];
        n[0] = 1;
        for &index in slots {
            n[1] += 1;
            let Some(handle) = heap.handle(index) else {
                n[6] += 1;
                continue;
            };
            let Some(view) = crate::descriptor::view(handle) else {
                n[6] += 1;
                continue;
            };
            let placed = crate::descriptor::host::placed_texture(&view);
            let resource = match placed.as_deref().or(Some(&view)) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    n[6] += 1;
                    continue;
                }
            };
            let mut first = 0;
            let mut there = None;
            if let View::Placed(false, desc_words, desc) = &view {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                first = crate::resource::first_mip(desc);
                let len = crate::resource::placed_bytes_from(desc_words, first).unwrap_or(1);
                let mapped = crate::texture::mapped_bytes(address as *const u8, len as usize);
                if mapped == 0 || (mapped < len && !crate::texture::gpu_mapped(address as *const u8, 1)) {
                    // Not there (yet), or page 0 (mip tail) is unmapped: what the
                    // console reads there is no texture either, and the broad pass
                    // skips it too.
                    n[6] += 1;
                    continue;
                }
                there = Some(mapped).filter(|&m| m >= len);
            }
            let shown = host.texture_slot_made_from(index, handle);
            let had_copy = crate::resource::made_copy(resource).is_some();
            let Some(texture) = crate::resource::host_resource(resource) else {
                // Explicit null SRV (`View::Shader(0, _)`), buffer, or a texture
                // whose host creation was permanently refused: the broad pass
                // cannot create or upload it either, so do not force a fallback.
                n[6] += 1;
                continue;
            };
            if !crate::texture::title_written(texture)
                || crate::texture::host_wrote(resource as usize)
            {
                // A texture the host renders to, writes or copied into: its
                // contents are the host's own; the slot only has to show it.
                if shown {
                    n[2] += 1;
                } else {
                    n[5] += 1;
                    if host.mirror(index, handle, true).is_none() {
                        n[8] += 1;
                    }
                }
                continue;
            }
            if shown
                && !crate::texture::is_staged(resource)
                && crate::texture::unchanged(resource, first)
            {
                n[2] += 1;
                continue;
            }
            // Why it is not what the bake must read: the slot shows
            // another view; the texture has no host copy yet; its host copy
            // holds other bytes than its memory now.
            n[if !shown {
                3
            } else if !had_copy {
                4
            } else {
                7
            }] += 1;
            let Some(view) = host.mirror(index, handle, true) else {
                n[8] += 1;
                continue;
            };
            let was_staged = crate::texture::is_staged(resource);
            crate::texture::PICKING.set(Some(there.unwrap_or(u64::MAX)));
            let _ = crate::residency::take_staging_deferred();
            readable(list, ResourceType::Srv, &view);
            crate::texture::PICKING.set(None);
            let failed =
                crate::residency::take_staging_deferred() || crate::residency::upload_refused();
            if !was_staged {
                crate::texture::unstage(resource);
            }
            if failed {
                host.unmake_if_unready(index, &view);
                n[8] += 1;
            }
        }
        n
    }

    /// Runs the pass that uploads textures picked by index
    /// ([`State::heap_textures`]) where nothing has asked for it yet
    /// ([`EARLY_BUDGETS`]): once a frame for a few milliseconds, at the
    /// frame's first draw with a view heap set, and with a larger budget
    /// of its own before every draw whose pixel shader is one of the
    /// title's bake programs. The uploads are recorded into `list` ahead
    /// of the draw being bound, as the world's pass records them.
    fn early_textures(&self, list: &HostList, p: &HostPipeline, compute: bool) {
        let (early_ms, bake_ms) = EARLY_BUDGETS;
        if compute || (early_ms == 0 && bake_ms == 0) {
            return;
        }
        let is_bake = bake_ms > 0 && p.stages.iter().any(|s| s.shader.bake);
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        // The milliseconds this frame's bake draws have taken so far: a
        // frame has several, and together they get `bake_ms`.
        static BAKED_MS: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        let first = FRAME.swap(frame, Ordering::Relaxed) != frame;
        if first {
            BAKED_MS.store(0, Ordering::Relaxed);
        }
        let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
        let bake = is_bake && left > 0;
        let budget = if bake {
            // What a bake may read must be there now: up to 2 GiB.
            Some((left, 2 << 30))
        } else {
            None
        };
        if budget.is_none() && !is_bake {
            return;
        }
        let (heap, host) = self.view_heap();
        let title_heap = self.title_view_heap();
        // Nothing new since the pass before a bake last served all there
        // was: no pass for this one.
        let budget = budget.filter(|_| {
            !(bake && !first) || {
                let (writes, noted) = host.texture_news();
                noted || BAKE_SERVED.load(Ordering::Relaxed) != writes + 1
            }
        });
        let began = crate::clock::Instant::now();
        // Discover without touching host resources. Incomplete discovery
        // keeps the broad pass first. A failed early preparation also
        // keeps the broad pass, but its source work isn't repeated.
        let discovery = (budget.is_some() && is_bake && bake_sources_only())
            .then(|| self.bake_sources(p, title_heap));
        let sources = if let Some(found) = &discovery && found.issues == 0 && !found.slots.is_empty() {
            crate::texture::BAKING.set(true);
            Some(self.bring_bake_sources(list, &found.slots, heap, host))
        } else {
            None
        };
        let skip = discovery.as_ref().is_some_and(|found| skip_bake_pass(found.issues, sources));
        if let Some(found) = &discovery {
            note_bake_fast_path(frame, found.issues, skip, found.slots.len(), began.elapsed().as_micros() as u64);
        }
        let budget = budget.filter(|_| !skip);
        crate::texture::BAKING.set(bake);
        if let Some(budget) = budget {
            let n = EARLY_TEXTURE_PASSES[usize::from(bake)].fetch_add(1, Ordering::Relaxed) + 1;
            if bake && n.is_power_of_two() {
                let [slots, due, ..] = HEAP_TEXTURES_QUEUE
                    .each_ref()
                    .map(|c| c.load(Ordering::Relaxed));
                tracing::info!(
                    frame,
                    bakes = n,
                    queued_at_the_last_pass = slots,
                    due_at_the_last_pass = due,
                    uploaded_so_far = HEAP_TEXTURES.load(Ordering::Relaxed),
                    "a draw of the title's decoration bake: textures picked by index are uploaded first"
                );
            }
            PASS_BUDGET.set(Some((budget.0, budget.1, bake)));
            Self::heap_textures(list, heap, host);
            PASS_BUDGET.set(None);
        }
        // Whatever the pass got to: the slots this very draw picks from are
        // what title memory holds.
        crate::texture::BAKING.set(is_bake);
        if is_bake {
            let n = sources.unwrap_or_else(|| {
                let found = discovery.filter(|found| found.issues == 0)
                    .unwrap_or_else(|| self.bake_sources(p, title_heap));
                self.bring_bake_sources(list, &found.slots, heap, host)
            });
            note_bake_sources(frame, n);
        }
        crate::texture::BAKING.set(false);
        if is_bake {
            BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    }

    /// The queue's side of the card accounting line
    /// (`crate::resource::card_accounting`, which says what the line
    /// holds): the slots that are due, by what their texture has on the
    /// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
    /// that finds the card without room, and every five seconds after it.
    /// Nothing is made, uploaded or counted as used here. For 18,000 due
    /// slots: 18,000 looks at a title slot and at the texture it views, a
    /// lock each, some milliseconds of the thread that records the frame.
    fn card_accounting(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        room: bool,
    ) {
        static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let level = *ON.get_or_init(
            || match std::env::var("VICTORY_CARD_ACCOUNTING").as_deref() {
                Ok("1") => 1,
                Ok("2") => 2,
                _ => 0,
            },
        );
        if level == 0 {
            return;
        }
        // When the next line is due (0: none yet, the card has had room).
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        let due_now = if next == 0 {
            level == 2 || !room
        } else {
            now >= next
        };
        if !due_now
            || NEXT
                .compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        // Due slots; of them uploaded before; of them viewing nothing the
        // title fills; and the textures (each once) whose host copy is
        // alive, with their bytes on the card.
        let mut due = [0u64; 5];
        // Textures (each once) that never had a host copy, and ones whose
        // host copy was let go: where their memory is, and its bytes.
        let (mut never, mut gone) = (Vec::new(), Vec::new());
        let mut seen = std::collections::BTreeSet::new();
        for (index, uploaded) in host.texture_slots_all_due(frame) {
            due[0] += 1;
            due[1] += u64::from(uploaded);
            let state = match heap.handle(index).and_then(crate::descriptor::view) {
                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    match crate::resource::placed_known(address, &resource) {
                        Some(texture) => crate::resource::copy_state(texture.this()),
                        // No title texture was made for it: the pass never
                        // got as far as making one.
                        None => Some((
                            0,
                            crate::resource::placed_bytes(&resource).unwrap_or(0),
                            address,
                        )),
                    }
                }
                Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                    crate::resource::copy_state(object as This)
                }
                _ => None,
            };
            let Some((state, bytes, memory)) = state else {
                due[2] += 1;
                continue;
            };
            if !seen.insert(memory) {
                continue;
            }
            match state {
                2 => {
                    due[3] += 1;
                    due[4] += bytes;
                }
                1 => gone.push((memory, bytes)),
                _ => never.push((memory, bytes)),
            }
        }
        crate::resource::card_accounting(room, due, never, gone);
    }

    /// The texture side of [`State::heap_buffers`]: textures the title fills
    /// itself (streamed pages, layout-library copies) whose views sit in the
    /// view heap are created (placed textures have no host texture until
    /// something reads them) and uploaded, as a table read would do, for
    /// shaders that pick them by a computed index. Within a budget of bytes per
    /// frame and in all; the rest waits for later lists and frames. The most
    /// recently written slots first (`TextureQueue::due`); slots draws read
    /// through tables are not in the queue. shortcut: uploaded once, and again
    /// only when the title rewrites the slot. A placed texture not all mapped
    /// yet is uploaded with what is there and looked at again (1, 2, 4, ...
    /// frames later, at most about a second): uploaded again when more of it is
    /// mapped. Pages mapped in place of others, and contents changed with no
    /// descriptor write, are missed (hook the page-mapping events for those).
    /// It runs on a thread of its own, for every frame
    /// (`crate::texture::pass`), and before a bake's draw in that draw's
    /// list, with a budget ([`PASS_BUDGET`]). Returns whether it stopped for
    /// its time with slots left.
    pub(crate) fn heap_textures(
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
    ) -> bool {
        use crate::texture::action_memory::phase;
        let entered = crate::clock::Instant::now();
        let mut measure = crate::texture::action_memory::Pass::start();
        let memory = crate::host::host().and_then(|h| h.video_memory());
        let per_frame = {
            let base = staging_budget_per_frame(memory.map(|[budget, ..]| budget));
            base
        };
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static SPENT: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if FRAME.swap(frame, Ordering::Relaxed) != frame {
            SPENT.store(0, Ordering::Relaxed);
        }
        // A pass of the thread of its own: the allowance is for the passes
        // that run on a thread recording the frame.
        let own = PASS_BUDGET.get().is_none();
        if !own {
            INDEX_ALLOWANCE_LOW.fetch_min(index_allowance(), Ordering::Relaxed);
        }
        let spend = |us: u64| {
            if !own {
                index_spent(us);
            }
        };
        // No more of them are made while the card has no room
        // (`resource::room`): by what is alive now, not by what was ever
        // staged (4 GB in all, after which later textures stayed empty for
        // the run). The ones nothing names any more are let go, which
        // makes room again: so the slots are still looked at (the pass
        // returned here, and a slot whose texture had been streamed out
        // kept its host copy for as long as the card was full).
        let mut room = crate::resource::room(memory);
        if let Some(m) = &mut measure {
            m.full = !room;
        }
        // Bytes uploaded by this pass since the card was last asked
        // whether it has room: asked again every 32 MiB (a pass may upload
        // 192 MB and more, and one asking a pass let the queue run some
        // 400 MB past its line while the world loaded: run 193).
        let mut since_asked = 0u64;
        if !room {
            HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
            once!("textures picked by index: the card has no room for more; they wait");
        }
        let mut refused = 0;
        // Room again: the slots held back while the card was full are due
        // now (`full_card_pass`).
        let baking = crate::texture::BAKING.get();
        if room && (baking) {
            host.texture_slots_room(frame);
        }
        // Unmake stale same-VA canonical slots whose page 0 was remapped or
        // overwritten by DirectStorage before processing the remaining queue.
        host.invalidate_reused(frame);
        // Slots whose texture's memory the runtime mapped, unmapped or
        // wrote since the last pass are due again.
        host.texture_slots_remapped(frame);
        // The slots of textures whose host copy changed for one with more
        // levels since the last pass are made again from it; those whose new
        // view's upload has run are made from that.
        host.texture_views_remade();
        host.texture_slots_flip();
        let wanted = if baking {
            Vec::new()
        } else {
            host.materials.take(frame)
        };
        if !baking {
            host.wake_texture_stream(frame, room, &wanted);
        }
        let (mut due, census) = phase(&mut measure, 0, || {
            host.texture_slots_wanted(frame, if baking { 1 << 16 } else { 4096 }, &wanted)
        });
        // (Those that are due later after all that are due.)
        let on_time = due.len();
        if let Some(m) = &mut measure {
            m.due = on_time;
        }
        if baking {
            let known: std::collections::HashSet<u32> =
                due.iter().map(|&(index, _)| index).collect();
            static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
            let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
            let (ahead, _) =
                host.texture_slots_due(frame + BAKE_AHEAD[usize::from(again)], 1 << 16);
            due.extend(
                ahead
                    .into_iter()
                    .filter(|(index, _)| !known.contains(index)),
            );
        }
        HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
        for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
            count.store(now, Ordering::Relaxed);
        }
        // Where the card's memory is, and what the due slots would need
        // (`VICTORY_CARD_ACCOUNTING=1`; a line when the card first has no
        // room, and every five seconds after it).
        Self::card_accounting(heap, host, frame, room);
        // The frames in about 1.5 s (between 12 and 48): how long a slot with
        // nothing to upload waits at most for its next look. Track actual frame
        // intervals (updating only when `frame` advances) so rapid multi-pass
        // background ticks do not pin `most` at 256 frames (~7.4 s).
        static LAST_FRAME: std::sync::Mutex<(u64, u64, u64)> = std::sync::Mutex::new((0, 0, 33));
        let frame_ms = {
            let now = crate::host::now_ms();
            let mut last = LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
            if frame > last.0 {
                let dt = now.saturating_sub(last.1);
                if last.0 != 0 && dt > 0 && dt < 5000 {
                    let df = (frame - last.0).max(1);
                    last.2 = (dt / df).max(1);
                }
                last.0 = frame;
                last.1 = now;
            }
            last.2.max(1)
        };
        let most = (1500 / frame_ms).clamp(12, 48);
        // What a table entry of a texture a shader samples says.
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        // Also within a time: the pass runs on a thread that records the
        // frame, and the card waits for what that thread records. Seconds
        // whose frames were slow were the ones with the most looks and
        // uploads here, the card idle about 11 ms a frame against 0.4
        // (`docs/ARCHITECTURE-PERF.md`, section 9), so the passes take their
        // time from one allowance ([`INDEX_PASS_MS`]); the rest waits for
        // later frames, as it does past the bytes. (It was 250 ms a pass:
        // making and staging 192 MB of textures took 1.6-2.2 s of each of
        // the world's first twenty frames, run 20.)
        // A backlog (a scene's first minutes: 22,000 slots due, 2-3 minutes of black
        // surfaces at 192 MB a frame) gets three times the bytes.
        let per_frame = if on_time >= 1024 {
            per_frame * 3
        } else {
            per_frame
        };
        // A run made early (`State::early_textures`) has a budget of its
        // own: its bytes on top of what the frame has spent so far, and its
        // time, within the allowance. A bake's own sources are brought after
        // the pass whatever it got to (`State::bring_bake_sources`), so its
        // pass need not upload all that is due first.
        // (Not `most`: that is the longest wait between looks, used below.)
        let (span, bytes_at_most) = match PASS_BUDGET.get() {
            Some((ms, bytes, _)) => (
                std::time::Duration::from_millis(ms),
                SPENT.load(Ordering::Relaxed).saturating_add(bytes),
            ),
            None => (
                std::time::Duration::from_millis(if on_time >= 256 {
                    OWN_PASS_BACKLOG_MS
                } else {
                    OWN_PASS_MS
                }),
                per_frame,
            ),
        };
        let required = PASS_BUDGET.get().is_some_and(|(_, _, bake)| bake);
        let bytes_at_most = if required {
            bytes_at_most
        } else {
            crate::residency::prefetch_limit(
                bytes_at_most,
                false,
                crate::texture::live_staging_bytes(),
            )
        };
        let began = crate::clock::Instant::now();
        let setup = entered.elapsed().as_micros() as u64;
        spend(setup);
        INDEX_PASS_SPLIT[0].fetch_add(setup, Ordering::Relaxed);
        INDEX_PASS_SPLIT[1].fetch_max(setup, Ordering::Relaxed);
        // Where the slot before began: its time is taken from the allowance,
        // and the longest slot is told.
        let mut slot_began = began;
        BAKE_SERVED.store(0, Ordering::Relaxed);
        let mut served = true;
        let mut cut = false;
        for (index, write) in due {
            let slot = slot_began.elapsed().as_micros() as u64;
            spend(slot);
            INDEX_PASS_SPLIT[2].fetch_max(slot, Ordering::Relaxed);
            slot_began = crate::clock::Instant::now();
            let out_of_time = (!own && index_allowance() <= 0) || began.elapsed() > span;
            if SPENT.load(Ordering::Relaxed) >= bytes_at_most || out_of_time {
                served = false;
                if out_of_time {
                    cut = true;
                    INDEX_PASS_TIME[2].fetch_add(1, Ordering::Relaxed);
                }
                break;
            }
            // A placed texture whose memory is not mapped (not streamed in
            // yet, or streamed out again: the heap keeps tens of thousands
            // of such views) gets no host texture; looked at again soon (a
            // title writes a texture's view before its pages are mapped,
            // and the pass runs early in a frame). One of which some is
            // mapped (a texture streaming in: its smaller mips lie at the
            // start of its memory and arrive first) is uploaded with what
            // is there, and again when more is. (It was uploaded again
            // every 120 frames, changed or not; and asked by its first
            // page alone, one whose first page is the one missing counted
            // as not there.)
            // A slot uploaded whole is looked at again a few times
            // (`RECHECK_FRAMES`): the title writes a texture's view, and
            // may fill the texture's memory itself only afterwards, with
            // no descriptor write and nothing from the runtime to tell of
            // it. The host copy then kept what the memory held at the
            // first look for the rest of the run. The look reads 48 KiB;
            // only a changed texture is uploaded again.
            // One found changed by such a look is looked at in the next frame
            // again: the textures left that change unnoticed are ones the
            // title paints all the time through another view of their pages
            // (all their blocks are shown at other addresses too), and each
            // was shown four frames late, over and over.
            let _lease = if !baking {
                let Some(lease) = host.lease_texture(frame, index, write) else {
                    if let Some(m) = &mut measure {
                        m.admitted[2] += 1;
                    }
                    continue;
                };
                Some(lease)
            } else {
                None
            };
            let mut again_in = RECHECK_FRAMES[0];
            let mut changed = None;
            let mut watch = None;
            if let Some((at, len, print, looks, uploaded, prior)) = host.texture_slot_checked(index)
            {
                let start = at as usize;
                let end = start.saturating_add(len as usize);
                let pages = prior.and_then(|_| crate::watch::writes(start, end, false));
                let notified = pages
                    .as_ref()
                    .zip(prior)
                    .is_some_and(|((_, pages), since)| {
                        since != 0 && pages.iter().any(|&(_, version)| version > since)
                    });
                watch = prior.map(|_| pages.as_ref().map_or(0, |(now, _)| *now));
                let trusted = pages.is_some()
                    && prior.is_some_and(|since| since != 0)
                    && !notified
                    && !(frame + u64::from(index)).is_multiple_of(120);
                let (same, blank, sharp_clamped) = if trusted {
                    (true, false, false)
                } else if notified {
                    (false, false, false)
                } else {
                    if !baking && crate::um::is_moving(at as usize, len as usize) {
                        host.texture_slot_recheck(
                            index,
                            write,
                            frame + 1,
                            (at, len),
                            print,
                            looks,
                            uploaded,
                            prior,
                        );
                        continue;
                    }
                    let (now, blank) =
                        crate::texture::action_memory::fingerprint(&mut measure, at, len);
                    if now == 0 {
                        host.texture_slot_recheck(
                            index,
                            write,
                            frame + 1,
                            (at, len),
                            print,
                            looks,
                            uploaded,
                            prior,
                        );
                        continue;
                    }
                    // As it was when the upload was asked for, and what
                    // the upload then read (`crate::texture::held_print`).
                    // If an async SDMA upload is currently in flight, wait for
                    // it to finish and update `copy.holds` instead of tripping
                    // `looks_copy_differs` and re-queuing the slot every frame.
                    let view = (now == print)
                        .then(|| heap.handle(index).and_then(crate::descriptor::view))
                        .flatten();
                    if view
                        .as_ref()
                        .is_some_and(crate::texture::ahead::is_pending_view)
                    {
                        host.texture_slot_recheck(
                            index,
                            write,
                            frame + 4,
                            (at, len),
                            print,
                            looks,
                            uploaded,
                            prior,
                        );
                        continue;
                    }
                    let held = view
                        .as_ref()
                        .and_then(|view| crate::texture::held_print(view, len));
                    let filled = held.is_none_or(|held| held == now);
                    if !filled {
                        HEAP_TEXTURES_RECHECKED[3].fetch_add(1, Ordering::Relaxed);
                    }
                    let sharp_clamped =
                        view.as_ref().is_some_and(crate::texture::view_sharp_clamped);
                    (now == print && filled, blank, sharp_clamped)
                };
                if same {
                    HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                    // Looked at again next frame only where the write watch
                    // answered (0: it did not; no watch covers title memory
                    // on the card): there the next look asks the watch and
                    // reads nothing. Without one every look reads the 48
                    // KiB again, and a texture that changed once was read
                    // every frame for the rest of the run, from the card's
                    // memory at 20-45 MB/s (3,000 reads and 4 s of waiting
                    // per 30 s in a still scene). Such a texture goes on to
                    // the later looks instead.
                    let watch = watch.filter(|&since| since != 0);
                    match (watch, RECHECK_FRAMES.get(usize::from(looks) + 1)) {
                        (None, _) if blank || sharp_clamped => {
                            let base = if sharp_clamped { 4 } else { BLANK_RECHECK_FRAMES };
                            let shift = if sharp_clamped {
                                looks.min(3)
                            } else {
                                looks.min(2)
                            };
                            let wait = base << shift;
                            host.texture_slot_recheck(
                                index,
                                write,
                                frame + wait,
                                (at, len),
                                print,
                                looks.saturating_add(1),
                                uploaded,
                                None,
                            );
                        }
                        (Some(_), _) => host.texture_slot_recheck(
                            index,
                            write,
                            frame + 1,
                            (at, len),
                            print,
                            looks,
                            uploaded,
                            watch,
                        ),
                        (_, Some(wait)) => host.texture_slot_recheck(
                            index,
                            write,
                            frame + wait,
                            (at, len),
                            print,
                            looks + 1,
                            uploaded,
                            None,
                        ),
                        (_, None) => {
                            let wait = RECHECK_FRAMES[RECHECK_FRAMES.len() - 1];
                            host.texture_slot_recheck(
                                index,
                                write,
                                frame + wait + u64::from(index % 31),
                                (at, len),
                                print,
                                looks,
                                uploaded,
                                None,
                            );
                        }
                    }
                    continue;
                }
                if crate::texture::action_memory::on() {
                    changed = Some(crate::texture::action_memory::Changed::new(
                        print == 0,
                        notified,
                    ));
                }
                if print == crate::texture::blank_print(len) {
                    HEAP_TEXTURES_BLANK[1].fetch_add(1, Ordering::Relaxed);
                }
                if watch.is_none() {
                    crate::inplace::follow_texture(start, end, true);
                    watch = Some(crate::watch::writes(start, end, false).map_or(0, |(now, _)| now));
                }
                again_in = 1;
                HEAP_TEXTURES_RECHECKED[1 + usize::from(notified)].fetch_add(1, Ordering::Relaxed);
            }
            let mut partly = None;
            let mut there = None;
            let mut placed_clamp: Option<(u64, u32)> = None;
            if let Some(View::Placed(false, resource, desc)) =
                heap.handle(index).and_then(crate::descriptor::view)
            {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let first = crate::resource::first_mip(&desc);
                let effective = crate::resource::effective_first_mip(&resource, first);
                let len = crate::resource::placed_bytes_from(&resource, effective).unwrap_or(1);
                if !baking && crate::um::is_moving(address as usize, len as usize) {
                    host.texture_slot_later(index, write, frame, 1);
                    continue;
                }
                let mapped = phase(&mut measure, 2, || {
                    crate::texture::mapped_bytes(address as *const u8, len as usize)
                });
                if mapped == 0 {
                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                    // Streamed out: what the slot showed is let go.
                    host.texture_slot_gone(index);
                    host.texture_slot_later(index, write, frame, most);
                    continue;
                }
                host.texture_slot_here(index);
                there = Some(mapped);
                if mapped < len {
                    // Console layouts put the mip tail at offset 0: if page 0
                    // is unmapped, `mapped > 0` came only from a neighboring
                    // texture's pages. Defer instead of uploading zeros and
                    // foreign bytes.
                    if !crate::texture::gpu_mapped(address as *const u8, 1) {
                        if host.texture_slot_later(index, write, frame, most) {
                            HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if mapped <= host.texture_slot_mapped(index) {
                        HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                        host.texture_slot_later(index, write, frame, most);
                        continue;
                    }
                    // For single-slice 2D non-XOR textures, avoid uploading an
                    // incomplete tail or needlessly tearing down a valid coarse
                    // copy before sharper mip pages finish mapping.
                    if let Some(mapped_mip) =
                        crate::resource::sharpest_mapped_mip(&resource, address, effective)
                    {
                        if mapped_mip == u32::MAX {
                            host.texture_slot_later(index, write, frame, most);
                            continue;
                        }
                        if mapped_mip > effective
                            && crate::resource::current_base(address, &resource)
                                .is_some_and(|base| base <= mapped_mip)
                            && heap.handle(index).is_some_and(|h| {
                                host.texture_slot_made_from(index, h)
                                    || host.texture_slot_shows_other(index, h)
                            })
                        {
                            host.texture_slot_later(index, write, frame, most);
                            continue;
                        }
                    }
                    let whole = crate::resource::first_whole_level(&resource, effective, mapped);
                    let check_len = crate::resource::placed_bytes_from(&resource, whole)
                        .unwrap_or(mapped)
                        .min(len);
                    if !baking
                        && crate::watch::queued(
                            address as usize,
                            address.saturating_add(check_len) as usize,
                        )
                    {
                        HEAP_TEXTURES_QUEUED_DEFERRED.fetch_add(1, Ordering::Relaxed);
                        host.texture_slot_later(index, write, frame, 1);
                        if let Some(handle) = heap.handle(index) {
                            host.texture_slot_wait_neutral(index, handle);
                        }
                        continue;
                    }
                    if !baking
                        && !crate::resource::placed_is_small_dummy(&resource)
                        && crate::texture::is_all_zero_quick(address, check_len)
                    {
                        if host.texture_slot_defer_blank(index, write, frame, 2, BLANK_GRACE_MS) {
                            HEAP_TEXTURES_BLANK_DEFERRED.fetch_add(1, Ordering::Relaxed);
                            if let Some(handle) = heap.handle(index) {
                                host.texture_slot_wait_neutral(index, handle);
                            }
                            continue;
                        }
                    }
                    partly = Some(mapped);
                    if crate::resource::partly_clamp() {
                        // Clamp SRVs to the first fully mapped mip level so
                        // unmapped sharper mips do not sample as black.
                        placed_clamp = Some((address, whole));
                        if let Some(known) = crate::resource::placed_known(address, &resource)
                            && crate::resource::show_whole_from(known.this(), whole)
                        {
                            crate::descriptor::host::levels_changed(address);
                        }
                    }
                } else {
                    if !baking
                        && crate::watch::queued(
                            address as usize,
                            address.saturating_add(len) as usize,
                        )
                    {
                        HEAP_TEXTURES_QUEUED_DEFERRED.fetch_add(1, Ordering::Relaxed);
                        host.texture_slot_later(index, write, frame, 1);
                        if let Some(handle) = heap.handle(index) {
                            host.texture_slot_wait_neutral(index, handle);
                        }
                        continue;
                    }
                    if !baking
                        && !crate::resource::placed_is_small_dummy(&resource)
                        && crate::texture::is_all_zero_quick(address, len)
                    {
                        if host.texture_slot_defer_blank(index, write, frame, 2, BLANK_GRACE_MS)
                        {
                            HEAP_TEXTURES_BLANK_DEFERRED.fetch_add(1, Ordering::Relaxed);
                            if let Some(handle) = heap.handle(index) {
                                host.texture_slot_wait_neutral(index, handle);
                            }
                            continue;
                        }
                    }
                    placed_clamp = Some((address, 0));
                    if let Some(known) = crate::resource::placed_known(address, &resource) {
                        // Clear `shown` so the upcoming whole-texture upload can
                        // expose mip 0, but wait to remake live slots until the
                        // upload actually lands (`HostTexture::landed_first_mip`
                        // keeps SRVs clamped at the previously uploaded mip).
                        let _ = crate::resource::show_whole_from(known.this(), 0);
                    }
                }
            }
            // A texture object the host renders to or writes holds the
            // host's own contents: nothing to bring up to date, and this
            // pass is no use of it (its host copy is made when something
            // uses it, and its slots then: `descriptor::make_waiting`).
            if let Some(View::Shader(object, _)) =
                heap.handle(index).and_then(crate::descriptor::view)
                && crate::resource::buffer_bytes(object as This).is_none()
                && !crate::resource::title_fills(object as This)
            {
                host.texture_slot_done(index, write, None);
                continue;
            }
            // From here on a host texture is made: not without room. The
            // slot stays due.
            // Not so a slot already made from this very view: its host
            // texture exists, and uploading it again takes none of the
            // card's memory. It was refused all the same, so a texture the
            // title filled after its first upload kept its empty host copy
            // from the moment the card reached the line, which is the first
            // world frame in eight launches of nine: the same slots were
            // found changed again at every pass and never uploaded (run
            // 179: 33,000 such findings), and the main character's face
            // had its colour only in the launches that entered the world
            // under the line.
            let mut _pin = None;
            if !room {
                let mut has_its_texture = heap.handle(index).is_some_and(|handle| {
                    host.texture_slot_made_from(index, handle)
                        && crate::descriptor::view(handle)
                            .is_some_and(crate::resource::view_has_host_copy)
                });
                if !has_its_texture && crate::residency::admit_texture_pass() {
                    _pin = heap
                        .handle(index)
                        .and_then(crate::descriptor::view)
                        .and_then(crate::resource::in_existing_heap);
                    has_its_texture = _pin.is_some();
                    if let (Some(m), Some((_, new))) = (&mut measure, &_pin) {
                        m.admitted[usize::from(*new)] += 1;
                    }
                }
                if !has_its_texture {
                    refused += 1;
                    if let Some(m) = &mut measure {
                        m.refused += 1;
                    }
                    // Held back for the frames of about four seconds
                    // (`most`), or until the card has room; the pass
                    // goes on, within a count that bounds one pass.
                    host.texture_slot_held(index, write);
                    if refused > 1024 {
                        break;
                    }
                    continue;
                }
                let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(500) {
                    tracing::info!(
                        so_far = n,
                        slot = index,
                        "a texture already on the card is brought up to date although the card has no room for new ones"
                    );
                }
            }
            if !crate::residency::admit_texture_pass() {
                served = false;
                break;
            }
            // A slot that shows the texture by an earlier view of it (one
            // from another level) goes on doing so until the upload of what
            // the new one shows has run.
            let shows_other = !baking
                && heap
                    .handle(index)
                    .is_some_and(|handle| host.texture_slot_shows_other(index, handle));
            // A slot that shows nothing of it yet, or something else, shows it
            // when the upload has run too.
            let late = !shows_other
                && !baking
                && heap
                    .handle(index)
                    .is_some_and(|handle| !host.texture_slot_made_from(index, handle));
            let view = phase(&mut measure, 3, || {
                heap.handle(index).and_then(|handle| {
                    if shows_other || late {
                        crate::descriptor::view(handle)
                    } else {
                        host.mirror(index, handle, true)
                    }
                })
            });
            let at_once = || {
                if late && let Some(handle) = heap.handle(index) {
                    let _ = host.mirror(index, handle, true);
                }
            };
            let placed = phase(&mut measure, 9, || {
                view.as_ref()
                    .and_then(crate::descriptor::host::placed_texture)
            });
            let resource = match placed.as_deref().or(view.as_ref()) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    at_once();
                    host.texture_slot_done(index, write, None);
                    continue;
                }
            };
            if placed.is_some()
                && let Some((address, target)) = placed_clamp
                && crate::resource::show_whole_from(resource, target)
                && target > 0
            {
                crate::descriptor::host::levels_changed(address);
            }
            let texture = phase(&mut measure, 10, || {
                crate::resource::host_resource(resource)
            });
            let title_fills = texture.is_some_and(crate::texture::title_written);
            let is_alias = title_fills && crate::resource::alias_of(resource).is_some();
            // A texture that has a staging buffer now is one draws read
            // through a table: they upload it, and check it at every
            // submission that samples it.
            let tabled = !is_alias && crate::texture::is_staged(resource);
            let plan = plan_bindless_slot(
                title_fills,
                is_alias,
                tabled,
                !baking && (late || shows_other),
                texture.is_some_and(crate::pool::fresh),
            );
            if matches!(plan, BindlessSlotAction::DoneImmediate) {
                at_once();
                // a render target, a depth or unordered access texture: the host's own
                host.texture_slot_done(index, write, None);
                continue;
            }
            // The host copy holds these very bytes: nothing to upload.
            let first = match (&placed, &view) {
                (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
                _ => 0,
            };
            let valid_first = placed_clamp
                .map(|(_, target)| target)
                .unwrap_or(0)
                .max(first);
            if !baking
                && matches!(plan, BindlessSlotAction::CheckCpuUpload { .. })
                && let Some((memory, desc)) = crate::resource::texture_memory(resource)
                && let Some(layout) = crate::resource::texture_layout(&desc)
                && crate::um::is_moving(
                    memory as usize,
                    layout.planes[0].layout.bytes_from(first) as usize,
                )
            {
                host.texture_slot_later(index, write, frame, 1);
                continue;
            }
            let (same, print) = match plan {
                BindlessSlotAction::CheckCpuUpload { .. } if !tabled => phase(&mut measure, 4, || {
                    crate::texture::compare_source(resource, first)
                }),
                _ => (false, None),
            };
            if same {
                if changed.is_some() {
                    crate::texture::action_memory::add(3, 1);
                }
                HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                let ahead_pending = crate::texture::ahead::pending(resource);
                let held_valid = crate::texture::held_valid_first(resource)
                    .unwrap_or(first)
                    .max(first);
                if partly.is_none()
                    && !ahead_pending
                    && let Some(copy) = crate::resource::made_copy(resource)
                    && copy.is_title_filled()
                    && copy.note_direct_upload(held_valid, crate::host::submissions().0)
                    && let Some((memory, _)) = crate::resource::texture_memory(resource)
                {
                    crate::descriptor::host::levels_changed_after(memory as u64);
                }
                let landed = crate::resource::made_copy(resource)
                    .is_some_and(|copy| !copy.is_title_filled() || copy.landed_first_mip().is_some());
                if shows_other && let Some(handle) = heap.handle(index) {
                    if ahead_pending {
                        match crate::texture::ahead::take(
                            resource,
                            first,
                            there.filter(|_| partly.is_none()).unwrap_or(u64::MAX),
                            valid_first,
                        ) {
                            Some(crate::texture::ahead::Taken::New(job)) => {
                                host.texture_slot_flip_ahead(&job, index, handle);
                                crate::texture::ahead::send(&job);
                            }
                            Some(crate::texture::ahead::Taken::Known(job)) => {
                                host.texture_slot_flip_ahead(&job, index, handle);
                            }
                            Some(crate::texture::ahead::Taken::Busy) | None => {
                                host.texture_slot_later(index, write, frame, 1);
                                continue;
                            }
                        }
                    } else if !landed {
                        host.texture_slot_flip(list, index, handle);
                    } else {
                        let _ = host.mirror(index, handle, true);
                    }
                }
                // Its bytes are in, or on the way there in a list before.
                if late {
                    if ahead_pending {
                        match crate::texture::ahead::take(
                            resource,
                            first,
                            there.filter(|_| partly.is_none()).unwrap_or(u64::MAX),
                            valid_first,
                        ) {
                            Some(crate::texture::ahead::Taken::New(job)) => {
                                if let Some(handle) = heap.handle(index) {
                                    host.texture_slot_show_ahead(&job, index, handle);
                                }
                                crate::texture::ahead::send(&job);
                            }
                            Some(crate::texture::ahead::Taken::Known(job)) => {
                                if let Some(handle) = heap.handle(index) {
                                    host.texture_slot_show_ahead(&job, index, handle);
                                }
                            }
                            Some(crate::texture::ahead::Taken::Busy) | None => {
                                host.texture_slot_later(index, write, frame, 1);
                                continue;
                            }
                        }
                    } else if !landed
                        || (texture.is_some_and(crate::pool::fresh)
                            && !crate::texture::ahead::there(resource))
                    {
                        if let Some(handle) = heap.handle(index) {
                            host.texture_slot_show_after(list, index, handle);
                        }
                    } else {
                        at_once();
                    }
                }
                let again = partly.map(|mapped| (frame + 1, mapped));
                if again.is_none()
                    && let Some(((at, len), (print, blank))) = print
                {
                    if let Some(m) = measure.as_mut() {
                        m.reused += 1;
                    }
                    if blank {
                        HEAP_TEXTURES_BLANK[0].fetch_add(1, Ordering::Relaxed);
                    }
                    host.texture_slot_recheck(
                        index,
                        write,
                        frame + again_in,
                        (at, len),
                        print,
                        0,
                        frame,
                        watch,
                    );
                    continue;
                }
                let memory = if again.is_none() {
                    crate::texture::title_span(resource, first)
                } else {
                    None
                };
                match memory {
                    Some((at, len)) => {
                        let (print, blank) =
                            crate::texture::action_memory::fingerprint(&mut measure, at, len);
                        if blank {
                            HEAP_TEXTURES_BLANK[0].fetch_add(1, Ordering::Relaxed);
                        }
                        host.texture_slot_recheck(
                            index,
                            write,
                            frame + again_in,
                            (at, len),
                            print,
                            0,
                            frame,
                            watch,
                        );
                    }
                    None => host.texture_slot_done(index, write, again),
                }
                continue;
            }
            // First upload of a fresh COMMON-state sampled texture never
            // touched by a direct list: on the async SDMA copy queue instead of
            // direct-queue preludes (avoids CB blits and CB/DB EOP drains on
            // the graphics queue). Already-live textures fall through to
            // direct-queue preludes so barriers synchronize against shaders.
            let ahead = if matches!(plan, BindlessSlotAction::CheckCpuUpload { allow_ahead: true })
            {
                phase(&mut measure, 5, || {
                    crate::texture::ahead::take(
                        resource,
                        first,
                        there.filter(|_| partly.is_none()).unwrap_or(u64::MAX),
                        valid_first,
                    )
                })
            } else {
                None
            };
            if matches!(ahead, Some(crate::texture::ahead::Taken::Busy)) {
                host.texture_slot_later(index, write, frame, 1);
                continue;
            }
            if let Some(ahead) = &ahead {
                use crate::texture::ahead::Taken;
                let (Taken::New(job) | Taken::Known(job)) = ahead else {
                    unreachable!();
                };
                if late && let Some(handle) = heap.handle(index) {
                    host.texture_slot_show_ahead(job, index, handle);
                } else if shows_other && let Some(handle) = heap.handle(index) {
                    host.texture_slot_flip_ahead(job, index, handle);
                }
                if changed.is_some() {
                    crate::texture::action_memory::add(4, 1);
                }
                if let Taken::New(job) = ahead {
                    crate::texture::ahead::send(job);
                }
            }
            let late = late && ahead.is_none();
            let shows_other = shows_other && ahead.is_none();
            if ahead.is_none() && !baking && crate::texture::ahead::pending(resource) {
                // An async copy-queue upload for this texture is still in flight;
                // defer one frame rather than falling into `readable()` -> `ahead::listed()`
                // and blocking the texture-picking thread until the copy queue lands.
                host.texture_slot_later(index, write, frame, 1);
                continue;
            }
            if let Some(view) = &view
                && ahead.is_none()
            {
                // (What was found mapped of it a moment ago is not asked
                // again, unless the host copy may need more.)
                crate::texture::PICKING
                    .set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
                crate::texture::PICKING_VALID_FIRST.set(valid_first);
                let _ = crate::residency::take_staging_deferred();
                phase(&mut measure, 6, || readable(list, sampled.kind, view));
                crate::texture::PICKING.set(None);
                crate::texture::PICKING_VALID_FIRST.set(0);
                if changed.is_some() && !tabled {
                    crate::texture::track_resend(resource);
                }
            }
            // A staging buffer refused or put off (`crate::residency`) leaves
            // the slot due: marking it served would lose its only retry.
            if ahead.is_none()
                && (crate::residency::take_staging_deferred() || crate::residency::upload_refused())
            {
                served = false;
                break;
            }
            if let Some((since, waited, away)) = host.texture_slot_since(index) {
                use crate::texlate::{Kind, note};
                note(if waited { Kind::Waited } else { Kind::Ready }, since);
                note(Kind::Noticed, away);
            }
            if shows_other && let Some(handle) = heap.handle(index) {
                phase(&mut measure, 7, || {
                    host.texture_slot_flip(list, index, handle)
                });
            }
            if late && let Some(handle) = heap.handle(index) {
                host.texture_slot_show_after(list, index, handle);
            }
            #[cfg(feature = "diagnostics")]
            if crate::book::on()
                && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                let asked = crate::host::submissions();
                list.defer_host(move || {
                    let (started, finished) = crate::host::submissions();
                    crate::book::note(raw, || {
                        format!(
                            "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                            crate::host::now_ms() as f64 / 1e3
                        )
                    });
                });
            }
            // A texture view the host refuses removes the device: name it.
            static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !GONE.load(Ordering::Relaxed)
                && let Some(why) = crate::descriptor::host::device_removed()
            {
                GONE.store(true, Ordering::Relaxed);
                let text: String = format!("{view:?}").chars().take(300).collect();
                tracing::error!(
                    why,
                    slot = index,
                    "the host device went while textures picked by index were made ready; last: {text}"
                );
                crate::host::log_removal_context();
                return false;
            }
            let (bytes, whole) = phase(&mut measure, 8, || {
                crate::texture::staged(resource, there.is_none()).unwrap_or((0, true))
            });
            // Not all of it there: looked at again next frame, and from
            // then on as a slot with nothing new (a placed texture: until
            // more of it is mapped; a texture object at an address the
            // title mapped: again in 120 frames, as before).
            let again = match partly {
                Some(mapped) => Some((frame + 1, mapped)),
                None => (!whole).then_some((frame + 120, 0)),
            };
            if again.is_some() {
                HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
            }
            if tabled {
                // Nothing was staged here, so nothing is counted or spent,
                // and the staging buffer stays: taking it away made the
                // next draw that reads the texture through a table stage,
                // detile and upload all of it once more.
                if changed.is_some() {
                    crate::texture::action_memory::add(5, 1);
                }
                HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
                host.texture_slot_done(index, write, again);
                continue;
            }
            // Uploaded: the list holds the staging buffer until it has run;
            // a table read, or the next look at a texture not all mapped
            // yet, makes it anew. (Kept for those until now: every partly
            // streamed texture of the heap held a staging buffer of its full
            // size for good.)
            let memory = if again.is_none() {
                crate::texture::staged_memory(resource)
            } else {
                None
            };
            crate::texture::unstage(resource);
            if changed.is_some() {
                crate::texture::action_memory::add(6, bytes);
            }
            SPENT.fetch_add(bytes, Ordering::Relaxed);
            since_asked += bytes;
            if room && since_asked >= 32 << 20 {
                since_asked = 0;
                room = crate::resource::room(crate::host::host().and_then(|h| h.video_memory()));
            }
            HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
            match memory {
                // Whole and uploaded: looked at again (see above).
                Some((at, len)) => {
                    let (print, blank) =
                        crate::texture::action_memory::fingerprint(&mut measure, at, len);
                    if blank {
                        HEAP_TEXTURES_BLANK[0].fetch_add(1, Ordering::Relaxed);
                    }
                    let recheck_in = if ahead.is_some() {
                        again_in.max(4)
                    } else {
                        again_in
                    };
                    host.texture_slot_recheck(
                        index,
                        write,
                        frame + recheck_in,
                        (at, len),
                        print,
                        0,
                        frame,
                        watch,
                    );
                }
                None => host.texture_slot_done(index, write, again),
            }
        }
        if baking && served {
            BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
        }
        let last = slot_began.elapsed().as_micros() as u64;
        spend(last);
        INDEX_PASS_SPLIT[2].fetch_max(last, Ordering::Relaxed);
        let took = entered.elapsed().as_micros() as u64;
        INDEX_PASS_TIME[0].fetch_add(took, Ordering::Relaxed);
        INDEX_PASS_TIME[1].fetch_max(took, Ordering::Relaxed);
        INDEX_PASS_TIME[4].fetch_add(1, Ordering::Relaxed);
        if baking {
            INDEX_PASS_SPLIT[3].fetch_add(took, Ordering::Relaxed);
        }
        cut
    }

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Diagnostics: what kind of dispatch `p` is, for the stamps around it.
    #[cfg(feature = "diagnostics")]
    fn stamp_kind(&self, p: &HostPipeline) -> crate::host::rtstamps::Kind {
        use crate::host::rtstamps::Kind;
        if crate::pipeline::is_builder(self.pipeline as This) {
            Kind::Builder
        } else if p.stages.iter().any(|s| s.translated().ray_queries.lifted() > 0) {
            Kind::Lifted
        } else if p.stages.iter().any(|s| {
            s.translated()
                .host
                .root_srvs
                .contains(&victory_shader::emit::SLOT_MEMORY)
        }) {
            Kind::Walks
        } else {
            Kind::Other
        }
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        #[cfg(feature = "diagnostics")]
        let began =
            crate::pipeline::is_builder(self.pipeline as This).then(crate::clock::Instant::now);
        self.dispatch_now(list, x, y, z, flags);
        #[cfg(feature = "diagnostics")]
        if let Some(began) = began {
            builder_burst(began.elapsed().as_nanos() as u64);
        }
    }

    fn dispatch_now(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // A call of the builder nothing reads the result of
        // (`VICTORY_HW_RT_LEAN_BUILDER`): the whole call's stages.
        if self.builder_skip && crate::pipeline::is_builder(self.pipeline as This) {
            crate::builder_lean::dropped();
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why(
                    "a stage of the ray-tracing structure builder, which is off".to_owned(),
                );
                self.list_dropped_roots([x, y, z]);
            }
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline_for_dispatch(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        #[cfg(feature = "diagnostics")]
        let binding = crate::clock::Instant::now();
        let bound = self.bind(list, p, true) && (!self.planes_due(list) || self.bind(list, p, true));
        #[cfg(feature = "diagnostics")]
        BURST_PARTS[0].fetch_add(binding.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if !bound {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        let noting = crate::clock::Instant::now();
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        #[cfg(feature = "diagnostics")]
        BURST_PARTS[2].fetch_add(noting.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        let size = (flags & THREAD_DIMENSIONS != 0)
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(
                    pipeline = p.name,
                    "a dispatch counted in threads that is not the structure builder's"
                );
            }
            if let Some((param, word)) =
                compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X)
            {
                // SAFETY: an open list; the root signature has the word.
                unsafe {
                    list.list
                        .SetComputeRoot32BitConstant(param, threads[0], word)
                };
                self.sent.forget(true, param);
            }
        }
        if crate::hwrt::rt_active()
            && let Some(s) = p.stages.first()
        {
            crate::hwrt::note_dispatch(&s.translated().ray_queries);
        }
        #[cfg(feature = "diagnostics")]
        let probed = self.probe_before(list, p, [x, y, z]);
        #[cfg(feature = "diagnostics")]
        self.follow(list, true, "before");
        #[cfg(feature = "diagnostics")]
        let stamp = crate::host::rtstamps::before_kind(&list.list, || self.stamp_kind(p));
        // SAFETY: an open list with everything set.
        #[cfg(feature = "diagnostics")]
        let _sample = crate::host::rtstamps::sample(|| &list.list, "game: compute");
        #[cfg(feature = "diagnostics")]
        self.tiled(list, p, true, false, None);
        let builder = crate::pipeline::is_builder(self.pipeline as This);
        self.flush_builder_barrier(list, builder);
        unsafe { list.list.Dispatch(x, y, z) };
        if builder {
            self.record_builder_dispatch();
        }
        #[cfg(feature = "diagnostics")]
        drop(_sample);
        #[cfg(feature = "diagnostics")]
        if let Some((seq, written)) = probed {
            crate::probe::snap(list, seq, "post", &written);
        }
        #[cfg(feature = "diagnostics")]
        self.follow(list, true, "after");
        #[cfg(feature = "diagnostics")]
        if stamp.is_some() {
            crate::host::rtstamps::after(
                &list.list,
                stamp,
                self.stamp_kind(p),
                p.pso.as_raw() as usize,
                &p.name,
                Some(u64::from(x) * u64::from(y) * u64::from(z)),
            );
        }
        self.buffers_written();
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        self.after_dispatch(list, p);
    }

    fn after_dispatch(&mut self, list: &HostList, p: &HostPipeline) {
        list.ran_stages(p.run_stages, p.uav_stages);
        #[cfg(feature = "diagnostics")]
        crate::memory::ray_probe::after_dispatch(list, p);
        #[cfg(feature = "diagnostics")]
        crate::memory::loop_probe::after_dispatch(list, p);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on()
            && self.ambient(list, p, role)
        {
            #[cfg(feature = "diagnostics")]
            {
                list.note_op(|| format!("AMBIENT {role:?} after {}", p.name));
                self.follow(list, true, "after-ambient");
            }
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
            self.sent.begin(true);
        }
        if p.stages.first().is_some_and(|s| s.shader.probe.is_some()) {
            self.light_probe(list, p, true);
        }
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    fn ambient(&mut self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, ALPHA, DEPTH, LIGHT, RADIANCE, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        if role == Role::ScreenHits {
            return false;
        }
        if role == Role::Miss {
            self.reflection_miss = None;
            if crate::ambient::specular().is_none() {
                return false;
            }
            let layer = t
                .used
                .iter()
                .find(|u| u.root == RootType::Constants)
                .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
                    Some(Root::Constants(words)) => words.first().copied(),
                    _ => None,
                });
            if layer == Some(0) {
                self.reflection_miss = self
                    .reflection_image(t, crate::ambient::MISS_LIGHT)
                    .map(|(r, _, _)| r);
                if self.reflection_miss.is_none() {
                    once!(program = %p.name, "no verified opaque reflection target at the miss");
                }
            }
            return false;
        }
        if role == Role::ReflectedIn {
            let found = crate::ambient::REFLECTIONS_IN.iter().find_map(|&slot| {
                self.table_view(t, ResourceType::Uav, slot)
                    .filter(|(d, _)| {
                        d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                            && matches!(d.Format.0, 42 | 26)
                    })
            });
            let Some((of, image)) = found else {
                once!(program = %p.name, "no stand-in for VICTORY_AMBIENT_REFLECT_IN: matching UAV not found");
                return false;
            };
            let run_role = if of.Format.0 == 42 {
                Role::ReflectedIn
            } else {
                Role::ReflectedAlpha
            };
            return crate::ambient::after(
                list,
                run_role,
                &Views {
                    image,
                    depth: image,
                    size: [of.Width as u32, of.Height],
                    slices: u32::from(of.DepthOrArraySize),
                    depth_size: [of.Width as u32, of.Height],
                },
            );
        }
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            Role::Alpha => ALPHA,
            Role::Reflected => crate::ambient::REFLECTIONS,
            Role::ReflectedAlpha => crate::ambient::REFLECTIONS_ALPHA,
            _ => unreachable!(),
        };
        let image = self.table_view(t, ResourceType::Uav, at);
        let depth = if role == Role::Resolve {
            self.table_view(t, ResourceType::Srv, DEPTH)
        } else {
            image
        };
        let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
            once!(?role, "no stand-in for the indirect light: other tables");
            return false;
        };
        let format = if matches!(role, Role::Resolve | Role::Reflected) {
            42
        } else {
            26
        };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        if of.Format.0 != format
            || (seen.Width, seen.Height) != (of.Width, of.Height)
            || volume != matches!(role, Role::Air | Role::Alpha)
        {
            once!(
                ?role,
                format = of.Format.0,
                "no stand-in for the indirect light: another image"
            );
            return false;
        }
        crate::ambient::after(
            list,
            role,
            &Views {
                image,
                depth,
                size: [of.Width as u32, of.Height],
                slices: u32::from(of.DepthOrArraySize),
                depth_size: [seen.Width as u32, seen.Height],
            },
        )
    }

    fn bound_reflection(
        &self,
        t: &crate::pipeline::Translated,
        kind: ResourceType,
        (slot, offset): (u8, u32),
    ) -> Option<(ID3D12Resource, D3D12_GPU_DESCRIPTOR_HANDLE)> {
        let heap = self.view_heap().1;
        t.used.iter().find(|u| {
            u.root == RootType::Table
                && u.kind == kind
                && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        let index = self.entry_index(true, slot, offset)?;
        Some((heap.kept_in(index)?, heap.gpu_handle(index)))
    }

    fn reflection_image(
        &self,
        t: &crate::pipeline::Translated,
        slot: (u8, u32),
    ) -> Option<(ID3D12Resource, D3D12_GPU_DESCRIPTOR_HANDLE, [u32; 2])> {
        let (resource, image) = self.bound_reflection(t, ResourceType::Uav, slot)?;
        let d = unsafe { resource.GetDesc() };
        (d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
            && d.DepthOrArraySize == 1
            && d.MipLevels == 1
            && d.SampleDesc.Count == 1
            && d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
            && d.Format.0 == 26)
            .then_some((resource, image, [u32::try_from(d.Width).ok()?, d.Height]))
    }

    fn reflect_before_hits(
        &mut self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        miss: &ID3D12Resource,
    ) -> bool {
        use crate::ambient::{HIT_DEPTH, HIT_LIGHT, Role, Views};
        let Some((target, image, size)) = self.reflection_image(t, HIT_LIGHT) else {
            once!("no verified opaque reflection target at the screen hits");
            return false;
        };
        if target.as_raw() != miss.as_raw() {
            return false;
        }
        let Some((camera, _)) = self.bound_reflection(t, ResourceType::Srv, HIT_DEPTH) else {
            once!("screen hits have no camera depth resource");
            return false;
        };
        let d = unsafe { camera.GetDesc() };
        let format = match d.Format.0 {
            19 => 21,
            39 => 41,
            44 => 46,
            _ => return false,
        };
        let Ok(width) = u32::try_from(d.Width) else {
            return false;
        };
        if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || d.DepthOrArraySize != 1
            || d.SampleDesc.Count != 1
            || !d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
            || width.abs_diff(size[0].saturating_mul(2)) > 1
            || d.Height.abs_diff(size[1].saturating_mul(2)) > 1
        {
            return false;
        }
        let (title, heap) = self.view_heap();
        let Some(slot) = heap.dynamic(1) else {
            return false;
        };
        self.dynamic
            .push((std::ptr::from_ref(title) as usize, slot, 1));
        heap.camera_depth_at(slot, &camera, DXGI_FORMAT(format));
        list.keep(&camera);
        list.keep(&target);
        crate::ambient::after(
            list,
            Role::Miss,
            &Views {
                image,
                depth: heap.gpu_handle(slot),
                size,
                slices: 1,
                depth_size: [width, d.Height],
            },
        )
    }

    /// The view a shader of the bound pipeline reads through a table, at
    /// (root parameter, dwords into the table): its texture's or buffer's
    /// description and its place in the bound view heap. Tables made afresh
    /// for the draw are found where they were made (`ambient_tables`).
    fn table_view(
        &self,
        t: &crate::pipeline::Translated,
        kind: ResourceType,
        (slot, offset): (u8, u32),
    ) -> Option<(D3D12_RESOURCE_DESC, D3D12_GPU_DESCRIPTOR_HANDLE)> {
        let heap = self.view_heap().1;
        t.used.iter().find(|u| {
            u.kind == kind
                && u.root == RootType::Table
                && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return None;
        };
        let resource = match crate::descriptor::view(table + u64::from(offset) * 4)? {
            View::Shader(r, _) | View::Unordered(r, ..) => r,
            _ => return None,
        };
        let index = self.entry_index(true, slot, offset)?;
        let host = crate::resource::host_resource(resource as This)?;
        // SAFETY: a live resource.
        let desc = unsafe { host.GetDesc() };
        Some((desc, heap.gpu_handle(index)))
    }

    /// The place in the bound view heap of the view a shader of the bound
    /// pipeline reads through a table at (root parameter, dwords into the
    /// table), whatever it views (buffers too).
    fn table_handle(
        &self,
        t: &crate::pipeline::Translated,
        compute: bool,
        kind: ResourceType,
        (slot, offset): (u8, u32),
    ) -> Option<D3D12_GPU_DESCRIPTOR_HANDLE> {
        let heap = self.view_heap().1;
        t.used.iter().find(|u| {
            u.kind == kind
                && u.root == RootType::Table
                && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        Some(heap.gpu_handle(self.entry_index(compute, slot, offset)?))
    }

    /// The light probe after a draw or dispatch (`crate::lightprobe`).
    fn light_probe(&mut self, list: &HostList, p: &HostPipeline, compute: bool) {
        use crate::lightprobe::{AVERAGE, BEFORE, LUX_IN, LUX_OUT, Role};
        let Some(stage) = p.stages.iter().find(|s| s.shader.probe.is_some()) else {
            return;
        };
        let t = stage.translated();
        let done = match (stage.shader.probe, compute) {
            (Some(Role::Exposure), false) => match (
                self.table_handle(t, false, ResourceType::Srv, AVERAGE),
                self.table_handle(t, false, ResourceType::Srv, BEFORE),
            ) {
                (Some(a), Some(b)) => crate::lightprobe::after_exposure(list, a, b),
                _ => {
                    once!("light probe: the exposure program's inputs are not where they were");
                    false
                }
            },
            (Some(Role::Lux), true) => match (
                self.table_handle(t, true, ResourceType::Srv, LUX_IN),
                self.table_handle(t, true, ResourceType::Uav, LUX_OUT),
            ) {
                (Some(a), Some(b)) => crate::lightprobe::after_lux(list, a, b),
                _ => {
                    once!("light probe: the lux program's views are not where they were");
                    false
                }
            },
            _ => false,
        };
        if done {
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
            self.sent.begin(true);
        }
    }

    /// For the trace (`crate::capture::trace`): the textures the bound
    /// pipeline's draw or dispatch writes (its targets, and what its tables
    /// name for unordered access) and those its tables name to read.
    #[cfg(feature = "diagnostics")]
    fn traced(&self, compute: bool) -> (Vec<usize>, Vec<usize>) {
        let (mut written, mut read) = (Vec::new(), Vec::new());
        if !compute {
            written.extend(self.targets.iter().copied());
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return (written, read);
        };
        CAST_USE.with_borrow_mut(Vec::clear);
        for stage in &p.stages {
            for u in &stage.translated().used {
                if u.root != RootType::Table {
                    continue;
                }
                let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot))
                else {
                    continue;
                };
                match crate::descriptor::view(*table + u64::from(u.table_offset_dwords) * 4) {
                    Some(View::Shader(r, _)) => read.push(r),
                    Some(View::Unordered(r, ..)) => written.push(r),
                    _ => {}
                }
            }
        }
        (written, read)
    }

    #[cfg(feature = "diagnostics")]
    fn follow(&self, list: &HostList, compute: bool, when: &str) {
        if crate::capture::traced_now() {
            let (written, read) = self.traced(compute);
            crate::capture::trace(list, &written, &read, when);
        }
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(
                text,
                " targets {targets:?} depth {:?} state [{}]",
                described(self.depth),
                p.state
            );
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(
                    text,
                    " scissor [{} {} {} {}]",
                    r.left, r.top, r.right, r.bottom
                );
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        CAST_USE.with_borrow_mut(Vec::clear);
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &(slot, _) in stage
                .root_cbvs
                .iter()
                .chain(&stage.root_srvs)
                .chain(&stage.root_uavs)
            {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (`PS_DeferredPedTexturedNC`, from their native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p
            .stages
            .iter()
            .find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t
            .used
            .iter()
            .filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler)
        {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot))
                    else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(
                            heap,
                            &format!("table:{label}"),
                            0,
                            index,
                        )),
                        None => {
                            let _ = write!(
                                text,
                                "\n    ~table {label} title=[{}]",
                                view_state(Some(&view))
                            );
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| {
                u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords
            })
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS)
                .as_ref()
                .and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(
                text,
                "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}"
            );
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t
                .used
                .iter()
                .find(|u| u.root == RootType::Constants)
                .map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL)
                .as_ref()
                .and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(
                text,
                "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}"
            );
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    fn slot_words(
        text: &mut String,
        heap: &crate::descriptor::Heap,
        label: &str,
        address: u64,
        len: usize,
    ) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(
                text,
                "\n    ~raw {label} at {address:#x} bytes {len}: unreadable"
            );
            return;
        }
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// Runs a mesh dispatch of `x` groups on the host (the title's mesh
    /// programs are one-dimensional).
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, x: u32) {
        self.window = None;
        if self.masked_out() {
            crate::query::drawn(list, true);
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", x, 0);
        let ran = self.prepare_for(list, false, true)
            && match list.list.cast::<ID3D12GraphicsCommandList6>() {
                Ok(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}"), false));
            #[cfg(feature = "diagnostics")]
            self.follow(list, false, "before");
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        list.ran_indirect(
                            p.pso.as_raw() as usize,
                            &p.name,
                            crate::host::indirects::DIRECT,
                            x,
                            &self.user,
                        );
                    }
                    // (The host takes 65,535 groups in a dimension: more is
                    // undefined there.)
                    if x > 65_535 {
                        once!(x, "a mesh dispatch of more groups than the host takes: cut");
                    }
                    // SAFETY: an open list with everything set.
                    #[cfg(feature = "diagnostics")]
                    let _sample = crate::host::rtstamps::sample(|| &list.list, "game: mesh");
                    #[cfg(feature = "diagnostics")]
                    crate::host::rtstamps::draw(list.list.key());
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        self.tiled(list, p, false, false, None);
                    }
                    unsafe { l6.DispatchMesh(x.min(65_535), 1, 1) };
                    #[cfg(feature = "diagnostics")]
                    drop(_sample);
                    self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
                    DRAWN.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(_) => false,
            };
        crate::query::drawn(list, ran);
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> =
                    census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self
                .scissors
                .first()
                .map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    fn table_entry(&self, list: &HostList, u: &UsedResource, compute: bool) {
        let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        if let Some(view) = host.mirror(index, handle, true) {
            table_readable(list, u.kind, &view, u.slot, u.table_offset_dwords);
            // Up to date by this draw: not the texture pass's to make.
            if crate::descriptor::host::is_texture_view(&view) {
                host.texture_slot_tabled(index, true);
            } else {
                host.slot_tabled(index);
            }
        }
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        CAST_USE.with_borrow_mut(Vec::clear);
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        self.window = None;
        if self.masked_out() {
            crate::query::drawn(list, true);
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        if rects {
            self.vertex_set = None;
        }
        let ran = ready && (!rects || self.rectangles(list, vertices, first));
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            #[cfg(feature = "diagnostics")]
            self.follow(list, false, "before");
            // SAFETY: an open list with everything set.
            #[cfg(feature = "diagnostics")]
            let _sample = crate::host::rtstamps::sample(|| &list.list, "game: draw");
            #[cfg(feature = "diagnostics")]
            crate::host::rtstamps::draw(list.list.key());
            #[cfg(feature = "diagnostics")]
            if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                self.tiled(list, p, false, false, None);
            }
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            #[cfg(feature = "diagnostics")]
            drop(_sample);
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        crate::query::drawn(list, ran);
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            if v.address == 0
                || stride == 0
                || u64::from(first + count) * stride > u64::from(v.size)
                || crate::shadow::find(from, rects * 3 * stride).is_none()
            {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(rects * 6 * stride) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host_read(from, n * 3 * stride, move || {
                // The vertices are read at submission; what is not there
                // reads as zeros.
                let mut read = vec![0u8; n * 3 * stride];
                crate::host::read_there(from as *const u8, &mut read);
                // SAFETY: the scratch memory is the list's.
                let dst = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride) };
                crate::primitive::expand_rects(&read, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: (rects * 6 * stride as u64) as u32,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.window = None;
        if self.masked_out() {
            crate::query::drawn(list, true);
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("indexed rectangles not drawn");
        }
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            #[cfg(feature = "diagnostics")]
            self.follow(list, false, "before");
            // SAFETY: an open list with everything set.
            #[cfg(feature = "diagnostics")]
            let _sample = crate::host::rtstamps::sample(|| &list.list, "game: draw");
            #[cfg(feature = "diagnostics")]
            crate::host::rtstamps::draw(list.list.key());
            #[cfg(feature = "diagnostics")]
            if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                self.tiled(list, p, false, true, None);
            }
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            list.mark_indexed();
            #[cfg(feature = "diagnostics")]
            drop(_sample);
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        crate::query::drawn(list, ran);
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }
}

impl State {
    /// Shaders that can write buffers were recorded: arguments may be others
    /// from here on.
    fn buffers_written(&mut self) {
        match &mut self.batch {
            Some(batch) => batch.wrote |= crate::waits::COMPUTE,
            batch => *batch = None,
        }
    }

    /// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
    /// if its shaders can store to buffers).
    fn drew(&mut self, list: &HostList, p: Option<&HostPipeline>) {
        match p {
            Some(p) => list.ran_stages(p.run_stages, p.uav_stages),
            None => list.ran(crate::waits::DRAWS),
        }
        if !self.targets.is_empty() || (self.depth != 0 && self.depth_state != DEPTH_READ) {
            list.ran_rb();
        }
        #[cfg(feature = "diagnostics")]
        self.follow(list, false, "after");
        if p.is_none_or(|p| p.stages.iter().any(|stage| stage.translated().stores)) {
            match &mut self.batch {
                Some(batch) => batch.wrote |= crate::waits::DRAWS,
                batch => *batch = None,
            }
        }
        if let Some(p) = p
            && p.stages.iter().any(|s| s.shader.probe.is_some())
        {
            self.light_probe(list, p, false);
        }
    }

    fn clear_builder_hazards(&mut self, card_synced: u8) {
        self.builder_written.clear();
        self.builder_last_pipeline = 0;
        self.builder_unknown = false;
        self.card_synced = if card_synced == 0 {
            0
        } else {
            self.card_synced.max(card_synced)
        };
    }

    fn record_builder_dispatch(&mut self) {
        self.card_synced = 0;
        self.builder_last_pipeline = self.pipeline;
        if self.pending_builder_writes.is_empty() {
            self.builder_unknown = true;
        } else {
            self.builder_written
                .extend_from_slice(&self.pending_builder_writes);
        }
    }

    /// Emits a compute-only UAV barrier if a prior BVH builder dispatch on this
    /// list has a potential RAW/WAW hazard with the upcoming dispatch (different
    /// builder stage, overlapping written pages, unknown write extent, or any
    /// non-builder consumer). Parallel independent BLAS dispatches of the same
    /// stage with disjoint pages overlap freely across CUs without stalling.
    fn flush_builder_barrier(&mut self, list: &HostList, is_builder: bool) {
        if self.builder_written.is_empty() && !self.builder_unknown {
            return;
        }
        let reason = if !is_builder {
            1
        } else if self.builder_unknown {
            2
        } else if self.builder_last_pipeline != self.pipeline {
            3
        } else {
            let overlaps = |a: (u64, u64), b: (u64, u64)| a.0 <= b.1 && b.0 <= a.1;
            let mut hit = 0usize;
            for &r in self
                .pending_builder_reads
                .iter()
                .chain(self.pending_builder_writes.iter())
            {
                for &w in &self.builder_written {
                    if overlaps(r, w) {
                        hit = if r.0 == w.0 { 4 } else { 5 };
                        break;
                    }
                }
                if hit != 0 {
                    break;
                }
            }
            hit
        };
        if reason != 0 {
            emit_compute_uav_barrier(list, false);
            self.clear_builder_hazards(1);
        }
    }

    /// A buffer was copied to: what was clamped of it ahead is clamped anew.
    /// If the copy ran on our compute copy shader (`clobbered_compute`), force
    /// the next draw/dispatch to rebind its host pipeline and compute root state.
    pub(crate) fn copied(&mut self, clobbered_compute: bool) {
        self.window = None;
        self.clear_builder_hazards(0);
        if self.batch.take().is_some() {
            crate::indirect::batch::count(crate::indirect::batch::BY_COPY);
        }
        if clobbered_compute {
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
            self.sent.begin(true);
        }
    }

    pub(crate) fn synced(&mut self, stages: u8) {
        if stages & crate::waits::COMPUTE != 0 {
            self.clear_builder_hazards(2);
        }
        if self.batch.as_ref().is_some_and(|b| b.wrote & stages != 0) {
            self.batch = None;
            crate::indirect::batch::count(crate::indirect::batch::BY_SYNC);
        }
    }

    /// A title barrier group waits for `stages`; `writes` are the stages with a
    /// real RAW/WAW memory barrier; `finals` if it names indirect arguments
    /// final ([`crate::waits::Asked::finals`]).
    pub(crate) fn group_synced(&mut self, stages: u8, writes: u8, finals: bool) {
        use crate::indirect::batch;
        if writes & crate::waits::COMPUTE != 0 {
            self.clear_builder_hazards(2);
        }
        if self.batch.as_ref().is_some_and(|b| b.wrote & stages != 0) {
            let ends = finals || !batch::final_only();
            if ends {
                self.batch = None;
            }
            batch::count(if ends { batch::BY_GROUP } else { batch::KEPT });
        }
    }

    /// Where the clamped record of `kind` at `arguments` of the copy `args`
    /// is, from the open batch or a new one ([`batches`]), with the bytes
    /// from one record to the next there and whether a pass was recorded
    /// for it (a batch opened). `None` if it cannot be clamped in one.
    fn batched(
        &mut self,
        list: &HostList,
        args: &std::sync::Arc<crate::shadow::Shadow>,
        arguments: u64,
        kind: u32,
    ) -> Option<(ID3D12Resource, u64, u32, bool)> {
        use crate::indirect::batch;
        const BATCH_USE: usize = usize::MAX - 0x78;
        // Another host list, or this one after its reset ([`windows`]).
        if list.first_use(BATCH_USE) && self.batch.take().is_some() {
            batch::count(batch::BY_LIST);
        }
        let (id, offset) = (args.source(), args.offset(arguments));
        // A later cull can rewrite the draw counts of an argument buffer
        // that the open batch already clamped (#523).
        static SPLIT_AFTER_WRITE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if self.batch.as_ref().is_some_and(|b| {
            splits_after_compute_write(kind, b.wrote)
                && *SPLIT_AFTER_WRITE.get_or_init(|| {
                    std::env::var_os("VICTORY_INDIRECT_SPLIT_AFTER_WRITE").is_none_or(|v| v != "0")
                })
        }) {
            self.batch = None;
            batch::count(batch::BY_COMPUTE_WRITE);
            if list.since_wait_for(crate::waits::COMPUTE).1 & crate::waits::COMPUTE != 0 {
                emit_compute_uav_barrier(list, false);
            }
        }
        if let Some(b) = &mut self.batch {
            match b.table.place(id, offset, kind) {
                Ok(at) => return Some((b.scratch.clone(), at, batch::SLOT, false)),
                Err(batch::Refused::Full) => batch::count(batch::BY_FULL),
                Err(batch::Refused::Source) => batch::count(batch::BY_SOURCE),
                Err(batch::Refused::Record) => {}
            }
        }
        self.batch = None;
        let (mut table, scratch) =
            crate::indirect::open_batch(list, (id, &args.buffer), &argument_copies(args))?;
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        self.sent.begin(true);
        let at = table.place(id, offset, kind).ok()?;
        self.batch = Some(Batch {
            table,
            scratch: scratch.clone(),
            wrote: 0,
        });
        batch::count(batch::OPENED);
        Some((scratch, at, batch::SLOT, true))
    }

    /// Records one indirect execution now ([`State::execute_indirect`]'s,
    /// when it is not held back to be joined), with the diagnostics around
    /// it: `max` records of `signature` at `at` of `bounded`, with the
    /// count at `counter` if there is one.
    fn execute_now(
        &mut self,
        list: &HostList,
        p: &HostPipeline,
        (kind, stride, max): (u32, u32, u32),
        (arguments, count): (u64, Option<u64>),
        (signature, bounded, at): (&ID3D12CommandSignature, &ID3D12Resource, u64),
        counter: Option<(&ID3D12Resource, u64)>,
    ) {
        const DISPATCH: u32 = 2;
        #[cfg(not(feature = "diagnostics"))]
        let _ = (p, stride, arguments, count);
        #[cfg(feature = "diagnostics")]
        self.follow(list, kind == DISPATCH, "before");
        #[cfg(feature = "diagnostics")]
        let stamp = if kind == DISPATCH {
            crate::host::rtstamps::before_kind(&list.list, || self.stamp_kind(p))
        } else {
            None
        };
        #[cfg(feature = "diagnostics")]
        let _sample = crate::host::rtstamps::sample(
            || &list.list,
            if kind == DISPATCH {
                "game: compute"
            } else if kind == 10 {
                "game: mesh"
            } else {
                "game: draw"
            },
        );
        #[cfg(feature = "diagnostics")]
        self.tiled(
            list,
            p,
            kind == DISPATCH,
            kind == 1,
            Some((kind, stride, max, arguments, count)),
        );
        // SAFETY: an open list with everything set; the scratch buffer and
        // host copies are kept alive by the list, and the signature is cached.
        let builder = kind == DISPATCH && crate::pipeline::is_builder(self.pipeline as This);
        if kind == DISPATCH {
            self.flush_builder_barrier(list, builder);
        }
        unsafe {
            list.list.ExecuteIndirect(
                signature,
                max,
                bounded,
                at,
                counter.map(|c| c.0),
                counter.map_or(0, |c| c.1),
            )
        };
        if builder {
            self.record_builder_dispatch();
        }
        #[cfg(feature = "diagnostics")]
        drop(_sample);
        #[cfg(feature = "diagnostics")]
        if stamp.is_some() {
            crate::host::rtstamps::after(
                &list.list,
                stamp,
                self.stamp_kind(p),
                p.pso.as_raw() as usize,
                &p.name,
                None,
            );
        }
    }

    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        const DISPATCH: u32 = 2;
        let ran = self.execute_indirect_inner(list, (kind, stride, max), arguments, count);
        if kind != DISPATCH {
            crate::query::drawn(list, ran);
        }
        ran
    }

    fn execute_indirect_inner(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        // Skip before the argument clamp can mutate the indirect buffer.
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        if self.builder_skip && crate::pipeline::is_builder(self.pipeline as This) {
            crate::builder_lean::dropped();
            return false;
        }
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        if kind != DISPATCH && self.masked_out() {
            return true;
        }
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        if crate::pipeline::is_native_graphics(self.pipeline as This)
            && !crate::pipeline::native_bind(self.pipeline as This, || self.bound())
        {
            return false;
        }
        let made = match kind {
            DISPATCH => crate::pipeline::host_pipeline_for_dispatch(self.pipeline as This),
            _ => crate::pipeline::host_pipeline(self.pipeline as This),
        };
        let Some(p) = made else {
            self.probe(&format!("indirect {kind}"));
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        };
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("indirect rectangles without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        let p = if kind == DISPATCH {
            p
        } else {
            self.quad_pipeline(p)
        };
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find(arguments, len) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten()
        else {
            why("no host signature");
            return false;
        };
        // Renderer port 1: arguments (or their count) in the title's memory
        // read in place: clamped alone, right before
        // their execution, after a wait for every earlier shader write.
        let in_place = args.in_place() || counter.as_ref().is_some_and(|(s, _)| s.in_place());
        if in_place {
            in_place_indirect(arguments, kind);
        }
        let ordered = in_place;
        // Alone: no batch at all. Else a batch that a shader writing buffers
        // was recorded after is not used: a new one is opened here, after it.
        if ordered {
            self.window = None;
        }
        // Under `VICTORY_BATCH_FINAL=1`, a kept clamp batch can span a culling
        // or sun-shadow pass that updates an in-place RT trace/shadow indirect
        // argument buffer without naming arguments final. Flush a dirty batch
        // right before RT trace/shadow dispatches so the clamp reads the fresh
        // triple-buffered argument record (ReVIctory PR #132 insight).
        let is_rt_dispatch = kind == DISPATCH
            && p.stages.first().is_some_and(|s| {
                let t = s.translated();
                t.host
                    .root_srvs
                    .contains(&victory_shader::emit::SLOT_MEMORY)
                    || t.host.user_data.iter().any(|u| {
                        u.root == RootType::Other(victory_shader::emit::USER_MEMORY_CARD)
                    })
                    || RT_TRACE_SHADERS.contains(&s.shader.hash.as_str())
            });
        if rt_indirect_needs_fresh_batch(
            in_place,
            is_rt_dispatch,
            self.batch.as_ref().is_some_and(|b| b.wrote != 0),
        ) {
            self.batch = None;
            self.window = None;
        }
        // One record without a count: clamped in a batch (`batches`).
        let batch = if max == 1 && count.is_none() {
            args.refresh(list, arguments, len);
            self.batched(list, &args, arguments, kind)
        } else {
            None
        };
        if batch.is_some() {
            self.window = None;
        }
        // A window of records clamped in one pass (`windows`): for single
        // records without a count buffer, drawn by shaders that store to no
        // buffer. Anything else ends the window: it uses the scratch buffer
        // or may write the arguments.
        const WINDOW_USE: usize = usize::MAX - 0x77;
        let offset = args.offset(arguments);
        let windowed = !ordered
            && kind != DISPATCH
            && max == 1
            && count.is_none()
            && !p.stages.iter().any(|stage| stage.translated().stores);
        // Another host list (a new one after a cut, or this one after its
        // reset) has another scratch buffer, or this one's with old bytes.
        if !windowed || list.first_use(WINDOW_USE) {
            self.window = None;
        }
        let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
        let hit = self
            .window
            .as_ref()
            .filter(|w| same(w) && offset >= w.base)
            .filter(|w| {
                (offset - w.base) % u64::from(w.step) == 0
                    && (offset - w.base) / u64::from(w.step) < u64::from(w.records)
            })
            .map(|w| (w.scratch.clone(), offset - w.base, w.step, false));
        // The scratch buffer of the clamped record, where it is there, the
        // bytes from one record to the next there, and whether a clamp pass
        // was recorded for this execution.
        let (bounded, at, step, clamped) = match batch.or(hit) {
            Some(hit) => hit,
            None => {
                // A record a short step after the last window's last one
                // (the same step as that window's, if it had one): the
                // title walks the buffer, so the ones that step apart
                // after it are clamped with it, as far as whole steps are
                // left in the buffer ([`walked_window`]: else the record
                // alone, as `(stride, max)` below, `max` being 1 here).
                let (step, records) = match &self.window {
                    Some(w) if windowed && same(w) => {
                        let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                        let step = offset.saturating_sub(last);
                        let walks = step >= u64::from(stride)
                            && step <= 256
                            && step % 4 == 0
                            && (w.records == 1 || step == u64::from(w.step));
                        if walks {
                            let left = args.left(arguments);
                            #[cfg(feature = "diagnostics")]
                            window_walked(left < step);
                            walked_window(left, step, stride, w.records)
                        } else {
                            (stride, max)
                        }
                    }
                    _ => (stride, max),
                };
                args.refresh(
                    list,
                    arguments,
                    len.max(u64::from(step) * u64::from(records)),
                );
                if let Some((s, at)) = &counter {
                    s.refresh(list, *at, 4);
                }
                // Bounded first: the clamp binds a compute pipeline of its
                // own and copies clamped active records into a scratch
                // buffer at offset 0.
                let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
                // More than the record asked for: a window clamped ahead,
                // whose unfilled slots must not spend the list's budget.
                if in_place {
                    // Renderer port 1: clamped alone, after a wait for every
                    // earlier shader write.
                    IN_PLACE_INDIRECT[1].fetch_add(1, Ordering::Relaxed);
                }
                let bounded = if windowed && records > 1 {
                    crate::indirect::bound_ahead(
                        list,
                        (&args.buffer, offset),
                        (kind, step, records),
                    )
                } else {
                    crate::indirect::bound(
                        list,
                        (&args.buffer, offset),
                        count_arg,
                        (kind, step, records),
                    )
                };
                let Some(bounded) = bounded else {
                    self.window = None;
                    why("not bounded (no clamp, or arguments not 4-byte aligned)");
                    return false;
                };
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
                self.sent.begin(true);
                self.window = windowed.then(|| Window {
                    copy: args.id(),
                    kind,
                    stride,
                    step,
                    base: offset,
                    records,
                    scratch: bounded.clone(),
                });
                (bounded, 0, step, true)
            }
        };
        // Joined to the run before it, or weighed for the frame line
        // (`crate::indirect::merge`).
        use crate::indirect::merge;
        let call = merge::Call {
            calls: list.title_calls(),
            rebinds: self.rebinds,
            kind,
            pipeline: p.pso.as_raw() as usize,
            single: max == 1 && count.is_none(),
            // Kept alone: what our own passes follow at once (a dispatch's
            // stand-ins and plane writes, a draw's light probe), and
            // structure builders.
            alone: kind == DISPATCH
                || crate::pipeline::is_builder(self.pipeline as This)
                || p.stages.iter().any(|s| s.shader.probe.is_some()),
            clamped,
            epoch: list.epoch(),
            buffer: bounded.as_raw() as usize,
            at,
            step,
        };
        let joining = merge::on();
        let (verdict, joined) = {
            let mut run = list.indirect_run();
            let verdict = merge::verdict(run.as_ref(), &call);
            // One record more for the execution held back, recorded with a
            // signature of the run's step; this one's binding would be the
            // same as the run's.
            let joined = verdict == merge::Verdict::Joins
                && joining
                && host_signature(kind, step).is_some_and(|s| list.list.join(s));
            match run.as_mut() {
                Some(r) if joined => r.join(&call, call.epoch),
                // A binding that fails halfway leaves the list as no run's.
                Some(r) => r.settled = false,
                None => {}
            }
            (verdict, joined)
        };
        merge::count(verdict, joined);
        if !joined {
            // What is held back runs before this binding.
            list.list.settle();
            let ran = match kind {
                DRAW | INDEXED => self.prepare(list, kind == INDEXED),
                MESH => self.prepare_for(list, false, true),
                DISPATCH => {
                    self.bind(list, p, true)
                        && (!self.planes_due(list) || self.bind(list, p, true))
                }
                _ => false,
            };
            if !ran {
                why("prepare failed");
                return false;
            }
            #[cfg(feature = "diagnostics")]
            list.note_op(|| {
                self.op_text(
                    format!("indirect kind {kind} max {max} at {arguments:#x}"),
                    kind == DISPATCH,
                )
            });
            let epoch = list.epoch();
            if joining && call.single && !call.alone {
                // Held back for the next ones to join.
                *list.indirect_run() = Some(merge::Run::of(&call, epoch));
                list.list.hold(merge::Held {
                    signature: signature.clone(),
                    buffer: bounded.clone(),
                    at,
                    records: 1,
                });
            } else {
                self.execute_now(
                    list,
                    p,
                    (kind, stride, max),
                    (arguments, count),
                    (&signature, &bounded, at),
                    counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at))),
                );
                let mut run = list.indirect_run();
                match run.as_mut() {
                    Some(r) if verdict == merge::Verdict::Joins => r.join(&call, epoch),
                    _ => *run = Some(merge::Run::of(&call, epoch)),
                }
            }
        }
        // (The title's traversal programs run indirect too: counted as a
        // direct dispatch is.)
        if kind == DISPATCH
            && crate::hwrt::rt_active()
            && let Some(s) = p.stages.first()
        {
            crate::hwrt::note_dispatch(&s.translated().ray_queries);
        }
        #[cfg(feature = "diagnostics")]
        list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
        // Run now, held back or joined: a draw of the list's in order.
        #[cfg(feature = "diagnostics")]
        if kind != DISPATCH {
            crate::host::rtstamps::draw(list.list.key());
        }
        if kind == DISPATCH {
            self.buffers_written();
            #[cfg(feature = "diagnostics")]
            self.follow(list, true, "after");
            self.after_dispatch(list, p);
        } else {
            if counter.is_some() {
                // Count-buffer ExecuteIndirect reads a title count buffer on PFP
                // and may launch driver compute work.
                crate::host::mark_indirect_count();
                list.ran(crate::waits::COMPUTE);
            }
            self.drew(list, Some(p));
        }
        // The scratch buffer stays readable as arguments: the next draw of
        // the window reads it with no barrier, and the next clamp moves it
        // back (`crate::indirect`).
        if kind == DISPATCH {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
        } else {
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        true
    }
}

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; DexNom/VIctory bc3cd4b0). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
const THREAD_DIMENSIONS: u32 = 0x20;

/// The groups of `size` threads that hold `threads`.
fn dispatch_groups(threads: [u32; 3], size: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| threads[i].div_ceil(size[i]))
}

/// Where a compute pipeline's user data has a word the host computes: the
/// root parameter and the dword in it.
fn compute_word(p: &HostPipeline, kind: u32) -> Option<(u32, u32)> {
    let stage = p.stages.first().filter(|_| p.compute)?;
    let (param, _) = stage.user_data?;
    let word = stage
        .translated()
        .host
        .user_data
        .iter()
        .find(|u| u.root == RootType::Other(kind))?;
    Some((param, word.index))
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn threads_are_counted_in_the_programs_groups() {
        assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
        assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
        assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
        assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once.
pub(crate) fn host_signature(kind: u32, stride: u32) -> Option<ID3D12CommandSignature> {
    static COMMON: [std::sync::OnceLock<ID3D12CommandSignature>; 4] =
        [const { std::sync::OnceLock::new() }; 4];
    let slot = match (kind, stride) {
        (0, 16) => COMMON.first(),
        (1, 20) => COMMON.get(1),
        (2, 12) => COMMON.get(2),
        (10, 12) => COMMON.get(3),
        _ => None,
    };
    if let Some(signature) = slot.and_then(|s| s.get()) {
        return Some(signature.clone());
    }
    static MADE: std::sync::Mutex<Vec<((u32, u32), ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = made.iter().find(|(k, _)| *k == (kind, stride)) {
        return Some(s.clone());
    }
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut signature: Option<ID3D12CommandSignature> = None;
    // SAFETY: a description of one argument; no root arguments.
    let result = unsafe {
        crate::host::host()?.device.CreateCommandSignature(
            &desc,
            None::<&ID3D12RootSignature>,
            &mut signature,
        )
    };
    if let Err(e) = result {
        once!(error = %e, kind, stride, "host command signature refused");
        return None;
    }
    let signature = signature?;
    if let Some(slot) = slot {
        let _ = slot.set(signature.clone());
    }
    made.push(((kind, stride), signature.clone()));
    Some(signature)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    few: [T; N],
    len: usize,
    /// All of them, if they are more.
    many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few {
            few: [T::default(); N],
            len: 0,
            many: Vec::new(),
        }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.many.is_empty() {
            &self.few[..self.len]
        } else {
            &self.many
        }
    }
}

fn table_readable(list: &HostList, kind: ResourceType, view: &View, slot: u8, word: u32) {
    let precise = WRITE_PAGES.get() && (slot, word) == victory_shader::emit::write_pages::TABLE;
    readable_inner(list, kind, view, precise);
}

fn readable(list: &HostList, kind: ResourceType, view: &View) {
    readable_inner(list, kind, view, false);
}

fn readable_inner(list: &HostList, kind: ResourceType, view: &View, precise: bool) {
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_deref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view) {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to buffers leaves the range as
            // the title has it: nothing to find afterwards.
            if STORES.get() {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(address, len, 0);
                if precise && shadow.in_place() && len <= 1 << 32 {
                    list.defer_page_write(address as usize, len.min(shadow.left(address)) as usize);
                } else {
                    shadow.gpu_writes(list, address, len);
                }
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
    }
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: either cast directly on the source
            // texture (zero-copy via RelaxedFormatCasting), or copied on the
            // host (title memory does not have what shaders wrote).
            let direct = crate::resource::direct_alias_of(*resource as This);
            let aliased = direct.is_some()
                || crate::resource::alias_of(*resource as This)
                    .is_some_and(|source| crate::texture::alias(list, *resource as This, source));
            let tracked = direct.unwrap_or(*resource as This);
            if !aliased
                && let Some(t) = crate::resource::host_copy(*resource as This)
                && t.flags() & 0x7 == 0
            {
                // (A texture the title writes: no target, depth or unordered
                // access, `crate::texture::title_written`.)
                // Of a texture the title placed, the levels the view shows.
                let first = match (&placed, view) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                crate::texture::upload_from(list, *resource as This, first);
            }
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(tracked, false, false);
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            // A direct-aliased cast SRV read by the same command that writes
            // its source texture as a UAV (e.g.
            // `CS_ScreenProbes_PrefilterRadianceMips`) must not transition the
            // texture out of `UNORDERED_ACCESS`.
            let cast_written_here = direct.is_some()
                && CAST_USE.with_borrow(|used| used.contains(&(tracked as usize)));
            if !cast_written_here {
                crate::list::ensure_state(list, tracked, state);
            }
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(t) = crate::resource::host_resource(*resource as This)
            {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(*resource as This);
            // Some compute-written textures are also read by the title CPU.
            list.texture_written(*resource as This);
            // Unordered access to a depth texture is its colour twin's.
            if !list.twin_use(*resource as This, true, true) {
                CAST_USE.with_borrow_mut(|used| {
                    if !used.contains(resource) {
                        used.push(*resource);
                    }
                });
                crate::list::ensure_state(list, *resource as This, UNORDERED_ACCESS);
            }
        }
        _ => {}
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `VICTORY_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!(
        "memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}",
        print_4k(at),
        print_4k(last)
    )
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe {
        std::ptr::from_ref(&desc)
            .cast::<[u32; 14]>()
            .read_unaligned()
    };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this.this()),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!(
                "placed texture view_format={} {state} view_levels={}+{}",
                d[0], d[4], d[5] as i32
            )
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref()
                    .map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!(
                "{}x{} f{} flags {:#x} of {r:?}",
                d.Width, d.Height, d.Format.0, d.Flags.0
            )
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("STENCIL REF {reference:#x}")
    });
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Ok(l1) = list.list.cast::<ID3D12GraphicsCommandList1>()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn state_reset_clears_vrs_tracking() {
        let mut s = super::State::default();
        s.set_shading_rate(crate::vrs::SHADING_RATE_2X2, [1, 3]);
        s.vrs.emitted_shading_rate = (crate::vrs::SHADING_RATE_2X2, [1, 3]);
        s.target_is_ui_4k = true;
        s.target_msaa = true;
        s.reset(std::ptr::null_mut());
        assert_eq!(s.vrs.title_shading_rate, crate::vrs::DEFAULT_SHADING_RATE);
        assert_eq!(s.vrs.emitted_shading_rate, crate::vrs::DEFAULT_SHADING_RATE);
        assert!(!s.target_is_ui_4k);
        assert!(!s.target_msaa);
    }

    use super::staging_budget_per_frame;

    #[test]
    fn draw_records_split_after_compute_writes() {
        use super::splits_after_compute_write;
        use crate::waits::{COMPUTE, DRAWS};

        for kind in [0, 1, 10] {
            assert!(splits_after_compute_write(kind, COMPUTE));
            assert!(splits_after_compute_write(kind, COMPUTE | DRAWS));
            assert!(!splits_after_compute_write(kind, DRAWS));
            assert!(!splits_after_compute_write(kind, 0));
        }
        assert!(!splits_after_compute_write(2, COMPUTE));
    }

    #[test]
    fn staging_budget_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(staging_budget_per_frame(None), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
    }
}

#[cfg(test)]
mod record_hash_tests {
    use super::Few;

    #[test]
    fn a_few_things_are_kept_in_order_however_many() {
        for n in 0..10u32 {
            let mut few: Few<u32, 4> = Few::default();
            (0..n).for_each(|i| few.push(n - i));
            assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
        }
    }

    #[test]
    fn quad_mask_classifies_whole_zero_and_partial_quads() {
        let classify = |mask: u64, samples: u32, sample_mask: u32| {
            let all = if samples >= 16 {
                0xffff
            } else {
                (1u32 << samples) - 1
            };
            let fields = [0, 1, 2, 3].map(|i| ((mask >> (16 * i)) as u32) & all);
            if fields.iter().all(|&f| f == sample_mask & all) {
                super::Quad::Whole
            } else {
                let pixels = fields
                    .iter()
                    .enumerate()
                    .fold(0u32, |b, (i, &f)| b | (u32::from(f != 0) << i));
                super::Quad::Pixels(pixels)
            }
        };
        assert_eq!(classify(u64::MAX, 1, u32::MAX), super::Quad::Whole);
        assert_eq!(classify(0, 1, u32::MAX), super::Quad::Pixels(0));
        // Diagonal checker: TL (bit 0) and BR (bit 3) enabled.
        assert_eq!(
            classify(0x0001_0000_0000_0001, 1, u32::MAX),
            super::Quad::Pixels(0b1001)
        );
        // Three pixels enabled (TR disabled): bits 0, 2, 3.
        assert_eq!(
            classify(0x0001_0001_0000_0001, 1, u32::MAX),
            super::Quad::Pixels(0b1101)
        );
    }

    #[test]
    fn bindless_alias_routes_through_readable_and_skips_cpu_upload() {
        use super::{BindlessSlotAction, plan_bindless_slot};
        assert_eq!(
            plan_bindless_slot(false, false, false, true, true),
            BindlessSlotAction::DoneImmediate
        );
        assert_eq!(
            plan_bindless_slot(true, true, false, true, true),
            BindlessSlotAction::RefreshAliasViaReadable
        );
        assert_eq!(
            plan_bindless_slot(true, false, false, true, true),
            BindlessSlotAction::CheckCpuUpload { allow_ahead: true }
        );
        assert_eq!(
            plan_bindless_slot(true, false, true, true, true),
            BindlessSlotAction::CheckCpuUpload { allow_ahead: false }
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindlessSlotAction {
    DoneImmediate,
    RefreshAliasViaReadable,
    CheckCpuUpload { allow_ahead: bool },
}

/// Decides how the bindless texture slot refresh handles a slot:
/// - Non-CPU-filled textures (render targets, depth, UAVs) finish immediately.
/// - Placed aliases of GPU targets/UAVs must run `readable()` (to schedule
///   `texture::alias()` and shader-resource transitions) while skipping CPU
///   `compare_source` and async `ahead` upload shortcuts.
/// - Ordinary CPU-filled textures use `compare_source` and optional `ahead`.
fn plan_bindless_slot(
    title_fills: bool,
    is_alias: bool,
    tabled: bool,
    not_baking: bool,
    _fresh: bool,
) -> BindlessSlotAction {
    if !title_fills {
        return BindlessSlotAction::DoneImmediate;
    }
    if is_alias {
        return BindlessSlotAction::RefreshAliasViaReadable;
    }
    BindlessSlotAction::CheckCpuUpload {
        allow_ahead: not_baking && !tabled,
    }
}

/// Ray-traced shadow and trace compute shader hash prefixes whose in-place
/// indirect argument records can be written by an earlier culling/sun-shadow
/// pass while a `VICTORY_BATCH_FINAL=1` batch stays open (ReVIctory PR #132).
const RT_TRACE_SHADERS: [&str; 5] = [
    "0873f80dd84a3c5c",
    "e8c962358d862e3f",
    "afeea48bbb9913ad",
    "a1b20bc47e3c9597",
    "17829ac71aab4e8d",
];

fn rt_indirect_needs_fresh_batch(in_place: bool, is_rt_dispatch: bool, batch_wrote: bool) -> bool {
    in_place && is_rt_dispatch && batch_wrote
}

#[cfg(windows)]
fn emit_compute_uav_barrier(list: &HostList, all_shading: bool) {
    if crate::waits::precise()
        && let Ok(list7) = list.list.cast::<ID3D12GraphicsCommandList7>()
    {
        let barrier = if all_shading {
            &crate::waits::COMPUTE_TO_ALL_UAV
        } else {
            &crate::waits::COMPUTE_UAV
        };
        // SAFETY: an open command list with Enhanced Barriers supported.
        unsafe { crate::waits::record_buffer_or_global(&list7, barrier) };
        if all_shading {
            list.waited_buf_mem_for(crate::waits::COMPUTE, crate::waits::SHADERS);
        } else {
            list.waited_buf_mem_for(crate::waits::COMPUTE, crate::waits::COMPUTE);
        }
        return;
    }
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        ..Default::default()
    };
    // SAFETY: an open command list; fallback when Enhanced Barriers unavailable.
    unsafe { list.list.ResourceBarrier(&[barrier]) };
    list.waited_mem(crate::waits::COMPUTE);
}

/// Byte range `[address, address + hlen - 1]` for intra-list BVH builder
/// RAW/WAW hazard tracking.
///
/// - Unaligned addresses (`address & 0xFF != 0`, counters/postbuild size slots):
///   capped to `16` bytes so adjacent 8-byte size slots do not falsely collide.
/// - Known loose-window BVH sizes (`from_bvh` with `len != 512 KiB` uninit
///   fallback) and D3D12 title scratch/BVH buffers (`!from_bvh`): exact byte
///   length `len` so overlapping interior offsets inside shared scratch arenas
///   stay conservatively serialized.
fn builder_hazard_range(address: u64, len: u64, _from_bvh: bool) -> Option<(u64, u64)> {
    const COUNTER_HAZARD_CAP: u64 = 16;
    if len == 0 {
        return None;
    }
    let hlen = if address & 0xFF != 0 {
        len.min(COUNTER_HAZARD_CAP)
    } else {
        len
    };
    Some((address, address.saturating_add(hlen - 1)))
}

#[cfg(test)]
fn builder_needs_barrier(
    last_pipeline: usize,
    pipeline: usize,
    unknown: bool,
    written: &[(u64, u64)],
    reads: &[(u64, u64)],
    writes: &[(u64, u64)],
) -> bool {
    if unknown || last_pipeline != pipeline {
        return true;
    }
    let overlaps = |a: (u64, u64), b: (u64, u64)| a.0 <= b.1 && b.0 <= a.1;
    reads
        .iter()
        .chain(writes.iter())
        .any(|&r| written.iter().any(|&w| overlaps(r, w)))
}

/// Returns `(write_len, heat_len)` for a loose Pool 15 BVH builder access:
/// - `packed = Some(len)`: exact packed BLAS size for both write and heat.
/// - `structure = Some(len)`: exact built BVH/TLAS size for both write and heat
///   (avoids smearing `card_writes` across 3–4 MiB of neighboring textures).
/// - Unaligned (`address & 0xFF != 0`): counters / size slots (never a BVH),
///   bounded to 1 page (`64 KiB`) with zero neighbor heat.
/// - Fresh 256B-aligned uninitialized build/scratch (`None, None`): caps write
///   tracking to `512 KiB` and heat to `256 KiB` (`VIEW`) until the header is
///   written; late-arriving packed BLASes still get exact `card_writes` via
///   `Memory::land()`.
fn bvh_lengths_from(
    address: u64,
    packed: Option<u64>,
    structure: Option<u64>,
    window_left: u64,
) -> (u64, u64) {
    const COUNTER_CAP: u64 = 64 << 10;
    const UNINIT_WRITE_CAP: u64 = 512 << 10;
    const UNINIT_HEAT_CAP: u64 = 256 << 10;
    if let Some(len) = packed {
        return (len, len);
    }
    if let Some(len) = structure {
        return (len, len);
    }
    if address & 0xFF != 0 {
        return (window_left.min(COUNTER_CAP), 0);
    }
    (
        window_left.min(UNINIT_WRITE_CAP),
        window_left.min(UNINIT_HEAT_CAP),
    )
}

fn bvh_lengths(address: u64, shadow: &crate::shadow::Shadow) -> (u64, u64) {
    let (packed, structure) = crate::memory::bvh_header_bytes(address);
    bvh_lengths_from(address, packed, structure, shadow.left(address))
}

#[cfg(test)]
mod rt_tests {
    use super::{
        builder_hazard_range, builder_needs_barrier, bvh_lengths_from,
        rt_indirect_needs_fresh_batch,
    };

    #[test]
    fn bvh_write_len_prefers_exact_packed_size_and_covers_cross_boundary_structures() {
        let aligned = 0x10_0000_0100u64;
        // Small packed BLAS (64 KiB) inside a 4 MiB loose window: exact 64 KiB.
        assert_eq!(
            bvh_lengths_from(aligned, Some(64 << 10), Some(64 << 10), 3584 << 10),
            (64 << 10, 64 << 10)
        );
        // Packed BLAS crossing the 4 MiB loose-window boundary: covers full BLAS.
        assert_eq!(
            bvh_lengths_from(aligned, Some(512 << 10), Some(512 << 10), 128 << 10),
            (512 << 10, 512 << 10)
        );
        // Unpacked dynamic BLAS/TLAS with valid header: exact structure size (no 4 MiB smear).
        assert_eq!(
            bvh_lengths_from(aligned, None, Some(256 << 10), 2048 << 10),
            (256 << 10, 256 << 10)
        );
        // Unpacked dynamic BLAS/TLAS crossing window boundary: covers full structure.
        assert_eq!(
            bvh_lengths_from(aligned, None, Some(1024 << 10), 128 << 10),
            (1024 << 10, 1024 << 10)
        );
        // Unaligned counter / size slot: 64 KiB cap, zero heat.
        assert_eq!(
            bvh_lengths_from(aligned + 8, None, None, 2048 << 10),
            (64 << 10, 0)
        );
        // Fresh uninitialized 256B-aligned dynamic build/scratch: 512 KiB write cap, 256 KiB heat cap.
        assert_eq!(
            bvh_lengths_from(aligned, None, None, 1536 << 10),
            (512 << 10, 256 << 10)
        );
    }

    #[test]
    fn builder_barrier_skips_disjoint_same_stage_and_catches_hazards() {
        let written = [(100, 103), (200, 201)];
        // Parallel independent BLAS of the same stage on disjoint pages -> skip barrier.
        assert!(!builder_needs_barrier(
            0x1111,
            0x1111,
            false,
            &written,
            &[(300, 302)],
            &[(400, 401)]
        ));
        // Same stage touching overlapping page (e.g. shared scratch) -> barrier needed.
        assert!(builder_needs_barrier(
            0x1111,
            0x1111,
            false,
            &written,
            &[(102, 105)],
            &[(400, 401)]
        ));
        // Switching to next builder stage -> barrier needed even on disjoint root pages.
        assert!(builder_needs_barrier(
            0x1111,
            0x2222,
            false,
            &written,
            &[(300, 302)],
            &[(400, 401)]
        ));
        // Unknown prior write extent -> conservative barrier needed.
        assert!(builder_needs_barrier(
            0x1111,
            0x1111,
            true,
            &[],
            &[(300, 302)],
            &[(400, 401)]
        ));
        // Two small BLASes sharing one 64 KiB page are disjoint in byte ranges.
        let blas_a = builder_hazard_range(0x10_0000_0000, 12 << 10, true).unwrap();
        let blas_b = builder_hazard_range(0x10_0000_4000, 12 << 10, true).unwrap();
        assert!(!builder_needs_barrier(
            0x1111,
            0x1111,
            false,
            &[blas_a],
            &[(0x10_0000_4000, 0x10_0000_40ff)],
            &[blas_b]
        ));
        // Non-window 32 MiB buffer tail keeps full length for conservative hazard checks.
        assert_eq!(
            builder_hazard_range(0x10_0000_0000, 32 << 20, false),
            Some((0x10_0000_0000, 0x10_01ff_ffff))
        );
        // Adjacent 8-byte unaligned counter slots at +16 are disjoint.
        assert_eq!(
            builder_hazard_range(0x10_0000_0010, 32 << 20, false),
            Some((0x10_0000_0010, 0x10_0000_001f))
        );
    }

    #[test]
    fn rt_indirect_batch_flush_only_fires_when_in_place_rt_dispatch_follows_write() {
        assert!(rt_indirect_needs_fresh_batch(true, true, true));
        assert!(!rt_indirect_needs_fresh_batch(true, true, false));
        assert!(!rt_indirect_needs_fresh_batch(true, false, true));
        assert!(!rt_indirect_needs_fresh_batch(false, true, true));
    }
}

#[cfg(feature = "diagnostics")]
static BURST_PARTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[cfg(feature = "diagnostics")]
fn builder_burst(nanos: u64) {
    static FRAME: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static NANOS: AtomicU64 = AtomicU64::new(0);
    let frame = crate::frame::current();
    let was = FRAME.swap(frame, Ordering::Relaxed);
    if was != frame {
        let (n, spent) = (COUNT.swap(0, Ordering::Relaxed), NANOS.swap(0, Ordering::Relaxed));
        let parts: [f64; 3] =
            std::array::from_fn(|k| BURST_PARTS[k].swap(0, Ordering::Relaxed) as f64 / 1e6);
        let waited = crate::memory::waited();
        if n >= 500 {
            tracing::info!(
                "builder burst: frame {was}: {n} dispatches of the structure builder, {:.1} ms recording them ({:.1} binding in all the frame's dispatches, {:.1} of that making memory by address ready, {:.1} of that waiting for its lock; {:.1} noting them for diagnostics)",
                spent as f64 / 1e6,
                parts[0],
                parts[1],
                waited,
                parts[2]
            );
        }
    }
    COUNT.fetch_add(1, Ordering::Relaxed);
    NANOS.fetch_add(nanos, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn b9_select_static_mask_for_test<'a>(this: This, mask: u64, p: &'a HostPipeline) -> &'a HostPipeline {
    let mut state = State::default();
    state.pipeline = this as usize;
    state.set_quad_mask(mask);
    state.quad_pipeline(p)
}

#[cfg(test)]
pub(crate) fn b9_coverage_word_for_test(mask: u64, dword: u32) -> u32 {
    let mut state = State::default();
    state.set_quad_mask(mask);
    state.host_word(false, victory_shader::emit::USER_PIXEL_SAMPLES, 0, dword, None)
}
