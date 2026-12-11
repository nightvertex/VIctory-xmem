//! BCPack: lossless packing of BC1-BC7 block streams, as the console's
//! DirectStorage hardware unpacks them. Decode only; BC2 is left out (no
//! title data uses it).
//!
//! A packed stream has no header. It is 12 or 16 interleaved rANS *lanes*;
//! each lane is a run of fragments (header byte, length, payload) coded with
//! one of 128 static models, and a fixed schedule decides which lane takes
//! the next input byte. The lanes' symbols form one record per block: two
//! back references (to one of the last 256 blocks, or to a per-format
//! dictionary that stands in for blocks -1 to -255) and the residuals of the
//! endpoints and indices against them. The models, the index rank tables,
//! the BC7 control codes and the dictionaries are constants of the format,
//! kept in `bcpack-tables.bin` beside this file ([`Tables::builtin`]).

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BCPack: {}", self.0)
    }
}

impl std::error::Error for Error {}

const MODELS: usize = 128;
const BUCKETS: usize = 9;
const HISTORY: usize = 256;
const DICTIONARY: usize = 255;
/// rANS: decode while the state is above this, read while below.
const LOW: u32 = 1 << 24;
/// Input bytes per schedule round.
const ROUND_BYTES: usize = 8;
const RECORD_SLACK: usize = 32;
const STUCK: Error = Error("the stream ends early or is corrupt");

#[path = "bcpack/avx2.rs"]
mod avx2;

/// Bytes of the table file (see [`Tables::parse`]).
pub const TABLES_SIZE: usize = MODELS * BUCKETS * 2
    + 256
    + 64
    + 256
    + 64
    + 64
    + 512 * 2
    + DICTIONARY * (6 + 16 + 8 + 32 + 2 + 16 + 4 + 32 + 25 + 33 + 50 + 66);

/// Endpoints and indices of BC1, BC3, BC4 and BC5: small unsigned values,
/// summed per element modulo the element's width.
#[derive(Clone, Copy, Default)]
struct Plain {
    ep: [u8; 8],
    ix: [u8; 32],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ep {
    /// Endpoint 0 R G B, then endpoints 1-3, left-aligned and biased.
    e: [[u16; 3]; 4],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ix {
    mode: u8,
    ix: [i16; 16],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ep {
    ctrl: u16,
    /// Per subset: R0 R1 G0 G1 B0 B1 A0 A1, left-aligned.
    rows: [[u16; 8]; 3],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ix {
    bits: [u8; 2],
    ix: [[i16; 16]; 2],
}

/// Whether every BC7 dictionary entry's indices are read as BCPack.dll reads
/// them: the 32 words after the two width bytes are the 32 indices, pixel 0
/// first. In entries 1-254 that first word holds the widths again; read as
/// a repeat and skipped, with 31 indices after it, every index of those
/// entries landed one pixel early, and so did every block predicted from
/// them. Checked against BCPack.dll, 2,101,646 of the title's 2,866,176 BC7
/// blocks came out different before and none after
/// (trustno1-coder/VIctory-NVIDIA f9de61c5, ubiquitarianism/leonida
/// b589e0fe). On by default; `VICTORY_BC7_DICTIONARY=0` reads entries
/// 1-254 as before (entry 0 always reads 32).
fn bc7_dictionary() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BC7_DICTIONARY").is_none_or(|v| v != "0"))
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct BucketEntry {
    /// ceil(2^32 / frequency): exact division for the offsets inside the bucket.
    recip: u64,
    /// The first slot the bucket decodes from: its start, or 1 for bucket 0.
    eff_start: u16,
    /// The frequency the bucket decodes with: f[b], or f[0] - 1 for bucket 0.
    eff_freq: u16,
    /// The bucket's last slot: one below the next bucket's start, and 65535 for
    /// the model's last bucket.
    last_slot: u16,
    /// The symbol of the bucket's first slot: 0, or 2^(b-1) for bucket b.
    base_sym: u8,
}

/// A model's buckets and its window table in one 512-byte block, so a symbol
/// costs one aligned lookup into one table.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct ModelTable {
    /// Unused entries (from 9 to 15) are padding: their last slot is the top of the range.
    buckets: [BucketEntry; 16],
    /// Per 256-slot window, the bucket of its first slot: the search for a
    /// slot's bucket starts there and seldom moves on.
    window: [u8; 256],
}

/// The format's constant tables.
pub struct Tables {
    models: Box<[ModelTable; MODELS]>,
    #[cfg(test)]
    freq: [[u32; BUCKETS]; MODELS],
    /// Each bucket's first slot; 65536 past the model's last, and one more
    /// 65536 at the end so a bucket always has a next start.
    #[cfg(test)]
    start: [[u32; BUCKETS + 1]; MODELS],
    rank1: [u8; 256],
    rank3a: [u8; 64],
    rank3c: [u8; 256],
    rank4: [u8; 64],
    rank5: [u8; 64],
    ctrl7: [u16; 512],
    bc1: Vec<Plain>,
    bc3: Vec<Plain>,
    bc4: Vec<Plain>,
    bc5: Vec<Plain>,
    bc6: Vec<(Bc6Ep, Bc6Ix)>,
    bc7: Vec<(Bc7Ep, Bc7Ix)>,
    /// Per control code, how its blocks are laid out.
    bc7_pack: Vec<Bc7Pack>,
    /// Per mode, the same for BC6H.
    bc6_pack: Vec<Bc6Pack>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (head, rest) = self.0.split_at(N);
        self.0 = rest;
        head.try_into().unwrap_or([0; N])
    }
    fn u8(&mut self) -> u8 {
        self.bytes::<1>()[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.bytes())
    }
}

impl Tables {
    /// The tables VIctory ships with.
    pub fn builtin() -> Result<Tables, Error> {
        Tables::parse(include_bytes!("bcpack-tables.bin"))
    }

    /// Reads the table file: 128 x 9 u16 model frequencies (per bucket, the
    /// frequency of each of its symbols), the rank tables (BC1 256 B, BC3
    /// alpha 64 B and colour 256 B, BC4 64 B, BC5 64 B), 512 u16 BC7 control
    /// words, then 255 dictionary entries per format in format order: BC1
    /// 6 + 16 B, BC3 8 + 32 B, BC4 2 + 16 B, BC5 4 + 32 B, BC6H (u8 mode,
    /// 12 u16, u8 mode, 16 i16), BC7 (u16 control, 24 u16, 2 u8, 2 B,
    /// 16 + 15 i16). Little-endian, no padding. Every model must tile 65536.
    pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
        Tables::parse_with(bytes, bc7_dictionary())
    }

    /// [`Tables::parse`], reading 32 indices for every BC7 dictionary entry
    /// if `all` ([`bc7_dictionary`]), else 31 after the repeated widths for
    /// all but entry 0.
    fn parse_with(bytes: &[u8], all: bool) -> Result<Tables, Error> {
        if bytes.len() != TABLES_SIZE {
            return Err(Error("table file has the wrong size"));
        }
        let mut r = Reader(bytes);
        let mut freq = [[0u32; BUCKETS]; MODELS];
        let mut start = [[0u32; BUCKETS + 1]; MODELS];
        let mut bucket = Box::new([[0u8; 256]; MODELS]);
        let mut recip = [[0u64; BUCKETS]; MODELS];
        let blank = ModelTable {
            buckets: [BucketEntry {
                last_slot: u16::MAX,
                ..Default::default()
            }; 16],
            window: [0; 256],
        };
        let mut models = Box::new([blank; MODELS]);
        for m in 0..MODELS {
            for f in &mut freq[m] {
                *f = u32::from(r.u16());
            }
            // Model 16 g + shape has g + 2 buckets; bucket b > 0 holds 2^(b-1) symbols.
            let used = m / 16 + 2;
            let mut at = 0u32;
            for b in 0..used {
                if freq[m][b] == 0 {
                    return Err(Error("a model has an empty bucket"));
                }
                start[m][b] = at;
                recip[m][b] = (1u64 << 32).div_ceil(u64::from(freq[m][b]));
                at += freq[m][b] << b.saturating_sub(1);
            }
            if at != 1 << 16 {
                return Err(Error("a model does not tile 65536"));
            }
            start[m][used..].fill(1 << 16);
            for (window, b) in bucket[m].iter_mut().enumerate() {
                let first = (window as u32) << 8;
                *b = start[m][1..].iter().filter(|&&s| s <= first).count() as u8;
            }
            let mut table = ModelTable {
                buckets: blank.buckets,
                window: bucket[m],
            };
            for b in 0..used {
                table.buckets[b] = BucketEntry {
                    // Bucket 0 holds one symbol, so its quotient is always 0: no reciprocal.
                    recip: if b == 0 { 0 } else { recip[m][b] },
                    eff_start: if b == 0 { 1 } else { start[m][b] as u16 },
                    eff_freq: (if b == 0 { freq[m][0] - 1 } else { freq[m][b] }) as u16,
                    last_slot: (start[m][b + 1] - 1) as u16,
                    base_sym: if b == 0 { 0 } else { 1 << (b - 1) },
                };
            }
            models[m] = table;
        }
        let rank1 = r.bytes();
        let rank3a = r.bytes();
        let rank3c = r.bytes();
        let rank4 = r.bytes();
        let rank5 = r.bytes();
        let mut ctrl7 = [0u16; 512];
        for c in &mut ctrl7 {
            *c = r.u16();
        }
        let mut plain = |ep: usize, ix: usize| {
            (0..DICTIONARY)
                .map(|_| {
                    let mut p = Plain::default();
                    for v in &mut p.ep[..ep] {
                        *v = r.u8();
                    }
                    for v in &mut p.ix[..ix] {
                        *v = r.u8();
                    }
                    p
                })
                .collect::<Vec<_>>()
        };
        let bc1 = plain(6, 16);
        let bc3 = plain(8, 32);
        let bc4 = plain(2, 16);
        let bc5 = plain(4, 32);
        let bc6 = (0..DICTIONARY)
            .map(|_| {
                // The endpoint entry's mode byte plays no part in decoding.
                r.u8();
                let mut ep = Bc6Ep::default();
                for v in ep.e.as_flattened_mut() {
                    *v = r.u16();
                }
                let mut ix = Bc6Ix {
                    mode: r.u8(),
                    ..Default::default()
                };
                for v in &mut ix.ix {
                    *v = r.u16() as i16;
                }
                (ep, ix)
            })
            .collect();
        let bc7 = (0..DICTIONARY)
            .map(|k| {
                let mut ep = Bc7Ep {
                    ctrl: r.u16(),
                    ..Default::default()
                };
                for v in ep.rows.as_flattened_mut() {
                    *v = r.u16();
                }
                let mut ix = Bc7Ix {
                    bits: [r.u8(), r.u8()],
                    ..Default::default()
                };
                // 32 indices follow the widths, as BCPack.dll reads them;
                // in all entries but the first, pixel 0's is the widths
                // again ([`bc7_dictionary`]). Read the old way, the others
                // skip that word and hold 31.
                let n = if k == 0 || all {
                    32
                } else {
                    r.u16();
                    31
                };
                for v in &mut ix.ix.as_flattened_mut()[..n] {
                    *v = r.u16() as i16;
                }
                (ep, ix)
            })
            .collect();
        Ok(Tables {
            bc7_pack: ctrl7.iter().map(|&c| Bc7Pack::new(c)).collect(),
            bc6_pack: (0..BC6_CODE.len()).map(Bc6Pack::new).collect(),
            models,
            #[cfg(test)]
            freq,
            #[cfg(test)]
            start,
            rank1,
            rank3a,
            rank3c,
            rank4,
            rank5,
            ctrl7,
            bc1,
            bc3,
            bc4,
            bc5,
            bc6,
            bc7,
        })
    }
}

/// Unpacks `src` (BC number `bc`, 1 and 3-7) into `dst`, whose length gives
/// the block count. The stream carries no size: bytes after the last one the
/// lanes need are ignored, a stream that runs out is an error.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    decode_with(bc, src, dst, tables, accelerated())
}

/// [`decode`] with its paths chosen: AVX2 where `fast`, else the scalar
/// reference throughout.
fn decode_with(
    bc: u8,
    src: &[u8],
    dst: &mut [u8],
    tables: &Tables,
    fast: bool,
) -> Result<(), Error> {
    let block = match bc {
        1 | 4 => 8,
        3 | 5 | 6 | 7 => 16,
        _ => return Err(Error("unsupported BC format")),
    };
    if dst.is_empty() || !dst.len().is_multiple_of(block) {
        return Err(Error("destination is not a whole number of blocks"));
    }
    let blocks = dst.len() / block;
    let (widths, per): (&[u8], usize) = match bc {
        1 => (&[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1),
        3 => (&[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2),
        4 => (&[7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 1),
        5 => (&[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2),
        6 => (&[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2),
        _ => (&[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2),
    };
    let stride = widths.len() * per;
    let records_len = blocks * stride;
    let mut records = vec![0u8; records_len + RECORD_SLACK];
    lanes(tables, widths, per, blocks, src, &mut records, fast)?;
    let records = &records[..records_len];
    #[cfg(target_arch = "x86_64")]
    if fast {
        // SAFETY: `fast` is only passed after `accelerated` asked the CPU.
        return unsafe { x86::blocks(bc, records, stride, dst, block, tables) };
    }
    let records = records.chunks_exact(stride);
    let out = dst.chunks_exact_mut(block);
    let t = tables;
    match bc {
        1 => plain(records, out, &t.bc1, &BC1, |s| bc1_residual(t, s), bc1_pack),
        3 => plain(records, out, &t.bc3, &BC3, |s| bc3_residual(t, s), bc3_pack),
        4 => plain(records, out, &t.bc4, &BC4, |s| bc4_residual(t, s), bc4_pack),
        5 => plain(records, out, &t.bc5, &BC5, |s| bc5_residual(t, s), bc5_pack),
        6 => bc6(records, out, &t.bc6),
        _ => bc7(records, out, t),
    }
}

// Lanes.

struct Lanes<'a> {
    src: &'a [u8],
    next: usize,
    n: usize,
    per: usize,
    live: u32,
    x: [u32; 16],
    left: [u32; 16],
    latch: [u32; 16],
    out: [u32; 16],
    symbols: [u32; 16],
    width: [u8; 16],
    phase: [u8; 16],
    model: [u8; 16],
    latched: u32,
    holding: u32,
    need: u32,
    stalled: u32,
    payload: u32,
    done: u32,
    long: u32,
    reset: u32,
    idle: u32,
    bounds: [[u16; 16]; 8],
    freqs: [[u16; 16]; 9],
}

impl<'a> Lanes<'a> {
    fn new(widths: &[u8], per: usize, src: &'a [u8]) -> Self {
        let n = widths.len();
        let mut width = [0; 16];
        width[..n].copy_from_slice(widths);
        Self {
            src,
            next: 0,
            n,
            per,
            live: (1u32 << n) - 1,
            x: [0; 16],
            left: [0; 16],
            latch: [0; 16],
            out: [0; 16],
            symbols: [0; 16],
            width,
            phase: [0; 16],
            model: [0; 16],
            latched: 0,
            holding: 0,
            need: (1u32 << n) - 1,
            stalled: 0,
            payload: 0,
            done: 0,
            long: 0,
            reset: 0,
            idle: 0,
            bounds: [[0x7fff; 16]; 8],
            freqs: [[1; 16]; 9],
        }
    }

    fn run(
        &mut self,
        t: &Tables,
        records: &mut [u8],
        count: usize,
        final_chunk: bool,
    ) -> Result<(), Error> {
        assert!(avx2::usable(), "the vector lanes need AVX2 and POPCNT");
        assert!(records.len() >= count * self.n * self.per + RECORD_SLACK);
        // SAFETY: the processor has AVX2 and POPCNT, checked above.
        unsafe { avx2::run(self, t, records, count, final_chunk) }
    }

    #[cold]
    fn end(&mut self, j: usize) {
        let bit = 1 << j;
        self.payload &= !bit;
        self.phase[j] = 0;
        self.need = if self.latched & bit == 0 {
            self.need | bit
        } else {
            self.need & !bit
        };
        if self.reset & bit != 0 {
            self.x[j] = 0;
        }
    }

    #[cold]
    fn header(&mut self, t: &Tables, j: usize) {
        let bit = 1 << j;
        if self.latched & bit == 0 {
            return;
        }
        let b = self.latch[j] as u8;
        self.latched &= !bit;
        self.need |= bit;
        let left = self.left[j];
        let (left, phase) = match self.phase[j] {
            0 => {
                let model = (self.width[j] - (b >> 6)) * 16 + (b & 15);
                self.model[j] = model;
                let mt = &t.models[usize::from(model)];
                for (k, bound) in self.bounds.iter_mut().enumerate() {
                    bound[j] = mt.buckets[k + 1].eff_start.wrapping_sub(1) ^ 0x8000;
                }
                for (k, freq) in self.freqs.iter_mut().enumerate() {
                    freq[j] = mt.buckets[k].eff_freq;
                }
                self.reset = if b & 0x10 != 0 {
                    self.reset | bit
                } else {
                    self.reset & !bit
                };
                self.long = if b & 0x20 != 0 {
                    self.long | bit
                } else {
                    self.long & !bit
                };
                (0, 1)
            }
            1 if self.long & bit != 0 => (b.into(), 2),
            1 => (u32::from(b) + 1, 3),
            _ => ((u32::from(b) << 8 | left) + 257, 3),
        };
        self.left[j] = left;
        self.phase[j] = phase;
        if phase == 3 {
            self.payload |= bit;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Lane {
    /// Symbol bits - 1 at the full alphabet.
    width: u8,
    /// 0 header, 1 length (low byte), 2 length high byte, 3 payload.
    phase: u8,
    long: bool,
    reset: bool,
    model: u8,
    need: bool,
    latch: Option<u8>,
    out: Option<u8>,
    stalled: bool,
    x: u32,
    left: u32,
}

impl Lane {
    /// One step: take the latched byte (header, length or payload) and
    /// decode at most one symbol.
    fn step(&mut self, t: &Tables) {
        if self.phase != 3 {
            let Some(b) = self.latch.take() else {
                return;
            };
            self.need = true;
            match self.phase {
                0 => {
                    // The top two bits shrink the alphabet; width >= 3.
                    let group = self.width - (b >> 6);
                    self.model = group * 16 + (b & 15);
                    self.reset = b & 0x10 != 0;
                    self.long = b & 0x20 != 0;
                    self.left = 0;
                    self.phase = 1;
                }
                1 if self.long => {
                    self.left = b.into();
                    self.phase = 2;
                }
                1 => {
                    self.left = u32::from(b) + 1;
                    self.phase = 3;
                }
                _ => {
                    self.left = (u32::from(b) << 8 | self.left) + 257;
                    self.phase = 3;
                }
            }
            return;
        }
        let mut x = self.x;
        if x < LOW
            && let Some(b) = self.latch.take()
        {
            self.left = self.left.wrapping_sub(1);
            x = x << 8 | u32::from(b);
        }
        self.need = self.left != 0 && self.latch.is_none();
        if x > LOW {
            let (sym, next) = decode_symbol(&t.models[usize::from(self.model)], x);
            self.x = next;
            self.out = Some(sym);
        } else if self.left != 0 {
            // At exactly 2^24 the lane neither reads nor decodes again; only a
            // lane that has delivered its symbols may end up there.
            self.x = x;
        } else {
            // The fragment ends; a byte read in this step does not reach the carried state.
            self.phase = 0;
            self.need = self.latch.is_none();
            if self.reset {
                self.x = 0;
            }
        }
    }
}

/// The bucket holding `slot`: the first whose last slot is not below it. The
/// window table gives the bucket of the window's first slot; the buckets that
/// end before `slot` are stepped over.
#[inline(always)]
fn bucket(model: &ModelTable, slot: u16) -> usize {
    let mut b = usize::from(model.window[usize::from(slot >> 8)]) & 15;
    while model.buckets[b].last_slot < slot {
        b = (b + 1) & 15;
    }
    b
}

/// The symbol and next state of state `x` (above [`LOW`]) under a model's
/// table. Bucket b > 0 holds 2^(b-1) symbols of frequency f[b] from its start
/// on; offsets and frequencies are below 2^16, where the reciprocal divides
/// exactly. Bucket 0 holds symbol 0 in slots 1 to f[0] - 1; slot 0 is never used.
#[inline(always)]
fn decode_symbol(model: &ModelTable, x: u32) -> (u8, u32) {
    let slot = x as u16;
    let e = &model.buckets[bucket(model, slot)];
    let offset = u32::from(slot).wrapping_sub(u32::from(e.eff_start));
    let q = ((u64::from(offset) * e.recip) >> 32) as u32;
    let sym = (u32::from(e.base_sym) + q) as u8;
    let next = (x >> 16)
        .wrapping_sub(q)
        .wrapping_mul(u32::from(e.eff_freq))
        .wrapping_add(offset);
    (sym, next)
}

#[cfg(test)]
fn bucket_of(t: &Tables, model: u8, slot: u32) -> usize {
    bucket(&t.models[usize::from(model)], slot as u16)
}

/// Decodes `per` symbols per block on every lane into `records` (one record
/// of `widths.len() * per` symbols per block), taking input from `fetch`
/// (given the lane that takes the byte) in the order of the schedule: each
/// round the lanes step in order and take at most 8 bytes between them.
///
/// One lane step at a time: the reference for the AVX2 schedule ([`lanes`]),
/// and what runs without it.
fn lanes_scalar(
    t: &Tables,
    widths: &[u8],
    per: usize,
    blocks: usize,
    mut fetch: impl FnMut(usize) -> Option<u8>,
    records: &mut [u8],
) -> Result<(), Error> {
    let mut lanes = [Lane::default(); 16];
    let lanes = &mut lanes[..widths.len()];
    for (lane, &width) in lanes.iter_mut().zip(widths) {
        lane.width = width;
        lane.need = true;
    }
    let stride = widths.len() * per;
    let full = (1u32 << widths.len()) - 1;
    let (mut pos, mut done, mut idle) = (0, 0u32, 0);
    // Where symbol `pos` of lane 0 goes; lane j's is `per * j` further on.
    let mut at = 0;
    while pos < blocks * per {
        let (mut taken, mut moved) = (0, false);
        for (j, lane) in lanes.iter_mut().enumerate() {
            let bit = 1 << j;
            let before = taken;
            if !lane.stalled {
                lane.step(t);
            }
            let waiting = lane.out.is_some() && done & bit != 0;
            // A lane that has delivered its last symbol takes no more bytes: they are the others'.
            let over = done & bit != 0 && pos + 1 == blocks * per;
            if lane.need && !waiting && !over && taken < ROUND_BYTES {
                // Past the end nothing arrives.
                if let Some(b) = fetch(j) {
                    lane.latch = Some(b);
                    taken += 1;
                }
            }
            lane.stalled = (lane.need && before >= ROUND_BYTES) || waiting;
            if !lane.stalled
                && let Some(sym) = lane.out.take()
            {
                records[at + j * per] = sym;
                done |= bit;
                moved = true;
            }
        }
        if done == full {
            pos += 1;
            at += if pos.is_multiple_of(per) {
                stride - per + 1
            } else {
                1
            };
            done = 0;
            moved = true;
        }
        // Nothing read and nothing delivered for a few rounds: no lane can go on.
        idle = if taken > 0 || moved { 0 } else { idle + 1 };
        if idle > 3 {
            return Err(Error("the stream ends early or is corrupt"));
        }
    }
    Ok(())
}

// AVX2.

/// Whether `VICTORY_BCPACK_SCALAR=1` forces the scalar path.
fn scalar_forced_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

/// Whether the AVX2 paths (the lane schedule, the block packing) run on this
/// CPU. `VICTORY_BCPACK_SCALAR=1` forces the scalar path for debugging.
fn accelerated() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if scalar_forced_from(std::env::var_os("VICTORY_BCPACK_SCALAR").as_deref()) {
            return false;
        }
        #[cfg(target_arch = "x86_64")]
        {
            avx2::usable()
                && std::arch::is_x86_feature_detected!("sse4.1")
                && std::arch::is_x86_feature_detected!("ssse3")
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            false
        }
    })
}

/// The lanes of a stream into `records`: the AVX2 schedule when `fast`, else
/// [`lanes_scalar`]. `records` must carry at least [`RECORD_SLACK`] trailing bytes.
fn lanes(
    t: &Tables,
    widths: &[u8],
    per: usize,
    blocks: usize,
    src: &[u8],
    records: &mut [u8],
    fast: bool,
) -> Result<(), Error> {
    if fast && avx2::usable() {
        let mut vector_lanes = Lanes::new(widths, per, src);
        return vector_lanes.run(t, records, blocks, true);
    }
    let mut next = src.iter().copied();
    let records_len = blocks * widths.len() * per;
    lanes_scalar(
        t,
        widths,
        per,
        blocks,
        |_| next.next(),
        &mut records[..records_len],
    )
}

/// SIMD block packing on AVX2 (SSE4.1 and SSSE3 with it).
#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::*;
    use std::arch::x86_64::*;

    // Block packing.

    /// A field of `width` bits (64: all of them) into the 128-bit block,
    /// from bit `at`.
    #[inline]
    fn put(lo: &mut u64, hi: &mut u64, value: u64, width: u8, at: u8) {
        if at >= 128 {
            return;
        }
        let value = if width == 64 {
            value
        } else {
            value & ((1u64 << width) - 1)
        };
        if at < 64 {
            *lo |= value << at;
            *hi |= (value >> (63 - at)) >> 1;
        } else {
            *hi |= value << (at - 64);
        }
    }

    /// The 2-bit BC1 codes of the 16 index values.
    const CODE1: [u8; 16] = [0, 2, 3, 1, 0, 2, 3, 1, 0, 2, 3, 1, 0, 2, 3, 1];
    /// The 3-bit BC4 codes of the 16 index values.
    const CODE3: [u8; 16] = [0, 2, 3, 4, 5, 6, 7, 1, 0, 2, 3, 4, 5, 6, 7, 1];
    /// Pairs of 2-, 3- and 4-bit codes summed by `pmaddubsw`.
    const PAIRS2: [u8; 16] = [1, 4, 1, 4, 1, 4, 1, 4, 1, 4, 1, 4, 1, 4, 1, 4];
    const PAIRS3: [u8; 16] = [1, 8, 1, 8, 1, 8, 1, 8, 1, 8, 1, 8, 1, 8, 1, 8];
    const PAIRS4: [u8; 16] = [1, 16, 1, 16, 1, 16, 1, 16, 1, 16, 1, 16, 1, 16, 1, 16];
    /// Pairs of those summed by `pmaddwd`: 8, 12 and 16 bits a lane.
    const QUADS2: [i16; 8] = [1, 16, 1, 16, 1, 16, 1, 16];
    const QUADS3: [i16; 8] = [1, 64, 1, 64, 1, 64, 1, 64];
    const QUADS4: [i16; 8] = [1, 256, 1, 256, 1, 256, 1, 256];

    /// Four 32-bit lanes of codes, each `S` bits wide, into one word.
    #[target_feature(enable = "sse4.1")]
    unsafe fn codes_word<const S: i32>(quads: __m128i) -> u64 {
        // Four 16-bit lanes: already the word, as the low halves of the 32-bit lanes.
        if S == 16 {
            let packed = _mm_shuffle_epi8(
                quads,
                _mm_setr_epi8(
                    0, 1, 4, 5, 8, 9, 12, 13, -128, -128, -128, -128, -128, -128, -128, -128,
                ),
            );
            return _mm_cvtsi128_si64(packed) as u64;
        }
        let m = 1i64 << S;
        let even = _mm_mul_epu32(quads, _mm_set_epi64x(m, 1));
        let odd = _mm_mul_epu32(_mm_srli_epi64(quads, 32), _mm_set_epi64x(m * m, m));
        let both = _mm_add_epi64(even, odd);
        let high = _mm_unpackhi_epi64(both, _mm_setzero_si128());
        _mm_cvtsi128_si64(_mm_add_epi64(both, _mm_slli_epi64(high, S))) as u64
    }

    /// Sixteen codes of 2, 3 or 4 bits (bytes below 2^bits), from bit 0.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pack_codes(bytes: __m128i, bits: u8) -> u64 {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let (pairs, quads) = match bits {
                2 => (PAIRS2.as_ptr(), QUADS2.as_ptr()),
                3 => (PAIRS3.as_ptr(), QUADS3.as_ptr()),
                _ => (PAIRS4.as_ptr(), QUADS4.as_ptr()),
            };
            let pairs = _mm_maddubs_epi16(bytes, _mm_loadu_si128(pairs as *const _));
            let quads = _mm_madd_epi16(pairs, _mm_loadu_si128(quads as *const _));
            match bits {
                2 => codes_word::<8>(quads),
                3 => codes_word::<12>(quads),
                _ => codes_word::<16>(quads),
            }
        }
    }

    /// The low bytes of sixteen words.
    #[target_feature(enable = "sse4.1")]
    unsafe fn low_bytes(words: *const i16) -> __m128i {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let low = _mm_set1_epi16(0xff);
            let (a, b) = (
                _mm_loadu_si128(words as *const _),
                _mm_loadu_si128(words.add(8) as *const _),
            );
            _mm_packus_epi16(_mm_and_si128(a, low), _mm_and_si128(b, low))
        }
    }

    /// Sixteen indices of `bits` bits as BC6H and BC7 write them: one bit
    /// less at pixel 0 and, from each anchor (`second`, `third`; 16 for
    /// none) on, one more.
    #[inline]
    fn anchored(packed: u64, bits: u8, second: u8, third: u8) -> u64 {
        // The anchors in pixel order.
        let (second, third) = if third < second {
            (third, second)
        } else {
            (second, third)
        };
        let low = (1u64 << (bits - 1)) - 1;
        let w = u32::from(bits);
        // Before the second anchor (everywhere without one): pixel 0 keeps
        // its low bits, the rest move one bit down.
        let below = if second < 16 {
            (1u64 << (w * u32::from(second))) - 1
        } else {
            !0
        };
        let mut r = (packed & below) >> 1 & !low | packed & low;
        if second < 16 {
            // The anchor loses its top bit where it stands; what follows
            // moves down one more, and again past the third anchor.
            let at = w * u32::from(second);
            r |= (packed >> at & low) << (at - 1);
            let after = at + w;
            let mask = if third < 16 {
                (1u64 << (w * u32::from(third) - after)) - 1
            } else {
                !0
            };
            if after < 64 {
                r |= (packed >> after & mask) << (after - 2);
            }
            if third < 16 {
                let at = w * u32::from(third);
                r |= (packed >> at & low) << (at - 2);
                if at + w < 64 {
                    r |= packed >> (at + w) << (at + w - 3);
                }
            }
        }
        r
    }

    /// [`bc4_alpha`]: the endpoints are kept 128 below their stored value.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pack_alpha(e0: u8, e1: u8, ix: *const u8, out: *mut u8) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let codes = _mm_shuffle_epi8(
                _mm_loadu_si128(CODE3.as_ptr() as *const _),
                _mm_loadu_si128(ix as *const _),
            );
            let value = u64::from(e0) | u64::from(e1) << 8 | pack_codes(codes, 3) << 16;
            (out as *mut u64).write_unaligned(value.to_le());
        }
    }

    /// [`bc1_color`].
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pack_color(ep: &[u8], ix: *const u8, out: *mut u8) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let c0 = u16::from(ep[0]) << 11 | u16::from(ep[1]) << 5 | u16::from(ep[2]);
            let c1 = u16::from(ep[3]) << 11 | u16::from(ep[4]) << 5 | u16::from(ep[5]);
            let codes = _mm_shuffle_epi8(
                _mm_loadu_si128(CODE1.as_ptr() as *const _),
                _mm_loadu_si128(ix as *const _),
            );
            let value = u64::from(c0) | u64::from(c1) << 16 | pack_codes(codes, 2) << 32;
            (out as *mut u64).write_unaligned(value.to_le());
        }
    }

    /// [`pairs`] for eight symbols: two 3-bit residuals each from `rank`
    /// (64 entries), added to the reference's mod 8.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pairs(rank: &[u8; 64], s: *const u8, reference: *const u8, ix: *mut u8) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let syms = _mm_and_si128(_mm_loadl_epi64(s as *const _), _mm_set1_epi8(63));
            let lo = _mm_and_si128(syms, _mm_set1_epi8(15));
            let hi = _mm_and_si128(_mm_srli_epi16(syms, 4), _mm_set1_epi8(15));
            // Four tables of sixteen, by the symbol's top two bits.
            let table = |k: usize| _mm_loadu_si128(rank.as_ptr().add(16 * k) as *const _);
            let v = _mm_shuffle_epi8(table(0), lo);
            let v = _mm_blendv_epi8(
                v,
                _mm_shuffle_epi8(table(1), lo),
                _mm_cmpeq_epi8(hi, _mm_set1_epi8(1)),
            );
            let v = _mm_blendv_epi8(
                v,
                _mm_shuffle_epi8(table(2), lo),
                _mm_cmpeq_epi8(hi, _mm_set1_epi8(2)),
            );
            let v = _mm_blendv_epi8(
                v,
                _mm_shuffle_epi8(table(3), lo),
                _mm_cmpeq_epi8(hi, _mm_set1_epi8(3)),
            );
            let seven = _mm_set1_epi8(7);
            let pairs = _mm_unpacklo_epi8(
                _mm_and_si128(v, seven),
                _mm_and_si128(_mm_srli_epi16(v, 4), seven),
            );
            let sum = _mm_add_epi8(pairs, _mm_loadu_si128(reference as *const _));
            _mm_storeu_si128(ix as *mut _, _mm_and_si128(sum, seven));
        }
    }

    /// [`quads`] for four symbols: four 2-bit residuals each from `rank`
    /// (256 entries), added to the reference's mod 4.
    #[target_feature(enable = "sse4.1")]
    unsafe fn quads(rank: &[u8; 256], s: *const u8, reference: *const u8, ix: *mut u8) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let ranks = [
                rank[usize::from(*s)],
                rank[usize::from(*s.add(1))],
                rank[usize::from(*s.add(2))],
                rank[usize::from(*s.add(3))],
            ];
            let v = _mm_cvtsi32_si128(i32::from_le_bytes(ranks));
            let three = _mm_set1_epi8(3);
            let a = _mm_and_si128(v, three);
            let b = _mm_and_si128(_mm_srli_epi16(v, 2), three);
            let c = _mm_and_si128(_mm_srli_epi16(v, 4), three);
            let d = _mm_and_si128(_mm_srli_epi16(v, 6), three);
            let ab = _mm_unpacklo_epi8(a, b);
            let cd = _mm_unpacklo_epi8(c, d);
            // `_MM_SHUFFLE(3, 1, 2, 0)`: dwords 0, 2, 1, 3.
            let quads = _mm_shuffle_epi32(_mm_unpacklo_epi64(ab, cd), 0xd8);
            let sum = _mm_add_epi8(quads, _mm_loadu_si128(reference as *const _));
            _mm_storeu_si128(ix as *mut _, _mm_and_si128(sum, three));
        }
    }

    /// A zigzag residual added to its reference, mod 2^bits.
    #[inline]
    fn zz_add(v: u8, bits: u32, r: u8) -> u8 {
        let mask = ((1u16 << bits) - 1) as u8;
        zz(v, bits).wrapping_add(r) & mask
    }

    /// BC1's endpoint widths.
    const BC1_EP: [u32; 6] = [5, 6, 5, 5, 6, 5];
    /// BC3's endpoints: the symbol and the width of each.
    const BC3_EP: [(usize, u32); 8] = [
        (14, 5),
        (16, 6),
        (18, 5),
        (15, 5),
        (17, 6),
        (19, 5),
        (4, 8),
        (5, 8),
    ];

    /// [`plain`] for BC1, BC3, BC4 and BC5: the endpoints one by one, the
    /// indices eight symbols at a time and the codes packed by sums.
    unsafe fn plain<'a>(
        t: &Tables,
        bc: u8,
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
    ) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let (dictionary, w): (&[Plain], &Widths) = match bc {
                1 => (&t.bc1, &BC1),
                3 => (&t.bc3, &BC3),
                4 => (&t.bc4, &BC4),
                _ => (&t.bc5, &BC5),
            };
            let mut history = vec![Plain::default(); HISTORY];
            let zero = Plain::default();
            for (i, (s, block)) in records.zip(out).enumerate() {
                let (ep_ref, ix_ref) = references(s, w.paired);
                let r = pick(i, ep_ref, &history, dictionary, &zero);
                let rx = pick(i, ix_ref, &history, dictionary, &zero);
                let mut v = Plain::default();
                match bc {
                    1 => {
                        for k in 0..6 {
                            v.ep[k] = zz_add(s[2 + k], BC1_EP[k], r.ep[k]);
                        }
                        quads(
                            &t.rank1,
                            s.as_ptr().add(8),
                            rx.ix.as_ptr(),
                            v.ix.as_mut_ptr(),
                        );
                    }
                    3 => {
                        for (k, &(at, bits)) in BC3_EP.iter().enumerate() {
                            v.ep[k] = zz_add(s[at], bits, r.ep[k]);
                        }
                        pairs(
                            &t.rank3a,
                            s.as_ptr().add(6),
                            rx.ix.as_ptr(),
                            v.ix.as_mut_ptr(),
                        );
                        quads(
                            &t.rank3c,
                            s.as_ptr().add(20),
                            rx.ix.as_ptr().add(16),
                            v.ix.as_mut_ptr().add(16),
                        );
                    }
                    4 => {
                        v.ep[0] = zz_add(s[2], 8, r.ep[0]);
                        v.ep[1] = zz_add(s[3], 8, r.ep[1]);
                        pairs(
                            &t.rank4,
                            s.as_ptr().add(4),
                            rx.ix.as_ptr(),
                            v.ix.as_mut_ptr(),
                        );
                    }
                    _ => {
                        for k in 0..4 {
                            v.ep[k] = zz_add(s[4 + k], 8, r.ep[k]);
                        }
                        pairs(
                            &t.rank5,
                            s.as_ptr().add(8),
                            rx.ix.as_ptr(),
                            v.ix.as_mut_ptr(),
                        );
                        pairs(
                            &t.rank5,
                            s.as_ptr().add(16),
                            rx.ix.as_ptr().add(16),
                            v.ix.as_mut_ptr().add(16),
                        );
                    }
                }
                history[i % HISTORY] = v;
                let block = block.as_mut_ptr();
                match bc {
                    1 => pack_color(&v.ep, v.ix.as_ptr(), block),
                    3 => {
                        pack_alpha(v.ep[6] ^ 0x80, v.ep[7] ^ 0x80, v.ix.as_ptr(), block);
                        pack_color(&v.ep, v.ix.as_ptr().add(16), block.add(8));
                    }
                    4 => pack_alpha(v.ep[0] ^ 0x80, v.ep[1] ^ 0x80, v.ix.as_ptr(), block),
                    _ => {
                        pack_alpha(v.ep[0] ^ 0x80, v.ep[1] ^ 0x80, v.ix.as_ptr(), block);
                        pack_alpha(
                            v.ep[2] ^ 0x80,
                            v.ep[3] ^ 0x80,
                            v.ix.as_ptr().add(16),
                            block.add(8),
                        );
                    }
                }
            }
        }
    }

    /// BC7's and BC6H's index residuals: the eight bytes at `s` give sixteen
    /// (the odd bits first for the first six bytes), added to the
    /// reference's at its own width and back to `bits` bits.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn index_residuals(
        s: *const u8,
        bits: u8,
        reference: *const i16,
        ref_bits: u8,
        ix: *mut i16,
    ) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let x = _mm_loadl_epi64(s as *const _);
            // A byte's bits at even places, in its low four.
            let compact = |v: __m128i| {
                let v = _mm_and_si128(_mm_or_si128(v, _mm_srli_epi16(v, 1)), _mm_set1_epi8(0x33));
                _mm_and_si128(_mm_or_si128(v, _mm_srli_epi16(v, 2)), _mm_set1_epi8(0x0f))
            };
            let five = _mm_set1_epi8(0x55);
            let even = compact(_mm_and_si128(x, five));
            let odd = compact(_mm_and_si128(_mm_srli_epi16(x, 1), five));
            // The zigzag: (u >> 1) ^ -(u & 1).
            let zigzag = |u: __m128i| {
                let neg = _mm_sub_epi8(_mm_setzero_si128(), _mm_and_si128(u, _mm_set1_epi8(1)));
                _mm_xor_si128(
                    _mm_and_si128(_mm_srli_epi16(u, 1), _mm_set1_epi8(0x7f)),
                    neg,
                )
            };
            let (even, odd) = (zigzag(even), zigzag(odd));
            let lo = _mm_unpacklo_epi8(odd, even);
            let hi = _mm_unpacklo_epi8(_mm_srli_si128(odd, 4), _mm_srli_si128(even, 4));
            // The last two bytes lead with the even bits.
            let hi = _mm_shuffle_epi8(
                hi,
                _mm_setr_epi8(
                    0, 1, 2, 3, 5, 4, 7, 6, -128, -128, -128, -128, -128, -128, -128, -128,
                ),
            );
            let (mut a, mut b) = (_mm_cvtepi8_epi16(lo), _mm_cvtepi8_epi16(hi));
            let up = _mm_cvtsi32_si128(i32::from(16 - bits));
            a = _mm_sll_epi16(a, up);
            b = _mm_sll_epi16(b, up);
            if ref_bits != 0 && ref_bits <= 16 {
                let up = _mm_cvtsi32_si128(i32::from(16 - ref_bits));
                a = _mm_add_epi16(a, _mm_sll_epi16(_mm_loadu_si128(reference as *const _), up));
                b = _mm_add_epi16(
                    b,
                    _mm_sll_epi16(_mm_loadu_si128(reference.add(8) as *const _), up),
                );
            }
            let down = _mm_cvtsi32_si128(i32::from(16 - bits));
            _mm_storeu_si128(ix as *mut _, _mm_sra_epi16(a, down));
            _mm_storeu_si128(ix.add(8) as *mut _, _mm_sra_epi16(b, down));
        }
    }

    /// A BC7 block: the fields of its control code's layout, then its index
    /// sets.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pack_bc7(ep: &Bc7Ep, ix: &Bc7Ix, layout: &Bc7Pack, out: &mut [u8]) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let rows = ep.rows.as_flattened();
            let (mut lo, mut hi) = (0u64, 0u64);
            for &(value, width, at) in &layout.header[..usize::from(layout.counts[0])] {
                put(&mut lo, &mut hi, u64::from(value), width, at);
            }
            for &(word, shift, at) in &layout.ends[..usize::from(layout.counts[1])] {
                put(
                    &mut lo,
                    &mut hi,
                    u64::from(rows[usize::from(word)] >> shift),
                    16 - shift,
                    at,
                );
            }
            for &(word, shift, at) in &layout.ps[..usize::from(layout.counts[2])] {
                put(
                    &mut lo,
                    &mut hi,
                    u64::from(rows[usize::from(word)] >> shift & 1),
                    1,
                    at,
                );
            }
            for &(set, bits, at, second, third) in &layout.sets[..usize::from(layout.counts[3])] {
                let codes = _mm_and_si128(
                    low_bytes(ix.ix[usize::from(set)].as_ptr()),
                    _mm_set1_epi8((1 << bits) - 1),
                );
                put(
                    &mut lo,
                    &mut hi,
                    anchored(pack_codes(codes, bits), bits, second, third),
                    64,
                    at,
                );
            }
            out.copy_from_slice(&(u128::from(lo) | u128::from(hi) << 64).to_le_bytes());
        }
    }

    /// A BC6H block: the mode's runs, then the indices.
    #[target_feature(enable = "sse4.1,ssse3")]
    unsafe fn pack_bc6(
        ep: &Bc6Ep,
        ix: &Bc6Ix,
        part: u8,
        two: bool,
        anchor: u8,
        layout: &Bc6Pack,
        out: &mut [u8],
    ) {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let e = ep.e.as_flattened();
            let (mut lo, mut hi) = (0u64, 0u64);
            let (code, width) = BC6_CODE[usize::from(ix.mode)];
            put(&mut lo, &mut hi, code, width as u8, 0);
            for &(word, shift, width, at) in &layout.runs[..usize::from(layout.n_runs)] {
                let value = if word == PARTITION {
                    u64::from(part)
                } else {
                    u64::from((e[usize::from(word)] ^ 0x8000) >> shift)
                };
                put(&mut lo, &mut hi, value, width, at);
            }
            // The indices ride half their range up; the anchor's, with
            // pixel 0's, one bit less.
            let bits = bc6_index_bits(ix.mode);
            let raise = _mm_set1_epi16(1 << (bits - 1));
            let low = _mm_set1_epi16(0xff);
            let (a, b) = (
                _mm_loadu_si128(ix.ix.as_ptr() as *const _),
                _mm_loadu_si128(ix.ix.as_ptr().add(8) as *const _),
            );
            let codes = _mm_packus_epi16(
                _mm_and_si128(_mm_add_epi16(a, raise), low),
                _mm_and_si128(_mm_add_epi16(b, raise), low),
            );
            let codes = _mm_and_si128(codes, _mm_set1_epi8((1 << bits) - 1));
            put(
                &mut lo,
                &mut hi,
                anchored(
                    pack_codes(codes, bits),
                    bits,
                    if two { anchor } else { 16 },
                    16,
                ),
                64,
                layout.indices_at,
            );
            out.copy_from_slice(&(u128::from(lo) | u128::from(hi) << 64).to_le_bytes());
        }
    }

    /// Two bytes' bits interleaved, the first's on the even bits.
    #[inline]
    fn wide(a: u8, b: u8) -> u16 {
        let mut x = u32::from(a) | u32::from(b) << 16;
        x = (x | x << 4) & 0x0f0f_0f0f;
        x = (x | x << 2) & 0x3333_3333;
        x = (x | x << 1) & 0x5555_5555;
        (x | x >> 15) as u16
    }

    /// [`bc7`] with the index residuals and the packing in vectors.
    unsafe fn bc7<'a>(
        t: &Tables,
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
    ) -> Result<(), Error> {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let mut history = vec![(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
            let zero = (Bc7Ep::default(), Bc7Ix::default());
            for (i, (s, block)) in records.zip(out).enumerate() {
                let (ep_ref, ix_ref) = references(s, true);
                let code = usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31);
                let ctrl = t.ctrl7[code];
                if ctrl == 0 {
                    return Err(Error("unused BC7 control code"));
                }
                let mode = usize::from(ctrl & 7);
                let subsets = usize::from((ctrl & 0xff) >> 6);
                let prec = bc7_precision(ctrl);
                let three = subsets == 3;
                let (or0, if3) = (
                    |v: u8| if three { 0 } else { v },
                    |v: u8| if three { v } else { 0 },
                );
                let stored = [
                    [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
                    [
                        s[12],
                        s[13],
                        s[14],
                        s[15],
                        s[16],
                        s[17],
                        or0(s[18]),
                        or0(s[19]),
                    ],
                    [
                        s[20],
                        s[21],
                        if3(s[10]),
                        if3(s[11]),
                        if3(s[18]),
                        if3(s[19]),
                        0,
                        0,
                    ],
                ];
                let r = &pick(i, ep_ref, &history, &t.bc7, &zero).0;
                let mut ep = Bc7Ep {
                    ctrl,
                    ..Default::default()
                };
                // Rows the reference lacks build on its first row.
                let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
                for c in 0..if prec[3] > 0 { 8 } else { 6 } {
                    let p = prec[c / 2];
                    if p == 0 {
                        continue;
                    }
                    let mask = 0xffffu16 << (16 - p);
                    for (row, st) in stored.iter().enumerate().take(subsets) {
                        let v = st[c];
                        let residual =
                            (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                        let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                        ep.rows[row][c] = base.wrapping_add(residual);
                    }
                }
                let rx = &pick(i, ix_ref, &history, &t.bc7, &zero).1;
                let bits = BC7_INDEX[mode];
                let mut ix = Bc7Ix {
                    bits,
                    ..Default::default()
                };
                for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
                    if bits[set] == 0 {
                        continue;
                    }
                    let bytes = [
                        s[offsets[0]],
                        s[offsets[0] + 1],
                        s[offsets[1]],
                        s[offsets[1] + 1],
                        s[offsets[2]],
                        s[offsets[2] + 1],
                        s[offsets[3]],
                        s[offsets[3] + 1],
                    ];
                    index_residuals(
                        bytes.as_ptr(),
                        bits[set],
                        rx.ix[set].as_ptr(),
                        rx.bits[set],
                        ix.ix[set].as_mut_ptr(),
                    );
                }
                history[i % HISTORY] = (ep, ix);
                pack_bc7(&ep, &ix, &t.bc7_pack[code], block);
            }
            Ok(())
        }
    }

    /// [`bc6`] with the index residuals and the packing in vectors.
    unsafe fn bc6<'a>(
        t: &Tables,
        records: impl Iterator<Item = &'a [u8]>,
        out: impl Iterator<Item = &'a mut [u8]>,
    ) -> Result<(), Error> {
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            let dictionary = &t.bc6;
            let mut history = vec![(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
            let zero = (
                Bc6Ep::default(),
                Bc6Ix {
                    mode: 11,
                    ..Default::default()
                },
            );
            let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
            for (i, (s, block)) in records.zip(out).enumerate() {
                let (ep_ref, ix_ref) = references(s, true);
                let mode = s[30].wrapping_add(1);
                if !(1..=14).contains(&mode) {
                    return Err(Error("BC6H mode out of range"));
                }
                let two = mode < 11;
                let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
                let e0 = [wide(s[4], s[5]), wide(s[6], s[7]), wide(s[8], s[9])].map(z);
                let e1 = [wide(s[10], s[11]), wide(s[12], s[13]), wide(s[14], s[15])].map(z);
                let (e2, e3) = if two {
                    (
                        [s[16], s[18], s[20]].map(|v| z(v.into())),
                        [s[17], s[19], s[21]].map(|v| z(v.into())),
                    )
                } else {
                    (e0, e1)
                };
                let r = &pick(i, ep_ref, &history, dictionary, &zero).0;
                let mut ep = Bc6Ep::default();
                // Endpoint 0 at the base precision, the others per channel; the
                // reference is cut by the mask after the sum.
                let mask = |sh: u32| 0xffffu16 << sh;
                for ((e, &r), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
                    *e = r.wrapping_add(res << shift[0]) & mask(shift[0]);
                }
                for (k, res) in [e1, e2, e3]
                    .iter()
                    .enumerate()
                    .take(if two { 3 } else { 1 })
                {
                    for c in 0..3 {
                        ep.e[k + 1][c] =
                            r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c]) & mask(shift[1 + c]);
                    }
                }
                if !two {
                    for c in 0..3 {
                        ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
                    }
                    ep.e[3] = ep.e[1];
                }
                let rx = &pick(i, ix_ref, &history, dictionary, &zero).1;
                let bits = bc6_index_bits(mode);
                let mut ix = Bc6Ix {
                    mode,
                    ..Default::default()
                };
                index_residuals(
                    s[22..30].as_ptr(),
                    bits,
                    rx.ix.as_ptr(),
                    bc6_index_bits(rx.mode),
                    ix.ix.as_mut_ptr(),
                );
                history[i % HISTORY] = (ep, ix);
                let part = s[31] & 31;
                pack_bc6(
                    &ep,
                    &ix,
                    part,
                    two,
                    if two { ANCHOR2[usize::from(part)] } else { 0 },
                    &t.bc6_pack[usize::from(mode)],
                    block,
                );
            }
            Ok(())
        }
    }

    /// The blocks from the records as the scalar paths give them.
    ///
    /// # Safety
    /// AVX2, SSE4.1 and SSSE3.
    pub unsafe fn blocks(
        bc: u8,
        records: &[u8],
        stride: usize,
        dst: &mut [u8],
        block: usize,
        t: &Tables,
    ) -> Result<(), Error> {
        let (records, out) = (records.chunks_exact(stride), dst.chunks_exact_mut(block));
        // SAFETY: the caller's SSE4.1 and SSSE3.
        unsafe {
            match bc {
                1 | 3 | 4 | 5 => {
                    plain(t, bc, records, out);
                    Ok(())
                }
                6 => bc6(t, records, out),
                _ => bc7(t, records, out),
            }
        }
    }

    /// A BC7 block packed from its endpoints and indices is what the bit
    /// writer gives for every mode, with and without rotation.
    #[cfg(test)]
    #[test]
    fn bc7_blocks_match_the_bit_writer() {
        if !accelerated() {
            return;
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as i16
        };
        for &ctrl in &[
            0x0044u16, 0x0046, 0x0387, 0x0341, 0x0041, 0x0040, 0x00c5, 0x0145,
        ] {
            let layout = Bc7Pack::new(ctrl);
            for _ in 0..2000 {
                let mut ep = Bc7Ep {
                    ctrl,
                    ..Default::default()
                };
                for v in ep.rows.iter_mut().flatten() {
                    *v = (rnd() as u16) & 0x7fff;
                }
                let mut ix = Bc7Ix {
                    bits: BC7_INDEX[usize::from(ctrl & 7)],
                    ..Default::default()
                };
                for v in ix.ix.iter_mut().flatten() {
                    *v = rnd() & 7;
                }
                let (mut fast, mut slow) = ([0u8; 16], [0u8; 16]);
                // SAFETY: test.
                unsafe { pack_bc7(&ep, &ix, &layout, &mut fast) };
                bc7_pack(&ep, &ix, bc7_precision(ctrl), &mut slow);
                assert_eq!(fast, slow, "ctrl {ctrl:#06x}");
            }
        }
    }

    /// [`anchored`] is the bit writer's layout of sixteen indices, for every
    /// anchor shape the formats have.
    #[cfg(test)]
    #[test]
    fn anchored_indices_match_the_bit_writer() {
        if !accelerated() {
            return;
        }
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for bits in [2u8, 3, 4] {
            // The formats' shapes: a third anchor only with 3-bit (BC7's one-subset... no: two- and three-bit) sets.
            let anchors: Vec<(u8, u8)> = if bits == 4 {
                (2..16).map(|a| (a, 16)).chain([(16, 16)]).collect()
            } else {
                (2..16)
                    .flat_map(|a| [(a, 16)])
                    .chain((3..16).flat_map(|b| (2..b).flat_map(move |a| [(a, b), (b, a)])))
                    .chain([(16, 16)])
                    .collect()
            };
            for &(second, third) in &anchors {
                for _ in 0..500 {
                    let values: [u16; 16] =
                        std::array::from_fn(|_| u16::from(rnd()) & ((1 << bits) - 1));
                    let mut w = Bits::default();
                    for (p, &v) in values.iter().enumerate() {
                        let n = u32::from(bits)
                            - u32::from(
                                p == 0 || p == usize::from(second) || p == usize::from(third),
                            );
                        w.put(u64::from(v), n);
                    }
                    let want = w.v as u64;
                    // SAFETY: test.
                    let got = unsafe {
                        let (a, b) = (
                            _mm_loadu_si128(values.as_ptr() as *const _),
                            _mm_loadu_si128(values.as_ptr().add(8) as *const _),
                        );
                        let codes =
                            _mm_and_si128(_mm_packus_epi16(a, b), _mm_set1_epi8((1 << bits) - 1));
                        anchored(pack_codes(codes, bits), bits, second, third)
                    };
                    assert_eq!(
                        got, want,
                        "bits {bits} second {second} third {third} values {values:?}"
                    );
                }
            }
        }
    }

    /// [`index_residuals`] is the scalar loop over the bytes, for every
    /// index width and reference width.
    #[cfg(test)]
    #[test]
    fn index_residuals_match_the_scalar_loop() {
        if !accelerated() {
            return;
        }
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for bits in [2u8, 3, 4] {
            for ref_bits in [0u8, 2, 3, 4] {
                for _ in 0..2000 {
                    let s: [u8; 8] = std::array::from_fn(|_| rnd());
                    let reference: [i16; 16] = std::array::from_fn(|_| i16::from(rnd()) - 128);
                    let mut got = [0i16; 16];
                    // SAFETY: test.
                    unsafe {
                        index_residuals(
                            s.as_ptr(),
                            bits,
                            reference.as_ptr(),
                            ref_bits,
                            got.as_mut_ptr(),
                        )
                    };
                    let mut want = [0i16; 16];
                    for k in 0..8 {
                        for (h, v) in nibbles(s[k], k < 6).into_iter().enumerate() {
                            let p = 2 * k + h;
                            want[p] = add_index(v, bits, reference[p], ref_bits);
                        }
                    }
                    assert_eq!(
                        got, want,
                        "bits {bits} ref {ref_bits} s {s:02x?} ref {reference:?}"
                    );
                }
            }
        }
    }
}

// Blocks.

/// The record's endpoint and index references.
fn references(s: &[u8], paired: bool) -> (usize, usize) {
    let (d, ix) = if paired {
        (interleave(s[0], s[1]), interleave(s[2], s[3]))
    } else {
        (s[0], s[1])
    };
    let delta = (d >> 1) ^ (d & 1).wrapping_neg();
    (usize::from(ix.wrapping_add(delta)), usize::from(ix))
}

/// Two 4-bit symbols, the first on the even bits.
fn interleave(a: u8, b: u8) -> u8 {
    let spread = |v: u8| (0..4).fold(0, |acc, k| acc | (v >> k & 1) << (2 * k));
    spread(a) | spread(b) << 1
}

/// Block `i`'s reference `r`: 0 none, else `r` blocks back, before the first
/// block into the dictionary.
fn pick<'a, T>(i: usize, r: usize, history: &'a [T], dictionary: &'a [T], zero: &'a T) -> &'a T {
    match r {
        0 => zero,
        r if r <= i => &history[(i - r) % HISTORY],
        r => &dictionary[r - i - 1],
    }
}

/// Zigzag residual (0, -1, 1, -2, ...) modulo 2^bits.
fn zz(v: u8, bits: u32) -> u8 {
    let mask = ((1u32 << bits) - 1) as u8;
    ((v >> 1) ^ if v & 1 != 0 { mask } else { 0 }) & mask
}

/// Element widths of the plain formats' endpoints and indices.
struct Widths {
    ep: [u8; 8],
    ix: [u8; 32],
    paired: bool,
}

const fn widths(ep: [u8; 8], ix3: usize, ix2: usize, paired: bool) -> Widths {
    let mut ix = [0; 32];
    let mut k = 0;
    while k < ix3 + ix2 {
        ix[k] = if k < ix3 { 3 } else { 2 };
        k += 1;
    }
    Widths { ep, ix, paired }
}

const BC1: Widths = widths([5, 6, 5, 5, 6, 5, 0, 0], 0, 16, false);
const BC3: Widths = widths([5, 6, 5, 5, 6, 5, 8, 8], 16, 16, true);
const BC4: Widths = widths([8, 8, 0, 0, 0, 0, 0, 0], 16, 0, false);
const BC5: Widths = widths([8, 8, 8, 8, 0, 0, 0, 0], 32, 0, true);

fn plain<'a>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    dictionary: &[Plain],
    w: &Widths,
    residual: impl Fn(&[u8]) -> Plain,
    pack: fn(&Plain, &mut [u8]),
) -> Result<(), Error> {
    let mut history = vec![Plain::default(); HISTORY];
    let zero = Plain::default();
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, w.paired);
        let ep_ref = &pick(i, ep_ref, &history, dictionary, &zero).ep;
        let ix_ref = &pick(i, ix_ref, &history, dictionary, &zero).ix;
        let mut v = residual(s);
        for ((v, r), bits) in v.ep.iter_mut().zip(ep_ref).zip(w.ep) {
            *v = v.wrapping_add(*r) & ((1u16 << bits) - 1) as u8;
        }
        for ((v, r), bits) in v.ix.iter_mut().zip(ix_ref).zip(w.ix) {
            *v = v.wrapping_add(*r) & ((1u8 << bits) - 1);
        }
        history[i % HISTORY] = v;
        pack(&v, block);
    }
    Ok(())
}

/// 2-bit index residuals: one symbol per 2x2 quad.
fn quads(rank: &[u8; 256], s: &[u8], ix: &mut [u8]) {
    for (q, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym)];
        let base = (q >> 1) * 8 + (q & 1) * 2;
        for (k, p) in [0, 1, 4, 5].into_iter().enumerate() {
            ix[base + p] = v >> (2 * k) & 3;
        }
    }
}

/// 3-bit index residuals: one symbol per two pixels in raster order.
fn pairs(rank: &[u8; 64], s: &[u8], ix: &mut [u8]) {
    for (k, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym & 63)];
        ix[2 * k] = v & 7;
        ix[2 * k + 1] = v >> 4 & 7;
    }
}

fn bc1_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    for (k, bits) in [5, 6, 5, 5, 6, 5].into_iter().enumerate() {
        v.ep[k] = zz(s[2 + k], bits);
    }
    quads(&t.rank1, &s[8..12], &mut v.ix);
    v
}

fn bc3_residual(t: &Tables, s: &[u8]) -> Plain {
    // Colour lanes carry each channel's two endpoints together.
    let mut v = Plain {
        ep: [
            zz(s[14], 5),
            zz(s[16], 6),
            zz(s[18], 5),
            zz(s[15], 5),
            zz(s[17], 6),
            zz(s[19], 5),
            zz(s[4], 8),
            zz(s[5], 8),
        ],
        ..Default::default()
    };
    pairs(&t.rank3a, &s[6..14], &mut v.ix[..16]);
    quads(&t.rank3c, &s[20..24], &mut v.ix[16..]);
    v
}

fn bc4_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    v.ep[..2].copy_from_slice(&[zz(s[2], 8), zz(s[3], 8)]);
    pairs(&t.rank4, &s[4..12], &mut v.ix[..16]);
    v
}

fn bc5_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    for k in 0..4 {
        v.ep[k] = zz(s[4 + k], 8);
    }
    pairs(&t.rank5, &s[8..24], &mut v.ix);
    v
}

/// Indices along the endpoint line -> BC1 and BC4 codes.
const BC1_CODE: [u32; 4] = [0, 2, 3, 1];
const BC4_CODE: [u64; 8] = [0, 2, 3, 4, 5, 6, 7, 1];

fn bc1_color(ep: &[u8], ix: &[u8], out: &mut [u8]) {
    let c0 = u16::from(ep[0]) << 11 | u16::from(ep[1]) << 5 | u16::from(ep[2]);
    let c1 = u16::from(ep[3]) << 11 | u16::from(ep[4]) << 5 | u16::from(ep[5]);
    let bits = (0..16).fold(0, |acc, p| {
        acc | BC1_CODE[usize::from(ix[p] & 3)] << (2 * p)
    });
    out[..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&bits.to_le_bytes());
}

/// BC4 half: endpoints are kept 128 below their stored value.
fn bc4_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
    let bits = (0..16).fold(0u64, |acc, p| {
        acc | BC4_CODE[usize::from(ix[p] & 7)] << (16 + 3 * p)
    });
    let v = u64::from(e0 ^ 0x80) | u64::from(e1 ^ 0x80) << 8 | bits;
    out[..8].copy_from_slice(&v.to_le_bytes());
}

fn bc1_pack(v: &Plain, out: &mut [u8]) {
    bc1_color(&v.ep, &v.ix, out);
}

fn bc3_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[6], v.ep[7], &v.ix[..16], &mut out[..8]);
    bc1_color(&v.ep, &v.ix[16..], &mut out[8..]);
}

fn bc4_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix, out);
}

fn bc5_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix[..16], &mut out[..8]);
    bc4_alpha(v.ep[2], v.ep[3], &v.ix[16..], &mut out[8..]);
}

/// A byte's even and odd bits as two zigzag-coded 4-bit residuals.
fn nibbles(b: u8, odd_first: bool) -> [i16; 2] {
    let half = |v: u8| (0..4).fold(0u8, |acc, k| acc | (v >> (2 * k) & 1) << k);
    let z = |u: u8| i16::from(u >> 1) ^ -i16::from(u & 1);
    let (even, odd) = (z(half(b)), z(half(b >> 1)));
    if odd_first { [odd, even] } else { [even, odd] }
}

/// Index residual plus reference, both left-aligned to 16 bits at their own
/// widths, back to `bits` bits (signed).
fn add_index(cur: i16, bits: u8, refv: i16, ref_bits: u8) -> i16 {
    let up = |v: i16, b: u8| {
        if b == 0 || b > 16 {
            0
        } else {
            (v as u16) << (16 - b)
        }
    };
    let sum = up(cur, bits).wrapping_add(up(refv, ref_bits)) as i16;
    if bits == 0 { 0 } else { sum >> (16 - bits) }
}

/// Little-endian bit writer for one 128-bit block.
#[derive(Default)]
struct Bits {
    v: u128,
    at: u32,
}

impl Bits {
    fn put(&mut self, value: u64, n: u32) {
        if n > 0 && self.at < 128 {
            self.v |= (u128::from(value) & ((1u128 << n) - 1)) << self.at;
        }
        self.at += n;
    }
}

// BC7.

/// Public BC7 anchor indices: second subset of two; second and third of three.
const ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
const ANCHOR3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
const ANCHOR3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// Endpoint bits of R G B A per mode (public), before p-bits and rotation.
const BC7_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
/// Index bits of the primary and secondary sets per mode.
const BC7_INDEX: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];

fn pbits(mode: u16) -> bool {
    matches!(mode, 0 | 1 | 3 | 6 | 7)
}

/// Channel rotation bits; only BC7 modes 4 and 5 have a rotation field.
fn rotation(ctrl: u16) -> usize {
    if matches!(ctrl & 7, 4 | 5) {
        usize::from(ctrl >> 3 & 3)
    } else {
        0
    }
}

/// Channel precisions: the p-bit is red's lowest bit; rotation swaps alpha
/// with the rotated channel.
fn bc7_precision(ctrl: u16) -> [u8; 4] {
    let (mode, rot) = (ctrl & 7, rotation(ctrl));
    let mut p = BC7_BITS[usize::from(mode)];
    if rot != 0 {
        p.swap(3, rot - 1);
    } else if pbits(mode) {
        p[0] += 1;
    }
    p
}

fn bc7<'a>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    t: &Tables,
) -> Result<(), Error> {
    let mut history = vec![(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
    let zero = (Bc7Ep::default(), Bc7Ix::default());
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, true);
        let ctrl = t.ctrl7[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)];
        if ctrl == 0 {
            return Err(Error("unused BC7 control code"));
        }
        let mode = usize::from(ctrl & 7);
        let subsets = usize::from((ctrl & 0xff) >> 6);
        let prec = bc7_precision(ctrl);
        let three = subsets == 3;
        let or0 = |v: u8| if three { 0 } else { v };
        let if3 = |v: u8| if three { v } else { 0 };
        let stored = [
            [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
            [
                s[12],
                s[13],
                s[14],
                s[15],
                s[16],
                s[17],
                or0(s[18]),
                or0(s[19]),
            ],
            [
                s[20],
                s[21],
                if3(s[10]),
                if3(s[11]),
                if3(s[18]),
                if3(s[19]),
                0,
                0,
            ],
        ];
        let r = &pick(i, ep_ref, &history, &t.bc7, &zero).0;
        let mut ep = Bc7Ep {
            ctrl,
            ..Default::default()
        };
        // Rows the reference lacks build on its first row.
        let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
        let columns = if prec[3] > 0 { 8 } else { 6 };
        for c in 0..columns {
            let p = prec[c / 2];
            if p == 0 {
                continue;
            }
            let mask = 0xffffu16 << (16 - p);
            for (row, st) in stored.iter().enumerate().take(subsets) {
                let v = st[c];
                let residual =
                    (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                ep.rows[row][c] = base.wrapping_add(residual);
            }
        }
        let bits = BC7_INDEX[mode];
        let rx = &pick(i, ix_ref, &history, &t.bc7, &zero).1;
        let mut ix = Bc7Ix {
            bits,
            ..Default::default()
        };
        for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
            if bits[set] == 0 {
                continue;
            }
            for (k, o) in offsets.into_iter().enumerate() {
                for (b, &byte) in s[o..o + 2].iter().enumerate() {
                    let pair = nibbles(byte, k < 3);
                    for (h, &v) in pair.iter().enumerate() {
                        let p = 4 * k + 2 * b + h;
                        ix.ix[set][p] = add_index(v, bits[set], rx.ix[set][p], rx.bits[set]);
                    }
                }
            }
        }
        history[i % HISTORY] = (ep, ix);
        bc7_pack(&ep, &ix, prec, block);
    }
    Ok(())
}

fn bc7_pack(ep: &Bc7Ep, ix: &Bc7Ix, prec: [u8; 4], out: &mut [u8]) {
    let ctrl = ep.ctrl;
    let mode = ctrl & 7;
    let subsets = usize::from((ctrl & 0xff) >> 6);
    let part = usize::from(ctrl >> 8 & 63);
    let rot = rotation(ctrl);
    let mut w = Bits::default();
    w.put(1 << mode, u32::from(mode) + 1);
    match mode {
        0 => w.put(part as u64, 4),
        1 | 2 | 3 | 7 => w.put(part as u64, 6),
        4 => {
            w.put(rot as u64, 2);
            w.put(u64::from(ctrl >> 5 & 1), 1);
        }
        5 => w.put(rot as u64, 2),
        _ => {}
    }
    let ends = 2 * subsets;
    let field = |row: usize, col: usize, p: u8| u64::from(ep.rows[row][col] >> (16 - p));
    let mut order = [0, 1, 2, 3];
    if rot != 0 {
        order.swap(3, rot - 1);
    }
    for ch in order {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        let drop = u32::from(ch == 0 && pbits(mode));
        for e in 0..ends {
            w.put(field(e / 2, 2 * ch + e % 2, p) >> drop, u32::from(p) - drop);
        }
    }
    match mode {
        1 => (0..subsets).for_each(|row| w.put(field(row, 0, prec[0]) & 1, 1)),
        m if pbits(m) => (0..ends).for_each(|e| w.put(field(e / 2, e % 2, prec[0]) & 1, 1)),
        _ => {}
    }
    let anchors: &[u8] = match subsets {
        2 => &[0, ANCHOR2[part]],
        3 => &[0, ANCHOR3A[part], ANCHOR3B[part]],
        _ => &[0],
    };
    let mut indices = |set: usize| {
        let bits = ix.bits[set];
        for (p, &v) in ix.ix[set].iter().enumerate() {
            let n = u32::from(bits) - u32::from(anchors.contains(&(p as u8)));
            w.put(u64::from(v as u16), n);
        }
    };
    match mode {
        4 => {
            indices(1);
            indices(0);
        }
        5 => {
            indices(0);
            indices(1);
        }
        _ => indices(0),
    }
    out.copy_from_slice(&w.v.to_le_bytes());
}

/// How a BC7 control code lays a block out: the fields before the indices
/// as (source, right shift, position), the source a word of `Bc7Ep::rows`
/// (row * 8 + column) or, for the mode's own bits and what follows them,
/// the value itself; then the index sets: (set, bits, position, the anchor
/// of subset 2 and of subset 3, 16 for none).
#[derive(Clone, Copy)]
struct Bc7Pack {
    header: [(u16, u8, u8); 3],
    ends: [(u8, u8, u8); 24],
    ps: [(u8, u8, u8); 6],
    sets: [(u8, u8, u8, u8, u8); 2],
    /// How many of each.
    counts: [u8; 4],
}

impl Bc7Pack {
    fn new(ctrl: u16) -> Bc7Pack {
        let mode = usize::from(ctrl & 7);
        let (part, rot) = (usize::from(ctrl >> 8 & 63), rotation(ctrl));
        let (prec, subsets) = (bc7_precision(ctrl), usize::from((ctrl & 0xff) >> 6));
        let mut pack = Bc7Pack {
            header: [(0, 0, 0); 3],
            ends: [(0, 0, 0); 24],
            ps: [(0, 0, 0); 6],
            sets: [(0, 0, 0, 16, 16); 2],
            counts: [0; 4],
        };
        let mut at = 0u8;
        pack.header[0] = (1 << mode, (mode + 1) as u8, at);
        at += mode as u8 + 1;
        pack.counts[0] = match mode {
            0 => {
                pack.header[1] = (part as u16, 4, at);
                at += 4;
                2
            }
            1 | 2 | 3 | 7 => {
                pack.header[1] = (part as u16, 6, at);
                at += 6;
                2
            }
            4 => {
                pack.header[1] = (rot as u16, 2, at);
                at += 2;
                pack.header[2] = (ctrl >> 5 & 1, 1, at);
                at += 1;
                3
            }
            5 => {
                pack.header[1] = (rot as u16, 2, at);
                at += 2;
                2
            }
            _ => 1,
        };
        let mut order = [0, 1, 2, 3];
        if rot != 0 {
            order.swap(3, rot - 1);
        }
        for ch in order {
            let p = prec[ch];
            if p == 0 {
                continue;
            }
            let drop = u8::from(ch == 0 && pbits(mode as u16));
            for e in 0..2 * subsets {
                pack.ends[usize::from(pack.counts[1])] =
                    ((e / 2 * 8 + 2 * ch + e % 2) as u8, 16 - p + drop, at);
                pack.counts[1] += 1;
                at += p - drop;
            }
        }
        let word = |word: usize, at: u8| (word as u8, 16 - prec[0], at);
        match mode {
            1 => {
                for row in 0..subsets {
                    pack.ps[usize::from(pack.counts[2])] = word(row * 8, at);
                    pack.counts[2] += 1;
                    at += 1;
                }
            }
            m if pbits(m as u16) => {
                for e in 0..2 * subsets {
                    pack.ps[usize::from(pack.counts[2])] = word(e / 2 * 8 + e % 2, at);
                    pack.counts[2] += 1;
                    at += 1;
                }
            }
            _ => {}
        }
        let anchors: &[u8] = match subsets {
            2 => &[0, ANCHOR2[part]],
            3 => &[0, ANCHOR3A[part], ANCHOR3B[part]],
            _ => &[0],
        };
        let written: &[usize] = match mode {
            4 => &[1, 0],
            5 => &[0, 1],
            _ => &[0],
        };
        for &set in written {
            let bits = BC7_INDEX[mode][set];
            if bits == 0 {
                continue;
            }
            pack.sets[usize::from(pack.counts[3])] = (
                set as u8,
                bits,
                at,
                anchors.get(1).copied().unwrap_or(16),
                anchors.get(2).copied().unwrap_or(16),
            );
            pack.counts[3] += 1;
            at += 16 * bits - anchors.len() as u8;
        }
        pack
    }
}

// BC6H.

/// A BC6H layout run that writes the partition.
const PARTITION: u8 = 0xff;

/// How a BC6H mode lays a block out after its mode code: (a word of
/// `Bc6Ep::e` (endpoint * 3 + channel), or [`PARTITION`]; right shift;
/// width; position), and where the indices start.
#[derive(Clone, Copy)]
struct Bc6Pack {
    runs: [(u8, u8, u8, u8); 24],
    n_runs: u8,
    indices_at: u8,
}

impl Bc6Pack {
    fn new(mode: usize) -> Bc6Pack {
        let shift = BC6_BITS[mode].map(|b| 16 - u16::from(b));
        let mut pack = Bc6Pack {
            runs: [(0, 0, 0, 0); 24],
            n_runs: 0,
            indices_at: 0,
        };
        let mut at = BC6_CODE[mode].1 as u8;
        for run in BC6_LAYOUT[mode] {
            pack.runs[usize::from(pack.n_runs)] = if run.ch == 3 {
                at += 5;
                (PARTITION, 0, 5, at - 5)
            } else {
                let word = usize::from(run.ep) * 3 + usize::from(run.ch);
                let up = if run.ep == 0 {
                    shift[0]
                } else {
                    shift[1 + usize::from(run.ch)]
                };
                at += run.len;
                (
                    word as u8,
                    (up + u16::from(run.first)) as u8,
                    run.len,
                    at - run.len,
                )
            };
            pack.n_runs += 1;
        }
        pack.indices_at = at;
        pack
    }
}

/// Bits of endpoint 0, then of the other endpoints' R, G, B, per mode 1-14.
const BC6_BITS: [[u8; 4]; 15] = [
    [0; 4],
    [10, 5, 5, 5],
    [7, 6, 6, 6],
    [11, 5, 4, 4],
    [11, 4, 5, 4],
    [11, 4, 4, 5],
    [9, 5, 5, 5],
    [8, 6, 5, 5],
    [8, 5, 6, 5],
    [8, 5, 5, 6],
    [6, 6, 6, 6],
    [10, 10, 10, 10],
    [11, 9, 9, 9],
    [12, 8, 8, 8],
    [16, 4, 4, 4],
];
/// Mode code and its width, modes 1-14.
const BC6_CODE: [(u64, u32); 15] = [
    (0, 0),
    (0, 2),
    (1, 2),
    (2, 5),
    (6, 5),
    (10, 5),
    (14, 5),
    (18, 5),
    (22, 5),
    (26, 5),
    (30, 5),
    (3, 5),
    (7, 5),
    (11, 5),
    (15, 5),
];

/// A run of the public BC6H layout: `len` bits of channel `ch` (0-2; 3 is
/// the partition) of endpoint `ep`, from bit `first` up.
#[derive(Clone, Copy)]
struct Run {
    ch: u8,
    ep: u8,
    first: u8,
    len: u8,
}

const fn r(ch: u8, ep: u8, first: u8, len: u8) -> Run {
    Run { ch, ep, first, len }
}

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;
const D: Run = r(3, 0, 0, 5);

/// The header after the mode bits, per mode 1-14. Modes 13 and 14 write the
/// high base bits in ascending order (what the console's packer does).
#[rustfmt::skip]
const BC6_LAYOUT: [&[Run]; 15] = [
    &[],
    &[
        r(G, 2, 4, 1), r(B, 2, 4, 1), r(B, 3, 4, 1), r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(G, 2, 5, 1), r(G, 3, 4, 1), r(G, 3, 5, 1), r(R, 0, 0, 7), r(B, 3, 0, 1), r(B, 3, 1, 1),
        r(B, 2, 4, 1), r(G, 0, 0, 7), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 7),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 5), r(R, 0, 10, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(G, 3, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 5), r(G, 0, 10, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 0, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(G, 2, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(B, 2, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5),
        r(B, 0, 10, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 1, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(B, 3, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 9), r(B, 2, 4, 1), r(G, 0, 0, 9), r(G, 2, 4, 1), r(B, 0, 0, 9), r(B, 3, 4, 1),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(G, 3, 4, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 3, 2, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 3, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 5),
        r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 6),
        r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 0, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(G, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(G, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 6), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 6), r(G, 3, 4, 1), r(B, 3, 0, 1), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 6),
        r(G, 2, 5, 1), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 6), r(G, 3, 5, 1),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 10), r(G, 1, 0, 10), r(B, 1, 0, 10)],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 9), r(R, 0, 10, 1), r(G, 1, 0, 9),
        r(G, 0, 10, 1), r(B, 1, 0, 9), r(B, 0, 10, 1),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 8), r(R, 0, 10, 2), r(G, 1, 0, 8),
        r(G, 0, 10, 2), r(B, 1, 0, 8), r(B, 0, 10, 2),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 6), r(G, 1, 0, 4),
        r(G, 0, 10, 6), r(B, 1, 0, 4), r(B, 0, 10, 6),
    ],
];

fn bc6_index_bits(mode: u8) -> u8 {
    match mode {
        1..=10 => 3,
        11..=14 => 4,
        _ => 0,
    }
}

fn bc6<'a>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    dictionary: &[(Bc6Ep, Bc6Ix)],
) -> Result<(), Error> {
    let mut history = vec![(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
    let zero = (
        Bc6Ep::default(),
        Bc6Ix {
            mode: 11,
            ..Default::default()
        },
    );
    let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
    let wide = |a: u8, b: u8| {
        (0..8).fold(0u16, |acc, k| {
            acc | u16::from(a >> k & 1) << (2 * k) | u16::from(b >> k & 1) << (2 * k + 1)
        })
    };
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, true);
        let mode = s[30].wrapping_add(1);
        if !(1..=14).contains(&mode) {
            return Err(Error("BC6H mode out of range"));
        }
        let two = mode < 11;
        let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
        let e0 = [wide(s[4], s[5]), wide(s[6], s[7]), wide(s[8], s[9])].map(z);
        let e1 = [wide(s[10], s[11]), wide(s[12], s[13]), wide(s[14], s[15])].map(z);
        let (e2, e3) = if two {
            (
                [s[16], s[18], s[20]].map(|v| z(v.into())),
                [s[17], s[19], s[21]].map(|v| z(v.into())),
            )
        } else {
            (e0, e1)
        };
        let r = &pick(i, ep_ref, &history, dictionary, &zero).0;
        let mut ep = Bc6Ep::default();
        // Endpoint 0 at the base precision, the others per channel; the
        // reference is cut by the mask after the sum.
        let mask = |sh: u32| 0xffffu16 << sh;
        for ((e, &r), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
            *e = r.wrapping_add(res << shift[0]) & mask(shift[0]);
        }
        for (k, res) in [e1, e2, e3]
            .iter()
            .enumerate()
            .take(if two { 3 } else { 1 })
        {
            for c in 0..3 {
                ep.e[k + 1][c] =
                    r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c]) & mask(shift[1 + c]);
            }
        }
        if !two {
            for c in 0..3 {
                ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
            }
            ep.e[3] = ep.e[1];
        }
        let rx = &pick(i, ix_ref, &history, dictionary, &zero).1;
        let bits = bc6_index_bits(mode);
        let mut ix = Bc6Ix {
            mode,
            ..Default::default()
        };
        for k in 0..8 {
            for (h, v) in nibbles(s[22 + k], k < 6).into_iter().enumerate() {
                let p = 2 * k + h;
                ix.ix[p] = add_index(v, bits, rx.ix[p], bc6_index_bits(rx.mode));
            }
        }
        history[i % HISTORY] = (ep, ix);
        // Fields: the working value has its top bit flipped.
        let field = |k: usize, c: usize| {
            let sh = if k == 0 { shift[0] } else { shift[1 + c] };
            u64::from((ep.e[k][c] ^ 0x8000) >> sh)
        };
        let mut w = Bits::default();
        let (code, n) = BC6_CODE[usize::from(mode)];
        w.put(code, n);
        let part = s[31] & 31;
        for run in BC6_LAYOUT[usize::from(mode)] {
            if run.ch == 3 {
                w.put(part.into(), 5);
            } else {
                w.put(
                    field(run.ep.into(), run.ch.into()) >> run.first,
                    run.len.into(),
                );
            }
        }
        let anchor = if two { ANCHOR2[usize::from(part)] } else { 0 };
        for (p, &v) in ix.ix.iter().enumerate() {
            let short = p == 0 || p == usize::from(anchor);
            let v = (v as u16).wrapping_add(1 << (bits - 1));
            w.put(v.into(), u32::from(bits) - u32::from(short));
        }
        block.copy_from_slice(&w.v.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_shipped_tables_parse() {
        assert!(super::Tables::builtin().is_ok());
    }

    use super::*;

    /// Tables we made: uniform models, identity ranks, a BC7 code per mode,
    /// empty dictionaries.
    fn tables() -> Vec<u8> {
        let mut t = Vec::new();
        for m in 0..MODELS {
            let g = m / 16;
            for b in 0..BUCKETS {
                let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                t.extend_from_slice(&f.to_le_bytes());
            }
        }
        t.extend((0..=255u8).map(|v| v & 0x77)); // rank1 (unused by the tests beyond 2-bit fields)
        t.extend(0..64u8); // rank3a
        t.extend(0..=255u8); // rank3c
        t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4)); // rank4: low 3 bits, next 3 bits
        t.extend(0..64u8); // rank5
        for code in 0..512u16 {
            // Code c: mode 6 (one subset), the only one the tests use.
            let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
            t.extend_from_slice(&ctrl.to_le_bytes());
        }
        t.resize(TABLES_SIZE, 0);
        t
    }

    /// A lane's symbols as one fragment: uniform model, rANS from 2^24, no
    /// reset, so the lane keeps 2^24 when it ends.
    fn fragment(width: u8, symbols: &[u8]) -> Vec<u8> {
        let f = 1u32 << (15 - width);
        let mut x = LOW;
        let mut bytes = Vec::new();
        for &s in symbols.iter().rev() {
            let (freq, start) = if s == 0 {
                (f - 1, 1)
            } else {
                (f, u32::from(s) * f)
            };
            while x >= (freq << 16) {
                bytes.push(x as u8);
                x >>= 8;
            }
            x = ((x / freq) << 16) + x % freq + start;
        }
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes.reverse();
        let mut out = vec![0];
        if bytes.len() > 256 {
            out[0] |= 0x20;
            let n = bytes.len() - 257;
            out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
        } else {
            out.push((bytes.len() - 1) as u8);
        }
        out.extend(bytes);
        out
    }

    /// Interleaves per-lane fragments the way the decoder takes bytes. A lane
    /// that has finished still asks: a filler fragment (two payload bytes)
    /// brings its state to 2^24 with a byte latched, which parks it for good.
    fn stream(t: &Tables, widths: &[u8], per: usize, records: &[Vec<u8>]) -> Vec<u8> {
        let stride = widths.len() * per;
        let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
            .map(|j| {
                let syms: Vec<u8> = records
                    .iter()
                    .flat_map(|r| r[j * per..j * per + per].to_vec())
                    .collect();
                let mut bytes = fragment(widths[j], &syms);
                bytes.extend([0, 1, 0, 0]);
                bytes.into()
            })
            .collect();
        let mut out = Vec::new();
        let mut check = vec![0; records.len() * stride];
        let fetch = |j: usize| {
            let b = queues[j]
                .pop_front()
                .expect("a parked lane asked for input");
            out.push(b);
            Some(b)
        };
        lanes_scalar(t, widths, per, records.len(), fetch, &mut check).unwrap();
        assert_eq!(check, records.concat());
        out
    }

    const BC4_LANES: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];

    /// The lane layout of BC1, BC3, BC4, BC5, BC6H and BC7.
    const LAYOUTS: [(&[u8], usize); 6] = [
        (&[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1),
        (&[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2),
        (&BC4_LANES, 1),
        (&[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2),
        (&[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2),
        (&[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2),
    ];

    fn zigzag(v: i32) -> u8 {
        if v >= 0 {
            (2 * v) as u8
        } else {
            (-2 * v - 1) as u8
        }
    }

    #[test]
    fn bc4_blocks_with_and_without_references() {
        let t = Tables::parse(&tables()).unwrap();
        // Block 0: endpoints 10, -3 (+128 stored), indices p -> p & 7.
        let mut b0 = vec![0, 0, zigzag(10), zigzag(-3)];
        b0.extend((0..8).map(|k| ((2 * k) & 7) | ((2 * k + 1) & 7) << 3));
        // Block 1 refers to block 0 for both: residual endpoints +1, +1; indices +1.
        let mut b1 = vec![0, 1, zigzag(1), zigzag(1)];
        b1.extend((0..8).map(|_| 1 | 1 << 3));
        let src = stream(&t, &BC4_LANES, 1, &[b0, b1]);
        let mut dst = [0u8; 16];
        decode(4, &src, &mut dst, &t).unwrap();
        let block = |e0: u8, e1: u8, ix: &dyn Fn(usize) -> usize| {
            let bits = (0..16).fold(0u64, |a, p| a | BC4_CODE[ix(p)] << (16 + 3 * p));
            (u64::from(e0) | u64::from(e1) << 8 | bits).to_le_bytes()
        };
        assert_eq!(dst[..8], block(138, 125, &|p| p & 7));
        assert_eq!(dst[8..], block(139, 126, &|p| (p + 1) & 7));
    }

    #[test]
    fn lanes_take_bytes_in_schedule_order_and_long_fragments() {
        let t = Tables::parse(&tables()).unwrap();
        // Many blocks: long fragments (over 256 payload bytes) on the wide lanes.
        let records: Vec<Vec<u8>> = (0..400u32)
            .map(|i| {
                let mut r = vec![0, 0, (i * 7) as u8, (i * 13) as u8];
                r.extend((0..8).map(|k| ((i + k) * 5 % 64) as u8));
                r
            })
            .collect();
        let src = stream(&t, &BC4_LANES, 1, &records);
        let mut got = vec![0u8; records.len() * 12];
        let mut next = src.iter().copied();
        lanes_scalar(&t, &BC4_LANES, 1, records.len(), |_| next.next(), &mut got).unwrap();
        assert_eq!(got, records.concat());
    }

    #[test]
    fn bc7_mode6_block() {
        let t = Tables::parse(&tables()).unwrap();
        // Control code 0 -> mode 6; endpoints R 8 bits (p-bit low), G B A 7 bits.
        let mut s = vec![0u8; 32];
        s[4] = zigzag(0x55); // R0 = 0x55: field 0x2a, p-bit 1
        s[5] = zigzag(-1); // R1 = 0xff (8 bits)
        s[6] = zigzag(3);
        s[10] = zigzag(0x7f >> 1);
        let src = stream(
            &t,
            &[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4],
            2,
            &[s],
        );
        let mut dst = [0u8; 16];
        decode(7, &src, &mut dst, &t).unwrap();
        let mut w = Bits::default();
        w.put(1 << 6, 7);
        for (v, n) in [
            (0x2a, 7),
            (0x7f, 7),
            (3, 7),
            (0, 7),
            (0, 7),
            (0, 7),
            (0x3f, 7),
            (0, 7),
        ] {
            w.put(v, n);
        }
        w.put(1, 1);
        w.put(1, 1);
        assert_eq!(dst, w.v.to_le_bytes());
    }

    #[test]
    fn bc7_rotation_applies_only_to_modes_4_and_5() {
        const BC7_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4];
        const CTRL7_OFFSET: usize = MODELS * BUCKETS * 2 + 256 + 64 + 256 + 64 + 64;
        let tables_for = |ctrl: u16| {
            let mut raw = tables();
            raw[CTRL7_OFFSET..CTRL7_OFFSET + 2].copy_from_slice(&ctrl.to_le_bytes());
            let t = Tables::parse(&raw).unwrap();
            assert_eq!(t.ctrl7[0], ctrl);
            t
        };

        let mut record = vec![0u8; 32];
        for (i, &val) in [11, 23, 5, 19, 13, 29, 7, 17, 3, 25, 9, 21, 15, 31, 1, 12]
            .iter()
            .enumerate()
        {
            record[4 + i] = zigzag(val);
        }
        record[20] = zigzag(6);
        record[21] = zigzag(14);

        // Modes without a BC7 rotation field must ignore ctrl bits 4:3 instead of
        // panicking on shift overflow (modes 0/1/3 with rot=1) or corrupting channels.
        for (mode, subsets) in [(0u16, 3u16), (1, 2), (2, 3), (3, 2), (6, 1), (7, 2)] {
            let base_ctrl = (subsets << 6) | mode;
            let base_tables = tables_for(base_ctrl);
            let base_src = stream(&base_tables, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
            let mut want = [0u8; 16];
            decode(7, &base_src, &mut want, &base_tables).unwrap();

            for rot in 1..=3u16 {
                let ctrl = base_ctrl | (rot << 3);
                let t = tables_for(ctrl);
                let src = stream(&t, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
                let mut got = [0u8; 16];
                decode(7, &src, &mut got, &t).unwrap();
                assert_eq!(got, want, "mode {mode} rot {rot}");
                assert_eq!(
                    bc7_precision(ctrl),
                    bc7_precision(base_ctrl),
                    "mode {mode} rot {rot}"
                );
            }
        }

        // Modes 4 and 5 do have a 2-bit rotation field: rotation swaps alpha with channel rot-1.
        for (mode, base_bits) in [(4u16, [5u8, 5, 5, 6]), (5u16, [7u8, 7, 7, 8])] {
            for rot in 1..=3usize {
                let ctrl = (1 << 6) | ((rot as u16) << 3) | mode;
                let mut expected_prec = base_bits;
                expected_prec.swap(3, rot - 1);
                assert_eq!(bc7_precision(ctrl), expected_prec, "mode {mode} rot {rot}");
            }

            // Decode mode 4/5 with rot=1 (swap R and A) and check the packed BC7 block.
            let ctrl = (1 << 6) | (1 << 3) | mode;
            let t = tables_for(ctrl);
            let mut s = vec![0u8; 32];
            s[4] = zigzag(0x21); // stored R0 (holds alpha precision after rot=1)
            s[5] = zigzag(0x12); // stored R1
            s[6] = zigzag(0x05); // stored G0
            s[7] = zigzag(0x06); // stored G1
            s[8] = zigzag(0x09); // stored B0
            s[9] = zigzag(0x0a); // stored B1
            s[10] = zigzag(0x0d); // stored A0 (holds color precision after rot=1)
            s[11] = zigzag(0x0e); // stored A1
            let src = stream(&t, &BC7_WIDTHS, 2, &[s]);
            let mut dst = [0u8; 16];
            decode(7, &src, &mut dst, &t).unwrap();

            let color_bits = u32::from(base_bits[0]);
            let alpha_bits = u32::from(base_bits[3]);
            let mut w = Bits::default();
            w.put(1 << mode, u32::from(mode) + 1);
            w.put(1, 2); // rotation = 1
            if mode == 4 {
                w.put(0, 1); // indexSelectionBit = 0
            }
            // Endpoint order after rot=1 swaps indices 3 and 0: [3 (R), 1 (G), 2 (B), 0 (A)].
            for (v, n) in [
                (0x0d, color_bits),
                (0x0e, color_bits),
                (0x05, color_bits),
                (0x06, color_bits),
                (0x09, color_bits),
                (0x0a, color_bits),
                (0x21, alpha_bits),
                (0x12, alpha_bits),
            ] {
                w.put(v, n);
            }
            assert_eq!(dst, w.v.to_le_bytes(), "mode {mode} rot 1");
        }
    }

    #[test]
    fn malformed_input_is_an_error() {
        let t = Tables::parse(&tables()).unwrap();
        let records: Vec<Vec<u8>> = (0..64u8)
            .map(|i| vec![0, 0, i, i, 1, 2, 3, 4, 5, 6, 7, 8])
            .collect();
        let src = stream(&t, &BC4_LANES, 1, &records);
        let mut dst = vec![0u8; 64 * 8];
        decode(4, &src, &mut dst, &t).unwrap();
        // Truncated.
        assert!(decode(4, &src[..src.len() / 2], &mut dst, &t).is_err());
        // Headers promising more payload than the stream holds. (Other corrupt
        // headers decode to garbage: the format has no redundancy.)
        let headers = [[0x30; 8], [0xff; 8]].concat();
        assert!(decode(4, &headers, &mut dst[..8], &t).is_err());
        assert!(decode(4, &[], &mut dst, &t).is_err());
        // Destination not a whole number of blocks, empty, more blocks than coded.
        assert!(decode(4, &src, &mut dst[..12], &t).is_err());
        assert!(decode(4, &src, &mut [], &t).is_err());
        assert!(decode(4, &src, &mut vec![0u8; 65 * 8], &t).is_err());
        // Unsupported formats, bad tables.
        assert!(decode(2, &src, &mut dst, &t).is_err());
        assert!(Tables::parse(&[0; 16]).is_err());
        let mut no_tiling = tables();
        no_tiling[0] = 1;
        assert!(Tables::parse(&no_tiling).is_err());
    }

    #[test]
    fn noise_never_panics() {
        let t = Tables::parse(&tables()).unwrap();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..300 {
            let len = round * 7 % 900;
            let src: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for bc in [1, 3, 4, 5, 6, 7] {
                let mut dst = vec![0u8; 16 * (1 + round % 40)];
                let _ = decode(bc, &src, &mut dst, &t);
            }
        }
    }

    /// The window table finds the bucket a scan of the starts finds, for
    /// every slot of every model, in the shipped tables and in ours (whose
    /// buckets are wide) and in tables whose buckets are one slot wide.
    #[test]
    fn bucket_lookup_matches_a_scan_of_the_starts() {
        let mut narrow = tables();
        for m in 0..MODELS {
            // Buckets 1.. of one slot each where they fit; bucket 0 takes the rest.
            let used = m / 16 + 2;
            let rest = (1u32 << 16) - (1..used).map(|b| 1u32 << (b - 1)).sum::<u32>();
            for b in 0..used {
                let f = if b == 0 { rest } else { 1 };
                narrow[(m * BUCKETS + b) * 2..][..2].copy_from_slice(&(f as u16).to_le_bytes());
            }
        }
        for t in [
            Tables::builtin().unwrap(),
            Tables::parse(&tables()).unwrap(),
            Tables::parse(&narrow).unwrap(),
        ] {
            for model in 0..MODELS as u8 {
                let start = &t.start[usize::from(model)];
                for slot in 0..1u32 << 16 {
                    let scan = start[1..].iter().filter(|&&s| s <= slot).count();
                    assert_eq!(
                        bucket_of(&t, model, slot),
                        scan,
                        "model {model} slot {slot}"
                    );
                }
            }
        }
    }

    /// One rANS decode as first written: scan for the bucket, divide for the
    /// symbol, rebuild its frequency and start from the symbol.
    fn reference_decode(t: &Tables, model: u8, x: u32) -> (u8, u32) {
        let (freq, start) = (&t.freq[usize::from(model)], &t.start[usize::from(model)]);
        let slot = x & 0xffff;
        let b = start[1..BUCKETS].iter().filter(|&&s| s <= slot).count();
        let sym = match b {
            0 => 0,
            1 => 1,
            _ => (1u32 << (b - 1)) + (slot - start[b]) / freq[b],
        } as u8;
        let (f, c) = if sym == 0 {
            (freq[0] - 1, 1)
        } else {
            let k = (8 - sym.leading_zeros()) as usize;
            let f = freq[k];
            (
                f,
                ((u32::from(sym) - (1 << (k - 1))) * f + start[k]) & 0xffff,
            )
        };
        (
            sym,
            (x >> 16).wrapping_mul(f).wrapping_sub(c).wrapping_add(slot),
        )
    }

    /// A payload step decodes the symbol and state the first version did, for
    /// every model and slot of the shipped tables and ours, at assorted states.
    #[test]
    fn payload_step_matches_the_reference_decode() {
        for t in [
            Tables::builtin().unwrap(),
            Tables::parse(&tables()).unwrap(),
        ] {
            for model in 0..MODELS as u8 {
                for high in [0x100u32, 0x1234, 0xffff] {
                    for slot in 0..1u32 << 16 {
                        let x = high << 16 | slot;
                        if x <= LOW {
                            continue;
                        }
                        let mut lane = Lane {
                            phase: 3,
                            model,
                            x,
                            left: 1,
                            ..Default::default()
                        };
                        lane.step(&t);
                        let (sym, next) = reference_decode(&t, model, x);
                        assert_eq!(
                            (lane.out, lane.x),
                            (Some(sym), next),
                            "model {model} x {x:#x}"
                        );
                    }
                }
            }
        }
    }

    /// Pseudo-random records that fit each lane's alphabet; BC7 keeps control
    /// code 0 (mode 6), the only one the synthetic tables define.
    fn random_records(widths: &[u8], per: usize, blocks: usize, bc7: bool) -> Vec<Vec<u8>> {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        (0..blocks)
            .map(|_| {
                let mut r: Vec<u8> = (0..widths.len() * per)
                    .map(|k| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let alphabet = 1u32 << (widths[k / per] + 1);
                        (seed as u32 % alphabet) as u8
                    })
                    .collect();
                if bc7 {
                    r[30] = 0;
                    r[31] = 0;
                }
                r
            })
            .collect()
    }

    /// The fast paths decode exactly what one lane step at a time does, on
    /// every format's lane layout, with short and long fragments.
    #[test]
    fn every_layout_round_trips_through_the_lanes() {
        let t = Tables::parse(&tables()).unwrap();
        for (widths, per) in LAYOUTS {
            for blocks in [1, 2, 17, 300, 1000] {
                let records = random_records(widths, per, blocks, false);
                let src = stream(&t, widths, per, &records);
                let mut got = vec![0u8; records.concat().len()];
                let mut next = src.iter().copied();
                lanes_scalar(&t, widths, per, blocks, |_| next.next(), &mut got).unwrap();
                assert_eq!(got, records.concat(), "{widths:?} x{per}, {blocks} blocks");
            }
        }
    }

    /// The AVX2 schedule gives the symbols the scalar one does on every
    /// layout's streams, and gives up where it does on cut and garbage
    /// streams.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_lanes_match_the_scalar_schedule() {
        if !accelerated() {
            return;
        }
        let t = Tables::parse(&tables()).unwrap();
        let both = |widths: &[u8], per: usize, blocks: usize, src: &[u8], what: &str| {
            let n = widths.len() * per * blocks;
            let (mut a, mut b) = (vec![0u8; n], vec![0u8; n + RECORD_SLACK]);
            let mut next = src.iter().copied();
            let want = lanes_scalar(&t, widths, per, blocks, |_| next.next(), &mut a);
            let mut vector_lanes = Lanes::new(widths, per, src);
            let got = vector_lanes.run(&t, &mut b, blocks, true);
            assert_eq!(got.is_err(), want.is_err(), "{what}: {widths:?} x{per}");
            if want.is_ok() {
                assert_eq!(&a[..n], &b[..n], "{what}: {widths:?} x{per}");
            }
        };
        for (widths, per) in LAYOUTS {
            for blocks in [1, 2, 17, 300, 1000] {
                let records = random_records(widths, per, blocks, false);
                let src = stream(&t, widths, per, &records);
                both(widths, per, blocks, &src, "whole");
                for len in [0, 1, src.len() / 2, src.len() - 1] {
                    both(widths, per, blocks, &src[..len], "cut");
                }
            }
        }
        let mut seed = 0x1234_5678_9abc_def0u64;
        for round in 0..150 {
            let src: Vec<u8> = (0..round * 37 % 700)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for (widths, per) in LAYOUTS {
                both(widths, per, 1 + round % 30, &src, "garbage");
            }
        }
    }

    /// One rANS step through the vector path gives the symbol and the state
    /// the scalar step does, for every model of the shipped tables and of
    /// ours: at every bucket edge and quotient edge and at a stride of slots.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_decode_step_matches_the_scalar_step() {
        if !accelerated() {
            return;
        }
        for t in [
            Tables::builtin().unwrap(),
            Tables::parse(&tables()).unwrap(),
        ] {
            let mut probe = [0u32; 16];
            for model in 0..MODELS as u8 {
                let used = usize::from(model) / 16 + 2;
                let (freq, start) = (&t.freq[usize::from(model)], &t.start[usize::from(model)]);
                let mut slots: Vec<u32> = (0..1 << 16)
                    .step_by(251)
                    .chain(0..8)
                    .chain(0xfff8..1 << 16)
                    .collect();
                for b in 0..used {
                    for edge in [start[b], start[b + 1]] {
                        slots.extend([edge, edge.saturating_sub(1), edge + 1, edge + 2]);
                    }
                    for q in [1, 2, 7, 127]
                        .into_iter()
                        .filter(|&q| q * freq[b] < 1 << 16)
                    {
                        let at = start[b] + q * freq[b];
                        slots.extend([at, at.saturating_sub(1), at.saturating_sub(2)]);
                    }
                }
                slots.retain(|slot| *slot < 1 << 16);
                for slots in slots.chunks(16) {
                    probe[..slots.len()].copy_from_slice(slots);
                    for high in [0x100, 0x1234, 0xffff] {
                        let xs = probe.map(|slot| high << 16 | slot);
                        // SAFETY: `accelerated()` checked AVX2.
                        let decoded = unsafe { avx2::rans_all(&t, model, &xs) };
                        for (i, (&x, (sym, x2))) in xs.iter().zip(decoded).enumerate() {
                            if x <= LOW {
                                continue;
                            }
                            let mut lane = Lane {
                                phase: 3,
                                model,
                                x,
                                left: 1,
                                ..Default::default()
                            };
                            lane.step(&t);
                            assert_eq!(
                                (lane.out, lane.x),
                                (Some(sym as u8), x2),
                                "model {model} x {x:#x} lane {i}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The blocks the vector packing gives are the scalar ones for every
    /// BC7 control code shape (mode, subsets, partition, rotation) and
    /// every BC6H mode.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_blocks_match_the_scalar_blocks() {
        if !accelerated() {
            return;
        }
        let both = |t: &Tables, bc: u8, src: &[u8], blocks: usize, what: &str| {
            let size = if matches!(bc, 1 | 4) { 8 } else { 16 };
            let (mut fast, mut slow) = (vec![0u8; blocks * size], vec![0u8; blocks * size]);
            let want = decode_with(bc, src, &mut slow, t, false);
            let got = decode_with(bc, src, &mut fast, t, true);
            assert_eq!(got.is_err(), want.is_err(), "{what}");
            assert_eq!(fast, slow, "{what}");
        };
        let t = Tables::parse(&tables()).unwrap();
        let (widths, per) = LAYOUTS[4];
        for mode in 0u8..14 {
            let mut records = random_records(widths, per, 300, false);
            for r in &mut records {
                r[30] = mode;
            }
            let src = stream(&t, widths, per, &records);
            both(
                &t,
                6,
                &src,
                records.len(),
                &format!("BC6H mode {}", mode + 1),
            );
        }
        const CTRL7_OFFSET: usize = MODELS * BUCKETS * 2 + 256 + 64 + 256 + 64 + 64;
        let (widths, per) = LAYOUTS[5];
        let mut raw = tables();
        for (mode, subsets) in [
            (0u16, 3u16),
            (1, 2),
            (2, 3),
            (3, 2),
            (4, 1),
            (5, 1),
            (6, 1),
            (7, 2),
        ] {
            for part in [0u16, 1, 7, 31, 63] {
                for rot in 0u16..4 {
                    if !matches!(mode, 4 | 5) && rot != 0 {
                        continue;
                    }
                    let ctrl = subsets << 6 | rot << 3 | part << 8 | mode;
                    raw[CTRL7_OFFSET..CTRL7_OFFSET + 2].copy_from_slice(&ctrl.to_le_bytes());
                    let t = Tables::parse(&raw).unwrap();
                    let records = random_records(widths, per, 200, true);
                    let src = stream(&t, widths, per, &records);
                    both(
                        &t,
                        7,
                        &src,
                        records.len(),
                        &format!("BC7 control {ctrl:#06x}"),
                    );
                }
            }
        }
    }

    /// `decode` gives the same blocks on either path, every format, whole
    /// streams and garbage.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_decode_matches_the_scalar_decode() {
        if !accelerated() {
            return;
        }
        let t = Tables::parse(&tables()).unwrap();
        let cases: [(u8, usize); 6] = [(1, 8), (3, 16), (4, 8), (5, 16), (6, 16), (7, 16)];
        let both = |bc: u8, src: &[u8], blocks: usize| {
            let block = if matches!(bc, 1 | 4) { 8 } else { 16 };
            let (mut fast, mut slow) = (vec![0u8; blocks * block], vec![0u8; blocks * block]);
            let want = decode_with(bc, src, &mut slow, &t, false);
            let got = decode_with(bc, src, &mut fast, &t, true);
            assert_eq!(got.is_err(), want.is_err(), "BC{bc}");
            assert_eq!(fast, slow, "BC{bc}");
        };
        for (&(widths, per), &(bc, block)) in LAYOUTS.iter().zip(&cases) {
            for blocks in [1, 2, 17, 300] {
                let mut records = random_records(widths, per, blocks, bc == 7);
                if bc == 6 {
                    for r in &mut records {
                        r[30] %= 14;
                    }
                }
                let src = stream(&t, widths, per, &records);
                let mut dst = vec![0u8; blocks * block];
                decode_with(bc, &src, &mut dst, &t, true).unwrap();
                both(bc, &src, blocks);
                both(bc, &src[..src.len() / 2], blocks);
            }
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..150 {
            let src: Vec<u8> = (0..round * 7 % 900)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for bc in [1u8, 3, 4, 5, 6, 7] {
                both(bc, &src, 1 + round % 40);
            }
        }
    }

    /// Decode throughput on synthetic streams (no game data): the scalar
    /// paths, and the AVX2 ones beside them, which give the same bytes.
    /// `cargo test --release -p victory-formats bcpack_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn bcpack_throughput() {
        let t = Tables::parse(&tables()).unwrap();
        let cases: [(u8, usize); 6] = [(1, 8), (3, 16), (4, 8), (5, 16), (6, 16), (7, 16)];
        for (&(widths, per), &(bc, block)) in LAYOUTS.iter().zip(&cases) {
            // One fragment per lane holds at most 65792 bytes.
            let blocks = 1 << 14;
            let mut records = random_records(widths, per, blocks, bc == 7);
            if bc == 6 {
                for r in &mut records {
                    r[30] %= 14;
                }
            }
            let src = stream(&t, widths, per, &records);
            let (mut fast, mut slow) = (vec![0u8; blocks * block], vec![0u8; blocks * block]);
            decode_with(bc, &src, &mut fast, &t, accelerated()).unwrap();
            decode_with(bc, &src, &mut slow, &t, false).unwrap();
            assert_eq!(fast, slow, "BC{bc}");
            // The best of a few samples, as a load on the machine lifts.
            let mut best = |fast: bool| {
                (0..5)
                    .map(|_| {
                        let started = std::time::Instant::now();
                        for _ in 0..8 {
                            decode_with(bc, std::hint::black_box(&src), &mut slow, &t, fast)
                                .unwrap();
                        }
                        started.elapsed().as_secs_f64() / 8.0
                    })
                    .min_by(f64::total_cmp)
                    .unwrap()
            };
            let (scalar, simd) = (best(false), best(accelerated()));
            let rate = |secs: f64| (blocks * block) as f64 / secs / 1e6;
            println!(
                "BC{bc}: {blocks} blocks: scalar {:.1} MB/s, {:.1} ns/block; AVX2 {:.1} MB/s, {:.1} ns/block ({:.2}x)",
                rate(scalar),
                scalar * 1e9 / blocks as f64,
                rate(simd),
                simd * 1e9 / blocks as f64,
                scalar / simd
            );
        }
    }

    /// Compares with reference outputs made outside the repository:
    /// `VICTORY_BCPACK_TABLES` (the table file) and `VICTORY_BCPACK_CASES`, a
    /// directory of `<name>.bc<n>` packed chunks with `<name>.out` beside them.
    #[test]
    #[ignore = "needs the format tables and reference chunks"]
    fn reference_chunks() {
        let tables = std::env::var_os("VICTORY_BCPACK_TABLES").expect("VICTORY_BCPACK_TABLES");
        let cases = std::env::var_os("VICTORY_BCPACK_CASES").expect("VICTORY_BCPACK_CASES");
        let t = Tables::parse(&std::fs::read(tables).unwrap()).unwrap();
        let mut n = 0;
        for entry in std::fs::read_dir(cases).unwrap() {
            let path = entry.unwrap().path();
            let Some(bc) = path
                .extension()
                .and_then(|e| e.to_str()?.strip_prefix("bc")?.parse().ok())
            else {
                continue;
            };
            let want = std::fs::read(path.with_extension("out")).unwrap();
            let mut got = vec![0u8; want.len()];
            decode(bc, &std::fs::read(&path).unwrap(), &mut got, &t).unwrap();
            assert!(got == want, "{}", path.display());
            n += 1;
        }
        assert!(n > 0);
    }

    /// With [`bc7_dictionary`] every entry reads 32 words after its widths,
    /// as BCPack.dll does: entry 0 as before (its first index 2), the others
    /// with the widths word as pixel 0's index, the indices read before one
    /// pixel later and the last of them in set 1. Endpoints and control
    /// words do not move.
    #[test]
    fn bc7_dictionary_entries_read_as_bcpack_dll_reads_them() {
        let bytes = include_bytes!("bcpack-tables.bin");
        let all = Tables::parse_with(bytes, true).unwrap();
        let before = Tables::parse_with(bytes, false).unwrap();
        assert_eq!(all.bc7[0].1.ix, before.bc7[0].1.ix, "entry 0");
        assert_eq!(all.bc7[0].1.ix[0][..3], [2, 1, 0]);
        for k in 1..all.bc7.len() {
            let (ix, old) = (&all.bc7[k].1, &before.bc7[k].1);
            let widths = i16::from(ix.bits[0]) | i16::from(ix.bits[1]) << 8;
            assert_eq!(ix.bits, old.bits, "entry {k}");
            assert_eq!(ix.ix[0][0], widths, "entry {k}");
            assert_eq!(ix.ix[0][1..], old.ix[0][..15], "entry {k}: one pixel later");
            assert_eq!(ix.ix[1][0], old.ix[0][15], "entry {k}: the last into set 1");
            assert_eq!(ix.ix[1][1..], old.ix[1][..15], "entry {k}");
            assert_eq!(all.bc7[k].0.ctrl, before.bc7[k].0.ctrl);
            assert_eq!(all.bc7[k].0.rows, before.bc7[k].0.rows);
        }
        assert_eq!(all.ctrl7, before.ctrl7);
    }

    /// A dictionary entry stands in for a block the decoder made: pixel 0 is
    /// the anchor (top bit clear), and a set with 0 index bits holds nothing
    /// a prediction takes. Read as BCPack.dll reads them, entries 1-254 put
    /// their 32nd word in set 1's slot 0 although no entry gives set 1 any
    /// bits; [`add_index`] drops a reference index of 0 bits, so it never
    /// reaches a block. The rest of set 1 stays empty.
    #[test]
    fn bc7_dictionary_indices_line_up() {
        let t = Tables::builtin().unwrap();
        // Entry 0 keeps its leading index (no repeated widths before it).
        let (ep0, ix0) = &t.bc7[0];
        assert_eq!(ep0.ctrl, 0);
        assert_eq!(ix0.bits, [4, 0]);
        assert_eq!(ix0.ix[0], [2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(ix0.ix[1], [0; 16]);
        for (k, (_, ix)) in t.bc7.iter().enumerate() {
            let anchor = 0..1 << (ix.bits[0] - 1);
            let unused = ix.ix[1][1..] == [0; 15] && add_index(0, 4, ix.ix[1][0], ix.bits[1]) == 0;
            let ok = (ix.bits[1] != 0 || unused) && anchor.contains(&ix.ix[0][0]);
            assert!(ok, "entry {k}: {:?}", ix.ix);
        }
    }

    #[test]
    fn bcpack_scalar_switch_parses_1_only() {
        use std::ffi::OsStr;
        assert!(!scalar_forced_from(None));
        assert!(!scalar_forced_from(Some(OsStr::new(""))));
        assert!(!scalar_forced_from(Some(OsStr::new("0"))));
        assert!(scalar_forced_from(Some(OsStr::new("1"))));
    }

    /// On the final symbol position, lanes that have already delivered their
    /// last symbol must not take bytes from the stream: those bytes belong to
    /// lanes still decoding.
    #[test]
    fn final_position_finished_lanes_do_not_steal_bytes() {
        let t = Tables::parse(&tables()).unwrap();
        let (widths, per) = LAYOUTS[0];
        let records = random_records(widths, per, 3, false);
        let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
            .map(|j| {
                let syms: Vec<u8> = records
                    .iter()
                    .flat_map(|r| r[j * per..j * per + per].to_vec())
                    .collect();
                // No filler bytes past the lane's own fragment.
                fragment(widths[j], &syms).into()
            })
            .collect();
        let mut src = Vec::new();
        let mut check = vec![0; records.len() * widths.len() * per];
        lanes_scalar(
            &t,
            widths,
            per,
            records.len(),
            |j| {
                let b = queues[j].pop_front()?;
                src.push(b);
                Some(b)
            },
            &mut check,
        )
        .unwrap();
        assert_eq!(check, records.concat());
        let mut scalar_dst = vec![0u8; records.len() * 8];
        decode_with(1, &src, &mut scalar_dst, &t, false).unwrap();
        if accelerated() {
            let mut fast_dst = vec![0u8; records.len() * 8];
            decode_with(1, &src, &mut fast_dst, &t, true).unwrap();
            assert_eq!(fast_dst, scalar_dst);
        }
    }
}
