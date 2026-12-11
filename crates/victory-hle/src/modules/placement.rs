//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware threads
//! each, seven of them the title's, which are the fourteen processors its
//! masks count. The title places its threads by those numbers with
//! `SetThreadGroupAffinity`, its only placement call (the five recording
//! threads share 8 to 12). On a host PC, passing those masks through puts the
//! five recording threads onto SMT siblings of cores 0..4 (on 8-core SMT CPUs)
//! or onto two-and-a-half physical cores / slower CCDs / E-cores.
//!
//! `VICTORY_CORES` says what is done:
//! - `fast`, the default: on heterogeneous hosts (dual-CCD X3D, hybrid P/E
//!   cores), title threads are bound to the host's better cores (`better()`)
//!   as each starts and console `SetThreadGroupAffinity` masks are dropped so
//!   they stay on those cores while background workers stay free across all
//!   of the process's processors. On uniform hosts (e.g. a single-CCD 8-core
//!   X3D), title affinity calls pass through untouched so the host keeps the
//!   title's per-thread cache affinity.
//! - `title`: translates console processor bits `0..13` to distinct host
//!   physical cores if the host has at least 14 cores of its fastest kind;
//!   otherwise drops the console masks.
//! - `free`: nothing is bound and no title affinity mask is passed on.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    NotTold,
    Groups,
    Few(usize),
}

fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores
                    .iter()
                    .map(|&core| listed(core))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .take(len as usize)
        .collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n]
        .iter()
        .rev()
        .fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// The host's better cores, as a mask of their processors: of its cores of
/// the fastest class, those under the largest third-level cache where the
/// sizes of those caches differ (a processor with stacked V-Cache on one
/// CCD), else all of that class.
fn better() -> Option<u64> {
    const ENTRY: usize = 56;
    let cores = classed_cores().ok()?;
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores
        .iter()
        .filter(|core| core.0 == fastest)
        .fold(0, |all, core| all | core.1);
    let caches: Vec<(u64, u64)> = described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .filter(|cache| cache.1 & fast != 0)
        .collect();
    let largest = caches.iter().map(|cache| cache.0).max();
    let under = caches
        .iter()
        .filter(|cache| Some(cache.0) == largest)
        .fold(0, |all, cache| all | cache.1);
    Some(if under & fast != 0 {
        under & fast
    } else {
        fast
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fast,
    Title,
    Free,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("VICTORY_CORES").as_deref().map(str::trim) {
            Ok("title") => Mode::Title,
            Ok("free") => Mode::Free,
            Ok("fast") | Err(_) => Mode::Fast,
            Ok(other) => {
                tracing::warn!(
                    "thread placement: VICTORY_CORES={other} is none of fast, title and free; fast is used"
                );
                Mode::Fast
            }
        };
        if mode == Mode::Free {
            tracing::info!("thread placement: VICTORY_CORES=free; nothing is bound");
        }
        mode
    })
}

/// Initializes thread placement (reading `VICTORY_CORES` and the host core
/// topology). Call once before any title code runs.
pub fn start() {
    let _ = bound_to();
}

fn bound_to() -> Option<usize> {
    static BOUND: OnceLock<Option<usize>> = OnceLock::new();
    *BOUND.get_or_init(|| if mode() == Mode::Fast { chosen() } else { None })
}

fn process_mask() -> Option<u64> {
    static ALLOWED: OnceLock<Option<u64>> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        let process =
            host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        (get(process, &mut allowed, &mut system) != 0 && allowed != 0).then_some(allowed as u64)
    })
}

fn chosen() -> Option<usize> {
    let Some(allowed) = process_mask() else {
        tracing::warn!(
            "thread placement: the host would not say the process's processors; nothing is bound"
        );
        return None;
    };
    let Some(better) = better() else {
        tracing::info!(
            "thread placement: the host does not describe its cores in one group; nothing is bound"
        );
        return None;
    };
    let wanted = better & allowed;
    if wanted == 0 || wanted == allowed {
        tracing::info!(
            processors = listed(allowed),
            "thread placement: the host's cores are all alike to the process; title affinity masks pass through"
        );
        return None;
    }
    tracing::info!(
        bound = listed(wanted),
        free = listed(allowed),
        "thread placement: title threads are bound to the host's better cores as each starts; \
         background workers run on all of the process's processors"
    );
    Some(wanted as usize)
}

static BOUND_THREADS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn bind(thread: *mut c_void) {
    let Some(mask) = bound_to() else { return };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(thread, mask) == 0 {
        if BOUND_THREADS[1].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    BOUND_THREADS[0].fetch_add(1, Relaxed);
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// Binds the calling thread (one that runs title code or frame callbacks) to
/// the host's better cores when `VICTORY_CORES=fast` chose a subset.
pub fn title_thread() {
    bind(current_thread());
}

const CREATE_SUSPENDED: u32 = 4;

pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    if bound_to().is_none() {
        return create(attributes, stack, start, parameter, flags, id);
    }
    let thread = create(
        attributes,
        stack,
        start,
        parameter,
        flags | CREATE_SUSPENDED,
        id,
    );
    if thread.is_null() {
        return thread;
    }
    bind(thread);
    if flags & CREATE_SUSPENDED == 0 {
        host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
    }
    thread
}

pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound
        }
        None if mode() == Mode::Free => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: VICTORY_CORES=free; SetThreadAffinityMask not passed on"
                )
            });
            mask.max(1)
        }
        None => {
            host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(
                thread, mask,
            )
        }
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    let found = classed_cores()?;
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found
        .iter()
        .filter(|core| core.0 == fastest && core.1 != 0)
        .map(|core| core.1)
        .collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first {
            format!("{first}")
        } else {
            format!("{first}-{}", n - 1)
        });
    }
    out.join(", ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placed {
    Host(u64),
    Dropped,
    AsItIs,
}

/// Decides `SetThreadGroupAffinity` handling in `Mode::Fast` on uniform hosts
/// (`bound_to().is_none()`): passes valid group-0 masks through so console
/// cache affinity stays intact, but drops masks that request logical CPUs
/// outside the process's allowed mask (e.g. raised recording-thread masks
/// `0x3F00` on 12-CPU hosts where bits 12..13 do not exist).
fn fast_uniform_placement(mask: u64, group: u16, allowed: Option<u64>) -> Placed {
    if group == 0
        && mask != 0
        && allowed.is_some_and(|allowed| mask & !allowed != 0)
    {
        Placed::Dropped
    } else {
        Placed::AsItIs
    }
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(
            (0..CONSOLE_PROCESSORS)
                .filter(|k| mask >> k & 1 == 1)
                .fold(0, |host, k| host | cores[k]),
        ),
        Err(_) => Placed::Dropped,
    }
}

fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(
            console = listed(mask),
            "thread placement: the title places a thread on console processors; not passed on"
        ),
    }
}

pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    let placed = match mode() {
        Mode::Title => placed(asked.mask as u64),
        Mode::Free => Placed::Dropped,
        Mode::Fast => {
            if bound_to().is_some() {
                Placed::Dropped
            } else {
                fast_uniform_placement(asked.mask as u64, asked.group, process_mask())
            }
        }
    };
    match placed {
        Placed::AsItIs => set(thread, affinity, previous),
        Placed::Host(mask) => {
            let host = GroupAffinity {
                mask: mask as usize,
                ..asked
            };
            let done = set(thread, &host, previous);
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.mask as u64, None, true);
            if previous.is_null() {
                return 1;
            }
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            get(thread, previous)
        }
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![
            hle_export!(SetThreadGroupAffinity),
            hle_export!(SetThreadAffinityMask),
            hle_export!(CreateThread),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_formats_processor_ranges() {
        assert_eq!(listed(0), "");
        assert_eq!(listed(0b1_1111 << 8), "8-12");
        assert_eq!(listed(0b10_0000_1111_1111), "0-7, 13");
        assert_eq!(listed(1), "0");
    }

    #[test]
    fn fast_uniform_drops_masks_outside_process_affinity() {
        // 12-CPU uniform host (CPUs 0..11 = 0x0FFF): 5 threads (0x1F00 = 8..12)
        // and 6 threads (0x3F00 = 8..13) both exceed CPU 11 and must be dropped.
        assert_eq!(
            fast_uniform_placement(0x1F00, 0, Some(0x0FFF)),
            Placed::Dropped
        );
        assert_eq!(
            fast_uniform_placement(0x3F00, 0, Some(0x0FFF)),
            Placed::Dropped
        );
        // 16-CPU uniform host (CPUs 0..15 = 0xFFFF): 5..8 threads (up to 0xFF00)
        // all fit cleanly and pass through.
        assert_eq!(
            fast_uniform_placement(0x1F00, 0, Some(0xFFFF)),
            Placed::AsItIs
        );
        assert_eq!(
            fast_uniform_placement(0x3F00, 0, Some(0xFFFF)),
            Placed::AsItIs
        );
        assert_eq!(
            fast_uniform_placement(0xFF00, 0, Some(0xFFFF)),
            Placed::AsItIs
        );
        // Masks on non-zero groups or unknown process masks stay untouched.
        assert_eq!(
            fast_uniform_placement(0xFF00, 1, Some(0x0FFF)),
            Placed::AsItIs
        );
        assert_eq!(fast_uniform_placement(0xFF00, 0, None), Placed::AsItIs);
    }
}
