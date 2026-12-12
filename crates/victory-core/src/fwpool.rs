//! Portable core logic for the `+0x5247960` `fwPool` multi-worker race guard
//! (kill-switch parsing, exact 16-byte prologue verification, and a portable
//! re-entrant mutual exclusion model tested on Linux).

use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;

/// Kill-switch environment variable (`VICTORY_NO_FWPOOL_GUARD=1` disables the
/// `+0x5247960` `CRITICAL_SECTION` detour).
pub const NO_FWPOOL_GUARD_ENV: &str = "VICTORY_NO_FWPOOL_GUARD";

/// Verified RVA of the 8-worker `fwPool` update routine in retail build
/// `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`.
pub const FWPOOL_RVA: usize = 0x524_7960;

/// Verified 16-byte position-independent prologue at `title+0x5247960`:
/// `push r15; push r14; push r13; push r12; push rsi; push rdi; push rbp;
/// push rbx; sub rsp, 0x48` (0 RIP-relative operands, 0 branch targets inside
/// `+1..+15`).
pub const FWPOOL_PROLOGUE: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x48,
];

/// Parses a kill-switch env value (`"1"`, `"true"`, `"yes"`, or `"on"`
/// disables the guard; case-insensitive).
pub fn is_disabled_env(val: Option<&str>) -> bool {
    val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether `VICTORY_NO_FWPOOL_GUARD` is enabled in the process environment.
pub fn disabled_by_env() -> bool {
    is_disabled_env(std::env::var(NO_FWPOOL_GUARD_ENV).ok().as_deref())
}

/// Verifies that `found` begins with the exact `expected` prologue bytes.
pub fn prologue_matches(found: &[u8], expected: &[u8]) -> bool {
    !expected.is_empty() && found.len() >= expected.len() && &found[..expected.len()] == expected
}

/// Portable re-entrant lock mirroring Win32 `CRITICAL_SECTION` semantics:
/// the same thread may re-enter arbitrarily deeply without deadlocking, while
/// distinct threads are strictly serialized.
pub struct ReentrantLock {
    state: Mutex<(Option<ThreadId>, u32)>,
    cv: Condvar,
}

impl Default for ReentrantLock {
    fn default() -> Self {
        Self::new()
    }
}

impl ReentrantLock {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new((None, 0)),
            cv: Condvar::new(),
        }
    }

    pub fn enter(&self) -> ReentrantLockGuard<'_> {
        let me = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(owner) = st.0 {
            if owner == me {
                st.1 += 1;
                return ReentrantLockGuard { lock: self };
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.0 = Some(me);
        st.1 = 1;
        ReentrantLockGuard { lock: self }
    }

    pub fn depth_on_current_thread(&self) -> u32 {
        let me = std::thread::current().id();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.0 == Some(me) { st.1 } else { 0 }
    }

    fn leave(&self) {
        let me = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert_eq!(st.0, Some(me));
        st.1 -= 1;
        if st.1 == 0 {
            st.0 = None;
            self.cv.notify_one();
        }
    }
}

pub struct ReentrantLockGuard<'a> {
    lock: &'a ReentrantLock,
}

impl Drop for ReentrantLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn prologue_match_checks_exact_16_bytes_and_rejects_mutations() {
        assert_eq!(FWPOOL_PROLOGUE.len(), 16);
        let mut buf = [0x90u8; 32];
        buf[..16].copy_from_slice(&FWPOOL_PROLOGUE);
        assert!(prologue_matches(&buf, &FWPOOL_PROLOGUE));
        assert!(prologue_matches(&FWPOOL_PROLOGUE, &FWPOOL_PROLOGUE));
        assert!(!prologue_matches(&FWPOOL_PROLOGUE[..15], &FWPOOL_PROLOGUE));
        assert!(!prologue_matches(&buf, &[]));

        // Mutating any single byte of the 16-byte prologue must be rejected.
        for i in 0..16 {
            let mut mutated = buf;
            mutated[i] ^= 0x01;
            assert!(
                !prologue_matches(&mutated, &FWPOOL_PROLOGUE),
                "mutation at byte {i} was not rejected"
            );
        }
    }

    #[test]
    fn kill_switch_parses_victory_no_fwpool_guard() {
        assert!(!is_disabled_env(None));
        assert!(!is_disabled_env(Some("")));
        assert!(!is_disabled_env(Some("0")));
        assert!(!is_disabled_env(Some("false")));
        assert!(!is_disabled_env(Some("off")));
        assert!(is_disabled_env(Some("1")));
        assert!(is_disabled_env(Some(" 1\t")));
        assert!(is_disabled_env(Some("true")));
        assert!(is_disabled_env(Some("YES")));
        assert!(is_disabled_env(Some(" on ")));
    }

    #[test]
    fn reentrant_guard_allows_nested_same_thread_calls_and_serializes_8_workers() {
        struct SharedPoolState {
            lock: ReentrantLock,
            // Non-atomic state protected solely by `lock` (mirrors 0x1477acce8 RMW + SwissTable
            // and Loop 1 / Loop 2 publish-then-refcount vtable invariant).
            bitset: UnsafeCell<[u32; 8]>,
            vtable_live: UnsafeCell<[u64; 256]>,
            refcounts: UnsafeCell<[u16; 256]>,
            total_calls: UnsafeCell<u64>,
            active_inside: AtomicUsize,
        }
        // SAFETY: interior fields are only accessed while holding `self.lock`.
        unsafe impl Sync for SharedPoolState {}

        let shared = Arc::new(SharedPoolState {
            lock: ReentrantLock::new(),
            bitset: UnsafeCell::new([0u32; 8]),
            vtable_live: UnsafeCell::new([0u64; 256]),
            refcounts: UnsafeCell::new([0u16; 256]),
            total_calls: UnsafeCell::new(0),
            active_inside: AtomicUsize::new(0),
        });

        fn guarded_worker(shared: &SharedPoolState, slot_idx: u32, depth: u32) {
            let _g = shared.lock.enter();
            let prev = shared.active_inside.fetch_add(1, Ordering::AcqRel);
            // Only the owning thread may be inside; if depth == 0, prev must be 0.
            if depth == 0 {
                assert_eq!(prev, 0, "concurrent thread entered guarded fwPool worker");
                assert_eq!(shared.lock.depth_on_current_thread(), 1);
            } else {
                assert_eq!(shared.lock.depth_on_current_thread(), depth + 1);
            }
            // SAFETY: exclusive ownership guaranteed by `shared.lock`.
            unsafe {
                let idx = (slot_idx as usize) & 255;
                let vtables = &mut *shared.vtable_live.get();
                let refs = &mut *shared.refcounts.get();
                if depth == 0 {
                    // Simulate Loop 1 publishing an object before incrementing refcount.
                    vtables[idx] = 0x1400_1234;
                    std::thread::yield_now();
                    refs[idx] = refs[idx].wrapping_add(1);
                }
                // Verify no concurrent Loop 2 worker cleared the vtable under us.
                assert_eq!(vtables[idx], 0x1400_1234, "vtable clobbered for slot {idx}");
                assert!(refs[idx] >= 1, "refcount missing for slot {idx}");

                let bits = &mut *shared.bitset.get();
                let word = (slot_idx as usize >> 5) & 7;
                let mask = 1u32 << (slot_idx & 31);
                bits[word] |= mask;
                *shared.total_calls.get() += 1;
            }
            // Exercise nested re-entrancy on the same thread (depth 0 -> 1 -> 2).
            if depth < 2 && slot_idx.is_multiple_of(7) {
                guarded_worker(shared, slot_idx, depth + 1);
            }
            shared.active_inside.fetch_sub(1, Ordering::AcqRel);
        }

        // Mirror `0x9dd0bd` + 7 `0x2677460` workers = 8 concurrent threads.
        let mut expected_calls = 0u64;
        for t in 0..8u32 {
            for i in 0..32u32 {
                let slot = t * 32 + i;
                expected_calls += if slot.is_multiple_of(7) { 3 } else { 1 };
            }
        }
        std::thread::scope(|s| {
            for t in 0..8u32 {
                let shared = Arc::clone(&shared);
                s.spawn(move || {
                    for i in 0..32u32 {
                        guarded_worker(&shared, t * 32 + i, 0);
                    }
                });
            }
        });
        assert_eq!(shared.lock.depth_on_current_thread(), 0);
        // SAFETY: all worker threads joined.
        unsafe {
            assert_eq!(*shared.bitset.get(), [u32::MAX; 8]);
            assert_eq!(*shared.total_calls.get(), expected_calls);
            assert!(
                shared
                    .vtable_live
                    .get()
                    .read()
                    .iter()
                    .all(|&v| v == 0x1400_1234)
            );
            assert!(shared.refcounts.get().read().iter().all(|&r| r == 1));
        }
    }
}
