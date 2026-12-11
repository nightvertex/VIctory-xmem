//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs one pipeline.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(45);

/// A worker that has not named its first pipeline by then did not start.
/// Its start (the catalogue read, the card opened) is no pipeline's time:
/// ten started at once took 55 s each,
/// and with one limit for both the first pipeline of each was listed as bad.
const STARTING: Duration = Duration::from_secs(300);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

const REFUSED_RUNS: usize = 2;

/// Number of compiler-ending worker crashes on the same `(revision, key)`
/// across runs before permanently poisoning the pipeline in `warm-bad.txt`
/// (matching PengVIn's 3-strike poison rule).
const POISON_STRIKES: usize = 3;

fn refusals<'a>(listed: &'a str, revision: &str) -> HashMap<&'a str, usize> {
    let mut runs = HashMap::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == revision
        {
            *runs.entry(key).or_default() += 1;
        }
    }
    runs
}

fn parse_strikes(listed: &str, revision: &str) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for line in listed.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(op) = parts.next() else { continue };
        let Some(rev) = parts.next() else { continue };
        let Some(key) = parts.next() else { continue };
        if rev != revision {
            continue;
        }
        match op {
            "strike" => *counts.entry(key.to_owned()).or_default() += 1,
            "clear" => {
                counts.remove(key);
            }
            _ => {}
        }
    }
    counts
}

fn collect_early<'a>(disk: &'a str, seed: &'a str) -> HashSet<&'a str> {
    disk.lines()
        .chain(seed.lines())
        .map(str::trim)
        .filter(|k| k.len() == 32 && k.bytes().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn select_pipelines(
    keys: &[String],
    revised: &HashSet<usize>,
    native: Option<&HashSet<String>>,
    done: &HashSet<(&str, &str)>,
    bad: &HashSet<&str>,
    given_up: &HashSet<&str>,
    early: &HashSet<&str>,
    fingerprint: &str,
    revision: &str,
    again: bool,
    used: bool,
) -> Vec<usize> {
    let filter_early = used && !early.is_empty();
    let mut selected: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            if bad.contains(key) || given_up.contains(key) {
                return false;
            }
            if filter_early && !early.contains(key) {
                return false;
            }
            if let Some(native) = native {
                again
                    || !native.contains(key)
                    || (revised.contains(&n) && !done.contains(&(revision, key)))
            } else {
                let stamp = if revised.contains(&n) {
                    revision
                } else {
                    fingerprint
                };
                again || !done.contains(&(stamp, key))
            }
        })
        .collect();
    selected.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    selected
}

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

pub fn run(
    jobs: Option<usize>,
    limit: Option<usize>,
    again: bool,
    used: bool,
    all_flag: bool,
    these: Option<String>,
) -> Result<()> {
    let used = used && !all_flag;
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    victory_hle::resolve_hw_rt_default();
    if let Some(game) = victory_core::Config::load()?.game_dir {
        seed_compute(&dir, &game)?;
        known::seed_passes(&dir)?;
    }
    let fingerprint = known::fingerprint();
    let native = Some(known::artifacts(&dir));
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let state_file = dir.join("warm-state.txt");
    let refused_file = dir.join("warm-refused.txt");
    let (keys, revised) = known::warm_catalog(&dir);
    if limit.is_none() && !keys.is_empty() {
        known::repair_shaders(&dir, jobs)?;
    }
    let revision = format!(
        "{fingerprint}/{}+{}+{}",
        known::SHADOW_REVISION,
        victory_shader::emit::cascade_tiles::WARM_REVISION,
        victory_shader::emit::hwrt_callbacks::REVISION
    );
    let stamp = |n: usize| {
        if revised.contains(&n) {
            &revision
        } else {
            &fingerprint
        }
    };
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let mut done: HashSet<(&str, &str)> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && (of == fingerprint || of == revision)
        {
            done.insert((of, key));
        }
    }
    let bad = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad: HashSet<&str> = bad.lines().filter_map(known::bad_line_key).collect();
    let state_before = std::fs::read_to_string(&state_file).unwrap_or_default();
    let strikes = Mutex::new(parse_strikes(&state_before, &revision));
    let refused_before = std::fs::read_to_string(&refused_file).unwrap_or_default();
    let given_up: HashSet<&str> = refusals(&refused_before, &revision)
        .into_iter()
        .filter(|&(_, runs)| runs >= REFUSED_RUNS)
        .map(|(key, _)| key)
        .collect();
    let early_disk = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early = collect_early(&early_disk, known::seed_early_text());
    let filter_early = used && !early.is_empty();
    // Those earlier runs drew with first, the others in no order (by key).
    let mut all = select_pipelines(
        &keys,
        &revised,
        native.as_ref(),
        &done,
        &bad,
        &given_up,
        &early,
        &fingerprint,
        &revision,
        again,
        used,
    );
    all.truncate(limit.unwrap_or(usize::MAX));
    let jobs = jobs.unwrap_or_else(known::preparation_jobs).max(1);
    let scope_note = if filter_early {
        format!(
            "early subset ({} matching)",
            keys.iter().filter(|k| early.contains(k.as_str())).count()
        )
    } else {
        "full catalog".to_owned()
    };
    println!(
        "{} pipelines known ({scope_note}), {} made before ({fingerprint}), {} bad, {} refused by the host; {} to make, {jobs} processes",
        keys.len(),
        native.as_ref().map_or_else(
            || keys
                .iter()
                .enumerate()
                .filter(|(n, k)| done.contains(&(stamp(*n).as_str(), k.as_str())))
                .count(),
            |n| keys.iter().filter(|k| n.contains(k.as_str())).count()
        ),
        bad.len(),
        given_up.len(),
        all.len()
    );
    let progress = AtomicUsize::new(0);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&done_file)?,
    );
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("slow-pipelines.txt"))?,
    );
    let bad_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&bad_file)?,
    );
    let state_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state_file)?,
    );
    let refused_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&refused_file)?,
    );
    run_batches(
        &all,
        jobs,
        start_worker,
        |n, ms, there| {
            if ms >= SLOW_MS {
                let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
            }
            let mut state = lock(&state);
            state.0.push(ms);
            state.1 += usize::from(!there);
            let count = state.0.len();
            let elapsed = began.elapsed();
            let timed = native.is_some() && {
                let period = elapsed.as_secs() as usize / 3;
                period > progress.fetch_max(period, Ordering::Relaxed)
            };
            if count.is_multiple_of(1000) || timed || native.is_some() && count == 1 {
                println!("{count} of {}, {:.0} s", all.len(), elapsed.as_secs_f64());
            }
            drop(state);
            if there && lock(&strikes).remove(&keys[n]).is_some() {
                let _ = writeln!(lock(&state_out), "clear {revision} {}", keys[n]);
            }
            if !there {
                let _ = writeln!(lock(&refused_out), "{revision} {}", keys[n]);
            }
            if native.is_none() || (there && revised.contains(&n)) {
                let _ = writeln!(lock(&done_out), "{} {}", stamp(n), keys[n]);
            }
        },
        |n, why| {
            println!("pipeline {n} {}: {why}", keys[n]);
            // The title leaves out what `warm-bad.txt` names for good, so only
            // a crash or a hang counts toward poisoning. After `POISON_STRIKES`
            // compiler-ending crashes across runs on the same `(revision, key)`,
            // promote it to `warm-bad.txt`; earlier strikes are recorded in
            // `warm-state.txt` so transient failures can recover on resume.
            if known::ends_compiler(&why) {
                let count = {
                    let mut map = lock(&strikes);
                    let entry = map.entry(keys[n].clone()).or_default();
                    *entry += 1;
                    *entry
                };
                let _ = writeln!(lock(&state_out), "strike {revision} {} {why}", keys[n]);
                if count >= POISON_STRIKES {
                    println!(
                        "pipeline {n} {}: poisoned after {count} compiler crashes",
                        keys[n]
                    );
                    let _ = writeln!(lock(&bad_out), "{} {why}", keys[n]);
                }
            }
            lock(&state).2 += 1;
        },
    )?;
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| {
        times
            .get((times.len() as f64 * q) as usize)
            .copied()
            .unwrap_or(0.0)
    };
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    if native.is_some() {
        let durable = if all.is_empty() {
            native.unwrap()
        } else {
            known::artifacts(&dir)
        };
        let bad_now = std::fs::read_to_string(&bad_file).unwrap_or_default();
        let bad_now: HashSet<&str> = bad_now
            .lines()
            .filter_map(|l| l.split(' ').next())
            .collect();
        let refused_now = std::fs::read_to_string(&refused_file).unwrap_or_default();
        let refused_now = refusals(&refused_now, &revision);
        let target_keys: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .filter(|k| !filter_early || early.contains(*k))
            .collect();
        let absent: Vec<&str> = target_keys
            .iter()
            .copied()
            .filter(|k| !durable.contains(*k) && !bad_now.contains(*k))
            .collect();
        let missing = absent
            .iter()
            .filter(|k| !refused_now.contains_key(*k))
            .count();
        anyhow::ensure!(
            missing == 0 || limit.is_some(),
            "{missing} native pipelines still missing; rerun play to resume"
        );
        let total_on_disk = keys.iter().filter(|k| durable.contains(k.as_str())).count();
        if filter_early {
            let early_on_disk = target_keys
                .iter()
                .filter(|k| durable.contains(**k))
                .count();
            println!(
                "{early_on_disk} of {} early native pipelines on disk ({total_on_disk} of {} total; {} skipped as bad/hung, {} refused by the host)",
                target_keys.len(),
                keys.len(),
                bad_now.len(),
                absent.len() - missing
            );
        } else {
            println!(
                "{total_on_disk} of {} native pipelines on disk ({} skipped as bad/hung, {} refused by the host)",
                keys.len(),
                bad_now.len(),
                absent.len() - missing
            );
        }
        if !filter_early && missing == 0 && limit.is_none() {
            prune_sets(&dir);
        }
    }
    Ok(())
}

/// Once every pipeline of this build's key is on disk: the folders of other
/// keys (another Mesa, another revision; 7 to 8 GB each) are counted, and
/// with `VICTORY_CACHE_PRUNE=1` removed but for the newest of them, which
/// stays for a step back to the build before.
fn prune_sets(dir: &Path) {
    let others = known::other_sets(dir);
    let Some(old) = others.get(1..).filter(|old| !old.is_empty()) else {
        return;
    };
    let names: Vec<String> = old
        .iter()
        .filter_map(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
        .collect();
    if std::env::var_os("VICTORY_CACHE_PRUNE").is_some_and(|v| v == "1") {
        for (path, name) in old.iter().zip(&names) {
            match std::fs::remove_dir_all(path) {
                Ok(()) => println!("removed the pipelines of an older key: {name}"),
                Err(e) => println!("could not remove {name}: {e}"),
            }
        }
    } else {
        println!(
            "{} folders of pipelines of older keys are kept beside this one and the newest other ({}): VICTORY_CACHE_PRUNE=1 with this command removes them",
            old.len(),
            names.join(", ")
        );
    }
}

fn seed_compute(dir: &Path, game: &Path) -> Result<()> {
    let files = [
        game.join("shaders.rpf"),
        game.join("XboxBvhBuilder.dll"),
        game.join("game_scarlett_master.exe"),
    ];
    let present: Vec<_> = files.iter().filter(|p| p.is_file()).collect();
    if present.is_empty() {
        return Ok(());
    }
    let mut source = blake3::Hasher::new();
    source.update(b"all supported shader stages 1");
    for path in &present {
        let meta = std::fs::metadata(path)?;
        source.update(path.as_os_str().as_encoded_bytes());
        source.update(&meta.len().to_le_bytes());
        source.update(
            &meta
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        );
    }
    let signature = source.finalize().to_hex().to_string();
    let manifest = dir.join("material-sources-2.txt");
    let previous = std::fs::read_to_string(&manifest).unwrap_or_default();
    let mut lines = previous.lines();
    if lines.next() == Some(signature.as_str())
        && let Some(length) = lines.next().and_then(|v| v.parse::<u64>().ok())
        && std::fs::metadata(dir.join("known-shaders.bin"))
            .is_ok_and(|m| m.len() >= length && length != 0)
    {
        let known: HashSet<_> = known::keys(dir).into_iter().collect();
        if lines.clone().next().is_some() && lines.all(|k| known.contains(k)) {
            return Ok(());
        }
    }
    println!("Discovering pipeline recipes and shader programs in the game files");
    let mut found = HashSet::new();
    for path in present {
        let data = std::fs::read(path)?;
        let mut effects: std::collections::HashMap<(bool, String), [Vec<Vec<u8>>; 2]> =
            Default::default();
        for source in crate::shader::sources(&data) {
            let Some(bytes) = source.bytes() else {
                continue;
            };
            if let Some(key) = known::seed_compute(&bytes) {
                found.insert(key);
            }
            if let crate::shader::Source::Packed(record) = &source
                && let Some(name) = record.name.and_then(|s| s.strip_suffix("_Wrapped"))
                && let Some((effect, tag)) = name.rsplit_once('_')
                && tag.len() == 8
                && tag.bytes().all(|c| c.is_ascii_hexdigit())
            {
                let (water, stage) = match effect {
                    "VS_WaterClip" => (true, 0),
                    "PS_WaterClipOcean" => (true, 1),
                    "VS_TAA2_UpscaleEntityMask" | "VS_TAA2_SpatialUpscale" => (false, 0),
                    "PS_TAA2_UpscaleEntityMask"
                    | "PS_TAA2_SpatialUpscale"
                    | "PS_TAA2_Blit"
                    | "PS_TAA2_SpatialUpscaleWithDithering" => (false, 1),
                    _ => continue,
                };
                effects.entry((water, tag.to_owned())).or_default()[stage].push(bytes.into_owned());
            }
        }
        for ((water, _), [vertex, pixel]) in effects {
            for vs in &vertex {
                for ps in &pixel {
                    found.extend(known::seed_screen(vs, ps, water));
                }
            }
        }
    }
    known::flush();
    let persisted: HashSet<_> = known::keys(dir).into_iter().collect();
    anyhow::ensure!(
        found.is_subset(&persisted),
        "could not save compute pipeline catalogue"
    );
    let mut entries: Vec<_> = found.into_iter().collect();
    entries.sort_unstable();
    let tmp = manifest.with_extension(format!("{}.tmp", std::process::id()));
    let length = std::fs::metadata(dir.join("known-shaders.bin"))?.len();
    std::fs::write(
        &tmp,
        format!("{signature}\n{length}\n{}\n", entries.join("\n")),
    )?;
    std::fs::rename(tmp, &manifest)?;
    println!(
        "{} pipelines discovered in the game files before starting the game",
        entries.len()
    );
    Ok(())
}

fn run_batches(
    all: &[usize],
    jobs: usize,
    start: impl Fn(&[usize]) -> Result<Child> + Sync,
    each: impl Fn(usize, f64, bool) + Sync,
    bad: impl Fn(usize, String) + Sync,
) -> Result<()> {
    let chunks: Vec<&[usize]> = all.chunks(256).collect();
    let next = AtomicUsize::new(0);
    // Stop launching workers after a setup failure. In-flight workers can still report.
    let failure = OnceLock::new();
    std::thread::scope(|s| {
        for _ in 0..jobs.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut rest = chunk;
                    let mut again = None;
                    while !rest.is_empty() {
                        if failure.get().is_some() {
                            return;
                        }
                        let outcome = start(rest)
                            .context("could not start warm worker")
                            .and_then(|process| child(process, &each));
                        match outcome {
                            Ok(Some((made, why))) => {
                                let remaining = &rest[made.min(rest.len())..];
                                let Some((&n, after)) = remaining.split_first() else {
                                    break;
                                };
                                if again == Some(n) {
                                    bad(n, why);
                                    rest = after;
                                } else {
                                    again = Some(n);
                                    rest = remaining;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let _ = failure.set(error);
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    failure.into_inner().map_or(Ok(()), Err)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_worker(these: &[usize]) -> Result<Child> {
    use std::os::windows::process::CommandExt;
    const IDLE_PRIORITY_CLASS: u32 = 0x40;
    let exe = std::env::current_exe().context("could not locate the warm worker executable")?;
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    Command::new(&exe)
        .args(["warm", "--these", &list.join(",")])
        .env("VICTORY_WARM_WORKER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(IDLE_PRIORITY_CLASS)
        .spawn()
        .with_context(|| format!("could not spawn {}", exe.display()))
}

/// Under Wine the postmortem debugger may inherit the worker's stdout. EOF
/// then says nothing about the worker being alive. Conversely, closing stdout
/// need not mean the process exited. Poll the pipe and the process separately;
/// the no-progress deadline covers *both* and does not wait for a debugger.
fn checkpoint_worker(
    worker: Child,
    each: impl FnMut(usize, f64, bool),
) -> Result<Option<(usize, String)>> {
    checkpoint_worker_within(worker, each, STARTING, LONGEST)
}

fn checkpoint_worker_within(
    mut worker: Child,
    mut each: impl FnMut(usize, f64, bool),
    starting: Duration,
    longest: Duration,
) -> Result<Option<(usize, String)>> {
    use std::ffi::c_void;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            data: *mut c_void,
            capacity: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
    let mut out = worker
        .stdout
        .take()
        .context("warm worker stdout unavailable")?;
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut made = 0;
    let mut last = Instant::now();
    // Whether the worker has named a pipeline: until then it is starting.
    let mut heard = false;
    let mut status = None;
    loop {
        let mut available = 0u32;
        // SAFETY: stdout stays live, the only requested output is one DWORD.
        let open = unsafe {
            PeekNamedPipe(
                out.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } != 0;
        if open && available > 0 {
            let len = bytes.len().min(available as usize);
            let n = out.read(&mut bytes[..len])?;
            for &c in &bytes[..n] {
                if c != b'\n' {
                    line.push(c);
                    continue;
                }
                if let Ok(record) = std::str::from_utf8(&line) {
                    let mut words = record.split_ascii_whitespace();
                    match words.next() {
                        Some("at") => {
                            last = Instant::now();
                            heard = true;
                        }
                        Some("made") => {
                            if let (Some(index), Some(ms), Some(valid)) = (
                                words.next().and_then(|v| v.parse().ok()),
                                words.next().and_then(|v| v.parse().ok()),
                                words.next(),
                            ) {
                                each(index, ms, valid == "1");
                                made += 1;
                                last = Instant::now();
                                heard = true;
                            }
                        }
                        _ => (),
                    }
                }
                line.clear();
            }
        } else if let Some(exit) = status {
            // Checked for buffered reports again *after* observing exit.
            let exit: std::process::ExitStatus = exit;
            return Ok((!exit.success()).then(|| (made, exit.to_string())));
        } else if let Some(exit) = worker.try_wait()? {
            status = Some(exit);
            continue;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
        if last.elapsed() >= if heard { longest } else { starting } {
            // No blocking wait after TerminateProcess: a debugger can hold a
            // faulting thread suspended even during its last instructions.
            if worker.try_wait()?.is_none() {
                worker.kill().context("stopping unresponsive warm worker")?;
            }
            anyhow::ensure!(
                heard,
                "a warm worker did not start in {} s",
                starting.as_secs()
            );
            return Ok(Some((
                made,
                format!("unresponsive for {} s", longest.as_secs()),
            )));
        }
    }
}

/// On abnormal exit, return the number of reports before the failure and the exit reason.
fn child(process: Child, each: impl FnMut(usize, f64, bool)) -> Result<Option<(usize, String)>> {
    checkpoint_worker(process, each)
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    let these: Vec<usize> = these
        .split(',')
        .map(|n| n.parse().context("--these"))
        .collect::<Result<_>>()?;
    victory_loader::log_crashes_to(dir.join("warm-crashes.log"));
    victory_loader::end_on_crash();
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    let mut out = std::io::stdout();
    known::make(dir, &these, |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    });
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    fn fake_child(script: &str, stdout: Stdio) -> Result<Child> {
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
        Ok(Command::new(cmd)
            .args(["/d", "/c"])
            .raw_arg(script)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()?)
    }

    #[test]
    fn missing_executable_leaves_the_batch_pending() {
        let missing =
            std::env::temp_dir().join(format!("victory-missing-worker-{}.exe", std::process::id()));
        assert!(!missing.try_exists().unwrap());
        let starts = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        let bad = Mutex::new(Vec::new());
        let result = run_batches(
            &[7, 8, 9],
            1,
            |_| {
                starts.fetch_add(1, Ordering::Relaxed);
                Ok(Command::new(&missing).spawn()?)
            },
            |n, _, _| lock(&done).push(n),
            |n, _| lock(&bad).push(n),
        );
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        assert!(lock(&done).is_empty());
        assert!(lock(&bad).is_empty());
        let error = result.unwrap_err();
        assert!(error.to_string().contains("start warm worker"));
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn missing_stdout_is_a_startup_failure() {
        let error = run_batches(
            &[1, 2],
            1,
            |_| fake_child("exit /b 0", Stdio::null()),
            |_, _, _| panic!("unexpected completion"),
            |_, _| panic!("unexpected bad pipeline"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("stdout"));
    }

    /// A worker's start is not its first pipeline's time: one that takes
    /// longer than a pipeline may to say anything is waited for, one that
    /// stops after naming a pipeline is cut there, and one that never
    /// starts is an error with no pipeline to blame.
    #[test]
    fn a_slow_start_is_not_a_hung_pipeline() {
        const SECOND: Duration = Duration::from_secs(1);
        // `ping -n 4` waits three seconds.
        let slow = "ping -n 4 127.0.0.1 >nul&echo at 7&echo made 7 1.0 1";
        let done = Mutex::new(Vec::new());
        let worker = fake_child(slow, Stdio::piped()).unwrap();
        let ended =
            checkpoint_worker_within(worker, |n, _, _| lock(&done).push(n), 30 * SECOND, SECOND);
        assert_eq!(ended.unwrap(), None);
        assert_eq!(*lock(&done), [7]);

        let hung = "echo at 7&ping -n 4 127.0.0.1 >nul";
        let worker = fake_child(hung, Stdio::piped()).unwrap();
        let ended = checkpoint_worker_within(worker, |_, _, _| (), 30 * SECOND, SECOND);
        assert_eq!(ended.unwrap(), Some((0, "unresponsive for 1 s".into())));

        let worker = fake_child(slow, Stdio::piped()).unwrap();
        let ended = checkpoint_worker_within(worker, |_, _, _| (), SECOND, 30 * SECOND);
        assert!(ended.unwrap_err().to_string().contains("did not start"));
    }

    #[test]
    fn worker_exit_records_the_failed_pipeline_and_resumes() {
        let done = Mutex::new(Vec::new());
        let bad = Mutex::new(Vec::new());
        run_batches(
            &[7, 8, 9],
            1,
            |rest| match rest {
                [7, 8, 9] => fake_child("echo made 7 3.5 1&exit /b 7", Stdio::piped()),
                [8, 9] => fake_child("exit /b 7", Stdio::piped()),
                [9] => fake_child("echo made 9 2.0 0", Stdio::piped()),
                _ => panic!("unexpected batch {rest:?}"),
            },
            |n, ms, there| lock(&done).push((n, ms, there)),
            |n, why| lock(&bad).push((n, why)),
        )
        .unwrap();
        assert_eq!(*lock(&done), [(7, 3.5, true), (9, 2.0, false)]);
        let bad = lock(&bad);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].0, 8);
        assert!(!bad[0].1.is_empty());
    }

    #[test]
    fn select_pipelines_honors_used_and_again_with_native_artifacts() {
        let keys = vec![
            "00000000000000000000000000000001".to_owned(),
            "00000000000000000000000000000002".to_owned(),
            "00000000000000000000000000000003".to_owned(),
            "00000000000000000000000000000004".to_owned(),
        ];
        let mut native = HashSet::new();
        native.insert(keys[0].clone()); // already on disk
        let mut early = HashSet::new();
        early.insert(keys[0].as_str());
        early.insert(keys[1].as_str());
        let revised = HashSet::new();
        let done = HashSet::new();
        let bad = HashSet::new();
        let given_up = HashSet::new();

        // --used with non-empty early only builds missing early keys (key 1, not 2 or 3).
        assert_eq!(
            select_pipelines(
                &keys,
                &revised,
                Some(&native),
                &done,
                &bad,
                &given_up,
                &early,
                "fp",
                "rev",
                false,
                true,
            ),
            vec![1]
        );
        // --used --again rebuilds all early keys even when native has them (keys 0 and 1).
        assert_eq!(
            select_pipelines(
                &keys,
                &revised,
                Some(&native),
                &done,
                &bad,
                &given_up,
                &early,
                "fp",
                "rev",
                true,
                true,
            ),
            vec![0, 1]
        );
        // --used with empty early falls back cleanly to all missing keys (1, 2, 3).
        let empty = HashSet::new();
        assert_eq!(
            select_pipelines(
                &keys,
                &revised,
                Some(&native),
                &done,
                &bad,
                &given_up,
                &empty,
                "fp",
                "rev",
                false,
                true,
            ),
            vec![1, 2, 3]
        );
        // --all (used=false) builds missing keys, placing early keys first.
        assert_eq!(
            select_pipelines(
                &keys,
                &revised,
                Some(&native),
                &done,
                &bad,
                &given_up,
                &early,
                "fp",
                "rev",
                false,
                false,
            ),
            vec![1, 2, 3]
        );
        // Targeted revised key rebuilds even when native has it unless done for revision.
        let mut rev = HashSet::new();
        rev.insert(0);
        assert_eq!(
            select_pipelines(
                &keys,
                &rev,
                Some(&native),
                &done,
                &bad,
                &given_up,
                &early,
                "fp",
                "rev",
                false,
                true,
            ),
            vec![0, 1]
        );
    }

    #[test]
    fn strikes_accumulate_per_revision_and_clear_on_success() {
        let log = "\
strike rev1 k1 exit code: 0xc0000005\n\
strike rev1 k1 exit code: 0xc0000005\n\
strike rev1 k2 unresponsive for 45 s\n\
clear rev1 k2\n\
strike rev2 k1 exit code: 0xc0000005\n";
        let s1 = parse_strikes(log, "rev1");
        assert_eq!(s1.get("k1"), Some(&2));
        assert_eq!(s1.get("k2"), None);
        let s2 = parse_strikes(log, "rev2");
        assert_eq!(s2.get("k1"), Some(&1));
    }
}
