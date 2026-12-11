//! Near-image memory allocation and RIP-relative patch helpers for title code
//! stubs and relocated data tables within ±2 GiB (`rel32`) reach.
//!
//! Adapted from `PengVIn/crates/pengvin-loader/src/near.rs` (GPL-3.0-or-later)
//! for Windows `VirtualAlloc` / `VirtualProtect` / `FlushInstructionCache`.

use std::ops::Range;

/// Five-byte `jmp rel32` (`E9 disp32`) from `at` to `to`, if in 32-bit range.
pub(crate) fn jump(at: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i128 - (at as i128 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// Five-byte `call rel32` (`E8 disp32`) from `at` to `to`, if in 32-bit range.
pub(crate) fn call(at: usize, to: usize) -> Option<[u8; 5]> {
    let mut out = jump(at, to)?;
    out[0] = 0xe8;
    Some(out)
}

/// Signed 32-bit RIP-relative displacement from instruction end `next` to `to`.
pub(crate) fn rel32(next: usize, to: usize) -> Option<[u8; 4]> {
    Some(i32::try_from(to as i128 - next as i128).ok()?.to_le_bytes())
}

/// Whether `[ptr, ptr + len)` is within signed 32-bit displacement reach of
/// every address in `reach`.
pub(crate) fn in_reach(reach: &Range<usize>, ptr: usize, len: usize) -> bool {
    let Some(end) = ptr.checked_add(len) else {
        return false;
    };
    i32::try_from(ptr as i128 - reach.end as i128).is_ok()
        && i32::try_from(end as i128 - reach.start as i128).is_ok()
}

/// Allocates `len` zeroed read-write bytes within signed 32-bit displacement
/// reach of every address in `reach` (`±1.5 GiB` probe around `reach`).
///
/// The allocation is leaked unless freed with [`free_near`].
#[cfg(windows)]
pub(crate) fn alloc_near_range(reach: Range<usize>, len: usize) -> anyhow::Result<*mut u8> {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };

    const GRANULE: usize = 0x1_0000;
    const MAX_SPAN: usize = 0x6000_0000; // 1.5 GiB each side
    let len = len.max(1);
    if reach.end < reach.start || reach.end - reach.start >= MAX_SPAN || len >= MAX_SPAN {
        anyhow::bail!("range or allocation too large for near rel32 reach");
    }
    let below_start = reach.start & !(GRANULE - 1);
    let above_start = reach.end.next_multiple_of(GRANULE);
    let steps = MAX_SPAN / GRANULE;
    for k in 0..steps {
        let down = below_start.checked_sub((k + 1) * GRANULE);
        let up = above_start.checked_add(k * GRANULE);
        for hint in [down, up].into_iter().flatten() {
            if hint < GRANULE || !in_reach(&reach, hint, len) {
                continue;
            }
            // SAFETY: probing free virtual address space for a fresh RW mapping.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if p.is_null() {
                continue;
            }
            if in_reach(&reach, p as usize, len) {
                return Ok(p.cast());
            }
            // SAFETY: just allocated above; out of requested rel32 reach.
            unsafe {
                VirtualFree(p, 0, MEM_RELEASE);
            }
        }
    }
    anyhow::bail!(
        "no free region within rel32 reach of {:#x}..{:#x} for {len} bytes",
        reach.start,
        reach.end
    )
}

/// Releases an allocation returned by [`alloc_near_range`].
///
/// # Safety
/// `ptr` was returned by [`alloc_near_range`] and is no longer referenced.
#[cfg(windows)]
pub(crate) unsafe fn free_near(ptr: *mut u8) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    if !ptr.is_null() {
        // SAFETY: caller's contract.
        unsafe {
            VirtualFree(ptr.cast(), 0, MEM_RELEASE);
        }
    }
}

/// Copies `bytes` into a fresh `PAGE_EXECUTE_READ` page within 32-bit jump/call
/// reach of `at`, flushes the instruction cache, and returns its address.
#[cfg(windows)]
pub(crate) fn place_near(what: &str, at: usize, bytes: &[u8]) -> Option<usize> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    const INSTRUCTION: usize = 15;
    let len = bytes.len().max(1);
    let place = alloc_near_range(at..at.saturating_add(INSTRUCTION), len).ok()?;
    // SAFETY: `place` is a fresh RW allocation of at least `bytes.len()` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), place, bytes.len());
        let mut old = 0u32;
        if VirtualProtect(place.cast(), len, PAGE_EXECUTE_READ, &mut old) == 0 {
            tracing::error!(what, "near: could not seal stub page read-execute");
            free_near(place);
            return None;
        }
        FlushInstructionCache(GetCurrentProcess(), place.cast(), len);
    }
    Some(place as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_call_and_rel32_check_signed_32bit_reach() {
        let at = 0x1_4000_0000usize;
        let to = at + 0x1234;
        let j = jump(at, to).unwrap();
        assert_eq!(j[0], 0xe9);
        assert_eq!(i32::from_le_bytes(j[1..].try_into().unwrap()), 0x1234 - 5);

        let c = call(at, to).unwrap();
        assert_eq!(c[0], 0xe8);
        assert_eq!(&c[1..], &j[1..]);

        assert_eq!(
            rel32(at + 7, at + 0x1007),
            Some(0x1000i32.to_le_bytes())
        );
        assert_eq!(jump(at, at + (1usize << 31) + 5), None);
        assert!(in_reach(&(at..at + 0x1000), at + 0x10_0000, 0x2000));
        assert!(!in_reach(&(at..at + 0x1000), at + 0x8000_0000, 0x2000));
    }

    #[cfg(windows)]
    #[test]
    fn place_near_allocates_executable_reachable_stub() {
        let anchor = jump_call_and_rel32_check_signed_32bit_reach as *const () as usize;
        // mov eax, 42; ret
        let stub_bytes = [0xb8, 42, 0, 0, 0, 0xc3];
        let stub = place_near("test", anchor, &stub_bytes).expect("near stub");
        assert!(jump(anchor, stub).is_some());
        // SAFETY: valid x64 function returning u32 with no arguments.
        let f: extern "system" fn() -> u32 = unsafe { std::mem::transmute(stub) };
        assert_eq!(f(), 42);
    }
}
