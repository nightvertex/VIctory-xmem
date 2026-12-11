//! `VICTORY_PASS_REFRESH=<threads>` (1 to 4; 3 by default; 0: off, and the
//! pass's uploads are read when their list is submitted): the texture-slot
//! pass thread (`texture/pass.rs`) reads and detiles the textures its list
//! uploads itself, before it puts the list in `READY` for the next
//! submission to take ([`super::pass::take`]), instead of leaving that to the
//! submission the list goes in front of.
//!
//! Before this, the pass thread read them always
//! (`HostList::pre_refresh_textures`, 0627ba69): every texture step of the
//! list whose memory no flight in the air writes, the staging buffers draws
//! read through a table and the card's memory among them. This takes its
//! place, so with the switch off nothing is read before the submission.
//!
//! Why: the pass asks for the uploads of the slots that are due, hundreds in
//! a pass while the title streams (measured where a pass ran up to 250 ms a
//! list: passes that made 400 to 830 staging buffers, 66 to 150 MB, several
//! a second in a cutscene; the pass here closes its list after 4 ms, 8 with
//! a backlog).
//! Each is a staging buffer made for that one upload
//! ([`super::Staging::once`]), read whole, hashed and detiled at its first
//! refresh, and that was the refresh of the submission the pass's list went
//! with: `Batch::refresh_front` on the submitting thread and the threads
//! beside it, with every later submission of the frame behind it. In that
//! run's timeline such a batch is 300 to 750 refreshes, 75 to 450 ms of the
//! seven threads together and 12 to 65 ms of the submitting thread's time,
//! on the chain of the frames it falls in (65 of the 105 ms of the worst).
//!
//! Why it changes nothing the card shows but when:
//! - Only staging buffers made for one upload and never read are read here
//!   ([`super::Staging::unread`]), and not those whose memory touches the
//!   card's or may be written by a flight in the air (left to the
//!   submission, which waits for the flights that write what it reads).
//!   Such a one is the pass's alone: it is
//!   taken out of the table when the pass has asked for its upload
//!   (`unstage`), and the list, which nothing else has until the pass puts
//!   it in `READY`, holds it. (But for one a bake's pass on a translator
//!   took from the table in the moment before that, `State::early_textures`
//!   or `State::bring_bake_sources`: then that list holds it too. Both
//!   refresh it under its lock, whichever comes second finds it filled, and
//!   one of them claims the upload, `claim_upload`: as when both read it at
//!   their submissions.) A staging buffer draws read through a table
//!   (not made for one upload) is left to the submissions, as before: lists
//!   in the air may copy from it.
//! - Reading is [`super::Staging::refresh`], the very call the submission
//!   makes, under the staging buffer's own lock; the submission's call then
//!   finds it filled and returns ("made for one upload and filled before"),
//!   and `PreludeUpload::finish_refresh` records the copy as it would have:
//!   the staging buffer is marked detiled, and what it holds and the hash
//!   and fingerprint told to the host copy (`note_held`) are of one read.
//! - The bytes are those of title memory a little earlier than before:
//!   after the pass asked for the upload, where before it was when the list
//!   was submitted. A texture picked by index never had more than that: the
//!   uploads ahead (`super::ahead`) read at a moment of their own too. What
//!   the title, the card or a mapping changes under a slot's view after the
//!   pass has looked makes the slot due again (`crate::descriptor::host`,
//!   told by the guards, the landings and the runtime), and the next pass
//!   compares the memory with what the host copy was filled from
//!   (`compare_source` against `note_held`), which is what was read here.
//!   The cases in which the card shows other bytes than before, until the
//!   slot's next upload (a frame or two; more while the passes are long):
//!   a submission sent after the reading here and before the pass's list,
//!   whose shaders write the texture's memory in place (or a texture of
//!   theirs is copied back into it when it lands, `crate::texback`). The
//!   submission of the list read that write (it waited for the flight);
//!   now the upload has the bytes from before it, and the flight's landing
//!   makes the slot due (`placed_landed`; `copy_mapped` for a texture copied
//!   back), so the next pass uploads again.
//!   (One sent while a round is under way: part of each. What is in the air
//!   is asked once, before the round, which lasted up to a quarter of a
//!   second in a burst where it was measured; nothing here holds the
//!   submissions off meanwhile.) And what
//!   such a submission does to the memory on the processor before the
//!   pass's list is submitted: a copy of the title's into it (`Step::Copy`),
//!   or pages the line maps there (the title's page mappings are the line's
//!   jobs, done in the queue's order). The list's submission came after
//!   those, the reading here need not; they tell the write watch, the
//!   content written under views and the mappings
//!   (`crate::watch::wrote`, `crate::inplace::texture_write`,
//!   `crate::descriptor::host::remapped`), which make the slot due (the
//!   write watch: which the slot's next look asks). A
//!   texture object picked by index (not a placed view) is in none of the
//!   tables the landings and the mappings ask: its later looks find the
//!   difference by its fingerprint (`RECHECK_FRAMES`), as they find what the
//!   title writes late, or not at all where the fingerprint's three windows
//!   miss it, as before.
//! - The slots that wait for these uploads flip when the list has run
//!   (`texture_slot_show_after`, `texture_slot_flip`), wherever in time that
//!   is; the lists of the pass still reach the submissions one after
//!   another, in the order the passes ran.
//!
//! What it costs: the pass's list is ready later by the time the reading
//! takes on these threads, so the textures of a burst show some frames
//! later, and the next pass begins that much later. With more threads than
//! the pass's own (2 to 4) the others are threads of this file's, which do
//! nothing else: the threads beside the submitting thread (`shadow::wide`)
//! are not used, so no submission waits behind a pass's reading.
//!
//! The reading's time is counted apart from the submissions' preparing
//! ([`super::Staging::refresh_aside`], [`read_so_far`]), and the pass's
//! thread does not wait for a thread that never took its place in a round
//! ([`take_back`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use super::Staging;

/// The threads that read a pass's uploads, the pass's own among them; 0:
/// the switch is off.
pub(crate) fn threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let threads = std::env::var_os("VICTORY_PASS_REFRESH")
            .map_or(Some(3), |v| v.to_str()?.trim().parse::<usize>().ok())
            .unwrap_or(0)
            .min(4);
        if threads > 0 {
            tracing::info!(
                threads,
                "the texture-slot pass reads the textures its list uploads before the list goes to a submission (VICTORY_PASS_REFRESH)"
            );
        }
        threads
    })
}

/// The staging buffers of one list, read by whoever takes the next.
struct Round {
    due: Vec<Arc<Staging>>,
    next: AtomicUsize,
    /// The places given to the other threads that are not counted off yet:
    /// by the thread that took one, when it is done with it ([`Done`]), or
    /// by the thread that asked, for those nobody took ([`take_back`]).
    left: Mutex<usize>,
    done: Condvar,
}

impl Round {
    /// Reads until none is left to take.
    fn work(&self) {
        loop {
            let i = self.next.fetch_add(1, Relaxed);
            let Some(staging) = self.due.get(i) else {
                return;
            };
            // (Not `refresh`: this is no submission's preparing, and its
            // time is not counted as such, `Staging::refresh_aside`.)
            let (read, us) = staging.refresh_aside();
            READ[0].fetch_add(us, Relaxed);
            READ[1].fetch_add(read as u64, Relaxed);
        }
    }
}

/// Since the start, of the reading here: the microseconds of all its threads
/// together, and the bytes of title memory read.
static READ: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`READ`] as it stands, for the long frame line (`crate::host`): the time
/// a frame's `texture_ms` no longer holds (`Staging::refresh_aside`), and
/// the part of its `texture_mb` that was read here. Zeros with the switch
/// off.
pub(crate) fn read_so_far() -> [u64; 2] {
    [0, 1].map(|i| READ[i].load(Relaxed))
}

/// One of the other threads is done with a round, however it ends.
struct Done<'a>(&'a Round);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        let mut left = self.0.left.lock().unwrap_or_else(|e| e.into_inner());
        *left -= 1;
        if *left == 0 {
            self.0.done.notify_all();
        }
    }
}

/// The rounds the other threads are asked to help with, a place for each.
static ROUNDS: (Mutex<VecDeque<Arc<Round>>>, Condvar) =
    (Mutex::new(VecDeque::new()), Condvar::new());

/// The other threads, made once: how many there are.
fn helpers(wanted: usize) -> usize {
    static MADE: OnceLock<usize> = OnceLock::new();
    *MADE.get_or_init(|| {
        (0..wanted)
            .filter(|n| {
                std::thread::Builder::new()
                    .name(format!("victory-pass-read-{n}"))
                    .spawn(|| {
                        // Below the threads a frame waits for (the `texture pass`
                        // thread itself keeps the normal priority): no
                        // submission waits for a pass's reading.
                        // SAFETY: adjusts only this thread's Windows scheduling priority.
                        unsafe {
                            windows_sys::Win32::System::Threading::SetThreadPriority(
                                windows_sys::Win32::System::Threading::GetCurrentThread(),
                                -1,
                            );
                        }
                        loop {
                            let round = {
                                let mut rounds = ROUNDS.0.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if let Some(round) = rounds.pop_front() {
                                        break round;
                                    }
                                    rounds =
                                        ROUNDS.1.wait(rounds).unwrap_or_else(|e| e.into_inner());
                                }
                            };
                            let _done = Done(&round);
                            let _reading =
                                crate::timeline::span("the texture-slot pass: its uploads read");
                            // (As a panic of the pass itself: the run ends,
                            // and no round waits for a thread that is gone.)
                            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                round.work()
                            }))
                            .is_err()
                            {
                                crate::host::fail(format_args!(
                                    "a thread reading the texture-slot pass's uploads panicked"
                                ));
                            }
                        }
                    })
                    .is_ok()
            })
            .count()
    })
}

/// Takes back the places of `round` that no other thread has taken yet:
/// how many, for the thread that asked to count off `left` itself.
///
/// A place is in `ROUNDS` until a thread takes it, under that lock, and
/// counts itself off `left` when it is done with it (`Done`); one removed
/// here, under the same lock, is counted off by the caller. So each of the
/// round's places is counted off once, by the thread that took it or by the
/// one that asked, and `left` is zero when the threads that did take one
/// have left the round: those removed here are places nobody counted off, so
/// `left` holds at least that many.
fn take_back(round: &Arc<Round>) -> usize {
    let mut rounds = ROUNDS.0.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = rounds.len();
    rounds.retain(|other| !Arc::ptr_eq(other, round));
    waiting - rounds.len()
}

/// Fewer staging buffers than this are read by the pass's thread alone.
const FEW: usize = 8;

/// The texture-slot pass (`super::pass`) has closed `list`: the textures it
/// uploads from staging buffers made for one upload are read and detiled
/// now, by this thread and those beside it, before the list is put in
/// `READY`. Nothing happens with the switch off.
pub(crate) fn read(list: &crate::host::HostList) {
    let threads = threads();
    if threads == 0 {
        return;
    }
    let mut due: Vec<Arc<Staging>> = list.deferred_textures();
    due.retain(|staging| staging.unread());
    if due.is_empty() {
        return;
    }
    // Not memory that touches the card's, nor memory a flight in the air
    // may write: what the card writes is in it when the flights that write
    // it have landed, which the submission waits for before it reads
    // (`late_blocked`) and nothing here does. Those are left to the
    // submission, as before. (The uploads ahead, `super::ahead`, read the
    // card's memory.)
    let in_the_air = crate::host::written_in_the_air();
    due.retain(|staging| {
        let (at, bytes) = staging.memory();
        !crate::um::touches_card(at, bytes) && !in_the_air(at, bytes)
    });
    if due.is_empty() {
        return;
    }
    // Each once, the largest first: the long ones begin while the others
    // are shared out.
    due.sort_unstable_by_key(|staging| {
        (
            std::cmp::Reverse(staging.memory().1),
            Arc::as_ptr(staging) as usize,
        )
    });
    due.dedup_by(|a, b| Arc::ptr_eq(a, b));
    let _reading = crate::timeline::span("the texture-slot pass: its uploads read");
    let began = crate::clock::Instant::now();
    let (buffers, bytes) = (
        due.len() as u64,
        due.iter()
            .map(|staging| staging.memory().1 as u64)
            .sum::<u64>(),
    );
    let others = if due.len() < FEW {
        0
    } else {
        helpers(threads - 1).min(due.len() - 1)
    };
    let round = Arc::new(Round {
        due,
        next: AtomicUsize::new(0),
        left: Mutex::new(others),
        done: Condvar::new(),
    });
    if others > 0 {
        let mut rounds = ROUNDS.0.lock().unwrap_or_else(|e| e.into_inner());
        rounds.extend((0..others).map(|_| round.clone()));
        drop(rounds);
        ROUNDS.1.notify_all();
    }
    round.work();
    // Nothing is left to take now (`Round::work` returns when every staging
    // buffer has been taken), so the places no other thread has taken yet
    // are taken back and not waited for: the list waited here until each of
    // those threads had woken, found nothing and said so.
    let untaken = if others > 0 { take_back(&round) } else { 0 };
    let mut left = round.left.lock().unwrap_or_else(|e| e.into_inner());
    *left -= untaken;
    while *left > 0 {
        left = round.done.wait(left).unwrap_or_else(|e| e.into_inner());
    }
    drop(left);
    told(buffers, bytes, began.elapsed().as_micros() as u64);
}

/// A line for what was read since the last one, at most one a second: the
/// lists, their staging buffers, the megabytes of title memory, and the
/// time the pass's thread was at it (which is how much later its lists
/// reach a submission).
fn told(buffers: u64, bytes: u64, us: u64) {
    static SUMS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static LONGEST: AtomicU64 = AtomicU64::new(0);
    static SAID: AtomicU64 = AtomicU64::new(0);
    for (sum, n) in SUMS.iter().zip([1, buffers, bytes, us]) {
        sum.fetch_add(n, Relaxed);
    }
    LONGEST.fetch_max(us, Relaxed);
    let now = crate::host::now_ms();
    let said = SAID.load(Relaxed);
    if now < said + 1000 || SAID.compare_exchange(said, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let [lists, buffers, bytes, us] = [0, 1, 2, 3].map(|i| SUMS[i].swap(0, Relaxed));
    tracing::info!(
        lists,
        buffers,
        mb = bytes >> 20,
        ms = us / 1000,
        longest_ms = LONGEST.swap(0, Relaxed) / 1000,
        "the texture-slot pass read its lists' uploads before they went to a submission (VICTORY_PASS_REFRESH; since the last such line, at most one a second)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every place of a round is taken once, by whichever thread, and the
    /// thread that asked goes on only when the others have left it, also
    /// when one of them ends badly.
    #[test]
    fn a_round_is_left_by_every_thread_that_took_a_place() {
        let round = Arc::new(Round {
            due: Vec::new(),
            next: AtomicUsize::new(0),
            left: Mutex::new(3),
            done: Condvar::new(),
        });
        let others: Vec<_> = (0..3)
            .map(|n| {
                let round = round.clone();
                std::thread::spawn(move || {
                    let _done = Done(&round);
                    round.work();
                    assert!(n != 1, "one of them ends badly");
                })
            })
            .collect();
        round.work();
        {
            let mut left = round.left.lock().unwrap_or_else(|e| e.into_inner());
            while *left > 0 {
                left = round.done.wait(left).unwrap_or_else(|e| e.into_inner());
            }
        }
        let ended: Vec<bool> = others.into_iter().map(|t| t.join().is_ok()).collect();
        assert_eq!(ended, [true, false, true]);
        assert_eq!(*round.left.lock().unwrap_or_else(|e| e.into_inner()), 0);
        assert!(round.next.load(Relaxed) >= 4);
    }

    /// The thread that asked does not wait for a place no other thread
    /// took: it takes those back and counts them off itself, and what is
    /// left to wait for are the threads that did take one.
    #[test]
    fn places_nobody_took_are_taken_back_and_counted_off() {
        let round = Arc::new(Round {
            due: Vec::new(),
            next: AtomicUsize::new(0),
            left: Mutex::new(3),
            done: Condvar::new(),
        });
        let held = |round: &Round| *round.left.lock().unwrap_or_else(|e| e.into_inner());
        ROUNDS
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend((0..3).map(|_| round.clone()));
        // One of the other threads takes its place and has not left yet.
        let taken = ROUNDS
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .expect("three places");
        let untaken = take_back(&round);
        assert_eq!(untaken, 2);
        *round.left.lock().unwrap_or_else(|e| e.into_inner()) -= untaken;
        // The one that took a place is still waited for, and only that one.
        assert_eq!(held(&round), 1);
        drop(Done(&taken));
        assert_eq!(held(&round), 0);
        // Nothing of the round is left for a thread to take, and taking
        // back again finds nothing.
        assert_eq!(take_back(&round), 0);
        assert!(
            !ROUNDS
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|other| Arc::ptr_eq(other, &round))
        );
    }
}
