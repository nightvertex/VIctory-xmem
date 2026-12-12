//! Compiled host pipelines kept on disk, and the title pipelines worth
//! starting early (decision 0007, "Pipeline cache").
//!
//! 1. Every host pipeline goes into the host's pipeline library, named by
//!    a hash of all that its host description holds (the translated
//!    shaders' code, which changes when a translation does, our root
//!    signature, the graphics state). The library is saved under the cache
//!    folder; the host refuses a library of another adapter or driver, and
//!    an entry whose description differs, so neither is ever used.
//! 2. The title pipelines a run drew or dispatched with are listed by a key
//!    known when the title creates them (their shader containers and
//!    graphics state); the next run hands those to the workers at
//!    creation, during loading.
//!
//! Library calls overlap: the host documents the library as safe to use
//! from several threads ("The pipeline library is thread-safe to use, and
//! will internally synchronize as necessary", `CreatePipelineLibrary`,
//! Thread Safety), with one exception kept here: two loads of the same
//! pipeline are made one after the other ([`same_name`]). Under one lock of
//! ours for every call, the eight workers made pipelines one at a time:
//! 87 to 96 of 110 looks at each worker found it waiting for that lock
//! (run 49), and an earlier run's 2,300 pipelines, all in the library, were
//! still being loaded 46 s into the opening cutscene.
//!
//! The library's file is mapped, not read into memory ([`Blob`]): the host
//! keeps pointing into the bytes it was made from for as long as it lives,
//! and read into a buffer they were 1,352 MB of the process's own memory
//! for the whole run (run 60), all of it in physical memory. Mapped, the
//! pages are the file's: only those the host reads are in memory, and the
//! system can drop them without writing them anywhere. A save writes the
//! new library through a mapping of the new file in the same way (a buffer
//! of the library's size was made, filled and written out at each save).
//!
//! The mapped file's handle stays open for as long as the mapping lives
//! ([`holds`]). A save renames the new library over the file this run has
//! mapped, and with the handle closed Windows then gives up the old file's
//! contents: every page of the mapping that is not in memory at that
//! moment, or leaves memory later (the trim below, or Windows taking pages
//! back), reads as zeros from then on. The host's library reads such pages
//! as stored pipelines; the driver, handed a pipeline of zeros, removes the
//! device with DXGI_ERROR_DRIVER_INTERNAL_ERROR (runs 72, 73 and 82, each
//! within 5 ms of the first library call after a save and a trim; and the
//! library run 77 saved from such pages was refused by run 78). Measured
//! with a 64 MB file written past the system's cache, mapped and replaced:
//! 16,352 of 16,384 pages read zeros with the handle closed, none with it
//! open (the test below).

use crate::clock::Instant;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{HSTRING, Interface, PCWSTR};

mod name_gate;

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps the pipeline library and the early list in `dir` from now on.
pub(crate) fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// The folder the library is kept in.
pub(super) fn folder() -> Option<PathBuf> {
    DIR.get().cloned()
}

/// Host pipelines created, loaded from the library, and title pipelines
/// started at creation, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
pub(crate) static EARLY: AtomicU64 = AtomicU64::new(0);
/// For the memory lines: the bytes of the library's file, kept in memory
/// while the library lives, and the bytes the last save wrote (a buffer of
/// that size is made, filled and written every time pipelines were added,
/// at most every 20 s).
pub(crate) static BLOB: AtomicU64 = AtomicU64::new(0);
pub(crate) static SAVED: AtomicU64 = AtomicU64::new(0);

/// A whole file mapped into memory: read-only (the library's file) or
/// writable (the file a save fills). Unmapped when dropped.
struct Mapped {
    at: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    /// The file, for a mapping made by [`Mapped::open`] ([`holds`]): open
    /// until after the view is unmapped, so that the file a rename took
    /// the name from keeps its contents for the view.
    _file: Option<std::fs::File>,
}

impl Mapped {
    /// Maps `file` (`len` bytes, not zero) for reading, or for reading and
    /// writing.
    fn map(file: &std::fs::File, len: usize, write: bool) -> Option<Mapped> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READONLY,
            PAGE_READWRITE,
        };
        if len == 0 {
            return None;
        }
        // SAFETY: a file we hold open; the view keeps the file's pages
        // after the mapping object and the file are closed.
        let at = unsafe {
            let mapping = CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                if write { PAGE_READWRITE } else { PAGE_READONLY },
                0,
                0,
                std::ptr::null(),
            );
            if mapping.is_null() {
                return None;
            }
            let at = MapViewOfFile(
                mapping,
                if write { FILE_MAP_WRITE } else { FILE_MAP_READ },
                0,
                0,
                0,
            );
            CloseHandle(mapping);
            at
        };
        (!at.Value.is_null()).then_some(Mapped {
            at,
            len,
            _file: None,
        })
    }

    /// The file at `path`, mapped for reading; `None` if it is not there,
    /// is empty or cannot be mapped.
    fn open(path: &std::path::Path) -> Option<Mapped> {
        Mapped::open_holding(path, true)
    }

    /// As [`Mapped::open`]; `hold` says whether the file stays open with
    /// the mapping.
    fn open_holding(path: &std::path::Path, hold: bool) -> Option<Mapped> {
        // Opened as the standard library opens a file to read: others may
        // read, write, rename and delete it meanwhile, so a save still
        // renames the new library over this one.
        let file = std::fs::File::open(path).ok()?;
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        let mut mapped = Mapped::map(&file, len, false)?;
        if hold {
            mapped._file = Some(file);
        }
        Some(mapped)
    }

    /// A new file of `len` bytes at `path` (replacing what is there),
    /// mapped for writing.
    fn create(path: &std::path::Path, len: usize) -> Option<Mapped> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .ok()?;
        file.set_len(len as u64).ok()?;
        Mapped::map(&file, len, true)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the view holds `len` readable bytes until dropped.
        unsafe { std::slice::from_raw_parts(self.at.Value.cast(), self.len) }
    }

    /// Only for a view made by [`Mapped::create`].
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: a writable view of `len` bytes, ours alone.
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: our view.
        unsafe { windows_sys::Win32::System::Memory::UnmapViewOfFile(self.at) };
    }
}

/// The bytes a library is made from: the host reads them for as long as
/// the library lives, so they are kept beside it.
enum Blob {
    /// No file (an empty library).
    None,
    /// The file read into memory.
    Held(Vec<u8>),
    /// The file itself, mapped.
    Mapped(Mapped),
}

impl Blob {
    /// The library file in `dir`: a library a save left beside it
    /// ([`NEXT_FILE`]) takes its place first.
    fn of(dir: &std::path::Path) -> Blob {
        let path = dir.join(LIBRARY_FILE);
        let next = dir.join(NEXT_FILE);
        if next.exists() && std::fs::rename(&next, &path).is_err() {
            tracing::warn!(
                "the host pipeline library saved last could not take the old one's place"
            );
        }
        if let Some(file) = Mapped::open(&path) {
            return Blob::Mapped(file);
        }
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => Blob::Held(bytes),
            _ => Blob::None,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Blob::None => &[],
            Blob::Held(bytes) => bytes,
            Blob::Mapped(file) => file.bytes(),
        }
    }
}

/// The mapped library file's view (address, bytes; 0: not mapped), when a
/// pipeline was last loaded from the library (`crate::host::now_ms`), and
/// whether the view's pages were let go since ([`trim`]).
static VIEW: [std::sync::atomic::AtomicUsize; 2] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 2];
static LOADED_AT: AtomicU64 = AtomicU64::new(0);
static TRIMMED: AtomicBool = AtomicBool::new(false);
/// The bytes of the view let go so far, for the memory line.
pub(crate) static TRIMMED_BYTES: AtomicU64 = AtomicU64::new(0);
/// When the view's pages were last let go (`crate::host::now_ms`), and how
/// often and when a save of this run last renamed a new library over the
/// mapped file: for [`removal_note`].
static TRIMMED_AT: AtomicU64 = AtomicU64::new(0);
static REPLACED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The library calls running now: thread, what (load, make, store,
/// serialise), the pipeline, and since when (`crate::host::now_us`).
static CALLS: Mutex<Vec<(u32, &'static str, String, u64)>> = Mutex::new(Vec::new());

thread_local! {
    /// The pipeline this thread is making (its shaders), for [`CALLS`].
    static LABEL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Names the pipeline this thread makes next.
pub(crate) fn label(text: String) {
    LABEL.with(|l| *l.borrow_mut() = text);
}

/// A library call of this thread, listed in [`CALLS`] until dropped.
struct Call(u32, u64);

fn call(what: &'static str, name: &str) -> Call {
    let (thread, since) = (crate::host::thread_id(), crate::host::now_us());
    let label = LABEL.with(|l| l.borrow().clone());
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).push((
        thread,
        what,
        format!("{name} {label}"),
        since,
    ));
    Call(thread, since)
}

impl Drop for Call {
    fn drop(&mut self) {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| (c.0, c.3) != (self.0, self.1));
    }
}

/// For the report when the host device is removed: the library calls
/// running at that moment, whether this run replaced the mapped file and
/// let its pages go, and how many pages of the mapping read as zeros now.
/// A library holds no page of zeros (the 259 MB one of run 83 has no run of
/// 2,048 zero bytes): each such page is one whose contents were lost (see
/// the module's notes), and a pipeline stored there is what the driver was
/// handed.
pub(crate) fn removal_note() -> String {
    use std::fmt::Write;
    let now = crate::host::now_us();
    let mut text = String::from("pipeline library: ");
    {
        let calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
        if calls.is_empty() {
            text.push_str("no call running");
        }
        for (i, (thread, what, name, since)) in calls.iter().enumerate() {
            let _ = write!(
                text,
                "{}{what} of {name} running for {:.1} ms on thread {thread}",
                if i == 0 { "" } else { ", " },
                now.saturating_sub(*since) as f64 / 1000.0
            );
        }
    }
    let (at, len) = (
        VIEW[0].load(Ordering::Relaxed),
        VIEW[1].load(Ordering::Relaxed),
    );
    if at == 0 {
        text.push_str("; its file is not mapped");
        return text;
    }
    let ago = |ms: u64| crate::host::now_ms().saturating_sub(ms) as f64 / 1000.0;
    let _ = write!(
        text,
        "; its file is mapped ({len} bytes), the handle {}",
        "kept open"
    );
    match REPLACED[0].load(Ordering::Relaxed) {
        0 => text.push_str("; this run has not replaced the file"),
        n => {
            let _ = write!(
                text,
                "; this run replaced the file under the mapping {n} times, last {:.1} s ago",
                ago(REPLACED[1].load(Ordering::Relaxed))
            );
        }
    }
    if TRIMMED_BYTES.load(Ordering::Relaxed) > 0 {
        let _ = write!(
            text,
            "; its pages were last let go {:.1} s ago",
            ago(TRIMMED_AT.load(Ordering::Relaxed))
        );
    }
    // Within two seconds: pages not in memory come from the disk.
    let started = crate::clock::Instant::now();
    // SAFETY: the view lives as long as the library, which is never dropped.
    let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    let (mut zero, mut looked, mut first) = (0u64, 0u64, None);
    for (n, page) in bytes.chunks(4096).enumerate() {
        if n % 4096 == 0 && started.elapsed() > std::time::Duration::from_secs(2) {
            break;
        }
        looked += 1;
        if page.iter().all(|&b| b == 0) {
            zero += 1;
            if first.is_none() {
                first = Some(n);
            }
        }
    }
    let _ = write!(
        text,
        "; {zero} of the {looked} pages looked at read as zeros now"
    );
    if let Some(first) = first {
        let _ = write!(
            text,
            " (the first is page {first}): the library's contents were lost there"
        );
    }
    text
}

/// Lets the mapped library file's pages go from the process's memory once
/// no pipeline has been loaded for ten seconds. The host reads nearly the
/// whole file while the early pipelines load (run 65: all 1,490 MB of it
/// were in the process's memory a minute in, and 1,300 MB still at the
/// end, on a PC with 2 GB free); after that it reads the file again only
/// when a new pipeline loads. Pages let go stay in Windows' file cache
/// while nothing else wants the memory, and come back on the next read.
/// Called once a second by the sweep; does its work on a thread of its own
/// (hundreds of thousands of pages), once after each burst of loads.
pub(crate) fn trim() {
    super::prepared::trim_preloaded();
    let (at, len) = (
        VIEW[0].load(Ordering::Relaxed),
        VIEW[1].load(Ordering::Relaxed),
    );
    if at == 0 || TRIMMED.load(Ordering::Relaxed) {
        return;
    }
    let quiet_ms = crate::host::ram_idle_ms(crate::host::available_physical_ram());
    if crate::host::now_ms() < LOADED_AT.load(Ordering::Relaxed) + quiet_ms
        || TRIMMED.swap(true, Ordering::Relaxed)
    {
        return;
    }
    let work = move || {
        // SAFETY: the view lives as long as the library, which is never
        // dropped. Unlocking pages that are not locked fails, as expected,
        // and takes them out of the working set: the documented way to let
        // pages of a mapped file go.
        unsafe { windows_sys::Win32::System::Memory::VirtualUnlock(at as *const _, len) };
        TRIMMED_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        TRIMMED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
        crate::host::trail(|| {
            format!("pipeline library: the mapped file's pages let go from memory ({len} bytes)")
        });
    };
    if std::thread::Builder::new()
        .name("victory-library-trim".into())
        .spawn(move || {
            crate::cores::pin_background_worker("victory-library-trim");
            work();
        })
        .is_err()
    {
        TRIMMED.store(false, Ordering::Relaxed);
    }
}

struct Library {
    library: ID3D12PipelineLibrary1,
    /// The blob the library was made from: it must outlive the library.
    _blob: Blob,
    /// Pipelines stored since the last save.
    added: AtomicU64,
}

// SAFETY: D3D12 objects are free-threaded, and the library synchronises
// its own calls (see the module's notes); what it does not, two loads of
// one name, is serialised by `same_name`.
unsafe impl Send for Library {}
// SAFETY: as above; the other fields are an atomic and a lock.
unsafe impl Sync for Library {}

/// Held by a load of the pipeline named `name`: loads of the same name
/// wait for each other (the host's one exception to the library's thread
/// safety: such a load may change that pipeline's entry). Different names
/// share only the brief bookkeeping lock, never the driver's load call.
fn same_name(name: &str) -> name_gate::Guard<'_> {
    static LOADING: OnceLock<name_gate::NameGate> = OnceLock::new();
    LOADING
        .get_or_init(name_gate::NameGate::default)
        .enter(name)
}

const LIBRARY_FILE: &str = "host-pipelines.bin";
/// A saved library that could not replace [`LIBRARY_FILE`] while this run
/// had it mapped (a system that refuses to replace a mapped file): the next
/// start renames it over the library first ([`Blob::of`]).
const NEXT_FILE: &str = "host-pipelines.next";
const EARLY_FILE: &str = "early-pipelines.txt";
const EARLY_LOCK: &str = "early-pipelines.lock";
/// Bundled first-use pipeline keys from boot + title + downtown (RT & non-RT),
/// ordered by first use so fresh installs warm & preload the active subset first.
pub(super) const SEED_EARLY: &str = include_str!("../../../../config/early-pipelines.seed.txt");
/// Title pipelines listed for an early start, at most.
const EARLY_MAX: usize = 100_000;

pub(super) fn seed_early_keys() -> impl Iterator<Item = &'static str> {
    SEED_EARLY
        .lines()
        .map(str::trim)
        .filter(|k| k.len() == 32 && k.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let _opening = crate::timeline::span("pipeline: open the host pipeline library");
            let device = crate::host::host()?.device.cast::<ID3D12Device1>().ok()?;
            let blob = DIR.get().map_or(Blob::None, |d| Blob::of(d));
            let library = open(&device, blob);
            if library.is_none() {
                tracing::warn!("no host pipeline library: pipelines are not kept");
            }
            library
        })
        .as_ref()
}

/// Whether the host adapter supports `ID3D12PipelineLibrary` (hardware GPUs:
/// yes; Microsoft WARP software adapter: typically no).
#[cfg(test)]
pub(crate) fn available() -> bool {
    library().is_some()
}

fn create_native_library(
    device: &ID3D12Device1,
    bytes: &[u8],
) -> windows::core::Result<ID3D12PipelineLibrary1> {
    let data = if bytes.is_empty() {
        std::ptr::null()
    } else {
        bytes.as_ptr()
    };
    let mut library: Option<ID3D12PipelineLibrary> = None;
    unsafe {
        (Interface::vtable(device).CreatePipelineLibrary)(
            device.as_raw(),
            data.cast(),
            bytes.len(),
            &ID3D12PipelineLibrary::IID,
            (&raw mut library).cast(),
        )
        .ok()?;
    }
    library.ok_or_else(windows::core::Error::empty)?.cast()
}

/// Where `vkd3d_shader_interface_key` sits in vkd3d-proton's library header
/// (`struct vkd3d_serialized_pipeline_library_toc`: six u32, `vkd3d_build`, then this u64).
const INTERFACE_KEY: std::ops::Range<usize> = 32..40;

pub(super) fn native_id() -> Option<Vec<u8>> {
    let device = crate::host::host()?.device.cast::<ID3D12Device1>().ok()?;
    let library = create_native_library(&device, &[]).ok()?;
    let size = unsafe { library.GetSerializedSize() };
    if size == 0 || size > 1 << 20 {
        return None;
    }
    let mut buf = vec![0; size];
    unsafe { library.Serialize(&mut buf) }.ok()?;
    // With lsfg-vk (frame generation layer) on the device, vkd3d-proton's shader interface key differs
    // (the layer's device extensions), so the prepared pipelines' key would change and all of them be
    // made again, by workers that run without the layer and so under the old key. The driver's cache
    // that holds them does not depend on the layer: a run with it (`VICTORY_LSFG`, set by `run`) takes
    // the header saved by the last run without it, if nothing else (vkd3d build, driver) changed since.
    let saved = folder().map(|d| d.join("native-id.bin"));
    if std::env::var_os("VICTORY_LSFG").is_some_and(|v| v == "1") {
        let old = saved.and_then(|p| std::fs::read(p).ok());
        let same = |old: &[u8]| {
            old.len() == buf.len()
                && old.len() >= INTERFACE_KEY.end
                && old[..INTERFACE_KEY.start] == buf[..INTERFACE_KEY.start]
                && old[INTERFACE_KEY.end..] == buf[INTERFACE_KEY.end..]
        };
        match old {
            Some(old) if same(&old) => {
                tracing::info!("native pipeline key: the one saved by the last run without lsfg-vk");
                return Some(old);
            }
            _ => tracing::warn!(
                "native pipeline key: none saved for this vkd3d-proton and driver by a run without \
                 lsfg-vk (start once without it to save one); using the key with the layer"
            ),
        }
    } else if let Some(p) = saved {
        let _ = std::fs::write(p, &buf);
    }
    Some(buf)
}

/// The library in `blob`, or an empty one if the host rejects the blob (an
/// adapter or driver change, damage).
fn open(device: &ID3D12Device1, blob: Blob) -> Option<Library> {
    if !blob.bytes().is_empty() {
        match create_native_library(device, blob.bytes()) {
            Ok(library) => {
                let bytes = blob.bytes().len();
                BLOB.store(bytes as u64, Ordering::Relaxed);
                tracing::info!(
                    bytes,
                    mapped = matches!(blob, Blob::Mapped(_)),
                    "host pipeline library loaded"
                );
                if let Blob::Mapped(file) = &blob {
                    VIEW[1].store(file.len, Ordering::Relaxed);
                    VIEW[0].store(file.at.Value as usize, Ordering::Relaxed);
                    LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
                }
                return Some(Library {
                    library,
                    _blob: blob,
                    added: AtomicU64::new(0),
                });
            }
            Err(e) => {
                tracing::info!(error = %e, "host pipeline library rejected; starting an empty one")
            }
        }
    } else {
        tracing::info!("no host pipeline library yet; starting an empty one");
    }
    // The rejected bytes are let go (a mapped file is unmapped) before the
    // empty library is made: nothing reads them any more.
    drop(blob);
    let library = create_native_library(device, &[])
        .inspect_err(|e| tracing::warn!(error = %e, "empty pipeline library rejected"))
        .ok()?;
    Some(Library {
        library,
        _blob: Blob::None,
        added: AtomicU64::new(0),
    })
}

/// A pipeline's name in the library: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root]
        .into_iter()
        .chain(code.iter().copied())
        .chain([state.as_bytes()])
    {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// The pipeline named `name`: loaded from the library by `load` if it is
/// there with the same description, else made by `create` and stored.
pub(crate) fn pipeline(
    name: &str,
    load: impl FnOnce(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl Fn(D3D12_CACHED_PIPELINE_STATE) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    if super::prepared::active() {
        return super::prepared::pipeline(name, create);
    }
    let create = || {
        let _creating = crate::timeline::span("pipeline: create a PSO in the driver");
        create(D3D12_CACHED_PIPELINE_STATE::default())
    };
    let wide = HSTRING::from(name);
    let Some(library) = library() else {
        MADE.fetch_add(1, Ordering::Relaxed);
        return create();
    };
    let began = crate::clock::Instant::now();
    let loaded = {
        let mut loading = crate::timeline::span("pipeline: acquire library load guards");
        let _one = same_name(name);
        let _call = call("load", name);
        loading.next("pipeline: load a PSO from the driver library");
        load(&library.library, PCWSTR(wide.as_ptr()))
    };
    // The load read the library's file (see `trim`).
    LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
    TRIMMED.store(false, Ordering::Relaxed);
    let refused = match loaded {
        Ok(pso) => {
            LOADED.fetch_add(1, Ordering::Relaxed);
            crate::host::trail(|| {
                let label = LABEL.with(|l| l.borrow().clone());
                format!(
                    "pipeline library: loaded {label} in {:.1} ms",
                    began.elapsed().as_secs_f64() * 1e3
                )
            });
            return Ok(pso);
        }
        Err(e) => e,
    };
    // Compiled outside any lock: compiles take up to seconds.
    let pso = {
        let _heavy = super::make::acquire_heavy_compile();
        let _call = call("make", name);
        create()?
    };
    MADE.fetch_add(1, Ordering::Relaxed);
    crate::host::trail(|| {
        let label = LABEL.with(|l| l.borrow().clone());
        format!(
            "pipeline library: made {label} in {:.1} ms (the library did not load it: {refused})",
            began.elapsed().as_secs_f64() * 1e3
        )
    });
    if let Some(writer) = writer() {
        if writer
            .try_send(Write::Store(name.to_owned(), pso.clone()))
            .is_err()
        {
            let n = DEFERRED_MISSES.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!(n, "pipeline cache writer full; live pipeline kept");
            }
        }
    } else {
        // No cache directory configured (e.g. unit tests): store directly in
        // the in-memory library so subsequent loads find it.
        let _call = call("store", name);
        // SAFETY: live library, NUL-terminated wide name, and live PSO.
        if unsafe { library.library.StorePipeline(PCWSTR(wide.as_ptr()), &pso) }.is_ok() {
            library.added.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok(pso)
}

enum Write {
    Store(String, ID3D12PipelineState),
    Flush(mpsc::Sender<()>),
}

static DEFERRED_MISSES: AtomicU64 = AtomicU64::new(0);

fn writer() -> Option<&'static SyncSender<Write>> {
    static WRITER: OnceLock<Option<SyncSender<Write>>> = OnceLock::new();
    let dir = DIR.get()?;
    WRITER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel(1024);
            std::thread::Builder::new()
                .name("victory-pipeline-cache".into())
                .spawn(move || {
                    crate::cores::pin_background_worker("victory-pipeline-cache");
                    let mut deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        let now = Instant::now();
                        if now >= deadline {
                            write_cache(dir);
                            // Every minute, not every 12 s: each save made
                            // Wine's server wait on the disk (see
                            // `write_atomically`), and the lists only help
                            // the next run's start; the end of a run saves
                            // them all (`save(true)`).
                            deadline = Instant::now() + Duration::from_secs(60);
                        }
                        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                            Ok(Write::Store(name, pso)) => {
                                if let Some(lib) = library() {
                                    let wide = HSTRING::from(name.as_str());
                                                                let _call = call("store", &name);
                                    if unsafe {
                                        lib.library.StorePipeline(PCWSTR(wide.as_ptr()), &pso)
                                    }
                                    .is_ok()
                                    {
                                        lib.added.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            Ok(Write::Flush(done)) => {
                                write_cache(dir);
                                let _ = done.send(());
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                            Err(mpsc::RecvTimeoutError::Timeout) => (),
                        }
                    }
                })
                .inspect_err(
                    |e| tracing::warn!(error = %e, "could not start pipeline cache writer"),
                )
                .ok()?;
            Some(tx)
        })
        .as_ref()
}

pub(crate) fn save(now: bool) {
    let timeout = Duration::from_secs(10);
    if now {
        // The native pipelines made during play are written by a thread of
        // their own: before the process ends.
        super::prepared::flush(timeout);
    }
    if let Some(writer) = writer()
        && now
        && let Err(error) = super::flush::queue(writer, Write::Flush, timeout)
    {
        tracing::warn!(%error, "pipeline library flush incomplete");
    }
}

fn write_cache(dir: &std::path::Path) {
    let library = library();
    let _saving = crate::timeline::span("pipeline: save the library and early list");
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(error = %e, "host pipeline library not saved");
        return;
    }
    let tmp = dir.join(LIBRARY_FILE).with_extension("tmp");
    // The bytes of the library written to `tmp`; 0 when no pipeline was
    // added: the library on disk is then what it was, and only the early
    // list is written (a title pipeline first drawn with wrote all 1,352 MB
    // of the library again: run 60's second save).
    let bytes = if let Some(library) = library {
        let added = library.added.load(Ordering::Relaxed);
        if !USED_CHANGED.swap(false, Ordering::Relaxed) && added == 0 {
            return;
        }
        if added == 0 {
            0
        } else {
            // SAFETY: a plain query.
            let size = unsafe { library.library.GetSerializedSize() };
            let _call = call("serialise", "the whole library");
            let _writing = crate::timeline::span("pipeline: serialize the library to disk");
            if let Err(e) = serialise(&library.library, &tmp, size) {
                tracing::warn!(error = %e, "host pipeline library not serialised");
                let _ = std::fs::remove_file(&tmp);
                USED_CHANGED.store(true, Ordering::Relaxed);
                return;
            }
            size
        }
    } else {
        if !USED_CHANGED.swap(false, Ordering::Relaxed) {
            return;
        }
        0
    };
    // Through `used`: a process that asked for none yet (`victory shaders`)
    // must not write the earlier runs' list over with nothing.
    let used: Vec<String> = used().iter().flatten().cloned().collect();
    let library_written = if bytes > 0 {
        replace_library(dir, &tmp)
    } else {
        Ok(())
    };
    if bytes > 0 && library_written.is_ok() {
        if let Some(lib) = library {
            lib.added.store(0, Ordering::Relaxed);
        }
        SAVED.store(bytes as u64, Ordering::Relaxed);
        // In place unless the system refused and the new one waits beside it.
        let in_place = !dir.join(NEXT_FILE).exists();
        if in_place && VIEW[0].load(Ordering::Relaxed) != 0 {
            REPLACED[1].store(crate::host::now_ms(), Ordering::Relaxed);
            REPLACED[0].fetch_add(1, Ordering::Relaxed);
        }
        crate::host::trail(|| {
            format!(
                "pipeline library: saved {bytes} bytes, {}",
                if in_place {
                    "renamed over the library's file"
                } else {
                    "left beside the library's file for the next start"
                }
            )
        });
    }
    let slow: Vec<String> = slow_ones()
        .iter()
        .flatten()
        .map(|(key, ms)| format!("{key} {ms}"))
        .collect();
    let order = order_snapshot();
    let written = library_written
        .and_then(|()| write_atomically(&dir.join(order_file()), order.join("\n").as_bytes()))
        .and_then(|()| write_atomically(&dir.join(SLOW_FILE), slow.join("\n").as_bytes()))
        .and_then(|()| write_early_locked(dir, &used));
    match written {
        Ok(()) => tracing::info!(
            bytes,
            early = used.len(),
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            "host pipeline library saved"
        ),
        Err(e) => {
            USED_CHANGED.store(true, Ordering::Relaxed);
            tracing::warn!(error = %e, "host pipeline library not saved");
        }
    }
}

/// Writes the library's `size` serialised bytes to the file `tmp`: through a
/// mapping of that file, so that the bytes are the file's pages and not 1.3 GB
/// more of the process's own memory for the seconds a save takes; through a
/// buffer where the file cannot be mapped.
fn serialise(
    library: &ID3D12PipelineLibrary1,
    tmp: &std::path::Path,
    size: usize,
) -> std::io::Result<()> {
    let failed = |e: windows::core::Error| std::io::Error::other(e.to_string());
    if let Some(mut file) = Mapped::create(tmp, size) {
        // SAFETY: a buffer of the size the library asks for.
        return unsafe { library.Serialize(file.bytes_mut()) }.map_err(failed);
    }
    let mut bytes = vec![0u8; size];
    // SAFETY: a buffer of the size the library asks for.
    unsafe { library.Serialize(&mut bytes) }.map_err(failed)?;
    std::fs::write(tmp, &bytes)
}

/// Renames the written library `tmp` over the library's file in `dir`. This
/// run may have that file mapped: Windows 11 replaces a mapped file, and
/// the mapping goes on reading the old one for as long as a handle on it
/// is open ([`holds`]; with none, only the pages in memory at that moment
/// stay: the rest read as zeros). Where a system refuses, the new library
/// is left beside it as [`NEXT_FILE`] for the next start.
fn replace_library(dir: &std::path::Path, tmp: &std::path::Path) -> std::io::Result<()> {
    let path = dir.join(LIBRARY_FILE);
    let next = dir.join(NEXT_FILE);
    // If a deferred save already exists, supersede it before publishing.
    // Otherwise an older .next would overwrite a newer .bin on restart.
    if next.try_exists()? {
        std::fs::rename(tmp, &next)?;
        let _ = std::fs::rename(&next, &path);
        Ok(())
    } else {
        std::fs::rename(tmp, path).or_else(|_| std::fs::rename(tmp, next))
    }
}

/// Writes `bytes` to a temporary file beside `path`, then renames it over
/// `path`: a reader never sees a part. Serialised so concurrent worker and
/// shutdown saves do not race on the same staging file or target rename.
/// Skipped when the file holds `bytes` already.
///
/// Under Wine the opening, closing and renaming are done by the server, one
/// thread for the whole process, and while it waits on the disk every thread
/// that asks it anything waits too (writing a log line, presenting, the
/// title's own files): with the cache on a rotating disk kept busy by the
/// title's streaming, the 12-second saves of these lists took 2 to 8 s, and
/// the whole emulator stood still for as long (log silent meanwhile; the
/// server sampled in `blk_mq_get_tag` and `do_get_write_access`). ext4 writes out a file's
/// unwritten data when it is renamed over another (`auto_da_alloc`), in the
/// thread that renames: the server. So the new file is flushed first, here,
/// by this thread, and the server's rename finds nothing left to write; and
/// a list unchanged since the last save is not written at all.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::AtomicU64;
    static WRITING: Mutex<()> = Mutex::new(());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    /// What each file was last written with (or read holding) by this run.
    static WRITTEN: Mutex<Option<HashMap<PathBuf, [u8; 32]>>> = Mutex::new(None);
    let _guard = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let hash = *blake3::hash(bytes).as_bytes();
    {
        let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        let written = written.get_or_insert_default();
        let before = written.get(path).copied().or_else(|| {
            std::fs::read(path)
                .ok()
                .map(|old| *blake3::hash(&old).as_bytes())
        });
        if before == Some(hash) {
            written.insert(path.to_owned(), hash);
            return Ok(());
        }
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}-{n}", std::process::id()));
    let tmp = path.with_file_name(name);
    let res = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            if path.exists() {
                f.sync_data()?;
            }
            Ok(())
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    } else {
        WRITTEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_default()
            .insert(path.to_owned(), hash);
    }
    res
}

/// How long each title pipeline that took long to make took, in ms (beside
/// the early list; a key may be there more than once).
const SLOW_FILE: &str = "slow-pipelines.txt";
/// A pipeline that takes this long is one ([`slow`]).
pub(crate) const SLOW_MS: u64 = 1000;
static SLOW: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);

fn slow_ones() -> std::sync::MutexGuard<'static, Option<std::collections::HashMap<String, u64>>> {
    let mut slow = SLOW.lock().unwrap_or_else(|e| e.into_inner());
    if slow.is_none() {
        let listed = DIR
            .get()
            .and_then(|d| std::fs::read_to_string(d.join(SLOW_FILE)).ok())
            .unwrap_or_default();
        *slow = Some(
            listed
                .lines()
                .filter_map(|l| l.split_once(' '))
                .filter_map(|(key, ms)| Some((key.to_owned(), ms.parse().ok()?)))
                .collect(),
        );
    }
    slow
}

/// Whether making the title pipeline with `key` took [`SLOW_MS`] in this or
/// an earlier run.
pub(crate) fn slow(key: &str) -> bool {
    slow_ones().as_ref().is_some_and(|s| s.contains_key(key))
}

/// The title pipeline with `key` took `ms` to make.
pub(crate) fn note_time(key: &str, ms: u64) {
    if ms < SLOW_MS {
        return;
    }
    let mut slow = slow_ones();
    let known = slow
        .get_or_insert_default()
        .entry(key.to_owned())
        .or_insert(0);
    if ms > *known {
        *known = ms;
        // With the next save of the early list.
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

/// Title pipeline keys requested by draws or dispatches (this run and the last).
static USED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static USED_CHANGED: AtomicBool = AtomicBool::new(false);

/// Merges `used` with any keys already on disk in `early-pipelines.txt` under a
/// sibling lock file (`early-pipelines.lock`), then writes atomically so
/// concurrent/sequential processes never lose newly observed keys.
fn write_early_locked(dir: &std::path::Path, used: &[String]) -> std::io::Result<()> {
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(EARLY_LOCK))?;
    lock_file.lock()?;
    let path = dir.join(EARLY_FILE);
    let mut merged: HashSet<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| l.len() == 32 && l.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect();
    for key in used {
        if merged.len() >= EARLY_MAX {
            break;
        }
        merged.insert(key.clone());
    }
    let mut out: Vec<String> = merged.into_iter().collect();
    out.sort_unstable();
    let res = write_atomically(&path, out.join("\n").as_bytes());
    let _ = lock_file.unlock();
    res
}

fn used() -> std::sync::MutexGuard<'static, Option<HashSet<String>>> {
    let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
    if used.is_none() {
        let listed = DIR
            .get()
            .and_then(|d| std::fs::read_to_string(d.join(EARLY_FILE)).ok())
            .unwrap_or_default();
        let mut set: HashSet<String> = listed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        for key in seed_early_keys() {
            if set.len() >= EARLY_MAX {
                break;
            }
            set.insert(key.to_owned());
        }
        tracing::info!(pipelines = set.len(), "title pipelines to start early");
        *used = Some(set);
    }
    used
}

/// Whether the title pipeline with `key` was requested in this or an earlier run.
pub(crate) fn wanted_early(key: &str) -> bool {
    used().as_ref().is_some_and(|s| s.contains(key))
}

pub(super) fn order_file() -> &'static str {
    match crate::console::current() {
        crate::console::Console::SeriesS => "first-use-s.txt",
        crate::console::Console::SeriesX => "first-use-x.txt",
    }
}

fn ranks() -> &'static HashMap<String, u32> {
    static RANKS: OnceLock<HashMap<String, u32>> = OnceLock::new();
    RANKS.get_or_init(|| {
        let list = DIR
            .get()
            .and_then(|dir| std::fs::read_to_string(dir.join(order_file())).ok())
            .unwrap_or_default();
        list.lines()
            .filter(|key| key.len() == 32)
            .take(EARLY_MAX)
            .enumerate()
            .map(|(rank, key)| (key.to_owned(), rank as u32))
            .collect()
    })
}

pub(super) fn rank(key: &str) -> u32 {
    ranks().get(key).copied().unwrap_or(u32::MAX)
}

#[derive(Default)]
struct Route {
    seen: HashSet<String>,
    sequence: Vec<String>,
}

static ROUTE: Mutex<Option<Route>> = Mutex::new(None);
static POSITION: AtomicU64 = AtomicU64::new(0);

pub(super) fn position() -> u32 {
    (POSITION.load(Ordering::Relaxed) as u32).saturating_sub(32)
}

fn order_snapshot() -> Vec<String> {
    let route = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = route
        .as_ref()
        .map(|r| r.sequence.clone())
        .unwrap_or_default();
    let mut remaining: Vec<_> = ranks()
        .iter()
        .filter(|(key, _)| !route.as_ref().is_some_and(|r| r.seen.contains(*key)))
        .collect();
    remaining.sort_unstable_by_key(|(_, rank)| **rank);
    result.extend(remaining.into_iter().map(|(key, _)| key.clone()));
    result.truncate(EARLY_MAX);
    result
}

/// A draw or dispatch requested the title pipeline with `key`.
pub(crate) fn note_used(key: &str) {
    {
        let mut route = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
        let route = route.get_or_insert_with(Route::default);
        if route.sequence.len() < EARLY_MAX && route.seen.insert(key.to_owned()) {
            route.sequence.push(key.to_owned());
            if let Some(&rank) = ranks().get(key) {
                POSITION.store(u64::from(rank), Ordering::Relaxed);
            }
            USED_CHANGED.store(true, Ordering::Relaxed);
        }
    }
    let mut used = used();
    let set = used.get_or_insert_with(HashSet::new);
    if set.len() < EARLY_MAX && set.insert(key.to_owned()) {
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_change_with_what_goes_into_the_pipeline() {
        let a = name("graphics", b"root", &[b"vs", b"ps"], "state");
        assert_eq!(a, name("graphics", b"root", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps2"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps"], "state2"));
        assert_ne!(a, name("graphics", b"root2", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("mesh", b"root", &[b"vs", b"ps"], "state"));
        // Parts do not run into each other.
        assert_ne!(a, name("graphics", b"root", &[b"vsp", b"s"], "state"));
    }

    #[test]
    fn a_rejected_blob_gives_an_empty_library() {
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok())
        else {
            return; // no host GPU here
        };
        let library = open(&device, Blob::Held(b"not a pipeline library".repeat(16)))
            .expect("an empty library");
        // SAFETY: a plain query on a live library.
        assert!(unsafe { library.library.GetSerializedSize() } > 0);
        assert!(matches!(library._blob, Blob::None));
    }

    /// A mapped file reads as the file's bytes, a file written through a
    /// mapping holds what was written, and the library's file can be
    /// replaced while it is mapped (or the new one waits as the next).
    #[test]
    fn the_library_file_is_mapped_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIBRARY_FILE);
        assert!(matches!(Blob::of(dir.path()), Blob::None), "no file yet");
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(Blob::of(dir.path()), Blob::None), "an empty file");
        let old: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&path, &old).unwrap();
        let blob = Blob::of(dir.path());
        assert!(matches!(blob, Blob::Mapped(_)));
        assert_eq!(blob.bytes(), &old[..]);
        // A save while the old file is mapped.
        let tmp = path.with_extension("tmp");
        let new: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        {
            let mut file = Mapped::create(&tmp, new.len()).expect("a new file, mapped");
            file.bytes_mut().copy_from_slice(&new);
        }
        assert_eq!(std::fs::read(&tmp).unwrap(), new);
        replace_library(dir.path(), &tmp).unwrap();
        assert!(!tmp.exists());
        // The mapping still reads the old library.
        assert_eq!(blob.bytes(), &old[..]);
        drop(blob);
        // The next start reads the new one, wherever the save left it.
        assert_eq!(Blob::of(dir.path()).bytes(), &new[..]);
        assert!(!dir.path().join(NEXT_FILE).exists());
    }

    /// A later successful save must not leave an older deferred library
    /// waiting to overwrite it at the next start.
    #[test]
    fn a_new_save_supersedes_a_deferred_library() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIBRARY_FILE);
        let next = dir.path().join(NEXT_FILE);
        let tmp = path.with_extension("tmp");
        std::fs::write(&path, b"initial").unwrap();
        std::fs::write(&next, b"older deferred save").unwrap();
        std::fs::write(&tmp, b"latest complete save").unwrap();
        replace_library(dir.path(), &tmp).unwrap();
        assert!(!tmp.exists());
        assert_eq!(Blob::of(dir.path()).bytes(), b"latest complete save");
        assert!(!next.exists());
    }

    /// The bytes at `at` of the pattern the test below writes.
    fn pattern(at: usize, out: &mut [u8]) {
        for (i, word) in out.chunks_exact_mut(4).enumerate() {
            let v = ((at / 4 + i) as u32)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(1);
            word.copy_from_slice(&v.to_le_bytes());
        }
    }

    /// A file of `len` bytes (whole MiB) of [`pattern`], written past the
    /// system's cache: none of its pages is in memory afterwards. False
    /// where the folder's file system does not take such writes.
    fn write_uncached(path: &std::path::Path, len: usize) -> bool {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH
        const UNCACHED: u32 = 0x2000_0000 | 0x8000_0000;
        const CHUNK: usize = 1 << 20;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(UNCACHED)
            .open(path)
        else {
            return false;
        };
        // Such writes want a buffer on a sector boundary.
        let mut store = vec![0u8; CHUNK + 4096];
        let start = store.as_ptr().align_offset(4096);
        for at in (0..len).step_by(CHUNK) {
            let chunk = &mut store[start..start + CHUNK];
            pattern(at, chunk);
            if file.write_all(chunk).is_err() {
                return false;
            }
        }
        true
    }

    /// The device loss of runs 72, 73 and 82: the library's file is
    /// replaced while it is mapped, and pages of the mapping that were not
    /// in memory then are read afterwards (in the runs: pages the trim let
    /// go and Windows gave to something else). With the file's handle kept
    /// open they still read as the old file. (With it closed, as before,
    /// all but the first few read as zeros on the PC this was found on.)
    #[test]
    fn a_replaced_library_file_still_reads_from_the_disk() {
        const LEN: usize = 8 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIBRARY_FILE);
        if !write_uncached(&path, LEN) {
            return; // no uncached writes here: nothing to show
        }
        let mapped = Mapped::open_holding(&path, true).expect("the file, mapped");
        // A save: the new library, renamed over the mapped one.
        let tmp = path.with_extension("tmp");
        {
            let mut file = Mapped::create(&tmp, LEN).expect("a new file, mapped");
            file.bytes_mut().fill(0xEE);
        }
        replace_library(dir.path(), &tmp).unwrap();
        // Every page of the old mapping, read for the first time now.
        let mut expected = vec![0u8; 4096];
        for (page, bytes) in mapped.bytes().chunks(4096).enumerate() {
            pattern(page * 4096, &mut expected);
            assert!(
                bytes == &expected[..],
                "page {page} of the replaced library no longer reads as the old file"
            );
        }
    }

    #[test]
    fn concurrent_write_atomically_never_fails_or_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host-pipelines.bin");
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let target = target.clone();
                std::thread::spawn(move || {
                    let payload = vec![b'a' + t as u8; 4096];
                    for _ in 0..30 {
                        write_atomically(&target, &payload).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let final_bytes = std::fs::read(&target).unwrap();
        assert_eq!(final_bytes.len(), 4096);
        assert!(final_bytes.iter().all(|&b| b == final_bytes[0]));
    }
}
