//! Windows re-entrant `CRITICAL_SECTION` detour on `title+0x5247960`
//! (`unsafe extern "C" fn(slot_idx: u32)`), serializing the 8-worker `fwPool`
//! archetype load phase to prevent concurrent Loop 1 / Loop 2 UAF, non-atomic
//! bitset RMW, and SwissTable races.
//!
//! Kill-switch: `VICTORY_NO_FWPOOL_GUARD=1`.

use std::cell::UnsafeCell;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::System::Threading::{
    CRITICAL_SECTION, EnterCriticalSection, InitializeCriticalSectionAndSpinCount,
    LeaveCriticalSection, TryEnterCriticalSection,
};

pub use victory_core::fwpool::{
    FWPOOL_PROLOGUE, FWPOOL_RVA, NO_FWPOOL_GUARD_ENV, disabled_by_env, prologue_matches,
};

struct WinCriticalSection(UnsafeCell<CRITICAL_SECTION>);

// SAFETY: `CRITICAL_SECTION` is explicitly designed for concurrent access from
// any thread once initialized in-place at a fixed static address.
unsafe impl Send for WinCriticalSection {}
unsafe impl Sync for WinCriticalSection {}

// SAFETY: zero-initialized in `.bss`; initialized in-place via `FWPOOL_CS_INIT`
// before first use, never moved after `InitializeCriticalSectionAndSpinCount`.
static FWPOOL_CS: WinCriticalSection =
    WinCriticalSection(UnsafeCell::new(unsafe { std::mem::zeroed() }));
static FWPOOL_CS_INIT: Once = Once::new();
static FWPOOL_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static FWPOOL_CALLS: AtomicU64 = AtomicU64::new(0);
static FWPOOL_WAITS: AtomicU64 = AtomicU64::new(0);

fn critical_section() -> *mut CRITICAL_SECTION {
    FWPOOL_CS_INIT.call_once(|| {
        // SAFETY: `FWPOOL_CS` sits at a fixed static address for the process
        // lifetime; spin count 4000 avoids kernel transitions on short 8-worker bursts.
        unsafe { InitializeCriticalSectionAndSpinCount(FWPOOL_CS.0.get(), 4000) };
    });
    FWPOOL_CS.0.get()
}

struct CsLeaveGuard(*mut CRITICAL_SECTION);

impl Drop for CsLeaveGuard {
    fn drop(&mut self) {
        // SAFETY: matches the critical-section acquisition on the current thread.
        unsafe { LeaveCriticalSection(self.0) };
    }
}

/// Returns `(total_calls, contended_waits)` observed by [`guarded_fw_pool_worker`].
pub fn stats() -> (u64, u64) {
    (
        FWPOOL_CALLS.load(Ordering::Relaxed),
        FWPOOL_WAITS.load(Ordering::Relaxed),
    )
}

/// Win64 ABI detour for `title+0x5247960` (`ecx = slot_idx`, void return, no
/// XMM args/returns). Holds the process-wide re-entrant `CRITICAL_SECTION`
/// across the original function body.
unsafe extern "C" fn guarded_fw_pool_worker(slot_idx: u32) {
    let lock = critical_section();
    // SAFETY: `lock` is initialized once before the detour is placed and stays
    // valid for the process lifetime; Win32 `CRITICAL_SECTION` is re-entrant
    // on the owning thread.
    unsafe {
        if TryEnterCriticalSection(lock) == 0 {
            FWPOOL_WAITS.fetch_add(1, Ordering::Relaxed);
            EnterCriticalSection(lock);
        }
    }
    let _leave = CsLeaveGuard(lock);
    FWPOOL_CALLS.fetch_add(1, Ordering::Relaxed);
    let orig_addr = FWPOOL_ORIGINAL.load(Ordering::Acquire);
    // SAFETY: `detour::detour` publishes the relocated trampoline with Release
    // ordering before patching `title+0x5247960`.
    let orig: unsafe extern "C" fn(u32) = unsafe { std::mem::transmute(orig_addr) };
    unsafe { orig(slot_idx) };
}

/// Outcome of [`install`].
#[derive(Debug)]
pub enum InstallResult {
    DisabledByEnv,
    OutOfBounds,
    PrologueMismatch,
    Placed,
    DetourFailed(crate::detour::DetourError),
}

/// Verifies the exact 16-byte prologue at `base + rva` (inside `image_size`),
/// pre-initializes the re-entrant `CRITICAL_SECTION`, and detours `rva` to
/// [`guarded_fw_pool_worker`].
///
/// # Safety
/// `base..base + image_size` is the verified mapped title image and no title
/// thread is running yet.
pub unsafe fn install(
    base: usize,
    image_size: usize,
    rva: usize,
    expected_prologue: &[u8],
    rip_relative: &[usize],
) -> InstallResult {
    if disabled_by_env() {
        return InstallResult::DisabledByEnv;
    }
    if rva
        .checked_add(expected_prologue.len())
        .is_none_or(|end| end > image_size)
    {
        return InstallResult::OutOfBounds;
    }
    let target = base + rva;
    // SAFETY: bounds checked against `image_size`; caller guarantees mapped image.
    let found = unsafe { std::slice::from_raw_parts(target as *const u8, expected_prologue.len()) };
    if !prologue_matches(found, expected_prologue) {
        return InstallResult::PrologueMismatch;
    }
    // Pre-initialize the CRITICAL_SECTION before patching so worker threads
    // never race on first initialization.
    let _ = critical_section();
    // SAFETY: verified exact 16-byte prologue (`16 <= MAX_DISPLACED=19`),
    // 0 RIP-relative operands, 0 branch targets inside `+1..+15`, title idle.
    match unsafe {
        crate::detour::detour(
            target,
            expected_prologue,
            rip_relative,
            guarded_fw_pool_worker as *const () as usize,
            &FWPOOL_ORIGINAL,
        )
    } {
        Ok(()) => InstallResult::Placed,
        Err(e) => InstallResult::DetourFailed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_critical_section_is_reentrant_on_same_thread() {
        let cs = critical_section();
        unsafe {
            EnterCriticalSection(cs);
            let _g1 = CsLeaveGuard(cs);
            assert_ne!(TryEnterCriticalSection(cs), 0);
            let _g2 = CsLeaveGuard(cs);
            EnterCriticalSection(cs);
            let _g3 = CsLeaveGuard(cs);
        }
    }

    #[test]
    fn install_rejects_out_of_bounds_and_prologue_mismatch() {
        let fake_image = [0x90u8; 32];
        // SAFETY: `fake_image` is a valid readable slice of 32 bytes; neither
        // call reaches patching because bounds / prologue checks fail first.
        unsafe {
            assert!(matches!(
                install(
                    fake_image.as_ptr() as usize,
                    fake_image.len(),
                    24,
                    &FWPOOL_PROLOGUE,
                    &[]
                ),
                InstallResult::OutOfBounds
            ));
            assert!(matches!(
                install(
                    fake_image.as_ptr() as usize,
                    fake_image.len(),
                    0,
                    &FWPOOL_PROLOGUE,
                    &[]
                ),
                InstallResult::PrologueMismatch
            ));
        }
        let _ = stats();
    }
}
