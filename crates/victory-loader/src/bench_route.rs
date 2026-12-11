//! The benchmark routes (`VICTORY_BENCH_ROUTE=downtown|drive`, see
//! [`victory_core::bench::Route`]): the player is taken along a fixed route
//! by the game's own script natives. Downtown aims to show every run the same
//! places; drive is experimental and its AI may choose different roads. Off,
//! and nothing hooked, without the variable.
//!
//! The game's scripts call natives through handlers `void(NativeContext*)`,
//! arguments and results in 8-byte cells (an entity or a vector takes two).
//! The handlers used here are found by their offsets in build 1.0.2.1, and
//! each is checked to be the native expected: a handler opens with
//! `cmp dword [rcx+10h], 0` (the argument count) and a `js` to a cold block
//! that writes the native's 64-bit id with `mov r64, imm64`, which must be
//! the id asked for. As in ViceHook (MIT), whose approach this follows; see
//! `THIRD-PARTY.md`.
//!
//! The route runs on the game's script update path: PLAYER_PED_ID's handler
//! is hooked, as nearly every game script calls it every frame. Once per
//! game frame (GET_FRAME_COUNT changes), and always in the same game script
//! thread (GET_ID_OF_THIS_THREAD; elected as the one that calls on the most
//! frames, as many entity flags belong to the script thread that set them),
//! the route takes one step. Every native call goes through a guard with an
//! exception handler of its own: a fault in the game's code stops the route
//! with a log line; the game may already be left in an inconsistent state.
//!
//! Vehicles are made with the game's asynchronous create native, as
//! ViceHook's `spawn.cpp` does: the calling script program's token for the
//! vehicle create task type, the task held strongly until it is done, the
//! vehicle then taken out of it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use victory_core::bench::{self, Route, RouteState};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_RECORD, FlushInstructionCache, RtlUnwindEx,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_GUARD,
    PAGE_NOACCESS, VirtualAlloc, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The PE timestamp of game build 1.0.2.1 (Xbox Series), the only one the
/// offsets below are for.
const BUILD: u32 = 1_794_606_036;

/// A native: its id and its handler's offset in 1.0.2.1.
#[derive(Clone, Copy)]
struct Native {
    name: &'static str,
    id: u64,
    rva: usize,
}

macro_rules! natives {
    ($($konst:ident = $name:literal, $id:literal, $rva:literal;)*) => {
        $(const $konst: Native = Native { name: $name, id: $id, rva: $rva };)*
        const ALL: &[Native] = &[$($konst),*];
    };
}

natives! {
    PLAYER_PED_ID = "PLAYER_PED_ID", 0x6471_F11F_F69D_8A77, 0x450_4480;
    GET_FRAME_COUNT = "GET_FRAME_COUNT", 0x030E_FF3E_8820_56A7, 0x3E8_5700;
    GET_ID_OF_THIS_THREAD = "GET_ID_OF_THIS_THREAD", 0x9410_969F_AAAD_A3CB, 0x446_8FF0;
    GET_ENTITY_COORDS = "GET_ENTITY_COORDS", 0x6C66_0BB2_5792_A0F9, 0x3C0_9D00;
    SET_ENTITY_COORDS_NO_OFFSET = "SET_ENTITY_COORDS_NO_OFFSET", 0x53E2_5C7A_DC65_CCAE, 0x3C1_36D0;
    SET_ENTITY_HEADING = "SET_ENTITY_HEADING", 0xBA3B_9AE4_30D4_63F9, 0x3C1_3B80;
    SET_ENTITY_INVINCIBLE = "SET_ENTITY_INVINCIBLE", 0x3BD9_0347_5A3C_78C9, 0x3C1_4370;
    SET_ENTITY_COLLISION = "SET_ENTITY_COLLISION", 0xF6BA_C473_0990_7DF6, 0x3C1_34D0;
    FREEZE_ENTITY_POSITION = "FREEZE_ENTITY_POSITION", 0x294E_68AB_8261_0485, 0x3C0_8A00;
    GET_ENTITY_MODEL = "GET_ENTITY_MODEL", 0x6DEF_2C9A_2589_560C, 0x3C0_A460;
    GET_ENTITY_SPEED = "GET_ENTITY_SPEED", 0x5ACC_207E_0494_5AEF, 0x3C0_A900;
    DOES_ENTITY_EXIST = "DOES_ENTITY_EXIST", 0xD1F0_E988_2BD4_2914, 0x3C0_7510;
    GET_GROUND_Z = "GET_GROUND_Z_AND_NORMAL_FOR_3D_COORD", 0x9CE6_1954_D5D6_3565, 0x3E8_5910;
    SET_CAM_RELATIVE = "_0x19A22EB794602C16 (camera heading, pitch)", 0x19A2_2EB7_9460_2C16, 0x3CD_0020;
    SET_DRIVER_ABILITY = "SET_DRIVER_ABILITY", 0xFBD0_3A3C_4E6A_0057, 0x4BD_6770;
    GET_VEHICLE_PED_IS_USING = "GET_VEHICLE_PED_IS_USING", 0xE5D1_5782_9F6B_52FE, 0x4BF_5050;
    SET_PED_INTO_VEHICLE = "SET_PED_INTO_VEHICLE", 0x61E3_F9C2_08A4_F29D, 0x4BF_8EA0;
    TASK_VEHICLE_DRIVE_TO_COORD = "TASK_VEHICLE_DRIVE_TO_COORD", 0x9A62_8858_1D5D_55D0, 0x44C_9120;
    CREATE_VEHICLE = "VI_CREATE_VEHICLE_ASYNC", 0xE964_9529_58DE_F7B3, 0x4A8_0260;
    SET_CLOCK_TIME = "SET_CLOCK_TIME", 0x04D2_1127_C5AD_3A60, 0x3CD_69A0;
    SET_WEATHER_TYPE = "SET_WEATHER_TYPE", 0x01F6_A4A5_A6E8_B0E5, 0x3E9_20D0;
    REQUEST_COLLISION_AT_COORD = "REQUEST_COLLISION_AT_COORD", 0x9D5F_CC36_F5C8_DF0E, 0x446_9E80;
    SET_MAX_WANTED_LEVEL = "SET_MAX_WANTED_LEVEL", 0x11DC_91E6_D75B_42D3, 0x3E9_0B70;
}

/// PLAYER_PED_ID's handler's first 14 bytes (`push rsi; push rdi; push rbx;
/// sub rsp, 30h; cmp dword [rcx+10h], 0; mov rsi, rcx`), position
/// independent, replaced by the jump to [`player_ped_id`].
const PLAYER_PED_ID_PROLOGUE: [u8; 14] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce,
];

/// Build 1.0.2.1 global frame counter (`u32`) in `.data`, used to short-circuit
/// repeated `PLAYER_PED_ID` calls within the same game frame without invoking
/// SEH-guarded natives.
const FRAME_NUMBER_RVA: usize = 0xa94_37ac;

/// Spawning (1.0.2.1): the strong handle helpers `(holder, object)` and
/// `(holder)`, the vehicle create task type (its record hash), the model
/// key of the Dinka Blista, and how long a create may take.
const PIN: usize = 0x381_A110;
const UNPIN: usize = 0x205_D410;
const VEHICLE_TASK: u64 = 0xB160_382E_3F59_FF92;
const BLISTA: u64 = 0x2C2A_ED8C_DC20_8C27;
const SPAWN_WAIT: Duration = Duration::from_secs(30);

/// The script thread election (frames), as ViceHook's.
const ELECT_FRAMES: i64 = 60;
const LOST_FRAMES: i64 = 90;
/// How high the player is held over a route's start while its ground streams
/// in.
const HOLD_Z: f32 = 300.0;
/// The time constant of the flight's ground-follow smoothing, in seconds.
const GROUND_SMOOTH: f32 = 0.33;
/// From the player's first appearance to the route's start.
const SETTLE: Duration = Duration::from_secs(15);
/// The drive: a waypoint is reached within this many metres; a leg not
/// done in [`LEG_LIMIT`] stops the route, so its figures are not reported
/// as a completed route. The limit is well above the 31-155 s legs seen in
/// the experimental route, so normal traffic does not stop a run.
const REACHED_M: f32 = 40.0;
const LEG_LIMIT: Duration = Duration::from_secs(600);
/// The longest a route's start waits for the ground to stream in.
fn ground_wait() -> Duration {
    Duration::from_secs(bench::route_ground_wait_seconds())
}
/// Interval before stepping `hold_z` lower when cold collision has not loaded.
const HOLD_STEP_INTERVAL: Duration = Duration::from_secs(5);

/// Steps the player's holding height closer to sea level when cold collision
/// has not streamed in yet (`300 -> 150 -> 80 -> 45` m).
fn next_hold_z(hold_z: f32) -> f32 {
    if hold_z > 160.0 {
        150.0
    } else if hold_z > 90.0 {
        80.0
    } else {
        45.0
    }
}

/// Whether a drive leg has run past its limit without reaching its goal.
fn leg_stalled(taken: Duration, dist: f32) -> bool {
    dist >= REACHED_M && taken > LEG_LIMIT
}

static BASE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static TICKING: AtomicBool = AtomicBool::new(false);
/// Setup has begun to change the world (time, weather, invincibility,
/// position); a failure from here on is not a clean free-roam run.
static SETUP_BEGAN: AtomicBool = AtomicBool::new(false);
/// The route ended (stopped after a fault): the hook only passes calls on.
static DONE: AtomicBool = AtomicBool::new(false);
static LAST_FRAME: AtomicI64 = AtomicI64::new(-1);
static LAST_FAST_FRAME: AtomicU32 = AtomicU32::new(u32::MAX);
static STATE: Mutex<Option<Driver>> = Mutex::new(None);
/// Where the last fault caught by the guard was.
static FAULT_AT: AtomicUsize = AtomicUsize::new(0);

/// Clears [`TICKING`] on every exit, including a Rust unwind out of the hook.
struct Ticking;

impl Drop for Ticking {
    fn drop(&mut self) {
        TICKING.store(false, Ordering::Release);
    }
}

// The guard: `victory_route_guard(f, a, b, out)` calls `f(a, b)`, stores its
// rax in `*out` and returns 0; an exception in `f` that nothing below
// handles reaches `victory_route_except`, which unwinds to the landing with
// the exception code in eax (what `__try`/`__except` does in C).
std::arch::global_asm!(
    ".globl victory_route_guard",
    ".globl victory_route_landing",
    ".def victory_route_guard",
    ".scl 2",
    ".type 32",
    ".endef",
    ".seh_proc victory_route_guard",
    "victory_route_guard:",
    "push rbx",
    ".seh_pushreg rbx",
    "sub rsp, 32",
    ".seh_stackalloc 32",
    ".seh_endprologue",
    ".seh_handler victory_route_except, @except",
    "mov rbx, r9",
    "mov rax, rcx",
    "mov rcx, rdx",
    "mov rdx, r8",
    "call rax",
    "mov qword ptr [rbx], rax",
    "xor eax, eax",
    "victory_route_landing:",
    "add rsp, 32",
    "pop rbx",
    "ret",
    ".seh_endproc",
);

unsafe extern "system" {
    fn victory_route_guard(f: usize, a: usize, b: usize, out: *mut u64) -> u32;
    fn victory_route_landing();
}

/// The guard's exception handler (an x64 language handler).
#[unsafe(no_mangle)]
unsafe extern "system" fn victory_route_except(
    record: *mut EXCEPTION_RECORD,
    frame: *mut core::ffi::c_void,
    context: *mut CONTEXT,
    _dispatcher: *mut core::ffi::c_void,
) -> i32 {
    // EXCEPTION_UNWINDING | EXCEPTION_EXIT_UNWIND | EXCEPTION_TARGET_UNWIND
    // | EXCEPTION_COLLIDED_UNWIND: an unwind passing through, not ours to take.
    const UNWIND: u32 = 0x66;
    // SAFETY: the system passes the exception being dispatched.
    let (flags, code, at) = unsafe {
        (
            (*record).ExceptionFlags,
            (*record).ExceptionCode as u32,
            (*record).ExceptionAddress as usize,
        )
    };
    if flags & UNWIND != 0 {
        return 1; // ExceptionContinueSearch
    }
    FAULT_AT.store(at, Ordering::Relaxed);
    // SAFETY: unwinds to the guard's own frame (`frame` is its establisher
    // frame) and resumes at its landing with the code as its result, as
    // `__C_specific_handler` does for `__except`. Does not return.
    unsafe {
        RtlUnwindEx(
            frame,
            victory_route_landing as *const core::ffi::c_void,
            record,
            code as usize as *const core::ffi::c_void,
            context,
            std::ptr::null(),
        );
    }
    1
}

/// A fault in a guarded call: the exception code.
#[derive(Clone, Copy, Debug)]
struct Fault(u32);

/// Calls `f(a, b)` under the guard.
///
/// # Safety
/// `f` is a function taking two integer arguments, callable here.
unsafe fn guarded(f: usize, a: usize, b: usize) -> Result<u64, Fault> {
    let mut out = 0u64;
    // SAFETY: forwarded from the caller; `out` lives across the call.
    match unsafe { victory_route_guard(f, a, b, &mut out) } {
        0 => Ok(out),
        code => Err(Fault(code)),
    }
}

/// What a native handler is given.
#[repr(C)]
struct NativeContext {
    args: *mut u64,
    ret: *mut u64,
    argc: i32,
    retc: i32,
}

/// The id the handler at `at` writes in its cold block, if it has the
/// usual shape.
///
/// # Safety
/// `at` and the 0x50 bytes after it are mapped code in the image of `size`
/// bytes at `base`; its cold block is checked separately before it is read.
unsafe fn handler_id(base: usize, size: usize, at: usize) -> Option<u64> {
    let image_end = base.checked_add(size)?;
    if at < base || at.checked_add(0x50)? > image_end {
        return None;
    }
    // SAFETY: as the caller promises, and checked above.
    let code = unsafe { std::slice::from_raw_parts(at as *const u8, 0x50) };
    let o = code
        .windows(4)
        .position(|w| w == [0x83, 0x79, 0x10, 0x00])?;
    let mut cold = None;
    for k in o + 4..(o + 16).min(code.len() - 6) {
        if code[k] == 0x78 {
            cold = Some(at as isize + k as isize + 2 + code[k + 1] as i8 as isize);
            break;
        }
        if code[k] == 0x0f && code[k + 1] == 0x88 {
            let rel = i32::from_le_bytes([code[k + 2], code[k + 3], code[k + 4], code[k + 5]]);
            cold = Some(at as isize + k as isize + 6 + rel as isize);
            break;
        }
    }
    let cold = cold? as usize;
    if cold < base || cold.checked_add(24)? > image_end {
        return None;
    }
    let mut block = [0u8; 24];
    if !read_bytes(cold as u64, &mut block) {
        return None;
    }
    (0..14)
        .find(|&k| matches!(block[k], 0x48 | 0x49) && (0xb8..=0xbf).contains(&block[k + 1]))
        .map(|k| {
            let mut id = [0u8; 8];
            id.copy_from_slice(&block[k + 2..k + 10]);
            u64::from_le_bytes(id)
        })
}

/// Calls a native: `args` its cells; the first result cells back.
fn call(n: Native, args: &[u64]) -> Result<[u64; 4], RouteError> {
    let base = BASE.load(Ordering::Relaxed);
    let handler = if n.id == PLAYER_PED_ID.id {
        TRAMPOLINE.load(Ordering::Relaxed)
    } else {
        base + n.rva
    };
    let mut cells = [0u64; 32];
    cells[..args.len()].copy_from_slice(args);
    let mut ret = [0u64; 16];
    let mut ctx = NativeContext {
        args: cells.as_mut_ptr(),
        ret: ret.as_mut_ptr(),
        argc: args.len() as i32,
        retc: 4,
    };
    // SAFETY: a handler checked at start to be this native's; the context
    // and its cells live across the call.
    unsafe { guarded(handler, &mut ctx as *mut NativeContext as usize, 0) }
        .map_err(|f| RouteError::Fault(n.name, f))?;
    Ok([ret[0], ret[1], ret[2], ret[3]])
}

/// Why a route stops.
#[derive(Debug)]
enum RouteError {
    Fault(&'static str, Fault),
    Failed(String),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::Fault(name, Fault(code)) => write!(
                f,
                "{name} faulted (exception {code:#010x} at {:#x})",
                FAULT_AT.load(Ordering::Relaxed)
            ),
            RouteError::Failed(why) => f.write_str(why),
        }
    }
}

type Step<T> = Result<T, RouteError>;

/// A script entity reference (two cells); all zero is none.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Entity([u64; 2]);

impl Entity {
    fn valid(self) -> bool {
        self.0 != [0, 0]
    }
}

fn f(v: f32) -> u64 {
    u64::from(v.to_bits())
}

fn int(v: i32) -> u64 {
    u64::from(v as u32)
}

fn flag(v: bool) -> u64 {
    u64::from(v)
}

/// A vector: x and y in the first cell, z in the second.
fn vector(x: f32, y: f32, z: f32) -> [u64; 2] {
    [f(x) | f(y) << 32, f(z)]
}

fn cells_of(parts: &[&[u64]]) -> Vec<u64> {
    parts.concat()
}

/// The game's one-at-a-time hash of a lower-case name.
const fn joaat(name: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < name.len() {
        h = h.wrapping_add(name[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

fn player() -> Step<Entity> {
    let r = call(PLAYER_PED_ID, &[])?;
    Ok(Entity([r[0], r[1]]))
}

fn coords(e: Entity) -> Step<(f32, f32, f32)> {
    let r = call(GET_ENTITY_COORDS, &[e.0[0], e.0[1], 0])?;
    Ok((
        f32::from_bits(r[0] as u32),
        f32::from_bits((r[0] >> 32) as u32),
        f32::from_bits(r[1] as u32),
    ))
}

/// The ground's height under (x, y), once it has streamed in.
fn ground_z(x: f32, y: f32) -> Step<Option<f32>> {
    let mut z = 0f32;
    let mut normal = [0f32; 4];
    let v = vector(x, y, 1000.0);
    // The native writes through plain pointers (float*, vector*).
    let r = call(
        GET_GROUND_Z,
        &[
            v[0],
            v[1],
            &mut z as *mut f32 as u64,
            normal.as_mut_ptr() as u64,
        ],
    )?;
    Ok((r[0] & 0xff != 0).then_some(z))
}

fn set_invincible(e: Entity) -> Step<()> {
    call(SET_ENTITY_INVINCIBLE, &[e.0[0], e.0[1], flag(true)]).map(drop)
}

fn freeze(e: Entity, on: bool) -> Step<()> {
    call(FREEZE_ENTITY_POSITION, &[e.0[0], e.0[1], flag(on)]).map(drop)
}

fn teleport(e: Entity, x: f32, y: f32, z: f32) -> Step<()> {
    let v = vector(x, y, z);
    // The no-offset form is the one the flight moves with; `SET_ENTITY_COORDS`
    // left the player at its spawn point in the drive's start.
    call(
        SET_ENTITY_COORDS_NO_OFFSET,
        &cells_of(&[&e.0, &v, &[0, 0, 0, f(0.0)]]),
    )
    .map(drop)
}

fn vehicle_of(ped: Entity) -> Step<Entity> {
    let r = call(GET_VEHICLE_PED_IS_USING, &[ped.0[0], ped.0[1], 0])?;
    Ok(Entity([r[0], r[1]]))
}

fn seat(ped: Entity, vehicle: Entity) -> Step<()> {
    call(
        SET_PED_INTO_VEHICLE,
        &[ped.0[0], ped.0[1], vehicle.0[0], vehicle.0[1], int(-1)],
    )
    .map(drop)
}

/// Noon and clear (`sunny`) weather held, for consistent lighting across runs.
/// `PAUSE_CLOCK` is deliberately avoided: it can hang the title.
fn fix_time_and_weather() -> Step<()> {
    call(SET_CLOCK_TIME, &[int(12), int(0), int(0), flag(false)])?;
    // instant, and held until CLEAR_WEATHER_TYPE_PERSIST
    call(
        SET_WEATHER_TYPE,
        &[
            u64::from(joaat(b"sunny")),
            flag(true),
            flag(true),
            flag(false),
            f(0.0),
            flag(false),
            flag(false),
        ],
    )?;
    // No police: a chase (the flight and the spawned car can draw one) would
    // make every run different.
    call(SET_MAX_WANTED_LEVEL, &[int(0)])?;
    tracing::info!("bench route: time 12:00, weather sunny (held), no wanted level");
    Ok(())
}

// ---------------------------------------------------------------------------
// Spawning
// ---------------------------------------------------------------------------

/// Whether `len` bytes at `at` are committed, readable memory.
fn readable(at: u64, len: usize) -> bool {
    if at < 0x10000 || at.checked_add(len as u64).is_none() {
        return false;
    }
    let mut page = at & !0xfff;
    while page < at + len as u64 {
        // SAFETY: a plain struct, all zero is valid.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query about an address; `info` is ours.
        let got = unsafe {
            VirtualQuery(
                page as *const _,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0
            || info.State != MEM_COMMIT
            || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0
            || info.Protect & 0xee == 0
        {
            return false;
        }
        page += 0x1000;
    }
    true
}

/// A value of the game's memory, if readable.
fn read<T: Copy>(at: u64) -> Option<T> {
    // SAFETY: committed and readable (checked just before).
    readable(at, size_of::<T>()).then(|| unsafe { (at as *const T).read_unaligned() })
}

fn read_bytes(at: u64, out: &mut [u8]) -> bool {
    if !readable(at, out.len()) {
        return false;
    }
    // SAFETY: committed and readable (checked just before).
    unsafe { std::ptr::copy_nonoverlapping(at as *const u8, out.as_mut_ptr(), out.len()) };
    true
}

/// The game's TLS slot holding its per-thread block (found on a script
/// thread; -1 before).
static TLS_SLOT: AtomicI64 = AtomicI64::new(-1);

fn tls_array() -> u64 {
    let array: u64;
    // SAFETY: reads this thread's TLS array pointer from its TEB.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly)) };
    array
}

/// The game's TLS block of this thread: the slot whose block holds, at
/// +0x1478, a script context with its vtable in the game image (and one at
/// +0x1470), as ViceHook finds it.
fn game_block() -> Option<u64> {
    let array = tls_array();
    let slot = TLS_SLOT.load(Ordering::Relaxed);
    if slot >= 0 {
        return read::<u64>(array + slot as u64 * 8).filter(|b| *b != 0);
    }
    let base = BASE.load(Ordering::Relaxed) as u64;
    let size = image_size(base as usize)? as u64;
    for slot in 0..64u64 {
        let Some(block) = read::<u64>(array + slot * 8).filter(|b| *b != 0) else {
            continue;
        };
        let context = read::<u64>(block + 0x1478).filter(|c| *c != 0);
        let vtable = context.and_then(read::<u64>);
        let other = read::<u64>(block + 0x1470).filter(|c| *c != 0);
        if vtable.is_some_and(|v| v >= base && v < base + size) && other.is_some() {
            TLS_SLOT.store(slot as i64, Ordering::Relaxed);
            tracing::info!(slot, "bench route: the game's TLS block found");
            return Some(block);
        }
    }
    None
}

/// The calling script program: `[block + 0x1478]->vtbl[4]()`.
fn current_program() -> Step<u64> {
    let fail = || RouteError::Failed("no script program on this thread".into());
    let block = game_block().ok_or_else(fail)?;
    let context = read::<u64>(block + 0x1478)
        .filter(|c| *c != 0)
        .ok_or_else(fail)?;
    let get = read::<u64>(context)
        .and_then(|vt| read::<u64>(vt + 4 * 8))
        .ok_or_else(fail)?;
    // SAFETY: the context's own method, called with it, as the game's task
    // builder does.
    unsafe { guarded(get as usize, context as usize, 0) }
        .map_err(|f| RouteError::Fault("the script context", f))
}

/// The calling program's token for a task type: its type ranges are 24-byte
/// entries {module, ?, first token, end} at program +0x148 (count at
/// +0x144); a module's 136-byte type records are at [module + 0x30], the
/// type's hash at +0x10 of each.
fn token_for(type_hash: u64) -> Step<u32> {
    let program = current_program()?;
    let none = || RouteError::Failed("no vehicle task type in this script program".into());
    let table = read::<u64>(program + 0x148).ok_or_else(none)?;
    let count = read::<u32>(program + 0x144).ok_or_else(none)?;
    let mut records = vec![0u8; 136 * 4096];
    for i in 0..count.min(64) {
        let entry = table + u64::from(i) * 24;
        let (Some(module), Some(first), Some(end)) = (
            read::<u64>(entry),
            read::<u32>(entry + 16),
            read::<u32>(entry + 20),
        ) else {
            continue;
        };
        let Some(recs) = read::<u64>(module + 0x30) else {
            continue;
        };
        let mut at = first;
        while at < end {
            let n = (end - at).min(4096);
            let buf = &mut records[..n as usize * 136];
            if !read_bytes(recs + u64::from(at - first) * 136, buf) {
                break;
            }
            if let Some(k) = buf
                .chunks_exact(136)
                .position(|r| r[0x10..0x18] == type_hash.to_le_bytes())
            {
                return Ok(at + k as u32);
            }
            at += n;
        }
    }
    Err(none())
}

/// Where a strong handle points now (the GC moves objects): [block +
/// 0x1470] -> [+0x1610] + slot * [+0x161C], each slot `object | 1 << 56`.
fn resolve_strong(handle: u32) -> Option<u64> {
    let context = read::<u64>(game_block()? + 0x1470)?;
    let slots = read::<u64>(context + 0x1610)?;
    let stride = read::<u32>(context + 0x161c)?;
    let v = read::<u64>(slots + u64::from((handle >> 4) & 0xff_ffff) * u64::from(stride))?;
    Some(v & 0x00ff_ffff_ffff_ffff)
}

/// A vehicle being made: the create task, held strongly.
struct Spawning {
    /// The strong handle, if it is still ours to release.
    holder: Option<Box<[u64; 4]>>,
    since: Instant,
    /// The strong handle was released (or the task never got one).
    released: bool,
}

impl Drop for Spawning {
    fn drop(&mut self) {
        if !self.released {
            // A task still running stays held: releasing it corrupts the
            // heap, and the helper may still refer to the holder, so keep
            // both alive (a small leak) rather than free the box.
            if let Some(holder) = self.holder.take() {
                std::mem::forget(holder);
            }
        }
    }
}

/// Starts making a Blista at (x, y, z) facing `heading`.
fn spawn_blista(x: f32, y: f32, z: f32, heading: f32) -> Step<Spawning> {
    let token = token_for(VEHICLE_TASK)?;
    // The 96-byte block as the game's own calls fill it: model at +0x00, no
    // setup (-1) at +0x1C, position at +0x20, heading at +0x30, flags
    // 0x10100 at +0x38, -1.0f at +0x54; then the cancel token (0) and the
    // type token.
    let p = vector(x, y, z);
    let mut cells = [0u64; 14];
    cells[0] = BLISTA;
    cells[3] = 0xffff_ffff << 32;
    cells[4] = p[0];
    cells[5] = p[1];
    cells[6] = f(heading);
    cells[7] = 0x10100;
    cells[10] = 0xbf80_0000_0000_0000;
    cells[13] = u64::from(token);
    let task = call(CREATE_VEHICLE, &cells)?[0];
    let mut holder = Box::new([0u64; 4]);
    let base = BASE.load(Ordering::Relaxed);
    if !readable(task, 0x40) {
        return Err(RouteError::Failed(
            "the vehicle create native gave no task".into(),
        ));
    }
    // SAFETY: the game's strong-handle helper, with a holder of ours and
    // the task the create native returned.
    if let Err(f) = unsafe { guarded(base + PIN, holder.as_mut_ptr() as usize, task as usize) } {
        // The helper may have written a handle before it faulted; keep the
        // holder alive rather than free memory the game might still mean.
        std::mem::forget(holder);
        return Err(RouteError::Fault("holding the create task", f));
    }
    if holder[0] as u32 == 0 {
        return Err(RouteError::Failed(
            "the vehicle create task could not be held".into(),
        ));
    }
    Ok(Spawning {
        holder: Some(holder),
        since: Instant::now(),
        released: false,
    })
}

impl Spawning {
    /// The vehicle, once made. Task layout: status byte +0x12 (5 done),
    /// +0x20 error (0 when none), +0x28 the entity reference.
    fn poll(&mut self) -> Step<Option<Entity>> {
        let mut q = [0u64; 8];
        let done = self
            .holder
            .as_ref()
            .and_then(|holder| resolve_strong(holder[0] as u32))
            .is_some_and(|at| {
                // SAFETY: plain bytes; the array is ours.
                let bytes =
                    unsafe { std::slice::from_raw_parts_mut(q.as_mut_ptr().cast::<u8>(), 64) };
                read_bytes(at, bytes) && (q[2] >> 16) & 0xff == 5
            });
        if !done {
            if self.since.elapsed() > SPAWN_WAIT {
                return Err(RouteError::Failed(format!(
                    "the vehicle was not made in {} s",
                    SPAWN_WAIT.as_secs()
                )));
            }
            return Ok(None);
        }
        let base = BASE.load(Ordering::Relaxed);
        let Some(holder) = self.holder.as_mut() else {
            return Err(RouteError::Failed(
                "the vehicle create task lost its holder".into(),
            ));
        };
        // SAFETY: the game's release helper, with our holder; only once the
        // task is done (an early release corrupted the heap).
        unsafe { guarded(base + UNPIN, holder.as_mut_ptr() as usize, 0) }
            .map_err(|f| RouteError::Fault("releasing the create task", f))?;
        self.released = true;
        if q[4] != 0 {
            return Err(RouteError::Failed("the game refused the vehicle".into()));
        }
        let vehicle = Entity([q[5], q[6]]);
        if !vehicle.valid() {
            return Err(RouteError::Failed("the vehicle create gave none".into()));
        }
        Ok(Some(vehicle))
    }
}

// ---------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------

enum Phase {
    /// Until the player is in the world.
    WaitPlayer,
    /// The settling time after it.
    Settle(Instant),
    /// The route's first steps.
    Setup,
    /// downtown: the player held at the corner until the ground loads
    /// (`(since, last_step, hold_z)`).
    FlyGround(Instant, Instant, f32),
    /// downtown: the Blista being made at the corner.
    FlySpawn(Spawning),
    Fly(Flight),
    /// drive: the player held high over the start until the ground loads
    /// (`(since, last_step, hold_z)`).
    DriveGround(Instant, Instant, f32),
    /// drive: the Blista being made at the start (at the ground height given).
    DriveSpawn(Spawning, f32),
    Drive(Drive),
    Stopped,
}

struct Flight {
    mover: Entity,
    start: Instant,
    /// The last frame's time, for time-based ground smoothing.
    last: Instant,
    /// The smoothed ground height (none until first found).
    ground: Option<f32>,
    laps: u32,
}

struct Drive {
    car: Entity,
    model: u32,
    /// The ground height at the start, for the waypoints' height.
    ground: f32,
    /// The waypoint driven to.
    goal: usize,
    legs: u32,
    tasked: bool,
    leg_start: Instant,
    logged: Instant,
    reseats: u32,
    last_reseat: Option<Instant>,
}

struct Driver {
    route: Route,
    phase: Phase,
    /// The elected game script thread, and the frame it was last seen.
    chosen: Option<(i64, i64)>,
    election: Option<(i64, Vec<(i64, i64, i64)>)>,
    /// Cached `token_for(VEHICLE_TASK)` eligibility per script thread id.
    qualified: HashMap<i64, bool>,
    /// The route has started (the vehicle is ready and the route clock is on).
    started: bool,
    /// The elected thread ended after the route started.
    thread_lost: bool,
}

impl Driver {
    fn new(route: Route) -> Driver {
        Driver {
            route,
            phase: Phase::WaitPlayer,
            chosen: None,
            election: None,
            qualified: HashMap::new(),
            started: false,
            thread_lost: false,
        }
    }

    /// Whether `thread` is the one to step in, at `frame` (ViceHook's
    /// election: the eligible thread calling on the most of 60 frames).
    fn elected(&mut self, frame: i64, thread: i64, eligible: bool) -> bool {
        if let Some((id, seen)) = self.chosen {
            if thread == id {
                self.chosen = Some((id, frame));
                return true;
            }
            if frame - seen < LOST_FRAMES {
                return false;
            }
            if self.started || SETUP_BEGAN.load(Ordering::Relaxed) {
                self.thread_lost = true;
                return false;
            }
            tracing::info!(
                thread = id,
                "bench route: the game script thread stopped; electing another"
            );
            self.chosen = None;
        }
        if !eligible {
            return false;
        }
        let (start, seen) = self.election.get_or_insert_with(|| (frame, Vec::new()));
        match seen.iter_mut().find(|s| s.0 == thread) {
            Some(s) if s.2 != frame => {
                s.1 += 1;
                s.2 = frame;
            }
            Some(_) => {}
            None => seen.push((thread, 1, frame)),
        }
        if frame - *start < ELECT_FRAMES {
            return false;
        }
        let best = seen
            .iter()
            .max_by(|x, y| x.1.cmp(&y.1).then(y.0.cmp(&x.0)))
            .map(|s| (s.0, s.1));
        let span = frame - *start;
        let threads = seen.len();
        self.election = None;
        let Some((id, frames)) = best else {
            return false;
        };
        self.chosen = Some((id, frame));
        tracing::info!(
            thread = id,
            frames,
            of = span,
            threads,
            "bench route: runs in this game script thread"
        );
        id == thread
    }

    fn step(&mut self) -> Step<()> {
        let phase = std::mem::replace(&mut self.phase, Phase::Stopped);
        self.phase = match phase {
            Phase::WaitPlayer => {
                if player()?.valid() {
                    tracing::info!(
                        route = self.route.name(),
                        "bench route: the player is in the world; setup starts in {} s",
                        SETTLE.as_secs()
                    );
                    Phase::Settle(Instant::now())
                } else {
                    Phase::WaitPlayer
                }
            }
            Phase::Settle(since) if since.elapsed() < SETTLE => Phase::Settle(since),
            Phase::Settle(_) => Phase::Setup,
            Phase::Setup => self.setup()?,
            Phase::FlyGround(since, mut stepped, mut hold_z) => {
                let (x, y) = bench::DOWNTOWN_CORNER;
                let probe_z = (hold_z - 100.0).max(bench::DOWNTOWN_GROUND);
                let v = vector(x, y, probe_z);
                call(REQUEST_COLLISION_AT_COORD, &[v[0], v[1]])?;
                match ground_z(x, y)? {
                    Some(z) => {
                        tracing::info!(
                            "bench route: downtown: ground loaded at ({x:.0}, {y:.0}, z={z:.1}) from hold_z={hold_z:.0} after {:.1} s",
                            since.elapsed().as_secs_f32()
                        );
                        // The player beside the corner, the car on it.
                        let me = player()?;
                        teleport(me, x + 3.0, y, z + 1.0)?;
                        freeze(me, false)?;
                        Phase::FlySpawn(spawn_blista(x, y, z + 0.5, 0.0)?)
                    }
                    None if since.elapsed() > ground_wait() => {
                        let pos = coords(player()?).ok();
                        return Err(RouteError::Failed(format!(
                            "the ground at the corner did not load in {} s (hold_z={hold_z:.0}, player={pos:?})",
                            ground_wait().as_secs()
                        )));
                    }
                    None => {
                        if stepped.elapsed() >= HOLD_STEP_INTERVAL {
                            let me = player()?;
                            let pos = coords(me).ok();
                            let next_z = next_hold_z(hold_z);
                            tracing::info!(
                                "bench route: downtown: ground not yet loaded after {:.0} s (player={pos:?}); lowering hold_z {hold_z:.0} -> {next_z:.0}",
                                since.elapsed().as_secs_f32()
                            );
                            if (next_z - hold_z).abs() > 1.0 {
                                hold_z = next_z;
                                freeze(me, true)?;
                                teleport(me, x, y, hold_z)?;
                            }
                            stepped = Instant::now();
                        }
                        Phase::FlyGround(since, stepped, hold_z)
                    }
                }
            }
            Phase::FlySpawn(mut spawning) => {
                let me = player()?;
                match spawning.poll()? {
                    None => Phase::FlySpawn(spawning),
                    Some(car) => {
                        seat(me, car)?;
                        let flight = start_flight(car)?;
                        self.started = true;
                        Phase::Fly(flight)
                    }
                }
            }
            Phase::Fly(mut flight) => {
                flight.step()?;
                Phase::Fly(flight)
            }
            Phase::DriveGround(since, mut stepped, mut hold_z) => {
                let (x, y) = bench::DRIVE_WAYPOINTS[0];
                let probe_z = (hold_z - 100.0).max(bench::DOWNTOWN_GROUND);
                let v = vector(x, y, probe_z);
                call(REQUEST_COLLISION_AT_COORD, &[v[0], v[1]])?;
                match ground_z(x, y)? {
                    Some(z) => {
                        tracing::info!(
                            "bench route: drive: ground loaded at ({x:.0}, {y:.0}, z={z:.1}) from hold_z={hold_z:.0} after {:.1} s",
                            since.elapsed().as_secs_f32()
                        );
                        // The player beside the start, the car on it.
                        let me = player()?;
                        teleport(me, x + 3.0, y, z + 1.0)?;
                        freeze(me, false)?;
                        let (nx, ny) = bench::DRIVE_WAYPOINTS[1];
                        let heading = bench::heading((x, y), (nx, ny));
                        Phase::DriveSpawn(spawn_blista(x, y, z + 0.5, heading)?, z)
                    }
                    None if since.elapsed() > ground_wait() => {
                        let pos = coords(player()?).ok();
                        return Err(RouteError::Failed(format!(
                            "the ground at the start did not load in {} s (hold_z={hold_z:.0}, player={pos:?})",
                            ground_wait().as_secs()
                        )));
                    }
                    None => {
                        if stepped.elapsed() >= HOLD_STEP_INTERVAL {
                            let me = player()?;
                            let pos = coords(me).ok();
                            let next_z = next_hold_z(hold_z);
                            tracing::info!(
                                "bench route: drive: ground not yet loaded after {:.0} s (player={pos:?}); lowering hold_z {hold_z:.0} -> {next_z:.0}",
                                since.elapsed().as_secs_f32()
                            );
                            if (next_z - hold_z).abs() > 1.0 {
                                hold_z = next_z;
                                freeze(me, true)?;
                                teleport(me, x, y, hold_z)?;
                            }
                            stepped = Instant::now();
                        }
                        Phase::DriveGround(since, stepped, hold_z)
                    }
                }
            }
            Phase::DriveSpawn(mut spawning, ground) => match spawning.poll()? {
                None => Phase::DriveSpawn(spawning, ground),
                Some(car) => {
                    let me = player()?;
                    seat(me, car)?;
                    set_invincible(car)?;
                    let model = call(GET_ENTITY_MODEL, &[car.0[0], car.0[1]])?[0] as u32;
                    let (x, y) = bench::DRIVE_WAYPOINTS[0];
                    tracing::info!(
                        "bench route: drive: start at ({x:.0}, {y:.0}), a loop of {} waypoints, the game's AI driving with traffic",
                        bench::DRIVE_WAYPOINTS.len()
                    );
                    if !bench::try_start_route() {
                        return Err(RouteError::Failed(
                            "the benchmark route state changed before start".into(),
                        ));
                    }
                    self.started = true;
                    let now = Instant::now();
                    Phase::Drive(Drive {
                        car,
                        model,
                        ground,
                        goal: 1,
                        legs: 0,
                        tasked: false,
                        leg_start: now,
                        logged: now,
                        reseats: 0,
                        last_reseat: Some(now),
                    })
                }
            },
            Phase::Drive(mut drive) => {
                drive.step()?;
                Phase::Drive(drive)
            }
            Phase::Stopped => Phase::Stopped,
        };
        Ok(())
    }

    fn setup(&mut self) -> Step<Phase> {
        if bench::route_state() != RouteState::Pending {
            return Err(RouteError::Failed(
                "the benchmark route state changed before setup".into(),
            ));
        }
        SETUP_BEGAN.store(true, Ordering::Relaxed);
        fix_time_and_weather()?;
        let me = player()?;
        set_invincible(me)?;
        Ok(match self.route {
            Route::Downtown => {
                let (x, y) = bench::DOWNTOWN_CORNER;
                let before = coords(me).ok();
                // Held at the corner while the area streams in; the collision
                // is asked for each frame until the ground is found.
                freeze(me, true)?;
                teleport(me, x, y, HOLD_Z)?;
                let after = coords(me).ok();
                tracing::info!(
                    "bench route: downtown: waiting for the ground at ({x:.0}, {y:.0}) to load (before={before:?}, after={after:?})"
                );
                let now = Instant::now();
                Phase::FlyGround(now, now, HOLD_Z)
            }
            Route::Drive => {
                let (x, y) = bench::DRIVE_WAYPOINTS[0];
                let before = coords(me).ok();
                // Held over the start while the area streams in (from 800 m
                // up its collision never loaded); the collision is asked for
                // each frame until the ground is found.
                freeze(me, true)?;
                teleport(me, x, y, HOLD_Z)?;
                let after = coords(me).ok();
                tracing::info!(
                    "bench route: drive: waiting for the ground at ({x:.0}, {y:.0}) to load (before={before:?}, after={after:?})"
                );
                let now = Instant::now();
                Phase::DriveGround(now, now, HOLD_Z)
            }
        })
    }
}

/// The downtown flight's start: `mover` made invincible, without collision
/// and frozen in place; then moved each frame.
fn start_flight(mover: Entity) -> Step<Flight> {
    set_invincible(mover)?;
    call(
        SET_ENTITY_COLLISION,
        &[
            mover.0[0],
            mover.0[1],
            flag(false),
            flag(false),
            flag(false),
        ],
    )?;
    freeze(mover, true)?;
    if !bench::try_start_route() {
        return Err(RouteError::Failed(
            "the benchmark route state changed before start".into(),
        ));
    }
    let (x, y) = bench::DOWNTOWN_CORNER;
    tracing::info!(
        "bench route: downtown: start (corner {x:.0} {y:.0}, {:.0} m square, {:.0} m up, {:.0} m/s)",
        bench::DOWNTOWN_SIDE,
        bench::DOWNTOWN_UP,
        bench::DOWNTOWN_SPEED
    );
    let now = Instant::now();
    Ok(Flight {
        mover,
        start: now,
        last: now,
        ground: None,
        laps: 0,
    })
}

impl Flight {
    /// One frame of the flight, as ViceMenu's `flybench`.
    fn step(&mut self) -> Step<()> {
        let now = Instant::now();
        let t = self.start.elapsed().as_secs_f32();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let ((x, y), heading, laps) = bench::downtown_at(t);
        // Follow the ground, smoothed over time; the last height where it
        // has not streamed in yet.
        if let Some(g) = ground_z(x, y)? {
            let alpha = 1.0 - (-dt / GROUND_SMOOTH).exp();
            self.ground = Some(self.ground.map_or(g, |h| h + (g - h) * alpha));
        }
        let z = bench::downtown_height(self.ground);
        let p = vector(x, y, z);
        let e = self.mover;
        call(
            SET_ENTITY_COORDS_NO_OFFSET,
            &cells_of(&[&e.0, &p, &[0, 0, 0, f(0.0)]]),
        )?;
        call(SET_ENTITY_HEADING, &[e.0[0], e.0[1], f(heading)])?;
        call(SET_CAM_RELATIVE, &[f(bench::downtown_sweep(t)), f(-0.15)])?;
        if laps != self.laps {
            self.laps = laps;
            tracing::info!("bench route: downtown: lap {laps} at {t:.0} s");
        }
        Ok(())
    }
}

impl Drive {
    /// One frame of the drive, as ViceMenu's `stresstest`.
    fn step(&mut self) -> Step<()> {
        let now = Instant::now();
        let me = player()?;
        // The car the player is in (references to it need not compare
        // equal to the one the create gave).
        let car = vehicle_of(me)?;
        if !car.valid() {
            // (Also the first frames after being seated.)
            if self
                .last_reseat
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2))
            {
                return Ok(());
            }
            let exists = call(DOES_ENTITY_EXIST, &[self.car.0[0], self.car.0[1]])?[0] & 0xff != 0;
            if !exists || self.reseats >= 10 {
                return Err(RouteError::Failed(
                    "the player is out of the route's car and cannot be put back".into(),
                ));
            }
            self.reseats += 1;
            self.last_reseat = Some(now);
            tracing::warn!(
                times = self.reseats,
                "bench route: drive: the player left the car; seated again"
            );
            seat(me, self.car)?;
            self.tasked = false;
            return Ok(());
        }
        let (gx, gy) = bench::DRIVE_WAYPOINTS[self.goal];
        if !self.tasked {
            set_invincible(car)?;
            call(SET_DRIVER_ABILITY, &[me.0[0], me.0[1], f(1.0)])?;
            // The waypoints are near the start's height (as `stresstest`
            // gives its own).
            let goal = vector(gx, gy, self.ground);
            call(
                TASK_VEHICLE_DRIVE_TO_COORD,
                &cells_of(&[
                    &me.0,
                    &car.0,
                    &goal,
                    &[
                        f(30.0),
                        int(1),
                        u64::from(self.model),
                        int(1_074_528_293),
                        f(25.0),
                        f(-1.0),
                    ],
                ]),
            )?;
            self.tasked = true;
        }
        let (x, y, _) = coords(car)?;
        let dist = ((x - gx).powi(2) + (y - gy).powi(2)).sqrt();
        let taken = now.duration_since(self.leg_start);
        if dist < REACHED_M {
            tracing::info!(
                "bench route: drive: leg {} to ({gx:.0}, {gy:.0}) reached in {:.0} s",
                self.legs,
                taken.as_secs_f32()
            );
            self.legs += 1;
            self.goal = (self.goal + 1) % bench::DRIVE_WAYPOINTS.len();
            if self
                .legs
                .is_multiple_of(bench::DRIVE_WAYPOINTS.len() as u32)
            {
                tracing::info!(
                    "bench route: drive: lap {} done",
                    self.legs / bench::DRIVE_WAYPOINTS.len() as u32
                );
            }
            self.leg_start = now;
            self.tasked = false;
        } else if leg_stalled(taken, dist) {
            return Err(RouteError::Failed(format!(
                "the drive's leg {} to ({gx:.0}, {gy:.0}) was not reached in {} s",
                self.legs,
                LEG_LIMIT.as_secs()
            )));
        }
        if now.duration_since(self.logged) > Duration::from_secs(30) {
            let speed = f32::from_bits(call(GET_ENTITY_SPEED, &[car.0[0], car.0[1]])?[0] as u32);
            tracing::info!(
                "bench route: drive: leg {}, {dist:.0} m to go, {:.0} km/h at ({x:.0}, {y:.0})",
                self.legs,
                speed * 3.6
            );
            self.logged = now;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------

fn int_result(n: Native) -> Step<i64> {
    Ok(i64::from(call(n, &[])?[0] as u32 as i32))
}

fn fast_frame_number() -> Option<u32> {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    let size = image_size(base)?;
    if FRAME_NUMBER_RVA + 4 > size {
        return None;
    }
    // SAFETY: `base + FRAME_NUMBER_RVA` lies inside the mapped 1.0.2.1 `.data` section.
    Some(unsafe { ((base + FRAME_NUMBER_RVA) as *const u32).read_volatile() })
}

/// Once per game frame, in the elected script thread: one step of the route.
///
/// Short-circuits repeated `PLAYER_PED_ID` calls within the same game frame via
/// the title's `.data` frame counter once a thread has stepped for that frame.
fn tick() {
    let fast_frame = fast_frame_number();
    if let Some(ff) = fast_frame
        && ff != 0
        && ff == LAST_FAST_FRAME.load(Ordering::Relaxed)
    {
        return;
    }
    let frame = match int_result(GET_FRAME_COUNT) {
        Ok(f) => f,
        Err(e) => return stop(&e),
    };
    if frame == LAST_FRAME.load(Ordering::Relaxed) {
        if let Some(ff) = fast_frame
            && ff != 0
        {
            LAST_FAST_FRAME.store(ff, Ordering::Relaxed);
        }
        return;
    }
    let thread = match int_result(GET_ID_OF_THIS_THREAD) {
        Ok(t) if t > 0 => t,
        Ok(_) => return,
        Err(e) => return stop(&e),
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(driver) = state.as_mut() else {
        return;
    };
    let eligible = if driver.chosen.is_some_and(|(id, _)| id == thread) {
        true
    } else if let Some(&ok) = driver.qualified.get(&thread) {
        ok
    } else if driver.chosen.is_some() || driver.qualified.len() >= 256 {
        false
    } else {
        let ok = token_for(VEHICLE_TASK).is_ok();
        driver.qualified.insert(thread, ok);
        ok
    };
    let elected = driver.elected(frame, thread, eligible);
    if driver.thread_lost {
        driver.phase = Phase::Stopped;
        drop(state);
        stop(&RouteError::Failed(
            "the game script thread ended after the route started".into(),
        ));
        return;
    }
    if !elected {
        return;
    }
    LAST_FRAME.store(frame, Ordering::Relaxed);
    if let Some(ff) = fast_frame
        && ff != 0
    {
        LAST_FAST_FRAME.store(ff, Ordering::Relaxed);
    }
    if let Err(e) = driver.step() {
        driver.phase = Phase::Stopped;
        drop(state);
        stop(&e);
    }
}

/// Ends the route after `e`: a run that had started keeps its route label
/// and records a stop; a run that had not started is a failed route and the
/// benchmark continues as a normal one.
fn stop(e: &RouteError) {
    if !DONE.swap(true, Ordering::Relaxed) {
        tracing::warn!("bench route: stopped: {e}");
        let setup = SETUP_BEGAN.load(Ordering::Relaxed);
        match bench::route_state() {
            RouteState::Running => bench::set_route_state(RouteState::Stopped),
            RouteState::Pending | RouteState::Failed if setup => {
                bench::set_route_state(RouteState::FailedAfterSetup)
            }
            RouteState::Pending | RouteState::Failed => bench::set_route_state(RouteState::Failed),
            RouteState::FailedAfterSetup | RouteState::Stopped => {}
        }
        // Best effort: put the player back under the game's control after any
        // stop once setup began. It may still be in the route's car, or have
        // been left in the air; the route may also have stopped on a fault.
        if setup {
            release_player();
        }
    }
}

/// Undoes the player's freeze and collision changes, ignoring errors: the
/// route may already be in a bad state. The route's mover or car is not
/// restored here.
fn release_player() {
    let Ok(me) = player() else {
        return;
    };
    if !me.valid() {
        return;
    }
    let _ = call(
        SET_ENTITY_COLLISION,
        &[me.0[0], me.0[1], flag(true), flag(true), flag(true)],
    );
    let _ = freeze(me, false);
}

/// In front of PLAYER_PED_ID's handler.
unsafe extern "system" fn player_ped_id(ctx: *mut NativeContext) {
    // SAFETY: the game passes its native context.
    let query = unsafe { (*ctx).argc } < 0;
    if !query
        && !DONE.load(Ordering::Relaxed)
        && TICKING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    {
        let _ticking = Ticking;
        if std::panic::catch_unwind(tick).is_err() {
            stop(&RouteError::Failed("a step panicked".into()));
        }
    }
    let original = TRAMPOLINE.load(Ordering::Relaxed);
    // SAFETY: the trampoline runs the handler's displaced head, then the
    // rest of it, with the game's context.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut NativeContext)>(original)(ctx)
    };
}

fn image_size(base: usize) -> Option<usize> {
    static SIZE: OnceLock<usize> = OnceLock::new();
    if let Some(s) = SIZE.get() {
        return Some(*s);
    }
    let pe = base as u64 + u64::from(read::<u32>(base as u64 + 0x3c)?);
    let size = read::<u32>(pe + 24 + 56)? as usize;
    Some(*SIZE.get_or_init(|| size))
}

/// Hooks PLAYER_PED_ID's handler when `VICTORY_BENCH_ROUTE` names a route.
/// On another game build, or with a handler not as expected, the route is
/// left off (a benchmark run then goes on without it).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs
/// yet.
pub unsafe fn apply_asked(base: usize, size: usize) {
    let Some(asked) = std::env::var("VICTORY_BENCH_ROUTE")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return;
    };
    let give_up = |why: &str| {
        tracing::warn!(route = %asked, "bench route: off: {why}");
        bench::set_route_state(RouteState::Failed);
    };
    let Some(route) = bench::route() else {
        return give_up("not a route (downtown or drive)");
    };
    // The PE header's timestamp.
    let stamp = (|| {
        let pe = base as u64 + u64::from(read::<u32>(base as u64 + 0x3c)?);
        read::<u32>(pe + 8)
    })();
    if stamp != Some(BUILD) {
        return give_up("the routes know game build 1.0.2.1 only");
    }
    for n in ALL {
        if n.rva + 0x100 > size {
            return give_up("a native handler is outside the image");
        }
        // SAFETY: inside the mapped image (checked above); handler_id checks
        // the cold block it follows is inside the image too.
        let id = unsafe { handler_id(base, size, base + n.rva) };
        if id != Some(n.id) {
            return give_up(&format!("{} is not where 1.0.2.1 has it", n.name));
        }
    }
    let at = base + PLAYER_PED_ID.rva;
    // SAFETY: inside the mapped image (checked above).
    let head = unsafe { std::slice::from_raw_parts(at as *const u8, PLAYER_PED_ID_PROLOGUE.len()) };
    if head != PLAYER_PED_ID_PROLOGUE {
        return give_up("PLAYER_PED_ID's handler is already changed (another hook?)");
    }
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    // SAFETY: a fresh page of our own for the trampoline.
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        return give_up("no memory for the hook");
    }
    // SAFETY: our page: the displaced head, then a jump back after it.
    unsafe {
        std::ptr::copy_nonoverlapping(head.as_ptr(), trampoline, head.len());
        let back = jump(at + head.len());
        std::ptr::copy_nonoverlapping(back.as_ptr(), trampoline.add(head.len()), back.len());
    }
    BASE.store(base, Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Driver::new(route));
    let patch = jump(player_ped_id as unsafe extern "system" fn(*mut NativeContext) as usize);
    let mut old = 0;
    // SAFETY: the handler's head (checked above), made writable for the
    // write and put back; nothing of the image runs yet.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return give_up(&format!(
                "the handler would not become writable (error {})",
                GetLastError()
            ));
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, patch.len());
    }
    tracing::info!(
        route = route.name(),
        natives = ALL.len(),
        "bench route: natives checked, the route runs from the game's script tick (PLAYER_PED_ID)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_take_two_cells() {
        let v = vector(1.0, 2.0, 3.0);
        assert_eq!(v[0] as u32, 1.0f32.to_bits());
        assert_eq!((v[0] >> 32) as u32, 2.0f32.to_bits());
        assert_eq!(v[1], u64::from(3.0f32.to_bits()));
        assert_eq!(int(-1), 0xffff_ffff);
    }

    #[test]
    fn a_handler_reads_the_id_in_its_cold_block() {
        let mut code = vec![0u8; 0x60];
        code[..4].copy_from_slice(&[0x83, 0x79, 0x10, 0x00]);
        code[4..6].copy_from_slice(&[0x0f, 0x88]);
        // js rel32 from after the six-byte instruction to 0x40.
        code[6..10].copy_from_slice(&(0x40i32 - 10).to_le_bytes());
        code[0x40..0x42].copy_from_slice(&[0x48, 0xb8]);
        let id = 0x1122_3344_5566_7788u64;
        code[0x42..0x4a].copy_from_slice(&id.to_le_bytes());
        let base = code.as_ptr() as usize;
        // SAFETY: the test's own buffer is mapped and long enough.
        assert_eq!(unsafe { handler_id(base, code.len(), base) }, Some(id));
    }

    #[test]
    fn a_short_jump_and_a_second_register_encode_the_same_id() {
        for (jump, opcode) in [
            (vec![0x78, (0x40i8 - 6) as u8], [0x48u8, 0xb8]),
            (vec![0x0f, 0x88, 0x36, 0x00, 0x00, 0x00], [0x49, 0xba]),
        ] {
            let mut code = vec![0u8; 0x60];
            code[..4].copy_from_slice(&[0x83, 0x79, 0x10, 0x00]);
            code[4..4 + jump.len()].copy_from_slice(&jump);
            code[0x40..0x42].copy_from_slice(&opcode);
            let id = 0x8877_6655_4433_2211u64;
            code[0x42..0x4a].copy_from_slice(&id.to_le_bytes());
            let base = code.as_ptr() as usize;
            // SAFETY: the test's own buffer is mapped and long enough.
            assert_eq!(unsafe { handler_id(base, code.len(), base) }, Some(id));
        }
    }

    #[test]
    fn a_cold_block_outside_the_image_is_refused() {
        let mut code = vec![0u8; 0x60];
        code[..4].copy_from_slice(&[0x83, 0x79, 0x10, 0x00]);
        code[4..6].copy_from_slice(&[0x0f, 0x88]);
        // js rel32 to 0x1000, well outside this 0x60-byte image.
        code[6..10].copy_from_slice(&(0x1000i32 - 10).to_le_bytes());
        let base = code.as_ptr() as usize;
        // SAFETY: the test's own buffer is mapped and long enough.
        assert_eq!(unsafe { handler_id(base, code.len(), base) }, None);
    }

    #[test]
    fn a_handler_without_the_usual_head_is_refused() {
        let code = vec![0u8; 0x60];
        let base = code.as_ptr() as usize;
        // SAFETY: the test's own buffer is mapped and long enough.
        assert_eq!(unsafe { handler_id(base, code.len(), base) }, None);
    }

    #[test]
    fn election_needs_sixty_frames_and_replaces_a_lost_thread() {
        let mut driver = Driver::new(Route::Downtown);
        for frame in 0..60 {
            assert!(!driver.elected(frame, 7, true));
        }
        assert!(driver.elected(60, 7, true));
        assert!(driver.elected(61, 7, true));
        assert!(!driver.elected(62, 8, true));
        assert!(!driver.elected(151, 8, true));
        for frame in 152..=210 {
            assert!(!driver.elected(frame, 8, true));
        }
        assert!(driver.elected(211, 8, true));
    }

    #[test]
    fn ineligible_threads_are_skipped_during_election() {
        let mut driver = Driver::new(Route::Downtown);
        for frame in 0..=60 {
            assert!(!driver.elected(frame, 1, false));
        }
        assert!(driver.chosen.is_none());
        for frame in 61..121 {
            assert!(!driver.elected(frame, 2, true));
        }
        assert!(driver.elected(121, 2, true));
    }

    #[test]
    fn losing_the_thread_after_start_is_reported() {
        let mut driver = Driver::new(Route::Downtown);
        for frame in 0..60 {
            assert!(!driver.elected(frame, 7, true));
        }
        assert!(driver.elected(60, 7, true));
        assert!(driver.elected(61, 7, true));
        driver.started = true;
        assert!(!driver.elected(151, 8, true));
        assert!(driver.thread_lost);
    }

    #[test]
    fn a_fault_in_a_guarded_call_is_caught() {
        unsafe extern "system" fn fault(_: usize, _: usize) -> u64 {
            // Deliberate native access violation, not a Rust pointer precondition panic.
            let value: u64;
            unsafe {
                std::arch::asm!(
                    "mov {value}, qword ptr [{address}]",
                    address = in(reg) 0usize,
                    value = lateout(reg) value,
                    options(nostack, readonly)
                );
            }
            value
        }
        // SAFETY: deliberately faults; the guard catches it.
        let caught = unsafe { guarded(fault as *const () as usize, 0, 0) };
        assert!(matches!(caught, Err(Fault(_))));
    }

    #[test]
    fn a_leg_is_stalled_only_after_the_limit_and_out_of_reach() {
        assert!(!leg_stalled(Duration::from_secs(599), 100.0));
        assert!(leg_stalled(Duration::from_secs(601), 100.0));
        assert!(!leg_stalled(Duration::from_secs(601), REACHED_M - 1.0));
    }

    #[test]
    fn hold_z_steps_down_monotonically_to_floor() {
        assert_eq!(next_hold_z(300.0), 150.0);
        assert_eq!(next_hold_z(150.0), 80.0);
        assert_eq!(next_hold_z(80.0), 45.0);
        assert_eq!(next_hold_z(45.0), 45.0);
    }
}
