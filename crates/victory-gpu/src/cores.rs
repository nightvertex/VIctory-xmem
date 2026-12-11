//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// The system's processor sets of group 0: each one's id, its efficiency
/// class (higher is faster), its core (which two of them may share), and its
/// logical processor index within group 0.
fn cpu_sets_with_processors() -> Vec<(u32, u8, u8, u8)> {
    use windows_sys::Win32::System::SystemInformation::{
        GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe {
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0)
    };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe {
        GetSystemCpuSetInformation(
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
            GetCurrentProcess(),
            0,
        )
    };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe {
            &*(buffer
                .as_ptr()
                .cast::<u8>()
                .add(at)
                .cast::<SYSTEM_CPU_SET_INFORMATION>())
        };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((
                set.Id,
                set.EfficiencyClass,
                set.CoreIndex,
                set.LogicalProcessorIndex,
            ));
        }
        at += info.Size as usize;
    }
    sets
}

/// The system's processor sets of group 0: each one's id, its efficiency
/// class (higher is faster) and its core (which two of them may share).
fn cpu_sets() -> Vec<(u32, u8, u8)> {
    cpu_sets_with_processors()
        .into_iter()
        .map(|(id, class, core, _)| (id, class, core))
        .collect()
}

/// The bytes of the last-level cache each processor set of group 0 shares,
/// by set id (none known: empty).
fn l3_of_sets() -> Vec<(u32, u32)> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, GetSystemCpuSetInformation, RelationCache,
        SYSTEM_CPU_SET_INFORMATION, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // The largest cache of each logical processor of group 0, by its index.
    let mut by_processor = [0u32; 64];
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(RelationCache, buffer.as_mut_ptr().cast(), &mut bytes)
    };
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe {
            &*(buffer
                .as_ptr()
                .cast::<u8>()
                .add(at)
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>())
        };
        if info.Size == 0 {
            break;
        }
        if info.Relationship == RelationCache {
            // SAFETY: a cache record (asked for), with at least its first group mask.
            let cache = unsafe { &info.Anonymous.Cache };
            let mask = unsafe { cache.Anonymous.GroupMask };
            if mask.Group == 0 {
                for (p, size) in by_processor.iter_mut().enumerate() {
                    if mask.Mask >> p & 1 != 0 {
                        *size = (*size).max(cache.CacheSize);
                    }
                }
            }
        }
        at += info.Size as usize;
    }
    // Processor indices to set ids.
    let mut bytes = 0u32;
    // SAFETY: as for `cpu_sets`.
    unsafe {
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0)
    };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above.
    let ok = unsafe {
        GetSystemCpuSetInformation(
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
            GetCurrentProcess(),
            0,
        )
    };
    let mut sizes = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe {
            &*(buffer
                .as_ptr()
                .cast::<u8>()
                .add(at)
                .cast::<SYSTEM_CPU_SET_INFORMATION>())
        };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0
            && let Some(&size) = by_processor.get(set.LogicalProcessorIndex as usize)
        {
            sizes.push((set.Id, size));
        }
        at += info.Size as usize;
    }
    sizes
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_by_class(sets: &[(u32, u8, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() {
        Vec::new()
    } else {
        fast
    }
}

/// The sets on the largest last-level cache (`l3`: bytes by set id), if
/// another one is smaller and the largest serves at least eight sets.
fn fast_by_cache(sets: &[(u32, u8, u8)], l3: &[(u32, u32)]) -> Vec<u32> {
    let size = |id: u32| l3.iter().find(|s| s.0 == id).map_or(0, |s| s.1);
    let sizes: Vec<u32> = sets.iter().map(|s| size(s.0)).collect();
    let (Some(&most), Some(&least)) = (sizes.iter().max(), sizes.iter().min()) else {
        return Vec::new();
    };
    if least == 0 || least == most {
        return Vec::new();
    }
    let fast: Vec<u32> = sets
        .iter()
        .filter(|s| size(s.0) == most)
        .map(|s| s.0)
        .collect();
    if fast.len() < 8 { Vec::new() } else { fast }
}

/// The fast sets: those of the fastest class if there are slower ones, else
/// those of the largest cache.
fn fast_sets(sets: &[(u32, u8, u8)]) -> Vec<u32> {
    let by_class = fast_by_class(sets);
    if !by_class.is_empty() {
        return by_class;
    }
    static L3: std::sync::OnceLock<Vec<(u32, u32)>> = std::sync::OnceLock::new();
    fast_by_cache(sets, L3.get_or_init(l3_of_sets))
}

/// Asks the system to run the calling thread on the fast cores only, where
/// the processor has two kinds: the threads a frame waits for one by one,
/// and those they share their work with. Not those that work beside the rest
/// as well (lists translated, descriptors made): more threads by then than
/// the fast cores run at a time, while the slow ones stood idle. That fork's
/// submit thread was found on a slow one in 1,529 looks of 24,021. (A
/// selection of processors is a preference the scheduler keeps unless nothing
/// of it is free.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenThread, SetThreadSelectedCpuSets, THREAD_SET_LIMITED_INFORMATION,
    };
    static FAST: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
    let (fast, of) = FAST.get_or_init(|| {
        let sets = cpu_sets();
        (fast_sets(&sets), sets.len())
    });
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread handle, closed immediately after setting CPU sets.
    let thread = unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, GetCurrentThreadId()) };
    if thread.is_null() {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
        return;
    }
    // SAFETY: a valid thread handle and the system's own set ids.
    unsafe {
        SetThreadSelectedCpuSets(thread, fast.as_ptr(), fast.len() as u32);
        CloseHandle(thread);
    }
    tracing::info!(
        what,
        fast = fast.len(),
        of,
        "the thread is kept on the fast cores"
    );
}

/// Computes the group-0 affinity mask of secondary cores (non-V-Cache CCD on
/// dual-CCD X3D or E-cores on hybrid P/E CPUs) given processor sets
/// `(id, efficiency_class, core_index, logical_processor)`, per-set L3 sizes,
/// and the process's allowed affinity mask. Returns `None` on uniform CPUs or
/// when no secondary processors are permitted by `allowed`.
fn secondary_mask(
    sets: &[(u32, u8, u8, u8)],
    l3: &[(u32, u32)],
    allowed: u64,
) -> Option<usize> {
    let basic: Vec<(u32, u8, u8)> = sets
        .iter()
        .map(|&(id, class, core, _)| (id, class, core))
        .collect();
    let fast = {
        let by_class = fast_by_class(&basic);
        if !by_class.is_empty() {
            by_class
        } else {
            fast_by_cache(&basic, l3)
        }
    };
    if fast.is_empty() {
        return None;
    }
    let mut fast_mask = 0u64;
    for &(id, _, _, lp) in sets {
        if usize::from(lp) < usize::BITS as usize && fast.contains(&id) {
            fast_mask |= 1u64 << lp;
        }
    }
    let secondary = allowed & !fast_mask;
    if secondary == 0 || secondary == allowed {
        return None;
    }
    usize::try_from(secondary).ok()
}

/// Pins a background worker thread (I/O, decompression, audio decode, cache
/// persistence, telemetry) onto secondary cores (non-V-Cache CCD or E-cores) on
/// heterogeneous CPUs using `SetThreadAffinityMask` (which maps directly to
/// `sched_setaffinity` under Wine as well as native Windows).
///
/// No-op on uniform CPUs (e.g. single-CCD 7800X3D/9800X3D, uniform dual-CCD
/// 9950X) or when `VICTORY_CORES=free`. Never call this on frame-critical or
/// hot-lock threads (`victory-submit`, `relay`, `texture pass`, `um-demand`,
/// `dsp`, `jobs`).
pub fn pin_background_worker(what: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, SetThreadAffinityMask,
    };
    static SECONDARY: std::sync::OnceLock<Option<(usize, u32, usize)>> = std::sync::OnceLock::new();
    let target = *SECONDARY.get_or_init(|| {
        if std::env::var("VICTORY_CORES")
            .ok()
            .is_some_and(|v| v.trim() == "free")
        {
            return None;
        }
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: querying our own process affinity mask into stack variables.
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } == 0 {
            return None;
        }
        let sets = cpu_sets_with_processors();
        let l3 = l3_of_sets();
        let mask = secondary_mask(&sets, &l3, allowed as u64)?;
        let count = mask.count_ones();
        let of = sets.len();
        tracing::info!(
            secondary = count,
            of,
            mask = format_args!("{mask:#x}"),
            "secondary cores detected; background workers pinned off primary CCD/P-cores"
        );
        Some((mask, count, of))
    });
    let Some((mask, secondary, of)) = target else {
        return;
    };
    // SAFETY: adjusts only the calling thread's affinity to a subset of the
    // process's allowed processors.
    let prev = unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
    if prev == 0 {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                what,
                mask = format_args!("{mask:#x}"),
                error = %std::io::Error::last_os_error(),
                "background worker could not be pinned to secondary cores"
            );
        }
    } else {
        tracing::debug!(
            what,
            secondary,
            of,
            mask = format_args!("{mask:#x}"),
            "background worker pinned to secondary cores"
        );
    }
}

/// Lowers the calling thread's scheduling priority for background work so it
/// yields to title frame threads and `victory-submit` under CPU contention
/// (under Wine/Linux, `THREAD_PRIORITY_LOWEST` maps to `nice +6` and
/// `THREAD_PRIORITY_IDLE` maps to `nice +19`, while positive priorities stay
/// at `nice 0` without `CAP_SYS_NICE`).
pub(crate) fn set_background_priority(idle: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE, THREAD_PRIORITY_LOWEST,
        };
        let prio = if idle {
            THREAD_PRIORITY_IDLE
        } else {
            THREAD_PRIORITY_LOWEST
        };
        // SAFETY: adjusts only the calling thread's scheduling priority.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), prio);
        }
    }
    #[cfg(not(windows))]
    let _ = idle;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(
            fast_by_class(&[(256, 1, 0), (257, 1, 0), (258, 0, 2)]),
            [256, 257]
        );
        assert!(fast_by_class(&[(256, 0, 0), (257, 0, 1)]).is_empty());
        assert!(fast_by_class(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test"))
            .join()
            .unwrap();
    }

    const MB: u32 = 1 << 20;

    /// `n` sets of one class, two to a core, from id 256.
    fn alike(n: u32) -> Vec<(u32, u8, u8)> {
        (0..n).map(|i| (256 + i, 0, (i / 2) as u8)).collect()
    }

    #[test]
    fn the_largest_cache_is_fast_only_where_the_caches_differ() {
        // Two complexes, one with the stacked cache (9950X3D: 16 sets each).
        let sets = alike(32);
        let l3: Vec<(u32, u32)> = (0..32)
            .map(|i| (256 + i, if i < 16 { 96 * MB } else { 32 * MB }))
            .collect();
        assert_eq!(fast_by_cache(&sets, &l3), (256..272).collect::<Vec<_>>());
        // The stacked cache on the second complex: that one.
        let flipped: Vec<(u32, u32)> = (0..32)
            .map(|i| (256 + i, if i < 16 { 32 * MB } else { 96 * MB }))
            .collect();
        assert_eq!(
            fast_by_cache(&sets, &flipped),
            (272..288).collect::<Vec<_>>()
        );
        // Two complexes alike (9950X): nothing.
        let even: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, 32 * MB)).collect();
        assert!(fast_by_cache(&sets, &even).is_empty());
        // One complex (7800X3D, 9800X3D): nothing.
        let one: Vec<(u32, u32)> = (0..16).map(|i| (256 + i, 96 * MB)).collect();
        assert!(fast_by_cache(&alike(16), &one).is_empty());
        // Caches not known: nothing.
        assert!(fast_by_cache(&sets, &[]).is_empty());
        assert!(fast_by_cache(&sets, &l3[..16]).is_empty());
        // A larger cache of under eight sets: nothing.
        let few: Vec<(u32, u32)> = (0..32)
            .map(|i| (256 + i, if i < 4 { 64 * MB } else { 32 * MB }))
            .collect();
        assert!(fast_by_cache(&sets, &few).is_empty());
    }

    #[test]
    fn two_kinds_of_cores_still_go_by_their_class() {
        // Eight fast cores (two sets each) and eight slow ones, the caches
        // told to differ too: the class decides, whatever the caches say.
        let sets: Vec<(u32, u8, u8)> = (0..16)
            .map(|n| (n, 1, n as u8 / 2 * 2))
            .chain((16..24).map(|n| (n, 0, n as u8)))
            .collect();
        assert_eq!(fast_sets(&sets), (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn secondary_mask_pins_only_on_heterogeneous_topologies() {
        // Dual-CCD X3D (9950X3D: 0..15 have 96 MB L3, 16..31 have 32 MB L3).
        let sets: Vec<(u32, u8, u8, u8)> = (0..32u32)
            .map(|i| (256 + i, 0, (i / 2) as u8, i as u8))
            .collect();
        let l3: Vec<(u32, u32)> = (0..32u32)
            .map(|i| (256 + i, if i < 16 { 96 * MB } else { 32 * MB }))
            .collect();
        let all32 = (1u64 << 32) - 1;
        assert_eq!(
            secondary_mask(&sets, &l3, all32),
            Some(0xFFFF_0000usize)
        );
        // Reversed CCD layout (V-Cache on CCD1: 16..31).
        let flipped: Vec<(u32, u32)> = (0..32u32)
            .map(|i| (256 + i, if i < 16 { 32 * MB } else { 96 * MB }))
            .collect();
        assert_eq!(
            secondary_mask(&sets, &flipped, all32),
            Some(0x0000_FFFFusize)
        );
        // Process already restricted to V-Cache CCD: no secondary cores allowed.
        assert_eq!(secondary_mask(&sets, &l3, 0x0000_FFFF), None);

        // Hybrid Intel P/E (16 P logical CPUs class 1 + 8 E logical CPUs class 0).
        let hybrid: Vec<(u32, u8, u8, u8)> = (0..16u32)
            .map(|i| (256 + i, 1, (i / 2) as u8, i as u8))
            .chain((16..24u32).map(|i| (256 + i, 0, i as u8, i as u8)))
            .collect();
        assert_eq!(
            secondary_mask(&hybrid, &[], (1u64 << 24) - 1),
            Some(0x00FF_0000usize)
        );

        // Uniform single-CCD (7800X3D/9800X3D): returns None.
        let single: Vec<(u32, u8, u8, u8)> = (0..16u32)
            .map(|i| (256 + i, 0, (i / 2) as u8, i as u8))
            .collect();
        let single_l3: Vec<(u32, u32)> = (0..16u32).map(|i| (256 + i, 96 * MB)).collect();
        assert_eq!(secondary_mask(&single, &single_l3, 0xFFFF), None);

        // Uniform dual-CCD (9950X): returns None.
        let even_l3: Vec<(u32, u32)> = (0..32u32).map(|i| (256 + i, 32 * MB)).collect();
        assert_eq!(secondary_mask(&sets, &even_l3, all32), None);

        // Live call on a fresh thread is safe on any host topology.
        std::thread::spawn(|| pin_background_worker("test"))
            .join()
            .unwrap();
    }
}
