//! Spare CPU sides of ordinary two-sided copies. The GPU side is always new.
//! Only the final Shadow drop may offer one: deferred refreshes, retired
//! shadows and in-flight card plans hold Arcs. A separately held resource
//! also prevents reuse. The mapping remains valid for the resource lifetime.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

// Only the measured allocation size is admitted.
const REUSE_SIZE: u64 = 256 << 10;
const CAP: u64 = 64 << 20;
const IDLE: Duration = Duration::from_secs(10);

struct Spare {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    since: Instant,
}

struct Pool {
    bins: BTreeMap<u64, Vec<Spare>>,
    bytes: u64,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    bins: BTreeMap::new(),
    bytes: 0,
});

#[cfg(test)]
pub(super) static ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

fn eligible(size: u64) -> bool {
    #[cfg(test)]
    if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    size == REUSE_SIZE
}

pub(super) fn take(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !eligible(size) {
        return None;
    }
    let spare = {
        let mut pool = POOL.try_lock().ok()?;
        let bin = pool.bins.get_mut(&size)?;
        let spare = bin.pop()?;
        if bin.is_empty() {
            pool.bins.remove(&size);
        }
        pool.bytes -= size;
        spare
    };
    if spare.since.elapsed() >= IDLE || crate::host::references(&spare.buffer) != 1 {
        return None;
    }
    let data = spare.data as *mut u8;
    // SAFETY: the pool owned the only live resource reference, the old
    // shadow is gone, and the original persistent mapping spans size.
    // Fresh committed-resource semantics include unwritten bytes and tail.
    unsafe { std::ptr::write_bytes(data, 0, size as usize) };
    Some((spare.buffer, data))
}

pub(super) fn give(buffer: ID3D12Resource, data: *mut u8, size: u64) {
    if data.is_null() || !eligible(size) {
        return;
    }
    let Ok(mut pool) = POOL.try_lock() else {
        return;
    };
    if pool.bytes + size > CAP || crate::host::references(&buffer) != 1 {
        return;
    }
    pool.bins.entry(size).or_default().push(Spare {
        buffer,
        data: data as usize,
        size,
        since: Instant::now(),
    });
    pool.bytes += size;
}

pub(super) fn trim() {
    let low_ram = crate::host::available_physical_ram().is_some_and(|n| n < 512 << 20);
    let mut gone = Vec::new();
    if let Ok(mut pool) = POOL.try_lock() {
        let mut bytes = pool.bytes;
        pool.bins.retain(|_, bin| {
            let mut i = 0;
            while i < bin.len() {
                if low_ram || bin[i].since.elapsed() >= IDLE {
                    let spare = bin.swap_remove(i);
                    bytes -= spare.size;
                    gone.push(spare);
                } else {
                    i += 1;
                }
            }
            !bin.is_empty()
        });
        pool.bytes = bytes;
    }
    // Resource destruction does not hold the pool lock.
    drop(gone);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use windows::core::Interface;

    fn drain_pool() {
        let mut gone = Vec::new();
        if let Ok(mut pool) = POOL.lock() {
            for (_, mut bin) in std::mem::take(&mut pool.bins) {
                gone.append(&mut bin);
            }
            pool.bytes = 0;
        }
        drop(gone);
    }

    #[test]
    fn only_256k_buffers_with_exclusive_ownership_are_reused_and_zeroed() {
        drain_pool();
        assert!(eligible(REUSE_SIZE));
        assert!(!eligible(64 << 10));
        assert!(!eligible(512 << 10));

        ENABLED.store(false, Ordering::Relaxed);
        assert!(!eligible(REUSE_SIZE));
        ENABLED.store(true, Ordering::Relaxed);

        let Some(host) = crate::host::host() else {
            return;
        };

        // Non-exclusive reference must not be pooled.
        let (buf, data) = host.shared_buffer(REUSE_SIZE).expect("256 KiB staging");
        let extra_ref = buf.clone();
        give(buf, data, REUSE_SIZE);
        assert!(take(REUSE_SIZE).is_none());
        drop(extra_ref);

        // Exclusive 256 KiB staging is reused with identical COM pointer and zeroed bytes.
        let (buf, data) = host.shared_buffer(REUSE_SIZE).expect("256 KiB staging");
        let raw_before = buf.as_raw() as usize;
        // SAFETY: persistent mapping of REUSE_SIZE bytes.
        unsafe { std::ptr::write_bytes(data, 0xA5, REUSE_SIZE as usize) };
        give(buf, data, REUSE_SIZE);

        let (reused, reused_data) = take(REUSE_SIZE).expect("reused 256 KiB staging");
        assert_eq!(reused.as_raw() as usize, raw_before);
        assert_eq!(reused_data, data);
        // SAFETY: persistent mapping of REUSE_SIZE bytes, freshly zeroed by take().
        let bytes = unsafe { std::slice::from_raw_parts(reused_data, REUSE_SIZE as usize) };
        assert!(bytes.iter().all(|&b| b == 0));

        drop(reused);
        drain_pool();
    }
}
