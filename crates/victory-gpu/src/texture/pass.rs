//! The passes over textures picked by index (`crate::draw::State::heap_textures`)
//! on a thread of their own, with host lists of their own. A pass ran on a
//! thread that records the frame, and the card waits for what that thread
//! records: its time was held to an allowance, and what did not fit waited
//! for later frames (title textures 1.5 s late on average, run
//! `play-20261202-150300`). The pass uses nothing of the list it records
//! into but a place for its uploads and for the notes of when a slot may
//! show its new texture.
//!
//! A list of the thread's goes to the card with the next submission of the
//! title, in the same call and ahead of the title's lists ([`take`],
//! `Host::send_late`): a call of its own would end in a drain of the card.
//! It is reset once that submission has finished.
//!
//! The pass before a bake stays in the list of the bake's draw, which must
//! find its sources uploaded.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

use crate::host::HostList;

/// A list of the thread's, and the submission it went with (0: none yet).
pub(crate) struct Rider {
    list: HostList,
    sent: AtomicU64,
}

// SAFETY: as a title's host list: recorded by one thread, closed, then read
// by the thread that submits it, and reset by the first once it has run.
unsafe impl Send for Rider {}
unsafe impl Sync for Rider {}

impl Rider {
    pub(crate) fn list(&self) -> &HostList {
        &self.list
    }

    /// It went with submission `number`.
    pub(crate) fn sent(&self, number: u64) {
        self.sent.store(number, Relaxed);
    }
}

/// The lists the thread has at most: enough to stay ahead of the GPU's
/// 2-3 frame submission pipeline during high-speed streaming bursts without
/// stalling in a 1 ms sleep loop.
const LISTS: usize = 12;

/// The passes in a row for one waking at most, each cut for time and
/// followed by the next at once.
const AGAIN: usize = 12;

/// The heaps whose pass is asked for: the title heap at an address, or
/// `None` for the heap of `crate::records::canon`.
static WANTED: (Mutex<Vec<Option<usize>>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// Closed lists that wait for a submission to go with, oldest first.
static READY: Mutex<Vec<Arc<Rider>>> = Mutex::new(Vec::new());

/// Asks for a pass over the textures of `heap` (a title heap's address;
/// `None`: the heap of `crate::records::canon`): once for each frame, by
/// whoever first records into it.
pub(crate) fn wake(heap: Option<usize>) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        // Without it no texture picked by index is ever uploaded.
        if let Err(e) = std::thread::Builder::new()
            .name("texture pass".into())
            .spawn(run)
        {
            crate::host::fail(format_args!("no thread for the texture passes: {e}"));
        }
    });
    let mut wanted = WANTED.0.lock().unwrap_or_else(|e| e.into_inner());
    if !wanted.contains(&heap) {
        wanted.push(heap);
    }
    WANTED.1.notify_one();
}

/// The lists that wait for a submission: the caller sends them ahead of its
/// own and tells each which submission that was ([`Rider::sent`]), or puts
/// them back ([`put_back`]).
pub(crate) fn take() -> Vec<Arc<Rider>> {
    std::mem::take(&mut *READY.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Lists taken and not sent after all: they wait again, ahead of the others.
pub(crate) fn put_back(riders: Vec<Arc<Rider>>) {
    READY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .splice(0..0, riders);
}

/// An open list for a pass: one that has run, reset; a new one while there
/// are fewer than [`LISTS`]; else the first to come back. `None` if the host
/// makes no list.
fn list(
    host: &crate::host::Host,
    idle: &mut Vec<Arc<Rider>>,
    flying: &mut Vec<Arc<Rider>>,
) -> Option<Arc<Rider>> {
    loop {
        let finished = crate::host::submissions().1;
        let (landed, still): (Vec<_>, Vec<_>) = std::mem::take(flying).into_iter().partition(|r| {
            let sent = r.sent.load(Relaxed);
            sent != 0 && sent <= finished
        });
        *flying = still;
        for rider in landed {
            rider.list.reset();
            rider.sent.store(0, Relaxed);
            idle.push(rider);
        }
        if let Some(rider) = idle.pop() {
            return Some(rider);
        }
        if flying.len() < LISTS {
            let list = host.new_list().ok()?;
            return Some(Arc::new(Rider {
                list,
                sent: AtomicU64::new(0),
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn run() {
    let (mut idle, mut flying) = (Vec::new(), Vec::new());
    loop {
        let wanted = {
            let mut wanted = WANTED.0.lock().unwrap_or_else(|e| e.into_inner());
            while wanted.is_empty() {
                wanted = WANTED.1.wait(wanted).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut *wanted)
        };
        let Some(host) = crate::host::host() else {
            continue;
        };
        // A title heap and the canon's may have one host heap: one pass.
        let mut passed: Vec<usize> = Vec::new();
        for heap in wanted {
            for _ in 0..AGAIN {
                let Some(rider) = list(host, &mut idle, &mut flying) else {
                    break;
                };
                let mut pass = |heap: &crate::descriptor::Heap,
                                of: &crate::descriptor::host::HostHeap| {
                    let at = std::ptr::from_ref(of) as usize;
                    if passed.contains(&at) {
                        return false;
                    }
                    let cut = crate::draw::State::heap_textures(&rider.list, heap, of);
                    if !cut {
                        passed.push(at);
                    }
                    cut
                };
                let cut = match heap {
                    None => {
                        let canon = crate::records::canon();
                        pass(canon.heap(), canon.host)
                    }
                    // The title's heap stays while its pass runs.
                    Some(at) => crate::descriptor::with_heap(at, |heap| {
                        heap.host().is_some_and(|of| pass(heap, of))
                    })
                    .unwrap_or(false),
                };
                rider.list.close();
                if rider.list.has_steps() {
                    // The textures it uploads, read and detiled here and not by
                    // the submission it goes in front of
                    // (`VICTORY_PASS_REFRESH`; nothing with the switch off,
                    // `crate::texture::early`).
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::texture::early::read(&rider.list)
                    }))
                    .is_err()
                    {
                        crate::host::fail(format_args!(
                            "the texture-slot pass's reading of its uploads panicked"
                        ));
                    }
                    READY
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(rider.clone());
                    flying.push(rider);
                } else {
                    rider.list.reset();
                    idle.push(rider);
                }
                if !cut {
                    break;
                }
            }
        }
    }
}
