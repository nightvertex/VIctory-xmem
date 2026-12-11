//! Live translucent rounded-corner TrueType statistics HUD (`VICTORY_PANEL=1` or
//! `VICTORY_PANEL=compact` or `fps`).
//!
//! Hotkeys (only while the game window has focus):
//! - `F3` (tap): hide / show.
//! - `Shift+F3`: next mode: full, compact, fps (single-line performance pill).
//! - `F3` held + arrow key: move to the corner in that direction (no wrap-around).
//! - `F3` held + `+`/`=` or `-` (main row or keypad): one size step up or down
//!   (one pixel of character width: about 7-12 %, the same on both axes).
//! - `F3` held + `0`: back to the default scale (`VICTORY_PANEL_SCALE`, else 1).
//! - `F3` held + `R`: reset rolling frame-time lows, hitches, and worst-frame peak.
//!
//! `F1` opens a settings menu over the panel's place (`VICTORY_MENU=0` turns
//! it off): Up/Down select, Left/Right change, Delete clears, `F10`
//! saves and restarts the game, `F1` or
//! Esc closes. It shows and edits the README's settings in `run.conf`
//! (`VICTORY_MENU_FILE`), saved at once; they apply at the next start. The
//! game still receives the keys while the menu is open.
//!
//! Renders real anti-aliased monospace TrueType text (`DejaVu Sans Mono` via GDI
//! into a 32-bit memory DIB) and alpha-blends it into a corner of the swapchain
//! backbuffer with an analytical SDF rounded rectangle, obsidian-glass backdrop
//! (~84% opacity), red-to-orange top brand bar, and hairline border. Every text
//! slot is measured: a value that would not fit is drawn tighter instead of cut.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{PCSTR, PCWSTR, s, w};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_ADD, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_F1, VK_F3, VK_F10, VK_LEFT,
    VK_NUMPAD0, VK_OEM_MINUS, VK_OEM_PLUS, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SUBTRACT, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::{Host, HostList, transition};
use victory_core::menu;

const EVERY: Duration = Duration::from_millis(250);
const GRAPH_BARS: usize = 110;
const WINDOW_SAMPLES: usize = 1200;
const HITCH_MS: f64 = 80.0;
const UPLOADS: usize = 4;

const MODE_HIDDEN: u8 = 0;
const MODE_FULL: u8 = 1;
const MODE_COMPACT: u8 = 2;
/// The settings menu (`F1`; `VICTORY_MENU=0` turns it off): drawn instead of
/// the panel.
const MODE_MENU: u8 = 3;
/// Single-line FPS / frame-time / 1% low pill.
const MODE_FPS: u8 = 4;
const FPS_SIZE: (u32, u32) = (276, 26);
/// The first run's notice, a box at the bottom left.
const MODE_NOTICE: u8 = 5;
const NOTICE_SIZE: (u32, u32) = (360, 82);
/// Width in units, and the most setting rows shown at once (more scroll).
const MENU_WIDE: u32 = 660;
const MENU_ROWS: usize = 22;
/// Units: the title, a row, and the description and footer below the rows.
const MENU_HEAD: u32 = 28;
const MENU_ROW: u32 = 15;
const MENU_FOOT: u32 = 104;

/// The character width in pixels that fits the menu in the window: about
/// 62% of its height and 72% of its width, never under the panel's own size.
fn menu_advance(width: u32, height: u32, rows: usize) -> i32 {
    let (wide, tall) = menu_size(rows);
    let by_height = height as f64 * 0.62 * 6.0 / f64::from(tall);
    let by_width = width as f64 * 0.72 * 6.0 / f64::from(wide);
    (by_height.min(by_width).round() as i32).clamp(base_advance(height), ADVANCE_MAX)
}

/// The menu's size in units for `rows` settings.
fn menu_size(rows: usize) -> (u32, u32) {
    (
        MENU_WIDE,
        MENU_HEAD + MENU_ROW * rows.min(MENU_ROWS) as u32 + MENU_FOOT,
    )
}

/// Layout size in units. One unit is a sixth of a regular-font character's
/// width on both axes, so the panel always scales evenly.
const FULL_SIZE: (u32, u32) = (278, 406);
const COMPACT_SIZE: (u32, u32) = (260, 272);
/// Gap to both screen edges of whichever corner the panel sits in.
const MARGIN: i32 = 12;
/// Character width in pixels, the panel's size, from smallest to largest.
const ADVANCE_MIN: i32 = 5;
const ADVANCE_MAX: i32 = 48;
/// Presents a replaced HUD's resources are kept for before release, so no
/// in-flight command list still reads them.
const RETIRE_AFTER: u32 = 64;

const CORNER_RIGHT: u8 = 1;
const CORNER_BOTTOM: u8 = 2;

const BG_R: u8 = 0;
const BG_G: u8 = 0;
const BG_B: u8 = 0;

const SHADER_SRC: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0, visibility=SHADER_VISIBILITY_PIXEL), DescriptorTable(SRV(t0, numDescriptors=1), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
cbuffer Size : register(b0) { float2 panel_size; float scale; float hdr_mode; };
Texture2D<float4> hud : register(t0);
SamplerState samp : register(s0);

struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };

[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.pos = float4(v.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return v;
}

float3 srgb_to_linear(float3 c) {
    c = saturate(c);
    float3 lo = c / 12.92;
    float3 hi = pow(max((c + 0.055) / 1.055, 0.0), 2.4);
    return (c <= 0.04045) ? lo : hi;
}

float3 bt709_to_bt2020(float3 c) {
    return float3(
        0.6274040 * c.r + 0.3292820 * c.g + 0.0433136 * c.b,
        0.0690970 * c.r + 0.9195400 * c.g + 0.0113612 * c.b,
        0.0163916 * c.r + 0.0880132 * c.g + 0.8955950 * c.b
    );
}

float3 nits_to_pq(float3 nits) {
    float3 y = pow(saturate(nits / 10000.0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), 78.84375);
}

float rounded_box_sdf(float2 p, float2 half_size, float radius) {
    float2 q = abs(p) - half_size + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float2 px = v.uv * panel_size;
    float2 half_size = panel_size * 0.5;
    float sdf = rounded_box_sdf(px - half_size, half_size - 0.5, 7.0 * scale);
    float mask = 1.0 - smoothstep(-0.75, 0.75, sdf);
    if (mask <= 0.001) discard;

    float3 src = hud.SampleLevel(samp, v.uv, 0).rgb;
    float diff = max(src.r, max(src.g, src.b));
    float fg = saturate(diff * 10.0);

    // Pure #000000 anchor with a subtle 4-corner warm obsidian glass sheen
    // (slightly lifted at top-right so the card reads cleanly over dark scenes).
    float3 tl = float3(0.014, 0.011, 0.013);
    float3 tr = float3(0.082, 0.044, 0.040);
    float3 bl = float3(0.000, 0.000, 0.000);
    float3 br = float3(0.030, 0.022, 0.023);
    float3 bg = lerp(lerp(tl, tr, v.uv.x), lerp(bl, br, v.uv.x), v.uv.y);

    // Additive fallback avoids dark anti-aliased glyph halos on the warmer top-right.
    float3 col = saturate(src + bg * (1.0 - fg));
    float alpha = lerp(0.84, 0.99, fg) * mask;

    // Brand top racing stripe: #D91A22 (red) -> #F77502 (orange).
    float3 brand_red = float3(217.0 / 255.0, 26.0 / 255.0, 34.0 / 255.0);
    float3 brand_orange = float3(247.0 / 255.0, 117.0 / 255.0, 2.0 / 255.0);
    float3 brand = lerp(brand_red, brand_orange, smoothstep(0.05, 0.95, v.uv.x));
    float top_bar = (1.0 - smoothstep(1.8 * scale, 2.7 * scale, px.y)) * mask;
    col = lerp(col, brand, top_bar * 0.96);
    alpha = max(alpha, top_bar * 0.96 * mask);

    // Hairline border fading from a warm brand rim near the top to dark carbon.
    float edge = sdf / scale;
    float border = smoothstep(-1.5, -0.55, edge) * (1.0 - smoothstep(-0.35, 0.55, edge));
    float top_glow = 1.0 - smoothstep(0.0, 0.35, v.uv.y);
    float3 border_col = lerp(float3(0.28, 0.24, 0.25), brand, top_glow * 0.65);
    col = lerp(col, border_col, border * 0.68);
    alpha = max(alpha, border * 0.72 * mask);

    if (hdr_mode > 0.5) {
        float3 lin = srgb_to_linear(col);
        if (hdr_mode < 1.5) {
            col = nits_to_pq(bt709_to_bt2020(lin) * 203.0);
        } else {
            col = lin * (203.0 / 80.0);
        }
    }

    return float4(col, alpha);
}
"#;

fn initial_mode() -> u8 {
    match std::env::var("VICTORY_PANEL")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("compact") | Some("2") => MODE_COMPACT,
        Some("fps") => MODE_FPS,
        Some("0") | Some("off") | Some("false") => MODE_HIDDEN,
        _ => MODE_FULL,
    }
}

/// The mode a `VICTORY_PANEL` value names (`full` for anything else).
fn mode_named(value: &str) -> u8 {
    match value.trim() {
        "compact" | "2" => MODE_COMPACT,
        "fps" => MODE_FPS,
        "0" | "off" | "false" => MODE_HIDDEN,
        _ => MODE_FULL,
    }
}

/// Sets the panel's mode now: what the menu's `VICTORY_PANEL` row chose.
fn set_mode(mode: u8) {
    mode_cell().store(mode, Ordering::Relaxed);
    if mode != MODE_HIDDEN {
        last_visible_cell().store(mode, Ordering::Relaxed);
    }
}

fn asked_scale() -> f64 {
    static ASKED: OnceLock<f64> = OnceLock::new();
    *ASKED.get_or_init(|| {
        std::env::var("VICTORY_PANEL_SCALE")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (0.25..=4.0).contains(v))
            .unwrap_or(1.0)
    })
}

/// The resolution-only panel scale in thirds, as before the scale hotkeys:
/// `VICTORY_PANEL_SCALE` included, never below 1.
fn base_thirds(height: u32) -> i32 {
    ((f64::from(height) / 900.0 * asked_scale() * 3.0).round() as i32).clamp(3, 18)
}

/// Default character width in pixels for this output height: six units at
/// the resolution scale (10 px at 1440p).
fn base_advance(height: u32) -> i32 {
    base_thirds(height) * 2
}

/// Character width in pixels the panel is drawn at: the default plus the
/// `F3` +/- steps, one pixel each.
fn advance_for(height: u32) -> i32 {
    let base = base_advance(height);
    BASE_ADVANCE.store(base, Ordering::Relaxed);
    (base + SCALE_STEPS.load(Ordering::Relaxed)).clamp(ADVANCE_MIN, ADVANCE_MAX)
}

fn mode_cell() -> &'static AtomicU8 {
    static MODE: OnceLock<AtomicU8> = OnceLock::new();
    MODE.get_or_init(|| AtomicU8::new(initial_mode()))
}

fn last_visible_cell() -> &'static AtomicU8 {
    static LAST: OnceLock<AtomicU8> = OnceLock::new();
    LAST.get_or_init(|| {
        let init = initial_mode();
        AtomicU8::new(match init {
            MODE_COMPACT | MODE_FPS => init,
            _ => MODE_FULL,
        })
    })
}

/// `CORNER_RIGHT | CORNER_BOTTOM` bits; 0 is top-left.
static CORNER: AtomicU8 = AtomicU8::new(0);

/// `F3` +/- steps from the default size, one pixel of character width each.
static SCALE_STEPS: AtomicI32 = AtomicI32::new(0);
/// The last default character width, to keep the steps within range.
static BASE_ADVANCE: AtomicI32 = AtomicI32::new(10);
/// Set by `F3+R` to clear rolling frame-time lows, hitches, and worst peak.
static RESET_STATS: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
enum Chord {
    Left,
    Right,
    Up,
    Down,
    Grow,
    Shrink,
    Reset,
    ResetStats,
}

/// Keys that act while `F3` is held. `+` shares a key with `=` on US-style
/// layouts (`VK_OEM_PLUS` either way); the keypad keys work too.
const CHORDS: [(u16, Chord); 11] = [
    (VK_LEFT, Chord::Left),
    (VK_RIGHT, Chord::Right),
    (VK_UP, Chord::Up),
    (VK_DOWN, Chord::Down),
    (VK_OEM_PLUS, Chord::Grow),
    (VK_ADD, Chord::Grow),
    (VK_OEM_MINUS, Chord::Shrink),
    (VK_SUBTRACT, Chord::Shrink),
    (b'0' as u16, Chord::Reset),
    (VK_NUMPAD0, Chord::Reset),
    (b'R' as u16, Chord::ResetStats),
];

fn key_down(vk: u16) -> bool {
    // SAFETY: plain Windows key-state query.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

fn foreground_is_ours() -> bool {
    let mut process = 0;
    // SAFETY: plain foreground-window query.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

fn show() {
    if mode_cell().load(Ordering::Relaxed) == MODE_HIDDEN {
        let restore = last_visible_cell().load(Ordering::Relaxed);
        mode_cell().store(restore, Ordering::Relaxed);
    }
}

fn apply(chord: Chord) {
    let corner = CORNER.load(Ordering::Relaxed);
    let steps = SCALE_STEPS.load(Ordering::Relaxed);
    let base = BASE_ADVANCE.load(Ordering::Relaxed);
    let step = |d: i32| {
        let next = (steps + d).clamp(ADVANCE_MIN - base, ADVANCE_MAX - base);
        SCALE_STEPS.store(next, Ordering::Relaxed);
    };
    match chord {
        Chord::Left => CORNER.store(corner & !CORNER_RIGHT, Ordering::Relaxed),
        Chord::Right => CORNER.store(corner | CORNER_RIGHT, Ordering::Relaxed),
        Chord::Up => CORNER.store(corner & !CORNER_BOTTOM, Ordering::Relaxed),
        Chord::Down => CORNER.store(corner | CORNER_BOTTOM, Ordering::Relaxed),
        Chord::Grow => step(1),
        Chord::Shrink => step(-1),
        Chord::Reset => SCALE_STEPS.store(0, Ordering::Relaxed),
        Chord::ResetStats => RESET_STATS.store(true, Ordering::Relaxed),
    }
}

/// The settings menu while it is open.
static MENU: std::sync::Mutex<Option<menu::Menu>> = std::sync::Mutex::new(None);
/// Set when what the menu shows changed.
static MENU_CHANGED: AtomicBool = AtomicBool::new(false);

fn menu_open() -> bool {
    MENU.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

fn menu_file() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_MENU_FILE").map(Into::into)
}

/// Saves the settings and ends the game; with `restart`, `run.sh` starts it
/// again with them.
fn leave(m: &menu::Menu, restart: bool) {
    leave_with(m, restart.then_some(""));
}

/// `leave`, with what the restart flag is to say: nothing, or a benchmark
/// over the settings (`rt:MINUTES`, `nort:MINUTES`).
fn leave_with(m: &menu::Menu, restart: Option<&str>) {
    if let Some(file) = menu_file() {
        let flag = || {
            let Some(r) = restart else { return Ok(()) };
            let state = menu::state_dir().unwrap_or_default();
            std::fs::create_dir_all(&state)?;
            std::fs::write(menu::restart_flag(&state), r)
        };
        if let Err(e) = m.save(&file).and_then(|()| flag()) {
            tracing::warn!(error = %e, "menu: not leaving, the settings or the flag were not written");
            return;
        }
    } else if restart.is_some() {
        return;
    }
    tracing::info!(?restart, "menu: leaving");
    std::process::exit(0);
}

/// Keys of the menu, edge-detected: F1, Esc, Up, Down, Left, Right, Delete,
/// Return, F10.
#[derive(Default)]
struct MenuKeys {
    held: u16,
}

impl MenuKeys {
    fn poll(&mut self) {
        if !menu::enabled() || !foreground_is_ours() {
            self.held = 0;
            return;
        }
        const KEYS: [u16; 9] = [
            VK_F1, VK_ESCAPE, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_DELETE, VK_RETURN, VK_F10,
        ];
        let mut held = 0u16;
        for (i, &vk) in KEYS.iter().enumerate() {
            if key_down(vk) {
                held |= 1 << i;
            }
        }
        let pressed = held & !self.held;
        self.held = held;
        if pressed == 0 {
            return;
        }
        let mut guard = MENU.lock().unwrap_or_else(|e| e.into_inner());
        let open = guard.is_some();
        let toggled = pressed & 1 != 0 || (open && pressed & 2 != 0);
        if toggled {
            menu::set_open(!open);
        }
        if toggled {
            *guard = if open {
                None
            } else {
                Some(menu::Menu::load(
                    &std::path::PathBuf::from(
                        std::env::var_os("VICTORY_MENU_DEFS").unwrap_or_default(),
                    ),
                    &menu_file().unwrap_or_default(),
                    &menu::state_dir().unwrap_or_default(),
                ))
            };
        } else if let Some(m) = guard.as_mut() {
            let mut edited = true;
            match pressed >> 2 {
                p if p & 1 != 0 => m.up(),
                p if p & 2 != 0 => m.down(),
                p if p & 4 != 0 => m.change(-1),
                p if p & 8 != 0 => m.change(1),
                p if p & 16 != 0 => m.reset(),
                p if p & 32 != 0 && m.enter().is_some() => {
                    match m.enter().flatten() {
                        Some(bench) if !bench.is_empty() => leave_with(m, Some(&bench)),
                        flag => leave(m, flag.is_some()),
                    }
                    edited = false;
                }
                p if p & 64 != 0 => {
                    leave(m, true);
                    edited = false;
                }
                _ => edited = false,
            }
            if edited && pressed & 0b1100 == 0 {
                if m.settings
                    .get(m.selected)
                    .is_some_and(|s| s.name == "VICTORY_PANEL")
                {
                    set_mode(mode_named(m.effective(m.selected).0));
                }
                if let Some(path) = menu_file() {
                    if let Err(e) = m.save(&path) {
                        tracing::warn!(error = %e, "menu: settings not saved");
                    }
                }
            }
        }
        MENU_CHANGED.store(true, Ordering::Relaxed);
    }
}

/// `F3` state between frames. A plain `F3` tap hides / shows on release, so
/// that holding it for a chord does not also toggle the panel.
#[derive(Default)]
struct Hotkeys {
    f3: bool,
    chorded: bool,
    held: u16,
}

impl Hotkeys {
    fn poll(&mut self) {
        if !foreground_is_ours() {
            *self = Hotkeys::default();
            return;
        }
        let f3 = key_down(VK_F3);
        let mut held = 0u16;
        for (i, &(vk, _)) in CHORDS.iter().enumerate() {
            if key_down(vk) {
                held |= 1 << i;
            }
        }
        let pressed = held & !self.held;
        self.held = held;

        if f3 && !self.f3 {
            self.chorded = false;
            if key_down(VK_SHIFT) {
                let next = match mode_cell().load(Ordering::Relaxed) {
                    MODE_FULL => MODE_COMPACT,
                    MODE_COMPACT => MODE_FPS,
                    _ => MODE_FULL,
                };
                mode_cell().store(next, Ordering::Relaxed);
                last_visible_cell().store(next, Ordering::Relaxed);
                self.chorded = true;
            }
        }
        if f3 && pressed != 0 {
            for (i, &(_, chord)) in CHORDS.iter().enumerate() {
                if pressed & (1 << i) != 0 {
                    apply(chord);
                }
            }
            show();
            self.chorded = true;
        }
        if !f3 && self.f3 && !self.chorded {
            let cur = mode_cell().load(Ordering::Relaxed);
            if cur == MODE_HIDDEN {
                show();
            } else {
                last_visible_cell().store(cur, Ordering::Relaxed);
                mode_cell().store(MODE_HIDDEN, Ordering::Relaxed);
            }
        }
        self.f3 = f3;
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

// Brand anchors: pure black (#000000), pure white (#FFFFFF), crimson red (#D91A22),
// and vivid orange (#F77502), paired with warm carbon neutrals and complementary /
// split-complementary telemetry accents (signal teal #14C9B8, jade #2ED695,
// electric azure #2EA3F2, amber-gold #FFB340).
const COL_BG: COLORREF = rgb(BG_R, BG_G, BG_B);
const COL_TRACK: COLORREF = rgb(36, 31, 34);
const COL_RULE: COLORREF = rgb(56, 49, 51);
const COL_OTHER: COLORREF = rgb(107, 97, 100);
const COL_DIM: COLORREF = rgb(171, 164, 162);
const COL_TEXT: COLORREF = rgb(244, 242, 242);
const COL_WHITE: COLORREF = rgb(255, 255, 255);
const COL_RED: COLORREF = rgb(217, 26, 34);
const COL_ORANGE: COLORREF = rgb(247, 117, 2);
const COL_AMBER: COLORREF = rgb(255, 179, 64);
const COL_TEAL: COLORREF = rgb(20, 201, 184);
const COL_JADE: COLORREF = rgb(46, 214, 149);
const COL_AZURE: COLORREF = rgb(46, 163, 242);

fn fps_col(fps: f64) -> COLORREF {
    if fps >= 58.0 {
        COL_TEAL
    } else if fps >= 29.0 {
        COL_JADE
    } else if fps >= 20.0 {
        COL_AMBER
    } else if fps >= 14.0 {
        COL_ORANGE
    } else {
        COL_RED
    }
}

fn ms_col(ms: f64) -> COLORREF {
    if ms <= 17.5 {
        COL_TEAL
    } else if ms <= 34.5 {
        COL_JADE
    } else if ms <= 46.0 {
        COL_AMBER
    } else if ms <= 65.0 {
        COL_ORANGE
    } else {
        COL_RED
    }
}

fn pct_col(pct: f64, warn: f64, crit: f64) -> COLORREF {
    if pct >= crit {
        COL_RED
    } else if pct >= warn {
        COL_ORANGE
    } else if pct >= (warn - 10.0).max(0.0) {
        COL_AMBER
    } else {
        COL_JADE
    }
}

fn bar_col(ft_ms: f32, median_ms: f32) -> COLORREF {
    if f64::from(ft_ms) >= HITCH_MS
        || (median_ms > 5.0 && ft_ms > median_ms * 2.2 && ft_ms > 40.0)
    {
        COL_RED
    } else if ft_ms > 50.0 || (median_ms > 5.0 && ft_ms > median_ms * 1.5 && ft_ms > 22.0) {
        COL_ORANGE
    } else if ft_ms > 34.5 {
        COL_AMBER
    } else if ft_ms <= 17.2 {
        COL_TEAL
    } else {
        COL_JADE
    }
}

fn fg_col(tag: &str) -> COLORREF {
    match tag {
        "FG:ON" | "FG:DIRECT" => COL_JADE,
        "FG:IDLE" => COL_AMBER,
        _ => COL_DIM,
    }
}

/// Rolling frame-time tail summary in milliseconds: `[1% low, 0.1% low, longest]`,
/// computed as the mean duration of the slowest 1% and 0.1% of samples (at least
/// one sample each).
fn frame_lows(times: impl ExactSizeIterator<Item = f32>) -> Option<[f64; 3]> {
    let count = times.len();
    if count == 0 {
        return None;
    }
    let mut samples: Vec<f32> = times.collect();
    let one = count.div_ceil(100);
    let tenth = count.div_ceil(1000);
    let descending = |a: &f32, b: &f32| b.total_cmp(a);
    samples.select_nth_unstable_by(one - 1, descending);
    let tail = &mut samples[..one];
    tail.sort_unstable_by(descending);
    let mean = |xs: &[f32]| xs.iter().map(|&v| f64::from(v)).sum::<f64>() / xs.len() as f64;
    Some([mean(tail), mean(&tail[..tenth]), f64::from(tail[0])])
}

/// Stepped frame-time graph ceiling in ms so reference lines stay stable as
/// normal frames scroll past while extreme hitches stay legible.
fn graph_ceiling(peak_ms: f32) -> f32 {
    for &step in &[33.4f32, 50.0, 66.7, 100.0, 150.0, 250.0] {
        if peak_ms <= step {
            return step;
        }
    }
    250.0
}

#[derive(Default)]
struct CpuClock {
    last_wall: Option<Instant>,
    last_proc: u64,
    last_sys_busy: u64,
    last_sys_total: u64,
    proc_pct: f64,
    proc_cores: f64,
    sys_pct: f64,
}

fn ft_u64(ft: FILETIME) -> u64 {
    u64::from(ft.dwLowDateTime) | (u64::from(ft.dwHighDateTime) << 32)
}

impl CpuClock {
    fn sample(&mut self, now: Instant) {
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let (mut si, mut sk, mut su) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: plain Windows timing queries on our own process.
        let ok_p =
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } != 0;
        let ok_s = unsafe { GetSystemTimes(&mut si, &mut sk, &mut su) } != 0;
        let proc_ticks = if ok_p {
            ft_u64(k).saturating_add(ft_u64(u))
        } else {
            0
        };
        let sys_total = if ok_s {
            ft_u64(sk).saturating_add(ft_u64(su))
        } else {
            0
        };
        let sys_busy = if ok_s {
            sys_total.saturating_sub(ft_u64(si))
        } else {
            0
        };
        if let Some(prev) = self.last_wall {
            let wall_ticks = now.duration_since(prev).as_secs_f64() * 1e7;
            if wall_ticks > 1.0 {
                let dp = proc_ticks.saturating_sub(self.last_proc) as f64;
                let cpus = std::thread::available_parallelism().map_or(16, usize::from) as f64;
                self.proc_cores = (dp / wall_ticks).clamp(0.0, cpus);
                self.proc_pct = (self.proc_cores / cpus * 100.0).clamp(0.0, 100.0);
                let dt = sys_total.saturating_sub(self.last_sys_total) as f64;
                let db = sys_busy.saturating_sub(self.last_sys_busy) as f64;
                if dt > 1.0 {
                    self.sys_pct = (db / dt * 100.0).clamp(0.0, 100.0);
                }
            }
        }
        self.last_wall = Some(now);
        self.last_proc = proc_ticks;
        self.last_sys_busy = sys_busy;
        self.last_sys_total = sys_total;
    }
}

pub(super) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

fn system_ram() -> (u64, u64, u64, u32) {
    // SAFETY: plain Windows system memory query.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0, 0, 0);
    }
    (
        m.ullTotalPhys,
        m.ullAvailPhys,
        m.ullAvailPageFile,
        m.dwMemoryLoad,
    )
}

fn gpu_name(host: &Host) -> String {
    let Some(adapter) = host.adapter.as_ref() else {
        return "Host D3D12 GPU".to_owned();
    };
    // SAFETY: plain DXGI descriptor query.
    let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
        return "Host D3D12 GPU".to_owned();
    };
    let end = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    let name = String::from_utf16_lossy(&desc.Description[..end])
        .trim()
        .to_owned();
    if name.is_empty() {
        "Host D3D12 GPU".to_owned()
    } else {
        name
    }
}

/// The CPU's brand string (CPUID leaves `0x8000_0002..=4`), without the
/// trademark marks, ` Processor` and Intel's ` CPU @ <clock>` tail.
fn cpu_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::__cpuid;
            #[allow(unused_unsafe)]
            // SAFETY: CPUID exists on every x86-64 CPU.
            let max = unsafe { __cpuid(0x8000_0000) }.eax;
            if max >= 0x8000_0004 {
                let mut bytes = Vec::with_capacity(48);
                for leaf in 0x8000_0002u32..=0x8000_0004 {
                    #[allow(unused_unsafe)]
                    // SAFETY: leaf checked against the highest extended leaf.
                    let r = unsafe { __cpuid(leaf) };
                    for reg in [r.eax, r.ebx, r.ecx, r.edx] {
                        bytes.extend_from_slice(&reg.to_le_bytes());
                    }
                }
                let raw = String::from_utf8_lossy(&bytes).replace('\0', " ");
                let mut name = raw
                    .replace("(R)", "")
                    .replace("(TM)", "")
                    .replace("(tm)", "");
                if let Some(at) = name.find(" CPU @") {
                    name.truncate(at);
                }
                let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
                let name = name.strip_suffix(" Processor").unwrap_or(&name).to_owned();
                if !name.is_empty() {
                    return name;
                }
            }
        }
        "Unknown CPU".to_owned()
    })
}

/// `AMD Ryzen 7 9800X3D 8-Core` -> `Ryzen 7 9800X3D` (compact line).
fn short_cpu(name: &str) -> &str {
    let trimmed = match name.rsplit_once(' ') {
        Some((head, last)) if last.ends_with("-Core") => head,
        _ => name,
    };
    ["AMD ", "Intel "]
        .iter()
        .find_map(|p| trimmed.strip_prefix(p))
        .unwrap_or(trimmed)
}

/// `AMD Radeon RX 9070 XT (RADV GFX1201)` -> `RX 9070 XT` (compact line).
fn short_gpu(name: &str) -> &str {
    let trimmed = [
        "AMD Radeon ",
        "NVIDIA GeForce ",
        "Intel Arc ",
        "Intel(R) Arc(TM) ",
    ]
    .iter()
    .find_map(|p| name.strip_prefix(p))
    .unwrap_or(name);
    trimmed.split(" (").next().unwrap_or(trimmed)
}

/// Compact byte size: `96M`, `327M`, `2.0G`.
fn fmt_bytes_short(b: u64) -> String {
    let mb = b as f64 / (1u64 << 20) as f64;
    if mb >= 1000.0 {
        format!("{:.1}G", b as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.0}M", mb)
    }
}

/// A counter that stays within five characters: `8420`, `31.9k`, `148k`, `1.3M`.
fn count(n: u64) -> String {
    if n < 10_000 {
        n.to_string()
    } else if n < 100_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else if n < 1_000_000 {
        format!("{}k", (n + 500) / 1000)
    } else {
        format!("{:.1}M", n as f64 / 1e6)
    }
}

/// What renders the title's frame below the output size, and at what scale.
struct Upscaler {
    scale: f32,
    short: &'static str,
}

impl Upscaler {
    /// The title's render size for `output`, rounded down to even (matching
    /// `victory_loader::resolution::apply_even_render_size`).
    fn render_size(&self, output: [u32; 2]) -> [u32; 2] {
        output.map(|v| ((v as f32 * self.scale) as u32) & !1)
    }
}

/// From the switches the loader applies: `VICTORY_XESS` / `VICTORY_FSR`
/// (XeSS or FSR to the output at its preset's scale), else the title's own
/// upscaler at `VICTORY_RENDER_SCALE` (0.5 to 1.0; 2/3 without it, the title's
/// Series X default), served on the host with `VICTORY_XESS_HOST=1` or
/// `VICTORY_FSR_HOST=1`.
fn upscaler() -> &'static Upscaler {
    static IT: OnceLock<Upscaler> = OnceLock::new();
    IT.get_or_init(|| {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_ascii_lowercase());
        let (_label, short_label) = crate::external::upscaler_label();
        let preset = |scale, short_tier| Upscaler {
            scale,
            short: Box::leak(format!("{short_label} {short_tier}").into_boxed_str()),
        };
        match var("VICTORY_XESS").as_deref() {
            Some("aa") => return preset(1.0, "AA"),
            Some("ultra-quality") => return preset(1.0 / 1.3, "UQ"),
            Some("quality") => return preset(2.0 / 3.0, "Q"),
            Some("balanced") => return preset(1.0 / 1.7, "B"),
            Some("performance") => return preset(0.5, "P"),
            _ => {}
        }
        match var("VICTORY_FSR").as_deref() {
            Some("quality") => preset(2.0 / 3.0, "Q"),
            Some("balanced") => preset(1.0 / 1.7, "B"),
            Some("performance") => preset(0.5, "P"),
            _ => {
                let host = var("VICTORY_XESS_HOST").as_deref() == Some("1")
                    || var("VICTORY_FSR_HOST").as_deref() == Some("1");
                Upscaler {
                    scale: var("VICTORY_RENDER_SCALE")
                        .and_then(|v| v.parse::<f32>().ok())
                        .filter(|s| (0.5..=1.0).contains(s))
                        .unwrap_or(2.0 / 3.0),
                    short: if host { short_label } else { "Built in" },
                }
            }
        }
    })
}

#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

const COUNTERS: usize = 11;

impl Counters {
    fn now() -> Counters {
        use super::{CARD_CLOCK_US, PREPARING};
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        let record_ns = crate::copystat::peek(crate::copystat::C::RecordNs);
        #[cfg(not(feature = "diagnostics"))]
        let record_ns = 0;
        Counters([
            super::worked(),                    // 0: submit thread busy us
            get(&CARD_CLOCK_US[0]),             // 1: GPU idle us
            get(&CARD_CLOCK_US[1]),             // 2: GPU idle behind us us
            get(&CARD_CLOCK_US[2]),             // 3: CPU wait on GPU us
            get(&PREPARING[0]),                 // 4: copy prep us
            get(&PREPARING[1]),                 // 5: copy prep bytes
            get(&PREPARING[2]),                 // 6: tex upload us
            get(&PREPARING[3]),                 // 7: tex upload bytes
            get(&crate::shadow::CARD_STATS[0]), // 8: buffer upload bytes
            crate::draw::drawn(),               // 9: draw calls
            record_ns,                          // 10: record ns (diag)
        ])
    }

    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

struct Snapshot {
    fps: f64,
    ms: f64,
    low_1pct_fps: f64,
    low_01pct_fps: f64,
    worst_ms: f64,
    hitches_10s: usize,
    last_hitch: Option<(f64, u64)>,
    output_size: [u32; 2],
    render_size: [u32; 2],
    upscaler: &'static Upscaler,
    mode_tag: String,
    proc_cpu_pct: f64,
    proc_cores: f64,
    sys_cpu_pct: f64,
    c: [f64; COUNTERS],
    dropped: u64,
    overlay_us: f64,
    adapter: String,
    cpu: &'static str,
    vram_used: u64,
    vram_budget: u64,
    shared_used: u64,
    vram_rt: u64,
    vram_tex: u64,
    vram_buf: u64,
    vram_bvh: u64,
    tex_alive_n: u64,
    tex_q_due: u64,
    tex_staging: u64,
    host_lists_alive: u64,
    um_ram: u64,
    um_vram: u64,
    um_inplace: u64,
    um_refused: u64,
    working_bytes: u64,
    sys_total: u64,
    sys_avail: u64,
    mem_load_pct: u32,
    bars_ms: Vec<f32>,
}

struct GdiSurface {
    w: u32,
    h: u32,
    wide: i32,
    /// Width in pixels of ten regular-font characters; a unit is a sixth of
    /// a character on both axes.
    ten_chars: i32,
    dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    font_hero: HFONT,
    font_head: HFONT,
    font_bold: HFONT,
    font_reg: HFONT,
    bits: *const u8,
}

// SAFETY: owned exclusively by `Panel` under the presenter mutex.
unsafe impl Send for GdiSurface {}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        // SAFETY: resources created by `GdiSurface::new`.
        unsafe {
            let _ = SelectObject(self.dc, self.old_bmp);
            let _ = DeleteObject(self.font_hero.into());
            let _ = DeleteObject(self.font_head.into());
            let _ = DeleteObject(self.font_bold.into());
            let _ = DeleteObject(self.font_reg.into());
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

fn make_font(height: i32, weight: i32, face: PCWSTR) -> HFONT {
    // SAFETY: plain GDI TrueType font creation.
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (FIXED_PITCH.0 | FF_MODERN.0) as u32,
            face,
        )
    }
}

fn text_width(dc: HDC, font: HFONT, s: &[u16]) -> i32 {
    let mut size = windows::Win32::Foundation::SIZE::default();
    // SAFETY: valid memory DC and font.
    unsafe {
        let _ = SelectObject(dc, font.into());
        let _ = GetTextExtentPoint32W(dc, s, &mut size);
    }
    size.cx
}

/// A regular font whose characters are `advance` pixels wide (DejaVu Sans
/// Mono's are 0.602 em, rounded by GDI), its em height and the width of ten
/// characters. Falls back to the nearest it found for another face.
fn font_for_advance(dc: HDC, face: PCWSTR, advance: i32) -> (HFONT, i32, i32) {
    let ten: Vec<u16> = "0000000000".encode_utf16().collect();
    let mut height = (advance * 1000 + 301) / 602;
    let mut tried: Option<(HFONT, i32, i32)> = None;
    for _ in 0..4 {
        let font = make_font(height, FW_NORMAL.0 as i32, face);
        let ten_chars = text_width(dc, font, &ten).max(10);
        let got = (ten_chars + 5) / 10;
        let better = tried
            .as_ref()
            .is_none_or(|t| (got - advance).abs() < ((t.2 + 5) / 10 - advance).abs());
        if better {
            if let Some((old, _, _)) = tried.replace((font, height, ten_chars)) {
                // SAFETY: a font this function made and no DC holds selected.
                unsafe {
                    let _ = DeleteObject(old.into());
                }
            }
        } else {
            // SAFETY: as above.
            unsafe {
                let _ = DeleteObject(font.into());
            }
        }
        if got == advance {
            break;
        }
        height += if got < advance { 1 } else { -1 };
    }
    tried.expect("one font was made")
}

impl GdiSurface {
    fn new(wide: u32, tall: u32, advance: i32) -> Option<Self> {
        // SAFETY: self-contained GDI memory DC + top-down 32-bit BGRA DIB section.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let face = w!("DejaVu Sans Mono");
            let (font_reg, em, ten_chars) = font_for_advance(dc, face, advance);
            let font_bold = make_font(em, FW_BOLD.0 as i32, face);
            let font_head = make_font((em * 6 + 2) / 5, FW_BOLD.0 as i32, face);
            let font_hero = make_font((em * 8 + 2) / 5, FW_BOLD.0 as i32, face);
            let unit = |v: u32| ((v as i32 * ten_chars * 2 + 60).div_euclid(120)) as u32;
            let (w, h) = (unit(wide), unit(tall));
            let free = || {
                let _ = DeleteObject(font_hero.into());
                let _ = DeleteObject(font_head.into());
                let _ = DeleteObject(font_bold.into());
                let _ = DeleteObject(font_reg.into());
                let _ = DeleteDC(dc);
            };
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                free();
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                free();
                return None;
            }
            let old_bmp = SelectObject(dc, bmp.into());
            let _ = SetBkMode(dc, TRANSPARENT);
            Some(Self {
                w,
                h,
                wide: wide as i32,
                ten_chars,
                dc,
                bmp,
                old_bmp,
                font_hero,
                font_head,
                font_bold,
                font_reg,
                bits: bits.cast(),
            })
        }
    }

    /// Units (six per regular character, on both axes) to pixels.
    fn px(&self, v: i32) -> i32 {
        (v * self.ten_chars * 2 + 60).div_euclid(120)
    }

    fn fill_px(&self, r: RECT, col: COLORREF) {
        // SAFETY: valid memory DC owned by `self`.
        unsafe {
            let brush = CreateSolidBrush(col);
            FillRect(self.dc, &r, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    fn fill_rect(&self, x0: i32, y0: i32, x1: i32, y1: i32, col: COLORREF) {
        self.fill_px(
            RECT {
                left: self.px(x0),
                top: self.px(y0),
                right: self.px(x1),
                bottom: self.px(y1),
            },
            col,
        );
    }

    /// Draw `s` in a slot `max_w` units wide; returns the drawn width in
    /// units. Text that is too long is first drawn with tighter character
    /// spacing (up to a third of a character each), and cut with "..." only
    /// past that.
    fn text(&self, font: HFONT, x: i32, y: i32, max_w: i32, s: &str, col: COLORREF) -> i32 {
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        if wide.is_empty() {
            return 0;
        }
        let left = self.px(x);
        let avail = self.px(x + max_w) - left;
        let need = text_width(self.dc, font, &wide);
        let n = wide.len() as i32;
        let squeeze = if need > avail {
            ((need - avail + n - 1) / n).min((self.ten_chars / 30).max(1))
        } else {
            0
        };
        // SAFETY: valid memory DC and font owned by `self`.
        unsafe {
            let _ = SelectObject(self.dc, font.into());
            let _ = SetTextColor(self.dc, col);
            SetTextCharacterExtra(self.dc, -squeeze);
            let mut r = RECT {
                left,
                top: self.px(y),
                right: left + avail,
                bottom: self.px(y + 32),
            };
            DrawTextW(
                self.dc,
                &mut wide,
                &mut r,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SetTextCharacterExtra(self.dc, 0);
        }
        let drawn = (need - squeeze * n).min(avail);
        (drawn * 60 + self.ten_chars - 1) / self.ten_chars
    }

    /// Draw `s` right-aligned so its right edge sits flush at `right_x` within
    /// `max_w` units; returns the drawn width in units.
    fn text_right(
        &self,
        font: HFONT,
        right_x: i32,
        y: i32,
        max_w: i32,
        s: &str,
        col: COLORREF,
    ) -> i32 {
        let wide: Vec<u16> = s.encode_utf16().collect();
        if wide.is_empty() || max_w <= 0 {
            return 0;
        }
        let need_px = text_width(self.dc, font, &wide);
        let need_u = ((need_px * 60 + self.ten_chars - 1) / self.ten_chars).min(max_w);
        self.text(font, right_x - need_u, y, need_u, s, col)
    }

    /// Header line for a horizontal metric bar: bold white title and optional
    /// sub-tag on the left, bold value right-aligned at `x + w`.
    fn bar_header(
        &self,
        x: i32,
        y: i32,
        w: i32,
        title: &str,
        tag: Option<(&str, COLORREF)>,
        right: &str,
        right_col: COLORREF,
    ) {
        let right_x = x + w;
        let rw = self.text_right(self.font_bold, right_x, y, (w - 30).max(20), right, right_col);
        let left_lim = (right_x - rw - 6).max(x + 20);
        let tw = self.text(self.font_bold, x, y, left_lim - x, title, COL_WHITE);
        if let Some((t, col)) = tag {
            let tx = x + tw + 6;
            let rem = left_lim - tx;
            if rem > 12 {
                let font = if col == COL_DIM {
                    self.font_reg
                } else {
                    self.font_bold
                };
                self.text(font, tx, y, rem, t, col);
            }
        }
    }

    /// Row of colored legend swatches with an optional right-aligned status tag.
    fn swatch_line(
        &self,
        x: i32,
        y: i32,
        w: i32,
        items: &[(COLORREF, &str, String)],
        right: Option<(&str, COLORREF)>,
        gap: i32,
    ) {
        let right_x = x + w;
        let lim = if let Some((rtxt, rcol)) = right {
            let font = if rcol == COL_DIM {
                self.font_reg
            } else {
                self.font_bold
            };
            let rw = self.text_right(font, right_x, y, w / 2, rtxt, rcol);
            right_x - rw - 6
        } else {
            right_x
        };
        let mut cur = x;
        for (col, lbl, val) in items {
            let rem = lim - cur;
            if rem < 22 {
                break;
            }
            let used = self.legend_swatch(cur, y, rem, *col, lbl, val);
            cur += used + gap;
        }
    }

    /// Stacked horizontal meter bar in `[x, x + w]` × `[y, y + h]`, scaled to
    /// `scale` (at least 1). Segments draw contiguously using cumulative totals
    /// so rounding never leaves gaps; an optional white `mark` marks the budget.
    fn meter(
        &self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: u64,
        segments: &[(u64, COLORREF)],
        mark: Option<u64>,
    ) {
        let left = self.px(x);
        let top = self.px(y);
        let right = self.px(x + w);
        let bottom = self.px(y + h);
        let span = (right - left).max(1);
        self.fill_px(
            RECT {
                left,
                top,
                right,
                bottom,
            },
            COL_TRACK,
        );
        let denom = scale.max(1) as f64;
        let mut acc_bytes = 0u64;
        let mut cur_x = left;
        for &(bytes, col) in segments {
            if bytes == 0 {
                continue;
            }
            acc_bytes = acc_bytes.saturating_add(bytes);
            let next_x = left + ((acc_bytes as f64 / denom).min(1.0) * span as f64).round() as i32;
            let seg_end = next_x.min(right);
            if seg_end > cur_x {
                self.fill_px(
                    RECT {
                        left: cur_x,
                        top,
                        right: seg_end,
                        bottom,
                    },
                    col,
                );
                cur_x = seg_end;
            }
        }
        if let Some(m) = mark.filter(|&v| v > 0) {
            let mx = left + ((m as f64 / denom).min(1.0) * span as f64).round() as i32;
            let tick_w = (self.px(2) - self.px(0)).max(2);
            let mx0 = (mx - tick_w / 2).clamp(left, (right - tick_w).max(left));
            let pad = (self.px(1) - self.px(0)).max(1);
            self.fill_px(
                RECT {
                    left: mx0,
                    top: (top - pad).max(0),
                    right: mx0 + tick_w,
                    bottom: bottom + pad,
                },
                COL_WHITE,
            );
        }
    }

    /// Colored square swatch followed by label and value; returns units consumed.
    fn legend_swatch(
        &self,
        x: i32,
        y: i32,
        max_w: i32,
        col: COLORREF,
        label: &str,
        value: &str,
    ) -> i32 {
        if max_w < 18 {
            return 0;
        }
        self.fill_rect(x, y + 3, x + 4, y + 7, col);
        let u1 = self.text(self.font_reg, x + 7, y, max_w - 7, label, COL_DIM);
        let vx = x + 7 + u1 + 3;
        let rem = (x + max_w - vx).max(0);
        let u2 = if rem > 6 {
            self.text(self.font_reg, vx, y, rem, value, COL_TEXT)
        } else {
            0
        };
        (vx + u2 - x).min(max_w)
    }

    /// Adaptive frame-time bar graph with 16.7 ms / 33.3 ms reference guides and
    /// median-relative spike highlighting. Returns `(width_units, ceiling_ms, median_ms)`.
    fn graph(&self, s: &Snapshot, gx: i32, gy: i32, bars_max: usize, gh: i32) -> (i32, f32, f32) {
        let gw = (bars_max as i32) * 3;
        self.fill_rect(gx, gy, gx + gw, gy + gh, COL_TRACK);
        let skip = s.bars_ms.len().saturating_sub(bars_max);
        let slice = &s.bars_ms[skip..];
        let mut sorted: Vec<f32> = slice.to_vec();
        sorted.sort_by(f32::total_cmp);
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        let peak = sorted.last().copied().unwrap_or(0.0);
        let top_ms = graph_ceiling(peak);

        // Reference guides at 16.7 ms (60 fps) and 33.3 ms (30 fps) when below ceiling.
        for &ref_ms in &[16.67f32, 33.33, 66.67] {
            if ref_ms < top_ms * 0.92 && ref_ms > top_ms * 0.14 {
                let frac = f64::from(ref_ms) / f64::from(top_ms);
                let ry = gy + gh - (frac * f64::from(gh)).round() as i32;
                if ry > gy && ry < gy + gh - 1 {
                    self.fill_rect(gx, ry, gx + gw, ry + 1, COL_RULE);
                }
            }
        }

        let start = bars_max.saturating_sub(slice.len());
        for (i, &ft) in slice.iter().enumerate() {
            let bx = gx + ((start + i) as i32) * 3;
            let frac = (f64::from(ft) / f64::from(top_ms)).clamp(0.05, 1.0);
            let bh = ((frac * f64::from(gh)).round() as i32).clamp(1, gh);
            let col = bar_col(ft, median);
            self.fill_rect(bx, gy + gh - bh, bx + 2, gy + gh, col);
        }
        (gw, top_ms, median)
    }

    fn footer_hints(&self, mut x: i32, y: i32, right_edge: i32, hints: &[(&str, &str)]) {
        for &(key, desc) in hints {
            let rem = right_edge - x;
            if rem < 20 {
                break;
            }
            let u1 = self.text(self.font_bold, x, y, rem, key, COL_ORANGE);
            x += u1 + 3;
            let rem = right_edge - x;
            if rem < 10 {
                break;
            }
            let u2 = self.text(self.font_reg, x, y, rem, desc, COL_DIM);
            x += u2 + 8;
        }
    }

    fn paint(&self, s: &Snapshot, mode: u8) {
        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        let mb = |b: u64| b as f64 / (1u64 << 20) as f64;
        let compact = mode == MODE_COMPACT;
        self.fill_px(
            RECT {
                left: 0,
                top: 0,
                right: self.w as i32,
                bottom: self.h as i32,
            },
            COL_BG,
        );

        let fg_tag = crate::framegen::hud_tag();
        let fcol = fps_col(s.fps);

        if mode == MODE_FPS {
            // Sleek single-line telemetry pill: [status] FPS | ms | 1% | FG or 0.1%
            self.fill_rect(10, 7, 13, 19, fcol);
            let u_fps = self.text(self.font_head, 17, 7, 38, &format!("{:.1}", s.fps), COL_WHITE);
            self.text(self.font_reg, 17 + u_fps + 3, 9, 20, "FPS", COL_DIM);
            self.fill_rect(80, 8, 81, 18, COL_RULE);
            let u_ms = self.text(
                self.font_bold,
                87,
                9,
                34,
                &format!("{:.1}", s.ms),
                ms_col(s.ms),
            );
            self.text(self.font_reg, 87 + u_ms + 3, 9, 14, "ms", COL_DIM);
            self.fill_rect(139, 8, 140, 18, COL_RULE);
            self.text(self.font_reg, 146, 9, 14, "1%", COL_DIM);
            self.text(
                self.font_bold,
                162,
                9,
                30,
                &format!("{:.1}", s.low_1pct_fps),
                fps_col(s.low_1pct_fps),
            );
            self.fill_rect(195, 8, 196, 18, COL_RULE);
            if fg_tag != "FG:OFF" {
                self.text_right(self.font_bold, self.wide - 10, 9, 66, fg_tag, fg_col(fg_tag));
            } else {
                self.text(self.font_reg, 202, 9, 26, "0.1%", COL_DIM);
                self.text(
                    self.font_bold,
                    231,
                    9,
                    35,
                    &format!("{:.1}", s.low_01pct_fps),
                    fps_col(s.low_01pct_fps),
                );
            }
            return;
        }

        let x0 = 10;
        let right_lim = self.wide - 10;
        let cw = right_lim - x0;

        // Compact render -> output target string that fits cleanly in vertical cards.
        let sizes = |upscaler: &str| {
            let [ow, oh] = s.output_size;
            let [rw, rh] = s.render_size;
            if s.render_size == s.output_size {
                format!("{ow}x{oh} [Native]")
            } else {
                format!("{rw}x{rh}->{ow}x{oh} [{upscaler}]")
            }
        };

        let hitch_col = if s.hitches_10s == 0 {
            COL_JADE
        } else {
            COL_RED
        };
        let mode_col = if s.mode_tag.contains("RT") {
            COL_RED
        } else {
            COL_TEAL
        };

        // Shared vertical Hero Header: large FPS + status accent on left,
        // frame time and mode/FG badge stacked flush-right.
        self.fill_rect(x0, 7, x0 + 3, 25, fcol);
        let u_fps = self.text(
            self.font_hero,
            x0 + 8,
            5,
            82,
            &format!("{:.1}", s.fps),
            COL_WHITE,
        );
        self.text(self.font_reg, x0 + 8 + u_fps + 2, 12, 24, "FPS", COL_DIM);

        self.text_right(
            self.font_head,
            right_lim,
            6,
            96,
            &format!("{:.1} ms", s.ms),
            ms_col(s.ms),
        );
        if fg_tag != "FG:OFF" {
            let fg_w = self.text_right(self.font_bold, right_lim, 18, 64, fg_tag, fg_col(fg_tag));
            let dot_w = self.text_right(self.font_reg, right_lim - fg_w - 3, 18, 8, "·", COL_OTHER);
            self.text_right(
                self.font_bold,
                right_lim - fg_w - dot_w - 6,
                18,
                60,
                &s.mode_tag,
                mode_col,
            );
        } else {
            self.text_right(self.font_bold, right_lim, 18, 80, &s.mode_tag, mode_col);
        }

        // Brand + render -> output target subtitle shared across compact and full modes.
        let u_brand = self.text(self.font_bold, x0, 31, 48, "VIctory", COL_ORANGE);
        let sz = sizes(s.upscaler.short);
        self.text_right(
            self.font_bold,
            right_lim,
            31,
            (cw - u_brand - 8).max(40),
            &sz,
            COL_AZURE,
        );
        self.fill_rect(x0, 43, right_lim, 44, COL_RULE);

        // Precompute bar telemetry shared by compact and full vertical layouts.
        let frame_us = (s.ms * 1000.0).max(1.0);
        let gpu_idle = (s.c[1] / 1e3).min(s.ms);
        let gpu_busy = (s.ms - gpu_idle).max(0.0);
        let gpu_behind = (s.c[2] / 1e3).min(gpu_idle);
        let gpu_pct = if s.ms > 0.0 {
            (gpu_busy / s.ms * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let gpu_segments = [
            ((gpu_busy * 1000.0).round() as u64, COL_TEAL),
            ((gpu_behind * 1000.0).round() as u64, COL_ORANGE),
        ];

        let cpu_proc_u = (s.proc_cpu_pct.clamp(0.0, 100.0) * 10.0).round() as u64;
        let cpu_other_pct = (s.sys_cpu_pct - s.proc_cpu_pct).clamp(0.0, 100.0);
        let cpu_other_u = (cpu_other_pct * 10.0).round() as u64;
        let cpu_other_col = if s.sys_cpu_pct >= 92.0 {
            COL_RED
        } else if s.sys_cpu_pct >= 80.0 {
            COL_AMBER
        } else {
            COL_OTHER
        };
        let cpu_segments = [(cpu_proc_u, COL_ORANGE), (cpu_other_u, cpu_other_col)];

        let vram_pct = if s.vram_budget > 0 {
            s.vram_used as f64 * 100.0 / s.vram_budget as f64
        } else {
            0.0
        };
        let vram_named = s
            .vram_tex
            .saturating_add(s.vram_rt)
            .saturating_add(s.vram_buf)
            .saturating_add(s.vram_bvh);
        let vram_other = s.vram_used.saturating_sub(vram_named);
        let vram_scale = s.vram_budget.max(s.vram_used).max(vram_named).max(1);
        let vram_segments = [
            (s.vram_tex, COL_ORANGE),
            (s.vram_rt, COL_TEAL),
            (s.vram_buf, COL_AZURE),
            (s.vram_bvh, COL_RED),
            (vram_other, COL_OTHER),
        ];

        let sys_used = s.sys_total.saturating_sub(s.sys_avail);
        let sys_pct = if s.sys_total > 0 {
            sys_used as f64 * 100.0 / s.sys_total as f64
        } else {
            0.0
        };
        let (pressure, pcol) = if s.mem_load_pct >= 92 || gb(s.sys_avail) < 2.0 {
            ("Critical", COL_RED)
        } else if s.mem_load_pct >= 82 || gb(s.sys_avail) < 4.5 {
            ("Elevated", COL_ORANGE)
        } else {
            ("Normal", COL_JADE)
        };
        let proc_ram = s.working_bytes.min(sys_used);
        let os_ram = sys_used.saturating_sub(proc_ram);
        let os_col = if sys_pct >= 90.0 {
            COL_RED
        } else if sys_pct >= 80.0 {
            COL_ORANGE
        } else {
            COL_OTHER
        };
        let ram_segments = [(proc_ram, COL_AZURE), (os_ram, os_col)];

        let um_total = s.um_vram.saturating_add(s.um_ram);
        let um_vram_pct = if um_total > 0 {
            s.um_vram as f64 * 100.0 / um_total as f64
        } else {
            0.0
        };
        let um_segments = [(s.um_vram, COL_TEAL), (s.um_ram, COL_AMBER)];

        if compact {
            // 1. Adaptive Frame-Time Bar Graph + Header & Lows Strip.
            self.fill_rect(x0, 48, x0 + 2, 55, COL_ORANGE);
            let u_ft = self.text(self.font_bold, x0 + 5, 47, 68, "FRAME TIME", COL_WHITE);
            let (_gw, top_ms, median_ms) = self.graph(s, x0, 59, 80, 26);
            self.text(
                self.font_reg,
                x0 + 5 + u_ft + 4,
                47,
                50,
                &format!("0-{:.0}ms", top_ms),
                COL_DIM,
            );
            let hitch_short = if s.hitches_10s == 0 {
                "0 hitches".to_owned()
            } else {
                format!("{} hitch", s.hitches_10s)
            };
            self.text_right(
                self.font_bold,
                right_lim,
                47,
                (cw - u_ft - 58).max(40),
                &hitch_short,
                hitch_col,
            );

            let mut sx = x0;
            for (lbl, val, col) in [
                ("1%", format!("{:.1}", s.low_1pct_fps), fps_col(s.low_1pct_fps)),
                ("0.1%", format!("{:.1}", s.low_01pct_fps), fps_col(s.low_01pct_fps)),
                ("Max", format!("{:.0}ms", s.worst_ms), ms_col(s.worst_ms)),
                ("Med", format!("{:.1}", median_ms), COL_TEXT),
            ] {
                let u1 = self.text(self.font_reg, sx, 88, (right_lim - sx).max(0), lbl, COL_DIM);
                sx += u1 + 3;
                let u2 = self.text(self.font_bold, sx, 88, (right_lim - sx).max(0), &val, col);
                sx += u2 + 8;
            }
            self.fill_rect(x0, 100, right_lim, 101, COL_RULE);

            // 2. GPU Activity Bar.
            self.bar_header(
                x0,
                104,
                cw,
                "GPU",
                None,
                &format!("{:.0}% · {:.1}ms · {} dr", gpu_pct, gpu_busy, count(s.c[9] as u64)),
                COL_TEAL,
            );
            self.meter(x0, 116, cw, 7, frame_us.round() as u64, &gpu_segments, None);

            // 3. CPU Load Bar.
            self.bar_header(
                x0,
                128,
                cw,
                "CPU",
                None,
                &format!(
                    "{:.0}% ({:.1}c) · {:.0}% sys",
                    s.proc_cpu_pct, s.proc_cores, s.sys_cpu_pct
                ),
                pct_col(s.proc_cpu_pct, 65.0, 85.0),
            );
            self.meter(x0, 140, cw, 7, 1000, &cpu_segments, None);

            // 4. Stacked VRAM Pool Meter.
            self.bar_header(
                x0,
                152,
                cw,
                "VRAM",
                None,
                &format!(
                    "{:.1}/{:.1}G ({:.0}%)",
                    gb(s.vram_used),
                    gb(s.vram_budget),
                    vram_pct
                ),
                pct_col(vram_pct, 82.0, 91.0),
            );
            self.meter(
                x0,
                164,
                cw,
                8,
                vram_scale,
                &vram_segments,
                Some(s.vram_budget),
            );
            self.swatch_line(
                x0,
                175,
                cw,
                &[
                    (COL_ORANGE, "Tex", format!("{:.1}G", gb(s.vram_tex))),
                    (COL_TEAL, "RT", format!("{:.1}G", gb(s.vram_rt))),
                    (COL_AZURE, "Buf", format!("{:.1}G", gb(s.vram_buf))),
                    (COL_RED, "BVH", format!("{:.1}G", gb(s.vram_bvh))),
                ],
                None,
                7,
            );

            // 5. System RAM Meter.
            self.bar_header(
                x0,
                190,
                cw,
                "RAM",
                Some((pressure, pcol)),
                &format!(
                    "{:.1}/{:.1}G ({:.0}%)",
                    gb(sys_used),
                    gb(s.sys_total),
                    sys_pct
                ),
                pct_col(sys_pct, 80.0, 90.0),
            );
            self.meter(
                x0,
                202,
                cw,
                7,
                s.sys_total.max(sys_used).max(1),
                &ram_segments,
                None,
            );
            self.swatch_line(
                x0,
                212,
                cw,
                &[
                    (COL_AZURE, "VIctory", format!("{:.1}G", gb(proc_ram))),
                    (os_col, "OS", format!("{:.1}G", gb(os_ram))),
                ],
                Some((&format!("{:.1}G free", gb(s.sys_avail)), pcol)),
                8,
            );

            // 6. xmem Pool Split Bar.
            self.bar_header(
                x0,
                227,
                cw,
                "XMEM",
                None,
                &format!(
                    "V {:.1}G · R {:.1}G ({:.0}%)",
                    gb(s.um_vram),
                    gb(s.um_ram),
                    um_vram_pct
                ),
                COL_TEAL,
            );
            self.meter(x0, 239, cw, 6, um_total.max(1), &um_segments, None);

            // Hardware Footer.
            self.fill_rect(x0, 250, right_lim, 251, COL_RULE);
            let hw = format!("{} · {}", short_cpu(s.cpu), short_gpu(&s.adapter));
            self.text(self.font_reg, x0, 254, cw, &hw, COL_DIM);
            return;
        }

        // ── Full Mode: Vertical Bar-First Telemetry Card ──
        // ── 1. Frame-Time Sparkline Graph & Pacing ──
        self.fill_rect(x0, 48, x0 + 2, 55, COL_ORANGE);
        let u_ft = self.text(self.font_bold, x0 + 5, 47, 68, "FRAME TIME", COL_WHITE);
        let (_gw, top_ms, median_ms) = self.graph(s, x0, 59, 86, 28);
        self.text(
            self.font_reg,
            x0 + 5 + u_ft + 5,
            47,
            52,
            &format!("0-{:.0}ms", top_ms),
            COL_DIM,
        );
        let hitch_s = match s.last_hitch {
            Some((hms, _ago)) => format!("{} hitch · {:.0}ms", s.hitches_10s, hms),
            None => "0 hitches".to_owned(),
        };
        self.text_right(
            self.font_bold,
            right_lim,
            47,
            (cw - u_ft - 60).max(40),
            &hitch_s,
            hitch_col,
        );

        let mut sx = x0;
        for (lbl, val, col) in [
            ("1%", format!("{:.1}", s.low_1pct_fps), fps_col(s.low_1pct_fps)),
            ("0.1%", format!("{:.1}", s.low_01pct_fps), fps_col(s.low_01pct_fps)),
            ("Max", format!("{:.0}ms", s.worst_ms), ms_col(s.worst_ms)),
            ("Med", format!("{:.1}ms", median_ms), COL_TEXT),
        ] {
            let u1 = self.text(self.font_reg, sx, 90, (right_lim - sx).max(0), lbl, COL_DIM);
            sx += u1 + 3;
            let u2 = self.text(self.font_bold, sx, 90, (right_lim - sx).max(0), &val, col);
            sx += u2 + 9;
        }
        self.fill_rect(x0, 103, right_lim, 104, COL_RULE);

        // ── 2. GPU Activity Bar ──
        self.bar_header(
            x0,
            107,
            cw,
            "GPU",
            None,
            &format!("{:.0}% · {:.1}ms · {} dr", gpu_pct, gpu_busy, count(s.c[9] as u64)),
            COL_TEAL,
        );
        self.meter(x0, 119, cw, 7, frame_us.round() as u64, &gpu_segments, None);
        let up_mb = mb(s.c[8] as u64 + s.c[7] as u64);
        let gpu_right = if s.dropped > 0 {
            (format!("Drop {}", count(s.dropped)), COL_ORANGE)
        } else {
            (format!("{:.0} MB/f", up_mb), COL_DIM)
        };
        let gpu_swatches = if gpu_behind >= 0.2 {
            [
                (COL_TEAL, "Busy", format!("{:.1}ms", gpu_busy)),
                (COL_ORANGE, "Stv", format!("{:.1}ms", gpu_behind)),
            ]
        } else {
            [
                (COL_TEAL, "Busy", format!("{:.1}ms", gpu_busy)),
                (COL_OTHER, "Idle", format!("{:.1}ms", gpu_idle)),
            ]
        };
        self.swatch_line(
            x0,
            129,
            cw,
            &gpu_swatches,
            Some((&gpu_right.0, gpu_right.1)),
            10,
        );

        // ── 3. Submit / Translation Pipeline Bar ──
        let sub_work_us = s.c[0].max(0.0);
        let prep_us = s.c[4].max(0.0).min(sub_work_us);
        let tex_us = s.c[6].max(0.0).min((sub_work_us - prep_us).max(0.0));
        let trn_us = (sub_work_us - prep_us - tex_us).max(0.0);
        let wait_us = s.c[3].max(0.0);
        let sub_total_us = sub_work_us + wait_us;
        let sub_pct = (sub_total_us / frame_us * 100.0).clamp(0.0, 999.0);
        let sub_scale = frame_us.max(sub_total_us).round() as u64;
        let sub_mark = (sub_total_us > frame_us * 1.02).then_some(frame_us.round() as u64);
        let sub_segments = [
            (trn_us.round() as u64, COL_AZURE),
            (prep_us.round() as u64, COL_ORANGE),
            (tex_us.round() as u64, COL_AMBER),
            (wait_us.round() as u64, COL_RED),
        ];
        self.bar_header(
            x0,
            143,
            cw,
            "SUBMIT",
            None,
            &format!("{:.1}/{:.1}ms ({:.0}%)", sub_total_us / 1e3, s.ms, sub_pct),
            pct_col(sub_pct, 75.0, 92.0),
        );
        self.meter(x0, 155, cw, 6, sub_scale.max(1), &sub_segments, sub_mark);
        self.swatch_line(
            x0,
            164,
            cw,
            &[
                (COL_AZURE, "Trn", format!("{:.1}", trn_us / 1e3)),
                (COL_ORANGE, "Prep", format!("{:.1}", s.c[4] / 1e3)),
                (COL_AMBER, "Tex", format!("{:.1}", s.c[6] / 1e3)),
                (COL_RED, "Wait", format!("{:.1}", wait_us / 1e3)),
            ],
            None,
            8,
        );

        // ── 4. CPU Load Bar ──
        self.bar_header(
            x0,
            178,
            cw,
            "CPU",
            None,
            &format!(
                "{:.0}% ({:.1}c) · {:.0}% sys",
                s.proc_cpu_pct, s.proc_cores, s.sys_cpu_pct
            ),
            pct_col(s.proc_cpu_pct, 65.0, 85.0),
        );
        self.meter(x0, 190, cw, 6, 1000, &cpu_segments, None);
        self.swatch_line(
            x0,
            199,
            cw,
            &[
                (COL_ORANGE, "VIctory", format!("{:.0}%", s.proc_cpu_pct)),
                (cpu_other_col, "Sys", format!("{:.0}%", cpu_other_pct)),
            ],
            Some((&format!("HUD {:.0}us", s.overlay_us), COL_DIM)),
            10,
        );
        self.fill_rect(x0, 212, right_lim, 213, COL_RULE);

        // ── 5. VRAM Pool Stacked Meter ──
        let shr_tag = format!("Shr {:.1}G", gb(s.shared_used));
        self.bar_header(
            x0,
            216,
            cw,
            "VRAM",
            Some((&shr_tag, COL_DIM)),
            &format!(
                "{:.1}/{:.1}G ({:.0}%)",
                gb(s.vram_used),
                gb(s.vram_budget),
                vram_pct
            ),
            pct_col(vram_pct, 82.0, 91.0),
        );
        self.meter(
            x0,
            228,
            cw,
            8,
            vram_scale,
            &vram_segments,
            Some(s.vram_budget),
        );
        self.swatch_line(
            x0,
            239,
            cw,
            &[
                (COL_ORANGE, "Tex", format!("{:.1}G", gb(s.vram_tex))),
                (COL_TEAL, "RT", format!("{:.1}G", gb(s.vram_rt))),
                (COL_AZURE, "Buf", format!("{:.1}G", gb(s.vram_buf))),
                (COL_RED, "BVH", format!("{:.1}G", gb(s.vram_bvh))),
            ],
            None,
            8,
        );

        // ── 6. System RAM Stacked Meter ──
        self.bar_header(
            x0,
            253,
            cw,
            "RAM",
            Some((pressure, pcol)),
            &format!(
                "{:.1}/{:.1}G ({:.0}%)",
                gb(sys_used),
                gb(s.sys_total),
                sys_pct
            ),
            pct_col(sys_pct, 80.0, 90.0),
        );
        self.meter(
            x0,
            265,
            cw,
            7,
            s.sys_total.max(sys_used).max(1),
            &ram_segments,
            None,
        );
        self.swatch_line(
            x0,
            275,
            cw,
            &[
                (COL_AZURE, "VIctory", format!("{:.1}G", gb(proc_ram))),
                (os_col, "OS", format!("{:.1}G", gb(os_ram))),
            ],
            Some((&format!("{:.1}G free", gb(s.sys_avail)), pcol)),
            10,
        );
        self.fill_rect(x0, 288, right_lim, 289, COL_RULE);

        // ── 7. xmem Unified Pool Split Bar ──
        let um_col = if um_vram_pct >= 25.0 {
            COL_TEAL
        } else {
            COL_AMBER
        };
        self.bar_header(
            x0,
            292,
            cw,
            "XMEM",
            None,
            &format!("{:.1}G · {:.0}% VRAM", gb(um_total), um_vram_pct),
            um_col,
        );
        self.meter(x0, 304, cw, 7, um_total.max(1), &um_segments, None);
        let map_status = if s.um_refused == 0 {
            (format!("{} dir", count(s.um_inplace)), COL_JADE)
        } else {
            (
                format!("{}/{} ref", count(s.um_inplace), count(s.um_refused)),
                COL_ORANGE,
            )
        };
        self.swatch_line(
            x0,
            314,
            cw,
            &[
                (COL_TEAL, "VRAM", format!("{:.1}G", gb(s.um_vram))),
                (COL_AMBER, "RAM", format!("{:.1}G", gb(s.um_ram))),
            ],
            Some((&map_status.0, map_status.1)),
            10,
        );
        self.fill_rect(x0, 327, right_lim, 328, COL_RULE);

        // ── 8. Texture Streaming & Host Lists Micro-Strip ──
        let lists_w = self.text_right(
            self.font_reg,
            right_lim,
            331,
            72,
            &format!("{} lists", count(s.host_lists_alive)),
            COL_DIM,
        );
        let tex_lim = right_lim - lists_w - 6;
        let mut tx = x0;
        tx += self.text(self.font_bold, tx, 331, 24, "TEX", COL_DIM) + 5;
        tx += self.text(
            self.font_reg,
            tx,
            331,
            (tex_lim - tx).max(0),
            &count(s.tex_alive_n),
            COL_TEXT,
        ) + 4;
        tx += self.text(self.font_reg, tx, 331, 8, "·", COL_OTHER) + 4;
        let due_col = if s.tex_q_due > 400 {
            COL_ORANGE
        } else {
            COL_JADE
        };
        tx += self.text(
            self.font_bold,
            tx,
            331,
            (tex_lim - tx).max(0),
            &format!("{} due", count(s.tex_q_due)),
            due_col,
        ) + 4;
        tx += self.text(self.font_reg, tx, 331, 8, "·", COL_OTHER) + 4;
        self.text(
            self.font_reg,
            tx,
            331,
            (tex_lim - tx).max(0),
            &format!("{} stg", fmt_bytes_short(s.tex_staging)),
            COL_DIM,
        );

        // ── Hardware Lines & Two-Row Keycap Footer ──
        self.fill_rect(x0, 343, right_lim, 344, COL_RULE);
        self.text(self.font_bold, x0, 347, 22, "CPU", COL_ORANGE);
        self.text(self.font_reg, x0 + 25, 347, cw - 25, s.cpu, COL_TEXT);
        self.text(self.font_bold, x0, 358, 22, "GPU", COL_ORANGE);
        self.text(self.font_reg, x0 + 25, 358, cw - 25, &s.adapter, COL_TEXT);

        self.fill_rect(x0, 371, right_lim, 372, COL_RULE);
        self.footer_hints(
            x0,
            375,
            right_lim,
            &[("F3", "hide"), ("Shift+F3", "mode"), ("F3+R", "reset")],
        );
        self.footer_hints(
            x0,
            387,
            right_lim,
            &[
                ("F1", "cfg"),
                ("F3+Arrows", "corner"),
                ("F3+ +/-/0", "size"),
            ],
        );
    }

    /// What a first run is doing and what happens next.
    fn paint_notice(&self, known: usize, idle: u64) {
        let wide = NOTICE_SIZE.0 as i32;
        self.fill_px(
            RECT {
                left: 0,
                top: 0,
                right: self.w as i32,
                bottom: self.h as i32,
            },
            COL_BG,
        );
        let room = wide - 20;
        let title = "First run: learning the game's pipelines";
        self.text(self.font_bold, 10, 7, room, title, COL_ORANGE);
        let quiet = crate::pipeline::known::FIRST_RUN_QUIET.as_secs();
        let mut now = format!("{} found.", count(known as u64));
        // Once new ones stop for a moment: the time left.
        if idle >= 5
            && crate::pipeline::known::first_run_over(
                known,
                crate::pipeline::known::FIRST_RUN_QUIET,
            )
        {
            now += &format!(" Restarting in {} s.", quiet.saturating_sub(idle));
        }
        self.text(self.font_bold, 10, 21, room, &now, COL_TEAL);
        for (i, line) in [
            "Do not press anything or close the game.",
            "It restarts by itself, prepares them (several",
            "minutes) and opens again, ready to play.",
        ]
        .iter()
        .enumerate()
        {
            self.text(self.font_reg, 10, 35 + 14 * i as i32, room, line, COL_TEXT);
        }
    }

    /// The settings menu: a row for each setting (scrolling past
    /// `MENU_ROWS`), the selected one marked and described below, and how
    /// to use it in the footer.
    fn paint_menu(&self, m: &menu::Menu, saved: bool) {
        let wide = MENU_WIDE as i32;
        self.fill_px(
            RECT {
                left: 0,
                top: 0,
                right: self.w as i32,
                bottom: self.h as i32,
            },
            COL_BG,
        );
        self.fill_rect(10, 7, 13, 19, COL_ORANGE);
        self.text(self.font_head, 17, 6, 300, "Settings", COL_WHITE);
        let lines = m.lines();
        let at = lines
            .iter()
            .position(|l| *l == menu::Line::Row(m.selected))
            .unwrap_or(0);
        let shown = lines.len().min(MENU_ROWS);
        let first = at.saturating_sub(shown - 1).min(lines.len() - shown);
        let count = format!("{}/{}", m.selected + 1, m.rows());
        self.text_right(self.font_reg, wide - 10, 8, 70, &count, COL_DIM);
        let mut y = MENU_HEAD as i32;
        for line in &lines[first..first + shown] {
            let i = match *line {
                menu::Line::Row(i) => i,
                menu::Line::Header(name) => {
                    self.fill_rect(10, y + 1, 13, y + 9, COL_ORANGE);
                    self.text(self.font_bold, 17, y, wide - 26, name, COL_ORANGE);
                    y += MENU_ROW as i32;
                    continue;
                }
                menu::Line::Blank => {
                    y += MENU_ROW as i32;
                    continue;
                }
            };
            let chosen = i == m.selected;
            if let Some(action) = m.action_at(i) {
                if chosen {
                    self.fill_rect(4, y - 1, wide - 4, y + 14, COL_TRACK);
                    self.fill_rect(4, y - 1, 7, y + 14, COL_RED);
                    self.text(self.font_bold, 9, y, 10, ">", COL_ORANGE);
                }
                let col = if chosen { COL_ORANGE } else { COL_DIM };
                self.text(self.font_bold, 20, y, 290, action.label(), col);
                if let Some(value) = m.action_value(action) {
                    let value = format!("< {value} >");
                    let col = if chosen { COL_TEAL } else { COL_JADE };
                    self.text(self.font_reg, 320, y, 330, &value, col);
                }
                y += MENU_ROW as i32;
                continue;
            }
            let (val, default) = m.effective(i);
            let (val, col) = match (val.is_empty(), default) {
                _ if m.attention_for(i).is_some() => ("! needs attention".to_owned(), COL_RED),
                (true, _) => ("not set".to_owned(), COL_DIM),
                (false, true) => (format!("{val} (default)"), COL_DIM),
                (false, false) => (val.to_owned(), if chosen { COL_TEAL } else { COL_JADE }),
            };
            if chosen {
                self.fill_rect(4, y - 1, wide - 4, y + 14, COL_TRACK);
                self.fill_rect(4, y - 1, 7, y + 14, COL_RED);
                self.text(self.font_bold, 9, y, 10, ">", COL_ORANGE);
            }
            let label = if chosen { COL_WHITE } else { COL_DIM };
            self.text(self.font_reg, 20, y, 290, &m.settings[i].label, label);
            self.text(self.font_reg, 320, y, 330, &val, col);
            y += MENU_ROW as i32;
        }
        self.fill_rect(10, y + 3, wide - 10, y + 4, COL_RULE);
        let help = match (m.settings.get(m.selected), m.action()) {
            (Some(_), _) if m.attention_for(m.selected).is_some() => {
                m.attention_for(m.selected).unwrap_or_default()
            }
            (Some(s), _) => s.help.as_str(),
            (None, Some(a)) => a.help(),
            _ => "",
        };
        // Three lines of description, in characters of six units.
        let width = (wide - 20) as usize / 6 - 2;
        for (i, line) in menu::wrap(help, width, 3).iter().enumerate() {
            self.text(
                self.font_reg,
                10,
                y + 8 + 14 * i as i32,
                wide - 20,
                line,
                COL_TEXT,
            );
        }
        if let Some(s) = m.settings.get(m.selected) {
            let note = format!("Changes the setting: {}", s.name);
            self.text(self.font_reg, 10, y + 52, wide - 20, &note, COL_TEAL);
        }
        let footer = if saved {
            "Up/Down select  Left/Right change  Del reset  Enter apply  F10 save and restart  F1 close"
        } else {
            "VICTORY_MENU_FILE is not set: changes are not saved"
        };
        self.text(self.font_reg, 10, y + 68, wide - 20, footer, COL_DIM);
        self.text(
            self.font_reg,
            10,
            y + 82,
            wide - 20,
            "Changes are saved at once; they apply when the game restarts.",
            COL_ORANGE,
        );
    }

    fn copy_to_upload(&self, dst: *mut u8, pitch: usize) {
        let row_bytes = (self.w as usize) * 4;
        // SAFETY: `self.bits` is a top-down `w * h * 4` BGRA DIB and `dst` is `pitch * h`.
        unsafe {
            for y in 0..self.h as usize {
                std::ptr::copy_nonoverlapping(
                    self.bits.add(y * row_bytes),
                    dst.add(y * pitch),
                    row_bytes,
                );
            }
        }
    }
}

fn compile_shader(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: static HLSL source and entry names.
    unsafe {
        D3DCompile(
            SHADER_SRC.as_ptr().cast(),
            SHADER_SRC.len(),
            s!("victory-hud"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

struct GpuHud {
    format: DXGI_FORMAT,
    mode: u8,
    advance: i32,
    w: u32,
    h: u32,
    pitch: u32,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    srv_heap: ID3D12DescriptorHeap,
    texture: ID3D12Resource,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    gdi: GdiSurface,
    turn: usize,
    fresh: bool,
    initialized: bool,
}

// SAFETY: free-threaded D3D12 resources + GdiSurface accessed only under presenter lock.
unsafe impl Send for GpuHud {}

impl GpuHud {
    fn new(host: &Host, format: DXGI_FORMAT, mode: u8, advance: i32) -> Option<Self> {
        let (wide, tall) = match mode {
            MODE_NOTICE => NOTICE_SIZE,
            MODE_COMPACT => COMPACT_SIZE,
            MODE_FPS => FPS_SIZE,
            MODE_MENU => menu_size(
                MENU.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map_or(1, |m| m.lines().len()),
            ),
            _ => FULL_SIZE,
        };
        let gdi = GdiSurface::new(wide, tall, advance)?;
        let (w, h) = (gdi.w, gdi.h);
        let vs = compile_shader(s!("vs"), s!("vs_5_1")).ok()?;
        let ps = compile_shader(s!("ps"), s!("ps_5_1")).ok()?;
        let pitch = (w * 4).next_multiple_of(256);
        let upload_bytes = u64::from(pitch) * u64::from(h);
        let uploads = (0..UPLOADS)
            .map(|_| host.upload_buffer(upload_bytes))
            .collect::<Option<Vec<_>>>()?;
        // SAFETY: plain D3D12 pipeline, texture, and SRV heap creation.
        unsafe {
            let device = &host.device;
            let bytes = |b: &ID3DBlob| {
                std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
            };
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes(&vs)).ok()?;
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                LogicOpEnable: false.into(),
                SrcBlend: D3D12_BLEND_SRC_ALPHA,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                LogicOp: D3D12_LOGIC_OP_NOOP,
                RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let pso = device.CreateGraphicsPipelineState(&desc).ok()?;

            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let tex_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(w),
                Height: h,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                ..Default::default()
            };
            let mut texture: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &tex_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut texture,
                )
                .ok()?;
            let texture = texture?;

            let srv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            device.CreateShaderResourceView(
                &texture,
                None,
                srv_heap.GetCPUDescriptorHandleForHeapStart(),
            );

            Some(Self {
                format,
                mode,
                advance,
                w,
                h,
                pitch,
                root,
                pso,
                srv_heap,
                texture,
                uploads,
                gdi,
                turn: 0,
                fresh: false,
                initialized: false,
            })
        }
    }

    fn update(&mut self, snapshot: Option<&Snapshot>) {
        if self.mode == MODE_MENU {
            let guard = MENU.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(m) = guard.as_ref() {
                self.gdi.paint_menu(m, menu_file().is_some());
            }
        } else if let Some(snapshot) = snapshot {
            self.gdi.paint(snapshot, self.mode);
        }
        self.upload();
    }

    /// Hands what was painted to the next `blit`.
    fn upload(&mut self) {
        self.turn = (self.turn + 1) % UPLOADS;
        self.gdi
            .copy_to_upload(self.uploads[self.turn].1, self.pitch as usize);
        self.fresh = true;
    }
}

/// Copies a freshly painted HUD to its texture and draws it on `back` at `x`,
/// `y`.
fn blit(
    gpu: &mut GpuHud,
    host: &Host,
    list: &HostList,
    back: &ID3D12Resource,
    (x, y): (i32, i32),
    (draw_w, draw_h): (u32, u32),
) {
    let cmd = &list.list;
    // SAFETY: open command list, live backbuffer in COPY_DEST, live HUD resources.
    unsafe {
        if std::mem::take(&mut gpu.fresh) {
            if gpu.initialized {
                cmd.ResourceBarrier(&[transition(
                    &gpu.texture,
                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&gpu.uploads[gpu.turn].0),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            Width: gpu.w,
                            Height: gpu.h,
                            Depth: 1,
                            RowPitch: gpu.pitch,
                        },
                    },
                },
            };
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&gpu.texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            cmd.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            cmd.ResourceBarrier(&[transition(
                &gpu.texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            )]);
            gpu.initialized = true;
        }

        cmd.ResourceBarrier(&[transition(
            back,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        )]);
        let rtv = host.rtv(Some(back), None);
        cmd.OMSetRenderTargets(1, Some(&rtv), false, None);
        cmd.SetDescriptorHeaps(&[Some(gpu.srv_heap.clone())]);
        cmd.SetGraphicsRootSignature(&gpu.root);
        cmd.SetPipelineState(&gpu.pso);
        let hdr_mode: f32 = if crate::host::hdr() {
            match gpu.format {
                DXGI_FORMAT_R10G10B10A2_UNORM => 1.0,
                DXGI_FORMAT_R16G16B16A16_FLOAT => 2.0,
                _ => 0.0,
            }
        } else {
            0.0
        };
        let dims = [
            draw_w as f32,
            draw_h as f32,
            gpu.gdi.ten_chars as f32 / 60.0,
            hdr_mode,
        ];
        cmd.SetGraphicsRoot32BitConstants(0, 4, dims.as_ptr().cast(), 0);
        cmd.SetGraphicsRootDescriptorTable(1, gpu.srv_heap.GetGPUDescriptorHandleForHeapStart());
        cmd.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: draw_w as f32,
            Height: draw_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        cmd.RSSetScissorRects(&[RECT {
            left: x,
            top: y,
            right: x + draw_w as i32,
            bottom: y + draw_h as i32,
        }]);
        cmd.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        cmd.DrawInstanced(3, 1, 0, 0);
        cmd.ResourceBarrier(&[transition(
            back,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
    }
}

pub(super) struct Panel {
    since: Instant,
    frames: u32,
    last: Instant,
    worst: f64,
    cost: Duration,
    before: Counters,
    cpu: CpuClock,
    frame_times_ms: VecDeque<f32>,
    hitches: VecDeque<Instant>,
    last_hitch: Option<(f64, Instant)>,
    adapter: Option<String>,
    output_size: [u32; 2],
    snapshot: Option<Snapshot>,
    changed: bool,
    gpu: Option<GpuHud>,
    /// Replaced HUDs and the presents since, released after `RETIRE_AFTER`.
    retired: Vec<(GpuHud, u32)>,
    /// The (format, mode, scale) a HUD failed to build for; not retried.
    failed: Option<(DXGI_FORMAT, u8, i32)>,
    /// The first run's notice, and the second its text is of.
    notice: Option<(GpuHud, u64)>,
    keys: Hotkeys,
    menu_keys: MenuKeys,
}

/// The corner a `VICTORY_PANEL_LOCATION` value names: `top-left`, `top-right`,
/// `bottom-left` or `bottom-right` (case-insensitive; `-`, `_` and spaces are
/// ignored; `tl`/`tr`/`bl`/`br` also work). `None` for anything else.
fn corner_named(value: &str) -> Option<u8> {
    let key: String = value
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .flat_map(char::to_lowercase)
        .collect();
    match key.as_str() {
        "topleft" | "tl" => Some(0),
        "topright" | "tr" => Some(CORNER_RIGHT),
        "bottomleft" | "bl" => Some(CORNER_BOTTOM),
        "bottomright" | "br" => Some(CORNER_RIGHT | CORNER_BOTTOM),
        _ => None,
    }
}

/// Sets the starting corner from `VICTORY_PANEL_LOCATION`, once. A missing or
/// unrecognised value leaves the default (top left).
fn init_location() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Ok(value) = std::env::var("VICTORY_PANEL_LOCATION") else {
            return;
        };
        match corner_named(&value) {
            Some(corner) => CORNER.store(corner, Ordering::Relaxed),
            None => tracing::warn!(
                value = value.trim(),
                "VICTORY_PANEL_LOCATION: expected topleft(tl), topright(tr), bottomleft(bl) or bottomright(br)"
            ),
        }
    });
}

impl Panel {
    pub(super) fn new() -> Panel {
        let now = Instant::now();
        init_location();
        Panel {
            since: now,
            frames: 0,
            last: now,
            worst: 0.0,
            cost: Duration::ZERO,
            before: Counters::default(),
            cpu: CpuClock::default(),
            frame_times_ms: VecDeque::with_capacity(WINDOW_SAMPLES + 8),
            hitches: VecDeque::new(),
            last_hitch: None,
            adapter: None,
            output_size: [2560, 1440],
            snapshot: None,
            changed: false,
            gpu: None,
            retired: Vec::new(),
            failed: None,
            notice: None,
            keys: Hotkeys::default(),
            menu_keys: MenuKeys::default(),
        }
    }

    pub(super) fn frame(&mut self, line: bool) {
        self.keys.poll();
        self.menu_keys.poll();
        if menu_open() {
            self.frames = 0;
            return;
        }
        let mode = mode_cell().load(Ordering::Relaxed);
        if mode == MODE_HIDDEN {
            self.frames = 0;
            return;
        }
        if RESET_STATS.swap(false, Ordering::Relaxed) {
            self.frame_times_ms.clear();
            self.hitches.clear();
            self.last_hitch = None;
            self.worst = 0.0;
        }
        let now = Instant::now();
        if self.frames == 0 && now.saturating_duration_since(self.last) > 2 * EVERY {
            self.since = now;
            self.last = now;
            self.worst = 0.0;
            self.before = Counters::now();
            self.cpu.sample(now);
            self.frames = 0;
        }
        let dt_ms = now.saturating_duration_since(self.last).as_secs_f64() * 1e3;
        self.last = now;
        if self.frames > 0 && dt_ms > 0.05 && dt_ms < 5000.0 {
            self.worst = self.worst.max(dt_ms);
            if self.frame_times_ms.len() >= WINDOW_SAMPLES {
                self.frame_times_ms.pop_front();
            }
            self.frame_times_ms.push_back(dt_ms as f32);
            if dt_ms >= HITCH_MS {
                self.hitches.push_back(now);
                self.last_hitch = Some((dt_ms, now));
            }
        }
        while self
            .hitches
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(10))
        {
            self.hitches.pop_front();
        }
        self.frames += 1;

        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames.max(1));
        let secs = elapsed.as_secs_f64().max(1e-4);
        let ms = secs * 1e3 / frames;
        let fps = 1e3 / ms.max(0.001);

        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;

        self.cpu.sample(now);

        let (low_1pct_fps, low_01pct_fps, window_max_ms) =
            match frame_lows(self.frame_times_ms.iter().copied()) {
                Some([one, tenth, max_ms]) => (
                    1e3 / one.max(0.001),
                    1e3 / tenth.max(0.001),
                    max_ms,
                ),
                None => (fps, fps, ms),
            };

        let (working_bytes, _) = process_memory();
        let [vram_budget, vram_used, _, shared_used] = host.video_memory().unwrap_or_default();
        let (sys_total, sys_avail, _, mem_load_pct) = system_ram();
        let tex_alive_n = crate::resource::HOST_TEXTURES[0].load(Ordering::Relaxed);
        let all_tex = crate::resource::HOST_TEXTURES[1].load(Ordering::Relaxed);
        let filled_tex = crate::resource::KINDS[1].load(Ordering::Relaxed);
        let vram_rt = all_tex.saturating_sub(filled_tex);
        let pool_bytes = crate::pool::memory()[0] << 20;
        let vram_tex = filled_tex.max(pool_bytes);
        let [vram_buf, vram_bvh] = crate::shadow::vram_breakdown();
        let tex_q_due = crate::draw::HEAP_TEXTURES_QUEUE[1].load(Ordering::Relaxed);
        let tex_staging = crate::texture::live_staging_bytes();
        let host_lists_alive = super::ALIVE[0].load(Ordering::Relaxed);
        let (um_ram, um_vram, um_inplace, um_refused) = crate::um::panel_counts();
        let adapter = self.adapter.get_or_insert_with(|| gpu_name(host)).clone();

        let mode_tag = if crate::pipeline::builder_runs() {
            "xmem RT".to_owned()
        } else {
            "xmem".to_owned()
        };
        let upscaler = upscaler();

        let bars_start = self.frame_times_ms.len().saturating_sub(GRAPH_BARS);
        let bars_ms: Vec<f32> = self
            .frame_times_ms
            .iter()
            .skip(bars_start)
            .copied()
            .collect();
        let overlay_us = self.cost.as_secs_f64() * 1e6 / frames;

        self.snapshot = Some(Snapshot {
            fps,
            ms,
            low_1pct_fps,
            low_01pct_fps,
            worst_ms: window_max_ms.max(self.worst).max(ms),
            hitches_10s: self.hitches.len(),
            last_hitch: self
                .last_hitch
                .map(|(hms, at)| (hms, now.saturating_duration_since(at).as_secs())),
            output_size: self.output_size,
            render_size: upscaler.render_size(self.output_size),
            upscaler,
            mode_tag,
            proc_cpu_pct: self.cpu.proc_pct,
            proc_cores: self.cpu.proc_cores,
            sys_cpu_pct: self.cpu.sys_pct,
            c,
            dropped: crate::draw::dropped_now(),
            overlay_us,
            adapter,
            cpu: cpu_name(),
            vram_used,
            vram_budget,
            shared_used,
            vram_rt,
            vram_tex,
            vram_buf,
            vram_bvh,
            tex_alive_n,
            tex_q_due,
            tex_staging,
            host_lists_alive,
            um_ram,
            um_vram,
            um_inplace,
            um_refused,
            working_bytes,
            sys_total,
            sys_avail,
            mem_load_pct,
            bars_ms,
        });
        self.changed = true;
        self.since = now;
        self.frames = 0;
        self.worst = 0.0;
        self.cost = now.elapsed();
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        size: (u32, u32),
        frame: (u32, u32),
        format: DXGI_FORMAT,
    ) {
        self.draw_panel(host, list, back, size, frame, format);
        self.draw_notice(host, list, back, size, format);
    }

    /// A box at the bottom left saying what a first run is doing, not over the
    /// menu; ends the run once it has learned the pipelines.
    fn draw_notice(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        let Some((known, idle)) = crate::pipeline::known::learning() else {
            return;
        };
        if menu_open() {
            return;
        }
        if crate::pipeline::known::first_run_over(known, idle) {
            crate::pipeline::known::end_first_run();
            return;
        }
        let advance = advance_for(height);
        if self
            .notice
            .as_ref()
            .is_none_or(|(g, _)| (g.format, g.advance) != (format, advance))
        {
            if let Some((old, _)) = self.notice.take() {
                self.retired.push((old, 0));
            }
            self.notice = GpuHud::new(host, format, MODE_NOTICE, advance).map(|g| (g, u64::MAX));
        }
        let Some((gpu, shown)) = &mut self.notice else {
            return;
        };
        let second = self.since.elapsed().as_secs() ^ (idle.as_secs() << 32);
        if *shown != second || !gpu.initialized {
            *shown = second;
            gpu.gdi.paint_notice(known, idle.as_secs());
            gpu.upload();
        }
        let margin = (MARGIN * base_advance(height) + 3) / 6;
        let draw_w = gpu.w.min(width);
        let draw_h = gpu.h.min(height);
        let x = margin.min(width.saturating_sub(draw_w) as i32);
        let y = (height.saturating_sub(draw_h) as i32 - margin).max(0);
        blit(gpu, host, list, back, (x, y), (draw_w, draw_h));
    }

    fn draw_panel(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        frame: (u32, u32),
        format: DXGI_FORMAT,
    ) {
        // The title's output, which its render size is a scale of; `width` x
        // `height` is only where the panel goes (the window with black bars).
        self.output_size = [frame.0, frame.1];
        for (_, presents) in &mut self.retired {
            *presents += 1;
        }
        self.retired
            .retain(|(_, presents)| *presents <= RETIRE_AFTER);
        let in_menu = menu_open();
        let mode = if in_menu {
            MODE_MENU
        } else {
            mode_cell().load(Ordering::Relaxed)
        };
        if mode == MODE_HIDDEN {
            return;
        }
        let snapshot = self.snapshot.as_ref();
        if snapshot.is_none() && !in_menu {
            return;
        }
        let began = Instant::now();
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();

        let advance = if in_menu {
            let rows = MENU
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(1, |m| m.lines().len());
            menu_advance(width, height, rows)
        } else {
            advance_for(height)
        };
        let key = (format, mode, advance);
        if self.failed == Some(key) {
            return;
        }
        if self
            .gpu
            .as_ref()
            .is_none_or(|g| (g.format, g.mode, g.advance) != key)
        {
            if let Some(old) = self.gpu.take() {
                self.retired.push((old, 0));
            }
            self.gpu = GpuHud::new(host, format, mode, advance);
            self.failed = self.gpu.is_none().then_some(key);
            self.changed = true;
        }
        let Some(gpu) = &mut self.gpu else { return };
        let menu_changed = MENU_CHANGED.swap(false, Ordering::Relaxed);
        if std::mem::take(&mut self.changed) || menu_changed || !gpu.initialized {
            gpu.update(snapshot);
        }

        // The edge gap follows the resolution only, so it stays the same in
        // every corner and at every F3 +/- size.
        let margin = (MARGIN * base_advance(height) + 3) / 6;
        let draw_w = gpu.w.min(width.saturating_sub(margin as u32 * 2).max(1));
        let draw_h = gpu.h.min(height.saturating_sub(margin as u32 * 2).max(1));
        let corner = CORNER.load(Ordering::Relaxed);
        let place = |size: u32, room: u32, far: bool| {
            let slack = room.saturating_sub(size) as i32;
            if far {
                (slack - margin).max(0)
            } else {
                margin.min(slack)
            }
        };
        let (x, y) = if in_menu {
            // Centred in the window.
            (
                (width.saturating_sub(draw_w) / 2) as i32,
                (height.saturating_sub(draw_h) / 2) as i32,
            )
        } else {
            (
                place(draw_w, width, corner & CORNER_RIGHT != 0),
                place(draw_h, height, corner & CORNER_BOTTOM != 0),
            )
        };

        blit(gpu, host, list, back, (x, y), (draw_w, draw_h));
        self.cost += began.elapsed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(stress: bool) -> Snapshot {
        let g = |v: f64| (v * (1u64 << 30) as f64) as u64;
        let mut c = [0.0; COUNTERS];
        c[0] = if stress { 88_400.0 } else { 28_000.0 };
        c[1] = if stress { 0.0 } else { 20_100.0 };
        c[3] = 3_400.0;
        c[4] = if stress { 41_700.0 } else { 9_300.0 };
        c[6] = 2_800.0;
        c[8] = if stress { 412.6 } else { 61.2 } * (1u64 << 20) as f64;
        c[9] = if stress { 31_877.0 } else { 10_599.0 };
        let bars = (0..GRAPH_BARS)
            .map(|i| {
                let base = if stress { 70.0 } else { 30.0 };
                base * (0.8 + ((i * 37) % 11) as f32 / 20.0) + if i % 17 == 0 { 90.0 } else { 0.0 }
            })
            .collect();
        Snapshot {
            fps: if stress { 9.4 } else { 24.8 },
            ms: if stress { 106.7 } else { 40.3 },
            low_1pct_fps: if stress { 4.1 } else { 14.3 },
            low_01pct_fps: if stress { 2.4 } else { 9.8 },
            worst_ms: if stress { 1250.3 } else { 238.5 },
            hitches_10s: if stress { 120 } else { 15 },
            last_hitch: Some(if stress { (1250.0, 3) } else { (239.0, 2) }),
            output_size: if stress { [3840, 2160] } else { [2560, 1440] },
            render_size: if stress { [1920, 1080] } else { [2560, 1440] },
            upscaler: if stress {
                &Upscaler {
                    scale: 0.5,
                    short: "FSR4 P",
                }
            } else {
                &Upscaler {
                    scale: 1.0,
                    short: "Built in",
                }
            },
            mode_tag: "xmem RT".to_owned(),
            proc_cpu_pct: if stress { 97.0 } else { 52.0 },
            proc_cores: if stress { 15.6 } else { 4.1 },
            sys_cpu_pct: if stress { 99.0 } else { 80.0 },
            c,
            dropped: if stress { 1834 } else { 0 },
            overlay_us: if stress { 1210.0 } else { 433.0 },
            adapter: if stress {
                "AMD Radeon RX 7900 XTX (RADV NAVI31)"
            } else {
                "AMD Radeon RX 9070 XT (RADV GFX1201)"
            }
            .to_owned(),
            cpu: if stress {
                "AMD Ryzen 9 7950X3D 16-Core"
            } else {
                cpu_name()
            },
            vram_used: g(if stress { 23.41 } else { 11.58 }),
            vram_budget: g(if stress { 23.98 } else { 14.52 }),
            shared_used: g(if stress { 18.02 } else { 11.66 }),
            vram_rt: g(if stress { 3.12 } else { 1.68 }),
            vram_tex: g(if stress { 17.88 } else { 6.19 }),
            vram_buf: g(if stress { 1.21 } else { 0.09 }),
            vram_bvh: g(if stress { 0.98 } else { 0.14 }),
            tex_alive_n: if stress { 1_284_551 } else { 55_128 },
            tex_q_due: if stress { 12_045 } else { 1 },
            tex_staging: if stress { 2048 } else { 327 } << 20,
            host_lists_alive: if stress { 18_450 } else { 2961 },
            um_ram: g(if stress { 31.0 } else { 9.5 }),
            um_vram: g(if stress { 12.3 } else { 2.3 }),
            um_inplace: if stress { 148_211 } else { 21_914 },
            um_refused: if stress { 2390 } else { 37 },
            working_bytes: g(if stress { 24.1 } else { 3.29 }),
            sys_total: g(if stress { 62.7 } else { 30.4 }),
            sys_avail: g(if stress { 1.52 } else { 9.71 }),
            mem_load_pct: if stress { 97 } else { 68 },
            bars_ms: bars,
        }
    }

    fn sample_smooth() -> Snapshot {
        let g = |v: f64| (v * (1u64 << 30) as f64) as u64;
        let mut c = [0.0; COUNTERS];
        c[0] = 6_400.0;
        c[1] = 2_100.0;
        c[3] = 1_200.0;
        c[4] = 2_100.0;
        c[6] = 900.0;
        c[8] = 18.4 * (1u64 << 20) as f64;
        c[9] = 8_420.0;
        let bars = (0..GRAPH_BARS)
            .map(|i| {
                let base = 15.8 + ((i * 19) % 7) as f32 * 0.45;
                if i == 34 || i == 78 {
                    31.5
                } else if i == 61 {
                    18.9
                } else {
                    base
                }
            })
            .collect();
        Snapshot {
            fps: 61.4,
            ms: 16.3,
            low_1pct_fps: 49.8,
            low_01pct_fps: 38.2,
            worst_ms: 31.5,
            hitches_10s: 0,
            last_hitch: None,
            output_size: [2560, 1440],
            render_size: [1706, 960],
            upscaler: &Upscaler {
                scale: 2.0 / 3.0,
                short: "FSR4 Q",
            },
            mode_tag: "xmem".to_owned(),
            proc_cpu_pct: 38.0,
            proc_cores: 6.1,
            sys_cpu_pct: 46.0,
            c,
            dropped: 0,
            overlay_us: 148.0,
            adapter: "AMD Radeon RX 7900 XT (RADV NAVI31)".to_owned(),
            cpu: "AMD Ryzen 7 9800X3D 8-Core",
            vram_used: g(12.84),
            vram_budget: g(18.60),
            shared_used: g(2.14),
            vram_rt: g(2.45),
            vram_tex: g(7.92),
            vram_buf: g(1.18),
            vram_bvh: g(0.62),
            tex_alive_n: 42_810,
            tex_q_due: 0,
            tex_staging: 96 << 20,
            host_lists_alive: 1_824,
            um_ram: g(6.4),
            um_vram: g(4.2),
            um_inplace: 64_120,
            um_refused: 0,
            working_bytes: g(9.18),
            sys_total: g(31.2),
            sys_avail: g(14.8),
            mem_load_pct: 53,
            bars_ms: bars,
        }
    }

    #[test]
    fn frame_lows_match_sorted_tail_across_sizes() {
        assert_eq!(frame_lows(std::iter::empty()), None);
        for n in [1usize, 5, 99, 100, 101, 240, 999, 1000, 1200] {
            let mut times: Vec<f32> = (0..n).map(|i| (i * 37 % 53 + 5) as f32).collect();
            let got = frame_lows(times.iter().copied()).unwrap();
            times.sort_by(|a, b| b.total_cmp(a));
            let mean = |k: usize| {
                times[..k].iter().map(|&v| f64::from(v)).sum::<f64>() / k as f64
            };
            let expected = [
                mean(n.div_ceil(100)),
                mean(n.div_ceil(1000)),
                f64::from(times[0]),
            ];
            for (g, e) in got.iter().zip(expected.iter()) {
                assert!((g - e).abs() < 1e-6, "n={n}: got {got:?}, expected {expected:?}");
            }
        }
    }

    #[test]
    fn graph_ceiling_steps_cleanly() {
        assert_eq!(graph_ceiling(16.7), 33.4);
        assert_eq!(graph_ceiling(33.4), 33.4);
        assert_eq!(graph_ceiling(34.0), 50.0);
        assert_eq!(graph_ceiling(60.0), 66.7);
        assert_eq!(graph_ceiling(90.0), 100.0);
        assert_eq!(graph_ceiling(140.0), 150.0);
        assert_eq!(graph_ceiling(400.0), 250.0);
    }

    #[test]
    fn chords_update_corner_scale_and_reset_stats() {
        CORNER.store(0, Ordering::Relaxed);
        SCALE_STEPS.store(0, Ordering::Relaxed);
        RESET_STATS.store(false, Ordering::Relaxed);

        apply(Chord::Right);
        apply(Chord::Down);
        assert_eq!(CORNER.load(Ordering::Relaxed), CORNER_RIGHT | CORNER_BOTTOM);
        apply(Chord::Left);
        apply(Chord::Up);
        assert_eq!(CORNER.load(Ordering::Relaxed), 0);

        apply(Chord::Grow);
        assert_eq!(SCALE_STEPS.load(Ordering::Relaxed), 1);
        apply(Chord::Reset);
        assert_eq!(SCALE_STEPS.load(Ordering::Relaxed), 0);

        apply(Chord::ResetStats);
        assert!(RESET_STATS.swap(false, Ordering::Relaxed));
    }

    #[test]
    fn shader_compiles_with_d3dcompile() {
        let vs = compile_shader(s!("vs"), s!("vs_5_1")).expect("HUD vertex shader compiles");
        let ps = compile_shader(s!("ps"), s!("ps_5_1")).expect("HUD pixel shader compiles");
        // SAFETY: valid compiled bytecode blobs returned by D3DCompile.
        unsafe {
            assert!(vs.GetBufferSize() > 0);
            assert!(ps.GetBufferSize() > 0);
        }
    }

    fn write_bmp(path: &std::path::Path, surf: &GdiSurface) {
        let (w, h) = (surf.w, surf.h);
        let size = (w * h * 4) as usize;
        let mut out = Vec::with_capacity(54 + size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(54 + size as u32).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(w as i32).to_le_bytes());
        out.extend_from_slice(&(-(h as i32)).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&[0; 24]);
        // SAFETY: the DIB is `w * h * 4` bytes.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(surf.bits, size) });
        std::fs::write(path, out).unwrap();
    }

    /// Renders the HUD with GDI into BMPs in the folder `VICTORY_PANEL_PREVIEW`
    /// names, for a look at the layout without the game:
    /// `cargo test -p victory-gpu panel::tests::preview -- --ignored`.
    #[test]
    #[ignore]
    fn preview() {
        let dir = std::path::PathBuf::from(
            std::env::var("VICTORY_PANEL_PREVIEW").unwrap_or_else(|_| ".".to_owned()),
        );
        let _ = std::fs::create_dir_all(&dir);
        for (name, height) in [("1080p", 1080u32), ("1440p", 1440), ("2160p", 2160)] {
            for step in [-2, 0, 2] {
                let advance = base_advance(height) + step;
                for (mode, (wide, tall), mode_name) in [
                    (MODE_FULL, FULL_SIZE, "full"),
                    (MODE_COMPACT, COMPACT_SIZE, "compact"),
                    (MODE_FPS, FPS_SIZE, "fps"),
                ] {
                    for (tag, snap) in [
                        ("smooth", sample_smooth()),
                        ("shot", sample(false)),
                        ("stress", sample(true)),
                    ] {
                        let surf = GdiSurface::new(wide, tall, advance).unwrap();
                        surf.paint(&snap, mode);
                        write_bmp(
                            &dir.join(format!("{name}-{step:+}-{mode_name}-{tag}.bmp")),
                            &surf,
                        );
                    }
                }
            }
            let notice = GdiSurface::new(NOTICE_SIZE.0, NOTICE_SIZE.1, base_advance(height)).unwrap();
            notice.paint_notice(4821, 18);
            write_bmp(&dir.join(format!("{name}-notice.bmp")), &notice);
        }
        let defs = std::path::Path::new("run.conf.default");
        if defs.exists() {
            let mut m = menu::Menu::load(defs, std::path::Path::new(""), std::path::Path::new(""));
            if !m.lines().is_empty() {
                m.down();
                let (mw, mh) = menu_size(m.lines().len());
                let adv = menu_advance(2560, 1440, m.lines().len());
                let surf = GdiSurface::new(mw, mh, adv).unwrap();
                surf.paint_menu(&m, true);
                write_bmp(&dir.join("1440p-menu.bmp"), &surf);
            }
        }
    }
}
