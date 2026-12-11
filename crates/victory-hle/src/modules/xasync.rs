#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};


fn spawn_title_thread(
    name: &str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(move || {
        #[cfg(windows)]
        super::placement::title_thread();
        f();
    })
}

use super::xgameruntime::{Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put};

pub(crate) const PROVIDER: Guid = Guid {
    data1: 0x073b_7dcb,
    data2: 0x1fcf,
    data3: 0x4030,
    data4: [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
};

pub(crate) const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub(crate) const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
pub(crate) const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub(crate) const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub(crate) const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
pub(crate) const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000E_u32 as i32;

const WORK: u32 = 0;
const COMPLETION: u32 = 1;
const INFINITE: u32 = u32::MAX;

type Callback = extern "system" fn(*mut c_void, bool);
type MonitorCallback = extern "system" fn(*mut c_void, *const Queue, u32);
type TerminatedCallback = extern "system" fn(*mut c_void);
type CompletionRoutine = extern "system" fn(*mut AsyncBlock);
type Provider = extern "system" fn(u32, *const ProviderData) -> HRESULT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manual,
    ThreadPool,
    Serialized,
    Immediate,
}

impl Mode {
    fn from_raw(mode: u32) -> Option<Mode> {
        [
            Mode::Manual,
            Mode::ThreadPool,
            Mode::Serialized,
            Mode::Immediate,
        ]
        .get(mode as usize)
        .copied()
    }
}

#[derive(Clone)]
struct Task {
    context: usize,
    callback: Callback,
    lifecycle: Option<Arc<QueueLifecycle>>,
}

impl Task {
    fn new(context: *mut c_void, callback: Callback) -> Task {
        Task {
            context: context as usize,
            callback,
            lifecycle: None,
        }
    }

    fn run(self, mut canceled: bool) {
        let previous = self.lifecycle.as_ref().map(|state| {
            let inner = lock(&state.inner);
            if inner.terminating {
                canceled = true;
            }
            drop(inner);
            CURRENT_QUEUE.with(|current| current.replace(Arc::as_ptr(state) as usize))
        });
        (self.callback)(self.context as *mut c_void, canceled);
        if let (Some(state), Some(previous)) = (&self.lifecycle, previous) {
            CURRENT_QUEUE.with(|current| current.set(previous));
            state.finished_one();
        }
    }
}

thread_local! {
    static CURRENT_QUEUE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct LifecycleInner {
    outstanding: usize,
    terminating: bool,
    completion_started: bool,
    complete: bool,
    callback: Option<(usize, TerminatedCallback)>,
}

struct QueueLifecycle {
    inner: Mutex<LifecycleInner>,
    changed: Condvar,
}

impl QueueLifecycle {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(LifecycleInner {
                outstanding: 0,
                terminating: false,
                completion_started: false,
                complete: false,
                callback: None,
            }),
            changed: Condvar::new(),
        })
    }

    fn accept(self: &Arc<Self>, mut task: Task) -> Option<Task> {
        let mut inner = lock(&self.inner);
        if inner.terminating {
            return None;
        }
        inner.outstanding += 1;
        task.lifecycle = Some(self.clone());
        Some(task)
    }

    fn begin_termination(&self, context: *mut c_void, callback: Option<TerminatedCallback>) {
        let mut inner = lock(&self.inner);
        if inner.terminating {
            return;
        }
        inner.terminating = true;
        inner.callback = callback.map(|cb| (context as usize, cb));
    }

    fn maybe_complete(self: &Arc<Self>) {
        self.maybe_complete_when_at_most(0);
    }

    fn maybe_complete_when_at_most(self: &Arc<Self>, outstanding: usize) {
        let callback = {
            let mut inner = lock(&self.inner);
            if !inner.terminating || inner.outstanding > outstanding || inner.completion_started {
                return;
            }
            inner.completion_started = true;
            inner.callback.take()
        };
        let state = self.clone();
        let _ = spawn_title_thread("victory-xtaskqueue-terminated", move || {
            if let Some((context, callback)) = callback {
                callback(context as *mut c_void);
            }
            let mut inner = lock(&state.inner);
            inner.complete = true;
            state.changed.notify_all();
        });
    }

    fn finished_one(self: &Arc<Self>) {
        {
            let mut inner = lock(&self.inner);
            inner.outstanding = inner.outstanding.saturating_sub(1);
            self.changed.notify_all();
        }
        self.maybe_complete();
    }

    fn wait(&self) {
        let inner = lock(&self.inner);
        drop(
            self.changed
                .wait_while(inner, |s| !s.complete)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// A callback may terminate its own queue: wait for the other callbacks and the termination callback,
    /// then return while the caller's callback is in flight.
    fn wait_for_other_callbacks(self: &Arc<Self>) {
        loop {
            let inner = lock(&self.inner);
            if inner.complete {
                return;
            }
            if inner.outstanding <= 1 {
                drop(inner);
                self.maybe_complete_when_at_most(1);
                let inner = lock(&self.inner);
                drop(
                    self.changed
                        .wait_while(inner, |s| !s.complete)
                        .unwrap_or_else(|e| e.into_inner()),
                );
                return;
            }
            drop(
                self.changed
                    .wait_while(inner, |s| !s.complete && s.outstanding > 1)
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    fn self_callback_running(&self) -> bool {
        CURRENT_QUEUE.with(|current| current.get() == self as *const Self as usize)
    }
}

struct Port {
    mode: Mode,
    tasks: Mutex<VecDeque<Task>>,
    ready: Condvar,
}

impl Port {
    fn new(mode: Mode) -> Arc<Port> {
        let port = Arc::new(Port {
            mode,
            tasks: Mutex::default(),
            ready: Condvar::new(),
        });
        if mode == Mode::Serialized {
            let worker = port.clone();
            let _ = spawn_title_thread("victory-xtaskqueue-serialized", move || {
                loop {
                    match worker.take(1000, || false) {
                        Some(task) => task.run(false),
                        None if Arc::strong_count(&worker) == 1 => break,
                        None => {}
                    }
                }
            });
        }
        port
    }

    fn submit(&self, task: Task) {
        match self.mode {
            Mode::Immediate => task.run(false),
            Mode::ThreadPool => POOL.submit(task),
            Mode::Manual | Mode::Serialized => {
                lock(&self.tasks).push_back(task);
                self.ready.notify_one();
            }
        }
    }

    fn take(&self, timeout_ms: u32, ended: impl Fn() -> bool) -> Option<Task> {
        let waiting = |t: &mut VecDeque<Task>| t.is_empty() && !ended();
        let tasks = lock(&self.tasks);
        let mut tasks = if timeout_ms == INFINITE {
            self.ready
                .wait_while(tasks, waiting)
                .unwrap_or_else(|e| e.into_inner())
        } else {
            let timeout = Duration::from_millis(timeout_ms.into());
            self.ready
                .wait_timeout_while(tasks, timeout, waiting)
                .unwrap_or_else(|e| e.into_inner())
                .0
        };
        tasks.pop_front()
    }
}

/// Idle workers are reused and a new one starts when more tasks wait than workers idle, so a blocking callback never starves another.
struct Pool {
    state: Mutex<(VecDeque<Task>, usize)>,
    ready: Condvar,
}

static POOL: Pool = Pool {
    state: Mutex::new((VecDeque::new(), 0)),
    ready: Condvar::new(),
};

impl Pool {
    fn submit(&'static self, task: Task) {
        let mut state = lock(&self.state);
        state.0.push_back(task);
        if state.0.len() > state.1 {
            if let Err(e) =
                spawn_title_thread("victory-xtaskqueue-pool", move || self.work())
            {
                tracing::error!("XTaskQueue: no pool thread for the work just queued: {e}");
            }
        } else {
            self.ready.notify_one();
        }
    }

    fn work(&self) {
        let mut state = lock(&self.state);
        loop {
            while state.0.is_empty() {
                state.1 += 1;
                state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                state.1 -= 1;
            }
            let task = state.0.pop_front();
            drop(state);
            if let Some(task) = task {
                task.run(false);
            }
            state = lock(&self.state);
        }
    }

    fn cancel_for(&self, lifecycle: &Arc<QueueLifecycle>) {
        let canceled = {
            let mut state = lock(&self.state);
            let mut canceled = Vec::new();
            let mut keep = VecDeque::new();
            while let Some(task) = state.0.pop_front() {
                if task
                    .lifecycle
                    .as_ref()
                    .is_some_and(|state| Arc::ptr_eq(state, lifecycle))
                {
                    canceled.push(task);
                } else {
                    keep.push_back(task);
                }
            }
            state.0 = keep;
            canceled
        };
        for task in canceled {
            task.run(true);
        }
    }
}

struct TimerEntry {
    due: Instant,
    seq: u64,
    id: u64,
    port: u32,
    queue: Arc<Queue>,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        (self.due, self.seq) == (other.due, other.seq)
    }
}

impl Eq for TimerEntry {}

impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.due, self.seq).cmp(&(other.due, other.seq))
    }
}

struct TimerWheel {
    entries: Mutex<BinaryHeap<Reverse<TimerEntry>>>,
    wake: Condvar,
}

static TIMERS: OnceLock<Arc<TimerWheel>> = OnceLock::new();
static NEXT_TIMER_SEQ: AtomicU64 = AtomicU64::new(0);

impl TimerWheel {
    fn get() -> &'static Arc<TimerWheel> {
        TIMERS.get_or_init(|| {
            let wheel = Arc::new(TimerWheel {
                entries: Mutex::new(BinaryHeap::new()),
                wake: Condvar::new(),
            });
            let worker = wheel.clone();
            let _ = std::thread::Builder::new()
                .name("victory-xtaskqueue-timer".into())
                .spawn(move || {
                    #[cfg(windows)]
                    victory_gpu::cores::pin_background_worker("victory-xtaskqueue-timer");
                    worker.run();
                });
            wheel
        })
    }

    fn schedule(&self, queue: Arc<Queue>, port: u32, id: u64, delay_ms: u32) {
        if queue.terminated.load(Ordering::Acquire) {
            return;
        }
        let entry = TimerEntry {
            due: Instant::now() + Duration::from_millis(delay_ms.into()),
            seq: NEXT_TIMER_SEQ.fetch_add(1, Ordering::Relaxed),
            id,
            port,
            queue,
        };
        let mut entries = lock(&self.entries);
        // Re-check under `entries`: either we see `terminated`, or `cancel_for` locks after us and purges `entry`.
        if entry.queue.terminated.load(Ordering::SeqCst) {
            drop(entries);
            return;
        }
        let earlier = entries
            .peek()
            .is_none_or(|Reverse(top)| entry.due < top.due);
        entries.push(Reverse(entry));
        if earlier {
            self.wake.notify_one();
        }
    }

    fn cancel_for(queue: &Arc<Queue>) {
        let Some(wheel) = TIMERS.get() else {
            return;
        };
        let mut removed = Vec::new();
        {
            let mut entries = lock(&wheel.entries);
            let old = std::mem::take(&mut *entries);
            for item in old.into_vec() {
                if Arc::ptr_eq(&item.0.queue, queue) {
                    removed.push(item.0);
                } else {
                    entries.push(item);
                }
            }
            if !removed.is_empty() {
                wheel.wake.notify_one();
            }
        }
        // Drop removed `Arc<Queue>` references outside the wheel lock.
        drop(removed);
    }

    #[cfg(test)]
    fn pending_for(queue: &Arc<Queue>) -> usize {
        let Some(wheel) = TIMERS.get() else {
            return 0;
        };
        lock(&wheel.entries)
            .iter()
            .filter(|Reverse(e)| Arc::ptr_eq(&e.queue, queue))
            .count()
    }

    fn run(self: Arc<Self>) {
        let mut entries = lock(&self.entries);
        loop {
            let Some(Reverse(top)) = entries.peek() else {
                entries = self.wake.wait(entries).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if top.due > now {
                let wait = top.due.saturating_duration_since(now);
                entries = self
                    .wake
                    .wait_timeout(entries, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            let mut ready = Vec::new();
            while entries.peek().is_some_and(|Reverse(e)| e.due <= now) {
                if let Some(Reverse(entry)) = entries.pop() {
                    ready.push(entry);
                }
            }
            // Drop the wheel lock before delivering: callbacks (e.g. Immediate
            // ports or monitors) may submit new delayed callbacks or terminate.
            drop(entries);
            for entry in ready {
                let task = lock(&entry.queue.delayed).remove(&entry.id);
                if let Some(task) = task {
                    entry.queue.deliver(entry.port, task);
                }
            }
            entries = lock(&self.entries);
        }
    }
}

/// A queue handle is this queue's `id` as a pointer: opaque, resolved through [`LIVE`].
pub(crate) struct Queue {
    /// From [`NEXT_QUEUE`], never reused.
    id: usize,
    ports: [Arc<Port>; 2],
    monitors: Mutex<Vec<(u64, usize, MonitorCallback)>>,
    terminated: AtomicBool,
    delayed: Mutex<BTreeMap<u64, Task>>,
    lifecycle: Arc<QueueLifecycle>,
}

static NEXT_QUEUE: AtomicUsize = AtomicUsize::new(1);

/// Every queue alive, by id, whoever holds it: the title (see [`HANDLES`]) or the runtime itself
/// (a delayed callback, XAsync work, the process queue). A handle resolves through here, so it is
/// usable while the queue lives and refused after, its id never given again.
static LIVE: Mutex<BTreeMap<usize, Weak<Queue>>> = Mutex::new(BTreeMap::new());

impl Queue {
    fn new(ports: [Arc<Port>; 2]) -> Arc<Queue> {
        let queue = Arc::new(Queue {
            id: NEXT_QUEUE.fetch_add(1, Ordering::Relaxed),
            ports,
            monitors: Mutex::default(),
            terminated: AtomicBool::new(false),
            delayed: Mutex::default(),
            lifecycle: QueueLifecycle::new(),
        });
        lock(&LIVE).insert(queue.id, Arc::downgrade(&queue));
        queue
    }

    fn handle(&self) -> *const Queue {
        std::ptr::without_provenance(self.id)
    }

    fn submit(self: &Arc<Self>, port: u32, delay_ms: u32, task: Task) -> HRESULT {
        static NEXT_DELAYED: AtomicU64 = AtomicU64::new(0);
        if port > COMPLETION {
            return E_INVALIDARG;
        }
        if delay_ms == 0 {
            let Some(task) = self.lifecycle.accept(task) else {
                return E_ABORT;
            };
            self.deliver(port, task);
            return S_OK;
        }
        let id = NEXT_DELAYED.fetch_add(1, Ordering::Relaxed);
        {
            // Checked again under the lock termination drains.
            let mut delayed = lock(&self.delayed);
            let Some(task) = self.lifecycle.accept(task) else {
                return E_ABORT;
            };
            delayed.insert(id, task);
        }
        TimerWheel::get().schedule(self.clone(), port, id, delay_ms);
        S_OK
    }

    fn deliver(self: &Arc<Self>, port: u32, task: Task) {
        self.ports[port as usize].submit(task);
        // Copied out: a monitor may unregister itself.
        let monitors = lock(&self.monitors).clone();
        for (_, context, callback) in monitors {
            callback(context as *mut c_void, self.handle(), port);
        }
    }
}

/// The last reference is gone. Never drop an `Arc<Queue>` while holding [`LIVE`]: this takes it.
impl Drop for Queue {
    fn drop(&mut self) {
        lock(&LIVE).remove(&self.id);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process queue: `None` until first used (then a thread-pool queue),
/// `Some(None)` once the title clears it.
static PROCESS_QUEUE: Mutex<Option<Option<Arc<Queue>>>> = Mutex::new(None);

fn process_queue() -> Option<Arc<Queue>> {
    lock(&PROCESS_QUEUE)
        .get_or_insert_with(|| {
            Some(Queue::new([
                Port::new(Mode::ThreadPool),
                Port::new(Mode::ThreadPool),
            ]))
        })
        .clone()
}

/// The queues the title holds handles to, by id, with a count; only these are closed (a handle of a queue only the runtime holds stays usable, see [`LIVE`]).
static HANDLES: Mutex<BTreeMap<usize, (Arc<Queue>, usize)>> = Mutex::new(BTreeMap::new());

fn hand_out(queue: Arc<Queue>) -> *const Queue {
    let handle = queue.handle();
    lock(&HANDLES).entry(queue.id).or_insert((queue, 0)).1 += 1;
    handle
}

fn queue(handle: *const Queue) -> Option<Arc<Queue>> {
    if handle.is_null() {
        return process_queue();
    }
    lock(&LIVE).get(&handle.addr()).and_then(Weak::upgrade)
}

/// The port behind a port handle from [`XTaskQueueGetPort`], of a live queue.
fn port(handle: *const c_void) -> Option<Arc<Port>> {
    let live = lock(&LIVE).values().filter_map(Weak::upgrade).collect::<Vec<_>>();
    live.into_iter()
        .flat_map(|queue| queue.ports.clone())
        .find(|port| Arc::as_ptr(port).cast() == handle)
}

pub(crate) fn XTaskQueueCreate(work: u32, completion: u32, out: *mut *const Queue) -> HRESULT {
    let (Some(work), Some(completion)) = (Mode::from_raw(work), Mode::from_raw(completion)) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let queue = Queue::new([Port::new(work), Port::new(completion)]);
    put(out, hand_out(queue))
}

/// A port handle points at the port, which its queue keeps alive.
pub(crate) fn XTaskQueueGetPort(
    handle: *const Queue,
    port: u32,
    out: *mut *const c_void,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    if port > COMPLETION || out.is_null() {
        return E_INVALIDARG;
    }
    put(out, Arc::as_ptr(&queue.ports[port as usize]).cast())
}

pub(crate) fn XTaskQueueCreateComposite(
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let (Some(work), Some(completion)) = (port(work), port(completion)) else {
        return E_INVALIDARG;
    };
    put(out, hand_out(Queue::new([work, completion])))
}

pub(crate) fn XTaskQueueDuplicateHandle(handle: *const Queue, out: *mut *const Queue) -> HRESULT {
    match queue(handle) {
        Some(queue) if !out.is_null() => put(out, hand_out(queue)),
        _ => E_INVALIDARG,
    }
}

pub(crate) fn XTaskQueueCloseHandle(handle: *const Queue) {
    let mut handles = lock(&HANDLES);
    let Some((_, held)) = handles.get_mut(&handle.addr()) else {
        return;
    };
    *held -= 1;
    if *held == 0 {
        // Dropped after the lock: the last reference may end the queue's threads.
        let closed = handles.remove(&handle.addr());
        drop(handles);
        drop(closed);
    }
}

/// False if nothing came in time, or the queue was terminated (which ends a wait under way).
pub(crate) fn XTaskQueueDispatch(handle: *const Queue, port: u32, timeout_ms: u32) -> bool {
    let Some(queue) = queue(handle) else {
        return false;
    };
    let Some(port) = queue.ports.get(port as usize) else {
        return false;
    };
    if port.mode != Mode::Manual {
        return false;
    }
    match port.take(timeout_ms, || queue.terminated.load(Ordering::Acquire)) {
        Some(task) => {
            task.run(false);
            true
        }
        None => false,
    }
}

pub(crate) fn XTaskQueueSubmitDelayedCallback(
    handle: *const Queue,
    port: u32,
    delay_ms: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    match (queue(handle), callback) {
        (Some(queue), Some(callback)) => queue.submit(port, delay_ms, Task::new(context, callback)),
        _ => E_INVALIDARG,
    }
}

pub(crate) fn XTaskQueueTerminate(
    handle: *const Queue,
    wait: bool,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    queue.lifecycle.begin_termination(context, callback);
    queue.terminated.store(true, Ordering::SeqCst);
    for port in &queue.ports {
        let pending = {
            let mut tasks = lock(&port.tasks);
            let mut pending = Vec::new();
            let mut keep = VecDeque::new();
            while let Some(task) = tasks.pop_front() {
                if task
                    .lifecycle
                    .as_ref()
                    .is_some_and(|lifecycle| Arc::ptr_eq(lifecycle, &queue.lifecycle))
                {
                    pending.push(task);
                } else {
                    keep.push_back(task);
                }
            }
            *tasks = keep;
            pending
        };
        // Wakes dispatches waiting on this queue (other queues on the port see theirs open and wait on); after the lock above, so none misses both flag and wake.
        port.ready.notify_all();
        for task in pending {
            task.run(true);
        }
    }
    let delayed = std::mem::take(&mut *lock(&queue.delayed));
    TimerWheel::cancel_for(&queue);
    for task in delayed.into_values() {
        task.run(true);
    }
    POOL.cancel_for(&queue.lifecycle);
    queue.lifecycle.maybe_complete();
    if wait {
        if queue.lifecycle.self_callback_running() {
            queue.lifecycle.wait_for_other_callbacks();
        } else {
            queue.lifecycle.wait();
        }
    }
    S_OK
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub(crate) fn XTaskQueueRegisterMonitor(
    handle: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() {
        return E_INVALIDARG;
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    lock(&queue.monitors).push((id, context as usize, callback));
    put(token, id)
}

pub(crate) fn XTaskQueueUnregisterMonitor(handle: *const Queue, token: u64) {
    if let Some(queue) = queue(handle) {
        lock(&queue.monitors).retain(|m| m.0 != token);
    }
}

pub(crate) fn XTaskQueueGetCurrentProcessTaskQueue(out: *mut *const Queue) -> bool {
    let found = process_queue();
    if !out.is_null() {
        put(out, found.clone().map_or(std::ptr::null(), hand_out));
    }
    found.is_some()
}

pub(crate) fn XTaskQueueSetCurrentProcessTaskQueue(handle: *const Queue) {
    let new = if handle.is_null() {
        None
    } else {
        queue(handle)
    };
    *lock(&PROCESS_QUEUE) = Some(new);
}

#[repr(C)]
pub(crate) struct AsyncBlock {
    pub queue: *const Queue,
    pub context: *mut c_void,
    pub callback: Option<CompletionRoutine>,
    /// Inline runtime state inside GDKX `XAsyncBlock::internal[32]`:
    /// - `internal[0]`: unique non-zero `call_id` while a call owns this block (`0` when released)
    /// - `internal[1]`: atomic `HRESULT` status (`E_PENDING` in flight; retained after release)
    /// - `internal[2]`: atomic result byte length (retained after release)
    /// - `internal[3]`: validation cookie `block_cookie(block as usize, call_id)` (`0` when released)
    pub internal: [usize; 4],
}

#[repr(C)]
pub(crate) struct ProviderData {
    pub block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

const OP_BEGIN: u32 = 0;
const OP_DO_WORK: u32 = 1;
const OP_GET_RESULT: u32 = 2;
const OP_CANCEL: u32 = 3;
const OP_CLEANUP: u32 = 4;

const BLOCK_MAGIC: usize = if usize::BITS == 64 {
    0x5841_5359_4E43_5F31_u64 as usize
} else {
    0x5841_5359_u32 as usize
};

static NEXT_CALL_ID: AtomicUsize = AtomicUsize::new(1);

fn next_call_id() -> usize {
    loop {
        let id = NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

fn block_cookie(block_addr: usize, call_id: usize) -> usize {
    let mix = block_addr.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize)
        ^ call_id.rotate_left(17)
        ^ BLOCK_MAGIC;
    if mix == 0 { 1 } else { mix }
}

struct Call {
    id: usize,
    provider: Provider,
    context: usize,
    identity: usize,
    completing: AtomicBool,
    cleaned_up: AtomicBool,
    final_status: AtomicI32,
    done: Mutex<bool>,
    finished: Condvar,
    /// The block's queue, held from the begin until the completion is queued on it, as the
    /// GDK's duplicate handle is: the title may close its own handle meanwhile.
    queue: Mutex<Option<Arc<Queue>>>,
}

impl Call {
    fn provider(
        &self,
        op: u32,
        block: *mut AsyncBlock,
        size: usize,
        buffer: *mut c_void,
    ) -> HRESULT {
        let data = ProviderData {
            block,
            buffer_size: size,
            buffer,
            context: self.context as *mut c_void,
        };
        (self.provider)(op, &data)
    }

    fn cleanup_once(&self, block: *mut AsyncBlock) {
        if !self.cleaned_up.swap(true, Ordering::AcqRel) {
            self.provider(OP_CLEANUP, block, 0, std::ptr::null_mut());
        }
    }

    fn wait_done(&self) {
        let done = lock(&self.done);
        drop(self.finished.wait_while(done, |d| !*d));
    }
}

/// Live calls keyed by `block_addr`, cross-checked against `AsyncBlock::internal`; owning them here avoids a UAF when a title zeroes `internal`.
static ACTIVE: LazyLock<Mutex<HashMap<usize, Arc<Call>>>> = LazyLock::new(Default::default);

fn internal_words(
    block: *mut AsyncBlock,
) -> (
    &'static AtomicUsize,
    &'static AtomicUsize,
    &'static AtomicUsize,
    &'static AtomicUsize,
) {
    // SAFETY: the title's block outlives the call; its 32-byte system area is ours.
    unsafe {
        let base = std::ptr::addr_of_mut!((*block).internal).cast::<AtomicUsize>();
        (&*base, &*base.add(1), &*base.add(2), &*base.add(3))
    }
}

fn inline_call_id(block: *mut AsyncBlock) -> Option<usize> {
    let (id_word, _, _, cookie_word) = internal_words(block);
    let id = id_word.load(Ordering::Acquire);
    if id == 0 {
        return None;
    }
    let cookie = cookie_word.load(Ordering::Acquire);
    (cookie == block_cookie(block as usize, id)).then_some(id)
}

fn clear_inline_tag(block: *mut AsyncBlock, call_id: usize) {
    let (id_word, _, _, cookie_word) = internal_words(block);
    if id_word
        .compare_exchange(call_id, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        cookie_word.store(0, Ordering::Release);
    }
}

/// Falls back to the in-flight entry at `block` if a title zeroed it, so complete/cancel can still end it.
fn active_call(block: *mut AsyncBlock) -> Option<Arc<Call>> {
    if block.is_null() {
        return None;
    }
    let inline = inline_call_id(block);
    let active = lock(&ACTIVE);
    let call = active.get(&(block as usize))?;
    match inline {
        Some(id) if call.id == id => Some(call.clone()),
        Some(_) => None,
        None if !call.completing.load(Ordering::Acquire) => Some(call.clone()),
        None => None,
    }
}

fn inline_active_call(block: *mut AsyncBlock) -> Option<Arc<Call>> {
    let id = inline_call_id(block)?;
    let active = lock(&ACTIVE);
    let call = active.get(&(block as usize))?;
    (call.id == id).then(|| call.clone())
}

fn is_current(call: &Arc<Call>, block: *mut AsyncBlock) -> bool {
    lock(&ACTIVE)
        .get(&(block as usize))
        .is_some_and(|current| current.id == call.id)
}

fn status(block: *mut AsyncBlock) -> HRESULT {
    internal_words(block).1.load(Ordering::Acquire) as u32 as i32
}

fn result_size(block: *mut AsyncBlock) -> usize {
    internal_words(block).2.load(Ordering::Acquire)
}

fn remove_active(block: *mut AsyncBlock, call_id: usize) -> Option<Arc<Call>> {
    let mut active = lock(&ACTIVE);
    if active
        .get(&(block as usize))
        .is_some_and(|c| c.id == call_id)
    {
        active.remove(&(block as usize))
    } else {
        None
    }
}

fn release_call(block: *mut AsyncBlock, call_id: usize) {
    let removed = {
        let mut active = lock(&ACTIVE);
        if active
            .get(&(block as usize))
            .is_some_and(|c| c.id == call_id)
        {
            clear_inline_tag(block, call_id);
            active.remove(&(block as usize))
        } else {
            None
        }
    };
    if let Some(call) = removed {
        call.cleanup_once(block);
    }
}

pub(crate) fn XAsyncBegin(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    _identity_name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    let Some(provider) = provider else {
        return E_INVALIDARG;
    };
    if block.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes a valid block to begin.
    let owner = queue(unsafe { (*block).queue });
    let addr = block as usize;
    let call = loop {
        let pending_stale = {
            let mut active = lock(&ACTIVE);
            if let Some(left) = active.get(&addr) {
                if inline_call_id(block) == Some(left.id) {
                    return E_INVALIDARG;
                }
                // Title reset or reallocated `block`: only a finished call can be superseded; one in flight still owns `addr`.
                if !left.completing.load(Ordering::Acquire) {
                    return E_INVALIDARG;
                }
                // Leave `left` in `ACTIVE` until `wait_done()` confirms `status_word` and `done` are published, then remove and clean up outside the lock.
                left.clone()
            } else {
                let call_id = next_call_id();
                let (id_word, status_word, size_word, cookie_word) = internal_words(block);
                status_word.store(E_PENDING as u32 as usize, Ordering::Release);
                size_word.store(0, Ordering::Release);
                id_word.store(call_id, Ordering::Release);
                cookie_word.store(block_cookie(addr, call_id), Ordering::Release);
                let call = Arc::new(Call {
                    id: call_id,
                    provider,
                    context: context as usize,
                    identity: identity as usize,
                    completing: AtomicBool::new(false),
                    cleaned_up: AtomicBool::new(false),
                    final_status: AtomicI32::new(E_PENDING),
                    done: Mutex::new(false),
                    finished: Condvar::new(),
                    queue: Mutex::new(owner.clone()),
                });
                active.insert(addr, call.clone());
                break call;
            }
        };
        pending_stale.wait_done();
        if let Some(left) = remove_active(block, pending_stale.id) {
            left.cleanup_once(block);
        }
    };
    let hr = call.provider(OP_BEGIN, block, 0, std::ptr::null_mut());
    if hr < 0 {
        complete_call(&call, block, hr, 0);
    }
    S_OK
}

/// The work belongs to the call that scheduled it: when it runs, the block may hold another.
pub(crate) fn XAsyncSchedule(block: *mut AsyncBlock, delay_ms: u32) -> HRESULT {
    /// The work owns its queue, so the block's handle resolves until the call completes on it,
    /// though the title may close it meanwhile.
    // ponytail: work queued on a Manual port that is never dispatched keeps its queue alive
    // (a cycle through the port); main leaked the `Work` box the same way. Terminate frees it.
    struct Work {
        call: Arc<Call>,
        block: *mut AsyncBlock,
        queue: Arc<Queue>,
    }
    extern "system" fn work(context: *mut c_void, canceled: bool) {
        // SAFETY: boxed in `XAsyncSchedule`; a task runs once.
        let Work { call, block, queue: _owner } = *unsafe { Box::from_raw(context.cast::<Work>()) };
        if !is_current(&call, block) {
            return;
        }
        let hr = if canceled {
            E_ABORT
        } else {
            call.provider(OP_DO_WORK, block, 0, std::ptr::null_mut())
        };
        complete_call(&call, block, hr, 0);
    }
    let Some(call) = active_call(block) else {
        return E_INVALIDARG;
    };
    // The queue the call began on, as its completion uses: not the block's handle again, which
    // for a null queue would be the process queue current now. Cloned, the lock let go before the
    // submit (an Immediate port may complete the call inside it).
    let Some(queue) = lock(&call.queue).clone() else {
        return E_INVALIDARG;
    };
    let context = Box::into_raw(Box::new(Work {
        call,
        block,
        queue: Arc::clone(&queue),
    }));
    let hr = queue.submit(WORK, delay_ms, Task::new(context.cast(), work));
    if hr < 0 {
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

pub(crate) fn XAsyncComplete(block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if let Some(call) = active_call(block) {
        complete_call(&call, block, result, required_size);
    }
}

/// [`XAsyncComplete`] for `call`, named by call not block: the title may already have begun another call on the block.
fn complete_call(call: &Call, block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    extern "system" fn complete(block: *mut c_void, _canceled: bool) {
        let block = block.cast::<AsyncBlock>();
        // SAFETY: read before the status was published; see below.
        if let Some(routine) = unsafe { (*block).callback } {
            routine(block);
        }
    }
    if result == E_PENDING {
        return;
    }
    if call.completing.swap(true, Ordering::AcqRel) {
        return;
    }
    // Read before publishing: once the status is set, the title may free
    // the block.
    // SAFETY: a block in flight is valid.
    let routine = unsafe { (*block).callback };
    let owner = lock(&call.queue).take();
    let auto_release = result < 0 || required_size == 0;
    if auto_release {
        // Keep `call` in `ACTIVE` during `OP_CLEANUP` so `XAsyncGetStatus(wait=true)` sees completion, not `E_PENDING`; clear the inline tag before publishing `status_word`.
        call.cleanup_once(block);
        clear_inline_tag(block, call.id);
    }
    let (_, status_word, size_word, _) = internal_words(block);
    call.final_status.store(result, Ordering::Release);
    size_word.store(required_size, Ordering::Release);
    status_word.store(result as u32 as usize, Ordering::Release);
    {
        let mut done = lock(&call.done);
        *done = true;
        call.finished.notify_all();
    }
    if auto_release {
        // Remove from `ACTIVE` after `status_word` + `done` are published, and
        // before running `routine` so an Immediate callback can reuse `block`.
        remove_active(block, call.id);
    }
    if routine.is_some() {
        let task = Task::new(block.cast(), complete);
        match owner {
            Some(queue) if queue.submit(COMPLETION, 0, task.clone()) == S_OK => {}
            _ => task.run(true),
        }
    }
}

pub(crate) fn XAsyncGetStatus(block: *mut AsyncBlock, wait: bool) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    if !wait || hr != E_PENDING {
        return hr;
    }
    // Waits on any `ACTIVE` entry at `block`, even if auto-release already cleared the inline tag.
    let waiting = lock(&ACTIVE).get(&(block as usize)).cloned();
    if let Some(call) = waiting {
        call.wait_done();
        let final_hr = call.final_status.load(Ordering::Acquire);
        if final_hr != E_PENDING {
            return final_hr;
        }
    }
    status(block)
}

pub(crate) fn XAsyncGetResultSize(block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    if block.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    // Any nonnegative HRESULT (S_FALSE too) carries a result.
    if hr >= 0 {
        put(out, result_size(block));
    }
    hr
}

pub(crate) fn XAsyncCancel(block: *mut AsyncBlock) {
    if let Some(call) = active_call(block) {
        if call.completing.load(Ordering::Acquire) {
            return;
        }
        call.provider(OP_CANCEL, block, 0, std::ptr::null_mut());
        complete_call(&call, block, E_ABORT, 0);
    }
}

pub(crate) fn XAsyncGetResult(
    block: *mut AsyncBlock,
    identity: *const c_void,
    buffer_size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    let size = result_size(block);
    if hr < 0 || size == 0 {
        if hr >= 0 {
            // An optional out parameter: null is no error.
            put(used, 0);
        }
        return hr;
    }
    let Some(call) = inline_active_call(block) else {
        return E_ILLEGAL_METHOD_CALL;
    };
    if call.identity != identity as usize {
        return E_INVALIDARG;
    }
    if buffer_size < size || buffer.is_null() {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    let hr = call.provider(OP_GET_RESULT, block, buffer_size, buffer);
    // An optional out parameter: null is no error.
    put(used, size);
    release_call(block, call.id);
    hr
}

pub(crate) fn finished(block: *mut AsyncBlock, identity: *const c_void, hr: HRESULT) -> HRESULT {
    finished_with(
        block,
        identity,
        if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
    )
}

pub(crate) fn finished_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    result: Result<Vec<u8>, HRESULT>,
) -> HRESULT {
    type Data = Result<Vec<u8>, HRESULT>;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is the
        // boxed result until cleanup frees it.
        let data = unsafe { &*data };
        let result = data.context.cast::<Data>();
        match op {
            // SAFETY: boxed in `finished_with`; nothing runs after cleanup.
            OP_CLEANUP => drop(unsafe { Box::from_raw(result) }),
            OP_BEGIN => {
                // SAFETY: as above. Copied out: completing may clean up.
                let (hr, len) = match unsafe { &*result } {
                    Ok(bytes) => (S_OK, bytes.len()),
                    Err(hr) => (*hr, 0),
                };
                XAsyncComplete(data.block, hr, len);
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                if let Ok(bytes) = &*result {
                    data.buffer
                        .cast::<u8>()
                        .copy_from(bytes.as_ptr(), bytes.len());
                }
            },
            _ => {}
        }
        S_OK
    }
    let context = Box::into_raw(Box::new(result));
    let hr = XAsyncBegin(
        block,
        context.cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

pub(crate) fn pending_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    work: impl FnOnce() -> Result<Vec<u8>, HRESULT> + Send + 'static,
) -> HRESULT {
    // The result's bytes are shared with the thread: a canceled call is
    // cleaned up (its state freed) while the work may still run.
    type Data = Mutex<(
        Option<Box<dyn FnOnce() -> Result<Vec<u8>, HRESULT> + Send>>,
        Arc<Mutex<Vec<u8>>>,
    )>;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is the
        // boxed state until cleanup frees it.
        let data = unsafe { &*data };
        let state = data.context.cast::<Data>();
        match op {
            // SAFETY: boxed in `pending_with`; nothing runs after cleanup.
            OP_CLEANUP => drop(unsafe { Box::from_raw(state) }),
            OP_BEGIN => {
                // The call this work belongs to: once it is over (canceled),
                // the block may hold another, which the work must not end.
                let Some(call) = active_call(data.block) else {
                    return E_ABORT;
                };
                let (work, result) = {
                    // SAFETY: as above; cleanup comes after the begin.
                    let mut state = unsafe { &*state }.lock().unwrap_or_else(|e| e.into_inner());
                    (state.0.take(), state.1.clone())
                };
                let block = data.block as usize;
                let _ = spawn_title_thread("victory-xasync-call", move || {
                    let outcome = work.map_or(Err(E_ABORT), |work| work());
                    if *lock(&call.done) {
                        return;
                    }
                    let (hr, len) = match &outcome {
                        Ok(bytes) => (S_OK, bytes.len()),
                        Err(hr) => (*hr, 0),
                    };
                    if let Ok(bytes) = outcome {
                        *lock(&result) = bytes;
                    }
                    complete_call(&call, block as *mut AsyncBlock, hr, len);
                });
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                let state = (*state).lock().unwrap_or_else(|e| e.into_inner());
                let bytes = lock(&state.1);
                data.buffer
                    .cast::<u8>()
                    .copy_from(bytes.as_ptr(), bytes.len());
            },
            _ => {}
        }
        S_OK
    }
    let state: Box<Data> = Box::new(Mutex::new((Some(Box::new(work)), Arc::default())));
    let context = Box::into_raw(state);
    let hr = XAsyncBegin(
        block,
        context.cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // SAFETY: refused before the call existed; still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

pub(crate) fn result<T>(block: *mut AsyncBlock, identity: *const c_void, out: *mut T) -> HRESULT {
    XAsyncGetResult(
        block,
        identity,
        size_of::<T>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}

pub(crate) fn bytes<T: Copy>(value: T) -> Vec<u8> {
    // SAFETY: a `Copy` value is plain data; padding bytes are never read.
    unsafe { std::slice::from_raw_parts((&raw const value).cast::<u8>(), size_of::<T>()) }.to_vec()
}

type Work = extern "system" fn(*mut AsyncBlock) -> HRESULT;

pub(crate) fn XAsyncRun(block: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                // SAFETY: the context is the `Work` given to `XAsyncRun`.
                let work = unsafe { std::mem::transmute::<*mut c_void, Work>(data.context) };
                work(data.block)
            }
            _ => S_OK,
        }
    }
    let Some(work) = work else {
        return E_INVALIDARG;
    };
    let identity = XAsyncRun as *const c_void;
    XAsyncBegin(
        block,
        work as *mut c_void,
        identity,
        std::ptr::null(),
        Some(provider),
    )
}

// The object `QueryApiImpl` returns. Each method takes the object first,
// then the API's arguments; slot offsets as titles call them.

pub(crate) static OBJECT: Object = Object::new("task queue", &VTABLE);

pub(crate) const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT)];

type This = *const Object;
extern "system" fn m_get_status(_: This, b: *mut AsyncBlock, wait: u8) -> HRESULT {
    XAsyncGetStatus(b, wait != 0)
}
extern "system" fn m_get_result_size(_: This, b: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    XAsyncGetResultSize(b, out)
}
extern "system" fn m_cancel(_: This, b: *mut AsyncBlock) {
    XAsyncCancel(b)
}
extern "system" fn m_run(_: This, b: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    XAsyncRun(b, work)
}
extern "system" fn m_begin(
    _: This,
    b: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    XAsyncBegin(b, context, identity, name, provider)
}
extern "system" fn m_schedule(_: This, b: *mut AsyncBlock, delay: u32) -> HRESULT {
    XAsyncSchedule(b, delay)
}
extern "system" fn m_complete(_: This, b: *mut AsyncBlock, hr: HRESULT, size: usize) {
    XAsyncComplete(b, hr, size)
}
extern "system" fn m_get_result(
    _: This,
    b: *mut AsyncBlock,
    identity: *const c_void,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    XAsyncGetResult(b, identity, size, buffer, used)
}
extern "system" fn m_create(
    _: This,
    work: u32,
    completion: u32,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreate(work, completion, out)
}
extern "system" fn m_create_composite(
    _: This,
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreateComposite(work, completion, out)
}
extern "system" fn m_get_port(
    _: This,
    q: *const Queue,
    port: u32,
    out: *mut *const c_void,
) -> HRESULT {
    XTaskQueueGetPort(q, port, out)
}
extern "system" fn m_duplicate(_: This, q: *const Queue, out: *mut *const Queue) -> HRESULT {
    XTaskQueueDuplicateHandle(q, out)
}
extern "system" fn m_dispatch(_: This, q: *const Queue, port: u32, timeout: u32) -> bool {
    XTaskQueueDispatch(q, port, timeout)
}
extern "system" fn m_close(_: This, q: *const Queue) {
    XTaskQueueCloseHandle(q)
}
extern "system" fn m_submit(
    _: This,
    q: *const Queue,
    port: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, 0, context, callback)
}
extern "system" fn m_submit_delayed(
    _: This,
    q: *const Queue,
    port: u32,
    delay: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, delay, context, callback)
}
extern "system" fn m_terminate(
    _: This,
    q: *const Queue,
    wait: u8,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    XTaskQueueTerminate(q, wait != 0, context, callback)
}
extern "system" fn m_register_monitor(
    _: This,
    q: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    XTaskQueueRegisterMonitor(q, context, callback, token)
}
extern "system" fn m_unregister_monitor(_: This, q: *const Queue, token: u64) {
    XTaskQueueUnregisterMonitor(q, token)
}
extern "system" fn m_get_process_queue(_: This, out: *mut *const Queue) -> bool {
    XTaskQueueGetCurrentProcessTaskQueue(out)
}
extern "system" fn m_set_process_queue(_: This, q: *const Queue) {
    XTaskQueueSetCurrentProcessTaskQueue(q)
}
extern "system" fn m_check_thread(_: This) {}

static VTABLE: Methods<31> = Methods([
    missing::<0> as *const (),         // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    m_get_status as *const (),         // 0x18
    m_get_result_size as *const (),    // 0x20
    m_cancel as *const (),             // 0x28
    m_run as *const (),                // 0x30
    m_begin as *const (),              // 0x38
    missing::<8> as *const (),         // 0x40
    m_schedule as *const (),           // 0x48
    m_complete as *const (),           // 0x50
    m_get_result as *const (),         // 0x58
    m_create as *const (),             // 0x60
    m_create_composite as *const (),   // 0x68
    m_get_port as *const (),           // 0x70
    m_duplicate as *const (),          // 0x78
    m_dispatch as *const (),           // 0x80
    m_close as *const (),              // 0x88
    m_submit as *const (),             // 0x90
    m_submit_delayed as *const (),     // 0x98
    missing::<20> as *const (),        // 0xa0 register a wait handle
    missing::<21> as *const (),        // 0xa8 unregister it
    m_terminate as *const (),          // 0xb0
    m_register_monitor as *const (),   // 0xb8
    m_unregister_monitor as *const (), // 0xc0
    m_get_process_queue as *const (),  // 0xc8
    m_set_process_queue as *const (),  // 0xd0
    missing::<27> as *const (),        // 0xd8 thread time-sensitivity
    missing::<28> as *const (),        // 0xe0
    m_check_thread as *const (),       // 0xe8
    missing::<30> as *const (),        // 0xf0
]);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn slot<F: Copy>(offset: usize) -> F {
        crate::modules::xgameruntime::method(&OBJECT, offset)
    }

    static RAN: AtomicU32 = AtomicU32::new(0);
    extern "system" fn count(context: *mut c_void, canceled: bool) {
        RAN.fetch_add(
            if canceled { 100 } else { context as u32 },
            Ordering::SeqCst,
        );
    }

    #[test]
    fn manual_ports_run_callbacks_when_dispatched() {
        type Create = extern "system" fn(This, u32, u32, *mut *const Queue) -> HRESULT;
        type Submit = extern "system" fn(This, *const Queue, u32, *mut c_void, Callback) -> HRESULT;
        type Dispatch = extern "system" fn(This, *const Queue, u32, u32) -> bool;
        type Close = extern "system" fn(This, *const Queue);
        let this: This = &OBJECT;
        let mut q = std::ptr::null();
        assert_eq!(slot::<Create>(0x60)(this, 0, 0, &mut q), S_OK);
        assert_eq!(
            slot::<Submit>(0x90)(this, q, COMPLETION, 5 as *mut c_void, count),
            S_OK
        );
        assert_eq!(RAN.load(Ordering::SeqCst), 0, "manual: nothing runs yet");
        assert!(
            !slot::<Dispatch>(0x80)(this, q, WORK, 0),
            "work port is empty"
        );
        assert!(slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        assert_eq!(RAN.load(Ordering::SeqCst), 5);
        assert!(!slot::<Dispatch>(0x80)(this, q, COMPLETION, 0));
        slot::<Close>(0x88)(this, q);
    }

    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                XAsyncComplete(data.block, S_OK, 8);
                S_OK
            }
            OP_GET_RESULT => {
                // SAFETY: at least 8 bytes, checked by the runtime.
                unsafe { data.buffer.cast::<u64>().write(data.context as u64) };
                S_OK
            }
            _ => S_OK,
        }
    }

    static COMPLETED: AtomicU32 = AtomicU32::new(0);
    extern "system" fn completed(_: *mut AsyncBlock) {
        COMPLETED.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn a_new_block_where_a_result_was_left_begins_a_call() {
        static CLEANED: AtomicU32 = AtomicU32::new(0);
        extern "system" fn left(op: u32, data: *const ProviderData) -> HRESULT {
            match op {
                // SAFETY: the runtime passes valid provider data.
                OP_BEGIN => XAsyncComplete(unsafe { (*data).block }, S_OK, 1),
                OP_CLEANUP => drop(CLEANED.fetch_add(1, Ordering::SeqCst)),
                _ => {}
            }
            S_OK
        }
        extern "system" fn idle(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }
        let fresh = || AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let (none, identity) = (std::ptr::null_mut(), 0x1e as *const c_void);
        let begin = |block: &mut AsyncBlock, provider: Provider| {
            XAsyncBegin(block, none, identity, std::ptr::null(), Some(provider))
        };

        let mut block = fresh();
        assert_eq!(begin(&mut block, left), S_OK);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 0);

        block = fresh();
        assert_eq!(finished_with(&mut block, identity, Ok(vec![9])), S_OK);
        assert_eq!(CLEANED.load(Ordering::SeqCst), 1, "the call left behind");
        let mut value = 0u8;
        assert_eq!(result(&mut block, identity, &mut value), S_OK);
        assert_eq!(value, 9);
        assert!(active_call(&mut block).is_none());

        let mut block = fresh();
        assert_eq!(begin(&mut block, idle), S_OK);
        block = fresh();
        assert_eq!(begin(&mut block, left), E_INVALIDARG);
        XAsyncComplete(&mut block, E_ABORT, 0);
        assert!(active_call(&mut block).is_none());
    }

    #[test]
    fn async_calls_complete_and_return_results() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: Some(completed),
            internal: [0; 4],
        };
        let identity = 0x1d as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                42 as *mut c_void,
                identity,
                std::ptr::null(),
                Some(provider)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), S_OK);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
        assert_eq!(size, 8);
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 0, "completion is manual");
        assert!(XTaskQueueDispatch(q, COMPLETION, INFINITE));
        assert_eq!(COMPLETED.load(Ordering::SeqCst), 1);

        let mut value = 0u64;
        let mut small = 0u32;
        let out = (&mut small as *mut u32).cast();
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 4, out, std::ptr::null_mut()),
            E_NOT_SUFFICIENT_BUFFER
        );
        let out = (&mut value as *mut u64).cast();
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(&mut block, identity, 8, out, &mut used),
            S_OK
        );
        assert_eq!((value, used), (42, 8));
        assert!(active_call(&mut block).is_none(), "the call ends with its result");
        XTaskQueueCloseHandle(q);
    }

    #[derive(Default)]
    struct Reuse {
        completions: AtomicU32,
        next_begun: AtomicBool,
        next_worked: AtomicBool,
    }

    fn reused_block(queue: *const Queue, reuse: &Reuse) -> AsyncBlock {
        AsyncBlock {
            queue,
            context: std::ptr::from_ref(reuse).cast_mut().cast(),
            callback: Some(begin_next),
            internal: [0; 4],
        }
    }

    fn begin(block: *mut AsyncBlock, context: *mut c_void, provider: Provider) -> HRESULT {
        let none = std::ptr::null();
        XAsyncBegin(block, context, none, none.cast(), Some(provider))
    }

    extern "system" fn begin_next(block: *mut AsyncBlock) {
        // SAFETY: the block is from `reused_block`, its `Reuse` still alive.
        let context = unsafe { (*block).context };
        // SAFETY: as above.
        let reuse = unsafe { &*context.cast::<Reuse>() };
        if reuse.completions.fetch_add(1, Ordering::SeqCst) == 0 {
            let hr = begin(block, context, next_call);
            reuse.next_begun.store(hr == S_OK, Ordering::SeqCst);
        }
    }

    extern "system" fn next_call(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; its context is
        // the test's `Reuse`.
        let reuse = unsafe { &*(*data).context.cast::<Reuse>() };
        if op == OP_DO_WORK {
            reuse.next_worked.store(true, Ordering::SeqCst);
            return E_PENDING;
        }
        S_OK
    }

    extern "system" fn ends_itself(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let block = unsafe { (*data).block };
        match op {
            OP_DO_WORK => XAsyncComplete(block, S_OK, 0),
            OP_CANCEL => XAsyncComplete(block, E_ABORT, 0),
            _ => {}
        }
        S_OK
    }

    #[test]
    fn a_finished_calls_work_result_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_canceled_call_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 3, &mut q), S_OK);
        let reuse = Reuse::default();
        let mut block = reused_block(q, &reuse);
        assert_eq!(begin(&mut block, std::ptr::null_mut(), ends_itself), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        XAsyncCancel(&mut block);
        assert!(reuse.next_begun.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert!(!reuse.next_worked.load(Ordering::SeqCst));
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        assert_eq!(reuse.completions.load(Ordering::SeqCst), 1);

        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_canceled_pending_call_leaves_the_next_call_alone() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x78 as *const c_void;
        thread_local! {
            static HELD_TO_EXIT: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
        }
        let (go, first) = std::sync::mpsc::channel::<()>();
        let (alive, exited) = std::sync::mpsc::channel::<()>();
        let work = move || {
            // Dropped as this thread exits, after it has tried to complete its canceled call.
            HELD_TO_EXIT.set(Some(alive));
            let _ = first.recv();
            Ok(vec![1, 2, 3, 4])
        };
        assert_eq!(pending_with(&mut block, identity, work), S_OK);
        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        let (stop, second) = std::sync::mpsc::channel::<()>();
        let work = move || {
            let _ = second.recv();
            Err(E_ABORT)
        };
        assert_eq!(pending_with(&mut block, identity, work), S_OK);
        go.send(()).unwrap();
        assert_eq!(
            exited.recv_timeout(Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "the first work's thread never ended"
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), E_PENDING);
        XAsyncCancel(&mut block);
        assert_eq!(XAsyncGetStatus(&mut block, false), E_ABORT);
        stop.send(()).unwrap();
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn a_nonnegative_completion_still_returns_its_payload() {
        const S_FALSE: HRESULT = 1;
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => XAsyncSchedule(data.block, 0),
                OP_DO_WORK => {
                    XAsyncComplete(data.block, S_FALSE, 8);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the caller checked eight bytes.
                    unsafe { data.buffer.cast::<u64>().write(0x1234) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x77 as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                std::ptr::null_mut(),
                identity,
                std::ptr::null(),
                Some(provider)
            ),
            S_OK
        );
        assert!(XTaskQueueDispatch(q, WORK, 0));
        assert_eq!(XAsyncGetStatus(&mut block, false), S_FALSE);
        let mut size = 0;
        assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_FALSE);
        assert_eq!(size, 8);
        let mut value = 0u64;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(
                &mut block,
                identity,
                8,
                (&mut value as *mut u64).cast(),
                &mut used
            ),
            S_OK
        );
        assert_eq!((value, used), (0x1234, 8));
        assert!(
            active_call(&raw mut block).is_none(),
            "the call ends with its result"
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn canceling_a_completed_call_leaves_it_alone() {
        static CANCELS: AtomicU32 = AtomicU32::new(0);
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: the runtime passes valid provider data.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => {
                    XAsyncComplete(data.block, S_OK, 1);
                    S_OK
                }
                OP_CANCEL => {
                    CANCELS.fetch_add(1, Ordering::SeqCst);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: the runtime checked one byte.
                    unsafe { data.buffer.cast::<u8>().write(0x5a) };
                    S_OK
                }
                _ => S_OK,
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        let identity = 0x78 as *const c_void;
        assert_eq!(
            XAsyncBegin(
                &mut block,
                std::ptr::null_mut(),
                identity,
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        XAsyncCancel(&mut block);
        assert_eq!(CANCELS.load(Ordering::SeqCst), 0);
        assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
        let mut byte = 0u8;
        let mut used = 0;
        assert_eq!(
            XAsyncGetResult(
                &mut block,
                identity,
                1,
                (&mut byte as *mut u8).cast(),
                &mut used,
            ),
            S_OK
        );
        assert_eq!((byte, used), (0x5a, 1));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn run_returns_the_work_result() {
        extern "system" fn work(_: *mut AsyncBlock) -> HRESULT {
            E_ABORT
        }
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(
            slot::<extern "system" fn(This, *mut AsyncBlock, Option<Work>) -> HRESULT>(0x30)(
                &OBJECT,
                &mut block,
                Some(work)
            ),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut block, true), E_ABORT);
    }

    #[test]
    fn pool_callbacks_may_wait_for_each_other() {
        static SECOND: Flag = Flag::new();
        static FIRST: Flag = Flag::new();
        extern "system" fn waits(_: *mut c_void, _: bool) {
            if SECOND.wait() {
                FIRST.raise();
            }
        }
        extern "system" fn releases(_: *mut c_void, _: bool) {
            SECOND.raise();
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(waits)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(releases)),
            S_OK
        );
        assert!(FIRST.wait(), "the first callback never saw the second run");
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_ends_a_waiting_dispatch() {
        extern "system" fn ran(context: *mut c_void, _: bool) {
            // SAFETY: the context is the test's sender, which outlives the callbacks it waits for.
            let _ = unsafe { &*context.cast::<std::sync::mpsc::Sender<()>>() }.send(());
        }
        let (sender, runs) = std::sync::mpsc::channel::<()>();
        fn dispatcher(queue: *const Queue) -> std::sync::mpsc::Receiver<()> {
            let (done, ended) = std::sync::mpsc::channel();
            let queue = queue as usize;
            std::thread::spawn(move || {
                while XTaskQueueDispatch(queue as *const Queue, WORK, INFINITE) {}
                let _ = done.send(());
            });
            ended
        }
        let run_one = |queue, nth| {
            let context = (&raw const sender).cast_mut().cast();
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(queue, WORK, 0, context, Some(ran)),
                S_OK
            );
            assert!(runs.recv_timeout(Duration::from_secs(5)).is_ok(), "callback {nth} did not run");
        };
        let (long, short) = (Duration::from_secs(5), Duration::from_millis(200));
        let none = std::ptr::null_mut();

        let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(a, COMPLETION, &mut completion), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut b), S_OK);

        let ended = dispatcher(a);
        run_one(a, 1);
        assert_eq!(XTaskQueueTerminate(b, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(short).is_err(),
            "ended with another queue"
        );
        run_one(a, 2);
        assert_eq!(XTaskQueueTerminate(a, false, none, None), S_OK);
        assert!(
            ended.recv_timeout(long).is_ok(),
            "still waiting on a terminated queue"
        );
        assert!(!XTaskQueueDispatch(a, WORK, INFINITE));
        XTaskQueueCloseHandle(a);
        XTaskQueueCloseHandle(b);
    }

    #[test]
    fn terminate_cancels_what_is_queued() {
        static TERMINATED: AtomicBool = AtomicBool::new(false);
        extern "system" fn terminated(_: *mut c_void) {
            TERMINATED.store(true, Ordering::SeqCst);
        }
        extern "system" fn note(context: *mut c_void, canceled: bool) {
            // SAFETY: the test passes a pointer to its flag.
            unsafe { *context.cast::<bool>() = canceled };
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut canceled = false;
        let flag = (&mut canceled as *mut bool).cast();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
            S_OK
        );
        assert_eq!(
            XTaskQueueTerminate(q, true, std::ptr::null_mut(), Some(terminated)),
            S_OK
        );
        assert!(canceled && TERMINATED.load(Ordering::SeqCst));
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, flag, Some(note)),
            E_ABORT
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminating_composite_preserves_parent_port_tasks() {
        static A_CANCELED: AtomicBool = AtomicBool::new(true);
        static B_CANCELED: AtomicBool = AtomicBool::new(false);
        extern "system" fn record(context: *mut c_void, canceled: bool) {
            // SAFETY: the test passes a pointer to an AtomicBool.
            unsafe { &*context.cast::<AtomicBool>() }.store(canceled, Ordering::SeqCst);
        }

        let (mut a, mut b) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut a), S_OK);
        let mut work = std::ptr::null();
        assert_eq!(XTaskQueueGetPort(a, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueCreateComposite(work, work, &mut b), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                a,
                WORK,
                0,
                (&A_CANCELED as *const AtomicBool).cast_mut().cast(),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                b,
                WORK,
                0,
                (&B_CANCELED as *const AtomicBool).cast_mut().cast(),
                Some(record)
            ),
            S_OK
        );

        assert_eq!(
            XTaskQueueTerminate(b, true, std::ptr::null_mut(), None),
            S_OK
        );
        assert!(B_CANCELED.load(Ordering::SeqCst));
        assert!(XTaskQueueDispatch(a, WORK, 0));
        assert!(!A_CANCELED.load(Ordering::SeqCst));
        XTaskQueueCloseHandle(b);
        XTaskQueueCloseHandle(a);
    }

    #[test]
    fn terminate_wait_from_callback_waits_for_sibling_callback() {
        static CALLER_ENTERED: Flag = Flag::new();
        static SIBLING_ENTERED: Flag = Flag::new();
        static TERMINATION_RETURNED: Flag = Flag::new();
        static TERMINATION_CALLBACK: AtomicBool = AtomicBool::new(false);
        static RELEASE_SIBLING: Flag = Flag::new();
        extern "system" fn caller(context: *mut c_void, _: bool) {
            CALLER_ENTERED.raise();
            let result = XTaskQueueTerminate(
                context.cast(),
                true,
                std::ptr::null_mut(),
                Some(on_terminated),
            );
            assert_eq!(result, S_OK);
            assert!(TERMINATION_CALLBACK.load(Ordering::SeqCst));
            TERMINATION_RETURNED.raise();
        }
        extern "system" fn sibling(_: *mut c_void, _: bool) {
            SIBLING_ENTERED.raise();
            RELEASE_SIBLING.wait();
        }
        extern "system" fn on_terminated(_: *mut c_void) {
            TERMINATION_CALLBACK.store(true, Ordering::SeqCst);
        }

        let (mut q, none) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let q_addr = q as usize;
        // The sibling first: `caller` terminates the queue, so a submit after it
        // can find the queue terminating already and get `E_ABORT`.
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, none, Some(sibling)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, q_addr as *mut c_void, Some(caller)),
            S_OK
        );
        assert!(CALLER_ENTERED.wait());
        assert!(SIBLING_ENTERED.wait());
        assert!(!TERMINATION_RETURNED.within(Duration::from_millis(50)));
        assert!(!TERMINATION_CALLBACK.load(Ordering::SeqCst));
        RELEASE_SIBLING.raise();
        assert!(TERMINATION_RETURNED.wait());
        assert!(TERMINATION_CALLBACK.load(Ordering::SeqCst));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_cancels_delayed_callbacks() {
        static EVENTS: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        extern "system" fn delayed(_: *mut c_void, canceled: bool) {
            lock(&EVENTS).push(if canceled { "canceled" } else { "ran" });
        }
        extern "system" fn terminated(_: *mut c_void) {
            lock(&EVENTS).push("terminated");
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let none = std::ptr::null_mut();
        let hr = XTaskQueueSubmitDelayedCallback(q, WORK, 60_000, none, Some(delayed));
        assert_eq!(hr, S_OK);
        assert_eq!(XTaskQueueTerminate(q, true, none, Some(terminated)), S_OK);
        assert_eq!(*lock(&EVENTS), ["canceled", "terminated"]);
        let armed = queue(q).unwrap();
        assert!(lock(&armed.delayed).is_empty(), "a canceled callback can still be delivered");
        assert_eq!(TimerWheel::pending_for(&armed), 0, "its timer is still armed");
        drop(armed);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_without_wait_defers_callback_until_pool_work_finishes() {
        use std::sync::mpsc;
        static ENTERED: Flag = Flag::new();
        static RELEASE: Flag = Flag::new();
        static TERMINATED: Flag = Flag::new();
        extern "system" fn blocked(_: *mut c_void, canceled: bool) {
            assert!(!canceled);
            ENTERED.raise();
            RELEASE.wait();
        }
        extern "system" fn terminated(_: *mut c_void) {
            TERMINATED.raise();
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(blocked)),
            S_OK
        );
        assert!(ENTERED.wait(), "pool callback did not start");
        let (done_tx, done_rx) = mpsc::channel();
        let q_addr = q as usize;
        std::thread::spawn(move || {
            let result = XTaskQueueTerminate(
                q_addr as *const Queue,
                false,
                std::ptr::null_mut(),
                Some(terminated),
            );
            let _ = done_tx.send(result);
        });
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap(), S_OK);
        assert!(!TERMINATED.is_up());
        RELEASE.raise();
        assert!(TERMINATED.wait());
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_with_wait_waits_for_pool_work_and_callback() {
        use std::sync::mpsc;
        static ENTERED: Flag = Flag::new();
        static RELEASE: Flag = Flag::new();
        static TERMINATED: Flag = Flag::new();
        extern "system" fn blocked(_: *mut c_void, canceled: bool) {
            assert!(!canceled);
            ENTERED.raise();
            RELEASE.wait();
        }
        extern "system" fn terminated(_: *mut c_void) {
            TERMINATED.raise();
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(blocked)),
            S_OK
        );
        assert!(ENTERED.wait(), "pool callback did not start");
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let q_addr = q as usize;
        std::thread::spawn(move || {
            let _ = started_tx.send(());
            let result = XTaskQueueTerminate(
                q_addr as *const Queue,
                true,
                std::ptr::null_mut(),
                Some(terminated),
            );
            let _ = done_tx.send(result);
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert!(!TERMINATED.is_up());
        RELEASE.raise();
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap(), S_OK);
        assert!(TERMINATED.is_up());
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_cancels_pool_tasks_that_have_not_started() {
        static CANCELED: AtomicBool = AtomicBool::new(false);
        static TERMINATED: AtomicBool = AtomicBool::new(false);
        extern "system" fn queued(context: *mut c_void, canceled: bool) {
            // SAFETY: test passes a pointer to its atomic flag.
            unsafe { &*context.cast::<AtomicBool>() }.store(canceled, Ordering::SeqCst);
        }
        extern "system" fn terminated(_: *mut c_void) {
            TERMINATED.store(true, Ordering::SeqCst);
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        let queue = queue(q).unwrap();
        let task = Task::new((&CANCELED as *const AtomicBool).cast_mut().cast(), queued);
        let task = queue.lifecycle.accept(task).expect("queue is open");
        lock(&POOL.state).0.push_back(task);

        assert_eq!(
            XTaskQueueTerminate(q, true, std::ptr::null_mut(), Some(terminated)),
            S_OK
        );
        assert!(CANCELED.load(Ordering::SeqCst));
        assert!(TERMINATED.load(Ordering::SeqCst));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn async_block_inline_state_reuses_cleanly_without_leaks() {
        static CLEANUPS: AtomicU32 = AtomicU32::new(0);
        extern "system" fn payload_provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: runtime passes valid provider data; context holds a u32 payload value.
            let data = unsafe { &*data };
            match op {
                OP_BEGIN => {
                    XAsyncComplete(data.block, S_OK, 4);
                    S_OK
                }
                OP_GET_RESULT => {
                    // SAFETY: runtime checked buffer >= 4 bytes.
                    unsafe { data.buffer.cast::<u32>().write(data.context as u32) };
                    S_OK
                }
                OP_CLEANUP => {
                    CLEANUPS.fetch_add(1, Ordering::SeqCst);
                    S_OK
                }
                _ => S_OK,
            }
        }

        let identity = 0x99 as *const c_void;
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };

        let mut expected_cleanups = 0u32;
        for round in 0..6u32 {
            assert_eq!(
                XAsyncBegin(
                    &mut block,
                    (0x100 + round) as *mut c_void,
                    identity,
                    std::ptr::null(),
                    Some(payload_provider),
                ),
                S_OK
            );
            let id = inline_call_id(&mut block).expect("active inline tag");
            assert_ne!(id, 0);
            assert_eq!(
                block.internal[3],
                block_cookie(&raw const block as usize, id)
            );

            assert_eq!(
                XAsyncBegin(
                    &mut block,
                    std::ptr::null_mut(),
                    identity,
                    std::ptr::null(),
                    Some(payload_provider),
                ),
                E_INVALIDARG
            );

            match round % 3 {
                0 => {
                    let mut out = 0u32;
                    let mut used = 0usize;
                    assert_eq!(
                        XAsyncGetResult(
                            &mut block,
                            identity,
                            4,
                            (&mut out as *mut u32).cast(),
                            &mut used,
                        ),
                        S_OK
                    );
                    assert_eq!((out, used), (0x100 + round, 4));
                    expected_cleanups += 1;
                    assert_eq!(CLEANUPS.load(Ordering::SeqCst), expected_cleanups);
                    assert_eq!(inline_call_id(&mut block), None);
                    assert_eq!(XAsyncGetStatus(&mut block, false), S_OK);
                    let mut size = 0usize;
                    assert_eq!(XAsyncGetResultSize(&mut block, &mut size), S_OK);
                    assert_eq!(size, 4);
                    assert_eq!(
                        XAsyncGetResult(
                            &mut block,
                            identity,
                            4,
                            (&mut out as *mut u32).cast(),
                            &mut used,
                        ),
                        E_ILLEGAL_METHOD_CALL
                    );
                }
                1 => {
                    block.internal = [0; 4];
                    expected_cleanups += 1;
                }
                _ => {
                    block.internal = [0xDEAD, 0xBEEF, 0xCAFE, 0xBABE];
                    expected_cleanups += 1;
                }
            }
        }
        assert_eq!(finished(&mut block, identity, S_OK), S_OK);
        assert_eq!(CLEANUPS.load(Ordering::SeqCst), expected_cleanups);
        assert!(active_call(&mut block).is_none());
    }

    #[test]
    fn timer_wheel_orders_delayed_callbacks_and_wakes_early_for_shorter_deadlines() {
        static ORDER: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        extern "system" fn record(ctx: *mut c_void, canceled: bool) {
            if !canceled {
                lock(&ORDER).push(ctx as usize as u32);
            }
        }

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        lock(&ORDER).clear();

        let started = Instant::now();
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                5000,
                std::ptr::without_provenance_mut(999),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                90,
                std::ptr::without_provenance_mut(3),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                20,
                std::ptr::without_provenance_mut(1),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                55,
                std::ptr::without_provenance_mut(2),
                Some(record)
            ),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                20,
                std::ptr::without_provenance_mut(11),
                Some(record)
            ),
            S_OK
        );

        for _ in 0..4 {
            assert!(
                XTaskQueueDispatch(q, WORK, 2000),
                "delayed callback did not arrive on time"
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timer wheel should wake early instead of waiting for the 5s timer"
        );
        assert_eq!(*lock(&ORDER), [1, 11, 2, 3]);

        let arc_q = queue(q).unwrap();
        assert_eq!(TimerWheel::pending_for(&arc_q), 1);
        assert_eq!(
            XTaskQueueTerminate(q, true, std::ptr::null_mut(), None),
            S_OK
        );
        assert_eq!(
            TimerWheel::pending_for(&arc_q),
            0,
            "terminated queue timers must be purged from the timer wheel"
        );
        drop(arc_q);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn timer_wheel_termination_cancels_only_target_queue() {
        static A_CANCELED: AtomicU32 = AtomicU32::new(0);
        static B_RAN: AtomicU32 = AtomicU32::new(0);
        extern "system" fn on_a(_: *mut c_void, canceled: bool) {
            if canceled {
                A_CANCELED.fetch_add(1, Ordering::SeqCst);
            }
        }
        extern "system" fn on_b(_: *mut c_void, canceled: bool) {
            if !canceled {
                B_RAN.fetch_add(1, Ordering::SeqCst);
            }
        }

        let (mut qa, mut qb) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueCreate(0, 0, &mut qa), S_OK);
        assert_eq!(XTaskQueueCreate(0, 0, &mut qb), S_OK);
        let none = std::ptr::null_mut();

        assert_eq!(
            XTaskQueueSubmitDelayedCallback(qa, WORK, 4000, none, Some(on_a)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(qb, WORK, 30, none, Some(on_b)),
            S_OK
        );

        assert_eq!(XTaskQueueTerminate(qa, true, none, None), S_OK);
        assert_eq!(A_CANCELED.load(Ordering::SeqCst), 1);
        assert!(XTaskQueueDispatch(qb, WORK, 2000));
        assert_eq!(B_RAN.load(Ordering::SeqCst), 1);

        XTaskQueueCloseHandle(qa);
        XTaskQueueCloseHandle(qb);
    }

    #[test]
    fn get_status_wait_during_auto_release_cleanup_never_returns_pending() {
        use std::sync::Barrier;

        struct Sync {
            in_cleanup: Barrier,
            release_cleanup: Barrier,
            cleanups: AtomicU32,
        }

        extern "system" fn slow_cleanup_provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: runtime passes valid provider data; context points to `Sync`.
            let data = unsafe { &*data };
            // SAFETY: the context is `Arc::as_ptr(&sync)`, which the test holds until it ends.
            let sync = unsafe { &*data.context.cast::<Sync>() };
            if op == OP_CLEANUP {
                sync.cleanups.fetch_add(1, Ordering::SeqCst);
                sync.in_cleanup.wait();
                sync.release_cleanup.wait();
            }
            S_OK
        }

        let sync = Arc::new(Sync {
            in_cleanup: Barrier::new(2),
            release_cleanup: Barrier::new(2),
            cleanups: AtomicU32::new(0),
        });
        let mut block = Box::new(AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });
        assert_eq!(
            XAsyncBegin(
                block.as_mut(),
                Arc::as_ptr(&sync).cast_mut().cast(),
                std::ptr::null(),
                std::ptr::null(),
                Some(slow_cleanup_provider),
            ),
            S_OK
        );

        let block_addr = block.as_mut() as *mut AsyncBlock as usize;
        let completer = std::thread::spawn(move || {
            XAsyncComplete(block_addr as *mut AsyncBlock, S_OK, 0);
        });

        sync.in_cleanup.wait();

        let call = lock(&ACTIVE).get(&block_addr).cloned().expect("still active during cleanup");
        let held = Arc::strong_count(&call);
        let waiter = std::thread::spawn(move || XAsyncGetStatus(block_addr as *mut AsyncBlock, true));
        // The waiter's clone of the call is the last thing it takes before it blocks.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&call) == held {
            assert!(Instant::now() < deadline, "the waiter never reached the call");
            std::thread::yield_now();
        }
        sync.release_cleanup.wait();

        completer.join().unwrap();
        let waited_hr = waiter.join().unwrap();
        assert_eq!(
            waited_hr, S_OK,
            "XAsyncGetStatus(wait=true) during OP_CLEANUP must block and return S_OK, never E_PENDING"
        );
        assert_eq!(sync.cleanups.load(Ordering::SeqCst), 1);
        assert!(active_call(block.as_mut()).is_none());
    }

    #[test]
    fn timer_wheel_concurrent_schedule_and_terminate_leaves_no_stranded_entries() {
        use std::sync::Barrier;

        extern "system" fn noop(_: *mut c_void, _: bool) {}

        for _ in 0..32 {
            let mut q = std::ptr::null();
            assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
            let arc_q = queue(q).unwrap();
            let q_addr = q as usize;
            let barrier = Arc::new(Barrier::new(2));

            let b1 = barrier.clone();
            let submitter = std::thread::spawn(move || {
                b1.wait();
                for _ in 0..16 {
                    let _ = XTaskQueueSubmitDelayedCallback(
                        q_addr as *const Queue,
                        WORK,
                        10_000,
                        std::ptr::null_mut(),
                        Some(noop),
                    );
                }
            });

            let b2 = barrier.clone();
            let terminator = std::thread::spawn(move || {
                b2.wait();
                std::thread::yield_now();
                assert_eq!(
                    XTaskQueueTerminate(q_addr as *const Queue, true, std::ptr::null_mut(), None),
                    S_OK
                );
            });

            submitter.join().unwrap();
            terminator.join().unwrap();
            assert_eq!(
                TimerWheel::pending_for(&arc_q),
                0,
                "no dead TimerEntry may remain stranded after XTaskQueueTerminate"
            );
            drop(arc_q);
            XTaskQueueCloseHandle(q);
        }
    }

    /// A one-way signal, waited for with a bound so a lost wake fails instead of hanging.
    struct Flag(Mutex<bool>, Condvar);

    impl Flag {
        const fn new() -> Self {
            Flag(Mutex::new(false), Condvar::new())
        }

        fn raise(&self) {
            *lock(&self.0) = true;
            self.1.notify_all();
        }

        fn is_up(&self) -> bool {
            *lock(&self.0)
        }

        fn within(&self, timeout: Duration) -> bool {
            *self.1.wait_timeout_while(lock(&self.0), timeout, |up| !*up).unwrap_or_else(|e| e.into_inner()).0
        }

        fn wait(&self) -> bool {
            self.within(Duration::from_secs(5))
        }
    }

    /// `XAsyncGetStatus(wait)` with a bound.
    fn status_when_done(block: *mut AsyncBlock) -> HRESULT {
        let (done, status) = std::sync::mpsc::channel();
        let block = block as usize;
        std::thread::spawn(move || {
            let _ = done.send(XAsyncGetStatus(block as *mut AsyncBlock, true));
        });
        status.recv_timeout(Duration::from_secs(5)).expect("the call never completed")
    }

    #[test]
    fn delayed_async_work_after_the_last_close_completes_on_the_completion_port() {
        static ROUTINE: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
        extern "system" fn routine(_: *mut AsyncBlock) {
            *lock(&ROUTINE) = Some(std::thread::current().id());
        }
        /// Begins without scheduling; its work's `S_OK` completes the call.
        extern "system" fn later(_: u32, _: *const ProviderData) -> HRESULT {
            S_OK
        }
        // Work runs where it is delivered; completions wait for a dispatch.
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 0, &mut q), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(q, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(q, COMPLETION, &mut completion), S_OK);
        let mut q2 = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut q2), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: Some(routine),
            internal: [0; 4],
        };
        let identity = 0x1f as *const c_void;
        let none = std::ptr::null_mut();
        assert_eq!(XAsyncBegin(&mut block, none, identity, std::ptr::null(), Some(later)), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 30), S_OK);
        XTaskQueueCloseHandle(q);
        let at = &raw mut block;
        assert_eq!(status_when_done(at), S_OK);
        assert_eq!(*lock(&ROUTINE), None, "the completion waits for its port");
        assert!(XTaskQueueDispatch(q2, COMPLETION, 2000));
        assert_eq!(*lock(&ROUTINE), Some(std::thread::current().id()));
        XTaskQueueCloseHandle(q2);
    }

    #[test]
    fn a_monitor_can_use_its_queue_after_the_last_close() {
        static RAN: AtomicU32 = AtomicU32::new(0);
        static DISPATCHED: Flag = Flag::new();
        static SWEPT: Flag = Flag::new();
        extern "system" fn swept(_: *mut c_void, _: bool) {
            SWEPT.raise();
        }
        extern "system" fn work(_: *mut c_void, canceled: bool) {
            assert!(!canceled);
            RAN.fetch_add(1, Ordering::SeqCst);
        }
        extern "system" fn monitor(_: *mut c_void, queue: *const Queue, port: u32) {
            if XTaskQueueDispatch(queue, port, 0) {
                DISPATCHED.raise();
            }
        }
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut token = 0;
        let none = std::ptr::null_mut();
        assert_eq!(XTaskQueueRegisterMonitor(q, none, Some(monitor), &mut token), S_OK);
        assert_eq!(XTaskQueueSubmitDelayedCallback(q, WORK, 30, none, Some(work)), S_OK);
        XTaskQueueCloseHandle(q);
        assert!(DISPATCHED.wait());
        assert_eq!(RAN.load(Ordering::SeqCst), 1);
        // One timer thread delivers in turn: once a later entry has run, it has let go of this queue.
        let mut later = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 3, &mut later), S_OK);
        assert_eq!(XTaskQueueSubmitDelayedCallback(later, WORK, 1, none, Some(swept)), S_OK);
        assert!(SWEPT.wait());
        assert!(queue(q).is_none(), "the closed handle is still accepted");
        XTaskQueueCloseHandle(later);
    }

    #[test]
    fn a_closed_queue_handle_is_refused_and_never_reused() {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        let mut port = std::ptr::null();
        assert_eq!(XTaskQueueGetPort(q, WORK, &mut port), S_OK);
        let mut composite = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(port, port, &mut composite), S_OK);
        XTaskQueueCloseHandle(q);
        assert!(!XTaskQueueDispatch(q, WORK, 0));
        let mut copy = std::ptr::null();
        assert_eq!(XTaskQueueDuplicateHandle(q, &mut copy), E_INVALIDARG);
        // The composite keeps the port.
        let mut again = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(port, port, &mut again), S_OK);
        XTaskQueueCloseHandle(again);
        XTaskQueueCloseHandle(composite);
        assert_eq!(XTaskQueueCreateComposite(port, port, &mut again), E_INVALIDARG);
        let mut next = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut next), S_OK);
        assert_ne!(next, q);
        assert!(queue(q).is_none());
        XTaskQueueCloseHandle(next);
    }

    #[test]
    fn a_completion_from_another_thread_after_the_last_close_goes_to_the_completion_port() {
        static ROUTINE: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
        extern "system" fn routine(_: *mut AsyncBlock) {
            *lock(&ROUTINE) = Some(std::thread::current().id());
        }
        static CLOSED: Flag = Flag::new();
        /// Its work completes the call after the last close, from a thread of its own.
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            if op == OP_DO_WORK {
                // SAFETY: the runtime passes valid provider data.
                let block = unsafe { (*data).block } as usize;
                std::thread::spawn(move || {
                    CLOSED.wait();
                    XAsyncComplete(block as *mut AsyncBlock, S_OK, 0);
                });
                return E_PENDING;
            }
            S_OK
        }
        // Work runs where it is delivered; completions wait for a dispatch.
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 0, &mut q), S_OK);
        let (mut work, mut completion) = (std::ptr::null(), std::ptr::null());
        assert_eq!(XTaskQueueGetPort(q, WORK, &mut work), S_OK);
        assert_eq!(XTaskQueueGetPort(q, COMPLETION, &mut completion), S_OK);
        let mut q2 = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(work, completion, &mut q2), S_OK);
        let mut block = AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: Some(routine),
            internal: [0; 4],
        };
        let identity = 0x2f as *const c_void;
        let none = std::ptr::null_mut();
        assert_eq!(XAsyncBegin(&mut block, none, identity, std::ptr::null(), Some(provider)), S_OK);
        assert_eq!(XAsyncSchedule(&mut block, 0), S_OK);
        XTaskQueueCloseHandle(q);
        let at = &raw mut block;
        CLOSED.raise();
        assert_eq!(status_when_done(at), S_OK);
        assert_eq!(*lock(&ROUTINE), None, "the completion waits for its port");
        assert!(XTaskQueueDispatch(q2, COMPLETION, 2000));
        assert_eq!(*lock(&ROUTINE), Some(std::thread::current().id()));
        XTaskQueueCloseHandle(q2);
    }
}
