//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out.
//!
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command; the order of results is the order of commands.
//!
//! The console decodes on its own hardware, beside the title's mixing
//! thread. We decode on a few threads of ours (`VICTORY_APU_THREADS`, 0 for
//! on the title's thread as each command is queued): a stream's commands run
//! in order, different streams at once. A result is still ready when the
//! title asks for it: dequeuing waits for a command still decoding, which by
//! then has mostly had the title's own queuing and mixing time to finish.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};

use opus_pure::OpusDecoder;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

/// An unnamed auto-reset event closed on drop, kept as a numeric handle so
/// worker threads can signal it safely.
struct Event(usize);

impl Event {
    fn create() -> Option<Self> {
        // SAFETY: plain unnamed auto-reset event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        (!handle.is_null()).then(|| Self(handle as usize))
    }

    fn handle(&self) -> HANDLE {
        self.0 as HANDLE
    }

    fn signal(&self) {
        // SAFETY: our live event handle.
        unsafe { SetEvent(self.handle()) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our event handle, closed once after all jobs finish.
        unsafe { CloseHandle(self.handle()) };
    }
}

const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds; only plain decoding is implemented.
const DECODE_OPUS: u32 = 1;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command option: signal the connection's event when the result is ready.
const SIGNAL: u32 = 1;
/// Connect options.
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub(crate) struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub(crate) struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub(crate) struct Connection {
    shared: Arc<Shared>,
    per_stream: u32,
    state: Mutex<State>,
}

/// What the decoding threads use: the connection's memory & event (kept alive
/// until every in-flight job and reference finishes), per-stream decoders, and
/// completion tracking.
struct Shared {
    /// 16-byte aligned connection memory addressed by the title; kept alive
    /// until the last job and connection reference drop.
    _memory: Vec<u128>,
    event: Option<Event>,
    options: u32,
    streams: Vec<Mutex<StreamState>>,
    /// Commands queued and not yet decoded, and its change.
    in_flight: Mutex<u32>,
    decoded: Condvar,
}

/// Every connection the title holds, by monotonic non-reused handle ID so
/// disconnected or foreign handles are refused rather than dereferenced.
static CONNECTIONS: Mutex<BTreeMap<usize, Arc<Connection>>> = Mutex::new(BTreeMap::new());

fn connection(handle: *mut Connection) -> Option<Arc<Connection>> {
    lock(&CONNECTIONS).get(&(handle as usize)).cloned()
}

#[derive(Default)]
struct StreamState {
    decoder: Option<OpusDecoder>,
    /// Commands of this stream queued so far, and the next to run: a
    /// stream's commands run in the order queued.
    queued: u64,
    next: u64,
}

/// A command's result, filled in when it is decoded.
struct Slot {
    result: Mutex<Option<ApuResult>>,
}

struct State {
    /// Results not yet dequeued, per stream.
    queued: Vec<u32>,
    results: VecDeque<Arc<Slot>>,
    commands: u32,
    dequeued: u32,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The work of one queued command.
#[derive(Clone, Copy)]
enum Work {
    Activate(u32),
    Deactivate,
    Reset,
    Notify,
    Process(Process),
}

struct Job {
    shared: Arc<Shared>,
    slot: Arc<Slot>,
    id: CommandId,
    order: u64,
    work: Work,
}

// SAFETY: a `Process` carries title addresses in its connection memory,
// which outlives the job (disconnecting waits for every job).
unsafe impl Send for Job {}

/// `VICTORY_APU_THREADS`: decoding threads, 0 for decoding on the title's
/// thread when a command is queued.
fn decode_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let default = std::thread::available_parallelism()
            .map_or(2, |n| n.get() / 4)
            .clamp(2, 4);
        let threads = std::env::var("VICTORY_APU_THREADS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default)
            .min(16);
        tracing::info!(threads, "audio decoder threads");
        threads
    })
}

/// The decoding threads' queue, started with the first command.
fn decode_queue() -> &'static Mutex<mpsc::Sender<Job>> {
    static QUEUE: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let (send, receive) = mpsc::channel::<Job>();
        let receive = Arc::new(Mutex::new(receive));
        for i in 0..decode_threads() {
            let receive = receive.clone();
            std::thread::Builder::new()
                .name(format!("victory audio decode {i}"))
                .spawn(move || {
                    #[cfg(windows)]
                    victory_gpu::cores::pin_background_worker("victory audio decode");
                    loop {
                        // FIFO across threads: a stream's earlier command is
                        // always taken before its later ones, so waiting for
                        // its turn below cannot wait on a job still queued.
                        let job = match lock(&receive).recv() {
                            Ok(job) => job,
                            Err(_) => return,
                        };
                        run(job);
                    }
                })
                .expect("audio decode thread");
        }
        Mutex::new(send)
    })
}

thread_local! {
    static PCM: std::cell::RefCell<Vec<f32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Decodes one command, in its stream's order, and completes its slot.
fn run(job: Job) {
    let shared = &job.shared;
    let stream = &shared.streams[job.id.stream as usize];
    let mut state = lock(stream);
    while state.next != job.order {
        drop(state);
        std::thread::yield_now();
        state = lock(stream);
    }
    let mut result = ApuResult {
        id: job.id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };
    match job.work {
        Work::Activate(channels) => {
            let stream = job.id.stream;
            tracing::debug!(stream, channels, "Opus stream activated");
            result.error = if state.decoder.is_some() {
                ALREADY_ACTIVE
            } else if !(1..=2).contains(&channels) {
                E_INVALIDARG
            } else {
                match OpusDecoder::new(48_000, channels as usize) {
                    Ok(d) => {
                        state.decoder = Some(d);
                        S_OK
                    }
                    Err(_) => E_INVALIDARG,
                }
            };
        }
        Work::Deactivate => state.decoder = None,
        Work::Reset => {
            if let Some(d) = &mut state.decoder {
                let _ = d.reset_state();
            }
        }
        Work::Notify => {}
        Work::Process(command) => match &mut state.decoder {
            Some(d) => process(d, shared.options, &command, &mut result),
            None => result.error = INVALID_STREAM,
        },
    }
    state.next += 1;
    drop(state);
    *lock(&job.slot.result) = Some(result);
    {
        let mut in_flight = lock(&shared.in_flight);
        *in_flight -= 1;
        shared.decoded.notify_all();
    }
    if job.id.options & SIGNAL != 0
        && let Some(event) = &shared.event
    {
        event.signal();
    }
}

/// Waits until a slot's command is decoded and takes its result.
fn wait(shared: &Shared, slot: &Slot) -> ApuResult {
    let mut in_flight = lock(&shared.in_flight);
    loop {
        if let Some(result) = *lock(&slot.result) {
            return result;
        }
        in_flight = shared
            .decoded
            .wait(in_flight)
            .unwrap_or_else(|e| e.into_inner());
    }
}

pub(crate) extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    if input.process != DECODE_OPUS {
        // shortcut: rate conversion (decode-convert, PCM convert) is not
        // implemented; add a resampler if a title connects for it.
        tracing::warn!(
            process = input.process,
            "audio decoder: processing kind not implemented"
        );
        return E_NOTIMPL;
    }
    if input.frames_per_output != 0 {
        return E_INVALIDARG;
    }
    let words = (input.memory as usize).div_ceil(size_of::<u128>());
    let mut memory = Vec::new();
    if memory.try_reserve_exact(words).is_err() {
        return E_OUTOFMEMORY;
    }
    memory.resize(words, 0u128);
    let event = if input.options & RESULT_EVENT != 0 {
        let Some(event) = Event::create() else {
            return E_OUTOFMEMORY;
        };
        Some(event)
    } else {
        None
    };
    let streams = input.streams as usize;
    tracing::info!(
        streams,
        memory = input.memory,
        options = input.options,
        "audio decoder connected"
    );
    let memory_at = memory.as_mut_ptr().cast();
    let result_event = event.as_ref().map_or(std::ptr::null_mut(), Event::handle);
    let connection = Arc::new(Connection {
        shared: Arc::new(Shared {
            _memory: memory,
            event,
            options: input.options,
            streams: (0..streams).map(|_| Mutex::default()).collect(),
            in_flight: Mutex::new(0),
            decoded: Condvar::new(),
        }),
        per_stream: input.commands_per_stream,
        state: Mutex::new(State {
            queued: vec![0; streams],
            results: VecDeque::with_capacity(streams.min(64)),
            commands: 0,
            dequeued: 0,
        }),
    });
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&CONNECTIONS).insert(id, connection);
    let at = std::ptr::without_provenance_mut::<Connection>(id);
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory_at,
            result_event,
        });
        handle.write(at);
    }
    S_OK
}

pub(crate) extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    let Some(connection) = lock(&CONNECTIONS).remove(&(handle as usize)) else {
        return E_INVALIDARG;
    };
    // Wait for every decoding thread job on this connection to finish writing
    // into connection memory and signaling the event before returning.
    let shared = &connection.shared;
    let mut in_flight = lock(&shared.in_flight);
    while *in_flight != 0 {
        in_flight = shared
            .decoded
            .wait(in_flight)
            .unwrap_or_else(|e| e.into_inner());
    }
    S_OK
}

pub(crate) extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if command.is_null() {
        return E_INVALIDARG;
    }
    let Some(connection) = connection(handle) else {
        return E_INVALIDARG;
    };
    // SAFETY: every command starts with an id.
    let id = unsafe { command.read_unaligned() };
    let mut state = lock(&connection.state);
    let stream = id.stream as usize;
    if stream >= state.queued.len() {
        return INVALID_STREAM;
    }
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    let work = match id.kind {
        // SAFETY: an activate command is this struct.
        ACTIVATE => Work::Activate(unsafe { command.cast::<Activate>().read_unaligned() }.channels),
        DEACTIVATE => Work::Deactivate,
        RESET => Work::Reset,
        NOTIFY => Work::Notify,
        // SAFETY: a process command is this struct.
        PROCESS => Work::Process(unsafe { command.cast::<Process>().read_unaligned() }),
        _ => return INVALID_COMMAND,
    };
    let shared = &connection.shared;
    let order = {
        let mut stream = lock(&shared.streams[stream]);
        stream.queued += 1;
        stream.queued - 1
    };
    let slot = Arc::new(Slot {
        result: Mutex::new(None),
    });
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    state.results.push_back(slot.clone());
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.commands) };
    }
    drop(state);
    *lock(&shared.in_flight) += 1;
    let job = Job {
        shared: shared.clone(),
        slot,
        id,
        order,
        work,
    };
    if decode_threads() == 0 {
        run(job);
    } else if let Err(mpsc::SendError(job)) = lock(decode_queue()).send(job) {
        run(job);
    }
    S_OK
}

/// Decodes one packet into the command's output buffer, keeping the frames
/// from `first_frame` on, at most `frame_count` of them.
fn process(decoder: &mut OpusDecoder, options: u32, command: &Process, result: &mut ApuResult) {
    let channels = decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    if input.is_null() || output.is_null() || input_length == 0 {
        result.error = E_INVALIDARG;
        return;
    }
    // SAFETY: the title's packet in its connection memory.
    let packet = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
    let pkt_frames = opus_pure::packet::samples(packet, 48_000).ok();
    let deinterleaved = options & DEINTERLEAVED_OUTPUT != 0 && channels == 2;

    #[cfg(target_endian = "little")]
    if let Some(pf) = pkt_frames {
        let req_bytes = pf * channels * 4;
        let in_start = input as usize;
        let in_end = in_start.saturating_add(input_length as usize);
        let out_start = output as usize;
        let out_end = out_start.saturating_add(req_bytes);
        let non_overlapping = out_end <= in_start || in_end <= out_start;
        if !deinterleaved
            && command.first_frame == 0
            && (command.frame_count as usize) >= pf
            && (output_length as usize) >= req_bytes
            && out_start.is_multiple_of(std::mem::align_of::<f32>())
            && non_overlapping
        {
            // SAFETY: `output` is non-null, 4-byte aligned, non-overlapping with `packet`,
            // and holds at least `pf * channels` f32s (`req_bytes <= output_length`).
            let out_f32 =
                unsafe { std::slice::from_raw_parts_mut(output.cast::<f32>(), pf * channels) };
            let decoded = match decoder.decode(packet, pf, out_f32) {
                Ok(n) => n,
                Err(_) => {
                    result.error = BAD_PACKET;
                    return;
                }
            };
            result.frames = decoded as u32;
            result.output_length = (decoded * channels * 4) as u32;
            return;
        }
    }

    let req_frames = pkt_frames.unwrap_or(MAX_FRAMES);
    let need = req_frames * channels;
    PCM.with(|pcm| {
        let mut pcm = pcm.borrow_mut();
        if pcm.len() < need {
            pcm.resize(need, 0.0);
        }
        write_pcm(
            decoder,
            channels,
            deinterleaved,
            req_frames,
            command,
            result,
            packet,
            &mut pcm[..need],
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn write_pcm(
    decoder: &mut OpusDecoder,
    channels: usize,
    deinterleaved: bool,
    req_frames: usize,
    command: &Process,
    result: &mut ApuResult,
    packet: &[u8],
    pcm: &mut [f32],
) {
    let (output, output_length) = (command.output, command.output_length);
    let decoded = match decoder.decode(packet, req_frames, pcm) {
        Ok(n) => n,
        Err(_) => {
            result.error = BAD_PACKET;
            return;
        }
    };
    let first = (command.first_frame as usize).min(decoded);
    let frames = (decoded - first)
        .min(command.frame_count as usize)
        .min(output_length as usize / (4 * channels));
    let kept = &pcm[first * channels..(first + frames) * channels];
    let bytes = frames * channels * 4;
    if bytes > 0 {
        if deinterleaved {
            // SAFETY: `output` is non-null and holds at least `bytes <= output_length` bytes;
            // writing raw bytes avoids requiring 4-byte alignment on the title's `*mut u8`.
            let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
            let (left, right) = out.split_at_mut(frames * 4);
            let (left, _) = left.as_chunks_mut::<4>();
            let (right, _) = right.as_chunks_mut::<4>();
            for (i, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
                left[i] = frame[0].to_le_bytes();
                right[i] = frame[1].to_le_bytes();
            }
        } else {
            #[cfg(target_endian = "little")]
            // SAFETY: `output` is non-null and holds at least `bytes <= output_length` bytes;
            // `kept` is in thread-local `PCM`, so it cannot overlap `output`.
            unsafe {
                std::ptr::copy_nonoverlapping(kept.as_ptr().cast::<u8>(), output, bytes);
            }
            #[cfg(not(target_endian = "little"))]
            {
                let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
                for (dst, &sample) in out.as_chunks_mut::<4>().0.iter_mut().zip(kept) {
                    *dst = sample.to_le_bytes();
                }
            }
        }
    }
    result.frames = frames as u32;
    result.output_length = bytes as u32;
}

pub(crate) extern "system" fn XApuDequeueResult(
    handle: *mut Connection,
    out: *mut ApuResult,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let Some(connection) = connection(handle) else {
        return E_INVALIDARG;
    };
    let mut state = lock(&connection.state);
    let Some(slot) = state.results.pop_front() else {
        return PENDING_RESULTS;
    };
    let result = wait(&connection.shared, &slot);
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

pub(crate) extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    let Some(connection) = connection(handle) else {
        return 0;
    };
    let state = lock(&connection.state);
    // Every queued result counts as ready, as when commands were decoded as
    // they were queued: wait for the ones still decoding.
    for slot in &state.results {
        wait(&connection.shared, slot);
    }
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    state.results.len() as u32
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            hle_export!(XApuConnect),
            hle_export!(XApuDisconnect),
            hle_export!(XApuEnqueueCommand),
            hle_export!(XApuDequeueResult),
            hle_export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId {
            kind,
            stream,
            sequence: 7,
            options: 0,
            context: 0x1234,
        }
    }

    #[test]
    fn decodes_opus_as_the_title_drives_it() {
        assert_eq!(size_of::<ApuResult>(), 0x50);
        // 256 mono/stereo streams, two commands each, as the title connects.
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 256,
            commands_per_stream: 2,
            memory: 0x10_4000,
            frames_per_output: 0,
            options: 1,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
        let base = output.memory.cast::<u8>();

        let activate = Activate {
            id: id(ACTIVATE, 3),
            channels: 2,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
            S_OK
        );

        // A 20 ms stereo packet of a 440 Hz tone.
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let process = Process {
            id: id(PROCESS, 3),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: n as u32,
            input: base,
            output_length: 0xf00 * 2,
            output: base.wrapping_add(0x14000),
        };
        let mut total = 0;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        // Two results queued for stream 3: its queue is full.
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            QUEUE_FULL
        );
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 2);

        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let first = unsafe { result.assume_init() };
        let (kind, error, context) = (first.id.kind, first.error, first.id.context);
        assert_eq!((kind, error, context), (ACTIVATE, S_OK, 0x1234));
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let decoded = unsafe { result.assume_init() };
        let (kind, error, frames, length) = (
            decoded.id.kind,
            decoded.error,
            decoded.frames,
            decoded.output_length,
        );
        assert_eq!((kind, error, frames, length), (PROCESS, S_OK, 960, 960 * 8));
        // SAFETY: the decoder wrote 960 stereo frames there.
        let pcm =
            unsafe { std::slice::from_raw_parts(base.wrapping_add(0x14000).cast::<f32>(), 1920) };
        let energy: f32 = pcm.iter().map(|s| s * s).sum::<f32>() / 1920.0;
        assert!(energy > 0.01, "decoded a tone, energy {energy}");
        assert_eq!(
            XApuDequeueResult(handle, result.as_mut_ptr()),
            PENDING_RESULTS
        );
        let mut dequeued = 0;
        assert_eq!(XApuGetResultCount(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);

        // A process on a stream that was never activated fails in its result.
        let mut stray = process;
        stray.id.stream = 4;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const stray).cast(), &mut total),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let error = unsafe { result.assume_init() }.error;
        assert_eq!(error, INVALID_STREAM);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn decodes_into_unaligned_output_interleaved_and_deinterleaved() {
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| {
                let phase = (i / 2) as f32 * std::f32::consts::TAU / 48_000.0;
                if i % 2 == 0 {
                    (phase * 440.0).sin() * 0.5
                } else {
                    (phase * 880.0).sin() * 0.25
                }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        for (options, deinterleaved) in [(0u32, false), (DEINTERLEAVED_OUTPUT, true)] {
            let input = ConnectInput {
                process: DECODE_OPUS,
                streams: 4,
                commands_per_stream: 4,
                memory: 0x4_0000,
                frames_per_output: 0,
                options,
            };
            let mut output = ConnectOutput {
                memory: std::ptr::null_mut(),
                result_event: std::ptr::null_mut(),
            };
            let mut handle = std::ptr::null_mut();
            assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
            let base = output.memory.cast::<u8>();

            // Invalid channel counts fail cleanly without activating the stream.
            for bad_channels in [0u32, 3, u32::MAX] {
                let bad = Activate {
                    id: id(ACTIVATE, 0),
                    channels: bad_channels,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const bad).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, E_INVALIDARG, "channels={bad_channels}");
            }

            // Activate two identical stereo decoders so aligned and unaligned outputs match bit-for-bit.
            for stream in [0u32, 1] {
                let activate = Activate {
                    id: id(ACTIVATE, stream),
                    channels: 2,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, S_OK);
            }

            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
            let aligned_out = base.wrapping_add(0x10000);
            let unaligned_out = base.wrapping_add(0x20001); // 1 mod 4: misaligned for f32

            for (stream, out_ptr, frame_count) in [
                (0u32, aligned_out, 960u32),
                (1u32, unaligned_out, 960u32),
                (1u32, base.wrapping_add(0x30003), 0u32), // zero frames at misaligned ptr
            ] {
                let proc_cmd = Process {
                    id: id(PROCESS, stream),
                    pitch_ramp: 0.0,
                    target_pitch: 1.0,
                    first_frame: 0,
                    frame_count,
                    input_length: n as u32,
                    input: base,
                    output_length: 960 * 8,
                    output: out_ptr,
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const proc_cmd).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let decoded = unsafe { res.assume_init() };
                let (err, frames, len) = (decoded.error, decoded.frames, decoded.output_length);
                assert_eq!((err, frames, len), (S_OK, frame_count, frame_count * 8));
            }

            // SAFETY: both output regions are inside connection memory and hold 960 * 8 bytes.
            let (aligned_bytes, unaligned_bytes) = unsafe {
                (
                    std::slice::from_raw_parts(aligned_out, 960 * 8),
                    std::slice::from_raw_parts(unaligned_out, 960 * 8),
                )
            };
            assert_eq!(
                unaligned_bytes, aligned_bytes,
                "unaligned output must match aligned output (deinterleaved={deinterleaved})"
            );
            let samples: Vec<f32> = unaligned_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let energy: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
            assert!(
                energy > 0.01,
                "expected decoded tone (deinterleaved={deinterleaved}), energy={energy}"
            );
            assert_eq!(XApuDisconnect(handle), S_OK);
            // Disconnected handle is refused rather than dereferenced.
            assert_eq!(XApuDisconnect(handle), E_INVALIDARG);
            assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 0);
        }
    }

    #[test]
    fn direct_and_scratch_paths_match_with_slicing_and_bad_packets() {
        let tone: Vec<f32> = (0..960)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 4,
            commands_per_stream: 4,
            memory: 0x4_0000,
            frames_per_output: 0,
            options: 0,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
        let base = output.memory.cast::<u8>();

        for stream in [0u32, 1] {
            let activate = Activate {
                id: id(ACTIVATE, stream),
                channels: 1,
                init_length: 0,
                init: std::ptr::null(),
                start_pitch: 1.0,
                processing_length: 0,
                processing: std::ptr::null_mut(),
            };
            assert_eq!(
                XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
                S_OK
            );
            let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
            assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
        }

        // SAFETY: inside connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };

        let full_out = base.wrapping_add(0x10000);
        let cmd0 = Process {
            id: id(PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: n as u32,
            input: base,
            output_length: 960 * 4,
            output: full_out,
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const cmd0).cast(), std::ptr::null_mut()),
            S_OK
        );
        let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
        // SAFETY: written by `XApuDequeueResult`.
        let r0 = unsafe { res.assume_init() };
        let (err0, f0, len0) = (r0.error, r0.frames, r0.output_length);
        assert_eq!((err0, f0, len0), (S_OK, 960, 960 * 4));

        let slice_out = base.wrapping_add(0x20000);
        let cmd1 = Process {
            id: id(PROCESS, 1),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 120,
            frame_count: 300,
            input_length: n as u32,
            input: base,
            output_length: 300 * 4,
            output: slice_out,
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const cmd1).cast(), std::ptr::null_mut()),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
        // SAFETY: written by `XApuDequeueResult`.
        let r1 = unsafe { res.assume_init() };
        let (err1, f1, len1) = (r1.error, r1.frames, r1.output_length);
        assert_eq!((err1, f1, len1), (S_OK, 300, 300 * 4));

        // SAFETY: inside connection memory.
        let (full_bytes, slice_bytes) = unsafe {
            (
                std::slice::from_raw_parts(full_out, 960 * 4),
                std::slice::from_raw_parts(slice_out, 300 * 4),
            )
        };
        assert_eq!(slice_bytes, &full_bytes[120 * 4..420 * 4]);

        let bad_in = base.wrapping_add(0x30000);
        // SAFETY: inside connection memory.
        unsafe {
            bad_in.write(0x03);
            bad_in.add(1).write(0x00);
        }
        let bad_cmd = Process {
            id: id(PROCESS, 0),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: 2,
            input: bad_in,
            output_length: 960 * 4,
            output: full_out,
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const bad_cmd).cast(), std::ptr::null_mut()),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
        // SAFETY: written by `XApuDequeueResult`.
        let r_bad = unsafe { res.assume_init() };
        let (err_b, fb, len_b) = (r_bad.error, r_bad.frames, r_bad.output_length);
        assert_eq!((err_b, fb, len_b), (BAD_PACKET, 0, 0));

        assert_eq!(XApuDisconnect(handle), S_OK);
    }
}
