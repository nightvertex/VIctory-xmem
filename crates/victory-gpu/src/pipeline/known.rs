//! Every pipeline the title has ever created, kept on disk, and their host
//! pipelines made ahead of a run
//! (`victory warm`), so that the driver's own cache on disk has them before
//! a draw asks for one.
//!
//! The title creates 84,000 pipelines while it loads and draws with some
//! 2,000 of them; which ones is known from earlier runs (`library`), and
//! those are made during loading. One met for the first time (a place never
//! seen, or everything after a change of the translator or of the driver) is
//! compiled when a draw wants it. Making all of them in the running title
//! ended it inside the driver's compiler; made here,
//! a compiler that crashes or hangs ends a child process, costs that pipeline
//! alone and is named in `warm-bad.txt`.
//!
//! Two files beside the library, both only ever added to (a torn end is cut
//! off): `known-shaders.bin` (stage, hash, length, container) and
//! `known-pipelines.bin` (length, then the key, the shaders' stages and
//! hashes, and the graphics state). They hold the title's own code: they stay
//! in the cache folder.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

mod writer;

const SHADERS: &str = "known-shaders.bin";
const PIPELINES: &str = "known-pipelines.bin";
/// Stages by their number in the files.
const STAGES: [&str; 8] = [
    "vertex",
    "pixel",
    "domain",
    "hull",
    "geometry",
    "compute",
    "amplification",
    "mesh",
];

struct Book {
    dir: PathBuf,
    keys: HashSet<[u8; 16]>,
    shaders: HashSet<[u8; 32]>,
    /// Not yet written: shaders, then pipelines.
    new: [Vec<u8>; 2],
    added: usize,
}

struct Recorder {
    book: Mutex<Book>,
    writer: writer::Writer,
}

static BOOK: OnceLock<Option<Recorder>> = OnceLock::new();

/// Fewer pipelines than this known at the start: a first run. Reading the game
/// files finds under 3,000; one run of the title declares over 90,000.
const FIRST_RUN_BELOW: usize = 20_000;

/// A first run ends once this long passes without a new pipeline.
pub(crate) const FIRST_RUN_QUIET: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether a first run can end and start again by itself: under `run.sh`,
/// which answers the restart flag, with preparation on, and not a benchmark.
fn restarts_itself() -> bool {
    victory_core::menu::state_dir().is_some()
        && std::env::var("VICTORY_WARM").map_or(true, |v| v != "0")
        && !victory_core::bench::running()
}

/// Whether the first run has seen what it is for: the title's own pipelines,
/// and none new for a while.
pub(crate) fn first_run_over(known: usize, idle: std::time::Duration) -> bool {
    known >= FIRST_RUN_BELOW && idle >= FIRST_RUN_QUIET
}

/// Saves what the first run learned and ends the game, asking `run.sh` to
/// start it again: that start prepares the pipelines. Returns only if the
/// request cannot be written.
pub(crate) fn end_first_run() {
    let Some(state) = victory_core::menu::state_dir() else {
        return;
    };
    flush();
    let asked = std::fs::create_dir_all(&state)
        .and_then(|()| std::fs::write(victory_core::menu::restart_flag(&state), ""));
    if let Err(e) = asked {
        tracing::warn!(error = %e, "first run: no restart, the request was not written");
        *LEARNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return;
    }
    tracing::info!("first run: pipelines learned, restarting to prepare them");
    std::process::exit(0);
}

/// In a first run: the pipelines known, and when the last new one came.
static LEARNING: Mutex<Option<(usize, std::time::Instant)>> = Mutex::new(None);

fn learned(known: usize, first: bool) {
    let mut learning = LEARNING.lock().unwrap_or_else(|e| e.into_inner());
    if first || learning.is_some() {
        *learning = Some((known, std::time::Instant::now()));
    }
}

/// In a first run: the pipelines known, and the time since the last new one.
pub(crate) fn learning() -> Option<(usize, std::time::Duration)> {
    let learning = *LEARNING.lock().unwrap_or_else(|e| e.into_inner());
    learning.map(|(known, at)| (known, at.elapsed()))
}

fn book() -> Option<&'static Recorder> {
    BOOK.get_or_init(|| {
        let dir = super::library::folder()?;
        std::fs::create_dir_all(&dir).ok()?;
        let mut keys = HashSet::new();
        let mut shaders = HashSet::new();
        let ends = [
            walk_shaders(&dir, |_, hash, _, _| {
                let _ = shaders.insert(hash);
            }),
            walk_pipelines(&dir, |_, bytes| {
                keys.extend(bytes.first_chunk::<16>().copied());
            }),
        ];
        for (file, end) in [SHADERS, PIPELINES].iter().zip(ends) {
            let path = dir.join(file);
            if std::fs::metadata(&path).is_ok_and(|m| m.len() > end)
                && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path)
            {
                let _ = f.set_len(end);
            }
        }
        tracing::info!(
            pipelines = keys.len(),
            shaders = shaders.len(),
            "title pipelines known from earlier runs"
        );
        let first = keys.len() < FIRST_RUN_BELOW && restarts_itself();
        if first {
            victory_core::bench::set_first_run();
        }
        learned(keys.len(), first);
        Some(Recorder {
            writer: writer::Writer::start(flush).ok()?,
            book: Mutex::new(Book {
                dir,
                keys,
                shaders,
                new: Default::default(),
                added: 0,
            }),
        })
    })
    .as_ref()
}

/// The title created a pipeline.
pub(super) fn note(key: &str, shaders: &[Arc<Shader>], graphics: Option<&GraphicsState>) {
    note_entry(key, shaders, graphics, false);
}

/// A draw used the quad sample mask variant of a graphics pipeline: record it
/// with marker `2` so `victory warm` precompiles its `.pso` on future builds.
pub(super) fn note_quad(key: &str, shaders: &[Arc<Shader>], graphics: &GraphicsState) {
    note_entry(key, shaders, Some(graphics), true);
}

fn note_entry(
    key: &str,
    shaders: &[Arc<Shader>],
    graphics: Option<&GraphicsState>,
    quad_masked: bool,
) {
    let Some(recorder) = book() else { return };
    let mut id = [0u8; 16];
    for (at, b) in id.iter_mut().enumerate() {
        *b = key
            .get(2 * at..2 * at + 2)
            .and_then(|x| u8::from_str_radix(x, 16).ok())
            .unwrap_or(0);
    }
    let mut book = recorder.book.lock().unwrap_or_else(|e| e.into_inner());
    if shaders.is_empty() || !book.keys.insert(id) {
        return;
    }
    learned(book.keys.len(), false);
    let mut entry = id.to_vec();
    entry.push(shaders.len() as u8);
    for s in shaders {
        let hash = *blake3::hash(&s.container).as_bytes();
        let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u8;
        entry.push(stage);
        entry.extend(hash);
        if book.shaders.insert(hash) {
            let new = &mut book.new[0];
            new.push(stage);
            new.extend(hash);
            new.extend((s.container.len() as u32).to_le_bytes());
            new.extend(&s.container);
        }
    }
    let marker = match (graphics.is_some(), quad_masked) {
        (false, _) => 0u8,
        (true, false) => 1u8,
        (true, true) => 2u8,
    };
    entry.push(marker);
    if let Some(g) = graphics {
        g.put(&mut entry);
    }
    book.new[1].extend((entry.len() as u32).to_le_bytes());
    book.new[1].extend(entry);
    book.added += 1;
}

/// Appends pipelines noted since the last successful write, if the book is active.
pub fn flush() {
    let Some(Some(recorder)) = BOOK.get() else {
        return;
    };
    flush_book(&recorder.book);
}

/// Gives the existing writer a short chance to save after the fatal GPU report.
pub fn flush_on_gpu_failure() {
    DURABLE.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(Some(recorder)) = BOOK.get() {
        recorder
            .writer
            .request_flush(std::time::Duration::from_millis(250));
    }
}

/// Whether appends are flushed to the disk: only once the GPU failed (the
/// machine may not live long after). Otherwise the system writes them when
/// it will. A flush forces a journal commit, which on a rotating disk the
/// title keeps busy waits seconds, and Wine's server (one thread opening and
/// closing files for the whole process) waits on that journal with it, and
/// with the server every thread of ours (see `prepared::save`). A crash
/// without the flush loses the last appends, or leaves a record cut short:
/// the files are read up to their last whole record (`book`).
static DURABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn flush_book(book: &Mutex<Book>) {
    // The timer and shutdown may both flush. Keep their writes in order while
    // allowing the title to note more pipelines during disk I/O.
    static WRITER: Mutex<()> = Mutex::new(());
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, mut new, added, total) = {
        let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
        if book.added == 0 && book.new[0].is_empty() {
            return;
        }
        (
            book.dir.clone(),
            std::mem::take(&mut book.new),
            std::mem::take(&mut book.added),
            book.keys.len(),
        )
    };
    for (file, bytes) in [SHADERS, PIPELINES].into_iter().zip(&mut new) {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(file))
            .and_then(|mut f| {
                append_bytes(&mut f, bytes)?;
                if DURABLE.load(std::sync::atomic::Ordering::Relaxed) {
                    f.sync_data()?;
                }
                Ok(())
            });
        if let Err(e) = written {
            let mut book = book.lock().unwrap_or_else(|e| e.into_inner());
            for (mut older, newer) in new.into_iter().zip(&mut book.new) {
                if !older.is_empty() {
                    older.append(newer);
                    *newer = older;
                }
            }
            book.added += added;
            drop(book);
            tracing::warn!(error = %e, file, "keeping unwritten title pipelines for retry");
            return;
        }
    }
    tracing::info!(pipelines = added, total, "title pipelines written down");
}

/// A failed append may already have written a prefix of a record.
fn append_bytes(mut out: impl Write, bytes: &mut Vec<u8>) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    let mut written = 0;
    let result = loop {
        if written == bytes.len() {
            break Ok(());
        }
        match out.write(&bytes[written..]) {
            Ok(0) => break Err(Error::from(ErrorKind::WriteZero)),
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
    };
    bytes.drain(..written);
    result
}

/// Calls `f` with each container's stage, hash, place and length; where the
/// last whole one ends.
fn walk_shaders(dir: &Path, mut f: impl FnMut(u8, [u8; 32], u64, u32)) -> u64 {
    let Ok(file) = std::fs::File::open(dir.join(SHADERS)) else {
        return 0;
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut file = std::io::BufReader::new(file);
    let mut at = 0;
    let mut head = [0u8; 37];
    while file.read_exact(&mut head).is_ok() {
        let size = u32::from_le_bytes([head[33], head[34], head[35], head[36]]);
        if at + 37 + u64::from(size) > len || file.seek_relative(i64::from(size)).is_err() {
            break;
        }
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..33]);
        f(head[0], hash, at + 37, size);
        at += 37 + u64::from(size);
    }
    at
}

/// Calls `f` with each pipeline's number and entry; where the last whole one
/// ends.
fn walk_pipelines(dir: &Path, mut f: impl FnMut(usize, &[u8])) -> u64 {
    let bytes = std::fs::read(dir.join(PIPELINES)).unwrap_or_default();
    let (mut at, mut n) = (0, 0);
    while let Some(head) = bytes.get(at..at + 4) {
        let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(entry) = bytes.get(at + 4..at + 4 + size) else {
            break;
        };
        f(n, entry);
        (at, n) = (at + 4 + size, n + 1);
    }
    at as u64
}

/// Whether a warm worker's end, as `victory warm` words it, means the driver's
/// compiler crashed or hung on its pipeline: an exception code (`0xC...`,
/// what a worker ends with on a crash) or no answer in time. An ordinary exit
/// code is not: a worker that could not write its cache (a full disk exits
/// with 2) leaves a pipeline the compiler never failed on.
pub fn ends_compiler(why: &str) -> bool {
    let Some(code) = why.trim().strip_prefix("exit code: ") else {
        return true;
    };
    let code = code.trim();
    let code = match code.strip_prefix("0x").or_else(|| code.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => code.parse::<i64>().ok().map(|c| c as u32),
    };
    code.is_none_or(|c| c >= 0xC000_0000)
}

/// The pipeline a line of `warm-bad.txt` leaves out: its first word, unless the
/// line is a comment or the rest records an end that is not the compiler's
/// ([`ends_compiler`]); lists written before that check named those too.
pub fn bad_line_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.starts_with('#') {
        return None;
    }
    let (key, why) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if key.is_empty() || (!why.trim().is_empty() && !ends_compiler(why)) {
        return None;
    }
    Some(key)
}

/// The key of each pipeline known in `dir`, as the early list has it.
pub fn keys(dir: &Path) -> Vec<String> {
    warm_catalog(dir).0
}

pub const SHADOW_REVISION: &str = "shadow-bounds-1+cull-write-pages-1";

pub fn warm_catalog(dir: &Path) -> (Vec<String>, HashSet<usize>) {
    let mut keys = Vec::new();
    let mut revised = HashSet::new();
    walk_pipelines(dir, |n, entry| {
        keys.push(
            entry
                .get(..16)
                .unwrap_or_default()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        );
        if let Some((&count, tail)) = entry.get(16..).and_then(|tail| tail.split_first())
            && tail
                .chunks_exact(33)
                .take(usize::from(count))
                .any(|shader| {
                    victory_shader::emit::shadow_mask::applies_to_hash(&shader[1..])
                        || victory_shader::emit::write_pages::applies_to_hash(&shader[1..])
                        || victory_shader::emit::cascade_tiles::applies_to_hash(&shader[1..])
                        || victory_shader::emit::hwrt_callbacks::applies_to_hash(&shader[1..])
                })
        {
            revised.insert(n);
        }
    });
    (keys, revised)
}

pub fn artifacts(dir: &Path) -> HashSet<String> {
    super::prepared::inventory(dir)
}

/// The folders of pipelines prepared under other keys than this build's,
/// the newest first: what `victory warm` may remove once every pipeline of
/// this key is on disk (`VICTORY_CACHE_PRUNE=1`).
pub fn other_sets(dir: &Path) -> Vec<std::path::PathBuf> {
    super::prepared::others(dir)
}

pub fn seed_compute(bytes: &[u8]) -> Option<String> {
    let size = u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?) as usize;
    let bytes = bytes.get(..size)?;
    let container = victory_shader::Container::parse(bytes).ok()?;
    let part = container
        .part(victory_shader::FourCC::DXIL)
        .or_else(|| container.part(victory_shader::FourCC::ACCC))?;
    if u16::from_le_bytes(part.data.get(2..4)?.try_into().ok()?) != 5 {
        use victory_shader::HwStage;
        let recorder = book()?;
        let hash = *blake3::hash(bytes).as_bytes();
        let mut book = recorder.book.lock().unwrap_or_else(|e| e.into_inner());
        if !book.shaders.contains(&hash)
            && let Some(stage) = victory_shader::native_programs(part.data)
                .ok()?
                .into_iter()
                .find_map(|p| match p.stage {
                    HwStage::Vs => Some(0),
                    HwStage::Ps => Some(1),
                    HwStage::Cs => Some(5),
                    HwStage::Ms => Some(7),
                    _ => None,
                })
        {
            book.shaders.insert(hash);
            book.new[0].push(stage);
            book.new[0].extend(hash);
            book.new[0].extend((bytes.len() as u32).to_le_bytes());
            book.new[0].extend_from_slice(bytes);
        }
        return None;
    }
    let shaders = vec![super::shader("compute", bytes)];
    let pending = super::make::Pending::new(shaders.clone(), None);
    note(pending.key(), &shaders, None);
    Some(pending.key().to_owned())
}

pub fn seed_screen(vs: &[u8], ps: &[u8], water: bool) -> Vec<String> {
    let shaders = vec![super::shader("vertex", vs), super::shader("pixel", ps)];
    let states = if water {
        vec![super::variants::water()]
    } else {
        [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R11G11B10_FLOAT]
            .map(super::variants::output)
            .into()
    };
    states
        .into_iter()
        .map(|g| {
            let p = super::make::Pending::new(shaders.clone(), Some(Box::new(g)));
            note(p.key(), &shaders, p.graphics.as_deref());
            p.key().to_owned()
        })
        .collect()
}

pub fn seed_passes(dir: &Path) -> std::io::Result<()> {
    let Some(recorder) = book() else {
        return Err(std::io::Error::other("no local pipeline catalogue"));
    };
    let early: HashSet<String> = std::fs::read_to_string(dir.join("early-pipelines.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| l.len() == 32)
        .map(str::to_owned)
        .collect();
    let mut book = recorder.book.lock().unwrap_or_else(|e| e.into_inner());
    let mut count = 0;
    let mut quad_count = 0;
    walk_pipelines(dir, |_, e| {
        let Some(&stages) = e.get(16) else {
            return;
        };
        let at = 17 + usize::from(stages) * 33;
        if e.get(at) != Some(&1) {
            return;
        }
        // Seed any previously used quad-mask variant whose base pipeline is
        // already in `known-pipelines.bin` so `victory warm` precompiles it.
        if !early.is_empty() && e.len() >= 16 {
            let base_key: String = e[..16].iter().map(|b| format!("{b:02x}")).collect();
            let qk = super::make::quad_key(&base_key);
            if early.contains(&qk) {
                let mut qid = [0u8; 16];
                for (i, b) in qid.iter_mut().enumerate() {
                    *b = u8::from_str_radix(&qk[2 * i..2 * i + 2], 16).unwrap_or(0);
                }
                if book.keys.insert(qid) {
                    let mut bytes = Vec::with_capacity(e.len());
                    bytes.extend_from_slice(&qid);
                    bytes.extend_from_slice(&e[16..at]);
                    bytes.push(2);
                    bytes.extend_from_slice(&e[at + 1..]);
                    book.new[1].extend((bytes.len() as u32).to_le_bytes());
                    book.new[1].extend(bytes);
                    book.added += 1;
                    quad_count += 1;
                }
            }
        }
        let mesh_pixel = stages == 2 && e[17] == 7 && e[50] == 1;
        let Some(v) = GraphicsState::get(&e[at + 1..])
            .as_ref()
            .and_then(|g| super::variants::alternate(g, mesh_pixel))
        else {
            return;
        };
        let mut h = blake3::Hasher::new();
        for pair in e[17..at].chunks_exact(33) {
            let Some(stage) = STAGES.get(usize::from(pair[0])) else {
                return;
            };
            h.update(stage.as_bytes());
            let hash = blake3::Hash::from_bytes(pair[1..].try_into().unwrap()).to_hex();
            h.update(&hash.as_bytes()[..16]);
        }
        h.update(v.describe().as_bytes());
        let key: [u8; 16] = h.finalize().as_bytes()[..16].try_into().unwrap();
        if !book.keys.insert(key) {
            return;
        }
        let mut bytes = key.to_vec();
        bytes.extend_from_slice(&e[16..=at]);
        v.put(&mut bytes);
        book.new[1].extend((bytes.len() as u32).to_le_bytes());
        book.new[1].extend(bytes);
        book.added += 1;
        count += 1;
    });
    drop(book);
    if count != 0 || quad_count != 0 {
        flush();
        if count != 0 {
            println!("{count} streamed material passes discovered before starting the game");
        }
        if quad_count != 0 {
            println!("{quad_count} used quad-mask passes discovered before starting the game");
        }
    }
    Ok(())
}

/// Worker thread count for [`repair_shaders`]: explicit `--jobs`, else
/// `VICTORY_WARM_JOBS`, else logical CPUs (clamped to `1..=16`).
///
/// Unlike [`super::prepared::jobs`] (which budgets 768 MiB per child pipeline
/// compiler process and can collapse to 1 inside `systemd-run -p MemoryMax=...`
/// cgroups), shader translation runs on lightweight in-process threads.
fn repair_workers_from(jobs: Option<usize>, env_jobs: Option<&str>, cpus: usize) -> usize {
    let explicit = jobs.or_else(|| env_jobs.and_then(|v| v.trim().parse::<usize>().ok()));
    match explicit {
        Some(n) => n.clamp(1, 64),
        None => cpus.clamp(1, 16),
    }
}

pub fn repair_shaders(dir: &Path, jobs: Option<usize>) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let build = crate::shader_cache::translation();
    let data = std::fs::read(dir.join(SHADERS))?;
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let header = data
            .get(pos..pos + 37)
            .ok_or_else(|| std::io::Error::other("incomplete shader catalogue header"))?;
        let n = u32::from_le_bytes(header[33..].try_into().unwrap()) as usize;
        pos += 37;
        let bytes = data
            .get(pos..pos + n)
            .ok_or_else(|| std::io::Error::other("incomplete shader catalogue record"))?;
        ranges.push(bytes);
        pos += n;
    }
    let next = AtomicUsize::new(0);
    let repaired = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let env_jobs = std::env::var("VICTORY_WARM_JOBS").ok();
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    let threads = repair_workers_from(jobs, env_jobs.as_deref(), cpus).min(ranges.len());
    if threads == 0 {
        return Ok(());
    }
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> std::io::Result<()> {
                    while let Some(bytes) = ranges.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if !crate::shader_cache::on_disk(&build, bytes) {
                            if let Err(err) = crate::shader_cache::precompile(bytes) {
                                let s = skipped.fetch_add(1, Ordering::Relaxed) + 1;
                                if s <= 5 {
                                    tracing::warn!(%err, "skipping untranslatable shader during repair");
                                }
                                continue;
                            }
                            if !crate::shader_cache::on_disk(&build, bytes) {
                                return Err(std::io::Error::other("shader translation not saved"));
                            }
                            let n = repaired.fetch_add(1, Ordering::Relaxed) + 1;
                            if n == 1 || n.is_multiple_of(500) {
                                println!("{n} shader translations repaired");
                            }
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        for w in workers {
            w.join()
                .map_err(|_| std::io::Error::other("shader worker stopped"))??;
        }
        let s = skipped.load(Ordering::Relaxed);
        if s != 0 {
            println!("{s} untranslatable shaders skipped during repair");
        }
        Ok(())
    })
}

/// Worker count shared by standalone and pre-game pipeline preparation.
pub fn preparation_jobs() -> usize {
    super::prepared::jobs()
}

pub fn prepare_start() -> std::io::Result<()> {
    super::prepared::warm()?;
    Ok(())
}

/// Bundled seed list of early-used pipeline keys (boot + title + downtown).
pub fn seed_early_text() -> &'static str {
    super::library::SEED_EARLY
}

/// Starts the low-priority background `.pso` preloader for live gameplay runs.
pub fn start_preload() {
    super::prepared::start_preload();
}

// Bump when lowering an unchanged graphics recipe or shader binding layout
// would produce a different D3D12 pipeline descriptor/root signature. A
// renderer rebuild, display size and logging are not native PSO inputs.
const DESCRIPTOR_ABI: u32 = 1;

pub fn fingerprint() -> String {
    let mut h = blake3::Hasher::new();
    h.update(&crate::shader_cache::translation());
    if let Some(host) = crate::host::host() {
        h.update(&host.driver().to_le_bytes());
        h.update(crate::shader_cache::SOURCE.as_bytes());
        h.update(&host.adapter_id());
        if let Some(id) = super::library::native_id() {
            h.update(&id);
        }
        h.update(b"native D3D12 descriptor ABI");
        h.update(&DESCRIPTOR_ABI.to_le_bytes());
        h.update(&[
            u8::from(true),
            u8::from(true),
            u8::from(victory_shader::emit::ray_probe::enabled()),
            u8::from(true),
            u8::from(super::host::preclamped_heap_enabled()),
        ]);
    }
    h.finalize().to_hex()[..16].to_owned()
}

/// The translations of earlier runs are in `dir` (the pipeline library is
/// not used: what is made here is the driver's to keep).
pub fn use_translations(dir: PathBuf) {
    super::library::use_pipeline_cache(dir.with_file_name("pipelines"));
    crate::shader_cache::use_shader_cache(dir);
}

/// Makes the host pipelines of those of `which` (numbers in the file) and
/// lets each go again: the driver's cache on disk keeps them. `each` is told
/// the number before, and what came of it after: milliseconds and whether
/// there is one.
pub fn make(dir: &Path, which: &[usize], mut each: impl FnMut(usize, Option<(f64, bool)>)) {
    let mut places = HashMap::new();
    walk_shaders(dir, |stage, hash, at, len| {
        let _ = places.insert(hash, (stage, at, len));
    });
    let Ok(mut file) = std::fs::File::open(dir.join(SHADERS)) else {
        return;
    };
    let wanted: HashSet<usize> = which.iter().copied().collect();
    let mut entries = HashMap::new();
    walk_pipelines(dir, |n, bytes| {
        if wanted.contains(&n) {
            entries.insert(n, bytes.to_vec());
        }
    });
    let mut read = |hash: &[u8; 32]| {
        let &(_, at, len) = places.get(hash)?;
        let mut bytes = vec![0; len as usize];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    if entries.is_empty() {
        return;
    }
    // The card is opened before the first pipeline is named: opening it is
    // not that pipeline's time (`victory warm` limits each one's).
    let _ = crate::host::host();
    for n in which {
        let Some(entry) = entries.get(n) else {
            continue;
        };
        each(*n, None);
        let began = crate::clock::Instant::now();
        let key: String = entry.iter().take(16).map(|b| format!("{b:02x}")).collect();
        let made = super::prepared::with(&key, || {
            parse(entry, &mut read)
                .and_then(|(shaders, g, quad)| HostPipeline::new(&shaders, g.as_deref(), quad))
        })
        .is_some();
        each(*n, Some((began.elapsed().as_secs_f64() * 1e3, made)));
    }
}

#[allow(clippy::type_complexity)]
fn parse(
    entry: &[u8],
    read: &mut impl FnMut(&[u8; 32]) -> Option<Vec<u8>>,
) -> Option<(Vec<Arc<Shader>>, Option<Box<GraphicsState>>, bool)> {
    let mut rest = entry.get(16..)?;
    let (&count, after) = rest.split_first()?;
    rest = after;
    let mut shaders = Vec::new();
    for _ in 0..count {
        let (head, after) = rest.split_first_chunk::<33>()?;
        rest = after;
        let mut hash = [0; 32];
        hash.copy_from_slice(&head[1..]);
        shaders.push(super::shader(
            STAGES.get(usize::from(head[0]))?,
            &read(&hash)?,
        ));
    }
    let (&graphics, rest) = rest.split_first()?;
    let (g, quad) = match graphics {
        0 => (None, false),
        1 => (Some(Box::new(GraphicsState::get(rest)?)), false),
        2 => (Some(Box::new(GraphicsState::get(rest)?)), true),
        _ => return None,
    };
    Some((shaders, g, quad))
}

/// Calls `$f` with each number of a graphics state but its input elements',
/// as a place of 32 bits, in one order.
macro_rules! numbers {
    ($g:expr, $f:ident) => {{
        $f!($g.blend.AlphaToCoverageEnable.0);
        $f!($g.blend.IndependentBlendEnable.0);
        for t in &mut $g.blend.RenderTarget {
            $f!(t.BlendEnable.0);
            $f!(t.LogicOpEnable.0);
            $f!(t.SrcBlend.0);
            $f!(t.DestBlend.0);
            $f!(t.BlendOp.0);
            $f!(t.SrcBlendAlpha.0);
            $f!(t.DestBlendAlpha.0);
            $f!(t.BlendOpAlpha.0);
            $f!(t.LogicOp.0);
            $f!(t.RenderTargetWriteMask);
        }
        $f!($g.sample_mask);
        $f!($g.rasterizer.FillMode.0);
        $f!($g.rasterizer.CullMode.0);
        $f!($g.rasterizer.FrontCounterClockwise.0);
        $f!($g.rasterizer.DepthBias);
        $f!($g.rasterizer.DepthClipEnable.0);
        $f!($g.rasterizer.MultisampleEnable.0);
        $f!($g.rasterizer.AntialiasedLineEnable.0);
        $f!($g.rasterizer.ForcedSampleCount);
        $f!($g.rasterizer.ConservativeRaster.0);
        $f!($g.depth.DepthEnable.0);
        $f!($g.depth.DepthWriteMask.0);
        $f!($g.depth.DepthFunc.0);
        $f!($g.depth.StencilEnable.0);
        $f!($g.depth.StencilReadMask);
        $f!($g.depth.StencilWriteMask);
        for face in [&mut $g.depth.FrontFace, &mut $g.depth.BackFace] {
            $f!(face.StencilFailOp.0);
            $f!(face.StencilDepthFailOp.0);
            $f!(face.StencilPassOp.0);
            $f!(face.StencilFunc.0);
        }
        $f!($g.strip_cut.0);
        $f!($g.topology.0);
        $f!($g.targets.NumRenderTargets);
        for format in &mut $g.targets.RTFormats {
            $f!(format.0);
        }
        $f!($g.depth_format.0);
        $f!($g.samples.Count);
        $f!($g.samples.Quality);
    }};
}

impl GraphicsState {
    /// The state as bytes.
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(self.depth_bounds));
        for f in [
            self.rasterizer.DepthBiasClamp,
            self.rasterizer.SlopeScaledDepthBias,
        ] {
            out.extend(f.to_le_bytes());
        }
        let mut plain = GraphicsState {
            blend: self.blend,
            sample_mask: self.sample_mask,
            rasterizer: self.rasterizer,
            depth: self.depth,
            strip_cut: self.strip_cut,
            topology: self.topology,
            targets: self.targets,
            depth_format: self.depth_format,
            samples: self.samples,
            ..Default::default()
        };
        macro_rules! write {
            ($x:expr) => {
                out.extend(($x as u32).to_le_bytes())
            };
        }
        numbers!(plain, write);
        out.push(self.inputs.len() as u8);
        for (e, name) in self.inputs.iter().zip(&self.names) {
            let name = name.as_bytes();
            out.push(name.len() as u8);
            out.extend(name);
            for v in [
                e.SemanticIndex,
                e.Format.0 as u32,
                e.InputSlot,
                e.AlignedByteOffset,
                e.InputSlotClass.0 as u32,
                e.InstanceDataStepRate,
            ] {
                out.extend(v.to_le_bytes());
            }
        }
    }

    fn get(bytes: &[u8]) -> Option<GraphicsState> {
        let mut g = GraphicsState::default();
        let (&bounds, mut rest) = bytes.split_first()?;
        g.depth_bounds = bounds != 0;
        let mut next = || {
            let (head, after) = rest.split_first_chunk::<4>()?;
            rest = after;
            Some(u32::from_le_bytes(*head))
        };
        g.rasterizer.DepthBiasClamp = f32::from_bits(next()?);
        g.rasterizer.SlopeScaledDepthBias = f32::from_bits(next()?);
        macro_rules! read {
            ($x:expr) => {
                $x = next()? as _
            };
        }
        numbers!(g, read);
        let (&count, mut rest) = rest.split_first()?;
        let mut elements = Vec::new();
        for _ in 0..count {
            let (&len, after) = rest.split_first()?;
            let (name, after) = after.split_at_checked(usize::from(len))?;
            let (numbers, after) = after.split_first_chunk::<24>()?;
            rest = after;
            let mut v = [0u32; 6];
            for (v, b) in v.iter_mut().zip(numbers.chunks_exact(4)) {
                *v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
            elements.push((CString::new(name).ok()?, v));
        }
        g.names = elements.iter().map(|e| e.0.clone()).collect();
        g.inputs = g
            .names
            .iter()
            .zip(&elements)
            .map(|(name, (_, v))| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: v[0],
                Format: DXGI_FORMAT(v[1] as i32),
                InputSlot: v[2],
                AlignedByteOffset: v[3],
                InputSlotClass: D3D12_INPUT_CLASSIFICATION(v[4] as i32),
                InstanceDataStepRate: v[5],
            })
            .collect();
        Some(g)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_crashes_and_hangs_end_the_compiler() {
        assert!(super::ends_compiler("exit code: 0xc0000005"));
        assert!(super::ends_compiler("exit code: -1073741819"));
        assert!(super::ends_compiler("unresponsive for 45 s"));
        assert!(super::ends_compiler("ended the compiler in a run: []"));
        assert!(!super::ends_compiler("exit code: 2"));
        assert!(!super::ends_compiler("exit code: 1"));
    }

    #[test]
    fn bad_lines_without_a_compiler_failure_name_nothing() {
        assert_eq!(super::bad_line_key("k1 exit code: 0xc0000005"), Some("k1"));
        assert_eq!(
            super::bad_line_key("k2 ended the compiler in a run: []"),
            Some("k2")
        );
        assert_eq!(super::bad_line_key("k3"), Some("k3"));
        assert_eq!(super::bad_line_key("k4 exit code: 2"), None);
        assert_eq!(super::bad_line_key("# k5 exit code: 0xc0000005"), None);
        assert_eq!(super::bad_line_key(""), None);
    }
    use super::*;

    #[test]
    fn failed_open_retries_before_later_records() {
        for blocked in [SHADERS, PIPELINES] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let book = Mutex::new(Book {
                dir: dir.into(),
                keys: HashSet::new(),
                shaders: HashSet::new(),
                new: [vec![1], vec![11]],
                added: 1,
            });
            std::fs::create_dir(dir.join(blocked)).unwrap();
            flush_book(&book);
            std::fs::remove_dir(dir.join(blocked)).unwrap();
            {
                let mut b = book.lock().unwrap();
                assert_eq!(b.added, 1);
                b.new[0].push(2);
                b.new[1].push(12);
                b.added += 1;
            }
            flush_book(&book);
            flush_book(&book);
            assert_eq!(std::fs::read(dir.join(SHADERS)).unwrap(), [1, 2]);
            assert_eq!(std::fs::read(dir.join(PIPELINES)).unwrap(), [11, 12]);
            assert_eq!(book.lock().unwrap().added, 0);
        }
    }

    #[test]
    fn a_short_write_keeps_only_the_unwritten_suffix() {
        let mut pending = vec![1, 2, 3, 4, 5];
        let mut first = [0; 2];
        // A fixed-size output accepts the prefix, then returns Ok(0).
        let err = append_bytes(&mut first[..], &mut pending).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(first, [1, 2]);
        assert_eq!(pending, [3, 4, 5]);
        let mut rest = Vec::new();
        append_bytes(&mut rest, &mut pending).unwrap();
        assert!(pending.is_empty());
        assert_eq!(rest, [3, 4, 5]);
    }

    #[test]
    fn a_state_comes_back_as_it_was() {
        let mut g = GraphicsState {
            sample_mask: 7,
            depth_bounds: true,
            ..Default::default()
        };
        g.rasterizer.DepthBias = -3;
        g.rasterizer.SlopeScaledDepthBias = 1.25;
        g.blend.RenderTarget[3].RenderTargetWriteMask = 5;
        g.depth.StencilReadMask = 9;
        g.targets.NumRenderTargets = 2;
        g.targets.RTFormats[1] = DXGI_FORMAT_R8_UNORM;
        g.depth_format = DXGI_FORMAT_D32_FLOAT;
        g.names = vec![
            CString::new("POSITION").unwrap(),
            CString::new("T").unwrap(),
        ];
        g.inputs = g
            .names
            .iter()
            .enumerate()
            .map(|(n, name)| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                SemanticIndex: n as u32,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 2,
                AlignedByteOffset: D3D12_APPEND_ALIGNED_ELEMENT,
                InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                InstanceDataStepRate: 4,
            })
            .collect();
        let mut bytes = Vec::new();
        g.put(&mut bytes);
        let back = GraphicsState::get(&bytes).expect("whole");
        assert_eq!(back.describe(), g.describe());
        assert!(GraphicsState::get(&bytes[..bytes.len() - 1]).is_none());
        assert!(GraphicsState::get(&bytes[..9]).is_none());
    }

    #[test]
    fn parse_distinguishes_compute_graphics_and_quad_masked_entries() {
        let g = GraphicsState::default();
        let mut g_bytes = Vec::new();
        g.put(&mut g_bytes);
        for (marker, want_g, want_quad) in [(0u8, false, false), (1u8, true, false), (2u8, true, true)] {
            let mut entry = vec![0xAA; 16];
            entry.push(0); // 0 shaders
            entry.push(marker);
            if want_g {
                entry.extend_from_slice(&g_bytes);
            }
            let (_, parsed_g, quad) = parse(&entry, &mut |_| None).expect("parses");
            assert_eq!(parsed_g.is_some(), want_g);
            assert_eq!(quad, want_quad);
        }
    }

    #[test]
    fn repair_workers_honors_jobs_then_env_then_cpus() {
        // Explicit --jobs wins over VICTORY_WARM_JOBS and CPU count.
        assert_eq!(repair_workers_from(Some(8), Some("2"), 16), 8);
        assert_eq!(repair_workers_from(Some(0), None, 16), 1);
        assert_eq!(repair_workers_from(Some(128), None, 16), 64);
        // VICTORY_WARM_JOBS used when --jobs is omitted.
        assert_eq!(repair_workers_from(None, Some(" 6 "), 16), 6);
        assert_eq!(repair_workers_from(None, Some("bad"), 12), 12);
        // Default uses logical CPUs clamped to 1..=16 (not the 768 MiB/proc RAM cap).
        assert_eq!(repair_workers_from(None, None, 16), 16);
        assert_eq!(repair_workers_from(None, None, 32), 16);
        assert_eq!(repair_workers_from(None, None, 0), 1);
    }
}
