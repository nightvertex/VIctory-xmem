//! Optional weather fixes for build `1.0.2.1` (`VICTORY_WEATHER=game|fix|varied`;
//! default `game` leaves the title untouched; ignored during benchmark runs and routes).
//!
//! Two opt-in modes are provided:
//!
//! 1. **`fix` (`schedule`, `1`) — In-place 3-bug schedule fix (PengVIn `#1209`):**
//!    Fixes the title's own mistakes in returning from forced weather to its schedule,
//!    keeping the title's seasons and story progression intact:
//!    - **Unshifted `hold_until` & missing `time_offset` (`+0x2371b40`, `+0x2370e40`):**
//!      The title's schedule reads the world clock shifted by `day_offset` (`+0xab46140`)
//!      and `time_offset` (`+0xab46144`), and hold expiry (`+0x23710a0`) compares against
//!      that shifted clock, while the release wrote `hold_until` from the unshifted clock
//!      and left `time_offset` out of its schedule probes and hand-back check — leaving
//!      weather stuck for days or transitioning rapidly after missions.
//!    - **Day-0 unsigned underflow (`+0x2370f00`):** `(day - 1) % n` unsigned wrapped
//!      to `0xffffffff % n` on day 0 instead of `(day + n - 1) % n`.
//!    - **`CLEAR_WEATHER_TYPE_PERSIST` (`+0x3eb8510`):** returned early without clearing
//!      the timed-change persist flag (`+0xab461c5`) when no weather was currently forced.
//!    Ported from PengVIn (`crates/pengvin-loader/src/weather.rs`, `#1209` `5f1a28797f`,
//!    GPL-3.0-or-later; leads from `sov87/larp-weather-fix`, `4a675df`, GPL-3.0-or-later).
//!
//! 2. **`varied` (`classic`) — Darner / VI-Patch cycle override:**
//!    Replaces the cycle lookup with `t * 67 % n` across all weather types on the game
//!    clock (ignores seasons and story restrictions). Ported from Darner (`bd9631f6`,
//!    GPL-3.0, building on CNF-Larp and ZiZc3's VI-Patch).
//!
//! See `THIRD-PARTY.md` for full provenance and attribution.

#[cfg(windows)]
use crate::frame_rate::Patched as FramePatched;
use crate::resolution::Site as CodeSite;
#[cfg(windows)]
use crate::resolution::{matches, write};

/// Selected weather patch mode (`VICTORY_WEATHER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeatherMode {
    /// Stock title weather logic (`game`, `off`, `0`, or unset).
    Off,
    /// In-place 3-bug schedule fix preserving seasons and story (`fix`, `schedule`, `1`).
    Fix,
    /// Darner / VI-Patch cycle override walking all weather types (`varied`, `classic`).
    Classic,
}

/// Parse `VICTORY_WEATHER` without touching the image.
pub fn parse(value: &str) -> Result<WeatherMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "0" | "game" => Ok(WeatherMode::Off),
        "fix" | "schedule" | "1" => Ok(WeatherMode::Fix),
        "varied" | "classic" => Ok(WeatherMode::Classic),
        other => Err(other.to_owned()),
    }
}

pub fn asked() -> Result<WeatherMode, String> {
    parse(&std::env::var("VICTORY_WEATHER").unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patched {
    Done,
    Differs,
    Failed,
    RollbackFailed,
}

// ============================================================================
// Mode 1: In-place 3-bug schedule fix (PengVIn #1209)
// ============================================================================

/// The world clock, a date-time of 32 bytes: date fields at +4, +8, +0xc,
/// hour/minute/second at +0x10, +0x14, +0x18.
const CLOCK: usize = 0xab5_cdc0;
const DAY_OFFSET: usize = 0xab4_6140;
const TIME_OFFSET: usize = 0xab4_6144;
/// The title's own constants, as the hold's expiry reads them.
const SECONDS_PER_DAY: usize = 0x615_aec4;
const HOURS_PER_DAY: usize = 0x615_aec0;

/// The title's date-time functions the fix calls, as the release and hold expiry do.
const ADD_SECONDS: usize = 0x51a_cfb0;
const ADD_DAYS: usize = 0x51a_d0a0;
const DATE_INIT: usize = 0x51a_cd00;
const TIME_INIT: usize = 0x4eb_b6e0;
const SET_DATE: usize = 0x51a_cd40;
const SET_TIME: usize = 0x189_5250;
/// Evaluates the schedule `hours` from the clock: (xmm0 hours, rdx scratch, r8 out).
const EVAL_AT_HOURS: usize = 0x158_1280;

/// +0x2370f00's `dec eax; xor edx, edx; div ecx` and tail, plus 2 bytes of
/// `int3` padding (leaf function: no unwind entry covers it).
const PREV_DAY: CodeSite = CodeSite {
    at: 0x237_0f28,
    what: "the schedule's previous day",
    bytes: &[
        0xff, 0xc8, // dec eax
        0x31, 0xd2, // xor edx, edx
        0xf7, 0xf1, // div ecx
        0x41, 0x8b, 0x04, 0x91, // mov eax, [r9+rdx*4]
        0x48, 0x8d, 0x04, 0x80, // lea rax, [rax+rax*4]
        0x48, 0xc1, 0xe0, 0x04, // shl rax, 4
        0x48, 0x03, 0x05, 0xe7, 0x55, 0x7d, 0x08, // add rax, [+0xab46528]
        0xc3, 0xcc, 0xcc, // ret; int3 padding
    ],
};

/// `(day + n - 1) % n`: day is below n, so the sum does not wrap.
const PREV_DAY_FIXED: &[u8] = &[
    0x8d, 0x44, 0x08, 0xff, // lea eax, [rax+rcx-1]
    0x31, 0xd2, // xor edx, edx
    0xf7, 0xf1, // div ecx
    0x41, 0x8b, 0x04, 0x91, // mov eax, [r9+rdx*4]
    0x48, 0x8d, 0x04, 0x80, // lea rax, [rax+rax*4]
    0x48, 0xc1, 0xe0, 0x04, // shl rax, 4
    0x48, 0x03, 0x05, 0xe5, 0x55, 0x7d, 0x08, // add rax, [+0xab46528]
    0xc3, // ret
];

/// `CLEAR_WEATHER_TYPE_PERSIST` after reading forced weather, plus 7 bytes of
/// `int3` padding (leaf function: no unwind entry covers it).
const CLEAR: CodeSite = CodeSite {
    at: 0x3eb_8516,
    what: "CLEAR_WEATHER_TYPE_PERSIST",
    bytes: &[
        0x85, 0xc9, // test ecx, ecx
        0x78, 0x07, // js ret
        0xb2, 0x01, // mov dl, 1
        0xe9, 0xef, 0x86, 0x4b, 0xfe, // jmp +0x2370c10
        0xc3, // ret
        0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    ],
};

/// With no weather forced: clear the timed-change persist flag (`+0xab461c5`)
/// so an active timed transition hands back to the schedule instead of locking.
const CLEAR_FIXED: &[u8] = &[
    0x85, 0xc9, // test ecx, ecx
    0x79, 0x08, // jns hand back
    0xc6, 0x05, 0xa4, 0xdc, 0xc8, 0x06, 0x00, // mov byte [+0xab461c5], 0
    0xc3, // ret
    0xb2, 0x01, // mov dl, 1
    0xe9, 0xe7, 0x86, 0x4b, 0xfe, // jmp +0x2370c10
];

/// +0x2370e40's call of the schedule `hours` ahead, which omits `time_offset`.
const NOW_CHECK: CodeSite = CodeSite {
    at: 0x237_0e5a,
    what: "the hand-back's look at the schedule",
    // call +0x1581280; nop; add rsp, 38h; ret
    bytes: &[
        0xe8, 0x21, 0x04, 0x21, 0xff, 0x90, 0x48, 0x83, 0xc4, 0x38, 0xc3,
    ],
};

/// The release's two `add_seconds` calls probing the schedule ahead.
const PROBES: [CodeSite; 2] = [
    CodeSite {
        at: 0x237_1c83,
        what: "the release's probe of the schedule",
        bytes: &[0xc5, 0xf8, 0x77, 0xe8, 0x25, 0xb3, 0xe3, 0x02], // vzeroupper; call +0x51acfb0
    },
    CodeSite {
        at: 0x237_1ce8,
        what: "the release's second probe of the schedule",
        bytes: &[0xc5, 0xf8, 0x77, 0xe8, 0xc0, 0xb2, 0xe3, 0x02], // vzeroupper; call +0x51acfb0
    },
];

/// The release's hold: clock date + segment end time (`+0x30136a0`), compared
/// against the clock (`lea rcx, [+0xab5cdc0]`).
const HOLD: CodeSite = CodeSite {
    at: 0x237_1de8,
    what: "the release's hold",
    bytes: &[
        0x48, 0x8d, 0x5c, 0x24, 0x70, // lea rbx, [rsp+70h]
        0x48, 0x89, 0xfa, // mov rdx, rdi
        0x48, 0x89, 0xd9, // mov rcx, rbx
        0xe8, 0xa8, 0x18, 0xca, 0x00, // call +0x30136a0
        0x48, 0x8d, 0x0d, 0xc1, 0xaf, 0x7e, 0x08, // lea rcx, [+0xab5cdc0]
    ],
};
const HOLD_CALL: usize = 11;
const HOLD_LEA: usize = 16;

#[cfg(any(windows, test))]
fn mov_rax(value: usize) -> [u8; 10] {
    let mut out = [0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0];
    out[2..].copy_from_slice(&(value as u64).to_le_bytes());
    out
}

/// Stands in for `add_seconds(date, seconds)`: adds `trunc(time_offset * 86400)`
/// to `edx` and tail-jumps to `ADD_SECONDS`. Only `rax`, `eax`, `xmm0` change.
#[cfg(any(windows, test))]
fn probe_stub(base: usize) -> Vec<u8> {
    let mut code = mov_rax(base + TIME_OFFSET).to_vec();
    code.extend([0xc5, 0xfa, 0x10, 0x00]); // vmovss xmm0, [rax]
    code.extend(mov_rax(base + SECONDS_PER_DAY));
    code.extend([0xc5, 0xfa, 0x59, 0x00]); // vmulss xmm0, xmm0, [rax]
    code.extend([0xc5, 0xfa, 0x2c, 0xc0]); // vcvttss2si eax, xmm0
    code.extend([0x01, 0xc2]); // add edx, eax
    code.extend(mov_rax(base + ADD_SECONDS));
    code.extend([0xff, 0xe0]); // jmp rax
    code
}

/// Stands in for `eval_at_hours(xmm0 hours, rdx, r8)`: adds `time_offset * 24`
/// to `xmm0` and tail-jumps to `EVAL_AT_HOURS`. Only `rax` and `xmm1` change.
#[cfg(any(windows, test))]
fn look_stub(base: usize) -> Vec<u8> {
    let mut code = mov_rax(base + TIME_OFFSET).to_vec();
    code.extend([0xc5, 0xfa, 0x10, 0x08]); // vmovss xmm1, [rax]
    code.extend(mov_rax(base + HOURS_PER_DAY));
    code.extend([0xc5, 0xf2, 0x59, 0x08]); // vmulss xmm1, xmm1, [rax]
    code.extend([0xc5, 0xfa, 0x58, 0xc1]); // vaddss xmm0, xmm0, xmm1
    code.extend(mov_rax(base + EVAL_AT_HOURS));
    code.extend([0xff, 0xe0]); // jmp rax
    code
}

/// Prologue of [`hold_stub`] and its Windows x64 `UNWIND_INFO`:
/// `push rsi; push rdi; push rbx; sub rsp, 20h`.
#[cfg(any(windows, test))]
const HOLD_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
#[cfg(any(windows, test))]
const HOLD_UNWIND: [u8; 12] = [
    0x01, 0x07, 0x04, 0x00, // version 1, prologue 7 bytes, 4 codes, no frame register
    0x07, 0x32, // at 7: UWOP_ALLOC_SMALL 0x20
    0x03, 0x30, // at 3: UWOP_PUSH_NONVOL rbx
    0x02, 0x70, // at 2: UWOP_PUSH_NONVOL rdi
    0x01, 0x60, // at 1: UWOP_PUSH_NONVOL rsi
];

/// Stands in for `+0x30136a0(rcx date-time out, rdx time)`: copies the world
/// clock into `shifted`, adds `day_offset` days and `trunc(time_offset * 86400)`
/// seconds, then initializes `out` with the shifted date and target time.
#[cfg(any(windows, test))]
fn hold_stub(base: usize, shifted: usize) -> Vec<u8> {
    let call = |code: &mut Vec<u8>, to: usize| {
        code.extend(mov_rax(base + to));
        code.extend([0xff, 0xd0]); // call rax
    };
    let mut code = HOLD_PROLOGUE.to_vec();
    code.extend([0x48, 0x89, 0xcf]); // mov rdi, rcx
    code.extend([0x48, 0x89, 0xd6]); // mov rsi, rdx
    code.extend([0x48, 0xbb]); // mov rbx, shifted
    code.extend((shifted as u64).to_le_bytes());
    code.extend(mov_rax(base + CLOCK));
    code.extend([0xc5, 0xfc, 0x10, 0x00]); // vmovups ymm0, [rax]
    code.extend([0xc5, 0xfc, 0x11, 0x03]); // vmovups [rbx], ymm0
    code.extend([0xc5, 0xf8, 0x77]); // vzeroupper
    code.extend([0x48, 0x89, 0xd9]); // mov rcx, rbx
    code.extend(mov_rax(base + DAY_OFFSET));
    code.extend([0x8b, 0x10]); // mov edx, [rax]
    call(&mut code, ADD_DAYS);
    code.extend(mov_rax(base + TIME_OFFSET));
    code.extend([0xc5, 0xfa, 0x10, 0x00]); // vmovss xmm0, [rax]
    code.extend(mov_rax(base + SECONDS_PER_DAY));
    code.extend([0xc5, 0xfa, 0x59, 0x00]); // vmulss xmm0, xmm0, [rax]
    code.extend([0xc5, 0xfa, 0x2c, 0xd0]); // vcvttss2si edx, xmm0
    code.extend([0x48, 0x89, 0xd9]); // mov rcx, rbx
    call(&mut code, ADD_SECONDS);
    code.extend([0x48, 0x89, 0xf9]); // mov rcx, rdi
    call(&mut code, DATE_INIT);
    code.extend([0x48, 0x8d, 0x4f, 0x10]); // lea rcx, [rdi+10h]
    call(&mut code, TIME_INIT);
    code.extend([0x48, 0x89, 0xf9]); // mov rcx, rdi
    code.extend([0x8b, 0x53, 0x04]); // mov edx, [rbx+4]
    code.extend([0x44, 0x8b, 0x43, 0x08]); // mov r8d, [rbx+8]
    code.extend([0x44, 0x8b, 0x4b, 0x0c]); // mov r9d, [rbx+0ch]
    call(&mut code, SET_DATE);
    code.extend([0x48, 0x8d, 0x4f, 0x10]); // lea rcx, [rdi+10h]
    code.extend([0x48, 0x89, 0xf2]); // mov rdx, rsi
    call(&mut code, SET_TIME);
    code.extend([0x48, 0x89, 0xf8]); // mov rax, rdi
    code.extend([0x48, 0x83, 0xc4, 0x20]); // add rsp, 20h
    code.extend([0x5b, 0x5f, 0x5e, 0xc3]); // pop rbx; pop rdi; pop rsi; ret
    code
}

/// Appends aligned `UNWIND_INFO` and a single `IMAGE_RUNTIME_FUNCTION_ENTRY`
/// relative to the start of `code`. Returns `(blob, entry_offset)`.
#[cfg(any(windows, test))]
fn with_unwind(code: Vec<u8>) -> (Vec<u8>, usize) {
    let info = code.len().next_multiple_of(4);
    let entry = info + HOLD_UNWIND.len();
    let mut out = code.clone();
    out.resize(info, 0xcc);
    out.extend(HOLD_UNWIND);
    for field in [0u32, code.len() as u32, info as u32] {
        out.extend(field.to_le_bytes());
    }
    (out, entry)
}

#[cfg(windows)]
unsafe fn add_unwind(code: usize, entry: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable,
    };
    // SAFETY: `code + entry` holds a 4-byte-aligned `IMAGE_RUNTIME_FUNCTION_ENTRY`
    // inside permanent executable stub memory.
    unsafe {
        RtlAddFunctionTable(
            (code + entry) as *const IMAGE_RUNTIME_FUNCTION_ENTRY,
            1,
            code as u64,
        )
    }
}

/// Applies the in-place 3-bug weather schedule fix (`VICTORY_WEATHER=fix`).
/// Verifies all six sites before writing any byte; leaves unrecognized builds untouched.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply_fix(base: usize, size: usize) -> Patched {
    let sites = [&PREV_DAY, &CLEAR, &NOW_CHECK, &PROBES[0], &PROBES[1], &HOLD];
    for site in sites {
        // SAFETY: caller's promise.
        let found = unsafe { matches(base, size, site) };
        if found != FramePatched::Done {
            tracing::warn!(
                site = format_args!("{:#x}", site.at),
                what = site.what,
                ?found,
                "weather: fix not applied, unexpected title bytes (another build?)"
            );
            return Patched::Differs;
        }
    }
    let hold_at = base + HOLD.at;
    let Ok(shifted_ptr) = crate::near::alloc_near_range(hold_at + HOLD_LEA..hold_at + HOLD_LEA + 7, 32)
    else {
        tracing::warn!("weather: fix not applied, no near memory for shifted clock scratch");
        return Patched::Failed;
    };
    let shifted = shifted_ptr as usize;
    let build = || -> Result<Vec<(&'static CodeSite, Vec<u8>)>, &'static str> {
        let near = |at: usize, bytes: &[u8]| {
            crate::near::place_near("weather", at, bytes).ok_or("no memory near the title")
        };
        let reach = |at: usize, to: usize| crate::near::call(at, to).ok_or("out of reach");

        let (hold, entry) = with_unwind(hold_stub(base, shifted));
        let hold_code = near(hold_at + HOLD_CALL, &hold)?;
        let probe = near(base + PROBES[0].at, &probe_stub(base))?;
        let look = near(base + NOW_CHECK.at, &look_stub(base))?;

        let mut held = HOLD.bytes.to_vec();
        held[HOLD_CALL..HOLD_CALL + 5].copy_from_slice(&reach(hold_at + HOLD_CALL, hold_code)?);
        let clock = crate::near::rel32(hold_at + HOLD_LEA + 7, shifted).ok_or("out of reach")?;
        held[HOLD_LEA + 3..HOLD_LEA + 7].copy_from_slice(&clock);

        let mut writes = vec![(&HOLD, held)];
        for site in &PROBES {
            let mut code = site.bytes.to_vec();
            code[3..8].copy_from_slice(&reach(base + site.at + 3, probe)?);
            writes.push((site, code));
        }
        writes.push((&NOW_CHECK, reach(base + NOW_CHECK.at, look)?.to_vec()));
        writes.push((&PREV_DAY, PREV_DAY_FIXED.to_vec()));
        writes.push((&CLEAR, CLEAR_FIXED.to_vec()));

        // SAFETY: `hold_code + entry` lives in permanent stub memory.
        if !unsafe { add_unwind(hold_code, entry) } {
            return Err("stub unwind table registration failed");
        }
        Ok(writes)
    };
    let writes = match build() {
        Ok(writes) => writes,
        Err(why) => {
            tracing::warn!(why, "weather: fix not applied");
            // SAFETY: `shifted_ptr` was allocated above and is unreferenced.
            unsafe { crate::near::free_near(shifted_ptr) };
            return Patched::Failed;
        }
    };
    for (site, code) in writes {
        // SAFETY: caller's promise; every site was byte-verified above.
        let done = unsafe { write(base, size, site, &code) };
        tracing::info!(
            site = format_args!("{:#x}", site.at),
            what = site.what,
            ?done,
            "weather: fix patched"
        );
        if done != FramePatched::Done {
            return Patched::Failed;
        }
    }
    Patched::Done
}

// ============================================================================
// Mode 2: Darner / VI-Patch cycle override (`VICTORY_WEATHER=varied|classic`)
// ============================================================================

/// A same-length rewrite of whole instructions: where (image offset), what is
/// there, what goes there (hex).
pub struct Site {
    pub at: usize,
    pub old: &'static str,
    pub new: &'static str,
}

impl Site {
    /// The bytes it rewrites.
    pub const fn len(&self) -> usize {
        self.old.len() / 2
    }
}

pub const SITES: [Site; 6] = [
    // mov rdx,[sets] ; lea rcx,[rcx+rcx*2] ; mov r8d,[rdi+4] ; mov rcx,[rdx+rcx*8+8] ;
    // lea rdx,[r8+r8*4] ; movzx ecx,word [rcx+rdx*8+10h]   (then: xor edx,edx ; div ecx)
    // -> mov r8d,[rdi+4] ; imul eax,eax,67 ; movzx ecx,word [types count] ;
    //    cmp ecx,181 ; jbe +5 ; mov ecx,181 ; nop
    Site {
        at: 0x158_1320,
        old: "488b1511525c09488d0c49448b4704488b4cca084b8d14800fb74cd110",
        new: "448b47046bc0430fb70d02525c0981f9b50000007605b9b50000006690",
    },
    // mov rax,[rax+rdx*8+8] ; mov eax,[rax+r8*4]  ->  mov eax,r8d ; nop
    Site {
        at: 0x158_13dd,
        old: "488b44d008428b0480",
        new: "4489c0660f1f440000",
    },
    // The previous entry's type, whole: (entry - 1) % entries, looked up in the cycle ->
    // mov eax,[rcx+8] ; movzx ecx,word [types count] ; cmp ecx,181 ; jbe +5 ; mov ecx,181 ;
    // imul edx,ecx,67 ; add eax,edx ; sub eax,67 ; xor edx,edx ; div ecx ; mov eax,edx ;
    // lea rax,[rax+rax*4] ; shl rax,4 ; add rax,[types] ; ret
    Site {
        at: 0x237_0f00,
        old: "8b11488b052f567d08448b4104488d14524f8d0480488b54d0088b41084e8b4cc208420fb74cc210ffc831d2f7f1418b0491488d048048c1e004480305e7557d08c3",
        new: "8b41080fb70d26567d0881f9b50000007605b9b50000006bd14301d083e84331d2f7f189d0488d048048c1e004480305f4557d08c3cccccccccccccccccccccccccc",
    },
    // mov r8d,[entry] ; mov rax,[rax+rdx*8+8] ; mov eax,[rax+r8*4]  ->  mov eax,[entry] ; nop
    Site {
        at: 0x5ea_b53a,
        old: "448b050fb0c904488b44d008428b0480",
        new: "8b0510b0c904662e0f1f840000000000",
    },
    // mov rax,[rax+rdx*8+8] ; mov eax,[rax+rcx*4]  ->  mov eax,ecx ; nop
    Site {
        at: 0x237_1eec,
        old: "488b44d0088b0488",
        new: "89c8660f1f440000",
    },
    // mov rax,[rax+rdx*8+8] ; mov ecx,[rax+rcx*4]  ->  mov ecx,ecx ; nop
    Site {
        at: 0x237_1f50,
        old: "488b44d0088b0c88",
        new: "89c9660f1f440000",
    },
];

#[cfg(any(windows, test))]
fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

// Verify every site before the first write. Restore previously written sites
// if any write fails. A failed rollback is fatal to the caller.
#[cfg(any(windows, test))]
fn apply_sites(
    mut matches: impl FnMut(usize, &[u8]) -> bool,
    mut patch: impl FnMut(usize, &[u8], &[u8]) -> bool,
) -> Patched {
    if !SITES.iter().all(|s| matches(s.at, &bytes(s.old))) {
        return Patched::Differs;
    }
    for (i, site) in SITES.iter().enumerate() {
        if !patch(site.at, &bytes(site.old), &bytes(site.new)) {
            let mut restored = true;
            for done in SITES[..i].iter().rev() {
                restored &= patch(done.at, &bytes(done.new), &bytes(done.old));
            }
            return if restored {
                Patched::Failed
            } else {
                Patched::RollbackFailed
            };
        }
    }
    Patched::Done
}

/// Apply the Darner weather rewrite to the mapped title before it runs.
///
/// # Safety
/// The image described by info is mapped at base, with readable executable
/// sections; no thread may execute or modify the image during this call.
#[cfg(windows)]
pub unsafe fn apply_classic(base: usize, info: &victory_pe::ImageInfo) -> Patched {
    let in_code = |at: usize, len: usize| {
        at.checked_add(len).is_some_and(|end| {
            end <= info.size_of_image as usize
                && info.sections.iter().any(|s| {
                    let start = s.rva as usize;
                    s.characteristics & 0x2000_0000 != 0
                        && at >= start
                        && start
                            .checked_add(s.virtual_size.max(s.file_size) as usize)
                            .is_some_and(|limit| end <= limit)
                })
        })
    };
    apply_sites(
        |at, old| {
            in_code(at, old.len())
                && base.checked_add(at).is_some_and(|target| {
                    // SAFETY: checked executable section and caller's mapped image.
                    unsafe { std::slice::from_raw_parts(target as *const u8, old.len()) == old }
                })
        },
        |at, old, new| {
            // SAFETY: all six executable sites were checked before writing.
            unsafe { crate::detour::patch(base + at, old, new).is_ok() }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rewrite_is_as_long_as_what_it_replaces() {
        for s in &SITES {
            assert_eq!(s.old.len(), s.new.len(), "title+{:#x}", s.at);
            assert_eq!(bytes(s.old).len(), s.len());
        }
        assert_eq!(PREV_DAY_FIXED.len(), PREV_DAY.bytes.len());
        assert_eq!(CLEAR_FIXED.len(), CLEAR.bytes.len());
    }

    #[test]
    fn in_place_fix_rip_relative_targets_are_exact() {
        let target = |site_at: usize, code: &[u8], disp_at: usize, next_at: usize| -> i64 {
            let d = i32::from_le_bytes(code[disp_at..disp_at + 4].try_into().unwrap());
            (site_at + next_at) as i64 + i64::from(d)
        };
        // PREV_DAY and PREV_DAY_FIXED both add [+0xab46528] (weather types array).
        assert_eq!(target(PREV_DAY.at, PREV_DAY.bytes, 21, 25), 0xab4_6528);
        assert_eq!(target(PREV_DAY.at, PREV_DAY_FIXED, 23, 27), 0xab4_6528);

        // CLEAR and CLEAR_FIXED both jump to +0x2370c10; CLEAR_FIXED clears +0xab461c5.
        assert_eq!(target(CLEAR.at, CLEAR.bytes, 7, 11), 0x237_0c10);
        assert_eq!(target(CLEAR.at, CLEAR_FIXED, 6, 11), 0xab4_61c5);
        assert_eq!(target(CLEAR.at, CLEAR_FIXED, 15, 19), 0x237_0c10);

        // NOW_CHECK calls EVAL_AT_HOURS (+0x1581280).
        assert_eq!(
            target(NOW_CHECK.at, NOW_CHECK.bytes, 1, 5),
            EVAL_AT_HOURS as i64
        );
        // Both PROBES call ADD_SECONDS (+0x51acfb0).
        for probe in &PROBES {
            assert_eq!(target(probe.at, probe.bytes, 4, 8), ADD_SECONDS as i64);
        }
        // HOLD calls +0x30136a0 and loads CLOCK (+0xab5cdc0).
        assert_eq!(
            target(HOLD.at, HOLD.bytes, HOLD_CALL + 1, HOLD_CALL + 5),
            0x301_36a0
        );
        assert_eq!(
            target(HOLD.at, HOLD.bytes, HOLD_LEA + 3, HOLD_LEA + 7),
            CLOCK as i64
        );
    }

    #[test]
    fn hold_stub_unwind_entry_is_aligned_and_well_formed() {
        let code = hold_stub(0x1_4000_0000, 0x1_4001_0000);
        assert!(code.starts_with(&HOLD_PROLOGUE));
        assert_eq!(*code.last().unwrap(), 0xc3);
        let code_len = code.len() as u32;
        let (blob, entry) = with_unwind(code);
        assert_eq!(entry % 4, 0);
        assert_eq!(blob.len(), entry + 12);
        let begin = u32::from_le_bytes(blob[entry..entry + 4].try_into().unwrap());
        let end = u32::from_le_bytes(blob[entry + 4..entry + 8].try_into().unwrap());
        let unwind_at = u32::from_le_bytes(blob[entry + 8..entry + 12].try_into().unwrap());
        assert_eq!(begin, 0);
        assert_eq!(end, code_len);
        assert_eq!(unwind_at as usize, code_len.next_multiple_of(4) as usize);
        assert_eq!(
            &blob[unwind_at as usize..unwind_at as usize + HOLD_UNWIND.len()],
            &HOLD_UNWIND
        );
        // Probe and look stubs tail-jump cleanly via `jmp rax`.
        assert!(probe_stub(0x1_4000_0000).ends_with(&[0xff, 0xe0]));
        assert!(look_stub(0x1_4000_0000).ends_with(&[0xff, 0xe0]));
    }

    #[test]
    fn the_rip_relative_operands_reach_the_weather_globals() {
        let rel = |site: usize, from: usize, next: usize| {
            let b = bytes(SITES[site].new);
            let d = i32::from_le_bytes(b[from..from + 4].try_into().unwrap());
            (SITES[site].at + next) as i64 + i64::from(d)
        };
        assert_eq!(rel(0, 10, 14), 0xab4_6530); // movzx ecx, word [count]
        assert_eq!(rel(2, 6, 10), 0xab4_6530);
        assert_eq!(rel(2, 0x30, 0x34), 0xab4_6528); // add rax, [types]
        assert_eq!(rel(3, 2, 6), 0xab4_6550); // mov eax, [entry]
    }

    #[test]
    fn the_previous_entry_is_the_last_tick_s() {
        for n in [5u32, 100, 181] {
            for t in 1..2000u32 {
                let entry = t * 67 % n;
                assert_eq!((entry + 67 * n - 67) % n, (t - 1) * 67 % n);
            }
        }
    }

    #[test]
    fn menu_exposes_weather_with_stock_default() {
        let settings = victory_core::menu::parse_defs(include_str!("../../../run.conf.default"));
        let setting = settings
            .iter()
            .find(|s| s.name == "VICTORY_WEATHER")
            .unwrap();
        assert_eq!(setting.default, "game");
        assert_eq!(setting.label, "Weather");
        assert_eq!(setting.choices, ["game", "fix", "varied"]);
    }

    #[test]
    fn stock_default_and_explicit_opt_in() {
        for value in ["", "game", "off", "0"] {
            assert_eq!(parse(value), Ok(WeatherMode::Off));
        }
        for value in ["fix", "FIX", "schedule", "1", " fix "] {
            assert_eq!(parse(value), Ok(WeatherMode::Fix));
        }
        for value in ["varied", "CLASSIC", " varied "] {
            assert_eq!(parse(value), Ok(WeatherMode::Classic));
        }
        assert!(parse("random").is_err());
    }

    #[test]
    fn every_site_must_match_before_any_write() {
        use std::cell::Cell;
        for bad in SITES.iter().map(|s| s.at) {
            let writes = Cell::new(0);
            let result = apply_sites(
                |at, _| at != bad,
                |_, _, _| {
                    writes.set(writes.get() + 1);
                    true
                },
            );
            assert_eq!(result, Patched::Differs);
            assert_eq!(writes.get(), 0);
        }
    }

    #[test]
    fn all_sites_apply_or_restore() {
        use std::{cell::RefCell, collections::BTreeMap};
        let original: BTreeMap<_, _> = SITES.iter().map(|s| (s.at, bytes(s.old))).collect();
        for fail in 0..=SITES.len() {
            let state = RefCell::new(original.clone());
            let mut writes = 0;
            let result = apply_sites(
                |at, old| state.borrow().get(&at).is_some_and(|b| b == old),
                |at, old, new| {
                    let mut state = state.borrow_mut();
                    assert_eq!(state[&at], old);
                    if writes == fail {
                        writes += 1;
                        return false;
                    }
                    writes += 1;
                    state.insert(at, new.to_vec());
                    true
                },
            );
            if fail < SITES.len() {
                assert_eq!(result, Patched::Failed);
                assert_eq!(*state.borrow(), original);
            } else {
                assert_eq!(result, Patched::Done);
                for s in &SITES {
                    assert_eq!(state.borrow()[&s.at], bytes(s.new));
                }
            }
        }
    }

    #[test]
    fn failed_rollback_is_reported() {
        let mut writes = 0;
        assert_eq!(
            apply_sites(
                |_, _| true,
                |_, _, _| {
                    writes += 1;
                    writes == 1
                }
            ),
            Patched::RollbackFailed
        );
    }
}
