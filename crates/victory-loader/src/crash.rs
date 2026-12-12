//! Names the faulting code when title code crashes.
//!
//! A vectored handler sees every exception first, so it only prints the
//! kinds that end a process (access violations and the like, and
//! breakpoints: titles assert with `int3`, fatal without a debugger) as
//! first-chance, since a handler may still take them (ntdll's loader does
//! with its own probes). What nobody handles, of any kind (an uncaught C++
//! exception too), is reported from the unhandled-exception filter
//! (`report_unhandled`, which the runtime calls ahead of the title's own)
//! and appended to the crash log, with the title's last debug output, which
//! often states the reason. Panics of ours go to the crash log too.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT, EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_IN_PAGE_ERROR, EXCEPTION_INT_DIVIDE_BY_ZERO, EXCEPTION_PRIV_INSTRUCTION,
    EXCEPTION_STACK_OVERFLOW, HMODULE,
};

use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, EXCEPTION_POINTERS, IMAGE_RUNTIME_FUNCTION_ENTRY, M128A,
    RtlLookupFunctionEntry, RtlVirtualUnwind, SetUnhandledExceptionFilter, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadStackLimits, TerminateProcess,
};

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
/// Frames listed per report.
pub(crate) const MAX_FRAMES: usize = 40;

/// Memory saved to files when a crash is reported: (address, length, file).
#[cfg(feature = "diagnostics")]
static SAVE: std::sync::OnceLock<Vec<(usize, usize, std::path::PathBuf)>> =
    std::sync::OnceLock::new();

/// Debugging aid: on a reported crash, also write each `[address, address
/// + len)` (readable title memory, e.g. an engine table) to its file.
#[cfg(feature = "diagnostics")]
pub fn save_on_crash(ranges: Vec<(usize, usize, std::path::PathBuf)>) {
    let _ = SAVE.set(ranges);
}

/// The file crash reports are appended to, besides being printed.
static LOG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Also appends every unhandled-exception report and panic to `file`, so a
/// crash can be read after the console is gone.
pub fn log_crashes_to(file: std::path::PathBuf) {
    if LOG.set(file).is_ok() {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            print(info);
            append_to_log(&format!(
                "VIctory: panic on thread {:?}: {info}\n{}",
                std::thread::current().name().unwrap_or("?"),
                title_output()
            ));
        }));
    }
}

/// Appends a failure that is not an exception (the host GPU's) to the crash
/// log, with the title's last debug output, and prints it.
pub fn log_crash(text: &str) {
    let text = format!(
        "{text}
{}",
        title_output()
    );
    eprint!("{text}");
    append_to_log(&text);
}

fn append_to_log(text: &str) {
    use std::io::Write;
    let Some(file) = LOG.get() else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file);
    if let Ok(mut f) = opened {
        let _ = write!(
            f,
            "unix time {now}, process {}\n{text}\n",
            std::process::id()
        );
    }
}

/// The title's last lines of debug output, kept for crash reports.
static SAID: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
const SAID_LINES: usize = 8;

/// Keeps a line of the title's debug output for the next crash report.
pub fn note_title_output(line: &str) {
    if line.is_empty() {
        return;
    }
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() == SAID_LINES {
        said.pop_front();
    }
    said.push_back(line.to_owned());
}

/// The kept lines, one per report line; nothing if another thread holds
/// them (it may be the one that faulted).
fn title_output() -> String {
    let Ok(said) = SAID.try_lock() else {
        return String::new();
    };
    said.iter()
        .map(|l| format!("  title said: {l}\n"))
        .collect()
}

/// Installs the handlers; call once before running title code.
pub fn report_crashes() {
    ensure_unwind_guard_installed();
    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        unsafe { report_unhandled(info) };
        EXCEPTION_CONTINUE_SEARCH
    }
    // SAFETY: registers handlers that only read the exception they are
    // given; the title's own filter, once it sets one, takes the place of
    // ours and calls `report_unhandled` first.
    unsafe {
        AddVectoredExceptionHandler(0, Some(handler));
        SetUnhandledExceptionFilter(Some(filter));
    }
}

pub fn end_on_crash() {
    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        unsafe {
            report_unhandled(info);
            let code = (*(*info).ExceptionRecord).ExceptionCode as u32;
            TerminateProcess(GetCurrentProcess(), code);
        }
        EXCEPTION_CONTINUE_SEARCH
    }
    unsafe {
        SetUnhandledExceptionFilter(Some(filter));
    }
}

/// What the vectored handler reports as it happens.
const FATAL: [i32; 6] = [
    EXCEPTION_ACCESS_VIOLATION,
    EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_PRIV_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO,
    EXCEPTION_STACK_OVERFLOW,
    EXCEPTION_BREAKPOINT,
];

/// Console CPUs are Zen 2: titles use AMD-only instructions Intel CPUs
/// lack. Does their job instead: `clzero` (`0f 01 fc`) zeroes the 64-byte
/// line at `rax` (see [`clzero`] for the loops around it);
/// `monitorx`/`mwaitx` (`0f 01 fa`/`fb`) are wait hints, so a spin loop
/// around them works with mwaitx as a yield; `rdpru` (`0f 01 fd`) reads
/// MPERF (`ecx` 0) or APERF (1), cycles at the nominal and the actual
/// frequency, and gets the time-stamp counter for both: a core that never
/// changes frequency.
unsafe fn emulate_amd_only(info: *mut EXCEPTION_POINTERS) -> bool {
    // SAFETY: the system passes valid exception pointers; the faulting
    // instruction's bytes are readable, as the CPU just fetched them.
    unsafe {
        let record = &*(*info).ExceptionRecord;
        let context = &mut *(*info).ContextRecord;
        if record.ExceptionCode != EXCEPTION_ILLEGAL_INSTRUCTION {
            return false;
        }
        let code = context.Rip as *const u8;
        match code.cast::<[u8; 3]>().read_unaligned() {
            [0x0f, 0x01, 0xfc] => return clzero(context),
            [0x0f, 0x01, 0xfa] => {}
            [0x0f, 0x01, 0xfb] => std::thread::yield_now(),
            [0x0f, 0x01, 0xfd] => {
                // Flags are left as they are: a Zen 3 changes none, for
                // known counters or not (measured in user mode).
                let known = context.Rcx as u32 <= 1;
                let cycles = if known {
                    std::arch::x86_64::_rdtsc()
                } else {
                    0
                };
                context.Rax = cycles & 0xffff_ffff;
                context.Rdx = cycles >> 32;
            }
            _ => {
                // Only bytes inside the faulting instruction's page are read: the next page may
                // not be mapped.
                let room = 0x1000 - (context.Rip as usize & 0xfff);
                let mut bytes = [0u8; 32];
                let n = room.min(bytes.len());
                std::ptr::copy_nonoverlapping(code, bytes.as_mut_ptr(), n);
                if let Some(pass) = clwb_loop(&bytes[..n])
                    && let Some(end) =
                        clwb_loop_end(*gpr(context, pass.base), *gpr(context, pass.limit))
                {
                    // A whole write-back loop in one exception (see `clwb_loop`).
                    let limit = *gpr(context, pass.limit);
                    *gpr(context, pass.base) = end;
                    let flags = cmp_flags(end, limit);
                    context.EFlags = context.EFlags & !CMP_FLAGS | flags;
                    context.Rip += pass.len as u64;
                    return true;
                }
                if let Some(len) = clwb_len(&bytes[..n]) {
                    // A write-back hint: the PC's memory is coherent, so it has nothing to do.
                    context.Rip += len as u64;
                    return true;
                }
                let Some(len) = sse4a(code, &mut context.Anonymous.FltSave.XmmRegisters) else {
                    return false;
                };
                context.Rip += len as u64;
                return true;
            }
        }
        context.Rip += 3;
    }
    true
}

/// `clwb m8` (`66 [rex] 0f ae /6`, a memory operand), which Intel CPUs before
/// Ice Lake lack: its length, or `None` for any other instruction.
fn clwb_len(code: &[u8]) -> Option<usize> {
    let at = if *code.get(1)? & 0xf0 == 0x40 { 2 } else { 1 };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    if mode == 3 || (modrm >> 3) & 7 != 6 {
        return None;
    }
    let mut len = at + 3;
    let mut base = rm;
    if rm == 4 {
        base = *code.get(len)? & 7;
        len += 1;
    }
    len += match mode {
        0 if rm == 5 || (rm == 4 && base == 5) => 4,
        1 => 1,
        2 => 4,
        _ => 0,
    };
    (len <= code.len()).then_some(len)
}

/// A `clwb` write-back loop as the title's compilers build it, one cache line a
/// pass (`base` and `limit` any registers):
///
/// ```text
/// top: clwb [base]
///      add  base, 0x40
///      cmp  base, limit
///      jbe  top
/// ```
///
/// An exception costs about a microsecond and the title writes back whole
/// buffers this way while it loads, so the loop is done in one: `clwb` has
/// nothing to do on the PC, `base` ends past `limit` as the last pass leaves it.
struct ClwbLoop {
    base: u8,
    limit: u8,
    /// Bytes from `clwb` to the instruction after `jbe`.
    len: usize,
}

/// The `base` value left after a `clwb_loop` finishes without wrapping past
/// `u64::MAX`, or `None` if `add base, 0x40` would overflow or wrap (in which
/// case we fall through to single-instruction `clwb` emulation).
fn clwb_loop_end(base: u64, limit: u64) -> Option<u64> {
    let step = if base <= limit {
        ((limit - base) / 64 + 1).checked_mul(64)?
    } else {
        64
    };
    let end = base.checked_add(step)?;
    (end > limit).then_some(end)
}

fn clwb_loop(code: &[u8]) -> Option<ClwbLoop> {
    // clwb [base]: 66 [40|41] 0f ae, ModRM mod 00, reg 6, no SIB or displacement.
    let (rex, at) = match code.get(1)? {
        0x40 | 0x41 => (code[1], 2),
        _ => (0, 1),
    };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let rm = modrm & 7;
    if modrm >> 6 != 0 || (modrm >> 3) & 7 != 6 || rm == 4 || rm == 5 {
        return None;
    }
    let base = rm | (rex & 1) << 3;
    // add base, 0x40: REX.W(+B) 83 /0 ib.
    let add = at + 3;
    if *code.get(add..add + 4)? != [0x48 | base >> 3, 0x83, 0xc0 | (base & 7), 0x40] {
        return None;
    }
    // cmp base, limit: REX.W 39 /r with base in r/m.
    let cmp = add + 4;
    let &[cmp_rex @ 0x48..=0x4f, 0x39, cmp_modrm] = code.get(cmp..cmp + 3)? else {
        return None;
    };
    if cmp_modrm >> 6 != 3 || (cmp_modrm & 7 | (cmp_rex & 1) << 3) != base {
        return None;
    }
    let limit = (cmp_modrm >> 3) & 7 | (cmp_rex & 4) << 1;
    // jbe top.
    let jump = cmp + 3;
    let len = jump + 2;
    if *code.get(jump)? != 0x76 || i64::from(*code.get(jump + 1)? as i8) != -(len as i64) {
        return None;
    }
    (limit != base).then_some(ClwbLoop { base, limit, len })
}

/// `clzero` at `context.Rip`. An exception costs about a microsecond and
/// titles clear tens of kilobytes at a time, a line per pass, so the two
/// loops compilers build around the instruction are done whole in one
/// exception, leaving registers and flags as their last pass would (`a`
/// and `b` any registers but `rax`):
///
/// ```text
/// top: clzero                 top: mov rax, a
///      add rax, 0x40               add a, 0x40
///      cmp rax, b                  clzero
///      jb  top                     cmp a, b
///                                  jb  top
/// ```
///
/// Anything else around it is one line and the next instruction.
///
/// # Safety
/// `context` is the state of a thread that faulted at a `clzero`; the
/// lines its registers name are the title's to zero.
unsafe fn clzero(context: &mut CONTEXT) -> bool {
    // SAFETY: (every use) a line the title asked to zero.
    let zero = |rax: u64| unsafe { ((rax & !63) as *mut u8).write_bytes(0, 64) };
    let at = context.Rip as usize;
    // The loops' other instructions are read only where that stays inside
    // the faulting instruction's page (the next one may not be mapped).
    let page = at & 0xfff;
    if page + 12 <= 0x1000 {
        // SAFETY: inside the page the CPU fetched the instruction from.
        let after = unsafe { &*((at + 3) as *const [u8; 9]) };
        if let [0x48, 0x83, 0xc0, 0x40, cmp @ .., 0x72, 0xf4] = after
            && let Some((0, limit)) = compare_registers(cmp)
            && limit != 0
        {
            let limit = *gpr(context, limit);
            loop {
                zero(context.Rax);
                context.Rax = context.Rax.wrapping_add(0x40);
                if context.Rax >= limit {
                    break;
                }
            }
            context.EFlags = context.EFlags & !CMP_FLAGS | cmp_flags(context.Rax, limit);
            context.Rip += 12;
            return true;
        }
    }
    if (7..=0x1000 - 8).contains(&page) {
        // SAFETY: inside the page the CPU fetched the instruction from.
        let (before, after) = unsafe {
            (
                &*((at - 7) as *const [u8; 7]),
                &*((at + 3) as *const [u8; 5]),
            )
        };
        if let [
            rex @ (0x48 | 0x4c),
            0x89,
            load,
            add_rex @ (0x48 | 0x49),
            0x83,
            add,
            0x40,
        ] = *before
            && let [cmp @ .., 0x72, 0xf1] = after
            && let Some((a, b)) = compare_registers(cmp)
            && load & 0xc7 == 0xc0
            && a == (load >> 3) & 7 | (rex & 4) << 1
            && add & 0xf8 == 0xc0
            && a == add & 7 | (add_rex & 1) << 3
            && a != 0
            && b != 0
        {
            let limit = *gpr(context, b);
            loop {
                zero(context.Rax);
                let next = *gpr(context, a);
                if next >= limit {
                    break;
                }
                context.Rax = next;
                *gpr(context, a) = next.wrapping_add(0x40);
            }
            context.EFlags = context.EFlags & !CMP_FLAGS | cmp_flags(*gpr(context, a), limit);
            context.Rip += 8;
            return true;
        }
    }
    zero(context.Rax);
    context.Rip += 3;
    true
}

/// `cmp rm, reg` between 64-bit registers (`REX.W 39 /r`): (`rm`, `reg`).
fn compare_registers(code: &[u8]) -> Option<(u8, u8)> {
    let &[rex @ 0x48..=0x4f, 0x39, modrm] = code else {
        return None;
    };
    (modrm >> 6 == 3).then_some((
        modrm & 7 | (rex & 1) << 3,
        (modrm >> 3) & 7 | (rex & 4) << 1,
    ))
}

/// The general register numbered `n` as instructions encode it.
fn gpr(context: &mut CONTEXT, n: u8) -> &mut u64 {
    match n & 15 {
        0 => &mut context.Rax,
        1 => &mut context.Rcx,
        2 => &mut context.Rdx,
        3 => &mut context.Rbx,
        4 => &mut context.Rsp,
        5 => &mut context.Rbp,
        6 => &mut context.Rsi,
        7 => &mut context.Rdi,
        8 => &mut context.R8,
        9 => &mut context.R9,
        10 => &mut context.R10,
        11 => &mut context.R11,
        12 => &mut context.R12,
        13 => &mut context.R13,
        14 => &mut context.R14,
        _ => &mut context.R15,
    }
}

/// The status flags `cmp a, b` leaves (CF, PF, AF, ZF, SF, OF) as `EFLAGS` bits.
pub(crate) fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    u32::from(a < b)
        | u32::from((r as u8).count_ones().is_multiple_of(2)) << 2
        | (((a ^ b ^ r) >> 4) as u32 & 1) << 4
        | u32::from(r == 0) << 6
        | ((r >> 63) as u32) << 7
        | ((((a ^ b) & (a ^ r)) >> 63) as u32) << 11
}
pub(crate) const CMP_FLAGS: u32 = 0x8d5;

/// SSE4a's `extrq`/`insertq` (register forms, the only ones there are) on
/// the saved XMM registers; returns the instruction's length.
unsafe fn sse4a(code: *const u8, xmm: &mut [M128A; 16]) -> Option<usize> {
    // SAFETY: the caller's code bytes are readable up to the instruction's end.
    let b = |i: usize| unsafe { code.add(i).read() };
    let prefix = b(0);
    let (rex, at) = if b(1) & 0xf0 == 0x40 {
        (b(1), 2)
    } else {
        (0, 1)
    };
    if !matches!(prefix, 0x66 | 0xf2) || b(at) != 0x0f || !matches!(b(at + 1), 0x78 | 0x79) {
        return None;
    }
    let modrm = b(at + 2);
    if modrm >> 6 != 3 {
        return None;
    }
    let dst = usize::from((modrm >> 3) & 7 | (rex & 4) << 1);
    let src = usize::from(modrm & 7 | (rex & 1) << 3);
    let immediate = b(at + 1) == 0x78;
    let (fields, len) = if immediate {
        ((b(at + 3), b(at + 4)), at + 5)
    } else {
        // extrq reads its fields from src's low half, insertq from its high.
        let f = if prefix == 0x66 {
            xmm[src].Low
        } else {
            xmm[src].High as u64
        };
        ((f as u8, (f >> 8) as u8), at + 3)
    };
    let (n, at_bit) = (u32::from(fields.0 & 63), u32::from(fields.1 & 63));
    let bits = if n == 0 { 64 } else { n };
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    if prefix == 0x66 {
        // extrq: register form takes its fields from src, works on dst.
        if immediate && (modrm >> 3) & 7 != 0 {
            return None;
        }
        let target = if immediate { src } else { dst };
        xmm[target].Low = (xmm[target].Low >> at_bit) & mask;
    } else {
        let value = (xmm[src].Low & mask) << at_bit;
        xmm[dst].Low = xmm[dst].Low & !(mask << at_bit) | value;
    }
    Some(len)
}

unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    // an instruction of the console's CPU this one lacks: emulated, the title goes on
    // SAFETY: the system passes valid exception pointers.
    if unsafe { (*(*info).ExceptionRecord).ExceptionCode } == EXCEPTION_ILLEGAL_INSTRUCTION {
        // SAFETY: the faulting thread's context, for the exception being dispatched.
        let r = unsafe { crate::console_insn::emulate(&mut *(*info).ContextRecord) };
        if r != 0 {
            return r;
        }
    }
    // SAFETY: the system passes valid exception pointers.
    if unsafe { emulate_amd_only(info) } {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    // SAFETY: as above.
    if FATAL.contains(&unsafe { (*(*info).ExceptionRecord).ExceptionCode }) {
        // SAFETY: as above.
        unsafe { report("first-chance exception", info, false) };
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// For an unhandled-exception filter: reports the exception that is about
/// to end the process, and appends it to the crash log.
///
/// # Safety
/// `info` comes from the system, for an exception being dispatched.
pub unsafe fn report_unhandled(info: *const EXCEPTION_POINTERS) {
    // SAFETY: forwarded from the caller.
    unsafe { report("unhandled exception", info, true) };
}

/// Up to 15 bytes starting at `at`, stopping at the end of `at`'s 4 KiB page.
///
/// # Safety
/// `at`'s page is readable.
unsafe fn instruction_slice_in_page(at: usize) -> Vec<u8> {
    let n = (0x1000 - (at & 0xfff)).min(15);
    // SAFETY: `n` bytes from `at` stay inside its page, which the caller
    // says is readable.
    unsafe { std::slice::from_raw_parts(at as *const u8, n) }.to_vec()
}

/// The bytes at `at` as hex, as many as the longest x86 instruction (15),
/// but none past the end of `at`'s page: the next page may not be mapped.
/// For an instruction the CPU refused, they name it (`0f 01 fd` is
/// `rdpru`), which the address alone does not.
///
/// # Safety
/// `at`'s page is readable.
unsafe fn instruction_bytes(at: usize) -> String {
    // SAFETY: forwarded from caller.
    let bytes = unsafe { instruction_slice_in_page(at) };
    let hex: Vec<_> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex.join(" ")
}

/// Retail 1.0.2.1 title image prefix (`PreparedImage` names it `victory-image-<blake3[..16]>.dll`).
const RETAIL_IMAGE_PREFIX: &str = "victory-image-b99f876b74d4a77f";

/// Guard so sibling thread stacks are dumped at most once for a title watchdog abort.
static WATCHDOG_STACKS_DUMPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Recognizes the retail 1.0.2.1 title's hang watchdog abort: deliberate store
/// to address 0 after 30 s without a frame heartbeat or a 300 s watched entry,
/// either directly (`+0x2215c35`, `+0x2215da9`: `mov dword ptr [0], 0`) or via
/// its GPU wait callback (`+0x23cf683`: `mov dword ptr [0], 0x4d8bd421`).
fn title_watchdog_reason(
    module: &str,
    offset: usize,
    code: &[u8],
    written: Option<usize>,
    rbx: u64,
    rbp: u64,
) -> Option<String> {
    const STORE_TO_ZERO: [u8; 7] = [0xc7, 0x04, 0x25, 0, 0, 0, 0];
    let value: u32 = match offset {
        0x23c_f683 => 0x4d8b_d421,
        0x221_5c35 | 0x221_5da9 => 0,
        _ => return None,
    };
    if written != Some(0) {
        return None;
    }
    let lower = module.to_ascii_lowercase();
    if !lower.starts_with(RETAIL_IMAGE_PREFIX) && lower != "game_scarlett_master.exe" {
        return None;
    }
    let mut expected = [0u8; 11];
    expected[..7].copy_from_slice(&STORE_TO_ZERO);
    expected[7..].copy_from_slice(&value.to_le_bytes());
    if !code.starts_with(&expected) {
        return None;
    }
    let why = if rbx == 0 && rbp == 0 {
        "no frame heartbeat for 30 s".to_owned()
    } else {
        format!("a watched entry 300 s old (countdown {rbp})")
    };
    let during = if value != 0 {
        ", via the GPU wait handler (+0x23cf6a0)"
    } else {
        ""
    };
    Some(format!(
        "title hang watchdog: {why}{during}; the cause is the thread that stopped, not this one"
    ))
}

/// MSVC's code for a C++ `throw`, and its magic first parameter.
const CPP_EXCEPTION: i32 = 0xE06D_7363_u32 as i32;
const CPP_MAGIC: usize = 0x1993_0520;

/// What a C++ throw threw: the decorated name of its type, then its value
/// where that names the cause (an integer, e.g. an HRESULT; a standard
/// exception's message).
///
/// # Safety
/// `p` are the parameters of a live MSVC throw (`p[0]` the magic).
unsafe fn thrown(p: &[usize]) -> String {
    // SAFETY: the throw's ThrowInfo, its RVAs relative to `p[3]`: catchable
    // type array at +12 (count, then type RVAs), each type's descriptor at
    // +4, whose decorated name starts at +16; the object is at `p[1]`.
    unsafe {
        let rva = |at: usize| (at as *const u32).read_unaligned() as usize;
        let types = p[3] + rva(p[2] + 12);
        let name = |i: usize| {
            let descriptor = p[3] + rva(p[3] + rva(types + 4 + 4 * i) + 4);
            std::ffi::CStr::from_ptr((descriptor + 16) as *const std::ffi::c_char).to_string_lossy()
        };
        let first = name(0);
        let value = match &*first {
            // int, unsigned, long (HRESULT), unsigned long
            ".H" | ".I" | ".J" | ".K" if p[1] != 0 => {
                format!(" = {:#010x}", (p[1] as *const u32).read_unaligned())
            }
            // std::exception keeps its message after the table pointer.
            _ if (0..rva(types)).any(|i| name(i) == ".?AVexception@std@@") => {
                let message = (p[1] as *const *const std::ffi::c_char).add(1).read();
                if message.is_null() {
                    String::new()
                } else {
                    format!(": {}", std::ffi::CStr::from_ptr(message).to_string_lossy())
                }
            }
            _ => String::new(),
        };
        format!("{first}{value}")
    }
}

/// # Safety
/// See [`report_unhandled`].
unsafe fn report(what: &str, info: *const EXCEPTION_POINTERS, to_file: bool) {
    // SAFETY: the system passes valid exception pointers.
    let (record, context) = unsafe { (&*(*info).ExceptionRecord, &*(*info).ContextRecord) };
    let code = record.ExceptionCode;
    let at = record.ExceptionAddress as usize;
    let p = record.ExceptionInformation;
    let detail = if code == EXCEPTION_ACCESS_VIOLATION {
        let kind = match p[0] {
            0 => "read",
            1 => "write",
            _ => "execute",
        };
        format!(" ({kind} {:#x}: {})", p[1], memory_at(p[1]))
    } else if code == CPP_EXCEPTION && record.NumberParameters >= 4 && p[0] == CPP_MAGIC {
        // SAFETY: a live MSVC throw.
        format!(" (C++ {} thrown)", unsafe { thrown(&p) })
    } else if code == EXCEPTION_ILLEGAL_INSTRUCTION || code == EXCEPTION_PRIV_INSTRUCTION {
        // SAFETY: the CPU refused the instruction at `at`, so it fetched it.
        format!(" (code {})", unsafe { instruction_bytes(at) })
    } else {
        String::new()
    };
    let watchdog = if code == EXCEPTION_ACCESS_VIOLATION
        && record.NumberParameters >= 2
        && p[0] == 1
        && p[1] == 0
    {
        module_and_offset(at).and_then(|(module, offset)| {
            // SAFETY: the CPU just executed the store instruction at `at`.
            let bytes = unsafe { instruction_slice_in_page(at) };
            title_watchdog_reason(&module, offset, &bytes, Some(p[1]), context.Rbx, context.Rbp)
        })
    } else {
        None
    };
    // Printed line by line (a fault while unwinding must not lose the
    // lines before it), and kept for the file.
    let mut text = String::new();
    let mut line = |l: String| {
        eprintln!("{l}");
        text.push_str(&l);
        text.push('\n');
    };
    line(format!(
        "VIctory: {what} {:#010x} at {}{detail}",
        code as u32,
        locate(at)
    ));
    if let Some(why) = &watchdog {
        line(format!("  {why}"));
    }
    line(format!(
        "  rax {:#x} rbx {:#x} rcx {:#x} rdx {:#x} rsi {:#x} rdi {:#x} rsp {:#x} rbp {:#x}",
        context.Rax,
        context.Rbx,
        context.Rcx,
        context.Rdx,
        context.Rsi,
        context.Rdi,
        context.Rsp,
        context.Rbp
    ));
    line(format!(
        "  r8 {:#x} r9 {:#x} r10 {:#x} r11 {:#x} r12 {:#x} r13 {:#x} r14 {:#x} r15 {:#x}",
        context.R8,
        context.R9,
        context.R10,
        context.R11,
        context.R12,
        context.R13,
        context.R14,
        context.R15
    ));
    for (i, pc) in unwind(*context).into_iter().enumerate() {
        line(format!("  #{i:<2} {}", locate(pc as usize)));
    }
    if to_file {
        let said = title_output();
        eprint!("{said}");
        text.push_str(&said);
        append_to_log(&text);
        if watchdog.is_some()
            && !WATCHDOG_STACKS_DUMPED.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            eprintln!("VIctory: title hang watchdog triggered; every thread's stack:");
            crate::stacks::dump_stacks();
        }
    }
    #[cfg(feature = "diagnostics")]
    for (address, len, file) in SAVE.get().into_iter().flatten() {
        // SAFETY: the caller of `save_on_crash` named readable memory.
        let bytes = unsafe { std::slice::from_raw_parts(*address as *const u8, *len) };
        let saved = std::fs::write(file, bytes);
        eprintln!(
            "  saved {address:#x}+{len:#x} to {} ({saved:?})",
            file.display()
        );
    }
}

/// Return addresses of the faulting thread's frames, from the faulting
/// instruction up, by the unwind data of each image (the Windows loader
/// registered it for title images too). Code without unwind data (our
/// thunks, leaf functions) is taken to have its return address at `rsp`.
fn unwind(context: CONTEXT) -> Vec<u64> {
    let (mut low, mut high) = (0, 0);
    // SAFETY: writes the current thread's stack bounds.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    unwind_into(context, low, high, &mut frames);
    frames
}

/// A `CONTEXT` at the 16-byte alignment the unwind and capture functions need.
#[repr(C, align(16))]
pub(crate) struct Aligned16(pub(crate) CONTEXT);

/// Recovery target written by [`victory_try_call_guarded`] on the current
/// thread's stack so [`unwind_fault_guard`] can recover cleanly from an access
/// violation inside a diagnostic stack walk without terminating the process.
#[repr(C)]
struct UnwindRecovery {
    rsp: u64,
    rip: u64,
}

thread_local! {
    static UNWIND_RECOVERY: Cell<*const UnwindRecovery> = const { Cell::new(null()) };
}

core::arch::global_asm!(
    ".text",
    ".globl victory_try_call_guarded",
    ".seh_proc victory_try_call_guarded",
    "victory_try_call_guarded:",
    "    push rbx",
    "    .seh_pushreg rbx",
    "    push rbp",
    "    .seh_pushreg rbp",
    "    push rdi",
    "    .seh_pushreg rdi",
    "    push rsi",
    "    .seh_pushreg rsi",
    "    push r12",
    "    .seh_pushreg r12",
    "    push r13",
    "    .seh_pushreg r13",
    "    push r14",
    "    .seh_pushreg r14",
    "    push r15",
    "    .seh_pushreg r15",
    "    sub rsp, 0xc8",
    "    .seh_stackalloc 0xc8",
    "    movaps [rsp + 0x20], xmm6",
    "    .seh_savexmm xmm6, 0x20",
    "    movaps [rsp + 0x30], xmm7",
    "    .seh_savexmm xmm7, 0x30",
    "    movaps [rsp + 0x40], xmm8",
    "    .seh_savexmm xmm8, 0x40",
    "    movaps [rsp + 0x50], xmm9",
    "    .seh_savexmm xmm9, 0x50",
    "    movaps [rsp + 0x60], xmm10",
    "    .seh_savexmm xmm10, 0x60",
    "    movaps [rsp + 0x70], xmm11",
    "    .seh_savexmm xmm11, 0x70",
    "    movaps [rsp + 0x80], xmm12",
    "    .seh_savexmm xmm12, 0x80",
    "    movaps [rsp + 0x90], xmm13",
    "    .seh_savexmm xmm13, 0x90",
    "    movaps [rsp + 0xa0], xmm14",
    "    .seh_savexmm xmm14, 0xa0",
    "    movaps [rsp + 0xb0], xmm15",
    "    .seh_savexmm xmm15, 0xb0",
    "    .seh_endprologue",
    "    mov rbx, r8",
    "    mov [rbx], rsp",
    "    lea rax, [rip + 2f]",
    "    mov [rbx + 8], rax",
    "    mov rax, rcx",
    "    mov rcx, rdx",
    "    call rax",
    "    mov qword ptr [rbx + 8], 0",
    "    mov eax, 1",
    "    jmp 3f",
    "2:",
    "    xor eax, eax",
    "3:",
    "    movaps xmm6,  [rsp + 0x20]",
    "    movaps xmm7,  [rsp + 0x30]",
    "    movaps xmm8,  [rsp + 0x40]",
    "    movaps xmm9,  [rsp + 0x50]",
    "    movaps xmm10, [rsp + 0x60]",
    "    movaps xmm11, [rsp + 0x70]",
    "    movaps xmm12, [rsp + 0x80]",
    "    movaps xmm13, [rsp + 0x90]",
    "    movaps xmm14, [rsp + 0xa0]",
    "    movaps xmm15, [rsp + 0xb0]",
    "    add rsp, 0xc8",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rsi",
    "    pop rdi",
    "    pop rbp",
    "    pop rbx",
    "    ret",
    ".seh_endproc",
);

unsafe extern "system" {
    fn victory_try_call_guarded(
        f: unsafe extern "system" fn(*mut c_void),
        arg: *mut c_void,
        recovery: *mut UnwindRecovery,
    ) -> u8;
}

unsafe extern "system" fn unwind_fault_guard(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let code = unsafe { (*(*info).ExceptionRecord).ExceptionCode };
    if code != EXCEPTION_ACCESS_VIOLATION && code != EXCEPTION_IN_PAGE_ERROR {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let rec = UNWIND_RECOVERY.with(Cell::get);
    if rec.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: `rec` points to the active `UnwindRecovery` on this thread's stack.
    let (rsp, rip) = unsafe { ((*rec).rsp, (*rec).rip) };
    if rsp == 0 || rip == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // Disarm before resuming so a fault during recovery cannot loop.
    UNWIND_RECOVERY.with(|c| c.set(null()));
    // SAFETY: redirects this thread's context back to `victory_try_call_guarded`'s
    // fault landing pad, which restores every Win64 callee-saved register.
    unsafe {
        let context = &mut *(*info).ContextRecord;
        context.Rsp = rsp;
        context.Rip = rip;
        context.EFlags &= !0x400; // clear DF per Win64 ABI
    }
    EXCEPTION_CONTINUE_EXECUTION
}

/// Installs the first-chance unwind fault guard once. Call before suspending
/// another thread so `AddVectoredExceptionHandler` never takes ntdll's VEH lock
/// while a sibling thread is suspended.
pub(crate) fn ensure_unwind_guard_installed() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: `unwind_fault_guard` only inspects a const-initialized TLS cell
    // and redirects this thread's own recovery context on AV / in-page error.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(unwind_fault_guard));
    });
}

/// Calls `f(arg)` under [`unwind_fault_guard`], returning `true` if `f`
/// returned normally and `false` if it triggered an access violation or
/// in-page error. `f` must not hold any lock or heap allocation across a
/// potential fault, and must not unwind via Rust panics.
unsafe fn try_call_guarded(f: unsafe extern "system" fn(*mut c_void), arg: *mut c_void) -> bool {
    ensure_unwind_guard_installed();
    let mut recovery = UnwindRecovery { rsp: 0, rip: 0 };
    struct Reset(*const UnwindRecovery);
    impl Drop for Reset {
        fn drop(&mut self) {
            UNWIND_RECOVERY.with(|c| c.set(self.0));
        }
    }
    let prev = UNWIND_RECOVERY.with(|c| c.replace(&raw const recovery));
    let _reset = Reset(prev);
    // SAFETY: `recovery` lives on this stack frame for the whole call.
    unsafe { victory_try_call_guarded(f, arg, &raw mut recovery) != 0 }
}

/// Reads `(low, high)` stack limits (`StackLimit`, `StackBase`) from a thread's
/// `TEB`/`NT_TIB` under the fault guard, returning `None` if the TEB cannot be
/// read or holds invalid bounds.
pub(crate) unsafe fn read_teb_stack_limits(teb: *const usize) -> Option<(usize, usize)> {
    #[repr(C)]
    struct Args {
        teb: *const usize,
        low: usize,
        high: usize,
    }
    unsafe extern "system" fn read_it(raw: *mut c_void) {
        // SAFETY: `raw` is `&mut Args`; reads are guarded by `try_call_guarded`.
        unsafe {
            let a = &mut *raw.cast::<Args>();
            a.high = a.teb.add(1).read();
            a.low = a.teb.add(2).read();
        }
    }
    if teb.is_null() {
        return None;
    }
    let mut args = Args {
        teb,
        low: 0,
        high: 0,
    };
    // SAFETY: `read_it` reads only two pointer-sized fields and holds no locks.
    let ok = unsafe { try_call_guarded(read_it, (&raw mut args).cast()) };
    (ok && args.low != 0 && args.low < args.high).then_some((args.low, args.high))
}

/// Reads one `u64` from `addr` under the fault guard.
unsafe fn read_u64_guarded(addr: usize) -> Option<u64> {
    #[repr(C)]
    struct Args {
        addr: usize,
        value: u64,
    }
    unsafe extern "system" fn read_it(raw: *mut c_void) {
        // SAFETY: `raw` is `&mut Args`; read is guarded by `try_call_guarded`.
        unsafe {
            let a = &mut *raw.cast::<Args>();
            a.value = (a.addr as *const u64).read();
        }
    }
    let mut args = Args { addr, value: 0 };
    // SAFETY: `read_it` performs a single guarded load and holds no locks.
    let ok = unsafe { try_call_guarded(read_it, (&raw mut args).cast()) };
    ok.then_some(args.value)
}

/// Returns whether `[addr, addr + size)` lies entirely inside the thread's
/// stack `[low, high)`.
fn in_stack(addr: u64, size: usize, low: usize, high: usize) -> bool {
    if low == 0 || low >= high {
        return false;
    }
    let Ok(addr) = usize::try_from(addr) else {
        return false;
    };
    addr >= low && addr.checked_add(size).is_some_and(|end| end <= high)
}

/// Read-only view of general-purpose register `n` as encoded in x64 unwind info.
fn gpr_val(context: &CONTEXT, n: u8) -> u64 {
    match n & 15 {
        0 => context.Rax,
        1 => context.Rcx,
        2 => context.Rdx,
        3 => context.Rbx,
        4 => context.Rsp,
        5 => context.Rbp,
        6 => context.Rsi,
        7 => context.Rdi,
        8 => context.R8,
        9 => context.R9,
        10 => context.R10,
        11 => context.R11,
        12 => context.R12,
        13 => context.R13,
        14 => context.R14,
        _ => context.R15,
    }
}

/// PE32+ x64 `RUNTIME_FUNCTION` layout (`BeginAddress`, `EndAddress`, `UnwindData`).
#[repr(C)]
#[derive(Clone, Copy)]
struct RuntimeFunction {
    begin_address: u32,
    end_address: u32,
    unwind_data: u32,
}

const _: () = assert!(size_of::<RuntimeFunction>() == size_of::<IMAGE_RUNTIME_FUNCTION_ENTRY>());

/// If `rip` sits in a simple `pop reg; ...; ret` (or `rep ret`) epilog tail
/// within `rip`'s page, returns the number of 8-byte pops before `ret`. In that
/// tail `RtlVirtualUnwind` only pops from `Rsp` and never dereferences
/// `FrameRegister` (which may already hold the caller's value, such as `0`).
///
/// # Safety
/// Must be called inside [`try_call_guarded`] because `rip` may not be mapped.
unsafe fn pop_ret_epilog_pops(rip: u64) -> Option<usize> {
    let start = usize::try_from(rip).ok()?;
    let room = (0x1000 - (start & 0xfff)).min(32);
    // SAFETY: stays inside `rip`'s page and runs under the VEH fault guard.
    let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, room) };
    let mut i = 0;
    let mut pops = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            0x58..=0x5f => {
                pops += 1;
                i += 1;
            }
            0x41 if bytes.get(i + 1).is_some_and(|b| (0x58..=0x5f).contains(b)) => {
                pops += 1;
                i += 2;
            }
            0xc3 => return Some(pops),
            0xf3 if bytes.get(i + 1) == Some(&0xc3) => return Some(pops),
            _ => return None,
        }
    }
    None
}

/// Checks that unwinding `context` with `entry` in `image` will only read
/// addresses inside the thread stack `[low, high)`.
///
/// `RtlVirtualUnwind` trusts `FrameRegister` (e.g. `rbp`) and stack offsets in
/// `UNWIND_INFO` without bounds checking. On a suspended thread caught across a
/// Wine transition or after a leaf-function fallback, `rbp` can be `0`, causing
/// `RtlVirtualUnwind2` to fault reading `[0 + offset]` (e.g. `0x8`).
///
/// # Safety
/// Must be called inside [`try_call_guarded`] because corrupt unwind metadata
/// could point outside mapped memory.
unsafe fn unwind_info_safe(
    image: u64,
    entry: *const IMAGE_RUNTIME_FUNCTION_ENTRY,
    context: &CONTEXT,
    low: usize,
    high: usize,
) -> bool {
    const MAX_CHAIN: usize = 16;
    const UNW_FLAG_CHAININFO: u8 = 0x4;

    if image == 0 || entry.is_null() || !in_stack(context.Rsp, 8, low, high) {
        return false;
    }

    // SAFETY: guarded by `try_call_guarded`.
    let mut func = unsafe { *entry.cast::<RuntimeFunction>() };
    let mut sim_rsp = context.Rsp;
    let mut frame = context.Rsp;
    let mut chained = false;
    let mut machframe = false;

    for _ in 0..MAX_CHAIN {
        // Bit 0 set on `UnwindData` indicates an indirect RUNTIME_FUNCTION entry.
        let mut hops = 0;
        while func.unwind_data & 1 != 0 {
            if hops >= MAX_CHAIN {
                return false;
            }
            let Some(next_addr) = image.checked_add(u64::from(func.unwind_data & !1)) else {
                return false;
            };
            let Ok(next_ptr) = usize::try_from(next_addr) else {
                return false;
            };
            // SAFETY: guarded by `try_call_guarded`.
            func = unsafe { *(next_ptr as *const RuntimeFunction) };
            hops += 1;
        }
        if func.unwind_data == 0 {
            return false;
        }
        let Some(info_addr) = image.checked_add(u64::from(func.unwind_data)) else {
            return false;
        };
        let Ok(info_ptr) = usize::try_from(info_addr) else {
            return false;
        };
        // SAFETY: guarded by `try_call_guarded`.
        let hdr = unsafe { *(info_ptr as *const [u8; 4]) };
        let version = hdr[0] & 0x7;
        let flags = hdr[0] >> 3;
        if version != 1 && version != 2 {
            return false;
        }
        let prolog_size = u64::from(hdr[1]);
        let count = usize::from(hdr[2]);
        let frame_reg = hdr[3] & 0xf;
        let frame_offset = u64::from(hdr[3] >> 4) * 16;

        let func_start = image.wrapping_add(u64::from(func.begin_address));
        let in_prolog = !chained
            && context.Rip >= func_start
            && context.Rip < func_start.wrapping_add(prolog_size);

        // If `Rip` is already in a `pop*; ret` epilog tail, `RtlVirtualUnwind`
        // skips the `UNWIND_CODE`s and pops straight from `Rsp`.
        if !chained
            && !in_prolog
            && let Some(pops) = unsafe { pop_ret_epilog_pops(context.Rip) }
        {
            return pops
                .checked_add(1)
                .and_then(|n| n.checked_mul(8))
                .is_some_and(|bytes| in_stack(context.Rsp, bytes, low, high));
        }

        if frame_reg != 0 {
            frame = gpr_val(context, frame_reg).wrapping_sub(frame_offset);
        }

        let prolog_offset = if in_prolog {
            (context.Rip - func_start) as u32
        } else {
            u32::MAX
        };

        // SAFETY: `count` 2-byte `UNWIND_CODE` slots follow the 4-byte header;
        // reads are guarded by `try_call_guarded`.
        let codes = unsafe { std::slice::from_raw_parts((info_ptr + 4) as *const u16, count) };
        let mut i = 0;
        while i < count {
            let slot = codes[i];
            let code_offset = u32::from(slot & 0xff);
            let op = ((slot >> 8) & 0xf) as u8;
            let op_info = ((slot >> 12) & 0xf) as u8;
            let step = match op {
                0 | 2 | 3 | 7 | 10 => 1,
                1 => {
                    if op_info == 0 {
                        2
                    } else {
                        3
                    }
                }
                4 | 8 => 2,
                5 | 9 => 3,
                6 => {
                    if version == 2 && i + 1 < count && ((codes[i + 1] >> 8) & 0xf) == 6 {
                        2
                    } else {
                        1
                    }
                }
                _ => return false,
            };
            if i + step > count {
                return false;
            }
            if code_offset <= prolog_offset {
                match op {
                    // UWOP_PUSH_NONVOL
                    0 => {
                        if !in_stack(sim_rsp, 8, low, high) {
                            return false;
                        }
                        let Some(next) = sim_rsp.checked_add(8) else {
                            return false;
                        };
                        sim_rsp = next;
                    }
                    // UWOP_ALLOC_LARGE
                    1 => {
                        let alloc = if op_info == 0 {
                            u64::from(codes[i + 1]) * 8
                        } else {
                            u64::from(codes[i + 1]) | (u64::from(codes[i + 2]) << 16)
                        };
                        let Some(next) = sim_rsp.checked_add(alloc) else {
                            return false;
                        };
                        sim_rsp = next;
                    }
                    // UWOP_ALLOC_SMALL
                    2 => {
                        let Some(next) = sim_rsp.checked_add(u64::from(op_info) * 8 + 8) else {
                            return false;
                        };
                        sim_rsp = next;
                    }
                    // UWOP_SET_FPREG
                    3 => {
                        if frame_reg == 0 || !in_stack(frame, 8, low, high) {
                            return false;
                        }
                        sim_rsp = frame;
                    }
                    // UWOP_SAVE_NONVOL
                    4 => {
                        let Some(addr) = frame.checked_add(u64::from(codes[i + 1]) * 8) else {
                            return false;
                        };
                        if !in_stack(addr, 8, low, high) {
                            return false;
                        }
                    }
                    // UWOP_SAVE_NONVOL_FAR
                    5 => {
                        let off = u64::from(codes[i + 1]) | (u64::from(codes[i + 2]) << 16);
                        let Some(addr) = frame.checked_add(off) else {
                            return false;
                        };
                        if !in_stack(addr, 8, low, high) {
                            return false;
                        }
                    }
                    // UWOP_EPILOG / UWOP_SPARE_CODE
                    6 | 7 => {}
                    // UWOP_SAVE_XMM128
                    8 => {
                        let Some(addr) = frame.checked_add(u64::from(codes[i + 1]) * 16) else {
                            return false;
                        };
                        if !in_stack(addr, 16, low, high) {
                            return false;
                        }
                    }
                    // UWOP_SAVE_XMM128_FAR
                    9 => {
                        let off = u64::from(codes[i + 1]) | (u64::from(codes[i + 2]) << 16);
                        let Some(addr) = frame.checked_add(off) else {
                            return false;
                        };
                        if !in_stack(addr, 16, low, high) {
                            return false;
                        }
                    }
                    // UWOP_PUSH_MACHFRAME
                    10 => {
                        if op_info != 0 {
                            let Some(next) = sim_rsp.checked_add(8) else {
                                return false;
                            };
                            sim_rsp = next;
                        }
                        if !in_stack(sim_rsp, 32, low, high) {
                            return false;
                        }
                        machframe = true;
                    }
                    _ => return false,
                }
            }
            i += step;
        }

        if flags & UNW_FLAG_CHAININFO != 0 {
            let aligned = (count + 1) & !1;
            let chain_ptr = info_ptr + 4 + aligned * 2;
            // SAFETY: chained `RUNTIME_FUNCTION` follows the padded code array;
            // read is guarded by `try_call_guarded`.
            func = unsafe { *(chain_ptr as *const RuntimeFunction) };
            chained = true;
            continue;
        }

        return machframe || in_stack(sim_rsp, 8, low, high);
    }

    false
}

/// Validates `entry` with [`unwind_info_safe`] and calls `RtlVirtualUnwind`,
/// both inside [`try_call_guarded`]. Returns `false` if validation fails or an
/// access violation occurs inside ntdll.
unsafe fn virtual_unwind_guarded(
    image: u64,
    entry: *const IMAGE_RUNTIME_FUNCTION_ENTRY,
    context: &mut CONTEXT,
    low: usize,
    high: usize,
) -> bool {
    #[repr(C)]
    struct Args {
        image: u64,
        entry: *const IMAGE_RUNTIME_FUNCTION_ENTRY,
        context: *mut CONTEXT,
        low: usize,
        high: usize,
        valid: bool,
    }
    unsafe extern "system" fn step(raw: *mut c_void) {
        // SAFETY: `raw` is `&mut Args` on the caller's stack; guarded by
        // `try_call_guarded` and `RtlVirtualUnwind` holds no locks.
        unsafe {
            let a = &mut *raw.cast::<Args>();
            let ctx = &mut *a.context;
            if !unwind_info_safe(a.image, a.entry, ctx, a.low, a.high) {
                return;
            }
            let (mut data, mut frame) = (null_mut(), 0);
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                a.image,
                ctx.Rip,
                a.entry,
                ctx,
                &mut data,
                &mut frame,
                null_mut(),
            );
            a.valid = true;
        }
    }
    let mut args = Args {
        image,
        entry,
        context,
        low,
        high,
        valid: false,
    };
    // SAFETY: `step` holds no locks or heap allocations across potential faults.
    unsafe { try_call_guarded(step, (&raw mut args).cast()) && args.valid }
}

/// [`unwind`] for any thread of the process, its stack being `low..high`;
/// pushes no more than `MAX_FRAMES`, so it does not allocate when `frames`
/// has that capacity (another thread may be suspended holding the heap).
pub(crate) fn unwind_into(context: CONTEXT, low: usize, high: usize, frames: &mut Vec<u64>) {
    ensure_unwind_guard_installed();
    // `RtlVirtualUnwind` writes the context with 16-byte aligned stores, and
    // windows-sys declares `CONTEXT` without that alignment: a by-value copy on
    // the stack can land 8 bytes off and fault (seen in a debug build).
    let mut aligned = Aligned16(context);
    let context = &mut aligned.0;
    frames.push(context.Rip);
    if low == 0 || low >= high {
        return;
    }
    while frames.len() < MAX_FRAMES {
        // Stop where reading the stack would fault inside this handler.
        let rsp = context.Rsp;
        if !in_stack(rsp, 8, low, high) {
            break;
        }
        let prev_rip = context.Rip;
        let prev_rsp = context.Rsp;
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `Rip`, if any.
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, null_mut()) };
        if entry.is_null() {
            // SAFETY: `rsp` is inside `low..high` and guarded against faults.
            let Some(next_rip) = (unsafe { read_u64_guarded(rsp as usize) }) else {
                break;
            };
            context.Rip = next_rip;
            context.Rsp = rsp.wrapping_add(8);
        } else {
            // SAFETY: `entry` belongs to `image`; `context` is our aligned copy.
            if !unsafe { virtual_unwind_guarded(image, entry, context, low, high) } {
                break;
            }
        }
        if context.Rip == 0 || (context.Rsp == prev_rsp && context.Rip == prev_rip) {
            break;
        }
        frames.push(context.Rip);
    }
}

/// `module+rva`, or the bare address.
pub fn locate(address: usize) -> String {
    module_of(address).unwrap_or_else(|| format!("{address:#x}"))
}

fn module_and_offset(address: usize) -> Option<(String, usize)> {
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: looks up the module containing `address`; no reference taken.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &mut module,
        )
    };
    if found == 0 {
        return None;
    }
    let mut path = [0u16; 260];
    // SAFETY: `module` is a loaded module; the buffer length is passed.
    let len = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
    let path = String::from_utf16_lossy(&path[..len as usize]);
    let name = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    Some((name, address - module as usize))
}

fn module_of(address: usize) -> Option<String> {
    let (name, offset) = module_and_offset(address)?;
    Some(format!("{name}+{offset:#x}"))
}

/// What is at `address`, for an access violation there: nothing, memory
/// reserved but never committed, a guard page, or the protection the access
/// broke (with the module, for an image's pages). Each points at a different
/// cause: a wild pointer, an allocation whose commit failed, a stack
/// overrun, a write to code or constants.
fn memory_at(address: usize) -> String {
    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_IMAGE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE,
        PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
        PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: reads the address space's bookkeeping, not `address` itself.
    let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
    if n == 0 {
        // Above the process's address space: Windows reports a
        // non-canonical address as all ones.
        return "outside the address space".into();
    }
    let protect = match info.State {
        MEM_FREE => return "nothing mapped there".into(),
        MEM_RESERVE => return "reserved, never committed".into(),
        _ if info.Protect & PAGE_GUARD != 0 => return "a guard page".into(),
        _ => match info.Protect & 0xff {
            PAGE_NOACCESS => "no access".into(),
            PAGE_READONLY => "read-only".into(),
            PAGE_READWRITE => "read-write".into(),
            PAGE_WRITECOPY => "copy-on-write".into(),
            PAGE_EXECUTE => "execute-only".into(),
            PAGE_EXECUTE_READ => "read-execute".into(),
            PAGE_EXECUTE_READWRITE => "read-write-execute".into(),
            PAGE_EXECUTE_WRITECOPY => "copy-on-write, executable".into(),
            _ => format!("protection {:#x}", info.Protect),
        },
    };
    match module_of(address) {
        Some(module) if info.Type == MEM_IMAGE => format!("{protect}, in {module}"),
        _ => protect,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        EXCEPTION_RECORD, RtlCaptureContext, RtlCaptureStackBackTrace,
    };

    /// What [`capture_frames`] saw: our [`unwind`], then the system's walk.
    type Captured = (Vec<u64>, Vec<usize>);

    /// A frame we expect [`unwind`] to report: the helper it is in, and the
    /// helper's name for the message.
    type Expected = (&'static str, fn() -> Captured);

    /// The runtime function entry start covering `at`: the image base the
    /// lookup writes, plus the entry's `BeginAddress`. Asking the system for
    /// both sides of the comparison means a thunk or an incremental-link jump
    /// is not mistaken for a different function.
    fn entry_start_at(at: u64) -> Option<u64> {
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `at`; nothing
        // keeps a reference to the entry past this call.
        let entry = unsafe { RtlLookupFunctionEntry(at, &mut image, null_mut()) };
        if entry.is_null() {
            return None;
        }
        // SAFETY: a non-null entry belongs to `image`, which the lookup wrote,
        // and `BeginAddress` is an offset into that image.
        Some(image + u64::from(unsafe { (*entry).BeginAddress }))
    }

    #[test]
    fn unwinds_like_the_system_walk() {
        // Asking the system's own walk whether the stack looks right is not
        // reliable: on Windows 10 x64 debug builds `RtlCaptureStackBackTrace`
        // returns no frames about half the time. The frames above us are
        // known instead (see `level_a`), so check those first.
        let (frames, walked) = level_a();
        // Frame 0 is in `capture_frames`, which took the context; then its
        // callers in call order, each named by its runtime function entry.
        let helpers: [Expected; 4] = [
            ("capture_frames", capture_frames),
            ("level_c", level_c),
            ("level_b", level_b),
            ("level_a", level_a),
        ];
        assert!(frames.len() >= helpers.len(), "{frames:?}");
        for (i, (name, helper)) in helpers.iter().enumerate() {
            let want = entry_start_at(*helper as usize as u64)
                .unwrap_or_else(|| panic!("no unwind data for {name}"));
            let got = entry_start_at(frames[i])
                .unwrap_or_else(|| panic!("no unwind data for frame {i} at {:#x}", frames[i]));
            assert_eq!(got, want, "frame {i} should be {name}: {frames:?}");
        }
        // A walk that repeats an address is not a walk.
        let mut distinct = frames[..helpers.len()].to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), helpers.len(), "repeated: {frames:?}");
        // Where the system's walk does return frames, it must still agree with
        // ours: frame 0 differs (both are in `capture_frames`, at different
        // call sites), and the callers above are the same.
        if walked.len() >= helpers.len() {
            assert!(frames.len() >= walked.len(), "{frames:?} vs {walked:?}");
            let ours: Vec<usize> = frames[1..walked.len()]
                .iter()
                .map(|&f| f as usize)
                .collect();
            assert_eq!(ours.as_slice(), &walked[1..]);
        }
    }

    /// The frames of this call, both ways: our [`unwind`], and the system's
    /// walk, which Windows 10 can come up empty on.
    #[inline(never)]
    fn capture_frames() -> Captured {
        // SAFETY: a zeroed CONTEXT is valid and both calls write buffers of
        // ours; `RtlCaptureContext` wants the context 16-byte aligned too.
        unsafe {
            let mut context = Aligned16(std::mem::zeroed());
            RtlCaptureContext(&mut context.0);
            let mut walked = [null_mut(); 8];
            let n = RtlCaptureStackBackTrace(0, 8, walked.as_mut_ptr(), null_mut());
            let frames = unwind(context.0);
            let walked = walked[..usize::from(n)]
                .iter()
                .map(|&f| f as usize)
                .collect();
            (frames, walked)
        }
    }

    /// `level_a` → `level_b` → `level_c` → [`capture_frames`]: three known
    /// callers above the capture. `black_box` after each call keeps it from
    /// becoming a tail call, which would erase the caller's frame.
    #[inline(never)]
    fn level_a() -> Captured {
        let captured = level_b();
        std::hint::black_box(&captured);
        captured
    }

    /// See [`level_a`].
    #[inline(never)]
    fn level_b() -> Captured {
        let captured = level_c();
        std::hint::black_box(&captured);
        captured
    }

    /// See [`level_a`].
    #[inline(never)]
    fn level_c() -> Captured {
        let captured = capture_frames();
        std::hint::black_box(&captured);
        captured
    }

    #[test]
    fn try_call_guarded_recovers_from_read_at_8_and_handles_nesting() {
        unsafe extern "system" fn read_null_plus_8(out: *mut c_void) {
            // SAFETY: intentionally faults at 0x8 inside `try_call_guarded`.
            unsafe {
                let val = std::ptr::read_volatile(std::ptr::dangling::<u64>());
                *out.cast::<u64>() = val;
            }
        }
        unsafe extern "system" fn write_marker(out: *mut c_void) {
            // SAFETY: `out` is a live `&mut u64`.
            unsafe { *out.cast::<u64>() = 0x1122_3344_5566_7788 };
        }
        unsafe extern "system" fn nested_fault(out: *mut c_void) {
            let mut inner = 0u64;
            // Inner call faults; outer call must survive and complete normally.
            let ok = unsafe { try_call_guarded(read_null_plus_8, (&raw mut inner).cast()) };
            if !ok {
                // SAFETY: `out` is a live `&mut u64`.
                unsafe { *out.cast::<u64>() = 0xcafe_babe };
            }
        }

        // Keep several locals live across the fault to verify callee-saved
        // register preservation on recovery.
        let sentinel_a = std::hint::black_box(0xdead_beef_0123_4567u64);
        let sentinel_b = std::hint::black_box(std::f64::consts::PI);
        let mut out = 0u64;
        assert!(unsafe { try_call_guarded(write_marker, (&raw mut out).cast()) });
        assert_eq!(out, 0x1122_3344_5566_7788);

        out = 0;
        assert!(!unsafe { try_call_guarded(read_null_plus_8, (&raw mut out).cast()) });
        assert_eq!(out, 0);
        assert_eq!(sentinel_a, 0xdead_beef_0123_4567u64);
        assert_eq!(sentinel_b, std::f64::consts::PI);

        // Nested fault recovery restores the outer guard cleanly.
        assert!(unsafe { try_call_guarded(nested_fault, (&raw mut out).cast()) });
        assert_eq!(out, 0xcafe_babe);

        // Unreadable TEB pointer returns None instead of crashing.
        assert_eq!(
            unsafe { read_teb_stack_limits(std::ptr::dangling::<usize>()) },
            None
        );
        assert_eq!(unsafe { read_teb_stack_limits(null()) }, None);
    }

    #[test]
    fn unwind_safety_catches_null_frame_register_and_recovers_if_ntdll_faults() {
        // Synthetic PE-relative buffer holding code at +0x100 and UNWIND_INFO at +0x200.
        #[repr(align(16))]
        struct FakeImage([u8; 0x400]);
        let mut img = FakeImage([0x90; 0x400]); // NOPs (non-epilog body)
        img.0[0x13f] = 0xc3; // `ret` epilog tail at +0x13f

        // UNWIND_INFO at +0x200:
        //   version=1, flags=0, prolog_size=0x10, count=2, frame_reg=5 (RBP), frame_offset=0
        //   UWOP_SAVE_NONVOL (op=4, op_info=3 = RBX), offset_slot=1 (+8 bytes from frame).
        // With Rbp=0 this reproduces Crash #1: RtlVirtualUnwind2 reads [0 + 8] = 0x8.
        let write_unwind = |buf: &mut [u8], hdr: [u8; 4], codes: &[u16]| {
            buf[0x200..0x204].copy_from_slice(&hdr);
            for (i, &c) in codes.iter().enumerate() {
                let at = 0x204 + i * 2;
                buf[at..at + 2].copy_from_slice(&c.to_le_bytes());
            }
        };
        let save_rbx_at_8: [u16; 2] = [
            0x08 | (4 << 8) | (3 << 12), // CodeOffset=8, UWOP_SAVE_NONVOL, reg=RBX
            1,                           // offset = 1 * 8 = 8
        ];
        write_unwind(&mut img.0, [1, 0x10, 2, 5], &save_rbx_at_8);

        let rf = RuntimeFunction {
            begin_address: 0x100,
            end_address: 0x140,
            unwind_data: 0x200,
        };
        let entry = (&raw const rf).cast::<IMAGE_RUNTIME_FUNCTION_ENTRY>();
        let image = img.0.as_ptr() as u64;

        let mut fake_stack = [0u64; 64];
        let low = fake_stack.as_ptr() as usize;
        let high = low + size_of_val(&fake_stack);
        fake_stack[10] = 0x0000_7ff7_1234_5678; // return address at rsp
        fake_stack[11] = 0xdead_beef_cafe_babe; // saved rbx at frame + 8

        // SAFETY: zeroed CONTEXT is valid.
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        ctx.Rip = image + 0x120; // inside body, past prolog
        ctx.Rsp = (&raw const fake_stack[10]) as u64;
        ctx.Rbp = 0; // corrupt frame pointer!

        // Layer 1: pre-validator rejects Rbp=0 before calling RtlVirtualUnwind.
        assert!(!unsafe { unwind_info_safe(image, entry, &ctx, low, high) });
        assert!(!unsafe { virtual_unwind_guarded(image, entry, &mut ctx, low, high) });

        // Layer 2: even bypassing Layer 1 and calling RtlVirtualUnwind directly
        // with Rbp=0 (triggering the real `read 0x8` AV in ntdll!RtlVirtualUnwind2),
        // `try_call_guarded` catches the fault and returns false cleanly.
        #[repr(C)]
        struct RawUnwindArgs {
            image: u64,
            entry: *const IMAGE_RUNTIME_FUNCTION_ENTRY,
            ctx: *mut CONTEXT,
        }
        unsafe extern "system" fn raw_unwind(raw: *mut c_void) {
            unsafe {
                let a = &mut *raw.cast::<RawUnwindArgs>();
                let c = &mut *a.ctx;
                let (mut data, mut frame) = (null_mut(), 0);
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    a.image,
                    c.Rip,
                    a.entry,
                    c,
                    &mut data,
                    &mut frame,
                    null_mut(),
                );
            }
        }
        let mut raw_ctx = Aligned16(ctx);
        let mut raw_args = RawUnwindArgs {
            image,
            entry,
            ctx: &raw mut raw_ctx.0,
        };
        assert!(!unsafe { try_call_guarded(raw_unwind, (&raw mut raw_args).cast()) });

        // Valid frame pointer inside the stack succeeds and unwinds RBX + RIP.
        let mut good = Aligned16(ctx);
        good.0.Rbp = (&raw const fake_stack[10]) as u64;
        assert!(unsafe { unwind_info_safe(image, entry, &good.0, low, high) });
        assert!(unsafe { virtual_unwind_guarded(image, entry, &mut good.0, low, high) });
        assert_eq!(good.0.Rbx, 0xdead_beef_cafe_babe);
        assert_eq!(good.0.Rip, 0x0000_7ff7_1234_5678);

        // At a `ret` epilog tail (+0x13f), Rbp=0 is allowed (caller's Rbp already
        // popped) because RtlVirtualUnwind only pops from Rsp.
        let mut epilog = Aligned16(ctx);
        epilog.0.Rip = image + 0x13f;
        epilog.0.Rbp = 0;
        assert!(unsafe { unwind_info_safe(image, entry, &epilog.0, low, high) });

        // UWOP_SET_FPREG with Rbp=0 must also be rejected.
        write_unwind(&mut img.0, [1, 0x10, 1, 5], &[0x08 | (3 << 8)]);
        assert!(!unsafe { unwind_info_safe(image, entry, &ctx, low, high) });

        // UWOP_ALLOC_SMALL pushing simulated Rsp past `high` must be rejected.
        let mut near_top = ctx;
        near_top.Rsp = (&raw const fake_stack[63]) as u64;
        write_unwind(&mut img.0, [1, 0x10, 1, 0], &[0x08 | (2 << 8) | (1 << 12)]); // alloc 16
        assert!(!unsafe { unwind_info_safe(image, entry, &near_top, low, high) });

        // UWOP_PUSH_MACHFRAME past `high` must be rejected.
        write_unwind(&mut img.0, [1, 0x10, 1, 0], &[0x08 | (10 << 8)]);
        assert!(!unsafe { unwind_info_safe(image, entry, &near_top, low, high) });

        // Invalid UNWIND_INFO version must be rejected.
        write_unwind(&mut img.0, [3, 0x10, 0, 0], &[]);
        assert!(!unsafe { unwind_info_safe(image, entry, &ctx, low, high) });

        // Invalid or wrapping stack bounds stop unwind_into cleanly after frame 0.
        let mut frames = Vec::with_capacity(MAX_FRAMES);
        unwind_into(ctx, high, low, &mut frames);
        assert_eq!(frames, vec![ctx.Rip]);
        frames.clear();
        let mut wrap = ctx;
        wrap.Rsp = u64::MAX - 2;
        unwind_into(wrap, low, high, &mut frames);
        assert_eq!(frames, vec![wrap.Rip]);
    }

    #[test]
    fn memory_at_names_what_an_access_hit() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY,
            PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: reserves four pages of ours and commits three of them;
        // nothing reads or writes them.
        let base = unsafe {
            let base = VirtualAlloc(std::ptr::null(), 0x4000, MEM_RESERVE, PAGE_NOACCESS);
            assert!(!base.is_null());
            let page = |i: usize, protect| {
                let at = base.cast::<u8>().add(i * 0x1000).cast();
                assert!(!VirtualAlloc(at, 0x1000, MEM_COMMIT, protect).is_null());
            };
            page(1, PAGE_READONLY);
            page(2, PAGE_READWRITE | PAGE_GUARD);
            page(3, PAGE_NOACCESS);
            base as usize
        };
        assert_eq!(memory_at(base + 8), "reserved, never committed");
        assert_eq!(memory_at(base + 0x1008), "read-only");
        assert_eq!(memory_at(base + 0x2008), "a guard page");
        assert_eq!(memory_at(base + 0x3008), "no access");
        // SAFETY: releases the reservation made above.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
        assert_eq!(memory_at(base + 8), "nothing mapped there");
        assert_eq!(memory_at(0), "nothing mapped there");
        assert_eq!(memory_at(usize::MAX), "outside the address space");
        // This test's own code: an image page, named by its module.
        let code = memory_at(memory_at_names_what_an_access_hit as *const () as usize);
        let named = code.starts_with("read-execute, in victory_loader-");
        assert!(named, "{code}");
    }

    /// On an Intel CPU, the real instructions go through the vectored
    /// handler. On an AMD CPU they run natively, and the tests below test
    /// the emulation.
    #[test]
    fn clwb_loops() {
        // clwb [rcx]; add rcx, 0x40; cmp rcx, rax; jbe top
        let a = clwb_loop(&[
            0x66, 0x0f, 0xae, 0x31, 0x48, 0x83, 0xc1, 0x40, 0x48, 0x39, 0xc1, 0x76, 0xf3,
        ])
        .expect("rcx loop");
        assert_eq!((a.base, a.limit, a.len), (1, 0, 13));
        // clwb [r9]; add r9, 0x40; cmp r9, rax; jbe top
        let b = clwb_loop(&[
            0x66, 0x41, 0x0f, 0xae, 0x31, 0x49, 0x83, 0xc1, 0x40, 0x49, 0x39, 0xc1, 0x76, 0xf2,
        ])
        .expect("r9 loop");
        assert_eq!((b.base, b.limit, b.len), (9, 0, 14));
        // A different stride, a jump elsewhere, or a cut-off loop is not one.
        assert!(
            clwb_loop(&[
                0x66, 0x0f, 0xae, 0x31, 0x48, 0x83, 0xc1, 0x20, 0x48, 0x39, 0xc1, 0x76, 0xf3
            ])
            .is_none()
        );
        assert!(
            clwb_loop(&[
                0x66, 0x0f, 0xae, 0x31, 0x48, 0x83, 0xc1, 0x40, 0x48, 0x39, 0xc1, 0x76, 0xf0
            ])
            .is_none()
        );
        assert!(clwb_loop(&[0x66, 0x0f, 0xae, 0x31, 0x48, 0x83, 0xc1, 0x40]).is_none());
        // The flags the last cmp leaves: base just past limit.
        assert_eq!(cmp_flags(0x1040, 0x1000) & 0x41, 0); // CF and ZF clear: the loop ends
        assert_eq!(cmp_flags(0x1000, 0x1000) & 0x40, 0x40);
    }

    #[test]
    fn clwb_loop_wrapping_ranges_do_not_overflow_and_fall_back_to_single_clwb() {
        assert_eq!(clwb_loop_end(0x1000, 0x1080), Some(0x10c0));
        assert_eq!(clwb_loop_end(0x10c0, 0x1080), Some(0x1100));
        assert_eq!(clwb_loop_end(0, u64::MAX - 10), None);
        assert_eq!(clwb_loop_end(u64::MAX - 16, 0x100), None);
        assert_eq!(clwb_loop_end(u64::MAX - 63, u64::MAX), None);

        // clwb [rcx]; add rcx, 0x40; cmp rcx, rax; jbe top (13 bytes, clwb is 4 bytes).
        let mut bytes = [0xcc_u8; 16];
        bytes[..13].copy_from_slice(&[
            0x66, 0x0f, 0xae, 0x31, 0x48, 0x83, 0xc1, 0x40, 0x48, 0x39, 0xc1, 0x76, 0xf3,
        ]);
        let run = |base: u64, limit: u64| -> (u64, u64) {
            let start = bytes.as_ptr() as u64;
            // SAFETY: zeroed record/context are valid; `emulate_amd_only` only
            // reads `bytes` and updates `context`.
            unsafe {
                let mut record: EXCEPTION_RECORD = std::mem::zeroed();
                record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = start;
                context.Rcx = base;
                context.Rax = limit;
                let mut pointers = EXCEPTION_POINTERS {
                    ExceptionRecord: &mut record,
                    ContextRecord: &mut context,
                };
                assert!(emulate_amd_only(&mut pointers));
                (context.Rip - start, context.Rcx)
            }
        };
        // Normal range completes the whole 13-byte loop in one exception.
        assert_eq!(run(0x1000, 0x1080), (13, 0x10c0));
        // Overflowing/wrapping ranges must not panic or skip the loop: emulate
        // just the 4-byte `clwb` instruction and let the CPU run add/cmp/jbe.
        assert_eq!(run(0, u64::MAX - 10), (4, 0));
        assert_eq!(run(u64::MAX - 16, 0x100), (4, u64::MAX - 16));
    }

    #[test]
    fn clwb_lengths() {
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f, 0xae, 0x31]), Some(5)); // clwb [r9]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x30]), Some(4)); // clwb [rax]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x70, 0x40]), Some(5)); // clwb [rax+0x40]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1, 0, 0]), Some(8)); // [rax+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34, 0x24]), Some(5)); // clwb [rsp]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x35, 0, 0, 0, 0]), Some(8)); // [rip+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x38]), None); // clflushopt, /7
        assert_eq!(clwb_len(&[0x0f, 0xae, 0x30]), None); // xsaveopt, no 66
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xf0]), None); // register form
    }

    #[test]
    fn a_clwb_at_the_end_of_a_page_is_decoded() {
        // Exact-length slices, as at the end of a page.
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x30]), Some(4));
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f, 0xae, 0x31]), Some(5));
        // Cut short by the slice: returns None without panicking.
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1]), None); // disp32, 6 of 8 bytes
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x70]), None); // disp8, 4 of 5 bytes
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34]), None); // SIB missing
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34, 0x25, 0, 0]), None); // SIB disp32 cut short
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae]), None); // ModRM missing
        assert_eq!(clwb_len(&[0x66]), None);
        assert_eq!(clwb_len(&[]), None);

        // Emulation at the last 4 and 5 bytes of a page with an unreadable page after it.
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect,
        };
        // SAFETY: two pages of ours, the second unreadable so reading past the first faults.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                0x2000,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
            .cast::<u8>();
            assert!(!page.is_null());
            let mut old = 0;
            let guard = page.add(0x1000).cast();
            assert_ne!(VirtualProtect(guard, 0x1000, PAGE_NOACCESS, &mut old), 0);
            for insn in [
                &[0x66, 0x0f, 0xae, 0x30][..],
                &[0x66, 0x41, 0x0f, 0xae, 0x31][..],
            ] {
                let end = page.add(0x1000 - insn.len());
                end.copy_from_nonoverlapping(insn.as_ptr(), insn.len());
                let mut record: EXCEPTION_RECORD = std::mem::zeroed();
                record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = end as u64;
                let mut pointers = EXCEPTION_POINTERS {
                    ExceptionRecord: &mut record,
                    ContextRecord: &mut context,
                };
                assert!(emulate_amd_only(&mut pointers));
                assert_eq!(context.Rip, end as u64 + insn.len() as u64);
            }
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn clzero_zeroes_its_line_on_any_cpu() {
        report_crashes();
        #[repr(align(64))]
        struct Line([u8; 128]);
        let mut line = Line([0xff; 128]);
        let at = line.0.as_mut_ptr().wrapping_add(5); // inside the first line
        // SAFETY: clzero writes only the 64-byte line holding `at`, ours.
        unsafe { std::arch::asm!(".byte 0x0f, 0x01, 0xfc", in("rax") at) };
        assert!(line.0[..64].iter().all(|&b| b == 0));
        assert!(line.0[64..].iter().all(|&b| b == 0xff));
        // insertq xmm0, xmm1, len 16, at 16; then extrq xmm0, len 8, at 20.
        let out: u64;
        // SAFETY: touches only the named registers.
        unsafe {
            std::arch::asm!(
                "movq xmm0, {a}", "movq xmm1, {b}",
                ".byte 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10",
                "movq {a}, xmm0",
                ".byte 0x66, 0x0f, 0x78, 0xc0, 0x08, 0x14",
                "movq {b}, xmm0",
                a = inout(reg) 0x1111_2222_3333_4444u64 => _, b = inout(reg) 0xabcdu64 => out,
                out("xmm0") _, out("xmm1") _)
        };
        assert_eq!(out, 0xbc); // 0x1111_2222_abcd_4444 >> 20, 8 bits
        // SAFETY: monitorx/mwaitx are wait hints that write no memory.
        unsafe {
            std::arch::asm!(".byte 0x0f, 0x01, 0xfa", ".byte 0x0f, 0x01, 0xfb",
                in("rax") at, in("ecx") 0, in("edx") 0)
        };
        // rdpru of MPERF: a count in edx:eax, their high halves clear.
        let (low, high): (u64, u64);
        // SAFETY: touches only the named registers.
        unsafe {
            std::arch::asm!(".byte 0x0f, 0x01, 0xfd",
                out("rax") low, inout("rcx") 0u64 => _, out("rdx") high)
        };
        assert_ne!(high << 32 | low, 0);
        assert!(high >> 32 == 0 && low >> 32 == 0);
    }

    /// The flags a native `cmp a, b` leaves.
    fn native_compare(a: u64, b: u64) -> u32 {
        let flags: u64;
        // SAFETY: compares two registers and reads the flags.
        unsafe {
            std::arch::asm!("cmp {a}, {b}", "pushfq", "pop {f}",
                a = in(reg) a, b = in(reg) b, f = out(reg) flags)
        };
        flags as u32 & CMP_FLAGS
    }

    #[test]
    fn compare_sets_flags_like_the_cpu() {
        let values = [
            0,
            1,
            0x40,
            0x7f,
            0x80,
            0xff,
            1 << 63,
            (1 << 63) - 1,
            !0,
            !0 - 0x40,
        ];
        for a in values {
            for b in values {
                assert_eq!(cmp_flags(a, b), native_compare(a, b), "cmp {a:#x}, {b:#x}");
            }
        }
    }

    #[test]
    fn clzero_loops_end_like_their_last_pass() {
        report_crashes();
        #[repr(align(64))]
        struct Lines([u8; 192]);
        let zeroed = |l: &Lines| [l.0[0] == 0, l.0[64] == 0, l.0[128] == 0];
        // clzero; add rax, 0x40; cmp rax, r10; jb
        let mut mem = Lines([0xff; 192]);
        let start = mem.0.as_mut_ptr() as u64;
        let (end, flags): (u64, u64);
        // SAFETY: zeroes the first two lines of `mem`.
        unsafe {
            std::arch::asm!(
                ".byte 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4",
                "pushfq", "pop {f}",
                inout("rax") start => end, in("r10") start + 100, f = out(reg) flags)
        };
        assert_eq!(end, start + 128);
        assert_eq!(flags as u32 & CMP_FLAGS, native_compare(end, start + 100));
        assert_eq!(zeroed(&mem), [true, true, false]);
        // mov rax, rdx; add rdx, 0x40; clzero; cmp rdx, r8; jb
        let mut mem = Lines([0xff; 192]);
        let start = mem.0.as_mut_ptr() as u64;
        let (last, next, flags): (u64, u64, u64);
        // SAFETY: zeroes the last two lines of `mem`.
        unsafe {
            std::arch::asm!(
                ".byte 0x48, 0x89, 0xd0, 0x48, 0x83, 0xc2, 0x40, 0x0f, 0x01, 0xfc",
                ".byte 0x4c, 0x39, 0xc2, 0x72, 0xf1",
                "pushfq", "pop {f}",
                out("rax") last, inout("rdx") start + 64 => next, in("r8") start + 192,
                f = out(reg) flags)
        };
        assert_eq!((last, next), (start + 128, start + 192));
        assert_eq!(flags as u32 & CMP_FLAGS, native_compare(next, start + 192));
        assert_eq!(zeroed(&mem), [false, true, true]);
    }

    fn reg(low: u64, high: u64) -> M128A {
        M128A {
            Low: low,
            High: high as i64,
        }
    }

    /// Gives `code` to the emulation as if it faulted with `exception` at
    /// its first byte, with `rax` and `xmm` as the saved registers. The
    /// emulation does not execute `code`, so this works on any CPU. Returns
    /// the number of bytes that the emulation skipped, or `None` if it did
    /// not emulate the instruction. `xmm` gets the saved registers after.
    fn emulate_as(exception: i32, code: &[u8], rax: u64, xmm: &mut [M128A; 16]) -> Option<u64> {
        // `int3` after the instruction, so that a decoder that reads too
        // far sees no valid bytes.
        let mut bytes = [0xcc_u8; 16];
        bytes[..code.len()].copy_from_slice(code);
        let start = bytes.as_ptr() as u64;
        // SAFETY: a zeroed record and context are valid; the emulation
        // reads only `bytes` and writes only `context` (and memory at
        // `rax` for clzero, which the caller owns).
        unsafe {
            let mut record: EXCEPTION_RECORD = std::mem::zeroed();
            record.ExceptionCode = exception;
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = start;
            context.Rax = rax;
            context.Anonymous.FltSave.XmmRegisters = *xmm;
            let mut pointers = EXCEPTION_POINTERS {
                ExceptionRecord: &mut record,
                ContextRecord: &mut context,
            };
            let emulated = emulate_amd_only(&mut pointers);
            *xmm = context.Anonymous.FltSave.XmmRegisters;
            emulated.then(|| context.Rip - start)
        }
    }

    fn emulate(code: &[u8], rax: u64, xmm: &mut [M128A; 16]) -> Option<u64> {
        emulate_as(EXCEPTION_ILLEGAL_INSTRUCTION, code, rax, xmm)
    }

    fn low(xmm: &[M128A; 16], i: usize) -> u64 {
        xmm[i].Low
    }

    #[test]
    fn emulated_clzero_zeroes_its_line() {
        #[repr(align(64))]
        struct Line([u8; 128]);
        let mut line = Line([0xff; 128]);
        let at = line.0.as_mut_ptr().wrapping_add(5) as u64; // inside the first line
        let mut xmm = [reg(0, 0); 16];
        assert_eq!(emulate(&[0x0f, 0x01, 0xfc], at, &mut xmm), Some(3));
        assert!(line.0[..64].iter().all(|&b| b == 0));
        assert!(line.0[64..].iter().all(|&b| b == 0xff));
    }

    /// Gives `code` to the emulation as if it faulted at `code[at]` with
    /// `context` as the saved state, on any CPU; returns whether it
    /// emulated and leaves the state after in `context`.
    fn emulate_in(code: &[u8], at: usize, context: &mut CONTEXT) -> bool {
        // At a fixed place in a page, so the loops' neighbours are always
        // read (they are not near a page's edges).
        #[repr(align(4096))]
        struct Page([u8; 4096]);
        let mut page = Box::new(Page([0xcc; 4096]));
        let bytes = &mut page.0[0x800..];
        bytes[..code.len()].copy_from_slice(code);
        context.Rip = bytes.as_ptr() as u64 + at as u64;
        // SAFETY: a zeroed record is valid; the emulation reads only
        // `bytes` and writes `context` and the lines the caller owns.
        unsafe {
            let mut record: EXCEPTION_RECORD = std::mem::zeroed();
            record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
            let mut pointers = EXCEPTION_POINTERS {
                ExceptionRecord: &mut record,
                ContextRecord: context,
            };
            let emulated = emulate_amd_only(&mut pointers);
            context.Rip -= bytes.as_ptr() as u64;
            emulated
        }
    }

    #[test]
    fn emulated_clzero_loops_end_like_their_last_pass() {
        #[repr(align(64))]
        struct Lines([u8; 192]);
        let zeroed = |l: &Lines| [l.0[0] == 0, l.0[64] == 0, l.0[128] == 0];
        // clzero; add rax, 0x40; cmp rax, r10; jb
        let mut mem = Lines([0xff; 192]);
        let start = mem.0.as_mut_ptr() as u64;
        // SAFETY: an all-zero context is valid.
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        context.Rax = start;
        context.R10 = start + 100;
        context.EFlags = 0x202 | CMP_FLAGS;
        let code = [
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4,
        ];
        assert!(emulate_in(&code, 0, &mut context));
        assert_eq!((context.Rip, context.Rax), (12, start + 128));
        assert_eq!(
            context.EFlags,
            0x202 | native_compare(start + 128, start + 100)
        );
        assert_eq!(zeroed(&mem), [true, true, false]);
        // mov rax, rdx; add rdx, 0x40; clzero; cmp rdx, r8; jb (faults at clzero,
        // after the first pass's mov and add)
        let mut mem = Lines([0xff; 192]);
        let start = mem.0.as_mut_ptr() as u64;
        // SAFETY: an all-zero context is valid.
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        context.Rax = start + 64;
        context.Rdx = start + 128;
        context.R8 = start + 192;
        let code = [
            0x48, 0x89, 0xd0, 0x48, 0x83, 0xc2, 0x40, 0x0f, 0x01, 0xfc, 0x4c, 0x39, 0xc2, 0x72,
            0xf1,
        ];
        assert!(emulate_in(&code, 7, &mut context));
        assert_eq!(
            (context.Rip, context.Rax, context.Rdx),
            (15, start + 128, start + 192)
        );
        assert_eq!(context.EFlags, native_compare(start + 192, start + 192));
        assert_eq!(zeroed(&mem), [false, true, true]);
        // cmp rax, rax is not the loop (the limit would move with rax): one
        // line, flags untouched.
        let mut mem = Lines([0xff; 192]);
        // SAFETY: an all-zero context is valid.
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        context.Rax = mem.0.as_mut_ptr() as u64;
        context.EFlags = 0x202;
        let code = [
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc0, 0x72, 0xf4,
        ];
        assert!(emulate_in(&code, 0, &mut context));
        assert_eq!((context.Rip, context.EFlags), (3, 0x202));
        assert_eq!(zeroed(&mem), [true, false, false]);
        // Any other neighbours: one line, then the next instruction.
        let mut mem = Lines([0xff; 192]);
        // SAFETY: an all-zero context is valid.
        let mut context: CONTEXT = unsafe { std::mem::zeroed() };
        context.Rax = mem.0.as_mut_ptr() as u64 + 70;
        context.R10 = !0;
        let code = [
            0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x20, 0x4c, 0x39, 0xd0, 0x72, 0xf4,
        ];
        assert!(emulate_in(&code, 0, &mut context));
        assert_eq!(context.Rip, 3);
        assert_eq!(zeroed(&mem), [false, true, false]);
    }

    #[test]
    fn emulated_rdpru_reads_known_counters_and_keeps_flags() {
        let cases = [(0, true), (1, true), (2, false), (0x1_0000_0000, true)];
        let starts = [0x202, 0x202 | CMP_FLAGS];
        for ((ecx, known), flags) in cases.into_iter().flat_map(|c| starts.map(|f| (c, f))) {
            // SAFETY: an all-zero context is valid.
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            context.Rcx = ecx;
            context.Rax = !0;
            context.Rdx = !0;
            context.EFlags = flags;
            assert!(emulate_in(&[0x0f, 0x01, 0xfd], 0, &mut context));
            assert_eq!(context.Rip, 3);
            assert_eq!(context.EFlags, flags, "ecx {ecx:#x}");
            let count = context.Rdx << 32 | context.Rax;
            assert!(context.Rax >> 32 == 0 && context.Rdx >> 32 == 0);
            assert_eq!(count != 0, known, "ecx {ecx:#x}");
        }
    }

    #[test]
    fn emulated_monitorx_and_mwaitx_are_skipped() {
        let mut xmm = [reg(1, 2); 16];
        assert_eq!(emulate(&[0x0f, 0x01, 0xfa], 0, &mut xmm), Some(3));
        assert_eq!(emulate(&[0x0f, 0x01, 0xfb], 0, &mut xmm), Some(3));
        assert!(xmm.iter().all(|r| r.Low == 1 && r.High == 2));
    }

    #[test]
    fn emulated_insertq_and_extrq_with_immediates() {
        let mut xmm = [reg(0, 0); 16];
        xmm[0] = reg(0x1111_2222_3333_4444, 0x5555);
        xmm[1] = reg(0xabcd, 0x6666);
        // insertq xmm0, xmm1, length 16, index 16
        let insertq = [0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10];
        assert_eq!(emulate(&insertq, 0, &mut xmm), Some(6));
        assert_eq!(low(&xmm, 0), 0x1111_2222_abcd_4444);
        assert_eq!((low(&xmm, 1), xmm[1].High), (0xabcd, 0x6666));
        // extrq xmm0, length 8, index 20
        let extrq = [0x66, 0x0f, 0x78, 0xc0, 0x08, 0x14];
        assert_eq!(emulate(&extrq, 0, &mut xmm), Some(6));
        assert_eq!(low(&xmm, 0), 0xbc);
    }

    #[test]
    fn emulated_insertq_and_extrq_with_fields_in_a_register() {
        let mut xmm = [reg(0, 0); 16];
        // insertq xmm0, xmm1: length and index in xmm1's high half.
        xmm[0] = reg(0x1111_2222_3333_4444, 0);
        xmm[1] = reg(0xabcd, 0x10_10);
        assert_eq!(emulate(&[0xf2, 0x0f, 0x79, 0xc1], 0, &mut xmm), Some(4));
        assert_eq!(low(&xmm, 0), 0x1111_2222_abcd_4444);
        // extrq xmm0, xmm1: length and index in xmm1's low half.
        xmm[1] = reg(0x14_08, 0);
        assert_eq!(emulate(&[0x66, 0x0f, 0x79, 0xc1], 0, &mut xmm), Some(4));
        assert_eq!(low(&xmm, 0), 0xbc);
    }

    #[test]
    fn emulated_sse4a_reaches_xmm8_to_xmm15() {
        let mut xmm = [reg(0, 0); 16];
        xmm[8] = reg(0x1111_2222_3333_4444, 0);
        xmm[9] = reg(0xabcd, 0);
        // insertq xmm8, xmm9, length 16, index 16 (REX.R and REX.B)
        let insertq = [0xf2, 0x45, 0x0f, 0x78, 0xc1, 0x10, 0x10];
        assert_eq!(emulate(&insertq, 0, &mut xmm), Some(7));
        assert_eq!(low(&xmm, 8), 0x1111_2222_abcd_4444);
        assert_eq!((low(&xmm, 0), low(&xmm, 1)), (0, 0));
        // extrq xmm9, length 8, index 4 (REX.B)
        let extrq = [0x66, 0x41, 0x0f, 0x78, 0xc1, 0x08, 0x04];
        assert_eq!(emulate(&extrq, 0, &mut xmm), Some(7));
        assert_eq!(low(&xmm, 9), 0xbc);
        assert_eq!(low(&xmm, 1), 0);
    }

    #[test]
    fn emulated_sse4a_length_0_is_64_bits() {
        let mut xmm = [reg(0, 0); 16];
        xmm[0] = reg(0x1122_3344_5566_7788, 0);
        // extrq xmm0, length 0 (64), index 0. A non-zero index with
        // length 64 goes past bit 63, and AMD leaves that result undefined.
        assert_eq!(
            emulate(&[0x66, 0x0f, 0x78, 0xc0, 0x00, 0x00], 0, &mut xmm),
            Some(6)
        );
        assert_eq!(low(&xmm, 0), 0x1122_3344_5566_7788);
        // insertq xmm0, xmm1, length 0 (64), index 0
        xmm[1] = reg(0xdead_beef_cafe_f00d, 0);
        assert_eq!(
            emulate(&[0xf2, 0x0f, 0x78, 0xc1, 0x00, 0x00], 0, &mut xmm),
            Some(6)
        );
        assert_eq!(low(&xmm, 0), 0xdead_beef_cafe_f00d);
    }

    #[test]
    fn other_instructions_and_exceptions_are_not_emulated() {
        let mut xmm = [reg(0, 0); 16];
        assert_eq!(emulate(&[0x0f, 0x0b], 0, &mut xmm), None); // ud2
        // extrq with a memory operand, which does not exist
        assert_eq!(emulate(&[0x66, 0x0f, 0x79, 0x00], 0, &mut xmm), None);
        // extrq with immediates needs ModRM.reg 0
        let bad_extrq = [0x66, 0x0f, 0x78, 0xc8, 0x08, 0x14];
        assert_eq!(emulate(&bad_extrq, 0, &mut xmm), None);
        // a clzero that did not cause an illegal instruction
        let clzero = [0x0f, 0x01, 0xfc];
        assert_eq!(
            emulate_as(EXCEPTION_ACCESS_VIOLATION, &clzero, 0, &mut xmm),
            None
        );
    }

    #[test]
    fn instruction_bytes_stop_at_the_end_of_their_page() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect,
        };
        // rdpru, then the next instruction (mov rcx, rax) and padding.
        let mut code = [0x90_u8; 16];
        code[..6].copy_from_slice(&[0x0f, 0x01, 0xfd, 0x48, 0x89, 0xc1]);
        // SAFETY: two fresh pages of ours, the second made unreadable, so a
        // read past the end of the first faults.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                0x2000,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
            .cast::<u8>();
            assert!(!page.is_null());
            let mut old = 0;
            let guard = page.add(0x1000).cast();
            assert_ne!(VirtualProtect(guard, 0x1000, PAGE_NOACCESS, &mut old), 0);
            page.copy_from_nonoverlapping(code.as_ptr(), code.len());
            let whole = "0f 01 fd 48 89 c1 90 90 90 90 90 90 90 90 90";
            assert_eq!(instruction_bytes(page as usize), whole);
            // The page's last three bytes: rdpru, and nothing read after it.
            let end = page.add(0x1000 - 3);
            end.copy_from_nonoverlapping(code.as_ptr(), 3);
            assert_eq!(instruction_bytes(end as usize), "0f 01 fd");
            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn title_watchdog_reason_identifies_retail_hang_aborts_only() {
        let mov_zero = [0xc7, 0x04, 0x25, 0, 0, 0, 0, 0, 0, 0, 0];
        let mov_magic = [0xc7, 0x04, 0x25, 0, 0, 0, 0, 0x21, 0xd4, 0x8b, 0x4d];
        let img = "victory-image-b99f876b74d4a77f.dll";

        let r30 = title_watchdog_reason(img, 0x221_5c35, &mov_zero, Some(0), 0, 0).unwrap();
        assert!(r30.contains("title hang watchdog: no frame heartbeat for 30 s"), "{r30}");
        assert!(!r30.contains("GPU wait handler"), "{r30}");

        let r300 = title_watchdog_reason(img, 0x221_5da9, &mov_zero, Some(0), 1, 17).unwrap();
        assert!(r300.contains("watched entry 300 s old (countdown 17)"), "{r300}");

        let rgpu = title_watchdog_reason(img, 0x23c_f683, &mov_magic, Some(0), 0, 0).unwrap();
        assert!(rgpu.contains("GPU wait handler (+0x23cf6a0)"), "{rgpu}");

        // Reject wrong bytes, non-zero fault address, wrong offset, or unknown module.
        assert!(title_watchdog_reason(img, 0x221_5c35, &mov_magic, Some(0), 0, 0).is_none());
        assert!(title_watchdog_reason(img, 0x23c_f683, &mov_zero, Some(0), 0, 0).is_none());
        assert!(title_watchdog_reason(img, 0x221_5c35, &mov_zero, Some(8), 0, 0).is_none());
        assert!(title_watchdog_reason(img, 0x1234, &mov_zero, Some(0), 0, 0).is_none());
        assert!(title_watchdog_reason("other.dll", 0x221_5c35, &mov_zero, Some(0), 0, 0).is_none());
    }
}
