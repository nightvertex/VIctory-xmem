//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. A convolution's command completes on a thread of ours, as the
//! coprocessor completes it beside the title (`VICTORY_DSP_ASYNC=0`: when
//! it is submitted, on the title's own mixing thread); others complete when
//! submitted.
//!
//! Mono convolutions are computed (`convolve`): the response comes in the
//! coprocessor's partitioned frequency-domain layout, which is turned back
//! into samples at activation, and every command convolves its block with
//! it. That is the radio and phone speaker over voices, the short responses
//! of rooms and cars, and the reverbs.
// shortcut: stereo convolutions and the other block transforms are not
// computed, nor a response in a layout `convolve` does not know: short
// convolutions pass their input through louder, the rest give silence. The
// command's gains are not applied (the title sends 1.0 and 1.0).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

mod convolve;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;
const PASS_IR_FLOATS: u32 = 0x1_0000;
const PASS_GAIN: f32 = 5.0;

pub(crate) struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub(crate) struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub(crate) struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub(crate) struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    passes: bool,
    /// The convolution, for a mono response in the coprocessor's layout.
    convolver: Option<Arc<Convolution>>,
    /// The impulse response as activation found it, kept to see whether the
    /// title fills it later: the description and the hash. Only with a dump.
    ir: Option<(StreamDesc, u64)>,
    commands: u32,
    status: Box<Status>,
}

/// One block of work.
#[repr(C)]
pub(crate) struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub(crate) extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || !(1..=2).contains(&max_channels)
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub(crate) extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub(crate) extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels, ir_floats) = (
        desc.kind,
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
    );
    let passes = kind == CONVOLUTION && ir_floats <= PASS_IR_FLOATS;
    let ir = dump_ir(desc, passes, "activate");
    let convolver = convolver(desc);
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        passes,
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let convolver = convolver.map(|convolver| {
        Arc::new(Convolution {
            convolver: Mutex::new(*convolver),
            pending: AtomicU32::new(0),
        })
    });
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        passes,
        convolver,
        ir,
        commands: 0,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub(crate) extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // The DSP thread writes this stream's status block until its commands
    // are done.
    if let Some(convolution) = &stream.convolver {
        convolution.drain();
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

type IrCacheKey = (usize, usize, u64, u64);

/// Upper bound on cached IR spectra so synthetic per-call responses cannot grow
/// memory without bound (the title uses ~50 distinct responses in a session).
const IR_CACHE_LIMIT: usize = 256;

static IR_CACHE: Mutex<Option<HashMap<IrCacheKey, convolve::Parts>>> = Mutex::new(None);

fn parse_convolve_switch(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim(), "0" | "false" | "off"))
}

/// `VICTORY_DSP_CONVOLVE=0`: disable mono DSP convolutions and fall back to
/// the short pass-through / silence path, to isolate DSP CPU load.
fn convolve_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("VICTORY_DSP_CONVOLVE").ok();
        let on = parse_convolve_switch(raw.as_deref());
        if !on {
            tracing::info!("audio DSP convolutions disabled (VICTORY_DSP_CONVOLVE=0)");
        }
        on
    })
}

/// The convolution of a mono stream whose response is in the coprocessor's
/// layout, reusing cached frequency-domain partitions when the same response
/// is activated again.
fn convolver(desc: &StreamDesc) -> Option<Box<convolve::Convolver>> {
    if !convolve_enabled() {
        return None;
    }
    let (kind, frames, channels, floats, ir) = (
        desc.kind,
        desc.frames,
        desc.channels,
        desc.ir_floats,
        desc.ir,
    );
    if kind != CONVOLUTION || channels != 1 || ir.is_null() || floats == 0 {
        return None;
    }
    let block = frames as usize;
    if !block.is_power_of_two() {
        tracing::warn!(
            frames,
            "audio DSP convolution of a block size not a power of two: not convolved"
        );
        return None;
    }
    let data = ir_floats(ir, floats);
    let Some(key) = convolve::layout_key(data, block) else {
        tracing::warn!(
            frames,
            floats,
            "audio DSP response in a layout not known: not convolved"
        );
        return None;
    };
    let rfft = convolve::Rfft::shared(block);
    let cached = {
        let cache = IR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.as_ref().and_then(|map| map.get(&key).cloned())
    };
    let (parts, hit) = match cached {
        Some(parts) => (parts, true),
        None => {
            // Rebuild outside the cache lock so concurrent activations never
            // wait on FFT work.
            let fft = convolve::Fft::shared(2 * block);
            let response = convolve::response(data, block, &fft)?;
            let parts = convolve::prepare_parts(&response, block, &rfft);
            let mut cache = IR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            let map = cache.get_or_insert_with(HashMap::new);
            if map.len() < IR_CACHE_LIMIT {
                map.entry(key).or_insert_with(|| Arc::clone(&parts));
            }
            (parts, false)
        }
    };
    let convolver = convolve::Convolver::from_parts(parts, block, rfft);
    tracing::debug!(
        frames,
        floats,
        partitions = convolver.partitions(),
        cached = hit,
        "audio DSP convolution"
    );
    Some(Box::new(convolver))
}

/// Completes the command at once: a convolution with a response it knows is
/// computed; otherwise a short convolution passes its input
/// through louder, any other output block is silence.
pub(crate) extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if stream.commands == 0 {
        dump_first_command(stream, command);
    }
    stream.commands = stream.commands.saturating_add(1);
    if let Some(convolution) = stream.convolver.clone()
        && dsp_async()
    {
        return submit_async(stream, convolution, command, ticket);
    }
    let samples = (stream.frames * stream.channels) as usize;
    if let Some(convolution) = stream.convolver.as_ref() {
        let mut convolver = convolution.lock();
        // Every block is convolved, output buffer or not, to keep the tails.
        // Staged into the convolver's pre-allocated buffer first: the title
        // may name one buffer for both input and output.
        let input_buf = convolver.input_buf();
        if command.input.is_null() {
            input_buf.fill(0.0);
        } else {
            // SAFETY: the title's input buffer holds one block (`samples == block`).
            let input = unsafe { std::slice::from_raw_parts(command.input, samples) };
            input_buf.copy_from_slice(input);
        }
        if command.output.is_null() {
            convolver.process_buffered(None);
        } else {
            // SAFETY: the title's output buffer holds one block; the input borrow ended above.
            let output = unsafe { std::slice::from_raw_parts_mut(command.output, samples) };
            convolver.process_buffered(Some(output));
        }
    } else if !command.output.is_null() {
        if stream.passes && !command.input.is_null() {
            unsafe {
                std::ptr::copy(command.input, command.output, samples);
                for sample in std::slice::from_raw_parts_mut(command.output, samples) {
                    let v = *sample * PASS_GAIN;
                    *sample = if v.is_finite() {
                        v.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
        } else {
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// `VICTORY_DSP_DUMP=<dir>` (`run.sh` takes `1` for `local/dsp`): saves each
/// distinct impulse response a stream is activated with, as the raw floats
/// the title hands in, to work out the coprocessor's layout outside the
/// title. The name holds the stream's shape:
/// `<kind>-o<options>-f<frames>-c<channels>-n<floats>-<hash>.<when>.f32`.
fn dump_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("VICTORY_DSP_DUMP")?);
        std::fs::create_dir_all(&dir).ok()?;
        tracing::info!(dir = %dir.display(), "audio DSP impulse responses dumped");
        Some(dir)
    })
    .as_ref()
}

/// At most this many files, so a title that builds responses on the fly
/// does not fill the disk.
const DUMP_LIMIT: usize = 512;

/// At most this many floats of an impulse response are read. The size comes
/// from the title's description: with a wrong one, the cache key's hash, the
/// rebuild and a dump would read past the response, as far as 16 GiB on.
/// The title's longest response has 243,712 floats (2.5 s); this is 5.4 s.
const MAX_IR_FLOATS: u32 = 0x8_0000;

/// The impulse response a description names: empty when the pointer is null
/// or the size is over [`MAX_IR_FLOATS`], so that nothing is read. A stream
/// whose size is over the bound is then in no layout `convolve` knows, so it
/// is not convolved, and over `PASS_IR_FLOATS`, so it does not pass either:
/// it gives silence.
fn ir_floats<'a>(ir: *const f32, floats: u32) -> &'a [f32] {
    if ir.is_null() || floats > MAX_IR_FLOATS {
        return &[];
    }
    // SAFETY: checked non-null; the title's impulse response of `floats`
    // floats, readable while its stream is active.
    unsafe { std::slice::from_raw_parts(ir, floats as usize) }
}

fn hash(floats: &[f32]) -> u64 {
    // FNV-1a over the bits.
    floats.iter().fold(0xcbf2_9ce4_8422_2325, |h, f| {
        f.to_bits()
            .to_le_bytes()
            .iter()
            .fold(h, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
    })
}

/// The contents saved so far, by hash and kind.
static SEEN: Mutex<Option<HashSet<(u64, u32)>>> = Mutex::new(None);

/// Saves the floats under the stream's shape in `dir`, once per distinct
/// content.
fn save(dir: &std::path::Path, desc: &StreamDesc, floats: &[f32], hash: u64, when: &str) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen.get_or_insert_with(HashSet::new);
        if seen.len() >= DUMP_LIMIT || !seen.insert((hash, kind)) {
            return false;
        }
    }
    let name = format!(
        "{kind}-o{options}-f{frames}-c{channels}-n{}-{hash:016x}.{when}.f32",
        floats.len()
    );
    let bytes: Vec<u8> = floats.iter().flat_map(|f| f.to_le_bytes()).collect();
    let _ = std::fs::write(dir.join(name), bytes);
    true
}

/// With a dump: saves the impulse response at activation and keeps where it
/// is, to look again at the first command.
fn dump_ir(desc: &StreamDesc, passes: bool, when: &str) -> Option<(StreamDesc, u64)> {
    let dir = dump_dir()?;
    let (kind, options, frames, channels, floats, ir) = (
        desc.kind,
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
        desc.ir,
    );
    if ir.is_null() || floats == 0 {
        tracing::info!(
            kind,
            options,
            frames,
            channels,
            floats,
            "audio DSP stream with no impulse response"
        );
        return None;
    }
    let data = ir_floats(ir, floats);
    let h = hash(data);
    if save(dir, desc, data, h, when) {
        let peak = data.iter().fold(0f32, |m, f| m.max(f.abs()));
        tracing::info!(
            kind,
            options,
            frames,
            channels,
            floats,
            passes,
            peak,
            hash = format_args!("{h:016x}"),
            "audio DSP impulse response saved"
        );
    }
    Some((*desc, h))
}

/// The first command of a dumped stream: its gains, and the impulse
/// response again if it changed since activation.
fn dump_first_command(stream: &Stream, command: &Command) {
    let Some((desc, before)) = stream.ir else {
        return;
    };
    let data = ir_floats(desc.ir, desc.ir_floats);
    let now = hash(data);
    let gains = command.gains;
    tracing::info!(
        gains = ?gains,
        changed = now != before,
        hash = format_args!("{before:016x}"),
        "audio DSP stream's first command"
    );
    if now != before
        && let Some(dir) = dump_dir()
    {
        save(dir, &desc, data, now, "first");
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits for the DSP thread to complete a stream's commands.
    fn settle(stream: *mut Stream) {
        // SAFETY: an active stream of the test's.
        if let Some(convolution) = unsafe { &(*stream).convolver } {
            convolution.drain();
        }
    }

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let ir = vec![0f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        settle(stream);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe { ((*status).completed, (*status).result) };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 1.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn a_mono_convolution_gives_its_response_for_an_impulse() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                30,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let block = 0x400;
        // A band-limited response a little over one block long.
        let h: Vec<f32> = (0..1500)
            .map(|i| (i as f32 * 0.3).sin() * (-(i as f32) / 300.0).exp())
            .collect();
        let ir = convolve::stored(&h, block);
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: block as u32,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut got = Vec::new();
        for n in 0..2 {
            // An impulse, then silence; the second block in place.
            let mut buffer = vec![0f32; block];
            buffer[0] = if n == 0 { 1.0 } else { 0.0 };
            let mut output = vec![0f32; block];
            let out = if n == 0 {
                output.as_mut_ptr()
            } else {
                buffer.as_mut_ptr()
            };
            let command = Command {
                gains: [1.0, 1.0],
                input: buffer.as_ptr(),
                output: out,
                reserved: 0,
            };
            let mut ticket = 0;
            assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
            settle(stream);
            got.extend(if n == 0 { output } else { buffer });
        }
        let err = got
            .iter()
            .zip(&h)
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(err < 1e-2, "largest error {err}");
        assert!(got[1500..].iter().all(|s| s.abs() < 1e-2));
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn an_impulse_response_is_saved_once_under_its_shape() {
        let dir = tempfile::tempdir().unwrap();
        let ir: Vec<f32> = (0..0x800).map(|i| i as f32 * 0.25).collect();
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let h = hash(&ir);
        assert_ne!(h, hash(&ir[1..]));
        assert!(save(dir.path(), &desc, &ir, h, "activate"));
        assert!(!save(dir.path(), &desc, &ir, h, "activate"));
        let path = dir
            .path()
            .join(format!("1-o2-f1024-c2-n2048-{h:016x}.activate.f32"));
        let bytes = std::fs::read(path).unwrap();
        let back: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(back, ir);
    }

    #[test]
    fn a_response_is_read_only_within_its_bound() {
        // Up to the bound the whole response is read; past it, nothing.
        let ir = vec![0.25f32; MAX_IR_FLOATS as usize];
        assert_eq!(ir_floats(ir.as_ptr(), MAX_IR_FLOATS).len(), ir.len());
        assert!(ir_floats(ir.as_ptr(), MAX_IR_FLOATS + 1).is_empty());
        assert!(ir_floats(std::ptr::null(), 0x800).is_empty());

        // A mono convolution described with far more floats than there are
        // is still activated, but reads none of them, so it is not convolved
        // and does not pass: silence. The size is whole blocks, so unbounded
        // the cache key would look for the end word 16 GiB on (`u32::MAX`
        // would not do: `layout_key` refuses it as not whole blocks).
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                30,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats: 0xFFFF_F800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        // SAFETY: the stream was just activated above.
        assert!(unsafe { (*stream).convolver.is_none() && !(*stream).passes });
        let input = vec![0.5f32; 0x400];
        let mut output = vec![1f32; 0x400];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        assert_eq!(
            XDspSubmitCommand(stream, &command, std::ptr::null_mut()),
            S_OK
        );
        assert!(output.iter().all(|&s| s == 0.0));
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn cached_ir_reuses_partitions_and_matches_across_streams() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                30,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let block = 0x200;
        let h: Vec<f32> = (0..900)
            .map(|i| (i as f32 * 0.21).cos() * (-(i as f32) / 220.0).exp())
            .collect();
        let ir = convolve::stored(&h, block);
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: block as u32,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let (mut s1, mut st1) = (std::ptr::null(), std::ptr::null_mut());
        let (mut s2, mut st2) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut s1, &mut st1), S_OK);
        assert_eq!(XDspActivate(dsp, &desc, &mut s2, &mut st2), S_OK);
        // SAFETY: both streams were just activated above.
        let (p1, p2) = unsafe {
            (
                (*st1).convolver.as_ref().unwrap().lock().parts_ptr(),
                (*st2).convolver.as_ref().unwrap().lock().parts_ptr(),
            )
        };
        assert_eq!(p1, p2, "second activation should share cached IR spectra");

        // Run impulse, in-place block, and null-input tail on both streams.
        let run = |stream: *mut Stream| -> Vec<f32> {
            let mut all = Vec::new();
            let mut b0_in = vec![0f32; block];
            b0_in[0] = 1.0;
            let mut b0_out = vec![0f32; block];
            let c0 = Command {
                gains: [1.0, 1.0],
                input: b0_in.as_ptr(),
                output: b0_out.as_mut_ptr(),
                reserved: 0,
            };
            assert_eq!(XDspSubmitCommand(stream, &c0, std::ptr::null_mut()), S_OK);
            settle(stream);
            all.extend_from_slice(&b0_out);

            let mut b1_inout = vec![0f32; block];
            b1_inout[13] = 0.5;
            let c1 = Command {
                gains: [1.0, 1.0],
                input: b1_inout.as_ptr(),
                output: b1_inout.as_mut_ptr(),
                reserved: 0,
            };
            assert_eq!(XDspSubmitCommand(stream, &c1, std::ptr::null_mut()), S_OK);
            settle(stream);
            all.extend_from_slice(&b1_inout);

            let mut b2_out = vec![1f32; block];
            let c2 = Command {
                gains: [1.0, 1.0],
                input: std::ptr::null(),
                output: b2_out.as_mut_ptr(),
                reserved: 0,
            };
            assert_eq!(XDspSubmitCommand(stream, &c2, std::ptr::null_mut()), S_OK);
            settle(stream);
            all.extend_from_slice(&b2_out);
            all
        };
        let out1 = run(st1);
        let out2 = run(st2);
        assert_eq!(out1, out2);

        assert_eq!(XDspDeactivate(st1), S_OK);
        assert_eq!(XDspDeactivate(st2), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn convolve_switch_parsing() {
        assert!(parse_convolve_switch(None));
        assert!(parse_convolve_switch(Some("1")));
        assert!(parse_convolve_switch(Some("true")));
        assert!(!parse_convolve_switch(Some("0")));
        assert!(!parse_convolve_switch(Some("false")));
        assert!(!parse_convolve_switch(Some(" off ")));
    }
}

/// A stream's convolution, shared with the DSP thread.
pub(crate) struct Convolution {
    convolver: Mutex<convolve::Convolver>,
    /// Commands submitted and not yet completed.
    pending: AtomicU32,
}

impl Convolution {
    fn lock(&self) -> std::sync::MutexGuard<'_, convolve::Convolver> {
        self.convolver.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for the DSP thread to complete this stream's commands.
    fn drain(&self) {
        while self.pending.load(Ordering::Acquire) != 0 {
            std::thread::yield_now();
        }
    }
}

/// One convolution command for the DSP thread: its input already copied,
/// so the title may reuse its buffer at once, as with the coprocessor.
struct Job {
    convolution: Arc<Convolution>,
    input: Vec<f32>,
    /// The title's output block, or 0 for none.
    output: usize,
    status: usize,
    ticket: u32,
}

/// `VICTORY_DSP_ASYNC=0`: convolutions complete on the submitting thread.
fn dsp_async() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_convolve_switch(std::env::var("VICTORY_DSP_ASYNC").ok().as_deref());
        if !on {
            tracing::info!("audio DSP convolutions on the submitting thread (VICTORY_DSP_ASYNC=0)");
        }
        on
    })
}

/// Input blocks handed back by the DSP thread, so submitting allocates only
/// while the queue grows.
static SPARE_INPUTS: Mutex<Vec<Vec<f32>>> = Mutex::new(Vec::new());

/// The DSP thread's queue; started on the first convolution submitted.
fn dsp_queue() -> &'static mpsc::Sender<Job> {
    static QUEUE: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let (send, receive) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("victory audio DSP".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
                    };
                    // SAFETY: adjusts only this thread's Windows scheduling priority.
                    unsafe {
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
                    }
                }
                for job in receive {
                    run_job(job);
                }
            })
            .expect("audio DSP thread");
        send
    })
}

fn run_job(job: Job) {
    {
        let mut convolver = job.convolution.lock();
        convolver.input_buf().copy_from_slice(&job.input);
        if job.output != 0 {
            // SAFETY: the title's output block, which it reads only after the
            // command completes; one block of the stream (`input.len()`).
            let output =
                unsafe { std::slice::from_raw_parts_mut(job.output as *mut f32, job.input.len()) };
            convolver.process_buffered(Some(output));
        } else {
            // Even without an output buffer, update the delay line so later blocks keep the tail.
            convolver.process_buffered(None);
        }
    }
    // Completed after the output is written. The status block lives until
    // the stream's deactivation, which waits for `pending`.
    let status = job.status as *mut Status;
    std::sync::atomic::fence(Ordering::Release);
    // SAFETY: as above; the title reads the block on other threads.
    unsafe {
        std::ptr::write_volatile(&raw mut (*status).result, S_OK);
        std::ptr::write_volatile(&raw mut (*status).completed, job.ticket);
    }
    job.convolution.pending.fetch_sub(1, Ordering::Release);
    SPARE_INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(job.input);
}

/// Queues a convolution's command for the DSP thread and returns: the title
/// sees it completed in its status block, one block later at the latest.
fn submit_async(
    stream: &mut Stream,
    convolution: Arc<Convolution>,
    command: &Command,
    ticket: *mut u32,
) -> HRESULT {
    let samples = (stream.frames * stream.channels) as usize;
    let mut input = SPARE_INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop()
        .unwrap_or_default();
    input.resize(samples, 0.0);
    if command.input.is_null() {
        input.fill(0.0);
    } else {
        // SAFETY: the title's input buffer holds one block.
        input.copy_from_slice(unsafe { std::slice::from_raw_parts(command.input, samples) });
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe { std::ptr::write_volatile(&mut status.submitted, next) };
    convolution.pending.fetch_add(1, Ordering::AcqRel);
    let job = Job {
        convolution,
        input,
        output: command.output as usize,
        status: std::ptr::from_mut(status) as usize,
        ticket: next,
    };
    if let Err(mpsc::SendError(job)) = dsp_queue().send(job) {
        run_job(job);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}
