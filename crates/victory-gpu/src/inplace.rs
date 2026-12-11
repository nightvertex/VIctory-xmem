//! Title memory as the card's own memory: a host heap opened on memory
//! the title already has, and a buffer placed in it, so that shaders read
//! and write the title's bytes themselves and no host copy stands between
//! (the console's one memory). This file holds the opening Direct3D has for
//! a part of an allocation (what `crate::um` opens its arenas with), and
//! the views of the title's sections as the runtime tells of them.
//!
//! What the Direct3D runtime and the kernel answer, measured on this PC
//! with the software adapter (the rules are theirs, not the adapter's;
//! what the card's driver adds is what the probe is for):
//!
//! - `OpenExistingHeapFromAddress` takes the base address of a whole
//!   `VirtualAlloc` allocation and nothing inside it; every page must be
//!   committed and have one protection. Opening locks every page into the
//!   PC's memory at once (256 MiB never touched: 70 ms and 256 MB of
//!   working set).
//! - `OpenExistingHeapFromAddress1` (`ID3D12Device13`) takes any committed
//!   part of an allocation, with the same rule for its pages; parts may
//!   overlap, and the whole may be opened beside them. It also takes a
//!   committed view of a section.
//! - `OpenExistingHeapFromFileMapping` takes a section made with
//!   `SEC_COMMIT` and refuses one made with `SEC_RESERVE`. The heap is
//!   the section, not a
//!   view of it: views may be unmapped, mapped elsewhere or made
//!   read-only, and the section's handle closed, with the heap alive.
//!   Opening it locks nothing (256 MiB: 0.2 ms, no working set).
//! - The heap is a custom heap in the PC's memory (write-back pages, pool
//!   L0), shared and cross-adapter shared, 64 KiB aligned. A buffer in it
//!   must have `ALLOW_CROSS_ADAPTER`; unordered access beside it is taken.
//!   A texture must be row-major with one level. Tile mappings into such
//!   a heap are refused and REMOVE THE DEVICE: never call them.
//! - While a heap opened from an address stands, the title cannot
//!   decommit, release or protect the pages in it (`VirtualFree` and
//!   `VirtualProtect` fail with error 87), nor unmap a view in it. Pages
//!   outside the opened part are free to change.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

/// The unit heaps and placed buffers are cut on, and the console's page.
const K64: usize = 64 << 10;

/// In place now: windows and their bytes, title buffers and their bytes;
/// then, since the start: asks turned down because the memory is a view
/// or not private memory committed whole, because the host refused,
/// because of [`most`]; and what was let go because its memory changed.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// A buffer placed over title memory, and its heap.
pub(crate) struct Placed {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) heap: ID3D12Heap,
    /// The host GPU address of the title memory's first byte.
    pub(crate) gpu: u64,
    /// Bytes from the buffer's first byte to the title memory's first.
    pub(crate) bias: u64,
}

/// Something placed elsewhere (`crate::port`) in the same form: counted as
/// [`place_for`] counts, so that [`gone`] takes it off again.
pub(crate) fn counted(window: bool, bytes: u64) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_add(1, Ordering::Relaxed);
    STATS[at + 1].fetch_add(bytes, Ordering::Relaxed);
}

/// What [`place_for`] gave is gone.
pub(crate) fn gone(window: bool, bytes: u64) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_sub(1, Ordering::Relaxed);
    STATS[at + 1].fetch_sub(bytes, Ordering::Relaxed);
}

/// Title memory `[at, at + len)` is about to show something else, or the
/// title is about to decommit, free or protect it: what is in place there
/// is let go (the tables forget it; its heap goes when the last list and
/// slot that hold it do). Called for memory the runtime maps anew; for
/// the runtime to call before the title's own `VirtualFree` once it takes
/// that call over.
pub fn title_memory_freeing(at: usize, len: usize) {
    if STATS[0].load(Ordering::Relaxed) + STATS[2].load(Ordering::Relaxed) == 0 {
        return;
    }
    let gone = crate::shadow::in_place_let_go(at as u64, len as u64);
    STATS[7].fetch_add(gone, Ordering::Relaxed);
}

pub(crate) fn title_memory_freeing_batch(ranges: &[(usize, usize)]) {
    if ranges.is_empty() || STATS[0].load(Ordering::Relaxed) + STATS[2].load(Ordering::Relaxed) == 0
    {
        return;
    }
    let mut gone = 0u64;
    for &(at, len) in ranges {
        if len != 0 {
            gone += crate::shadow::in_place_let_go(at as u64, len as u64);
        }
    }
    if gone != 0 {
        STATS[7].fetch_add(gone, Ordering::Relaxed);
    }
}

/// Opens a heap on `bytes` of private memory at `at`, a committed part of a
/// `VirtualAlloc` allocation.
pub(crate) fn open(
    device: &ID3D12Device,
    at: usize,
    bytes: usize,
) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: the call takes an address and checks it itself; a refusal is
    // an error code.
    unsafe {
        device
            .cast::<ID3D12Device13>()?
            .OpenExistingHeapFromAddress1(at as *const c_void, bytes)
    }
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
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
    }
}

/// A buffer of `size` bytes at `offset` (a multiple of 64 KiB) of an
/// opened heap, which shaders may read and write, in the common state.
pub(crate) fn place(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    offset: u64,
    size: u64,
) -> windows::core::Result<ID3D12Resource> {
    let mut placed: Option<ID3D12Resource> = None;
    // The heap is cross-adapter shared, so the buffer must say so too.
    let flags =
        D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    // SAFETY: plain creation in a live heap.
    unsafe {
        device.CreatePlacedResource(
            heap,
            offset,
            &buffer_desc(size, flags),
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut placed,
        )?
    };
    placed.ok_or_else(windows::core::Error::empty)
}

// The title's views of its physical pages, as the runtime maps them: the
// census needs them to say which view memory is one run of a section (one
// placed buffer could show it) and which is scattered pages.

static OBSERVED: crate::watch::Bits = crate::watch::Bits::new();

/// Small-or-set collection of virtual 64 KiB page addresses showing one
/// physical page: keeps normal 1..=16-view pages inline in a tiny `Vec` and
/// promotes heavily aliased pages (e.g. `CopyPageMappingsBatchX`
/// `REUSE_SINGLE_TILE` dummy/tail tiles) to a `HashSet` for O(1) insert/remove.
enum ShownPages {
    Small(Vec<usize>),
    Many(std::collections::HashSet<usize>),
}

impl Default for ShownPages {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

impl ShownPages {
    const SMALL_LIMIT: usize = 16;

    fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Many(s) => s.len(),
        }
    }

    fn insert(&mut self, page: usize) {
        match self {
            Self::Small(v) => {
                if v.contains(&page) {
                    return;
                }
                if v.len() < Self::SMALL_LIMIT {
                    v.push(page);
                } else {
                    let mut set = std::collections::HashSet::with_capacity(v.len() * 2);
                    set.extend(v.drain(..));
                    set.insert(page);
                    *self = Self::Many(set);
                }
            }
            Self::Many(s) => {
                s.insert(page);
            }
        }
    }

    fn remove(&mut self, page: usize) {
        match self {
            Self::Small(v) => {
                if let Some(pos) = v.iter().position(|&shown| shown == page) {
                    v.swap_remove(pos);
                }
            }
            Self::Many(s) => {
                s.remove(&page);
            }
        }
    }

    fn to_vec(&self) -> Vec<usize> {
        match self {
            Self::Small(v) => v.clone(),
            Self::Many(s) => s.iter().copied().collect(),
        }
    }

    fn iter(&self) -> ShownPagesIter<'_> {
        match self {
            Self::Small(v) => ShownPagesIter::Small(v.iter()),
            Self::Many(s) => ShownPagesIter::Many(s.iter()),
        }
    }
}

enum ShownPagesIter<'a> {
    Small(std::slice::Iter<'a, usize>),
    Many(std::collections::hash_set::Iter<'a, usize>),
}

impl Iterator for ShownPagesIter<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Small(it) => it.next().copied(),
            Self::Many(it) => it.next().copied(),
        }
    }
}

#[derive(Default)]
struct PhysicalPage {
    shown: ShownPages,
    version: std::sync::atomic::AtomicU64,
    follow: std::sync::atomic::AtomicBool,
    /// The frame a look last set the page's guard again
    /// ([`follow_texture`]; 0: none did), and how many of them in a row
    /// found it broken by a write.
    guarded_at: std::sync::atomic::AtomicU64,
    broken: std::sync::atomic::AtomicU8,
}

fn next_version() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl PhysicalPage {
    fn remapped(&mut self) {
        if *self.version.get_mut() != 0 {
            *self.version.get_mut() = next_version();
        }
    }
}

struct Views {
    /// By address: bytes, the section's handle, the offset in it.
    views: BTreeMap<usize, (usize, usize, u64)>,
    /// By section and byte offset of a 64 KiB page: the address of that
    /// page in every view that shows it. A write through one view of a
    /// page is a write of the bytes every other view shows
    /// (`crate::watch` guards them all).
    pages: BTreeMap<(usize, u64), PhysicalPage>,
    /// Of those, how many are shown more than once.
    pages_twice: usize,
    generation: BTreeMap<usize, u64>,
    runs: BTreeMap<usize, (usize, usize, u64)>,
    watched: std::sync::Mutex<std::collections::BTreeSet<(usize, u64)>>,
}

impl Views {
    fn cut(&mut self, start: usize, end: usize) {
        let before = self
            .runs
            .range(..start)
            .next_back()
            .filter(|(_, r)| r.0 > start);
        let runs: Vec<_> = before
            .into_iter()
            .chain(self.runs.range(start..end))
            .map(|(&base, &r)| (base, r))
            .collect();
        for (base, (to, section, offset)) in runs {
            self.runs.remove(&base);
            if base < start {
                self.runs.insert(base, (start, section, offset));
            }
            if end < to {
                self.runs
                    .insert(end, (to, section, offset + (end - base) as u64));
            }
        }
    }

    fn extend(&mut self, mut start: usize, mut end: usize, section: usize, mut offset: u64) {
        self.cut(start, end);
        if let Some(&(to, s, off)) = self.runs.get(&end)
            && s == section
            && off == offset + (end - start) as u64
        {
            self.runs.remove(&end);
            end = to;
        }
        if let Some((&base, &(to, s, off))) = self.runs.range(..start).next_back()
            && to == start
            && s == section
            && offset == off + (start - base) as u64
        {
            self.runs.remove(&base);
            start = base;
            offset = off;
        }
        self.runs.insert(start, (end, section, offset));
    }
}

/// Read by many threads at once (write faults, landings), changed when the
/// runtime maps or unmaps.
static VIEWS: std::sync::RwLock<Views> = std::sync::RwLock::new(Views {
    views: BTreeMap::new(),
    pages: BTreeMap::new(),
    pages_twice: 0,
    generation: BTreeMap::new(),
    runs: BTreeMap::new(),
    watched: std::sync::Mutex::new(std::collections::BTreeSet::new()),
});

fn views() -> std::sync::RwLockReadGuard<'static, Views> {
    VIEWS.read().unwrap_or_else(|e| e.into_inner())
}

fn views_mut() -> std::sync::RwLockWriteGuard<'static, Views> {
    VIEWS.write().unwrap_or_else(|e| e.into_inner())
}

/// The runtime made a section for physical pages: what was known of one
/// with its handle before is of another section.
pub fn title_memory_section(section: usize) {
    views_mut().generation.insert(section, next_version());
}

/// The runtime lets go of a section, and of its handle: no view the title
/// sees is of it any more.
pub fn title_memory_section_gone(section: usize) {
    views_mut().generation.remove(&section);
}

/// The runtime mapped `[at, at + len)` as a view of `section` from
/// `offset` on. Call after [`crate::title_memory_remapped`] of the range.
pub fn title_memory_view(at: usize, len: usize, section: usize, offset: u64) {
    {
        let mut v = views_mut();
        v.generation.entry(section).or_insert_with(next_version);
        v.extend(at, at + len, section, offset);
        v.views.insert(at, (len, section, offset));
        for k in 0..len.div_ceil(K64) {
            let page = v
                .pages
                .entry((section, offset + (k * K64) as u64))
                .or_default();
            page.remapped();
            if *page.version.get_mut() != 0 {
                OBSERVED.set(at / K64 + k);
            }
            let shown = &mut page.shown;
            let before = shown.len();
            shown.insert(at + k * K64);
            let twice = before < 2 && shown.len() == 2;
            v.pages_twice += usize::from(twice);
        }
    }
    // This view is writable from now on: a guard over the same bytes at
    // another view must look at them again, and the pages are noted written
    // there (`crate::watch`).
    crate::watch::views_mapped(section, offset, len);
}

/// Batched version of [`title_memory_view`]: inserts every `(at, len, section, offset)`
/// under a single `VIEWS` write lock and returns the distinct `(section, offset, len)`
/// spans for batched alias unguarding (`crate::watch::views_mapped_batch`).
pub(crate) fn views_insert_batch(runs: &[(usize, usize, usize, u64)]) -> Vec<(usize, u64, usize)> {
    if runs.is_empty() {
        return Vec::new();
    }
    let mut v = views_mut();
    let mut notify = Vec::with_capacity(runs.len());
    for &(at, len, section, offset) in runs {
        if len == 0 {
            continue;
        }
        v.generation.entry(section).or_insert_with(next_version);
        v.extend(at, at + len, section, offset);
        v.views.insert(at, (len, section, offset));
        let mut aliased = false;
        for k in 0..len.div_ceil(K64) {
            let page = v
                .pages
                .entry((section, offset + (k * K64) as u64))
                .or_default();
            page.remapped();
            if *page.version.get_mut() != 0 {
                OBSERVED.set(at / K64 + k);
            }
            let shown = &mut page.shown;
            let before = shown.len();
            shown.insert(at + k * K64);
            let n_shown = shown.len();
            v.pages_twice += usize::from(before < 2 && n_shown == 2);
            // Pages shown in more than `MANY_VIEWS` are skipped by
            // `views_of_section`; avoid redundant alias notifications for them.
            if (2..=crate::watch::MANY_VIEWS).contains(&n_shown) {
                aliased = true;
            }
        }
        if aliased {
            notify.push((section, offset, len));
        }
    }
    if notify.len() > 1 {
        notify.sort_unstable();
        notify.dedup();
    }
    notify
}

/// Batched version of [`views_gone`]: removes all overlapping views for `ranges`
/// under a single `VIEWS` write lock.
pub(crate) fn views_gone_batch(ranges: &[(usize, usize)]) {
    if ranges.is_empty() {
        return;
    }
    let mut v = views_mut();
    if v.views.is_empty() {
        return;
    }
    let mut gone: Vec<usize> = Vec::new();
    for &(at, len) in ranges {
        if len == 0 {
            continue;
        }
        let end = at.saturating_add(len);
        let first = v
            .views
            .range(..=at)
            .next_back()
            .filter(|(base, view)| *base + view.0 > at)
            .map(|(base, _)| *base);
        gone.extend(first);
        gone.extend(
            v.views
                .range(at.saturating_add(1)..end)
                .map(|(base, _)| *base),
        );
    }
    for base in gone {
        let Some((bytes, section, offset)) = v.views.remove(&base) else {
            continue;
        };
        v.cut(base, base + bytes);
        for k in 0..bytes.div_ceil(K64) {
            let key = (section, offset + (k * K64) as u64);
            if let Some(entry) = v.pages.get_mut(&key) {
                entry.remapped();
                let pages = &mut entry.shown;
                let page = base + k * K64;
                if *entry.version.get_mut() != 0 {
                    OBSERVED.clear(page / K64);
                }
                let before = pages.len();
                pages.remove(page);
                let after = pages.len();
                if after == 0 {
                    let observed = *entry.version.get_mut() != 0;
                    v.pages.remove(&key);
                    if observed {
                        v.watched
                            .get_mut()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&key);
                    }
                }
                v.pages_twice = v
                    .pages_twice
                    .saturating_sub(usize::from(before >= 2 && after < 2));
            }
        }
    }
}

/// What `[at, at + len)` showed is gone ([`crate::title_memory_remapped`]):
/// the views that touch it are forgotten (the runtime tells again those it
/// maps anew).
pub(crate) fn views_gone(at: usize, len: usize) {
    let mut v = views_mut();
    if v.views.is_empty() {
        return;
    }
    let end = at.saturating_add(len);
    let first = v
        .views
        .range(..=at)
        .next_back()
        .filter(|(base, view)| *base + view.0 > at)
        .map(|(base, _)| *base);
    let gone: Vec<usize> = first
        .into_iter()
        .chain(
            v.views
                .range(at.saturating_add(1)..end)
                .map(|(base, _)| *base),
        )
        .collect();
    for base in gone {
        let Some((bytes, section, offset)) = v.views.remove(&base) else {
            continue;
        };
        v.cut(base, base + bytes);
        for k in 0..bytes.div_ceil(K64) {
            let key = (section, offset + (k * K64) as u64);
            if let Some(entry) = v.pages.get_mut(&key) {
                entry.remapped();
                let pages = &mut entry.shown;
                let page = base + k * K64;
                if *entry.version.get_mut() != 0 {
                    OBSERVED.clear(page / K64);
                }
                let before = pages.len();
                pages.remove(page);
                let after = pages.len();
                if after == 0 {
                    let observed = *entry.version.get_mut() != 0;
                    v.pages.remove(&key);
                    if observed {
                        v.watched
                            .get_mut()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&key);
                    }
                }
                v.pages_twice = v
                    .pages_twice
                    .saturating_sub(usize::from(before >= 2 && after < 2));
            }
        }
    }
}

fn visit_texture_pages(
    v: &Views,
    start: usize,
    end: usize,
    mut visit: impl FnMut(&PhysicalPage, (usize, u64), usize, usize),
) -> usize {
    let mut bytes = 0;
    let before = v
        .views
        .range(..start)
        .next_back()
        .filter(|(base, view)| *base + view.0 > start);
    for (&base, &(size, section, offset)) in before.into_iter().chain(v.views.range(start..end)) {
        let lo = start.max(base);
        let hi = end.min(base + size);
        for at in ((lo & !(K64 - 1))..hi).step_by(K64) {
            let key = (section, offset + (at - base) as u64);
            if let Some(p) = v.pages.get(&key) {
                let a = at.max(lo) - at;
                let b = (hi - at).min(K64);
                visit(p, key, a, b);
                bytes += b - a;
            }
        }
    }
    bytes
}

fn view_runs(v: &Views, start: usize, end: usize) -> impl Iterator<Item = (usize, u64, u64)> + '_ {
    let before = v
        .runs
        .range(..start)
        .next_back()
        .filter(|(_, r)| r.0 > start);
    before.into_iter().chain(v.runs.range(start..end)).map(
        move |(&base, &(to, section, offset))| {
            (
                section,
                offset + (start.max(base) - base) as u64,
                offset + (end.min(to) - base) as u64,
            )
        },
    )
}

/// Physical `(section, byte_start, byte_end)` runs currently mapped in
/// `[start, end)`. Drops the `VIEWS` lock before returning so callers never
/// nest `VIEWS` with another mutex.
pub(crate) fn mapped_physical_runs(start: usize, end: usize) -> Vec<(usize, u64, u64)> {
    if start >= end {
        return Vec::new();
    }
    let v = views();
    view_runs(&v, start, end).collect()
}

pub(crate) struct WriteMapping(Vec<(usize, usize, usize, u64, u64)>);

impl WriteMapping {
    pub(crate) fn capture(start: usize, end: usize) -> Self {
        let v = views();
        let before = v
            .runs
            .range(..start)
            .next_back()
            .filter(|(_, r)| r.0 > start);
        Self(
            before
                .into_iter()
                .chain(v.runs.range(start..end))
                .filter_map(|(&base, &(to, section, offset))| {
                    let lo = start.max(base);
                    Some((
                        lo,
                        end.min(to),
                        section,
                        *v.generation.get(&section)?,
                        offset + (lo - base) as u64,
                    ))
                })
                .collect(),
        )
    }

    pub(crate) fn select(&self, ranges: &[(usize, usize)]) -> WrittenSections {
        let mut result = WrittenSections::default();
        for &(start, end) in ranges {
            for &(base, to, section, id, offset) in
                &self.0[self.0.partition_point(|r| r.1 <= start)..]
            {
                if base >= end {
                    break;
                }
                result.0.entry((section, id)).or_default().push((
                    offset + (start.max(base) - base) as u64,
                    offset + (end.min(to) - base) as u64,
                ));
            }
        }
        result.normalize();
        result
    }
}

#[derive(Default)]
pub(crate) struct WrittenSections(BTreeMap<(usize, u64), Vec<(u64, u64)>>);

impl WrittenSections {
    pub(crate) fn capture(ranges: &[(usize, usize)]) -> Self {
        let mut stored = Self::default();
        let v = views();
        for &(start, end) in ranges {
            for (section, a, b) in view_runs(&v, start, end) {
                let Some(&id) = v.generation.get(&section) else {
                    continue;
                };
                let pieces = stored.0.entry((section, id)).or_default();
                if let Some(last) = pieces.last_mut()
                    && last.1 == a
                {
                    last.1 = b;
                } else {
                    pieces.push((a, b));
                }
            }
        }
        stored.normalize();
        stored
    }

    fn normalize(&mut self) {
        for pieces in self.0.values_mut() {
            pieces.sort_unstable();
            pieces.dedup_by(|next, last| {
                if next.0 > last.1 {
                    return false;
                }
                last.1 = last.1.max(next.1);
                true
            });
        }
    }

    pub(crate) fn touches(&self, start: usize, end: usize) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let v = views();
        view_runs(&v, start, end).any(|(section, a, b)| {
            v.generation
                .get(&section)
                .and_then(|id| self.0.get(&(section, *id)))
                .is_some_and(|pieces| {
                    let i = pieces.partition_point(|r| r.1 <= a);
                    pieces.get(i).is_some_and(|r| r.0 < b)
                })
        })
    }

    pub(crate) fn landed(&self) {
        if self.0.is_empty() {
            return;
        }
        let mut notices = Vec::new();
        let mut version = 0;
        {
            let v = views();
            let watched = v.watched.lock().unwrap_or_else(|e| e.into_inner());
            for (&(section, id), pieces) in &self.0 {
                if v.generation.get(&section) != Some(&id) {
                    continue;
                }
                for &(a, b) in pieces {
                    for key @ &(_, off) in
                        watched.range((section, a & !(K64 as u64 - 1))..(section, b))
                    {
                        let Some(p) = v.pages.get(key) else { continue };
                        note_change(
                            p,
                            a.saturating_sub(off) as usize,
                            (b - off).min(K64 as u64) as usize,
                            &mut version,
                            &mut notices,
                        );
                    }
                }
            }
        }
        crate::descriptor::host::texture_writes(notices, "gpu");
    }
}

/// Frames a look waits, after it set a followed texture's guard and a write
/// broke it, before it sets the guard again: twice as many for each time in
/// a row, up to 32 times. Every look set it again at once, and the passes
/// over textures picked by index look 186 to 331 times a frame since they
/// have a thread of their own: 30 to 57 blocks a frame were made read-only
/// where 1 was, as many writes of the title faulted on them, and all threads
/// together waited 4.5 ms a frame for the guards (run
/// `play-20261202-192011`). A texture whose guard is left open is still
/// looked at by its fingerprint.
const GUARD_AGAIN: u64 = 8;

/// The pages of the texture at `[start, end)` are followed from now on if
/// `found` (a look found it changed with nothing to tell of it), and a
/// followed texture's guard is set where it is open: a write to it is then
/// told at once. A look (`found` false) leaves an open guard alone for a
/// while after a write broke the one it set ([`GUARD_AGAIN`]).
pub(crate) fn follow_texture(start: usize, end: usize, found: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    if start >= end {
        return;
    }
    let clean = crate::watch::guarded_clean(start, end);
    let frame = crate::frame::current();
    let mut set = false;
    {
        let v = views();
        visit_texture_pages(&v, start, end, |p, _, _, _| {
            if found {
                p.follow.store(true, Relaxed);
            }
            if !p.follow.load(Relaxed) {
                return;
            }
            if clean {
                p.broken.store(0, Relaxed);
                return;
            }
            let at = p.guarded_at.load(Relaxed);
            let wait = GUARD_AGAIN << p.broken.load(Relaxed).min(5);
            set |= found || at == 0 || frame >= at + wait;
        });
        if set {
            visit_texture_pages(&v, start, end, |p, _, _, _| {
                if !p.follow.load(Relaxed) {
                    return;
                }
                if !found && p.guarded_at.load(Relaxed) != 0 {
                    let broken = p.broken.load(Relaxed);
                    p.broken.store(broken.saturating_add(1), Relaxed);
                }
                p.guarded_at.store(frame.max(1), Relaxed);
            });
        }
    }
    if set {
        crate::watch::writes(start, end, true);
    }
}

pub(crate) fn texture_stamp(start: usize, end: usize) -> Option<(u64, bool)> {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    if end <= start {
        return None;
    }
    let v = views();
    let mut version = 0;
    let mut sealed = crate::watch::guarded_clean(start, end);
    let covered = visit_texture_pages(&v, start, end, |p, key, _, _| {
        let mut seen = p.version.load(Acquire);
        if seen == 0 {
            v.watched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key);
            for base in p.shown.iter() {
                OBSERVED.set(base / K64);
            }
            let first = next_version();
            seen = match p.version.compare_exchange(0, first, AcqRel, Acquire) {
                Ok(_) => first,
                Err(other) => other,
            };
        }
        version = version.max(seen);
        sealed &= p.shown.len() <= crate::watch::MANY_VIEWS
            && p.shown.iter().all(|at| crate::watch::guarded(at, at + 1));
    });
    (covered == end - start).then_some((version, sealed))
}

fn note_change(
    p: &PhysicalPage,
    a: usize,
    b: usize,
    version: &mut u64,
    notices: &mut Vec<(u64, u64)>,
) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    if p.version.load(Acquire) == 0 {
        return;
    }
    if *version == 0 {
        *version = next_version();
    }
    p.version.fetch_max(*version, AcqRel);
    for base in p.shown.iter() {
        if crate::descriptor::host::may_hold_texture(base + a, base + b) {
            notices.push(((base + a) as u64, (base + b) as u64));
        }
    }
}

pub(crate) fn texture_write(start: usize, len: usize, writer: &'static str) {
    if len == 0 {
        return;
    }
    let end = start.saturating_add(len);
    if !OBSERVED.any(start / K64, end.div_ceil(K64)) {
        return;
    }
    let mut notices = Vec::new();
    let mut version = 0;
    {
        let v = views();
        visit_texture_pages(&v, start, end, |p, _, a, b| {
            note_change(p, a, b, &mut version, &mut notices)
        });
    }
    crate::descriptor::host::texture_writes(notices, writer);
}

/// The 64 KiB pages of `[start, end)` that the title shows at other
/// addresses too, in address order, each with those; not the ones it shows
/// in very many views (`crate::watch::MANY_VIEWS`).
pub(crate) fn shown_elsewhere(start: usize, end: usize) -> Vec<(usize, Vec<usize>)> {
    let v = views();
    let mut out = Vec::new();
    if start >= end || v.pages_twice == 0 {
        return out;
    }
    let first = v
        .views
        .range(..=start)
        .next_back()
        .filter(|(base, view)| *base + view.0 > start)
        .map(|(base, _)| *base);
    for (&base, &(bytes, section, offset)) in v.views.range(first.unwrap_or(start)..end) {
        let from = start.max(base) & !(K64 - 1);
        for page in (from..end.min(base + bytes)).step_by(K64) {
            let Some(shown) = v
                .pages
                .get(&(section, offset + (page - base) as u64))
                .map(|p| &p.shown)
            else {
                continue;
            };
            if (2..=crate::watch::MANY_VIEWS).contains(&shown.len()) {
                out.push((
                    page,
                    shown.iter().filter(|&at| at != page).collect(),
                ));
            }
        }
    }
    out
}

/// Whether the 64 KiB page at `page` is shown in more than
/// [`crate::watch::MANY_VIEWS`] views: [`shown_elsewhere`] leaves those out, so
/// the other views of it are never made read-only, and a block of it is never
/// clean.
pub(crate) fn shown_in_many_views(page: usize) -> bool {
    let v = views();
    let Some((&base, &(bytes, section, offset))) = v.views.range(..=page).next_back() else {
        return false;
    };
    let within = page - base;
    if within >= bytes {
        return false;
    }
    v.pages
        .get(&(section, offset + within as u64))
        .is_some_and(|p| p.shown.len() > crate::watch::MANY_VIEWS)
}

/// The address of the 64 KiB page shown at `page` in every title view that
/// shows it, `page`'s own address included; empty if `page` is not a view.
pub(crate) fn pages_of(page: usize) -> Vec<usize> {
    let v = views();
    let Some((&base, &(bytes, section, offset))) = v.views.range(..=page).next_back() else {
        return Vec::new();
    };
    let within = page.wrapping_sub(base);
    if within >= bytes || !within.is_multiple_of(K64) {
        return Vec::new();
    }
    v.pages
        .get(&(section, offset + within as u64))
        .map(|p| p.shown.to_vec())
        .unwrap_or_default()
}

/// Every address the title sees the 64 KiB page at `offset` of `section` at.
pub fn page_shown_at(section: usize, offset: u64) -> Vec<usize> {
    views()
        .pages
        .get(&(section, offset))
        .map(|p| p.shown.to_vec())
        .unwrap_or_default()
}

/// The title views that show any of the physical bytes `[offset, offset +
/// len)` of `section`, as `(address, bytes)` ranges in address order; not
/// those of a page shown in very many views (`MANY_VIEWS`).
pub(crate) fn views_of_section(section: usize, offset: u64, len: usize) -> Vec<(usize, usize)> {
    if len == 0 {
        return Vec::new();
    }
    let v = views();
    let end = offset.saturating_add(len as u64);
    let mut pages: Vec<usize> = Vec::new();
    let mut at = offset - offset % K64 as u64;
    while at < end {
        if let Some(shown) = v.pages.get(&(section, at)).map(|p| &p.shown)
            && shown.len() <= crate::watch::MANY_VIEWS
        {
            pages.extend(shown.iter());
        }
        match at.checked_add(K64 as u64) {
            Some(next) => at = next,
            None => break,
        }
    }
    pages.sort_unstable();
    pages.dedup();
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(pages.len());
    for page in pages {
        match runs.last_mut() {
            Some((first, bytes)) if *first + *bytes == page => *bytes += K64,
            _ => runs.push((page, K64)),
        }
    }
    runs
}

/// How many bytes of `[at, at + len)` views of physical pages show; `None`
/// if no view touches it (nothing is mapped there, or memory of another
/// kind). The runtime's own record of what it mapped: no question to the
/// host.
pub(crate) fn shown_bytes(at: usize, len: usize) -> Option<u64> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v
        .views
        .range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let (mut there, mut any) = (0u64, false);
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from < to {
            there += (to - from) as u64;
            any = true;
        }
    }
    any.then_some(there)
}

/// What of `[at, at + len)` views of physical pages show, in order, pieces
/// that touch as one: (address, bytes). Empty: nothing, or memory of another
/// kind.
pub(crate) fn shown_runs(at: usize, len: usize) -> Vec<(usize, usize)> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v
        .views
        .range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from >= to {
            continue;
        }
        match runs.last_mut() {
            Some((run, bytes)) if *run + *bytes == from => *bytes += to - from,
            _ => runs.push((from, to - from)),
        }
    }
    runs
}

#[cfg(test)]
pub(crate) mod tests {

    /// Views as the runtime tells them: a range inside one view, or over
    /// views that continue each other in one section, is one run; over
    /// views from elsewhere it is scattered; over a gap it has holes.
    #[test]
    fn the_views_say_how_much_of_a_range_is_there() {
        const K64: usize = 64 << 10;
        // Addresses nothing has: only the record is asked.
        let at = 0x7ff1_0000_0000_usize;
        for (block, blocks) in [(0, 1), (1, 1), (4, 2)] {
            super::title_memory_view(at + block * K64, blocks * K64, 7, 0);
        }
        let shown = |from: usize, len: usize| super::shown_bytes(at + from, len);
        assert_eq!(shown(0, 8 * K64), Some(4 * K64 as u64));
        assert_eq!(shown(100, K64), Some(K64 as u64));
        assert_eq!(shown(K64 + 100, 2 * K64), Some(K64 as u64 - 100));
        assert_eq!(shown(5 * K64 + 1, 10), Some(10));
        assert_eq!(shown(2 * K64, 2 * K64), None);
        assert_eq!(shown(6 * K64, 2 * K64), None);
        // The same as runs: views that touch are one, cut to the range.
        let runs = |from: usize, len: usize| super::shown_runs(at + from, len);
        assert_eq!(
            runs(0, 8 * K64),
            vec![(at, 2 * K64), (at + 4 * K64, 2 * K64)]
        );
        assert_eq!(runs(100, K64), vec![(at + 100, K64)]);
        assert_eq!(runs(5 * K64 + 1, 10), vec![(at + 5 * K64 + 1, 10)]);
        assert_eq!(runs(2 * K64, 2 * K64), vec![]);
        super::views_gone(at + K64, K64);
        assert_eq!(shown(0, 2 * K64), Some(K64 as u64));
        assert_eq!(runs(0, 2 * K64), vec![(at, K64)]);
        super::views_gone(at, 8 * K64);
        assert_eq!(shown(0, 8 * K64), None);
    }

    #[test]
    fn shown_pages_promotes_and_removes_in_o1_without_losing_entries() {
        let mut s = super::ShownPages::default();
        assert_eq!(s.len(), 0);
        for i in 0..64usize {
            s.insert(0x1000_0000 + i * 0x1_0000);
        }
        s.insert(0x1000_0000);
        assert_eq!(s.len(), 64);
        assert!(matches!(s, super::ShownPages::Many(_)));
        for i in (0..64usize).step_by(2) {
            s.remove(0x1000_0000 + i * 0x1_0000);
        }
        assert_eq!(s.len(), 32);
        let mut left = s.to_vec();
        left.sort_unstable();
        let expected: Vec<usize> = (1..64usize)
            .step_by(2)
            .map(|i| 0x1000_0000 + i * 0x1_0000)
            .collect();
        assert_eq!(left, expected);
    }

    #[test]
    fn views_insert_batch_dedups_and_skips_above_many_views() {
        const K64: usize = 64 << 10;
        let sec = 0xdead_beef_usize;
        let base = 0x7ff2_0000_0000_usize;
        let batch: Vec<(usize, usize, usize, u64)> = (0..4)
            .map(|i| (base + i * K64, K64, sec, 0))
            .collect();
        let notify = super::views_insert_batch(&batch);
        assert_eq!(notify, vec![(sec, 0, K64)]);
        let extra = crate::watch::MANY_VIEWS + 4;
        let batch2: Vec<(usize, usize, usize, u64)> = (4..4 + extra)
            .map(|i| (base + i * K64, K64, sec, 0))
            .collect();
        let _ = super::views_insert_batch(&batch2);
        let batch3: Vec<(usize, usize, usize, u64)> = (4 + extra..8 + extra)
            .map(|i| (base + i * K64, K64, sec, 0))
            .collect();
        let notify3 = super::views_insert_batch(&batch3);
        assert!(notify3.is_empty());
        assert_eq!(super::page_shown_at(sec, 0).len(), 8 + extra);
        let ranges: Vec<(usize, usize)> = (0..8 + extra)
            .map(|i| (base + i * K64, K64))
            .collect();
        super::views_gone_batch(&ranges);
        assert!(super::page_shown_at(sec, 0).is_empty());
    }
}
