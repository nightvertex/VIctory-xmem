//! Foreground PC controls for a title window (`VICTORY_PC_CONTROLS=1`).
//!
//! Frame-synchronized RAGE/GTA mouse-to-stick integration:
//! - Raw `WM_INPUT` mouse deltas accumulate continuously across all OS/USB packets
//!   without being drained or decayed by the 8 ms background GameInput poll thread.
//! - On each game frame (`IGameInput::GetCurrentReading`), `sample_for_frame()`
//!   consumes the full integrated delta over actual frame `dt`, coalescing multiple
//!   same-frame subsystem queries (`< 4 ms`) so camera and HUD see the same input.
//! - Re-centers the hidden cursor when locked so XWayland/Hyprland never hits
//!   window borders, with automatic `GetCursorPos` warp fallback if raw input is
//!   absent.
//! - `F5` switches On-Foot / Driving layouts (`F` auto-toggles); `F2` / `` ` `` / `F6`
//!   toggles mouse lock; `Esc` releases cursor cleanly; clicking inside re-locks.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_F2, VK_F5, VK_F6, VK_F8, VK_LBUTTON, VK_MBUTTON, VK_OEM_3, VK_RBUTTON,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;
use windows_sys::core::w;

use super::{
    DOWN, KeyState, LEFT, LEFT_SHOULDER, PadState, RIGHT, RIGHT_SHOULDER, RIGHT_STICK, UP, lock,
    merged, pc_keyboard,
};

#[cfg(test)]
thread_local! {
    /// Test-only override that bypasses the Win32 raw-mouse / native-input
    /// layer so unit tests can exercise the pure `FakeHost` stand-in pad path.
    static TEST_BYPASS_MOUSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn without_host_mouse<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_BYPASS_MOUSE.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_BYPASS_MOUSE.with(|c| c.replace(true));
    let _reset = Reset(prev);
    f()
}

/// Native KB/M mode (`VICTORY_NATIVE_INPUT=1`, or default unless `VICTORY_KBM_PC=1`
/// opts into the static PC controller mapping): keys + mouse buttons + scroll
/// wheel feed RAGE's native keyboard action bindings (`keyboard_events.rs`),
/// while raw mouse motion drives frame-locked camera / map / menu / wheel.
pub(super) fn native_input() -> bool {
    #[cfg(test)]
    if TEST_BYPASS_MOUSE.with(std::cell::Cell::get) {
        return false;
    }
    victory_loader::keyboard_events::native_input()
}

pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    if TEST_BYPASS_MOUSE.with(std::cell::Cell::get) {
        return false;
    }
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        std::env::var_os("VICTORY_PC_CONTROLS").is_some_and(|s| s == "1")
            || victory_loader::keyboard_events::native_input()
            || super::pc_kbm()
    });
    *ENABLED
}

/// Mouse look sensitivity multiplier (`VICTORY_MOUSE_SENS`, default `1.0`).
pub(super) fn sensitivity() -> f32 {
    static SCALE: LazyLock<f32> = LazyLock::new(|| {
        std::env::var("VICTORY_MOUSE_SENS")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0)
    });
    *SCALE
}

/// Look sensitivity multiplier while aiming a weapon on foot (`VICTORY_ADS_SENS`,
/// `0.1..=2.0`, default `1.0`).
fn ads_sensitivity() -> f32 {
    static ADS: LazyLock<f32> = LazyLock::new(|| {
        std::env::var("VICTORY_ADS_SENS")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(1.0)
            .clamp(0.1, 2.0)
    });
    *ADS
}

/// Updates whether the player is currently aiming an equipped weapon on foot.
pub(super) fn set_armed_aiming(aiming: bool) {
    ARMED_AIMING.store(aiming, Relaxed);
}

/// Effective sensitivity multiplier for direct 1:1 camera look (`mousehook`).
pub(crate) fn camera_look_sensitivity() -> f32 {
    let base = sensitivity();
    if ARMED_AIMING.load(Relaxed) {
        base * ads_sensitivity()
    } else {
        base
    }
}

/// Invert vertical mouse look (`VICTORY_MOUSE_INVERT_Y=1|true|yes|on`).
pub(crate) fn look_invert_y() -> bool {
    static INVERT: LazyLock<bool> = LazyLock::new(|| {
        std::env::var("VICTORY_MOUSE_INVERT_Y").is_ok_and(|v| super::parse_env_flag(&v))
    });
    *INVERT
}

/// Lock-free check of whether the mouse is currently captured (safe on camera thread).
pub(crate) fn mouse_captured() -> bool {
    CAPTURE_ACTIVE.load(Relaxed)
}

/// True while the player holds Left Alt to steer the 360-degree Right Stick
/// with the mouse (for swipe/drag/turn minigames), pausing direct 1:1 camera.
pub(crate) fn right_stick_mouse_active() -> bool {
    RIGHT_STICK_MOUSE_ACTIVE.load(Relaxed)
}

pub(super) fn set_right_stick_mouse_active(active: bool) {
    RIGHT_STICK_MOUSE_ACTIVE.store(active, Relaxed);
}

/// Refreshes the cached map-open hint and pokes the window thread (`WM_NULL`)
/// whenever the `F1` settings menu or world map transitions so cursor capture
/// releases and re-acquires immediately on the window's own Win32 thread.
pub(super) fn sync_overlay_capture(on_map: bool, f1_open: bool) {
    MAP_OPEN_HINT.store(on_map, Relaxed);
    LAST_MAP_POLL_US.store(super::now(), Relaxed);
    let want_free = f1_open || (on_map && !crate::mapmouse::wheel_only());
    let captured = CAPTURE_ACTIVE.load(Relaxed);
    let pending_restore = !want_free
        && !captured
        && WANTED.load(Relaxed)
        && (MAP_RELEASED.load(Relaxed) || MENU_RELEASED.load(Relaxed));
    if (want_free && captured) || pending_restore {
        let hwnd = LAST_WINDOW.load(Relaxed) as HWND;
        if !hwnd.is_null() {
            // SAFETY: asynchronous no-op wake for the window's own message thread.
            unsafe {
                let _ = wm::PostMessageW(hwnd, wm::WM_NULL, 0, 0);
            }
        }
    }
}

/// Frame-synchronized mouse-to-right-stick integrator.
/// Accumulates every mouse packet between actual game `GetCurrentReading` frames,
/// coalesces repeated queries within the same frame (< 4 ms), and maps angular
/// velocity through RAGE's inner stick deadzone (~0.16) with a smooth power curve.
#[derive(Default)]
struct Motion {
    pending: [f32; 2],
    velocity: [f32; 2],
    last_stick: [f32; 2],
    sampled: Option<Instant>,
    last_raw: Option<Instant>,
    idle_frames: u8,
}

impl Motion {
    fn add(&mut self, dx: f32, dy: f32, now: Instant, from_raw: bool) {
        if dx != 0.0 || dy != 0.0 {
            self.pending[0] += dx;
            self.pending[1] -= dy;
            if from_raw {
                self.last_raw = Some(now);
            }
        }
    }

    fn reset(&mut self) {
        self.pending = [0.0; 2];
        self.velocity = [0.0; 2];
        self.last_stick = [0.0; 2];
        self.idle_frames = 0;
    }

    /// Consumes accumulated mouse deltas once per game frame. Multiple queries
    /// within 4 ms (same game frame across RAGE camera/HUD subsystems) receive
    /// the exact same stick vector instead of draining to zero.
    fn sample_frame(&mut self, now: Instant, sens: f32, invert: bool) -> [f32; 2] {
        if let Some(prev) = self.sampled
            && now.duration_since(prev) < Duration::from_millis(4)
        {
            return self.last_stick;
        }
        let dt = self
            .sampled
            .replace(now)
            .map_or(0.033, |t| now.duration_since(t).as_secs_f32())
            .clamp(0.008, 0.150);

        let mut deltas = std::mem::take(&mut self.pending);
        if invert {
            deltas[1] = -deltas[1];
        }
        deltas[0] *= sens;
        deltas[1] *= sens;

        let moved = deltas[0] != 0.0 || deltas[1] != 0.0;
        if !moved {
            self.idle_frames = self.idle_frames.saturating_add(1);
            if self.idle_frames >= 2 {
                self.velocity = [0.0; 2];
                self.last_stick = [0.0; 2];
                return [0.0; 2];
            }
            // One brief half-decay frame bridges slight USB/Wayland packet jitter
            // before stopping cleanly with zero drift.
            self.velocity[0] *= 0.35;
            self.velocity[1] *= 0.35;
        } else {
            self.idle_frames = 0;
            // Convert integrated pixels over this frame into normalized angular velocity.
            let target_x = deltas[0] / (dt * 1050.0);
            let target_y = deltas[1] / (dt * 1050.0);
            let blend = 0.72_f32;
            self.velocity[0] += blend * (target_x - self.velocity[0]);
            self.velocity[1] += blend * (target_y - self.velocity[1]);
        }

        let [x, y] = self.velocity;
        let len = x.hypot(y);
        if len < 0.004 {
            self.last_stick = [0.0; 2];
            return [0.0; 2];
        }
        // RAGE camera stick deadzone (~0.16) + slightly sub-linear response curve so
        // fine micro-aim crosses deadzone smoothly while fast flicks hit full speed.
        let shaped = len.min(1.0).powf(0.85);
        let gain = (0.16 + 0.84 * shaped) / len;
        self.last_stick = [(x * gain).clamp(-1.0, 1.0), (y * gain).clamp(-1.0, 1.0)];
        self.last_stick
    }
}

/// Mouse motion -> D-pad steps in pause/settings menus (native KB/M mode).
#[derive(Default)]
pub(super) struct MenuStepper {
    acc_x: i32,
    acc_y: i32,
    last_motion: u64,
}

impl MenuStepper {
    const STEP_X: i32 = 56;
    const STEP_Y: i32 = 42;
    const IDLE_US: u64 = 250_000;

    pub(super) fn clear(&mut self) {
        self.acc_x = 0;
        self.acc_y = 0;
        self.last_motion = 0;
    }

    pub(super) fn step(&mut self, now_us: u64, (dx, dy): (i32, i32)) -> u32 {
        if now_us.saturating_sub(self.last_motion) > Self::IDLE_US {
            self.acc_x = 0;
            self.acc_y = 0;
        }
        if dx != 0 || dy != 0 {
            self.acc_x = self.acc_x.saturating_add(dx);
            self.acc_y = self.acc_y.saturating_add(dy);
            self.last_motion = now_us;
        }
        let mut bits = 0u32;
        if self.acc_y <= -Self::STEP_Y {
            bits |= UP;
            self.acc_y += Self::STEP_Y;
            self.acc_x = 0;
        } else if self.acc_y >= Self::STEP_Y {
            bits |= DOWN;
            self.acc_y -= Self::STEP_Y;
            self.acc_x = 0;
        } else if self.acc_x <= -Self::STEP_X {
            bits |= LEFT;
            self.acc_x += Self::STEP_X;
            self.acc_y = 0;
        } else if self.acc_x >= Self::STEP_X {
            bits |= RIGHT;
            self.acc_x -= Self::STEP_X;
            self.acc_y = 0;
        }
        bits
    }
}

/// Virtual radial stick for Weapon Wheel / Radio Wheel selection in native mode.
#[derive(Default)]
pub(super) struct WheelStick {
    x: f32,
    y: f32,
}

impl WheelStick {
    const RADIUS: f32 = 64.0;
    const DEAD_ZONE: f32 = 0.12;
    /// Radial deadzone floor matching RAGE's weapon-wheel right-stick threshold
    /// (~0.24–0.35) so a short mouse flick immediately highlights the target wedge.
    const OUT_MIN: f32 = 0.40;

    pub(super) fn clear(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }

    pub(super) fn step(&mut self, (dx, dy): (i32, i32), sensitivity: f32) -> (f32, f32) {
        if dx != 0 || dy != 0 {
            let scale = sensitivity.max(0.2) / Self::RADIUS;
            self.x += (dx as f32) * scale;
            self.y -= (dy as f32) * scale;
            let len = self.x.hypot(self.y);
            if len > 1.0 {
                self.x /= len;
                self.y /= len;
            }
        }
        let len = self.x.hypot(self.y);
        if len < Self::DEAD_ZONE {
            (0.0, 0.0)
        } else {
            let clamped = len.min(1.0);
            let t = ((clamped - Self::DEAD_ZONE) / (1.0 - Self::DEAD_ZONE)).clamp(0.0, 1.0);
            let mag = Self::OUT_MIN + (1.0 - Self::OUT_MIN) * t;
            let k = mag / len;
            (
                (self.x * k).clamp(-1.0, 1.0),
                (self.y * k).clamp(-1.0, 1.0),
            )
        }
    }
}

/// Snapshot returned to `gameinput.rs` in `VICTORY_NATIVE_INPUT=1` mode.
#[derive(Default)]
pub(super) struct NativeMouse {
    /// Held mouse buttons bitmask: bit 0=LMB, 1=RMB, 2=MMB, 3=X1, 4=X2.
    pub(super) buttons: u8,
    /// Scroll wheel notches since previous poll (+up, -down).
    pub(super) wheel: i32,
    /// Raw integer motion since previous poll (down positive), for menus/wheels.
    pub(super) raw: (i32, i32),
    /// Last frame-sampled right stick value.
    pub(super) stick: [f32; 2],
}

#[derive(Default)]
struct Capture {
    window: usize,
    clip: Option<RECT>,
    center: Option<POINT>,
    pending_warp: Option<(i32, i32, Instant)>,
    motion: Motion,
    raw_delta: (i32, i32),
    wheel: i32,
    last_raw_wheel: Option<Instant>,
    absolute: Option<(usize, i32, i32)>,
    blocked: u8,
    last_flags: usize,
    /// Last pad printed by `VICTORY_DEBUG_PAD=1` (log on change, not per poll).
    last_log: PadState,
    /// Whether the "not captured" state was already printed.
    unattached_logged: bool,
}

static CAPTURE: LazyLock<Mutex<Capture>> = LazyLock::new(|| Mutex::new(Capture::default()));
static RAW_INIT: Mutex<()> = Mutex::new(());
static DRIVING: AtomicBool = AtomicBool::new(false);
static WANTED: AtomicBool = AtomicBool::new(true);
static RAW_REGISTERED: AtomicBool = AtomicBool::new(false);
static RAW_WARNED: AtomicBool = AtomicBool::new(false);
static SINK_TRIED: AtomicBool = AtomicBool::new(false);
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static CAPTURED_WINDOW: AtomicUsize = AtomicUsize::new(0);
static LAST_WINDOW: AtomicUsize = AtomicUsize::new(0);
static MAP_RELEASED: AtomicBool = AtomicBool::new(false);
static MENU_RELEASED: AtomicBool = AtomicBool::new(false);
static MAP_OPEN_HINT: AtomicBool = AtomicBool::new(false);
static LAST_MAP_POLL_US: AtomicU64 = AtomicU64::new(0);
static ARMED_AIMING: AtomicBool = AtomicBool::new(false);
static RIGHT_STICK_MOUSE_ACTIVE: AtomicBool = AtomicBool::new(false);

const MAP_HINT_MAX_AGE_US: u64 = 50_000;

/// Whether `F` (enter / exit vehicle) also switches the W/S layout between
/// on foot and driving: on unless `VICTORY_AUTO_DRIVE=0`.
fn auto_drive() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("VICTORY_AUTO_DRIVE").map_or(true, |v| v.trim() != "0"));
    *ON
}

fn ensure_raw_input() -> bool {
    if RAW_REGISTERED.load(Acquire) {
        return true;
    }
    let _init = lock(&RAW_INIT);
    if RAW_REGISTERED.load(Acquire) {
        return true;
    }
    if sink_wanted() && !SINK_TRIED.swap(true, Relaxed) {
        if start_sink() {
            RAW_REGISTERED.store(true, Release);
            tracing::info!("mouse: raw mouse input on its own thread (VICTORY_MOUSE_SINK)");
            return true;
        }
        tracing::warn!(
            "mouse: raw input thread could not start; falling back to title window raw input"
        );
    }
    let mouse = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: 0,
        hwndTarget: null_mut(),
    };
    // SAFETY: one device descriptor of the advertised size. Under Wine, null
    // target with zero flags follows whichever window in our process has focus.
    let ok = unsafe { RegisterRawInputDevices(&mouse, 1, size_of::<RAWINPUTDEVICE>() as u32) } != 0;
    if ok {
        RAW_REGISTERED.store(true, Release);
        tracing::info!("mouse: foreground raw mouse input registered");
    } else if !RAW_WARNED.swap(true, Relaxed) {
        tracing::warn!(
            "could not register foreground raw mouse input; using cursor-warp fallback (will retry on focus)"
        );
    }
    ok
}

pub(in crate::modules) fn install(hwnd: HWND) {
    if !enabled() {
        return;
    }
    // SAFETY: window creation calls us with a live title window. A child
    // cannot own pointer capture or advertise the desktop controller profile.
    unsafe {
        if wm::GetAncestor(hwnd, wm::GA_ROOT) != hwnd {
            return;
        }
        wm::SetPropW(hwnd, w!("victory.pc_controls"), 1usize as _);
    }
    LAST_WINDOW.store(hwnd as usize, Relaxed);
    ensure_raw_input();
    acquire(hwnd);
}

fn mouse_buttons() -> u8 {
    // SAFETY: queries of physical mouse button state (LMB, RMB, MMB, X1, X2).
    unsafe {
        u8::from(GetAsyncKeyState(VK_LBUTTON.into()) < 0)
            | (u8::from(GetAsyncKeyState(VK_RBUTTON.into()) < 0) << 1)
            | (u8::from(GetAsyncKeyState(VK_MBUTTON.into()) < 0) << 2)
            | (u8::from(GetAsyncKeyState(0x05) < 0) << 3)
            | (u8::from(GetAsyncKeyState(0x06) < 0) << 4)
    }
}

fn clip_to_client(hwnd: HWND) -> Option<(RECT, POINT)> {
    let mut rect = RECT::default();
    let mut start = POINT::default();
    // SAFETY: a live title window; the rectangles and points are writable.
    unsafe {
        if wm::GetClientRect(hwnd, &mut rect) == 0 || rect.right <= 1 || rect.bottom <= 1 {
            return None;
        }
        let mut end = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        if ClientToScreen(hwnd, &mut start) == 0 || ClientToScreen(hwnd, &mut end) == 0 {
            return None;
        }
        let bounds = RECT {
            left: start.x,
            top: start.y,
            right: end.x,
            bottom: end.y,
        };
        let center = POINT {
            x: (bounds.left + bounds.right) / 2,
            y: (bounds.top + bounds.bottom) / 2,
        };
        let _ = wm::ClipCursor(&bounds);
        Some((bounds, center))
    }
}

fn recenter(center: POINT) -> POINT {
    // SAFETY: repositions cursor inside our focused clipped client area and
    // reads back the actual position (DPI / Wayland safe).
    unsafe {
        let _ = wm::SetCursorPos(center.x, center.y);
        let mut actual = center;
        if wm::GetCursorPos(&mut actual) != 0 {
            actual
        } else {
            center
        }
    }
}

fn acquire(hwnd: HWND) {
    if !WANTED.load(Relaxed)
        || victory_core::menu::is_open()
        || crate::mapmouse::active_full()
    {
        return;
    }
    // SAFETY: queries of the foreground and the supplied window.
    if unsafe {
        wm::GetForegroundWindow() != hwnd
            || wm::GetAncestor(hwnd, wm::GA_ROOT) != hwnd
            || wm::IsIconic(hwnd) != 0
    } {
        return;
    }
    ensure_raw_input();
    let mut state = lock(&CAPTURE);
    if state.window == hwnd as usize {
        return;
    }
    let Some((clip, center)) = clip_to_client(hwnd) else {
        return;
    };
    let anchor = recenter(center);
    *state = Capture {
        window: hwnd as usize,
        clip: Some(clip),
        center: Some(anchor),
        blocked: mouse_buttons(),
        ..Capture::default()
    };
    CAPTURED_WINDOW.store(hwnd as usize, Relaxed);
    LAST_WINDOW.store(hwnd as usize, Relaxed);
    CAPTURE_ACTIVE.store(true, Release);
    // SAFETY: an integer flag on our own window and a temporary invisible cursor.
    unsafe {
        wm::SetPropW(hwnd, w!("victory.mouse_look"), 1usize as _);
        if DRIVING.load(Relaxed) {
            wm::SetPropW(hwnd, w!("victory.driving_keys"), 1usize as _);
        }
        wm::SetCursor(null_mut());
    }
}

fn release(hwnd: HWND) {
    let mut state = lock(&CAPTURE);
    if state.window != hwnd as usize || hwnd.is_null() {
        return;
    }
    // SAFETY: the rectangle is writable and we clear only our own clip/properties.
    unsafe {
        let mut current = RECT::default();
        if let Some(ours) = state.clip
            && wm::GetClipCursor(&mut current) != 0
            && (current.left, current.top, current.right, current.bottom)
                == (ours.left, ours.top, ours.right, ours.bottom)
        {
            wm::ClipCursor(null());
        }
        wm::RemovePropW(hwnd, w!("victory.mouse_look"));
        wm::RemovePropW(hwnd, w!("victory.pc_buttons"));
        if wm::GetForegroundWindow() == hwnd {
            wm::SetCursor(wm::LoadCursorW(null_mut(), wm::IDC_ARROW));
        }
    }
    CAPTURE_ACTIVE.store(false, Release);
    CAPTURED_WINDOW.store(0, Relaxed);
    crate::mousehook::clear_motion();
    state.motion.reset();
    *state = Capture::default();
}

fn toggle_capture(hwnd: HWND) {
    let captured = !WANTED.fetch_xor(true, Relaxed);
    if captured {
        MAP_RELEASED.store(false, Relaxed);
        MENU_RELEASED.store(false, Relaxed);
        acquire(hwnd);
    } else {
        release(hwnd);
    }
    tracing::info!(captured, "mouse look capture toggled");
}

fn wheel_notches(delta: i16) -> i32 {
    if delta.abs() >= 120 {
        i32::from(delta / 120)
    } else {
        i32::from(delta.signum())
    }
}

fn raw_motion(hwnd: HWND, handle: LPARAM) -> bool {
    if victory_core::menu::is_open() {
        return false;
    }
    let mut state = lock(&CAPTURE);
    if state.window != hwnd as usize {
        return false;
    }
    let mut packet = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: WM_INPUT supplied the handle, and packet is a fixed-size, aligned mouse buffer.
    let read = unsafe {
        GetRawInputData(
            handle as _,
            RID_INPUT,
            (&raw mut packet).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX
        || read
            < (size_of::<RAWINPUTHEADER>() + size_of::<windows_sys::Win32::UI::Input::RAWMOUSE>())
                as u32
        || packet.header.dwType != RIM_TYPEMOUSE
    {
        return false;
    }
    // SAFETY: the header selects the mouse member.
    let mouse = unsafe { packet.data.mouse };
    let (x, y) = (mouse.lLastX, mouse.lLastY);
    let now = Instant::now();
    // Ignore synthetic WM_INPUT packets Wine/XWayland may emit right after
    // SetCursorPos warps the hidden cursor back to the client center.
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0
        && let Some((wx, wy, at)) = state.pending_warp
    {
        if now.duration_since(at) > Duration::from_millis(50) {
            state.pending_warp = None;
        } else if (x - wx).abs() <= 2 && (y - wy).abs() <= 2 && (wx != 0 || wy != 0) {
            state.pending_warp = None;
            return true;
        }
    }
    let (dx, dy) = if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
        state.absolute = None;
        (x as f32, y as f32)
    } else {
        let device = packet.header.hDevice as usize;
        let last = state.absolute.replace((device, x, y));
        let Some((previous, px, py)) = last else {
            return true;
        };
        if previous != device {
            return true;
        }
        let (w, h) = if mouse.usFlags & MOUSE_VIRTUAL_DESKTOP != 0 {
            (wm::SM_CXVIRTUALSCREEN, wm::SM_CYVIRTUALSCREEN)
        } else {
            (wm::SM_CXSCREEN, wm::SM_CYSCREEN)
        };
        // SAFETY: read-only desktop metrics.
        unsafe {
            (
                (x - px) as f32 * wm::GetSystemMetrics(w) as f32 / 65535.0,
                (y - py) as f32 * wm::GetSystemMetrics(h) as f32 / 65535.0,
            )
        }
    };
    state.motion.add(dx, dy, now, true);
    let rdx = dx.round() as i32;
    let rdy = dy.round() as i32;
    state.raw_delta.0 = state.raw_delta.0.saturating_add(rdx);
    state.raw_delta.1 = state.raw_delta.1.saturating_add(rdy);
    if rdx != 0 || rdy != 0 {
        crate::vehicle::note_mouse_motion();
        crate::mousehook::add_motion(rdx, rdy);
    }
    // Capture scroll wheel notches (RI_MOUSE_WHEEL = 0x0400) for native KB/M mode.
    const RI_MOUSE_WHEEL: u16 = 0x0400;
    // SAFETY: reading union members of RAWMOUSE from valid WM_INPUT packet.
    let btn_flags = unsafe { mouse.Anonymous.Anonymous.usButtonFlags };
    if btn_flags & RI_MOUSE_WHEEL != 0 {
        let delta = unsafe { mouse.Anonymous.Anonymous.usButtonData } as i16;
        state.wheel = state.wheel.saturating_add(wheel_notches(delta));
        state.last_raw_wheel = Some(now);
    }
    // Keep the hidden cursor away from client borders under XWayland/Hyprland so
    // relative motion never stalls against a screen edge.
    if let Some(clip) = state.clip {
        let center = POINT {
            x: (clip.left + clip.right) / 2,
            y: (clip.top + clip.bottom) / 2,
        };
        let mut pos = POINT::default();
        // SAFETY: query + recenter inside our focused clipped client area.
        if unsafe { wm::GetCursorPos(&mut pos) } != 0
            && ((pos.x - center.x).abs() > 48 || (pos.y - center.y).abs() > 48)
        {
            let actual = recenter(center);
            state.pending_warp = Some((actual.x - pos.x, actual.y - pos.y, Instant::now()));
            state.center = Some(actual);
        }
    }
    true
}

/// Presenter window callback (`victory_gpu::on_presenter_message`) so raw
/// input, capture, map mouse, and hotkeys also work if the host falls back to
/// its own presenter window (`larp-xmem` #2772).
pub fn presenter_window_message(
    hwnd: *mut c_void,
    msg: u32,
    wp: usize,
    lp: isize,
) -> Option<isize> {
    let hwnd = hwnd as HWND;
    if !hwnd.is_null() && enabled() {
        LAST_WINDOW.store(hwnd as usize, Relaxed);
        ensure_raw_input();
    }
    window_message(hwnd, msg, wp, lp)
}

fn is_map_mouse_message(msg: u32) -> bool {
    matches!(
        msg,
        wm::WM_MOUSEMOVE
            | wm::WM_LBUTTONDOWN
            | wm::WM_LBUTTONUP
            | wm::WM_RBUTTONDOWN
            | wm::WM_RBUTTONUP
            | wm::WM_MBUTTONDOWN
            | wm::WM_MBUTTONUP
            | wm::WM_XBUTTONDOWN
            | wm::WM_MOUSEWHEEL
    )
}

pub(in crate::modules) fn window_message(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> Option<LRESULT> {
    if !enabled() {
        return None;
    }
    if !hwnd.is_null()
        && !matches!(msg, wm::WM_DESTROY | wm::WM_NCDESTROY)
        // SAFETY: plain window query.
        && unsafe { wm::GetAncestor(hwnd, wm::GA_ROOT) == hwnd }
    {
        LAST_WINDOW.store(hwnd as usize, Relaxed);
    }

    // Fast path for high-rate captured WM_INPUT: skip map check if the 8 ms poll
    // recently confirmed the map is closed.
    let hint_fresh = {
        let last = LAST_MAP_POLL_US.load(Relaxed);
        last != 0 && super::now().saturating_sub(last) <= MAP_HINT_MAX_AGE_US
    };
    let on_map = if msg == wm::WM_INPUT
        && CAPTURE_ACTIVE.load(Relaxed)
        && !MAP_RELEASED.load(Relaxed)
        && hint_fresh
        && !MAP_OPEN_HINT.load(Relaxed)
    {
        false
    } else {
        crate::mapmouse::is_map_active()
    };

    let f1_open = victory_core::menu::is_open();
    if f1_open {
        if CAPTURE_ACTIVE.load(Relaxed) {
            release(hwnd);
            MENU_RELEASED.store(true, Relaxed);
        }
    } else if on_map {
        let wheel_only = crate::mapmouse::wheel_only();
        if !wheel_only {
            if CAPTURE_ACTIVE.load(Relaxed) {
                release(hwnd);
                MAP_RELEASED.store(true, Relaxed);
            }
            if is_map_mouse_message(msg) {
                crate::mapmouse::on_message(hwnd, msg, wp, lp);
                return None;
            }
        } else if msg == wm::WM_MOUSEWHEEL {
            crate::mapmouse::on_message(hwnd, msg, wp, lp);
            return None;
        }
    } else if (MAP_RELEASED.load(Relaxed) || MENU_RELEASED.load(Relaxed))
        && matches!(
            msg,
            wm::WM_NULL | wm::WM_MOUSEMOVE | wm::WM_INPUT | wm::WM_LBUTTONDOWN
        )
    {
        MAP_RELEASED.store(false, Relaxed);
        MENU_RELEASED.store(false, Relaxed);
        acquire(hwnd);
    }

    match msg {
        wm::WM_INPUT => {
            if WANTED.load(Relaxed) && !CAPTURE_ACTIVE.load(Relaxed) && !f1_open && !on_map {
                acquire(hwnd);
            }
            if raw_motion(hwnd, lp) {
                // SAFETY: raw input handled above; Windows requires foreground input cleanup.
                return Some(unsafe { wm::DefWindowProcW(hwnd, msg, wp, lp) });
            }
        }
        wm::WM_MOUSEWHEEL if native_input() => {
            let mut state = lock(&CAPTURE);
            // SAFETY: plain foreground query.
            let fg = unsafe { wm::GetForegroundWindow() } as usize;
            if state.window != 0 && (state.window == hwnd as usize || state.window == fg) {
                let now = Instant::now();
                let raw_recent = state
                    .last_raw_wheel
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(50));
                if !raw_recent {
                    let delta = (wp >> 16) as i16;
                    state.wheel = state.wheel.saturating_add(wheel_notches(delta));
                }
            }
        }
        wm::WM_SETFOCUS => acquire(hwnd),
        wm::WM_ACTIVATE if (wp as u16) != wm::WA_INACTIVE as u16 => acquire(hwnd),
        wm::WM_ACTIVATEAPP if wp == 0 => {
            MAP_RELEASED.store(false, Relaxed);
            MENU_RELEASED.store(false, Relaxed);
            crate::mapmouse::on_focus_lost();
            release(hwnd);
        }
        wm::WM_KILLFOCUS | wm::WM_ENTERSIZEMOVE => {
            MAP_RELEASED.store(false, Relaxed);
            MENU_RELEASED.store(false, Relaxed);
            crate::mapmouse::on_focus_lost();
            release(hwnd);
        }
        wm::WM_LBUTTONDOWN | wm::WM_RBUTTONDOWN => {
            if f1_open {
                return None;
            }
            WANTED.store(true, Relaxed);
            let mut state = lock(&CAPTURE);
            if state.window == hwnd as usize {
                // Refresh clip + recenter in place if raw input has not fired yet,
                // without releasing/re-acquiring (which would wipe motion and block this click).
                if state.motion.last_raw.is_none()
                    && let Some((clip, center)) = clip_to_client(hwnd)
                {
                    state.clip = Some(clip);
                    state.center = Some(recenter(center));
                    // SAFETY: hide cursor inside our focused client area.
                    unsafe {
                        wm::SetCursor(null_mut());
                    }
                }
            } else {
                drop(state);
                acquire(hwnd);
            }
        }
        wm::WM_MOUSEMOVE => {
            if WANTED.load(Relaxed) && lock(&CAPTURE).window != hwnd as usize {
                acquire(hwnd);
            }
        }
        wm::WM_NCDESTROY => {
            MAP_RELEASED.store(false, Relaxed);
            MENU_RELEASED.store(false, Relaxed);
            crate::mapmouse::on_focus_lost();
            release(hwnd);
            if LAST_WINDOW.load(Relaxed) == hwnd as usize {
                LAST_WINDOW.store(0, Relaxed);
            }
            // SAFETY: remove the properties while the title window still exists.
            unsafe {
                wm::RemovePropW(hwnd, w!("victory.pc_controls"));
                wm::RemovePropW(hwnd, w!("victory.driving_keys"));
            }
        }
        wm::WM_EXITSIZEMOVE => acquire(hwnd),
        wm::WM_SIZE if wp == wm::SIZE_MINIMIZED as usize => release(hwnd),
        wm::WM_MOVE | wm::WM_SIZE => {
            let mut state = lock(&CAPTURE);
            if state.window == hwnd as usize {
                if let Some((clip, center)) = clip_to_client(hwnd) {
                    state.clip = Some(clip);
                    state.center = Some(recenter(center));
                }
            } else if WANTED.load(Relaxed) {
                drop(state);
                acquire(hwnd);
            }
        }
        wm::WM_KEYDOWN if wp == 0x1B && lp & (1 << 30) == 0 && !native_input() => {
            if WANTED.swap(false, Relaxed) {
                release(hwnd);
                tracing::info!(captured = false, "mouse look capture released on Esc");
            }
        }
        wm::WM_KEYDOWN
            if wp == usize::from(b'F')
                && lp & (1 << 30) == 0
                && auto_drive()
                && !native_input()
                && !crate::vehicle::active() =>
        {
            let driving = !DRIVING.fetch_xor(true, Relaxed);
            tracing::info!(
                driving,
                "PC controls layout switched by F (enter/exit vehicle)"
            );
            // SAFETY: integer flag on this window.
            unsafe {
                if driving {
                    wm::SetPropW(hwnd, w!("victory.driving_keys"), 1usize as _);
                } else {
                    wm::RemovePropW(hwnd, w!("victory.driving_keys"));
                }
            }
        }
        wm::WM_KEYDOWN if wp == usize::from(VK_F5) && !native_input() => {
            if lp & (1 << 30) == 0 {
                let was_driving = DRIVING.fetch_xor(true, Relaxed);
                let driving = !was_driving;
                tracing::info!(driving, "PC controls layout switched");
                // SAFETY: integer flag on this window.
                unsafe {
                    if was_driving {
                        wm::RemovePropW(hwnd, w!("victory.driving_keys"));
                    } else {
                        wm::SetPropW(hwnd, w!("victory.driving_keys"), 1usize as _);
                    }
                }
            }
            return Some(0);
        }
        wm::WM_KEYDOWN
            if wp == usize::from(VK_F8)
                && lp & (1 << 30) == 0
                && crate::vehicle::auto_center_hook_active() =>
        {
            let _ = crate::vehicle::cycle_auto_center();
            return Some(0);
        }
        wm::WM_KEYDOWN
            if wp == usize::from(VK_F6)
                || wp == usize::from(VK_F2)
                || wp == usize::from(VK_OEM_3) =>
        {
            if lp & (1 << 30) == 0 {
                toggle_capture(hwnd);
            }
            return Some(0);
        }
        wm::WM_SETCURSOR
            if (lp as u16) == wm::HTCLIENT as u16 && lock(&CAPTURE).window == hwnd as usize =>
        {
            // SAFETY: hides the cursor inside our focused client area.
            unsafe {
                wm::SetCursor(null_mut());
            }
            return Some(1);
        }
        _ => (),
    }
    None
}

fn mouse_pad(pressed: u8, right_x: f32, right_y: f32, driving: bool) -> PadState {
    let mut pad = PadState {
        right_x,
        right_y,
        ..PadState::default()
    };
    if pressed & 4 != 0 {
        pad.buttons |= RIGHT_STICK;
    }
    if driving {
        if pressed & 1 != 0 {
            pad.buttons |= LEFT_SHOULDER;
        }
        if pressed & 2 != 0 {
            pad.buttons |= RIGHT_SHOULDER;
        }
    } else {
        pad.left_trigger = f32::from((pressed >> 1) & 1);
        pad.right_trigger = f32::from(pressed & 1);
    }
    pad
}

/// Merges a frame-sampled mouse stick vector onto a non-mouse `base` pad
/// (physical gamepad + held keyboard axes), so deceleration, stops, and
/// direction reversals take effect on the same frame without fighting the
/// mouse's own previous peak (#878), while never clobbering a physical gamepad.
/// When `direct_camera` is true (`mousehook::camera_live()`), the camera look
/// hook already consumed the raw deltas 1:1 so the right stick is left untouched.
pub(super) fn apply_stick(
    pad: PadState,
    stick: [f32; 2],
    native: bool,
    in_menu: bool,
    in_map: bool,
    in_wheel: bool,
) -> PadState {
    apply_stick_with(
        pad,
        stick,
        native,
        in_menu,
        in_map,
        in_wheel,
        crate::mousehook::camera_live(),
        right_stick_mouse_active(),
        crate::mapmouse::active_full(),
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_stick_with(
    mut pad: PadState,
    [right_x, right_y]: [f32; 2],
    native: bool,
    in_menu: bool,
    in_map: bool,
    in_wheel: bool,
    direct_camera: bool,
    right_stick_drag: bool,
    map_mouse_full: bool,
) -> PadState {
    if right_stick_drag || map_mouse_full {
        return pad;
    }
    if native {
        if in_menu && in_map {
            if right_x.abs() > pad.left_x.abs() {
                pad.left_x = right_x;
            }
            if right_y.abs() > pad.left_y.abs() {
                pad.left_y = right_y;
            }
            return pad;
        }
        if in_wheel || in_menu || direct_camera {
            return pad;
        }
        // Never clobber an active physical gamepad's right stick with zero mouse delta.
        if right_x.abs() > pad.right_x.abs() {
            pad.right_x = right_x;
        }
        if right_y.abs() > pad.right_y.abs() {
            pad.right_y = right_y;
        }
        return pad;
    }
    if direct_camera {
        return pad;
    }
    // Replace only the right stick if the keyboard/fallback wasn't holding I/J/K/L,
    // otherwise keep whichever has larger magnitude.
    if right_x.abs() >= pad.right_x.abs() {
        pad.right_x = right_x;
    }
    if right_y.abs() >= pad.right_y.abs() {
        pad.right_y = right_y;
    }
    pad
}

/// Whether the cursor-warp fallback path should harvest `GetCursorPos()` deltas.
/// Only active before any `WM_INPUT` packet arrives in the current capture
/// session (`acquire()` resets `Capture::default()`). Never re-arm on a 250 ms
/// idle timeout: `raw_motion()` leaves the hidden cursor up to ±48 px off-center
/// when the user stops moving, so a timeout fallback double-injects that offset
/// as a post-stop camera jump (#955).
fn raw_fallback_due(last_raw: Option<Instant>) -> bool {
    last_raw.is_none()
}

/// Called by the 8 ms background poll thread: updates keyboard + mouse buttons
/// and cursor-warp fallback WITHOUT draining `pending` raw mouse deltas (which
/// are consumed directly on each game frame by [`sample_for_frame`]).
/// Returns `(base_pad_without_mouse_stick, last_mouse_stick, drained_raw_delta)`.
pub(super) fn read_parts(keys: &[KeyState]) -> (PadState, [f32; 2], (i32, i32)) {
    if victory_core::menu::is_open() {
        let mut state = lock(&CAPTURE);
        state.motion.reset();
        state.wheel = 0;
        state.raw_delta = (0, 0);
        return (PadState::default(), [0.0; 2], (0, 0));
    }
    let driving = if crate::vehicle::active() {
        let d = crate::vehicle::seat() == crate::vehicle::Seat::Driver;
        DRIVING.store(d, Relaxed);
        d
    } else {
        DRIVING.load(Relaxed)
    };
    let keyboard = pc_keyboard(keys, driving);
    let mut state = lock(&CAPTURE);
    let window = state.window as HWND;
    // SAFETY: only the focused title receives physical mouse inputs.
    if window.is_null() || unsafe { wm::GetForegroundWindow() } != window {
        if super::debug_pad() && !state.unattached_logged {
            // SAFETY: plain query.
            let foreground = unsafe { wm::GetForegroundWindow() };
            tracing::info!(
                captured_window = state.window,
                foreground_window = foreground as usize,
                wanted = WANTED.load(Relaxed),
                "mouse pad: not captured, keyboard only"
            );
            state.unattached_logged = true;
        }
        return (keyboard, [0.0; 2], (0, 0));
    }
    state.unattached_logged = false;
    let now = Instant::now();
    // Fallback cursor-warp delta path only when WM_INPUT has never fired in
    // this capture session (e.g. Wayland/XWayland without relative raw input).
    if raw_fallback_due(state.motion.last_raw)
        && let Some(clip) = state.clip
    {
        let center = POINT {
            x: (clip.left + clip.right) / 2,
            y: (clip.top + clip.bottom) / 2,
        };
        let mut pos = POINT::default();
        // SAFETY: query cursor position inside our focused window.
        if unsafe { wm::GetCursorPos(&mut pos) } != 0 {
            let anchor = state.center.unwrap_or(center);
            let (dx, dy) = (pos.x - anchor.x, pos.y - anchor.y);
            if dx != 0 || dy != 0 {
                state.motion.add(dx as f32, dy as f32, now, false);
                state.raw_delta.0 = state.raw_delta.0.saturating_add(dx);
                state.raw_delta.1 = state.raw_delta.1.saturating_add(dy);
                crate::vehicle::note_mouse_motion();
                crate::mousehook::add_motion(dx, dy);
                let actual = recenter(center);
                state.pending_warp = Some((actual.x - pos.x, actual.y - pos.y, now));
                state.center = Some(actual);
            }
        }
    }
    let held = mouse_buttons();
    state.blocked &= held;
    let pressed = held & !state.blocked;
    let raw = std::mem::take(&mut state.raw_delta);
    // Preserve last sampled right stick so 8 ms background polls never zero out
    // the camera stick between game frames.
    let stick = state.motion.last_stick;
    let base = merged(keyboard, mouse_pad(pressed, 0.0, 0.0, driving));
    let pad = apply_stick(base, stick, false, false, false, false);
    if super::debug_pad() && pad != state.last_log {
        let mut held_keys: Vec<u8> = keys.iter().map(|k| k.virtual_key).collect();
        held_keys.sort_unstable();
        tracing::info!(
            pressed,
            blocked = state.blocked,
            driving,
            buttons = format_args!("{:#x}", pad.buttons),
            lt = pad.left_trigger,
            rt = pad.right_trigger,
            keys = ?held_keys,
            "pc mouse pad"
        );
        state.last_log = pad;
    }
    let flags = pad.buttons as usize
        | (usize::from(pad.left_trigger > 0.0) << 16)
        | (usize::from(pad.right_trigger > 0.0) << 17)
        | (usize::from(pad.left_x != 0.0 || pad.left_y != 0.0) << 18)
        | (usize::from(pad.right_x != 0.0 || pad.right_y != 0.0) << 19);
    if flags != state.last_flags {
        // SAFETY: integer flag stored on the current title window.
        unsafe {
            wm::SetPropW(window, w!("victory.pc_buttons"), (flags + 1) as _);
        }
        state.last_flags = flags;
    }
    (base, stick, raw)
}

/// Snapshot mouse buttons, wheel, raw delta, and last camera stick for
/// `VICTORY_NATIVE_INPUT=1` mode (with cursor-warp fallback before WM_INPUT).
pub(super) fn read_native() -> NativeMouse {
    let mut state = lock(&CAPTURE);
    if victory_core::menu::is_open() {
        state.motion.reset();
        state.wheel = 0;
        state.raw_delta = (0, 0);
        return NativeMouse::default();
    }
    let window = state.window as HWND;
    // SAFETY: only the focused title receives physical mouse inputs.
    if window.is_null() || unsafe { wm::GetForegroundWindow() } != window {
        return NativeMouse::default();
    }
    let now = Instant::now();
    if raw_fallback_due(state.motion.last_raw)
        && let Some(clip) = state.clip
    {
        let center = POINT {
            x: (clip.left + clip.right) / 2,
            y: (clip.top + clip.bottom) / 2,
        };
        let mut pos = POINT::default();
        // SAFETY: query cursor position inside our focused window.
        if unsafe { wm::GetCursorPos(&mut pos) } != 0 {
            let anchor = state.center.unwrap_or(center);
            let (dx, dy) = (pos.x - anchor.x, pos.y - anchor.y);
            if dx != 0 || dy != 0 {
                state.motion.add(dx as f32, dy as f32, now, false);
                state.raw_delta.0 = state.raw_delta.0.saturating_add(dx);
                state.raw_delta.1 = state.raw_delta.1.saturating_add(dy);
                crate::vehicle::note_mouse_motion();
                crate::mousehook::add_motion(dx, dy);
                let actual = recenter(center);
                state.pending_warp = Some((actual.x - pos.x, actual.y - pos.y, now));
                state.center = Some(actual);
            }
        }
    }
    let held = mouse_buttons();
    state.blocked &= held;
    let buttons = held & !state.blocked;
    let wheel = std::mem::take(&mut state.wheel);
    let raw = std::mem::take(&mut state.raw_delta);
    let stick = state.motion.last_stick;
    NativeMouse {
        buttons,
        wheel,
        raw,
        stick,
    }
}

/// Called directly from `IGameInput::GetCurrentReading` when the title polls
/// gamepad input for the current frame. Consumes all accumulated mouse deltas
/// since the previous game frame (with `< 4 ms` same-frame coalescing).
/// `base` must be the non-mouse pad state (physical pad + held keyboard axes).
pub(super) fn sample_for_frame(base: PadState) -> PadState {
    let mut state = lock(&CAPTURE);
    if victory_core::menu::is_open() {
        state.motion.reset();
        return base;
    }
    let window = state.window as HWND;
    // SAFETY: foreground window query.
    if window.is_null() || unsafe { wm::GetForegroundWindow() } != window {
        return base;
    }
    let stick = state
        .motion
        .sample_frame(Instant::now(), camera_look_sensitivity(), look_invert_y());
    let native = native_input();
    let in_menu = native && victory_loader::keyboard_events::IN_MENU.load(Relaxed);
    let in_map = native && victory_loader::keyboard_events::IN_MAP.load(Relaxed);
    let in_wheel = native
        && (victory_loader::keyboard_events::IN_WHEEL.load(Relaxed)
            || crate::mousehook::radial_wheel_open());
    apply_stick(base, stick, native, in_menu, in_map, in_wheel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_sync_motion_integrates_and_coalesces_same_frame_reads() {
        let t0 = Instant::now();
        let mut m = Motion::default();
        m.add(10.0, -5.0, t0, true);
        m.add(14.0, -7.0, t0 + Duration::from_millis(10), true);
        let first = m.sample_frame(t0 + Duration::from_millis(33), 1.0, false);
        assert!(first[0] > 0.16 && first[1] > 0.16);
        // Same-frame query (< 4 ms later) sees identical stick deflection.
        let same_frame = m.sample_frame(t0 + Duration::from_millis(34), 1.0, false);
        assert_eq!(same_frame, first);
        // Stopping cleanly returns to zero after one decay bridge frame.
        let _bridge = m.sample_frame(t0 + Duration::from_millis(66), 1.0, false);
        let stopped = m.sample_frame(t0 + Duration::from_millis(100), 1.0, false);
        assert_eq!(stopped, [0.0, 0.0]);
    }

    #[test]
    fn apply_stick_allows_deceleration_stop_and_reversal_without_clobbering_pad() {
        let idle = PadState::default();
        // Fast flick -> slower move -> stop -> reverse all take effect immediately
        // when applied over the non-mouse base pad (#878).
        let fast = apply_stick(idle, [0.85, 0.0], true, false, false, false);
        assert_eq!(fast.right_x, 0.85);
        let slow = apply_stick(idle, [0.30, 0.0], true, false, false, false);
        assert_eq!(slow.right_x, 0.30);
        let stopped = apply_stick(idle, [0.0, 0.0], true, false, false, false);
        assert_eq!(stopped.right_x, 0.0);
        let reversed = apply_stick(idle, [-0.40, 0.25], true, false, false, false);
        assert_eq!((reversed.right_x, reversed.right_y), (-0.40, 0.25));

        // Physical gamepad deflection is preserved when mouse is idle or smaller.
        let physical = PadState {
            right_x: 0.70,
            ..PadState::default()
        };
        assert_eq!(
            apply_stick(physical, [0.0, 0.0], true, false, false, false).right_x,
            0.70
        );
        assert_eq!(
            apply_stick(physical, [-0.40, 0.0], true, false, false, false).right_x,
            0.70
        );
        assert_eq!(
            apply_stick(physical, [-0.90, 0.0], true, false, false, false).right_x,
            -0.90
        );

        // Map mode pans left stick; pause menu and radial wheel leave sticks untouched.
        let map = apply_stick(idle, [0.50, -0.25], true, true, true, false);
        assert_eq!((map.left_x, map.left_y, map.right_x), (0.50, -0.25, 0.0));
        let pause = apply_stick(idle, [0.50, -0.25], true, true, false, false);
        assert_eq!((pause.left_x, pause.right_x), (0.0, 0.0));
        let wheel = apply_stick(idle, [0.50, -0.25], true, false, false, true);
        assert_eq!((wheel.left_x, wheel.right_x), (0.0, 0.0));

        // Direct 1:1 mouse camera, right-stick drag, and full map mouse suppress
        // emulated stick overlay so camera / map never double-turn.
        let direct = apply_stick_with(idle, [0.80, -0.40], true, false, false, false, true, false, false);
        assert_eq!((direct.right_x, direct.right_y), (0.0, 0.0));
        let drag = apply_stick_with(idle, [0.80, -0.40], true, false, false, false, false, true, false);
        assert_eq!((drag.right_x, drag.right_y), (0.0, 0.0));
        let map_full = apply_stick_with(idle, [0.80, -0.40], true, true, true, false, false, false, true);
        assert_eq!((map_full.left_x, map_full.left_y), (0.0, 0.0));
    }

    #[test]
    fn wheel_stick_clears_radial_deadzone_and_holds_direction() {
        let mut ws = WheelStick::default();
        assert_eq!(ws.step((2, 0), 1.0), (0.0, 0.0));
        // Gentle flick to the right (~16 px) clears RAGE's ~0.35 radial wheel deadzone.
        let (rx, ry) = ws.step((16, 0), 1.0);
        assert!(rx >= 0.45 && ry.abs() < 1e-5, "got ({rx}, {ry})");
        // Holding still keeps the selected wedge active.
        assert_eq!(ws.step((0, 0), 1.0), (rx, ry));
        // Diagonal deflection past unit circle stays bit-exact across idle polls (no 1-ULP drift).
        let (dx, dy) = ws.step((100, -100), 1.0);
        for _ in 0..8 {
            let (nx, ny) = ws.step((0, 0), 1.0);
            assert_eq!(nx.to_bits(), dx.to_bits());
            assert_eq!(ny.to_bits(), dy.to_bits());
        }
    }

    #[test]
    fn wheel_notches_handles_standard_and_fine_scrolls() {
        assert_eq!(wheel_notches(120), 1);
        assert_eq!(wheel_notches(-240), -2);
        assert_eq!(wheel_notches(30), 1);
        assert_eq!(wheel_notches(-15), -1);
        assert_eq!(wheel_notches(0), 0);
    }

    #[test]
    fn cursor_fallback_never_rearms_after_wm_input_stops() {
        assert!(raw_fallback_due(None));
        let past = Instant::now() - Duration::from_secs(10);
        assert!(!raw_fallback_due(Some(past)));
    }

    #[test]
    fn mouse_sink_env_and_forwarding_gates() {
        assert!(parse_sink_wanted(None));
        assert!(parse_sink_wanted(Some("")));
        assert!(parse_sink_wanted(Some("1")));
        assert!(!parse_sink_wanted(Some("0")));
        assert!(!parse_sink_wanted(Some(" 0 ")));

        assert!(sink_should_forward(
            true, false, false, false, false, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            false, false, false, false, false, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            true, true, false, false, false, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            true, false, true, false, false, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            true, false, false, true, false, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            true, false, false, false, true, 0x1234, 0x1234
        ));
        assert!(!sink_should_forward(
            true, false, false, false, false, 0, 0
        ));
        assert!(!sink_should_forward(
            true, false, false, false, false, 0x1234, 0x5678
        ));
    }
}

// --- Raw mouse input on a thread of its own -------------------------------------------
//
// With a null target, `WM_INPUT` goes to the title's window and is read only when the title's
// own thread pumps its message queue (in bursts roughly every ~40 ms), leaving alternating
// camera look calls with zero motion and double motion. A hidden `WS_POPUP` window on its own
// `GetMessageW` thread, registered with `RIDEV_INPUTSINK`, receives every packet as it arrives
// and forwards it only while the title window is captured, foreground, and not released by the
// map or F1 menu.

fn parse_sink_wanted(raw: Option<&str>) -> bool {
    raw.map_or(true, |v| v.trim() != "0")
}

/// `VICTORY_MOUSE_SINK=0` keeps raw input on the title's window.
fn sink_wanted() -> bool {
    static WANTED: LazyLock<bool> =
        LazyLock::new(|| parse_sink_wanted(std::env::var("VICTORY_MOUSE_SINK").ok().as_deref()));
    *WANTED
}

fn sink_should_forward(
    captured: bool,
    map_released: bool,
    menu_released: bool,
    menu_open: bool,
    map_open_full: bool,
    target: usize,
    front: usize,
) -> bool {
    captured
        && !map_released
        && !menu_released
        && !menu_open
        && !map_open_full
        && target != 0
        && target == front
}

unsafe extern "system" fn sink_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == wm::WM_INPUT && CAPTURE_ACTIVE.load(Acquire) {
        let target = CAPTURED_WINDOW.load(Relaxed);
        let map_open_full = MAP_OPEN_HINT.load(Relaxed) && !crate::mapmouse::wheel_only();
        // SAFETY: plain foreground query.
        let front = unsafe { wm::GetForegroundWindow() } as usize;
        if sink_should_forward(
            true,
            MAP_RELEASED.load(Relaxed),
            MENU_RELEASED.load(Relaxed),
            victory_core::menu::is_open(),
            map_open_full,
            target,
            front,
        ) {
            raw_motion(target as HWND, lp);
        }
    }
    // SAFETY: default handling of our own window's message (and raw input cleanup).
    unsafe { wm::DefWindowProcW(hwnd, msg, wp, lp) }
}

fn start_sink() -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("victory-mouse-sink".into())
        .spawn(move || {
            // SAFETY: a window class and hidden window owned and pumped by this
            // thread; the device descriptor matches the advertised size.
            unsafe {
                let instance =
                    windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null());
                let mut class: wm::WNDCLASSEXW = std::mem::zeroed();
                class.cbSize = size_of::<wm::WNDCLASSEXW>() as u32;
                class.lpfnWndProc = Some(sink_proc);
                class.hInstance = instance;
                class.lpszClassName = w!("VIctoryMouseSink");
                wm::RegisterClassExW(&class);
                let hwnd = wm::CreateWindowExW(
                    0,
                    w!("VIctoryMouseSink"),
                    w!("VIctoryMouseSink"),
                    wm::WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    instance,
                    null(),
                );
                if hwnd.is_null() {
                    let _ = tx.send(false);
                    return;
                }
                const RIDEV_INPUTSINK: u32 = 0x0000_0100;
                let device = RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 2,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                };
                let ok = RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32)
                    != 0;
                if !ok {
                    wm::DestroyWindow(hwnd);
                    let _ = tx.send(false);
                    return;
                }
                let _ = tx.send(true);
                let mut message: wm::MSG = std::mem::zeroed();
                while wm::GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                    wm::TranslateMessage(&message);
                    wm::DispatchMessageW(&message);
                }
            }
        });
    spawned.is_ok()
        && rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false)
}
