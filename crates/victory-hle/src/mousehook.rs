//! Direct 1:1 mouse camera (`VICTORY_MOUSE_CAMERA=direct`, default on when
//! foreground mouse controls are active), for build 1.0.2.1 (RVAs from the
//! preferred base `0x140000000`). Set `VICTORY_MOUSE_CAMERA=stick` (or
//! `0`/`off`) to restore emulated right-stick camera control.
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook.rs`, GPL-3.0,
//! TrustNo1, git.gtahub.st/trustno1/Darner) via `larp-xmem`: the look hook
//! and the radial wheel check.
//!
//! Hooks `look_pull` (`0x140e4e3d0`), the one consumer that fills the
//! `LookInputBlock` `(dHeading, dPitch)` radian deltas for both of the
//! title's look cameras. When it returns, the raw mouse motion since the last
//! call, times the sensitivity and the title's own zoom scale (`[block +
//! 0x30]`, `[block + 0x34]`), is added to the deltas `[block + 0x00]`
//! (heading) and `[block + 0x04]` (pitch): no stick, no dead zone, no
//! smoothing, no acceleration. While the weapon / radio wheel is open, or
//! the title has not asked for the camera lately (menus, the map), the mouse
//! falls back to the stick / stepper / map path as before. Nothing is hooked
//! unless the hook's prologue matches that build's bytes.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use victory_loader::callhook::{self, Regs};

use crate::modules::gameinput::mouse;

const PREFERRED: usize = 0x1_4000_0000;
const LOOK_PULL: usize = 0x00e4_e3d0;
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];

const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c; // joaat("hud_quick_select"): weapon / equipment / radio wheel
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2; // joaat("pause_menu")
const HUD_SHOP_MENU: u32 = 0x4ce0_2008; // joaat("shop_menu")

/// Radians per mouse count at `sensitivity = 1.0` (Darner / larp-xmem default).
const DEFAULT_CAMERA_SENS: f32 = 0.0015;
/// The camera counts as live while the title asked for it this recently.
const LIVE_US: u64 = 100_000;
/// A second look camera that asks within this time gets the same motion.
const BLEND_US: u64 = 1_500;
/// Maximum age of the cached radial-wheel hint before falling back to a live HUD check.
const RADIAL_HINT_MAX_AGE_US: u64 = 50_000;
/// Hold the camera's "looked lately" timestamp after mouse motion stops so
/// on-foot movement does not immediately auto-recenter behind the character.
const RECENTER_HOLD_US: u64 = 2_000_000;

/// The image, once the look hook is in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
/// The image base for read-only HUD inspection (`is_radial_wheel_active`),
/// populated whenever the build 1.0.2.1 prologue matches — even if the user
/// opted out of direct camera via `VICTORY_MOUSE_CAMERA=stick`.
static HUD_BASE: AtomicUsize = AtomicUsize::new(0);
static AFTER: AtomicUsize = AtomicUsize::new(0);
/// Cached radial-wheel flag refreshed on the 8 ms poll so `look_returned` avoids
/// walking the HUD table on the camera thread.
static RADIAL_WHEEL_CACHED: AtomicBool = AtomicBool::new(false);
static RADIAL_WHEEL_CACHED_US: AtomicU64 = AtomicU64::new(0);
/// Mouse counts not yet given to the camera.
static CAM_DX: AtomicI32 = AtomicI32::new(0);
static CAM_DY: AtomicI32 = AtomicI32::new(0);
/// When the title last asked for the camera (us since [`START`]; 0: never).
static LAST_LOOK_US: AtomicU64 = AtomicU64::new(0);
/// When non-zero mouse look motion was last applied (us since [`START`]; 0: never).
static LAST_MOVE_US: AtomicU64 = AtomicU64::new(0);
/// `(block, when, dx, dy)` of the last hand-out, for the second camera.
static BLEND_LATCH: Mutex<(usize, u64, i32, i32)> = Mutex::new((0, 0, 0, 0));

/// Tracks what we last left in a `LookInputBlock` aggregator so stale retained
/// deltas (when the title skips clearing between ticks) are cancelled cleanly.
#[derive(Clone, Copy, Default)]
struct LastTurn {
    agg: u64,
    left: [f32; 2],
    added: [f32; 2],
}

static LAST_TURN: Mutex<LastTurn> = Mutex::new(LastTurn {
    agg: 0,
    left: [0.0; 2],
    added: [0.0; 2],
});

/// Cancels any stale aggregator delta left over from the previous tick (where
/// the title multiplied `last.left` by `factor` in place without clearing) and
/// applies `delta = [dh, dp]`. Returns `Some(out)` when the aggregator should
/// be written back (either a stale delta was cancelled or `delta` is non-zero).
fn apply_look_delta(
    agg: u64,
    mut cur: [f32; 2],
    factor: [f32; 2],
    delta: [f32; 2],
    last: &mut LastTurn,
) -> Option<[f32; 2]> {
    if last.agg != agg {
        *last = LastTurn {
            agg,
            left: [0.0; 2],
            added: [0.0; 2],
        };
    }
    let mut cancelled = false;
    if (last.added[0] != 0.0 || last.added[1] != 0.0)
        && cur[0] == last.left[0] * factor[0]
        && cur[1] == last.left[1] * factor[1]
    {
        cur[0] -= last.added[0] * factor[0];
        cur[1] -= last.added[1] * factor[1];
        cancelled = true;
    }
    let moved = delta[0] != 0.0 || delta[1] != 0.0;
    if !cancelled && !moved {
        last.left = cur;
        last.added = [0.0, 0.0];
        return None;
    }
    let out = [
        if cur[0].is_finite() {
            cur[0] + delta[0]
        } else {
            delta[0]
        },
        if cur[1].is_finite() {
            cur[1] + delta[1]
        } else {
            delta[1]
        },
    ];
    if out[0].is_finite() && out[1].is_finite() {
        *last = LastTurn {
            agg,
            left: out,
            added: delta,
        };
        Some(out)
    } else {
        None
    }
}

fn recenter_holding(now_us: u64, last_move_us: u64) -> bool {
    last_move_us != 0 && now_us.saturating_sub(last_move_us) < RECENTER_HOLD_US
}
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn parse_direct_camera(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => true,
        Some(v) if v.is_empty() => true,
        Some(v) => !matches!(
            v.as_str(),
            "0" | "off" | "false" | "no" | "stick" | "emulated"
        ),
    }
}

/// Direct 1:1 mouse camera is on by default when mouse controls are enabled,
/// unless opted out via `VICTORY_MOUSE_CAMERA=stick|0|off|false|emulated`.
static WANTED: LazyLock<bool> = LazyLock::new(|| {
    mouse::enabled() && parse_direct_camera(std::env::var("VICTORY_MOUSE_CAMERA").ok().as_deref())
});
/// Radians per count at `sensitivity = 1.0` (`VICTORY_MOUSE_CAMERA_SENS`).
static CAMERA_SENS: LazyLock<f32> = LazyLock::new(|| {
    std::env::var("VICTORY_MOUSE_CAMERA_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && (0.00005..=0.05).contains(v))
        .unwrap_or(DEFAULT_CAMERA_SENS)
});

thread_local! {
    /// Calls of `look_pull` under way on this thread: `(real_ret, block)`.
    static LOOK_CALLS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

/// The mapped image's size, from its headers.
fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image keeps its headers: `e_lfanew` at 0x3c, and the
    // 64-bit optional header's `SizeOfImage` at NT headers + 0x50.
    unsafe {
        let nt = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((nt + 0x50) as *const u32).read_unaligned() as usize
    }
}

fn bytes(base: usize, rva: usize, n: usize) -> Vec<u8> {
    if rva.saturating_add(n) > image_size(base) {
        return Vec::new();
    }
    // SAFETY: inside the mapped image, whose headers gave its size.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }.to_vec()
}

/// Whether the direct 1:1 mouse camera hook is installed (`VICTORY_MOUSE_CAMERA=direct`).
pub fn active() -> bool {
    BASE.load(Ordering::Acquire) != 0
}

/// Refreshes the cached radial-wheel state from the 8 ms input poll thread.
pub fn refresh_radial_wheel_cache() -> bool {
    let open = is_radial_wheel_active();
    let prev = RADIAL_WHEEL_CACHED.swap(open, Ordering::Relaxed);
    RADIAL_WHEEL_CACHED_US.store(now_us(), Ordering::Release);
    if open != prev {
        tracing::info!(open, "mouse camera: radial wheel HUD state changed");
    }
    open
}

/// Whether the weapon / equipment / radio wheel is currently open (either via
/// `keyboard_events::IN_WHEEL` or the title's live `hud_quick_select` component).
pub fn radial_wheel_open() -> bool {
    cached_radial_wheel_active()
}

fn cached_radial_wheel_active() -> bool {
    if victory_loader::keyboard_events::IN_WHEEL.load(Ordering::Relaxed) {
        return true;
    }
    let last = RADIAL_WHEEL_CACHED_US.load(Ordering::Acquire);
    if last != 0 && now_us().saturating_sub(last) <= RADIAL_HINT_MAX_AGE_US {
        RADIAL_WHEEL_CACHED.load(Ordering::Relaxed)
    } else {
        is_radial_wheel_active()
    }
}

/// Raw mouse motion (counts), from `WM_INPUT` (or cursor-warp fallback) while captured.
pub fn add_motion(dx: i32, dy: i32) {
    if BASE.load(Ordering::Relaxed) != 0 {
        CAM_DX.fetch_add(dx, Ordering::Relaxed);
        CAM_DY.fetch_add(dy, Ordering::Relaxed);
    }
}

/// Drops motion not yet given to the camera (the mouse was let go).
pub fn clear_motion() {
    CAM_DX.store(0, Ordering::Relaxed);
    CAM_DY.store(0, Ordering::Relaxed);
}

/// Whether the mouse turns the camera directly now: the hook is in, the
/// title asked for the camera lately, and no weapon / radio wheel, map, or
/// right-stick drag mode is active. Otherwise the mouse falls back to the
/// right stick / wheel / stepper.
pub fn camera_live() -> bool {
    if BASE.load(Ordering::Relaxed) == 0
        || mouse::right_stick_mouse_active()
        || crate::mapmouse::is_map_active()
        || victory_core::menu::is_open()
    {
        return false;
    }
    let last = LAST_LOOK_US.load(Ordering::Relaxed);
    last != 0 && now_us().saturating_sub(last) < LIVE_US && !cached_radial_wheel_active()
}

/// The motion since the last hand-out; repeated for the second camera that
/// asks within [`BLEND_US`]. Motion gathered while the camera was not asked
/// for (menus, the map) is dropped, so the view does not jump afterwards.
fn take_motion(block: usize) -> (i32, i32) {
    let now = now_us();
    let last = LAST_LOOK_US.swap(now, Ordering::Relaxed);
    let mut latch = BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
    let (last_block, last_us, last_dx, last_dy) = *latch;
    if block != last_block && last_block != 0 && now.saturating_sub(last_us) < BLEND_US {
        return (last_dx, last_dy);
    }
    let dx = CAM_DX.swap(0, Ordering::AcqRel);
    let dy = CAM_DY.swap(0, Ordering::AcqRel);
    let (dx, dy) = if last == 0 || now.saturating_sub(last) >= LIVE_US {
        (0, 0)
    } else {
        (dx, dy)
    };
    *latch = (block, now, dx, dy);
    (dx, dy)
}

unsafe extern "C" fn look_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let block = regs.rcx;
    if !ptr_ok(block) {
        return;
    }
    LOOK_CALLS.with(|c| c.borrow_mut().push((regs.ret, block)));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn look_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, block)) = LOOK_CALLS.with(|c| c.borrow_mut().pop()) else {
        crate::hook_return_lost("the mouse look hook (mousehook)");
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    if !mouse::mouse_captured() || victory_core::menu::is_open() {
        clear_motion();
        LAST_LOOK_US.store(now_us(), Ordering::Relaxed);
        return;
    }
    if cached_radial_wheel_active()
        || mouse::right_stick_mouse_active()
        || crate::mapmouse::is_map_active()
    {
        clear_motion();
        return;
    }
    let (dx, dy) = take_motion(block as usize);
    let moved = dx != 0 || dy != 0;
    let now = now_us();
    if moved {
        LAST_MOVE_US.store(now, Ordering::Relaxed);
    }
    let holding = recenter_holding(now, LAST_MOVE_US.load(Ordering::Relaxed));
    let _ = std::panic::catch_unwind(|| {
        let base = BASE.load(Ordering::Relaxed);
        let sens = *CAMERA_SENS * mouse::camera_look_sensitivity();
        let invert_y = mouse::look_invert_y();
        // SAFETY: `block` is the live `LookInputBlock` whose callee just
        // filled `+0x00..+0x38`; `base + ENGINE_TIME_MS` lies inside mapped `.data`.
        unsafe {
            let f0x = (block as *const u8).add(0x20).cast::<f32>().read_unaligned();
            let f0y = (block as *const u8).add(0x24).cast::<f32>().read_unaligned();
            let zoom_x = (block as *const u8).add(0x30).cast::<f32>().read_unaligned();
            let zoom_y = (block as *const u8).add(0x34).cast::<f32>().read_unaligned();
            let factor = [f0x * zoom_x, f0y * zoom_y];
            let sx = if zoom_x.is_finite() && (0.02..=2.0).contains(&zoom_x) {
                zoom_x
            } else {
                1.0
            };
            let sy = if zoom_y.is_finite() && (0.02..=2.0).contains(&zoom_y) {
                zoom_y
            } else {
                1.0
            };
            // Z up, right handed: mouse right (+dx) turns clockwise (-heading),
            // mouse up (-dy) raises pitch.
            let dh = -(dx as f32) * sens * sx;
            let dp = if invert_y { dy as f32 } else { -(dy as f32) } * sens * sy;
            let heading_ptr = (block as *mut u8).cast::<f32>();
            let pitch_ptr = (block as *mut u8).add(0x04).cast::<f32>();
            let cur = [heading_ptr.read_unaligned(), pitch_ptr.read_unaligned()];
            let write = {
                let mut last = LAST_TURN.lock().unwrap_or_else(|e| e.into_inner());
                apply_look_delta(block, cur, factor, [dh, dp], &mut last)
            };
            if let Some(out) = write {
                heading_ptr.write_unaligned(out[0]);
                pitch_ptr.write_unaligned(out[1]);
            }
            if moved || holding {
                // Keep the block's "looked lately" timestamp fresh while moving
                // and for RECENTER_HOLD_US after so auto-recenter pauses.
                let now_ms = ((base + ENGINE_TIME_MS) as *const u32).read_unaligned();
                (block as *mut u8)
                    .add(0x90)
                    .cast::<u32>()
                    .write_unaligned(now_ms);
                if moved {
                    (block as *mut u8)
                        .add(0x8c)
                        .cast::<f32>()
                        .write_unaligned(1.0);
                    (block as *mut u8).add(0x94).write(1);
                }
            }
        }
    });
}

/// Whether the HUD component `hash` is shown, from the HUD manager's sorted
/// table (`count` entries at `entries`).
unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> bool {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        // SAFETY: the caller checked `entries` points at a table of `count` entries.
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                // SAFETY: each pointer is checked before it is read through.
                unsafe {
                    let comp = ((entry + 8) as *const u64).read_unaligned();
                    if !ptr_ok(comp) {
                        return false;
                    }
                    let vtbl = (comp as *const u64).read_unaligned();
                    if !ptr_ok(vtbl)
                        || ((vtbl + 0x28) as *const u64).read_unaligned()
                            != (base + HUD_STD_STATE_VFN) as u64
                    {
                        return false;
                    }
                    if ((comp + 0x3a) as *const u8).read() != 2
                        || ((comp + 0x38) as *const u16).read_unaligned() != 0
                    {
                        return false;
                    }
                    let vis = ((comp + 0x34) as *const u32).read_unaligned();
                    return (vis & 2) != 0 || (vis & 1) == 0;
                }
            }
        }
    }
    false
}

/// The HUD table, when it is there: `(entries, count)`.
unsafe fn hud_table(base: usize) -> Option<(u64, usize)> {
    // SAFETY: `base + UI_HUD_MGR` lies in the known build's `.data`; the
    // manager is checked before it is read through.
    unsafe {
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if !ptr_ok(mgr) {
            return None;
        }
        let entries = ((mgr + 0x20) as *const u64).read_unaligned();
        let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
        ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
    }
}

/// Whether the title shows its weapon / equipment / radio wheel
/// (`hud_quick_select`), and no pause or shop menu.
pub fn is_radial_wheel_active() -> bool {
    let base = HUD_BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    // SAFETY: `BASE` is set only for the known build; the RVAs lie in its `.data`.
    unsafe {
        if *((base + UI_FRONTEND_ACTIVE) as *const u8) != 0
            || *((base + USER_PAUSE) as *const u8) != 0
            || *((base + MENU_PAUSE) as *const u8) != 0
            || *((base + SYS_PAUSE) as *const u8) != 0
            || ((base + LOCAL_PLAYER) as *const u64).read_unaligned() == 0
        {
            return false;
        }
        if let Some((entries, count)) = hud_table(base) {
            if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU)
                || hud_comp_visible(base, entries, count, HUD_SHOP_MENU)
            {
                return false;
            }
            return hud_comp_visible(base, entries, count, HUD_QUICK_SELECT);
        }
    }
    false
}

/// Places the look hook when `VICTORY_MOUSE_CAMERA=direct` and the image is
/// build 1.0.2.1 (its hook's prologue matches).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(base: usize) {
    let found = bytes(base, LOOK_PULL, LOOK_PULL_PROLOGUE.len());
    if found != LOOK_PULL_PROLOGUE {
        if *WANTED {
            tracing::warn!(
                ?found,
                "mouse camera: the title's look function differs (another build?): the mouse stays on the right stick"
            );
        }
        return;
    }
    HUD_BASE.store(base, Ordering::Release);
    if !*WANTED {
        return;
    }
    let stub = match callhook::after_stub(look_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "mouse camera: no direct camera (after_stub failed)");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the 8-byte prologue again.
    match unsafe { callhook::hook_entry(base + LOOK_PULL, &LOOK_PULL_PROLOGUE, look_entered) } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", PREFERRED + LOOK_PULL),
            radians_per_count = *CAMERA_SENS,
            "mouse camera: direct 1:1 camera hook installed (VICTORY_MOUSE_CAMERA=direct)"
        ),
        Err(e) => {
            BASE.store(0, Ordering::Release);
            tracing::warn!(error = %e, "mouse camera: hook not placed; the mouse stays on the right stick");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LastTurn, RECENTER_HOLD_US, apply_look_delta, parse_direct_camera, recenter_holding};

    #[test]
    fn direct_camera_defaults_on_with_stick_opt_out() {
        assert!(parse_direct_camera(None));
        assert!(parse_direct_camera(Some("")));
        assert!(parse_direct_camera(Some("direct")));
        assert!(parse_direct_camera(Some("1")));
        assert!(parse_direct_camera(Some("native")));
        assert!(!parse_direct_camera(Some("stick")));
        assert!(!parse_direct_camera(Some("emulated")));
        assert!(!parse_direct_camera(Some("0")));
        assert!(!parse_direct_camera(Some("off")));
        assert!(!parse_direct_camera(Some("false")));
        assert!(!parse_direct_camera(Some(" OFF ")));
    }

    #[test]
    fn stale_aggregator_delta_is_cancelled_on_idle_and_moving_ticks() {
        let mut last = LastTurn::default();
        let agg = 0x1234_5000;
        let factor = [0.5f32, 0.25f32];

        // Tick 1: title cleared aggregator ([0.2, 0.4] from stick), mouse adds [-0.1, 0.05].
        let out1 = apply_look_delta(agg, [0.2, 0.4], factor, [-0.1, 0.05], &mut last).unwrap();
        assert!((out1[0] - 0.1).abs() < 1e-6);
        assert!((out1[1] - 0.45).abs() < 1e-6);

        // Tick 2: title failed to clear aggregator and multiplied our leftover by `factor`,
        // while mouse is idle ([0.0, 0.0]). Stale mouse contribution (-0.1*0.5, 0.05*0.25)
        // must be subtracted out so only the scaled stick baseline remains.
        let stale_cur = [out1[0] * factor[0], out1[1] * factor[1]];
        let out2 = apply_look_delta(agg, stale_cur, factor, [0.0, 0.0], &mut last).unwrap();
        assert!((out2[0] - 0.2 * factor[0]).abs() < 1e-6);
        assert!((out2[1] - 0.4 * factor[1]).abs() < 1e-6);

        // Tick 3: mouse stays idle and aggregator was already cleared; nothing to write.
        assert!(apply_look_delta(agg, [0.0, 0.0], factor, [0.0, 0.0], &mut last).is_none());

        // Tick 4: fresh move followed by a stale moving tick cancels old and adds new.
        let out4 = apply_look_delta(agg, [0.0, 0.0], factor, [0.3, -0.2], &mut last).unwrap();
        let stale4 = [out4[0] * factor[0], out4[1] * factor[1]];
        let out5 = apply_look_delta(agg, stale4, factor, [0.1, 0.05], &mut last).unwrap();
        assert!((out5[0] - 0.1).abs() < 1e-6);
        assert!((out5[1] - 0.05).abs() < 1e-6);

        // Switching to a different aggregator block resets `last` cleanly.
        assert!(apply_look_delta(agg + 0x100, [0.1, 0.05], factor, [0.0, 0.0], &mut last).is_none());
    }

    #[test]
    fn recenter_hold_stays_active_for_two_seconds() {
        assert!(!recenter_holding(1_000, 0));
        assert!(recenter_holding(1_000_000, 1_000_000));
        assert!(recenter_holding(1_000_000 + RECENTER_HOLD_US - 1, 1_000_000));
        assert!(!recenter_holding(1_000_000 + RECENTER_HOLD_US, 1_000_000));
    }
}
