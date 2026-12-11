//! Submissions prepared and sent by a thread of ours, in order, instead of by
//! the thread of the title that submits them.
//!
//! The idea and the argument are fxceless/victory-fork's, commit f85101b6
//! (GPL-3.0-or-later, as this): a profile had the title's render thread inside
//! `queue::execute` for 202 of 292 ms of a frame while its recording threads
//! and the card stood idle, and the title does nothing with the result of that
//! work: it only has to be done before the lists run, in order. (Here, at
//! 77-79 ms a frame: 58 ms of it in the submit calls, the card idle for 37 ms
//! behind them.) What differs from that commit: one line for all queues, kept
//! in the order of the title's calls; the present stands in it too; nobody but
//! our thread runs what is in it.
//!
//! With the switch a submission's lists are taken from the title's lists (as
//! they are for every flight, `crate::list::detach`) and put in the [`Lane`],
//! with what they wait for, the queues' fence waits and signals, and the
//! presents. [`Lane::serve`], on a thread of ours, takes from it whatever is
//! free to run, the oldest first; within a queue the order is the title's,
//! always. What tells the title that work is done (fence values,
//! bottom-of-pipe writes) is told by the flights as before, when the card has
//! run them: later than the title's call by more than before, never earlier.
//!
//! What the title may do between its submit call and the moment our thread
//! prepares the lists, and why that is all right:
//!
//! - Reset or release the lists and allocators: their host sides, upload
//!   memory and draw state were taken out of them.
//! - Write upload memory, descriptors, constants for later lists: those of
//!   lists submitted are the card's to read until a fence behind them is
//!   reached, on the console as here; no fence behind them is reached before
//!   the lists have run ([`signal`] goes into the line behind them).
//! - Signal, wait, present on the queue: in the line behind them.
//! - Write a fence or a value in memory by the CPU: at once; our thread looks
//!   at what it stands at again ([`wake`], and every millisecond).
//! - Map pages (`CopyPageMappingsBatchX`): at once, as before, where the lists
//!   on the card may be reading them too; the bytes of uploads were read when
//!   the lists were recorded.
//! - Ask for something that has to see earlier submissions done (a read-back,
//!   a fence waited for without an event): [`drain`] first.
//! - Release a texture or a view's memory: what is retired waits for what is
//!   in the line too ([`queued`]).
//!
//! The line is bounded: a present returns when the one before it was shown
//! ([`FRAMES_MOST`]), and a submission when at most [`RUNS_MOST`] are in the
//! line.

use crate::clock::Instant;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::This;

/// One thing in the line: what it stands at, if it does, and what it does.
pub(super) trait Work: Send {
    /// What has to be met before it goes.
    type Ask;
    fn ask(&self) -> Option<Self::Ask>;
    fn met(ask: &Self::Ask) -> bool;
    fn has_ask(&self)->bool {self.ask().is_some()}
    /// Whether it is a present: everything before it goes first, met or not.
    fn shows(&self) -> bool;
    /// Whether it is a submission.
    fn runs(&self) -> bool;
    /// Whether it stands for other work, which takes its place in the line
    /// once it is free to go ([`Work::unfold`]).
    fn folded(&self) -> bool {
        false
    }
    fn unfold(self) -> Vec<Self>
    where
        Self: Sized,
    {
        vec![self]
    }
    /// Waits until a folded one is free to go.
    fn settle(_: &Self::Ask) {}
    /// Called when a head's wait is unmet and the lane is about to sleep.
    fn boost_wait(_: &Self::Ask) {}
    /// Takes `next`, what its queue was given behind it, along to be done with
    /// it; or gives it back. Whether it is a submission that was taken.
    fn take_along(&mut self, next: Self) -> Result<bool, Self>
    where
        Self: Sized,
    {
        Err(next)
    }
    /// Does it. `forced`: its wait was not met.
    fn go(self, forced: bool);
    /// Renderer port #7 (`crate::port_journal`, from renderer patch #4): a mark taken when an entry is
    /// put in the line (by the thread that puts it, before the line's lock):
    /// the round of the heaps' records begun after that. 0: none.
    fn mark_now() -> u64 {
        0
    }
    /// A mark taken when a wait goes or is taken along (on our thread): a
    /// round that begins after.
    fn mark_later() -> u64 {
        0
    }
    /// Whether what its queue has behind this wait may have been written
    /// only just before the wait was met (by the CPU, which writes, then
    /// meets the wait): it was met in memory. A wait met by a bottom-of-pipe
    /// write of a flight or of the submission it is taken along with is the
    /// card's order, not the CPU's.
    fn raises(&self) -> bool {
        true
    }
    /// Told just before [`Work::go`] of a submission: the highest mark of
    /// what it is made of and of the waits its queue went past.
    fn marked(&mut self, _mark: u64) {}
    fn units(&self) -> usize {
        0
    }
    /// Right after a submission, before anything else in the line goes.
    fn submitted(_units: usize) {}
    /// After each look at the line; true asks for another call before sleeping indefinitely.
    fn idle() -> bool {
        false
    }
    /// How long `Lane::serve` may sleep before re-checking [`Work::idle`] when
    /// the queue is empty and `idle()` returned true. Defaults to 1 ms.
    fn idle_wait() -> Option<Duration> {
        Some(Duration::from_millis(1))
    }
}

/// Whether the submitting thread may join ready submissions across queues
/// (e.g. Direct and Compute alternating on memory-value waits) into one
/// `ExecuteCommandLists` batch, preserving per-queue FIFO order and present
/// boundaries. On by default; set `VICTORY_CROSS_QUEUE_JOIN=0` to restrict
/// joining to one queue at a time.
fn cross_queue_join() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CROSS_QUEUE_JOIN").is_none_or(|v| v != "0"))
}

/// `VICTORY_SAME_QUEUE_JOIN=1` (unset or `0`: off): a submission taken along
/// behind another of the same title queue, with no wait or value folded in
/// between, goes in the same part, with no joint in front of it (upstream's
/// rule since 0627ba69, which had no switch). Off, every submission taken
/// along is a part of its own behind a joint, as before that commit.
///
/// Why it is off: a joint is what makes the earlier submission's writes seen
/// by the later one (`crate::host::joint`). The title made two calls of
/// `ExecuteCommandLists`, and the host's queue put an implicit full wait
/// between them; joined into one call with no joint that wait is gone, and
/// what stands for it is each list's own bookkeeping of what ran before its
/// barriers, which begins anew with every list.
fn same_queue_join() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_SAME_QUEUE_JOIN");
        if on {
            tracing::info!(
                "submissions joined on one queue with nothing folded between them go without a joint (VICTORY_SAME_QUEUE_JOIN=1)"
            );
        }
        on
    })
}

struct Entry<W> {
    number: u64,
    queue: usize,
    what: W,
    /// [`Work::mark_now`] when it was put in the line.
    mark: u64,
}

struct State<W> {
    /// In the order of the title's calls, whatever queue they were made on.
    items: VecDeque<Entry<W>>,
    /// The number the next entry gets.
    next: u64,
    /// The queues whose entries are being done now (no longer in `items`;
    /// what any of those queues is given stays behind it all the same).
    running: Vec<usize>,
    /// Times a look at the line was asked for, and the last of them that a
    /// whole look has followed.
    asked: u64,
    served: u64,
    /// Presents and submissions in the line or being done.
    presents: usize,
    runs: usize,
    /// Per queue, the highest [`Work::mark_later`] of the waits it went past:
    /// what is behind a wait may have been written only before the wait was
    /// met, not before it was put in the line.
    floors: Vec<(usize, u64)>,
}

impl<W> State<W> {
    fn floor(&self, queue: usize) -> u64 {
        self.floors.iter().find(|f| f.0 == queue).map_or(0, |f| f.1)
    }

    fn raise(&mut self, queue: usize, mark: u64) {
        match self.floors.iter_mut().find(|f| f.0 == queue) {
            Some(f) => f.1 = f.1.max(mark),
            None => self.floors.push((queue, mark)),
        }
    }
}

/// See the module's text.
pub(super) struct Lane<W: Work> {
    state: Mutex<State<W>>,
    /// Something to look at.
    work: Condvar,
    /// Something was done, or a look at the line ended.
    moved: Condvar,
}

impl<W: Work> Lane<W> {
    pub(super) const fn new() -> Self {
        Lane {
            state: Mutex::new(State {
                items: VecDeque::new(),
                next: 0,
                running: Vec::new(),
                asked: 0,
                served: 0,
                presents: 0,
                runs: 0,
                floors: Vec::new(),
            }),
            work: Condvar::new(),
            moved: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<W>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(state: &mut State<W>, queue: usize, what: W, mark: u64) {
        state.presents += usize::from(what.shows());
        state.runs += usize::from(what.runs());
        let number = state.next;
        state.next += 1;
        state.items.push_back(Entry {
            number,
            queue,
            what,
            mark,
        });
    }

    /// Adds to the end of the line, and has it looked at.
    pub(super) fn push(&self, queue: usize, what: impl IntoIterator<Item = W>) {
        let what: Vec<W> = what.into_iter().collect();
        let mark = if what.iter().any(W::runs) {
            W::mark_now()
        } else {
            0
        };
        let mut state = self.lock();
        for what in what {
            Self::put(&mut state, queue, what, mark);
        }
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Adds `what` if `queue` has anything in the line or being done (or
    /// `always`); else does `now`, with nothing of the queue's able to come
    /// in between.
    #[cfg(test)]
    pub(super) fn push_behind(&self,queue:usize,always:bool,what:W,now:impl FnOnce()){
        self.push_behind_lazy(queue,always,||what,now);
    }

    fn push_behind_lazy(&self, queue: usize, always: bool, what: impl FnOnce()->W, now: impl FnOnce()) {
        let mut state = self.lock();
        if always || state.running.contains(&queue) || state.items.iter().any(|e| e.queue == queue) {
            Self::put(&mut state, queue, what(), 0);
        } else {
            now();
        }
        let wake=state.asked==state.served;
        state.asked += 1;
        drop(state);
        if wake {self.work.notify_one();}
    }

    /// Has the line looked at: something an entry stands at may have moved.
    pub(super) fn wake(&self) {
        let mut state = self.lock();
        if state.items.is_empty() {
            return;
        }
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Wakes `serve` even when `items` is empty (for `Work::idle` deadline changes).
    pub(super) fn wake_idle(&self) {
        let mut state = self.lock();
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Waits until everything in the line that is free to run has been done
    /// (what comes in after this call may not be).
    pub(super) fn drain(&self) {
        let folded: Vec<W::Ask> = self
            .lock()
            .items
            .iter()
            .filter(|e| e.what.folded())
            .filter_map(|e| e.what.ask())
            .collect();
        folded.iter().for_each(W::settle);
        let mut state = self.lock();
        if state.items.is_empty() && state.running.is_empty() {
            return;
        }
        state.asked += 1;
        let ticket = state.asked;
        self.work.notify_one();
        while state.served < ticket {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until at most `most` presents are in the line.
    pub(super) fn wait_presents(&self, most: usize) {
        let mut state = self.lock();
        while state.presents > most {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until at most `most` submissions are in the line, or what is
    /// left of it stands at something.
    pub(super) fn wait_runs(&self, most: usize) {
        let mut state = self.lock();
        while state.runs > most && state.served < state.asked {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Looks at the line for as long as the process runs.
    fn serve(&self) -> ! {
        let mut idling = false;
        let mut idle_wait: Option<Duration> = None;
        loop {
            let (asked, limit) = {
                let mut state = self.lock();
                while state.asked == state.served {
                    if state.items.is_empty() {
                        if !idling {
                            state = self.work.wait(state).unwrap_or_else(|e| e.into_inner());
                        } else if let Some(wait) = idle_wait {
                            if wait.is_zero() {
                                break;
                            }
                            let (back, out) = self
                                .work
                                .wait_timeout(state, wait)
                                .unwrap_or_else(|e| e.into_inner());
                            state = back;
                            if out.timed_out() {
                                break;
                            }
                        } else {
                            state = self.work.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                    } else {
                        // It stands at something the CPU may write without
                        // a call of ours.
                        let (back, out) = self
                            .work
                            .wait_timeout(state, Duration::from_millis(1))
                            .unwrap_or_else(|e| e.into_inner());
                        state = back;
                        if out.timed_out() {
                            break;
                        }
                    }
                }
                (state.asked, state.next)
            };
            self.look_any(limit);
            let mut state = self.lock();
            state.served = state.served.max(asked);
            drop(state);
            self.moved.notify_all();
            idling = W::idle();
            idle_wait = if idling { W::idle_wait() } else { None };
        }
    }

    /// Does what is free to run of the entries before number `limit`.
    #[cfg(test)]
    pub(super) fn look(&self, limit: u64) {
        let _ = self.look_any(limit);
    }

    fn look_any(&self, limit: u64) -> bool {
        let mut did = false;
        while self.step(limit) {
            did = true;
        }
        did
    }

    /// The parts of `entry`, which stands for them, in place `at`.
    fn unfold(state: &mut State<W>, at: usize, entry: Entry<W>) {
        let (number, queue, runs, mark) = (
            entry.number,
            entry.queue,
            usize::from(entry.what.runs()),
            entry.mark,
        );
        let parts = entry.what.unfold();
        state.runs -= runs;
        state.runs += parts.iter().filter(|p| p.runs()).count();
        for (i, what) in parts.into_iter().enumerate() {
            state.items.insert(
                at + i,
                Entry {
                    number,
                    queue,
                    what,
                    mark,
                },
            );
        }
    }

    /// Does one entry: the oldest that is the first of its queue and free to
    /// run. Whether there was one. Only one thread calls this.
    fn step(&self, limit: u64) -> bool {
        // Each queue's first entry, oldest first.
        let mut heads: Vec<(u64, usize, Option<W::Ask>, bool)> = Vec::new();
        // Whether one of them stands for others not known yet.
        let mut folded = false;
        {
            let state = self.lock();
            for e in state.items.iter().take_while(|e| e.number < limit) {
                if !heads.iter().any(|h| h.1 == e.queue) {
                    heads.push((e.number, e.queue, e.what.ask(), e.what.shows()));
                    folded |= e.what.folded();
                }
            }
        }
        let Some(&(first, ..)) = heads.first() else {
            return false;
        };
        let ready = heads.iter().find(|(number, _, ask, shows)| match ask {
            Some(ask) => W::met(ask),
            // A present comes behind everything given before it.
            None => !shows || *number == first,
        });
        let (number, forced) = match ready {
            Some(head) => (head.0, false),
            None => {
                // Nothing is free to run. With a present in the line the
                // oldest goes on regardless: a wait is not kept across
                // frames (`super::present`). (Not while there is work whose
                // parts are not known: it may be what is waited for.)
                if folded {
                    for (_, _, ask, _) in &heads {
                        if let Some(ask) = ask {
                            W::boost_wait(ask);
                        }
                    }
                    return false;
                }
                let state = self.lock();
                if !state
                    .items
                    .iter()
                    .any(|e| e.number < limit && e.what.shows())
                {
                    return false;
                }
                (first, true)
            }
        };
        let mut entry = {
            let mut state = self.lock();
            let Some(at) = state.items.iter().position(|e| e.number == number) else {
                return false;
            };
            let Some(entry) = state.items.remove(at) else {
                return false;
            };
            state.running.push(entry.queue);
            entry
        };
        let (shows, mut runs) = (entry.what.shows(), usize::from(entry.what.runs()));
        let mut units = 0;
        // The highest mark of what it is made of (renderer port #7).
        let mut mark = entry.mark;
        if entry.what.has_ask() && !entry.what.folded() && entry.what.raises() {
            // A wait that goes: what its queue has behind it was written
            // before it was met, which is now at the latest.
            let later = W::mark_later();
            self.lock().raise(entry.queue, later);
        }
        if entry.what.folded() {
            // Its parts take its place: behind everything before it, before
            // everything after it (they share its number; the first of them
            // is found first).
            let mut state = self.lock();
            state.running.clear();
            let at = state
                .items
                .iter()
                .position(|e| e.number > entry.number)
                .unwrap_or(state.items.len());
            Self::unfold(&mut state, at, entry);
            drop(state);
            self.moved.notify_all();
            return true;
        }
        // What follows it in its queue — and, with cross-queue joining, the
        // head of any other queue before the next present boundary — if that
        // can go with it. (Nobody else takes anything out, and what comes in
        // goes to the end.)
        let cross_queue = cross_queue_join();
        let mut queues: Vec<usize> = vec![entry.queue];
        let mut cur_queue = entry.queue;
        let mut blocked: Vec<usize> = Vec::new();
        while runs > 0 && !forced {
            let next = {
                let mut state = self.lock();
                let join_limit = state
                    .items
                    .iter()
                    .find(|e| e.number < limit && e.what.shows())
                    .map_or(limit, |e| e.number);
                let at = if !blocked.contains(&cur_queue) {
                    state
                        .items
                        .iter()
                        .position(|e| e.queue == cur_queue && e.number < join_limit)
                } else {
                    None
                }
                .or_else(|| {
                    if !cross_queue {
                        return None;
                    }
                    let mut seen: Vec<usize> = Vec::new();
                    state.items.iter().position(|e| {
                        if e.number >= join_limit || seen.contains(&e.queue) {
                            return false;
                        }
                        seen.push(e.queue);
                        !blocked.contains(&e.queue)
                    })
                });
                at.and_then(|at| {
                    let next = state.items.remove(at)?;
                    if !state.running.contains(&next.queue) {
                        state.running.push(next.queue);
                    }
                    Some((at, next))
                })
            };
            let Some((at, next)) = next else {
                break;
            };
            // (Back where it was: parts of one submission share a number.)
            if next.what.folded() {
                let free = next.what.ask().is_none_or(|ask| W::met(&ask));
                let q = next.queue;
                let mut state = self.lock();
                if free {
                    if !queues.contains(&q) {
                        state.running.retain(|&rq| rq != q);
                    }
                    Self::unfold(&mut state, at, next);
                    continue;
                }
                state.items.insert(at, next);
                if !queues.contains(&q) {
                    state.running.retain(|&rq| rq != q);
                }
                drop(state);
                if !cross_queue {
                    break;
                }
                blocked.push(q);
                continue;
            }
            let Entry {
                number,
                queue,
                what,
                mark: theirs,
            } = next;
            let waits = what.has_ask() && what.raises();
            match entry.what.take_along(what) {
                Ok(run) => {
                    runs += usize::from(run);
                    mark = mark.max(theirs);
                    if !queues.contains(&queue) {
                        queues.push(queue);
                    }
                    cur_queue = queue;
                    blocked.clear();
                    if waits {
                        let later = W::mark_later();
                        self.lock().raise(queue, later);
                    }
                }
                Err(what) => {
                    let mut state = self.lock();
                    state.items.insert(
                        at,
                        Entry {
                            number,
                            queue,
                            what,
                            mark: theirs,
                        },
                    );
                    if !queues.contains(&queue) {
                        state.running.retain(|&rq| rq != queue);
                    }
                    drop(state);
                    if !cross_queue {
                        break;
                    }
                    blocked.push(queue);
                }
            }
        }
        if runs > 0 {
            let floor = {
                let state = self.lock();
                queues.iter().map(|&q| state.floor(q)).max().unwrap_or(0)
            };
            entry.what.marked(mark.max(floor));
            units = entry.what.units();
        }
        entry.what.go(forced);
        {
            let mut state = self.lock();
            state.running.clear();
            state.presents -= usize::from(shows);
            state.runs -= runs;
        }
        self.moved.notify_all();
        if runs > 0 {
            W::submitted(units);
        }
        true
    }
}

type Recordings = std::sync::Arc<[std::sync::Arc<crate::list::thin::Recording>]>;

/// What the title's queues put in the line.
enum Job {
    /// The queue waits for the fence (its address) to reach the value.
    Wait(crate::fence::FenceRef, u64),
    /// A part of a submission waits for a memory value.
    Value(crate::list::ValueWait),
    /// A submission, or a part of one: the lists' host sides and the order
    /// they run in.
    Run(usize, Vec<crate::list::Detached>, Vec<usize>),
    /// A submission whose lists are being translated ([`crate::list::thin`]):
    /// the parts of it are known when they are.
    Lists(usize, Recordings),
    /// Parts taken along with a submission ([`crate::host::JOINS`]): the queue
    /// of the latest merged run, the lists and order, `parts` where a GPU
    /// `joint()` barrier is needed (after a folded Wait/Value or queue switch),
    /// deferred fence signals, whether a Wait/Value was folded since the last
    /// run, and how many additional `Job::Run` items were merged.
    Joined(
        usize,
        Vec<crate::list::Detached>,
        Vec<usize>,
        Vec<usize>,
        Vec<(crate::fence::FenceRef, u64)>,
        bool,
        usize,
    ),
    /// A signal of the queue's.
    Signal(crate::fence::FenceRef, u64),
    Map(Box<dyn FnOnce() + Send>),
    /// A frame is shown: the base texture (and optional overlay plane), the states their lists leave them in, and their PresentX color spaces.
    Present(
        Option<(std::sync::Arc<crate::resource::HostTexture>, u32, u32)>,
        Option<(std::sync::Arc<crate::resource::HostTexture>, u32, u32)>,
        super::Shown,
    ),
}

// SAFETY: D3D12 objects are free-threaded; a job is touched by whoever put it
// in the line and then, once it is taken out, by our thread alone (the flights
// it becomes are handed to other threads the same way).
unsafe impl Send for Job {}

enum Ask {
    Wait(crate::fence::FenceRef, u64),
    Value(crate::list::ValueWait),
    Lists(Recordings),
}

impl Work for Job {
    type Ask = Ask;

    fn ask(&self) -> Option<Ask> {
        match self {
            Job::Wait(fence, value) => Some(Ask::Wait(fence.clone(), *value)),
            Job::Value(wait) => Some(Ask::Value(*wait)),
            Job::Lists(_, lists) => Some(Ask::Lists(lists.clone())),
            _ => None,
        }
    }

    fn has_ask(&self)->bool {matches!(self, Job::Wait(..)|Job::Value(..)|Job::Lists(..))}

    fn folded(&self) -> bool {
        matches!(self, Job::Lists(..))
    }

    fn unfold(self) -> Vec<Self> {
        let Job::Lists(queue, recordings) = self else {
            return vec![self];
        };
        let lists: Vec<This> = recordings.iter().map(|r| r.back()).collect();
        let jobs = jobs_of(queue as This, &lists);
        // It stood for one submission not begun.
        let runs = jobs.iter().filter(|j| j.runs()).count() as u64;
        QUEUED.fetch_add(runs, Relaxed);
        QUEUED.fetch_sub(1, Relaxed);
        STATS[RUNS].fetch_add(runs, Relaxed);
        jobs
    }

    fn settle(ask: &Ask) {
        if let Ask::Lists(recordings) = ask {
            recordings.iter().for_each(|r| r.wait());
        }
    }

    fn boost_wait(ask: &Ask) {
        if let Ask::Lists(recordings) = ask {
            crate::list::thin::urgent_front(recordings);
        }
    }

    fn mark_now() -> u64 {
        crate::descriptor::round_after_now()
    }

    fn mark_later() -> u64 {
        // (Asked for now: the round runs while the lane does what is before
        // the part behind the wait.)
        crate::descriptor::round_after_now()
    }

    fn raises(&self) -> bool {
        // (Without the switch no mark is taken: the memory is not read.)
        match self {
            Job::Value(wait) => wait.met(),
            _ => true,
        }
    }

    fn marked(&mut self, mark: u64) {
        crate::port_journal::set_mark(mark);
    }

    fn units(&self) -> usize {
        match self {
            Job::Run(_, _, order) | Job::Joined(_, _, order, ..) => order.len(),
            _ => 0,
        }
    }

    fn submitted(units: usize) {
        if crate::framegen::direct() {
            crate::framegen::after_submit(units);
        }
    }

    fn idle() -> bool {
        crate::framegen::direct() && crate::framegen::idle()
    }

    fn idle_wait() -> Option<Duration> {
        if crate::framegen::direct() {
            crate::framegen::idle_wait()
        } else {
            None
        }
    }

    fn met(ask: &Ask) -> bool {
        match ask {
            Ask::Wait(fence, value) => crate::fence::completed(fence.as_this()) >= *value,
            Ask::Value(wait) => super::value_met(wait),
            Ask::Lists(recordings) => recordings.iter().all(|r| r.done()),
        }
    }

    fn shows(&self) -> bool {
        matches!(self, Job::Present(..))
    }

    fn runs(&self) -> bool {
        matches!(self, Job::Run(..) | Job::Joined(..) | Job::Lists(..))
    }

    fn take_along(&mut self, next: Job) -> Result<bool, Job> {
        let (most, most_lists) = crate::host::JOINS;
        if most < 2 {
            return Err(next);
        }
        // A single ordered list on either side needs no general Job reconstruction.
        if let (Job::Run(queue, lists, order), Job::Run(next_queue, more, then)) = (&mut *self, &next)
            && order.len() == 1 && then.len() == 1
        {
            if 2 > most_lists || !crate::host::joinable(
                std::iter::once(lists[order[0]].host()), &[more[then[0]].host()]
            ) {
                return Err(next);
            }
            let split = *queue != *next_queue;
            let Job::Run(next_queue, mut more, mut then) = next else { unreachable!() };
            let mut joined_lists = std::mem::take(lists);
            let mut joined_order = std::mem::take(order);
            joined_order.push(then[0] + joined_lists.len());
            joined_lists.append(&mut more);
            let parts = if split {
                then[0] = 1;
                then
            } else {
                crate::host::note_same_queue_joint_skipped();
                Vec::new()
            };
            STATS[JOINED].fetch_add(1, Relaxed);
            *self = Job::Joined(next_queue, joined_lists, joined_order, parts, Vec::new(), false, 1);
            return Ok(true);
        }
        // Nothing but waits and signals that a submission may follow.
        let (count, lists, signals) = match self {
            Job::Run(_, lists, order) => (1, (&*lists, &*order), &[][..]),
            Job::Joined(_, lists, order, _, signals, _, merged) => {
                (1 + *merged, (&*lists, &*order), &signals[..])
            }
            _ => return Err(next),
        };
        let hosts = || lists.1.iter().map(|&i| lists.0[i].host());
        match &next {
            Job::Value(wait) => {
                let met = wait.met()
                    || crate::host::late_met_known(wait) == Some(true)
                    || hosts().any(|list| crate::host::will_meet(list, wait));
                if !met {
                    return Err(next);
                }
            }
            Job::Wait(fence, value) => {
                if crate::fence::completed(fence.as_this()) < *value
                    && !signals.iter().any(|(f, v)| f.as_this() == fence.as_this() && *v >= *value)
                {
                    return Err(next);
                }
            }
            Job::Signal(..) => {}
            Job::Run(_, more, order) => {
                let runs: Vec<&crate::host::HostList> =
                    order.iter().map(|&i| more[i].host()).collect();
                if count >= most
                    || lists.1.len() + runs.len() > most_lists
                    || !crate::host::joinable(hosts(), &runs)
                {
                    return Err(next);
                }
            }
            Job::Joined(..) | Job::Present(..) | Job::Lists(..) | Job::Map(..) => return Err(next),
        }
        let taken = std::mem::replace(self, Job::Run(0,Vec::new(),Vec::new()));
        let (
            mut last_queue,
            mut lists,
            mut order,
            mut parts,
            mut signals,
            mut sync_pending,
            mut merged_runs,
        ) = match taken {
            Job::Run(queue, lists, order) => {
                (queue, lists, order, Vec::new(), Vec::new(), false, 0usize)
            }
            Job::Joined(queue, lists, order, parts, signals, sync_pending, merged_runs) => {
                (queue, lists, order, parts, signals, sync_pending, merged_runs)
            }
            other => {
                *self = other;
                return Err(next);
            }
        };
        let run = matches!(next, Job::Run(..));
        match next {
            Job::Run(next_queue, more, then) => {
                // Consecutive `ExecuteCommandLists` on the same title queue
                // with no folded Wait/Value in between have no implicit GPU
                // barrier in D3D12 (and each `HostList` resets `ran`/`dirty`
                // to `ALL_WORK`, so title barriers in `more` still wait for
                // earlier lists); only insert a `joint()` across queue
                // switches or after a folded Wait/Value.
                // (That only with `VICTORY_SAME_QUEUE_JOIN=1`; without it
                // every submission taken along gets its joint.)
                if sync_pending || next_queue != last_queue || !same_queue_join() {
                    parts.push(order.len());
                } else {
                    crate::host::note_same_queue_joint_skipped();
                }
                last_queue = next_queue;
                sync_pending = false;
                merged_runs += 1;
                order.extend(then.into_iter().map(|i| i + lists.len()));
                lists.extend(more);
                STATS[JOINED].fetch_add(1, Relaxed);
            }
            Job::Signal(fence, value) => signals.push((fence, value)),
            Job::Wait(..) | Job::Value(..) => sync_pending = true,
            _ => {}
        }
        *self = Job::Joined(
            last_queue,
            lists,
            order,
            parts,
            signals,
            sync_pending,
            merged_runs,
        );
        Ok(run)
    }

    fn go(self, forced: bool) {
        let began = Instant::now();
        let _doing = crate::timeline::span(match self {
            Job::Run(..) => "the line: a submission",
            Job::Joined(..) => "the line: submissions joined",
            Job::Present(..) => "the line: a present",
            Job::Signal(..) => "the line: a signal",
            Job::Map(..) => "the line: page mappings",
            _ => "the line: a wait that is met",
        });
        if forced {
            STATS[FORCED].fetch_add(1, Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Forced, 1);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!("a queue still stood at a wait at a present: it was not met")
            });
        }
        match self {
            // (A folded one is unfolded, never done.)
            Job::Wait(..) | Job::Value(..) | Job::Lists(..) => {}
            Job::Run(queue, lists, order) => {
                let _ = queue;
                #[cfg(feature = "diagnostics")]
                crate::capture::op(queue, || {
                    format!("RUN submission of {} lists (its thread's)", order.len())
                });
                #[cfg(feature = "diagnostics")]
                crate::host::rtstamps::queued(queue, 1, lists.iter().map(|l| l.host().list.key()));
                match crate::host::host() {
                    Some(host) => host.execute_late(lists, order),
                    None => drop(lists),
                }
                QUEUED.fetch_sub(1, Relaxed);
            }
            Job::Joined(queue, lists, order, parts, signals, _, merged_runs) => {
                let _ = queue;
                #[cfg(feature = "diagnostics")]
                crate::capture::op(queue, || {
                    format!(
                        "RUN {} parts of submissions in one ({} joints), {} lists (its thread's)",
                        1 + merged_runs,
                        parts.len(),
                        order.len()
                    )
                });
                #[cfg(feature = "diagnostics")]
                crate::host::rtstamps::queued(
                    queue,
                    1 + merged_runs as u64,
                    lists.iter().map(|l| l.host().list.key()),
                );
                match crate::host::host() {
                    Some(host) => host.execute_parts(lists, order, &parts),
                    None => drop(lists),
                }
                // (A part that had no list is one all the same.)
                QUEUED.fetch_sub(1 + merged_runs as u64, Relaxed);
                for (fence, value) in signals {
                    late_or_now_owned(fence, value);
                }
            }
            Job::Map(apply) => apply(),
            Job::Signal(fence, value) => late_or_now_owned(fence, value),
            Job::Present(texture, overlay, shown) => {
                if let Some((texture, state, color_space)) = texture {
                    // (Where its lists were not translated when the title
                    // presented: the state they left it in.)
                    let state = if state == u32::MAX {
                        texture.state.load(Relaxed)
                    } else {
                        state
                    };
                    let over = overlay.as_ref().map(|(ov, ov_state, ov_cs)| {
                        let st = if *ov_state == u32::MAX {
                            ov.state.load(Relaxed)
                        } else {
                            *ov_state
                        };
                        (&ov.texture, st, *ov_cs)
                    });
                    super::show_planes(&texture.texture, state, color_space, over, shown);
                }
                QUEUED.fetch_sub(1, Relaxed);
            }
        }
        // (The mark was this submission's alone.)
        crate::port_journal::set_mark(0);
        STATS[BUSY].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    }
}

static LANE: Lane<Job> = Lane::new();

/// Submissions and presents in the line that have not been given to the host
/// yet.
static QUEUED: AtomicU64 = AtomicU64::new(0);

/// Since the last frame-rate line: submissions put in the line, presents, the
/// times they found things in it (the sum of their numbers) and the most; what
/// threads of the title waited, in microseconds, for room in the line, at a
/// present, and for a drain, and the drains; what our thread worked; waits
/// not met at a present.
static STATS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
const RUNS: usize = 0;
const PRESENTS: usize = 1;
const DEPTH: usize = 2;
const DEEPEST: usize = 3;
const ROOM: usize = 4;
const AT_PRESENT: usize = 5;
const DRAINING: usize = 6;
const DRAINS: usize = 7;
const BUSY: usize = 8;
const FORCED: usize = 9;
/// Parts prepared together with the one before them.
const JOINED: usize = 10;

/// The title's queue waits a frame, by who waits and whose signal the fence
/// had last: a direct queue for a compute queue's, a compute queue for a
/// direct queue's, a queue for one of its own kind, for a fence no queue
/// signalled; and those of the first two not met when asked. They say how
/// far the title lets its compute queues run beside its direct queue: what
/// a host compute queue for them could overlap
/// (`docs/RESEARCH-VICTORY-PERF.md`, 4.B).
static WAITS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// The kind of the queue that signalled each fence last (2: compute).
static SIGNALLED: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

const COMPUTE: u32 = 2;

/// Queue of `kind` signals `fence`.
pub(super) fn signalled(kind: u32, fence: usize) {
    let mut all = SIGNALLED.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(f, _)| *f == fence) {
        Some(known) => known.1 = kind,
        None => all.push((fence, kind)),
    }
}

/// Events the title asks of a fence a frame (`SetEventOnCompletion`), by
/// the queue that signalled the fence last: a compute queue, the value there
/// already or not; another queue or none, the same. The title orders its
/// queues with these on its own threads (run `play-20261202-211919`: no
/// queue wait at all in 122 lines of 5 s): an event not met is a thread
/// that may hold back what it sends next until the card has finished.
static EVENTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(super) fn event_asked(fence: usize, met: bool) {
    let compute = SIGNALLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(f, kind)| f == fence && kind == COMPUTE);
    EVENTS[usize::from(!compute) * 2 + usize::from(!met)].fetch_add(1, Relaxed);
}

/// Queue of `kind` waits for `value` of `fence`.
pub(super) fn waited(kind: u32, fence: usize, value: u64) {
    let by = SIGNALLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(f, _)| *f == fence)
        .map(|&(_, kind)| kind);
    let which = match (kind == COMPUTE, by.map(|by| by == COMPUTE)) {
        (_, None) => 3,
        (false, Some(true)) => 0,
        (true, Some(false)) => 1,
        _ => 2,
    };
    WAITS[which].fetch_add(1, Relaxed);
    if which < 2 && crate::fence::completed(fence as This) < value {
        WAITS[4 + which].fetch_add(1, Relaxed);
    }
}

/// How many submissions may be in the line when a submit call returns.
const RUNS_MOST: usize = 64;

/// How many presents may be in the line when a present call returns (1: the
/// frame before is sent, this one may not be).
const FRAMES_MOST: usize = 1;

thread_local! {
    /// This is the thread that does what is in the line.
    static OURS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The line, with the thread that serves it started (once, by whoever first
/// puts something in it).
fn lane() -> &'static Lane<Job> {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let worker = || {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
            };
            // SAFETY: this thread's own priority.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
            crate::cores::keep_on_fast_cores("victory-submit");
            OURS.set(true);
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| LANE.serve()));
            if ended.is_err() {
                // Nothing would ever be sent again, and the title's thread
                // would stand at its next present for good.
                crate::host::fail(format_args!(
                    "the thread that prepares and sends submissions panicked"
                ));
            }
        };
        // Without it nothing the title submits would ever be sent.
        if let Err(e) = std::thread::Builder::new()
            .name("victory-submit".into())
            .spawn(worker)
        {
            crate::host::fail(format_args!(
                "no thread to prepare and send submissions: {e}"
            ));
        }
        tracing::info!(
            frames = FRAMES_MOST,
            runs = RUNS_MOST,
            "submissions are prepared and sent by a thread of ours, not by the thread that submits"
        );
    });
    &LANE
}

/// Submissions in the line that the host has not begun
/// (`crate::host::retire` waits for them too).
pub(super) fn queued() -> u64 {
    QUEUED.load(Relaxed)
}

/// Something a queue may stand at moved.
pub(super) fn wake() {
    LANE.wake();
}

pub(super) fn wake_idle() {
    LANE.wake_idle();
}

/// This thread does work the line waits for.
pub(super) fn no_drain_here() {
    OURS.set(true);
}

/// Before something that has to see the submissions made so far sent: they
/// are, as far as they are free to run. Not on our own thread, which is
/// inside one of them.
pub(super) fn drain() {
    if OURS.get() {
        return;
    }
    let began = Instant::now();
    LANE.drain();
    STATS[DRAINING].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    STATS[DRAINS].fetch_add(1, Relaxed);
}

/// A submission of `lists` to queue `this`, by the names of their recordings
/// ([`crate::list::thin`]: with a host every list of the title's is one): its
/// parts are known when they are translated ([`Job::Lists`]).
pub(super) fn submit(this: This, lists: &[This]) {
    let queue = this as usize;
    #[cfg(feature = "diagnostics")]
    crate::host::rtstamps::submitted(queue, super::queue(this).kind);
    let recordings = crate::list::thin::submitted(lists);
    if recordings.is_empty() {
        return;
    }
    let before = QUEUED.fetch_add(1, Relaxed);
    STATS[DEPTH].fetch_add(before, Relaxed);
    STATS[DEEPEST].fetch_max(before + 1, Relaxed);
    lane().push(queue, [Job::Lists(queue, recordings)]);
    room(before + 1);
}

/// Waits for room in the line, with `queued` submissions in it.
fn room(queued: u64) {
    if queued > RUNS_MOST as u64 {
        let began = Instant::now();
        let _waiting = crate::timeline::span("a submission waits for room in the line");
        LANE.wait_runs(RUNS_MOST);
        STATS[ROOM].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    }
}

/// What a submission of `lists` is in the line.
fn jobs_of(this: This, lists: &[This]) -> Vec<Job> {
    let queue = this as usize;
    // In one piece up to the first list that waits for a memory value; the
    // rest part by part, each behind its waits.
    let first = lists
        .iter()
        .position(|&l| crate::list::cut_list(l))
        .unwrap_or(lists.len());
    #[cfg(feature = "diagnostics")]
    crate::capture::op(queue, || {
        let named: Vec<String> = lists
            .iter()
            .map(|&l| match crate::list::host_list(l) {
                Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                None => format!("title {l:?}"),
            })
            .collect();
        format!(
            "SUBMIT queue kind {} lists {named:?} to the line (the first {first} in one piece)",
            super::queue(this).kind
        )
    });
    let mut jobs: Vec<Job> = Vec::new();
    if first > 0 {
        let (taken, order) = crate::list::detach(&lists[..first]);
        jobs.push(Job::Run(queue, taken, order));
    }
    if first < lists.len() {
        for (waits, taken, order) in crate::list::detach_parts(&lists[first..]) {
            jobs.extend(waits.into_iter().map(Job::Value));
            jobs.push(Job::Run(queue, taken, order));
        }
    }
    jobs
}

pub(super) fn map(
    this: This,
    apply: Box<dyn FnOnce() + Send>,
) -> Result<(), Box<dyn FnOnce() + Send>> {
    if OURS.get() {
        return Err(apply);
    }
    lane().push(this as usize, [Job::Map(apply)]);
    Ok(())
}

/// A signal of queue `this`: behind what it has in the line; if that is
/// nothing, behind the flights in the air, or now.
pub(super) fn signal(this: This, fence: This, value: u64) {
    lane().push_behind_lazy(this as usize,false,
        ||Job::Signal(crate::fence::FenceRef::new(fence),value),
        ||{if !crate::host::late_signal_borrowed(fence,value){crate::fence::set(fence,value);}});
}

fn late_or_now_owned(fence:crate::fence::FenceRef,value:u64){
    if let Err(fence)=crate::host::late_signal(fence,value){
        crate::fence::set(fence.as_this(),value);
    }
}

pub(super) fn wait(this: This, fence: This, value: u64) {
    let always=crate::fence::completed(fence)<value;
    lane().push_behind_lazy(this as usize,always,
        ||Job::Wait(crate::fence::FenceRef::new(fence),value),||{});
}

/// A present on queue `this` of `texture`, in the state the lists recorded so
/// far leave it in.
pub(super) fn present(
    this: This,
    texture: Option<(std::sync::Arc<crate::resource::HostTexture>, u32, u32)>,
    overlay: Option<(std::sync::Arc<crate::resource::HostTexture>, u32, u32)>,
    shown: super::Shown,
) {
    QUEUED.fetch_add(1, Relaxed);
    STATS[PRESENTS].fetch_add(1, Relaxed);
    lane().push(this as usize, [Job::Present(texture, overlay, shown)]);
    let began = Instant::now();
    let _waiting = crate::timeline::span("a present waits for the one before it to be sent");
    LANE.wait_presents(FRAMES_MOST);
    STATS[AT_PRESENT].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
}

/// For the frame-rate line.
pub(super) fn line(frames: f64) {
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64).collect();
    let ms = |i: usize| s[i] / 1000.0 / frames;
    tracing::info!(
        target: "stats",
        submissions = crate::two(s[RUNS] / frames),
        presents = crate::two(s[PRESENTS] / frames),
        queued = crate::two(s[DEPTH] / s[RUNS].max(1.0)),
        deepest = s[DEEPEST],
        busy_ms = crate::two(ms(BUSY)),
        title_room_ms = crate::two(ms(ROOM)),
        title_present_ms = crate::two(ms(AT_PRESENT)),
        title_drain_ms = crate::two(ms(DRAINING)),
        drains = crate::two(s[DRAINS] / frames),
        unmet_waits = crate::two(s[FORCED] / frames),
        joined = crate::two(s[JOINED] / frames),
        waits = format_args!(
            "{:.2},{:.2},{:.2},{:.2}",
            WAITS[0].swap(0, Relaxed) as f64 / frames,
            WAITS[1].swap(0, Relaxed) as f64 / frames,
            WAITS[2].swap(0, Relaxed) as f64 / frames,
            WAITS[3].swap(0, Relaxed) as f64 / frames
        ),
        waits_unmet = format_args!(
            "{:.2},{:.2}",
            WAITS[4].swap(0, Relaxed) as f64 / frames,
            WAITS[5].swap(0, Relaxed) as f64 / frames
        ),
        events = format_args!(
            "{:.2},{:.2},{:.2},{:.2}",
            EVENTS[0].swap(0, Relaxed) as f64 / frames,
            EVENTS[1].swap(0, Relaxed) as f64 / frames,
            EVENTS[2].swap(0, Relaxed) as f64 / frames,
            EVENTS[3].swap(0, Relaxed) as f64 / frames
        ),
        values = format_args!("{}", {
            let v = crate::list::value_counts();
            v.map(|n| format!("{:.2}", n as f64 / frames)).join(",")
        }),
        "sender"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Log = Arc<Mutex<Vec<String>>>;

    /// A job of a test: what it stands at, and what it does.
    enum T {
        /// Stands until the fence has the value.
        Wait(usize, u64),
        Run(&'static str, Log),
        /// Runs once the gate is open: a submission that takes long.
        Slow(&'static str, Log, Arc<(Mutex<bool>, Condvar)>),
        Signal(usize, u64, Log),
        Present(&'static str, Log),
        /// Takes others of its kind, waits that are met, and signals along.
        Group(Vec<&'static str>, Log, Vec<(usize, u64)>),
    }

    impl Work for T {
        type Ask = (usize, u64);
        fn ask(&self) -> Option<(usize, u64)> {
            match self {
                &T::Wait(fence, value) => Some((fence, value)),
                _ => None,
            }
        }
        fn met(ask: &(usize, u64)) -> bool {
            crate::fence::completed(ask.0 as This) >= ask.1
        }
        fn shows(&self) -> bool {
            matches!(self, T::Present(..))
        }
        fn runs(&self) -> bool {
            matches!(self, T::Run(..) | T::Slow(..) | T::Group(..))
        }
        fn take_along(&mut self, next: T) -> Result<bool, T> {
            let T::Group(names, _, signals) = self else {
                return Err(next);
            };
            match next {
                T::Group(more, ..) if names.len() < 3 => {
                    names.extend(more);
                    Ok(true)
                }
                T::Wait(f, v)
                    if crate::fence::completed(f as This) >= v || signals.contains(&(f, v)) =>
                {
                    Ok(false)
                }
                T::Signal(f, v, _) => {
                    signals.push((f, v));
                    Ok(false)
                }
                other => Err(other),
            }
        }
        fn go(self, forced: bool) {
            match self {
                T::Wait(..) => {
                    if forced {
                        FORCED_HERE.with(|f| f.set(f.get() + 1));
                    }
                }
                T::Run(name, log) | T::Present(name, log) => log.lock().unwrap().push(name.into()),
                T::Slow(name, log, gate) => {
                    let mut open = gate.0.lock().unwrap();
                    while !*open {
                        open = gate.1.wait(open).unwrap();
                    }
                    log.lock().unwrap().push(name.into());
                }
                T::Signal(fence, value, log) => {
                    log.lock().unwrap().push(format!("signal {value}"));
                    crate::fence::set(fence as This, value);
                }
                T::Group(names, log, signals) => {
                    log.lock().unwrap().push(names.join("+"));
                    for (fence, value) in signals {
                        crate::fence::set(fence as This, value);
                    }
                }
            }
        }
        fn mark_now() -> u64 {
            NOW.get()
        }
        fn mark_later() -> u64 {
            LATER.get()
        }
        fn marked(&mut self, mark: u64) {
            let name = match self {
                T::Run(name, _) | T::Slow(name, ..) => name.to_string(),
                T::Group(names, ..) => names.join("+"),
                _ => "?".into(),
            };
            MARKS.with(|m| m.borrow_mut().push((name, mark)));
        }
        fn units(&self) -> usize {
            match self {
                T::Run(..) | T::Slow(..) => 1,
                T::Group(names, ..) => names.len(),
                _ => 0,
            }
        }
        fn submitted(units: usize) {
            HOOKED.with(|h| {
                if let Some(log) = &*h.borrow() {
                    log.lock().unwrap().push(format!("after {units}"));
                }
            });
        }
    }

    thread_local! {
        static FORCED_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// What [`Work::mark_now`] and [`Work::mark_later`] give in a test.
        static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static LATER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// The marks submissions were done with, by name.
        static MARKS: std::cell::RefCell<Vec<(String, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
        /// Where [`Work::submitted`] is told, if anywhere.
        static HOOKED: std::cell::RefCell<Option<Log>> = const { std::cell::RefCell::new(None) };
    }

    #[test]
    fn the_hook_after_a_submission_comes_before_what_follows_it() {
        let lane = Lane::new();
        let log: Log = Default::default();
        HOOKED.set(Some(log.clone()));
        let f = fence();
        let run = |name| T::Run(name, log.clone());
        let part = |name| T::Group(vec![name], log.clone(), Vec::new());
        lane.push(1, [run("a")]);
        lane.push(2, [T::Wait(f, 1), run("held")]);
        lane.push(1, [part("x"), T::Signal(f, 1, log.clone()), part("y")]);
        lane.push(1, [T::Present("present", log.clone()), run("next frame")]);
        look(&lane);
        HOOKED.set(None);
        assert_eq!(
            *log.lock().unwrap(),
            [
                "a",
                "after 1",
                "x+y",
                "after 2",
                "held",
                "after 1",
                "present",
                "next frame",
                "after 1"
            ]
        );
    }

    #[test]
    fn the_idle_hook_is_called_while_it_asks_to_be() {
        static CALLS: AtomicU64 = AtomicU64::new(0);
        static WANTED: AtomicU64 = AtomicU64::new(0);
        struct I(Log);
        impl Work for I {
            type Ask = ();
            fn ask(&self) -> Option<()> {
                None
            }
            fn met(_: &()) -> bool {
                true
            }
            fn shows(&self) -> bool {
                false
            }
            fn runs(&self) -> bool {
                true
            }
            fn go(self, _: bool) {
                self.0.lock().unwrap().push("run".into());
            }
            fn idle() -> bool {
                CALLS.fetch_add(1, Relaxed);
                WANTED.load(Relaxed) > 0 && WANTED.fetch_sub(1, Relaxed) > 1
            }
        }
        let lane: &'static Lane<I> = Box::leak(Box::new(Lane::new()));
        std::thread::spawn(|| lane.serve());
        let log: Log = Default::default();
        lane.push(1, [I(log.clone())]);
        lane.drain();
        while CALLS.load(Relaxed) == 0 {
            std::thread::yield_now();
        }
        assert_eq!(*log.lock().unwrap(), ["run"]);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(CALLS.load(Relaxed), 1, "not asked again: it sleeps");
        // Asked for 4 more calls after the look: they come by the timer alone.
        WANTED.store(5, Relaxed);
        lane.push(1, [I(log.clone())]);
        let began = std::time::Instant::now();
        while CALLS.load(Relaxed) < 6 {
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "{}",
                CALLS.load(Relaxed)
            );
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(CALLS.load(Relaxed), 6);
    }

    /// Renderer port #7: a submission is done with the mark taken when it
    /// was put in the line, or, behind a wait of its queue, at least the one
    /// taken when that wait went (what is behind a wait may be written only
    /// before it is met); one taken along with others, the highest of all.
    #[test]
    fn a_submission_needs_what_was_written_before_it_and_its_queues_waits() {
        let lane = Lane::new();
        let log: Log = Default::default();
        let f = fence();
        let run = |name| T::Run(name, log.clone());
        NOW.set(5);
        lane.push(1, [run("a")]);
        NOW.set(6);
        lane.push(1, [T::Wait(f, 1), run("b")]);
        look(&lane);
        assert_eq!(MARKS.take(), [("a".to_string(), 5)], "b stands at its wait");
        // The wait is met later; what b reads may have been written just
        // before that.
        LATER.set(9);
        crate::fence::set(f as This, 1);
        look(&lane);
        assert_eq!(MARKS.take(), [("b".to_string(), 9)]);
        // Another queue went past no wait; this one did, for good.
        NOW.set(7);
        lane.push(2, [run("c")]);
        NOW.set(3);
        lane.push(1, [run("d")]);
        look(&lane);
        assert_eq!(MARKS.take(), [("c".to_string(), 7), ("d".to_string(), 9)]);
        // Taken along: a met wait between two parts raises them both.
        let part = |name| T::Group(vec![name], log.clone(), Vec::new());
        NOW.set(10);
        LATER.set(12);
        lane.push(3, [part("x"), T::Wait(f, 1), part("y")]);
        look(&lane);
        assert_eq!(MARKS.take(), [("x+y".to_string(), 12)]);
        // A present is no submission: it is told no mark.
        lane.push(3, [T::Present("present", log.clone())]);
        look(&lane);
        assert!(MARKS.take().is_empty());
        assert_eq!(*log.lock().unwrap(), ["a", "b", "c", "d", "x+y", "present"]);
    }

    fn fence() -> usize {
        let mut f = std::ptr::null();
        assert_eq!(
            crate::fence::create(std::ptr::null(), 0, 0, &crate::fence::FENCE_IIDS[0], &mut f),
            super::super::S_OK
        );
        f as usize
    }

    fn value(f: usize) -> u64 {
        crate::fence::completed(f as This)
    }

    fn look(lane: &Lane<T>) {
        let limit = lane.lock().next;
        lane.look(limit);
    }

    /// A queue's order is kept, a wait for another queue's signal holds only
    /// what is behind it on its own queue, and the oldest goes first.
    #[test]
    fn queues_keep_their_order_and_wait_for_each_others_fences() {
        let lane = Lane::new();
        let log: Log = Default::default();
        let f = fence();
        let run = |name| T::Run(name, log.clone());
        // The compute queue waits for what the graphics queue signals later.
        lane.push(2, [T::Wait(f, 1), run("compute")]);
        lane.push(1, [run("draw 1")]);
        lane.push_behind(1, false, T::Signal(f, 1, log.clone()), || {
            panic!("the queue is not empty")
        });
        lane.push(1, [run("draw 2")]);
        look(&lane);
        assert_eq!(
            *log.lock().unwrap(),
            ["draw 1", "signal 1", "compute", "draw 2"]
        );
        assert_eq!(value(f), 1);
        // Nothing in the line: a signal is at once.
        let mut done = false;
        lane.push_behind(1, false, T::Signal(f, 2, log.clone()), || done = true);
        assert!(done);
    }

    /// A submission takes what follows it in its queue along, up to what it
    /// cannot take, which stays at its place; the counts come out even.
    #[test]
    fn submissions_take_those_behind_them_along() {
        let lane = Lane::new();
        let log: Log = Default::default();
        let f = fence();
        let part = |name| T::Group(vec![name], log.clone(), Vec::new());
        lane.push(1, [part("a"), T::Wait(f, 0), part("b")]);
        lane.push(
            2,
            [
                part("other queue"),
                T::Wait(f, 1),
                part("behind a's signal"),
            ],
        );
        lane.push(
            1,
            [
                T::Signal(f, 1, log.clone()),
                T::Wait(f, 1),
                part("c"),
                part("d"),
            ],
        );
        lane.push(
            1,
            [
                T::Wait(f, 9),
                part("held"),
                T::Present("present", log.clone()),
                part("next frame"),
            ],
        );
        // What came after the look was asked for is not touched.
        let limit = lane.lock().next;
        lane.push(1, [part("later")]);
        lane.look(limit);
        let expected: Vec<&str> = if cross_queue_join() {
            vec![
                "a+b+c",
                "other queue+behind a's signal+d",
                "held",
                "present",
                "next frame",
            ]
        } else {
            vec![
                "a+b+c",
                "other queue+behind a's signal",
                "d",
                "held",
                "present",
                "next frame",
            ]
        };
        assert_eq!(
            *log.lock().unwrap(),
            expected,
            "{:?}",
            lane.lock().items.len()
        );
        look(&lane);
        assert_eq!(log.lock().unwrap().last().unwrap(), "later");
        let state = lane.lock();
        assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
    }

    /// Ping-pong dependencies across two queues join in one batch when
    /// cross-queue joining is on, without pulling work past a Present boundary.
    #[test]
    fn cross_queue_joining_walks_ping_pong_waits_and_respects_present() {
        let lane = Lane::new();
        let log: Log = Default::default();
        let f1 = fence();
        let f2 = fence();
        let part = |name| T::Group(vec![name], log.clone(), Vec::new());
        // Direct (1) signals f1 -> Compute (2) waits f1, signals f2 -> Direct (1) waits f2.
        lane.push(
            1,
            [
                part("d1"),
                T::Signal(f1, 1, log.clone()),
                T::Wait(f2, 1),
                part("d2"),
            ],
        );
        lane.push(
            2,
            [
                T::Wait(f1, 1),
                part("c1"),
                T::Signal(f2, 1, log.clone()),
            ],
        );
        lane.push(1, [T::Present("present", log.clone())]);
        // Queue 2 work after Present must not be pulled before Present.
        lane.push(2, [part("after_present")]);
        look(&lane);
        if cross_queue_join() {
            assert_eq!(
                *log.lock().unwrap(),
                ["d1+c1+d2", "present", "after_present"]
            );
        } else {
            assert_eq!(
                *log.lock().unwrap(),
                ["d1", "c1", "d2", "present", "after_present"]
            );
        }
        let state = lane.lock();
        assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
    }

    /// A wait that nothing meets holds its queue until a present, which
    /// comes behind everything given before it and before what comes after.
    #[test]
    fn a_present_goes_behind_everything_before_it_met_or_not() {
        let lane = Lane::new();
        let log: Log = Default::default();
        let f = fence();
        let run = |name| T::Run(name, log.clone());
        lane.push(2, [T::Wait(f, 9), run("held")]);
        lane.push(1, [run("draw")]);
        look(&lane);
        assert_eq!(
            *log.lock().unwrap(),
            ["draw"],
            "the wait holds its queue and no other"
        );
        lane.push(1, [T::Present("present", log.clone())]);
        lane.push(1, [run("next frame")]);
        lane.push(2, [T::Wait(f, 10), run("held again")]);
        look(&lane);
        assert_eq!(
            *log.lock().unwrap(),
            ["draw", "held", "present", "next frame"]
        );
        assert_eq!(FORCED_HERE.get(), 1);
        // The second wait is met by a signal of the CPU.
        crate::fence::set(f as This, 10);
        look(&lane);
        assert_eq!(log.lock().unwrap().last().unwrap(), "held again");
        assert_eq!(FORCED_HERE.get(), 1);
        let state = lane.lock();
        assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
    }

    /// With the thread: a fence behind a submission is not reached before the
    /// submission has been done, presents hold the title back a frame later,
    /// and a drain comes back when everything was done.
    #[test]
    fn the_title_goes_on_and_is_told_in_order() {
        let lane: &'static Lane<T> = Box::leak(Box::new(Lane::new()));
        std::thread::spawn(|| lane.serve());
        let log: Log = Default::default();
        let f = fence();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        lane.push(1, [T::Slow("slow", log.clone(), gate.clone())]);
        lane.push_behind(1, false, T::Signal(f, 1, log.clone()), || {
            panic!("behind the submission")
        });
        lane.push(1, [T::Present("present 1", log.clone())]);
        // One present may be in the line: this returns with it there.
        lane.wait_presents(1);
        assert_eq!(value(f), 0);
        assert!(log.lock().unwrap().is_empty());
        // A fence behind a submission being done (no longer in the line).
        while lane.lock().running.is_empty() {
            std::thread::yield_now();
        }
        lane.push(1, [T::Run("second", log.clone())]);
        lane.push(1, [T::Present("present 2", log.clone())]);
        let opener = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                *gate.0.lock().unwrap() = true;
                gate.1.notify_all();
            })
        };
        lane.wait_presents(1);
        assert!(value(f) == 1, "the first frame was done");
        lane.drain();
        assert_eq!(
            *log.lock().unwrap(),
            ["slow", "signal 1", "present 1", "second", "present 2"]
        );
        opener.join().unwrap();
        // A wait the CPU meets without telling anybody; a drain does not
        // stand at it.
        lane.push(1, [T::Wait(f, 5), T::Run("after the wait", log.clone())]);
        lane.drain();
        assert_eq!(log.lock().unwrap().len(), 5);
        lane.wait_runs(0);
        crate::fence::set(f as This, 5);
        while log.lock().unwrap().len() < 6 {
            std::thread::yield_now();
        }
    }
}

#[cfg(test)]
mod dr20_queued_fence_lifetime {
    use super::*;
    use crate::object::{S_OK,slot};

    #[test]
    fn queued_signal_survives_title_release_and_sets_event() {
        use windows_sys::Win32::Foundation::{CloseHandle,WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateEventW,WaitForSingleObject};
        let mut queue=std::ptr::null();
        assert_eq!(super::super::create(std::ptr::null(),&super::super::QueueDesc {
            kind:0,priority:0,flags:0,nodes:0,
        },&super::super::QUEUE_IIDS[0],&mut queue),S_OK);
        let create=|| {
            let mut fence=std::ptr::null();
            assert_eq!(crate::fence::create(std::ptr::null(),0,0,&crate::fence::FENCE_IIDS[0],&mut fence),S_OK);
            fence
        };
        let gate=create();
        let target=create();
        let event=unsafe{CreateEventW(std::ptr::null(),0,0,std::ptr::null())};
        assert!(!event.is_null());
        let release=|object:This|slot::<extern "system" fn(This)->u32>(object,0x10)(object);
        let register=slot::<extern "system" fn(This,u64,*mut std::ffi::c_void)->crate::object::HRESULT>(target,0x48);
        assert_eq!(register(target,7,event),S_OK);
        wait(queue,gate,1);
        signal(queue,target,7);
        assert!(unsafe{&*target}.owners()>=2);
        // No subsequent access through the released title reference.
        assert!(release(target)>=1);
        assert_ne!(unsafe{WaitForSingleObject(event,0)},WAIT_OBJECT_0);
        crate::fence::signal(gate,1);
        drain();
        assert_eq!(unsafe{WaitForSingleObject(event,5000)},WAIT_OBJECT_0);
        unsafe{CloseHandle(event)};
        assert_eq!(release(gate),0);
        assert_eq!(release(queue),0);
        println!("DR20_QUEUED_FENCE_RELEASE_EVENT exact");
    }

    #[test]
    fn wait_snapshot_and_joined_signal_own_their_fences() {
        let create = || {
            let mut fence = std::ptr::null();
            assert_eq!(crate::fence::create(std::ptr::null(), 0, 0,
                &crate::fence::FENCE_IIDS[0], &mut fence), S_OK);
            fence
        };
        let release = |fence: This| slot::<extern "system" fn(This)->u32>(fence, 0x10)(fence);
        let gate = create();
        let wait = Job::Wait(crate::fence::FenceRef::new(gate), 1);
        let ask = wait.ask().unwrap();
        drop(wait);
        assert_eq!(unsafe { &*gate }.owners(), 2);
        assert!(!Job::met(&ask));
        crate::fence::set(gate, 1);
        assert!(Job::met(&ask));
        drop(ask);
        assert_eq!(release(gate), 0);

        let target = create();
        let mut joined = Job::Run(0, Vec::new(), Vec::new());
        assert!(matches!(joined.take_along(Job::Signal(
            crate::fence::FenceRef::new(target), 7)), Ok(false)));
        assert_eq!(unsafe { &*target }.owners(), 2);
        assert!(matches!(&joined, Job::Joined(_, _, _, _, signals, _, _)
            if signals.len() == 1 && signals[0].0.as_this() == target && signals[0].1 == 7));
        drop(joined);
        assert_eq!(release(target), 0);
        println!("DR20_FENCE_SNAPSHOT_JOIN exact");
    }

    #[test]
    fn queued_wait_and_signal_retain_their_fences() {
        let mut queue=std::ptr::null();
        assert_eq!(super::super::create(std::ptr::null(),&super::super::QueueDesc {
            kind:0,priority:0,flags:0,nodes:0,
        },&super::super::QUEUE_IIDS[0],&mut queue),S_OK);
        let create=|| {
            let mut fence=std::ptr::null();
            assert_eq!(crate::fence::create(std::ptr::null(),0,0,&crate::fence::FENCE_IIDS[0],&mut fence),S_OK);
            fence
        };
        let gate=create();
        let target=create();
        // An actual blocked title queue retains its wait and subsequent
        // signal across asynchronous preparation. Keep the title owners
        // until the jobs drain; never intentionally dereference freed memory.
        wait(queue,gate,1);
        signal(queue,target,7);
        let wait_owners=unsafe{&*gate}.owners();
        let signal_owners=unsafe{&*target}.owners();
        assert_eq!(crate::fence::completed(target),0);
        println!("DR20_QUEUED_FENCE_OWNERS wait={wait_owners} signal={signal_owners}");
        crate::fence::signal(gate,1);
        drain();
        assert_eq!(crate::fence::completed(target),7);
        for object in [gate,target,queue] {
            assert_eq!(slot::<extern "system" fn(This)->u32>(object,0x10)(object),0);
        }
        assert!(wait_owners>=2 && signal_owners>=2,"asynchronous queued work owns no fence reference");
    }
}
