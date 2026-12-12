"""Plain-English curated catalog for VIctory-xmem `run.conf` settings.

Enriches the raw definitions parsed from `run.conf.default` with:
- Clear everyday titles and plain-language explanations (what turning it ON vs
  OFF or picking each option actually does to FPS, image quality, and VRAM).
- Logical user-friendly sections (Essential, Upscaling & Display, Graphics &
  Detail, Visual Fixes, Performance & Memory, Controls & Audio, Advanced).
- Readable choice labels (while preserving exact raw values in `run.conf`).
- Clear impact tags (e.g., FPS impact, VRAM impact, Re-warms pipelines).

Any extra/new key that appears in `run.conf.default` after a future `git pull`
automatically renders using its upstream label, help text, and choices.
"""

from __future__ import annotations

from dataclasses import dataclass

from victory_launcher.core.run_conf import SettingDef

GROUP_ORDER: tuple[str, ...] = (
    "Essential",
    "Upscaling & Display",
    "Graphics & Detail",
    "Visual Fixes",
    "Performance & Memory",
    "Controls, Audio & UI",
    "Advanced & Experimental",
)

GROUP_DESCRIPTIONS: dict[str, str] = {
    "Essential": "The core settings most players adjust first: resolution, quality preset, frame pacing, and ray tracing.",
    "Upscaling & Display": "FSR 4 upscaling, frame generation, HDR10 output, native Wayland, VRR present mode, and fullscreen display options.",
    "Graphics & Detail": "Draw distance, shadows, foliage, and volumetric lighting controls to tune FPS vs. visual detail.",
    "Visual Fixes": "Optional shader and lighting workarounds for specific visual glitches (some trigger a shader re-warm).",
    "Performance & Memory": "CPU thread scheduling, VRAM/RAM management, texture streaming, and pipeline preparation tuning.",
    "Controls, Audio & UI": "Keyboard/mouse layout, PlayStation controller features, movie skipping, and the in-game overlay.",
    "Advanced & Experimental": "Developer and experimental tuning flags. Leave at Default unless testing or troubleshooting.",
}


@dataclass(frozen=True)
class SettingMeta:
    """Human-friendly metadata for one `run.conf` key."""

    key: str
    title: str
    group: str
    summary: str
    choice_labels: dict[str, str] = None  # type: ignore[assignment]
    default_label: str = "Default"
    impacts: tuple[str, ...] = ()
    rewarms_pipelines: bool = False
    warning: str = ""
    kind: str = "choice"  # "choice", "path", "text"

    def __post_init__(self) -> None:
        if self.choice_labels is None:
            object.__setattr__(self, "choice_labels", {})


@dataclass(frozen=True)
class DisplaySetting:
    """Merged view of `run.conf.default` + curated plain-English metadata."""

    key: str
    title: str
    group: str
    summary: str
    upstream_help: str
    choices: tuple[str, ...]
    choice_labels: dict[str, str]
    default_value: str
    default_label: str
    impacts: tuple[str, ...]
    rewarms_pipelines: bool
    kind: str
    warning: str = ""

    def label_for(self, value: str | None) -> str:
        """Return the full descriptive human-friendly label (used in dropdown popovers)."""
        if value is None or value == "":
            return self.default_label
        if value in self.choice_labels:
            return self.choice_labels[value]
        if self.choices == ("0", "1"):
            if value == "0":
                return "Off (0)"
            if value == "1":
                return "On (1)"
        return value

    def short_label_for(self, value: str | None) -> str:
        """Return a concise, complete label for the closed right-side ComboRow display.

        Strips verbose em-dash explanations (which remain visible in the open dropdown
        popover and row subtitle) so selected values are never truncated on the right.
        """
        full = self.label_for(value)
        if value is None or value == "":
            if full.startswith("Default (") and full.endswith(")"):
                inner = full[len("Default (") : -1]
                # Strip after em-dash or semicolon/colon elaborations inside Default(...)
                for sep in (" — ", "; ", ": "):
                    if sep in inner:
                        inner = inner.split(sep, 1)[0].strip()
                if len(inner) > 20:
                    if inner.lower().startswith("game"):
                        inner = "Game default"
                    elif inner.lower().startswith("auto"):
                        inner = "Auto"
                    elif inner.lower().startswith("match "):
                        inner = "Match screen"
                return f"Default ({inner})"
            return full.split(" — ", 1)[0].strip()

        head = full.split(" — ", 1)[0].strip()
        # Keep short labels crisp even if a parenthetical note is long.
        if len(head) > 26 and " (" in head and head.endswith(")"):
            base, paren = head.split(" (", 1)
            if len(base) >= 4:
                return base.strip()
        return head


_CURATED: dict[str, SettingMeta] = {
    # --- Essential ---
    "PROTON": SettingMeta(
        key="PROTON",
        title="Preferred Proton Folder (blank = auto)",
        group="Essential",
        summary="Optional absolute host path to a Proton installation containing files/bin/wine. Clear to restore automatic detection. Use the same runtime for setup and play.",
        default_label="Default (Auto)",
        kind="text",
    ),
    "VICTORY_PRESET": SettingMeta(
        key="VICTORY_PRESET",
        title="Quality Preset",
        group="Essential",
        summary=(
            "Applies a balanced bundle of graphics, shadow, and draw-distance settings from presets/*.conf. "
            "Picking a named preset resets those settings; editing any of them switches to Custom and keeps your overrides."
        ),
        default_label="Default (Game's native console settings)",
        choice_labels={
            "potato": "Potato — Lowest detail + 2-band mip drop (8 GB GPUs / slow CPUs)",
            "low": "Low — Reduced shadows/detail + 1-band mip drop (8–12 GB GPUs)",
            "medium": "Medium — Balanced visuals, full textures, RT off (12–16 GB GPUs)",
            "high": "High — Crisp shadows & detail, FSR Quality, RT off (16 GB+ GPUs)",
            "ultra": "Ultra — Full console detail + ray tracing on, FSR Balanced (16–20 GB+)",
            "custom": "Custom — Your own materialized preset & individual overrides",
        },
        impacts=("FPS: High", "VRAM: High"),
    ),
    "CONSOLE": SettingMeta(
        key="CONSOLE",
        title="Console Profile",
        group="Essential",
        summary=(
            "Chooses whether the game starts with Xbox Series X assets and targets or the lighter Series S profile "
            "(1080p max output, lower memory use)."
        ),
        default_label="Default (Xbox Series X)",
        choice_labels={
            "series-x": "Xbox Series X — Full detail, up to 4K",
            "series-s": "Xbox Series S — Lighter memory & GPU load (1080p cap)",
        },
        impacts=("FPS: Medium", "VRAM: High", "RAM: High"),
    ),
    "VICTORY_OUTPUT": SettingMeta(
        key="VICTORY_OUTPUT",
        title="Output Resolution",
        group="Essential",
        summary=(
            "The resolution the game outputs at. Lower resolutions render dramatically fewer pixels and improve FPS; "
            "with FSR 4 enabled, the game renders lower internally and upscales to this size."
        ),
        default_label="Default (2560×1440; 4K with FSR 4, 1080p on Series S)",
        choice_labels={
            "1280x720": "1280×720 (720p HD)",
            "1664x936": "1664×936 (936p)",
            "1920x1080": "1920×1080 (1080p Full HD)",
            "2560x1440": "2560×1440 (1440p QHD)",
            "3840x2160": "3840×2160 (4K UHD)",
        },
        impacts=("FPS: High", "VRAM: Medium"),
    ),
    "VICTORY_FULLSCREEN": SettingMeta(
        key="VICTORY_FULLSCREEN",
        title="Borderless Fullscreen",
        group="Essential",
        summary="Runs the game in a borderless fullscreen window instead of a regular desktop window.",
        default_label="Default (Windowed)",
        choice_labels={
            "0": "Off — Windowed mode",
            "1": "On — Borderless fullscreen",
        },
    ),
    "VICTORY_BVH_BUILDER": SettingMeta(
        key="VICTORY_BVH_BUILDER",
        title="Ray Tracing",
        group="Essential",
        summary=(
            "Enables ray-traced lighting and reflections (runs on GPU RT cores via DXR 1.1 by default, "
            "~44 fps avg at 1440p FSR Quality on RX 7900 XT). Turning this OFF boosts FPS and saves ~1–2 GB of VRAM."
        ),
        default_label="Default (On — Ray tracing enabled)",
        choice_labels={
            "0": "Off — Higher FPS & lower VRAM (recommended on <=16 GB or 4K)",
            "1": "On — Ray-traced reflections & global illumination",
        },
        impacts=("FPS: High", "Visuals: High", "VRAM: Medium"),
    ),
    "VICTORY_HW_RT": SettingMeta(
        key="VICTORY_HW_RT",
        title="Hardware Ray Tracing (DXR 1.1)",
        group="Essential",
        summary=(
            "Default RT backend: runs ray-tracing queries directly on your GPU's RT cores via DXR 1.1 for ~20% higher FPS "
            "with RT on. Automatically falls back to software RT on GPUs without DXR 1.1; set Off to force software RT fallback. "
            "Switching between Hardware and Software RT needs shaders + pipeline warming once for that mode."
        ),
        default_label="Default (On — Hardware RT)",
        choice_labels={
            "0": "Off — Software RT fallback (needs software shaders + warm)",
            "1": "On — DXR 1.1 hardware RT (default)",
        },
        impacts=("FPS: Higher with RT", "Re-warms if changed"),
        rewarms_pipelines=True,
    ),
    "VICTORY_FRAME_INTERVAL_MS": SettingMeta(
        key="VICTORY_FRAME_INTERVAL_MS",
        title="Frame Rate Limit",
        group="Essential",
        summary=(
            "Sets how long the game paces each frame. A 30 fps cap (33.333 ms) produces steadier, smoother frame pacing "
            "for playing; 0 or 10 ms lets the GPU run as fast as it can."
        ),
        default_label="Default (Game's own ~30 fps pacing)",
        choice_labels={
            "0": "Uncapped — No frame wait (0 ms)",
            "10": "Uncapped / Benchmark (10 ms)",
            "16.667": "60 FPS Cap (16.667 ms)",
            "20": "50 FPS Cap (20 ms)",
            "33": "30 FPS Cap (33 ms)",
            "33.333": "30 FPS Smooth Cap (33.333 ms)",
            "50": "20 FPS Cap (50 ms)",
            "100": "10 FPS Cap (100 ms)",
        },
        impacts=("Frame pacing",),
    ),
    # --- Upscaling & Display ---
    "VICTORY_FSR": SettingMeta(
        key="VICTORY_FSR",
        title="FSR 4 Upscaling",
        group="Upscaling & Display",
        summary=(
            "Renders the 3D scene at a lower internal resolution and upscales it with AMD FSR 4 to your Output Resolution. "
            "Requires running './setup.sh fsr4' once. Lower tiers give more FPS with a slightly softer image."
        ),
        default_label="Default (Off — Built-in upscaler at 2/3 scale)",
        choice_labels={
            "quality": "Quality — Sharpest image, solid FPS boost",
            "balanced": "Balanced — Good balance of sharpness and FPS",
            "performance": "Performance — Biggest FPS boost, softer fine detail",
        },
        impacts=("FPS: High", "Requires ./setup.sh fsr4"),
    ),
    "VICTORY_FSR_SHARPNESS": SettingMeta(
        key="VICTORY_FSR_SHARPNESS",
        title="FSR Sharpening",
        group="Upscaling & Display",
        summary="Adds contrast-adaptive sharpening (RCAS) after FSR upscaling. 0.0 is off; 0.2–0.4 adds mild crispness.",
        default_label="Default (0.0 — Off)",
        choice_labels={
            "0.0": "Off (0.0)",
            "0.2": "Subtle (0.2)",
            "0.4": "Moderate (0.4)",
            "0.6": "Strong (0.6)",
            "0.8": "Very strong (0.8)",
            "1.0": "Maximum (1.0)",
        },
    ),
    "VICTORY_FSR_HOST": SettingMeta(
        key="VICTORY_FSR_HOST",
        title="Use PC FSR 4 for Built-in Upscaler",
        group="Upscaling & Display",
        summary=(
            "Replaces the game's built-in console upscaler with PC FSR 4 at the game's own internal sizes "
            "(used when FSR 4 Upscaling above is unset)."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Route game's upscaler to FSR 4"},
    ),
    "VICTORY_XESS": SettingMeta(
        key="VICTORY_XESS",
        title="Intel XeSS Upscaling",
        group="Upscaling & Display",
        summary=(
            "Renders the 3D scene at a scaled resolution and upscales it with Intel XeSS Super Resolution "
            "(DP4a kernels on AMD RDNA 2/3/4, Intel Arc, and NVIDIA). Requires './setup.sh xess' once; "
            "overrides FSR 4 when enabled."
        ),
        default_label="Default (Off)",
        choice_labels={
            "aa": "Native AA — Full resolution anti-aliasing (1.0×)",
            "ultra-quality": "Ultra Quality — Highest detail upscaling (1.3×)",
            "quality": "Quality — Sharp image with solid FPS boost (1.5×)",
            "balanced": "Balanced — Good balance of sharpness and FPS (1.7×)",
            "performance": "Performance — Higher FPS, softer fine detail (2.0×)",
        },
        impacts=("FPS: High", "Requires ./setup.sh xess"),
    ),
    "VICTORY_XESS_HOST": SettingMeta(
        key="VICTORY_XESS_HOST",
        title="Use Intel XeSS for Built-in Upscaler",
        group="Upscaling & Display",
        summary=(
            "Replaces the game's built-in console upscaler with Intel XeSS at the game's own internal sizes "
            "(works on Series S 720p -> 1080p too; requires './setup.sh xess')."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Route game's upscaler to XeSS"},
        impacts=("Requires ./setup.sh xess",),
    ),
    "VICTORY_RENDER_SCALE": SettingMeta(
        key="VICTORY_RENDER_SCALE",
        title="Built-in Render Scale (Native Resolution)",
        group="Upscaling & Display",
        summary=(
            "Sets the internal render scale for the game's built-in console upscaler on Series X when "
            "FSR 4 Upscaling is Off. Unset uses the console default (2/3, e.g. 1706×960 for 1440p, "
            "2560×1440 for 4K); 1.0 renders true native. At 4K (3840×2160), scales above 0.67 "
            "automatically expand Pool 2 and transient page budgets (recommended: 16 GiB+ VRAM)."
        ),
        default_label="Default (2/3 — Console built-in upscaler)",
        choice_labels={
            "0.5": "0.50 (50%) — Half resolution",
            "0.67": "0.67 (67%) — Default console 2/3 scale",
            "0.75": "0.75 (75%) — Higher internal resolution (auto-expands pools at 4K)",
            "0.85": "0.85 (85%) — Near-native resolution (auto-expands pools at 4K)",
            "1.0": "1.00 (100%) — True native resolution (16 GiB+ VRAM recommended at 4K)",
        },
        impacts=("FPS: High", "Requires FSR 4 Upscaling = Off"),
    ),
    "VICTORY_FIDELITYFX_FRAMEGEN": SettingMeta(
        key="VICTORY_FIDELITYFX_FRAMEGEN",
        title="AMD Frame Generation",
        group="Upscaling & Display",
        summary=(
            "Generates an extra interpolated frame between rendered frames on top of FSR 4 (~2× displayed FPS, with some "
            "ghosting on fast motion). Must be paired with Direct Frame Generation = On, Separate 4K HUD = 3840×2160, "
            "FSR 4 enabled, and './setup.sh fsr4'."
        ),
        default_label="Default (Off)",
        choice_labels={
            "0": "Off — Rendered frames only",
            "1": "On — Generate intermediate frames (needs Direct + 4K HUD)",
        },
        impacts=("Smoothness: High", "Requires FSR 4 + Direct + 4K HUD"),
    ),
    "VICTORY_FIDELITYFX_FRAMEGEN_DIRECT": SettingMeta(
        key="VICTORY_FIDELITYFX_FRAMEGEN_DIRECT",
        title="Direct Frame Generation Queue",
        group="Upscaling & Display",
        summary=(
            "Runs frame generation directly on VIctory's queue instead of AMD's proxy swap chain. "
            "Always turn this ON when Frame Generation is enabled (the proxy loses ~25% of base rendered frames)."
        ),
        default_label="Default (Off)",
        choice_labels={
            "0": "Off — AMD proxy swap chain (slower)",
            "1": "On — Direct queue (required for good Frame Gen FPS)",
        },
    ),
    "VICTORY_UI_PLANE": SettingMeta(
        key="VICTORY_UI_PLANE",
        title="Separate 4K HUD Plane",
        group="Upscaling & Display",
        summary=(
            "Draws menus and HUD elements on a separate crisp 4K layer above the 3D scene. "
            "Set to On (3840×2160) when playing below 4K (1440p, 1080p with FSR, 720p) so menus "
            "and HUD scale properly, and whenever Frame Generation is enabled."
        ),
        default_label="Default (Auto at 1440p play and 1080p without FSR)",
        choice_labels={
            "3840x2160": "On (3840×2160) — Separate 4K HUD layer (recommended below 4K & for Frame Gen)",
            "0": "Force Off — Disable automatic UI plane",
        },
    ),
    "VICTORY_FULLSCREEN_RES": SettingMeta(
        key="VICTORY_FULLSCREEN_RES",
        title="Fullscreen Display Resolution",
        group="Upscaling & Display",
        summary="Overrides the fullscreen window size if you want it different from your monitor's native resolution.",
        default_label="Default (Match monitor resolution)",
        choice_labels={
            "1280x720": "1280×720",
            "1664x936": "1664×936",
            "1920x1080": "1920×1080",
            "2560x1440": "2560×1440",
            "3840x2160": "3840×2160",
        },
    ),
    "VICTORY_PILLARBOX": SettingMeta(
        key="VICTORY_PILLARBOX",
        title="Black Bars on Ultrawide Screens",
        group="Upscaling & Display",
        summary="With Borderless Fullscreen enabled, adds side pillarboxes on non-16:9 monitors to avoid stretching.",
        default_label="Default (Off)",
        choice_labels={"0": "Off — Stretch/fill", "1": "On — Keep 16:9 with side bars"},
    ),
    "VICTORY_HDR": SettingMeta(
        key="VICTORY_HDR",
        title="HDR10 Output",
        group="Upscaling & Display",
        summary=(
            "Enables HDR10 (ST.2084 PQ, BT.2020) presentation including 4K SDR HUD compositing at 203-nit "
            "reference white. Requires an HDR-enabled display with Native Wayland (VICTORY_WAYLAND=1) or "
            "Gamescope (--hdr-enabled); without an HDR surface it falls back to SDR."
        ),
        default_label="Default (Off — SDR)",
        choice_labels={
            "0": "Off — Standard SDR",
            "1": "On — HDR10 (Wayland HDR or Gamescope HDR)",
        },
        impacts=("Requires HDR display",),
    ),
    "VICTORY_HDR_NITS": SettingMeta(
        key="VICTORY_HDR_NITS",
        title="HDR Peak Brightness",
        group="Upscaling & Display",
        summary=(
            "Peak brightness (in nits) reported to the game's HDR tone mapper when HDR10 Output is enabled."
        ),
        default_label="Default (1000 nits)",
        choice_labels={
            "400": "400 nits (DisplayHDR 400)",
            "600": "600 nits (DisplayHDR 600)",
            "800": "800 nits (OLED typical)",
            "1000": "1000 nits (Standard HDR)",
            "1500": "1500 nits (High-brightness HDR)",
            "2000": "2000 nits (Peak HDR)",
        },
    ),
    "VICTORY_WAYLAND": SettingMeta(
        key="VICTORY_WAYLAND",
        title="Native Wayland Driver",
        group="Upscaling & Display",
        summary=(
            "Uses Wine's native Wayland driver (winewayland.drv) instead of XWayland for direct Wayland VRR "
            "and desktop HDR10 without Gamescope. Requires a Wayland session and Proton with Wayland support "
            "(e.g. GE-Proton). Skipped automatically inside Gamescope unless --expose-wayland is active."
        ),
        default_label="Default (Off — X11 / XWayland)",
        choice_labels={
            "0": "Off — Standard X11 / XWayland",
            "1": "On — Native Wayland (VRR & HDR)",
        },
        impacts=("Direct VRR & HDR",),
    ),
    "VICTORY_WAYLAND_MONITOR": SettingMeta(
        key="VICTORY_WAYLAND_MONITOR",
        title="Wayland Primary Monitor",
        group="Upscaling & Display",
        summary=(
            "Optional display connector pinned as the primary monitor when Native Wayland is enabled "
            "(e.g. DP-1 or HDMI-1). Leave at Default / Auto for automatic selection."
        ),
        default_label="Default (Auto)",
        choice_labels={
            "auto": "Auto — Compositor / driver default",
            "DP-1": "DP-1 — DisplayPort 1",
            "DP-2": "DP-2 — DisplayPort 2",
            "DP-3": "DP-3 — DisplayPort 3",
            "HDMI-1": "HDMI-1 — GNOME / Wayland HDMI 1",
            "HDMI-A-1": "HDMI-A-1 — DRM / wlroots HDMI 1",
            "HDMI-2": "HDMI-2 — HDMI 2",
            "eDP-1": "eDP-1 — Built-in laptop display",
        },
    ),
    "VICTORY_PRESENT_MODE": SettingMeta(
        key="VICTORY_PRESENT_MODE",
        title="VRR & Swapchain Present Mode",
        group="Upscaling & Display",
        summary=(
            "Controls vkd3d-proton's Vulkan swapchain present mode. Auto / Mailbox is recommended for VRR "
            "(avoids compositor present-wait stalls); FIFO enforces strict 1:1 VSync capped at refresh rate; "
            "Immediate allows tearing where supported."
        ),
        default_label="Default (Auto — MAILBOX for VRR)",
        choice_labels={
            "auto": "Auto — Driver default (MAILBOX for VRR)",
            "mailbox": "Mailbox — Low latency, tear-free, VRR friendly",
            "fifo": "FIFO — Strict VSync / refresh-rate cap",
            "immediate": "Immediate — Lowest latency, allows tearing",
            "fifo_relaxed": "FIFO Relaxed — VSync, tears below refresh",
            "fifo_latest_ready": "FIFO Latest Ready — Latest frame at scanout",
        },
        impacts=("VRR / frame pacing",),
    ),
    # --- Graphics & Detail ---
    "VICTORY_LOD_SCALE": SettingMeta(
        key="VICTORY_LOD_SCALE",
        title="Model Detail Distance",
        group="Graphics & Detail",
        summary=(
            "Controls how far away buildings, props, and characters stay at high detail. Lowering it cuts GPU & CPU "
            "draw calls significantly for better FPS, at the cost of earlier pop-in."
        ),
        default_label="Default (1.0 — Full distance)",
        choice_labels={
            "0.05": "0.05 — Ultra short (maximum FPS)",
            "0.1": "0.10 — Very short",
            "0.15": "0.15 — Short",
            "0.25": "0.25 — Low",
            "0.35": "0.35 — Medium-low",
            "0.5": "0.50 — Medium-high",
            "0.75": "0.75 — High",
            "1.0": "1.00 — Full console distance",
        },
        impacts=("FPS: High", "Pop-in tradeoff"),
    ),
    "VICTORY_WORLD_DIST_SCALE": SettingMeta(
        key="VICTORY_WORLD_DIST_SCALE",
        title="World Detail Distance",
        group="Graphics & Detail",
        summary="Scales the streaming and level-of-detail thresholds for large world geometry (LOD0/LOD1/LOD2).",
        default_label="Default (Game default)",
        choice_labels={
            "0.05": "0.05 — Minimum",
            "0.1": "0.10 — Very low",
            "0.25": "0.25 — Low",
            "0.35": "0.35 — Medium-low",
            "0.45": "0.45 — Medium",
            "0.6": "0.60 — Medium-high",
            "0.8": "0.80 — High",
            "1.0": "1.00 — Full",
        },
        impacts=("FPS: Medium", "VRAM: Medium"),
    ),
    "VICTORY_SMALL_CULL": SettingMeta(
        key="VICTORY_SMALL_CULL",
        title="Small Object Culling",
        group="Graphics & Detail",
        summary=(
            "Hides tiny distant objects sooner to reduce draw calls. Higher numbers cull more small props for faster "
            "frames."
        ),
        default_label="Default (1.0 — Normal culling)",
        choice_labels={
            "1.0": "1.0 — Default (all small props)",
            "2.0": "2.0 — Light culling (High preset)",
            "2.5": "2.5 — Mild culling",
            "3.5": "3.5 — Moderate culling",
            "5.0": "5.0 — Medium preset level",
            "8.0": "8.0 — Aggressive culling",
            "12.0": "12.0 — Low preset level",
            "16.0": "16.0 — Maximum culling (Potato)",
        },
        impacts=("FPS: Medium",),
    ),
    "VICTORY_VEHICLE_LOD_BIAS": SettingMeta(
        key="VICTORY_VEHICLE_LOD_BIAS",
        title="Distant Vehicle Simplification",
        group="Graphics & Detail",
        summary="Higher values simplify distant traffic cars sooner, saving geometry work during driving.",
        default_label="Default (0.0 — Normal)",
        choice_labels={
            "-1.0": "-1.0 — Higher detail further away",
            "0.0": "0.0 — Normal",
            "0.5": "0.5 — Slightly earlier simplification",
            "1.5": "1.5 — Moderate (Medium preset)",
            "2.5": "2.5 — Aggressive (Low preset)",
            "4.0": "4.0 — Maximum (Potato preset)",
        },
    ),
    "VICTORY_LOW_SHADOWS": SettingMeta(
        key="VICTORY_LOW_SHADOWS",
        title="Shadow Map Resolution",
        group="Graphics & Detail",
        summary="Caps shadow map texture resolution. Lower values make shadows softer but save GPU work and VRAM.",
        default_label="Default (Game's native shadow resolution)",
        choice_labels={
            "512": "512 px — Very soft (Potato)",
            "768": "768 px — Soft (Low)",
            "1024": "1024 px — Balanced (Medium)",
            "1280": "1280 px — Crisp",
            "1536": "1536 px — Very crisp (High)",
            "2048": "2048 px — Ultra crisp",
        },
        impacts=("FPS: Medium", "VRAM: Low"),
    ),
    "VICTORY_SHADOW_CASCADES": SettingMeta(
        key="VICTORY_SHADOW_CASCADES",
        title="Shadow Cascades",
        group="Graphics & Detail",
        summary="Limits how many sun shadow cascades are rendered each frame. Fewer cascades cut CPU and GPU shadow cost.",
        default_label="Default (Game default)",
        choice_labels={
            "1": "1 Cascade — Fastest, shorter shadow detail",
            "2": "2 Cascades — Balanced",
            "3": "3 Cascades — Full cascade range",
        },
        impacts=("FPS: Medium",),
    ),
    "VICTORY_SHADOW_DIST": SettingMeta(
        key="VICTORY_SHADOW_DIST",
        title="Shorten Shadow Distance",
        group="Graphics & Detail",
        summary="Pulls in distant shadow fadeout ranges to reduce GPU shadow workload.",
        default_label="Default (Full — normal shadow reach)",
        choice_labels={"low": "Short — Reduced shadow reach (faster)"},
    ),
    "VICTORY_GRASS_SHADOWS": SettingMeta(
        key="VICTORY_GRASS_SHADOWS",
        title="Grass Shadows",
        group="Graphics & Detail",
        summary="Disable shadow casting from grass blades to speed up outdoor areas.",
        default_label="Default (On)",
        choice_labels={"0": "Off — Skip grass shadows"},
    ),
    "VICTORY_SHADOW_EXTRAS": SettingMeta(
        key="VICTORY_SHADOW_EXTRAS",
        title="Particle & Alpha Shadows",
        group="Graphics & Detail",
        summary="Disable shadows cast by smoke, particles, and alpha-blended effects.",
        default_label="Default (On)",
        choice_labels={"0": "Off — Skip particle shadows"},
    ),
    "VICTORY_VOLUMETRIC_QUALITY": SettingMeta(
        key="VICTORY_VOLUMETRIC_QUALITY",
        title="Volumetric Lighting & Fog Quality",
        group="Graphics & Detail",
        summary="Controls fog, clouds, and atmospheric light-shaft raymarching quality.",
        default_label="Default (Game default)",
        choice_labels={
            "0": "Low (0) — Fastest",
            "1": "Medium-Low (1)",
            "2": "High (2)",
            "3": "Ultra (3) — Full quality",
        },
        impacts=("FPS: Medium",),
    ),
    "VICTORY_LOW_VOLUMETRIC": SettingMeta(
        key="VICTORY_LOW_VOLUMETRIC",
        title="Compact Volumetric Map",
        group="Graphics & Detail",
        summary="Forces a smaller 128 px volumetric and reflection volume to save VRAM and shading time.",
        default_label="Default (Full size)",
        choice_labels={"1": "On — Force compact 128 px map"},
    ),
    "VICTORY_TREE_QUALITY": SettingMeta(
        key="VICTORY_TREE_QUALITY",
        title="Tree Detail Quality",
        group="Graphics & Detail",
        summary=(
            "Controls tree LOD quality and 3D-to-impostor switch distance. "
            "Defaults to Ultra (3) on Series X to cut roadside tree popping; Series S stays stock."
        ),
        default_label="Default (Ultra on Series X)",
        choice_labels={
            "0": "Low (0)",
            "1": "Medium (1)",
            "2": "High (2)",
            "3": "Ultra (3)",
            "title": "Stock (title default)",
        },
    ),
    "VICTORY_TREE_DIST_SCALE": SettingMeta(
        key="VICTORY_TREE_DIST_SCALE",
        title="Tree 3D Distance Scale",
        group="Graphics & Detail",
        summary=(
            "Direct multiplier for the tree 3D mesh to octahedral impostor switch distance (0.25–4.0). "
            "Higher values keep full 3D trees farther away before switching to impostors."
        ),
        default_label="Default (Auto — from quality)",
        choice_labels={
            "0.5": "0.5× — Very close",
            "1.0": "1.0× — Stock Medium",
            "1.5": "1.5× — High",
            "2.0": "2.0× — Ultra",
            "2.5": "2.5× — Extended",
            "3.0": "3.0× — Far",
            "4.0": "4.0× — Maximum",
        },
    ),
    "VICTORY_TREE_TESS": SettingMeta(
        key="VICTORY_TREE_TESS",
        title="Tree Tessellation",
        group="Graphics & Detail",
        summary="Controls curved tessellation on tree trunks and branches. Stock Series X ships with this off.",
        default_label="Default (Game default — Off)",
        choice_labels={
            "0": "Off (0) — No tree tessellation",
            "1": "On (1) — Enable tessellation",
        },
    ),
    "VICTORY_FOLIAGE_TIER": SettingMeta(
        key="VICTORY_FOLIAGE_TIER",
        title="Foliage & Impostor Tier",
        group="Graphics & Detail",
        summary=(
            "Controls foliage draw distance and octahedral tree impostor sharpness. "
            "Defaults to Ultra (3) on Series X to unlock the sharpest impostor mip tier; Series S stays stock."
        ),
        default_label="Default (Ultra on Series X)",
        choice_labels={
            "0": "Low (0)",
            "1": "Medium (1)",
            "2": "High (2)",
            "3": "Ultra (3)",
            "title": "Stock (title default)",
        },
    ),
    "VICTORY_TESS_LOW": SettingMeta(
        key="VICTORY_TESS_LOW",
        title="Low Surface Tessellation",
        group="Graphics & Detail",
        summary="Forces terrain and surface displacement tessellation to low quality.",
        default_label="Default (Normal)",
        choice_labels={"1": "On — Force low tessellation"},
    ),
    "VICTORY_ITER_TIER": SettingMeta(
        key="VICTORY_ITER_TIER",
        title="Low Engine Subsystem Iterations",
        group="Graphics & Detail",
        summary="Lowers internal shader iteration counts across lighting and post-processing subsystems.",
        default_label="Default (Normal)",
        choice_labels={"0": "Low — Fewer iterations (faster)"},
    ),
    # --- Visual Fixes ---
    "VICTORY_AMBIENT_ALPHA": SettingMeta(
        key="VICTORY_AMBIENT_ALPHA",
        title="Indoor Dust & Particle Lighting Fix",
        group="Visual Fixes",
        summary=(
            "Clamps indoor dust and smoke brightness relative to nearby room lighting so sky light doesn't leak "
            "through walls as glowing white haze. 0 restores the unpatched title behavior."
        ),
        default_label="Default (1 — Balanced indoor fix)",
        choice_labels={
            "0": "Off (0) — Unclamped title behavior",
            "0.5": "Strong clamp (0.5)",
            "1": "Balanced (1 — Default)",
            "2": "Light clamp (2)",
            "4": "Minimal clamp (4)",
        },
    ),
    "VICTORY_QUAD_GUARD": SettingMeta(
        key="VICTORY_QUAD_GUARD",
        title="Pixel Quad Noise Guard",
        group="Visual Fixes",
        summary=(
            "Zeroes helper pixel-quad reads from inactive lanes to stop flashing colored squares on glass and water. "
            "Changing this alters the shader cache key and requires re-warming pipelines."
        ),
        default_label="Default (Off)",
        choice_labels={
            "1": "Standard Guard (1) — Basic quad reads",
            "2": "Full Guard (2) — Also guards pixel-swizzle quad reads",
        },
        impacts=("Re-warms pipelines",),
        rewarms_pipelines=True,
    ),
    "VICTORY_GLASS_DITHER_OFF": SettingMeta(
        key="VICTORY_GLASS_DITHER_OFF",
        title="Fix Blinking Window Glass Stripes",
        group="Visual Fixes",
        summary=(
            "Removes alternating blinking stripes on house window glass. "
            "Changing this alters the shader cache key."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Stop blinking window stripes"},
        impacts=("Re-warms pipelines",),
        rewarms_pipelines=True,
    ),
    "VICTORY_GLASS_DIRT_OPACITY": SettingMeta(
        key="VICTORY_GLASS_DIRT_OPACITY",
        title="Window Glass Dirt Opacity",
        group="Visual Fixes",
        summary=(
            "Adjusts grey vertical streak opacity on house windows (0.4 keeps normal window brightness). "
            "Changes the shader cache key."
        ),
        default_label="Default (Game default)",
        choice_labels={
            "0.2": "0.2 — Very faint",
            "0.3": "0.3 — Light",
            "0.4": "0.4 — Balanced (recommended)",
            "0.5": "0.5 — Medium",
            "0.6": "0.6 — Heavy",
        },
        impacts=("Re-warms pipelines",),
        rewarms_pipelines=True,
    ),
    "VICTORY_WEATHER": SettingMeta(
        key="VICTORY_WEATHER",
        title="Weather",
        group="Visual Fixes",
        summary=(
            "Game leaves the title untouched. Fix repairs the title's 3 weather schedule bugs in place while "
            "preserving seasons and story (recommended). Varied overrides the schedule to cycle every weather "
            "type on the game clock. Requires restart; ignored during benchmark runs and routes."
        ),
        default_label="Game (stock)",
        choice_labels={
            "game": "Game (stock)",
            "fix": "Schedule Fix (seasons & story intact)",
            "varied": "Varied (all weather types)",
        },
        impacts=("Restart required",),
    ),
    "VICTORY_KILL_CONTINUE": SettingMeta(
        key="VICTORY_KILL_CONTINUE",
        title="Fix Frosted-Glass Lines",
        group="Visual Fixes",
        summary=(
            "Keeps discarded pixels active in their pixel quad to fix horizontal lines on frosted glass. "
            "Changes the shader cache key."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Fix frosted-glass lines"},
        impacts=("Re-warms pipelines",),
        rewarms_pipelines=True,
    ),
    "VICTORY_VRS": SettingMeta(
        key="VICTORY_VRS",
        title="Hardware Variable Rate Shading",
        group="Performance & Memory",
        summary=(
            "Opt-in hardware Variable Rate Shading (D3D12 Tier 1/2 RSSetShadingRate) for fragment-bound GPUs. "
            "UI, MSAA, quad-mask, screen passes, and unsafe pixel shaders always remain at 1×1."
        ),
        default_label="Default (Off — 1×1)",
        choice_labels={
            "off": "Off — 1×1 shading (default)",
            "native": "Native — Honor title VRS calls only",
            "opaque_1x2": "Opaque 1×2 — Safe opaque draws at 1×2",
            "opaque_2x1": "Opaque 2×1 — Safe opaque draws at 2×1",
            "blended": "Blended 2×2 — Safe blended draws at 2×2",
            "opaque_1x2_blended_1x2": "Opaque 1×2 + Blend 1×2 — Both at 1×2",
            "opaque_1x2_blended_2x2": "Opaque 1×2 + Blend 2×2 — Opaque 1×2, blended 2×2",
            "force_opaque_2x2": "Opaque 2×2 — Safe opaque draws at 2×2",
            "force_opaque_2x2_blended_2x2": "Opaque 2×2 + Blend 2×2 — Both at 2×2",
        },
        impacts=("FPS: Higher when pixel-bound",),
    ),
    # --- Performance & Memory ---
    "VICTORY_DETILE_AVX2": SettingMeta(
        key="VICTORY_DETILE_AVX2",
        title="AVX2 BCn Texture Detiling",
        group="Performance & Memory",
        summary=(
            "Uses the opt-in zero-allocation AVX2 64 KiB BCn texture detiler instead of the legacy detile path. "
            "Off by default to avoid regressions on high-end HWRT rigs; useful on low-power or CPU-limited systems."
        ),
        default_label="Default (Off — Legacy detile)",
        choice_labels={
            "0": "Off — Legacy texture detiler (default)",
            "1": "On — Zero-alloc AVX2 64 KiB BCn detiler",
        },
        impacts=("CPU texture streaming",),
    ),
    "VICTORY_CROSS_QUEUE_JOIN": SettingMeta(
        key="VICTORY_CROSS_QUEUE_JOIN",
        title="Cross-Queue Submission Joining",
        group="Performance & Memory",
        summary=(
            "Combines ready Direct and Compute GPU submissions into fewer driver calls. Helps significantly on "
            "RX 7900 XT + 7800X3D, but can severely hurt FPS on 6-core CPUs, Ryzen 5800X3D, or AMD RDNA 4 (RX 9000) — turn OFF there."
        ),
        default_label="Default (On — Best for RDNA 2/3 + 8+ core CPUs)",
        choice_labels={
            "0": "Off — Recommended for ≤6-core CPUs, Ryzen 5800X3D & RX 9000 GPUs",
            "1": "On — Batch Direct & Compute queues together",
        },
        impacts=("FPS: High on some CPUs/GPUs",),
    ),
    "VICTORY_CORES": SettingMeta(
        key="VICTORY_CORES",
        title="CPU Thread Placement",
        group="Performance & Memory",
        summary=(
            "Controls how game threads are pinned to CPU cores. 'fast' puts main threads on your highest-cache / "
            "fastest CCD on dual-CCD X3D or hybrid Intel CPUs while leaving background workers free."
        ),
        default_label="Default (fast — Smart CCD/P-core placement)",
        choice_labels={
            "fast": "Smart / Fastest CCD (fast) — Recommended for X3D & hybrid CPUs",
            "free": "Free (free) — Let Linux schedule threads freely",
            "title": "1:1 Xbox Cores (title) — Strict mapping on 14+ core CPUs",
        },
        impacts=("CPU frame time",),
    ),
    "SWAP_MAX_MB": SettingMeta(
        key="SWAP_MAX_MB",
        title="Game Swap Limit",
        group="Performance & Memory",
        summary="Maximum swap (MiB) for the game scope. Default 2048; 0 disables swap. A higher limit can help low-RAM hosts avoid the scope limit, but does not add GPU memory.",
        default_label="Default (2048 MiB)",
        impacts=("RAM stability",),
    ),
    "KEEP_FREE": SettingMeta(
        key="KEEP_FREE",
        title="System RAM Reserve",
        group="Performance & Memory",
        summary=(
            "How much system RAM (in MiB) to keep free for Linux outside the game's systemd memory limit. "
            "The game wants at least ~12 GiB of its own RAM to avoid swapping; lower this on 16 GB PCs."
        ),
        default_label="Default (8192 MiB — 8 GiB kept for OS)",
        choice_labels={
            "2048": "2 GiB (2048 MiB) — For 16 GB RAM PCs",
            "4096": "4 GiB (4096 MiB) — For 16–24 GB RAM PCs",
            "8192": "8 GiB (8192 MiB) — Standard for 32 GB+ PCs",
            "12288": "12 GiB (12288 MiB) — High OS headroom (64 GB PCs)",
        },
        impacts=("RAM stability",),
    ),
    "VICTORY_STAGING_LINGER_MB": SettingMeta(
        key="VICTORY_STAGING_LINGER_MB",
        title="Texture Staging RAM Cache",
        group="Performance & Memory",
        summary=(
            "How much emptied texture upload memory stays cached in system RAM for 2 minutes to avoid re-allocating. "
            "Unset automatically picks 0 MiB on <=18 GiB RAM PCs (preventing OOM crashes) and 2560 MiB on 32 GB+ PCs."
        ),
        default_label="Default (Auto: 0 MiB on ≤18 GiB RAM, 2560 MiB on 32 GB+)",
        choice_labels={
            "0": "0 MiB — Reclaim immediately (best for 16 GB RAM)",
            "256": "256 MiB — Minimal cache",
            "512": "512 MiB — Light cache",
            "1024": "1024 MiB — Moderate cache",
            "2560": "2560 MiB — Full cache (32 GB+ RAM)",
        },
        impacts=("RAM: High", "Stutter reduction"),
    ),
    "VICTORY_TILE_HEAP_MB": SettingMeta(
        key="VICTORY_TILE_HEAP_MB",
        title="Streaming Texture Heap Size",
        group="Performance & Memory",
        summary=(
            "Shrinks the Xbox Series X streaming pool (normally 6236 MiB) to save RAM on 16 GB PCs. "
            "3977 MiB matches Series S, though Series X may reload textures more often."
        ),
        default_label="Default (6236 MiB — Series X streaming heap)",
        choice_labels={
            "3977": "3977 MiB (Series S size — saves ~2.2 GiB RAM)",
            "4500": "4500 MiB — Reduced",
            "5000": "5000 MiB — Slightly reduced",
            "5500": "5500 MiB — Near Series X",
        },
        impacts=("RAM: High", "Texture streaming"),
    ),
    "VICTORY_MIP_DROP": SettingMeta(
        key="VICTORY_MIP_DROP",
        title="Texture Resolution Reduction (Mip Drop)",
        group="Performance & Memory",
        summary=(
            "Drops the 1 or 2 sharpest streamed texture mip levels to drastically cut VRAM usage on 8–12 GB GPUs. "
            "Keep at 0 on 16–20 GB cards for full texture sharpness."
        ),
        default_label="Default (0 — Full texture sharpness)",
        choice_labels={
            "0": "0 — Full sharpness (16–20 GB GPUs)",
            "1": "1 — Drop finest mip (saves major VRAM, 8–12 GB GPUs)",
            "2": "2 — Drop 2 finest mips (minimum VRAM, softer textures)",
        },
        impacts=("VRAM: High", "Texture sharpness"),
    ),
    "VICTORY_TITLE_VRAM_MB": SettingMeta(
        key="VICTORY_TITLE_VRAM_MB",
        title="Title VRAM Budget (MiB)",
        group="Performance & Memory",
        summary=(
            "Caps how much GPU VRAM is reserved for console unified memory pools (clamped between 1024 MiB and "
            "VRAM minus 4 GiB). Unset reserves ~2.5 GiB on 8 GB cards; setting 1024 MiB frees ~1 GiB for "
            "render targets, textures, and the Linux desktop."
        ),
        default_label="Default (Auto by VRAM size)",
        choice_labels={
            "1024": "1024 MiB — Compact (8 GB GPUs)",
            "1536": "1536 MiB — Tight (8–12 GB)",
            "2048": "2048 MiB — Balanced (12 GB)",
            "3072": "3072 MiB — Moderate (12–16 GB)",
            "4096": "4096 MiB — Generous (16 GB)",
            "6144": "6144 MiB — Large (16–20 GB)",
            "8192": "8192 MiB — Full (20 GB+)",
        },
        impacts=("VRAM: High", "8 GB stability"),
    ),
    "VICTORY_STATIC_VRAM": SettingMeta(
        key="VICTORY_STATIC_VRAM",
        title="Static Title VRAM Pools",
        group="Performance & Memory",
        summary=(
            "Places static write-combined title pools in contiguous VRAM by default. Turning this OFF keeps them "
            "in system RAM, freeing up to ~1.7 GiB of VRAM on 8 GB cards if you still hit VRAM limits."
        ),
        default_label="Default (On — Contiguous VRAM)",
        choice_labels={
            "0": "Off — Keep in RAM (max VRAM)",
            "1": "On — Contiguous VRAM (default)",
        },
        impacts=("VRAM: High", "PCIe bandwidth"),
    ),
    "VICTORY_TEXTURE_ROOM_PERCENT": SettingMeta(
        key="VICTORY_TEXTURE_ROOM_PERCENT",
        title="Texture VRAM Soft Limit (%)",
        group="Performance & Memory",
        summary=(
            "VRAM budget percentage where new host textures pause and idle cleanup starts. Unset uses 86% below "
            "16 GiB VRAM and 90% on 16 GiB+ cards. Lowering to 80% on 8 GB cards leaves desktop headroom."
        ),
        default_label="Default (Auto: 86% / 90%)",
        choice_labels={
            "72": "72% — Very conservative",
            "76": "76% — Conservative",
            "80": "80% — Recommended for 8 GB",
            "84": "84% — Balanced low-VRAM",
            "86": "86% — Default (<16 GiB)",
            "90": "90% — Default (16 GiB+)",
        },
        impacts=("VRAM: High", "Texture streaming"),
    ),
    "VICTORY_TEXTURE_ROOM_CAP_PERCENT": SettingMeta(
        key="VICTORY_TEXTURE_ROOM_CAP_PERCENT",
        title="Texture VRAM Hard Cap (%)",
        group="Performance & Memory",
        summary=(
            "Hard VRAM usage ceiling where texture uploads stop completely. Unset uses 92% below 16 GiB and 94% "
            "above. Setting 86% on 8 GB cards prevents amdgpu framebuffer out-of-memory crashes."
        ),
        default_label="Default (Auto: 92% / 94%)",
        choice_labels={
            "80": "80% — Maximum safety margin",
            "84": "84% — Conservative",
            "86": "86% — Recommended for 8 GB",
            "90": "90% — Tight headroom",
            "92": "92% — Default (<16 GiB)",
            "94": "94% — Default (16 GiB+)",
        },
        impacts=("VRAM: High", "Crash prevention"),
    ),
    "VICTORY_TEXTURE_KEEP": SettingMeta(
        key="VICTORY_TEXTURE_KEEP",
        title="Texture Idle Eviction Line",
        group="Performance & Memory",
        summary=(
            "Makes idle texture cleanup follow your lowered Texture VRAM Soft Limit instead of waiting for the "
            "fixed 86% legacy threshold. Set to 'Follow Soft Limit' whenever Soft Limit is below 86%."
        ),
        default_label="Default (Fixed 86% legacy)",
        choice_labels={
            "line": "Follow Soft Limit (8 GB)",
        },
        impacts=("VRAM: Medium",),
    ),
    "VICTORY_POOL_MOVE": SettingMeta(
        key="VICTORY_POOL_MOVE",
        title="Compact Fragmented Texture VRAM",
        group="Performance & Memory",
        summary=(
            "Drains sparsely used 64 MiB texture blocks so freed VRAM returns to the GPU driver. "
            "Keep ON (default) to save ~1–2 GiB of VRAM during long drives."
        ),
        default_label="Default (On — Recommended)",
        choice_labels={"0": "Off — Do not compact texture blocks", "1": "On — Reclaim sparse VRAM blocks"},
        impacts=("VRAM: High",),
    ),
    "VICTORY_PAGES": SettingMeta(
        key="VICTORY_PAGES",
        title="Dynamic 64 KiB Page Migration (RAM ↔ VRAM)",
        group="Performance & Memory",
        summary=(
            "Opt-in dynamic 64 KiB page residency migration between RAM and VRAM. Off by default: static/demand "
            "2 MiB VRAM pools stay active while avoiding 64 KiB page-move and CPU touch-wait stalls."
        ),
        default_label="Default (Off — demand 2 MiB VRAM pools stay active)",
        choice_labels={"0": "Off — No 64 KiB page-move stalls (default)", "1": "On — Enable dynamic 64 KiB paging"},
        impacts=("Frame pacing",),
    ),
    "VICTORY_PAGES_SEEN": SettingMeta(
        key="VICTORY_PAGES_SEEN",
        title="Pre-Move Seen-Only Pages to VRAM",
        group="Performance & Memory",
        summary=(
            "Only applies when Dynamic 64 KiB Page Migration (VICTORY_PAGES=1) is enabled: also promotes memory "
            "pages the GPU was shown even if not read heavily yet."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off — Promote only hot pages", "1": "On — Promote seen pages too"},
        impacts=("VRAM: Medium",),
    ),
    "VICTORY_PLACED_COPIED": SettingMeta(
        key="VICTORY_PLACED_COPIED",
        title="Share GPU-Written Mips to Aliased Views",
        group="Performance & Memory",
        summary="Propagates GPU texture copies into overlapping placed views (e.g. baked decals, tattoos, makeup).",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Sync placed alias views"},
    ),
    "VICTORY_KEEP_GPU_WRITTEN": SettingMeta(
        key="VICTORY_KEEP_GPU_WRITTEN",
        title="Preserve GPU-Written Mips on Deferred Uploads",
        group="Performance & Memory",
        summary="Preserves individual GPU-written mip levels across deferred CPU texture uploads.",
        default_label="Default (On)",
        choice_labels={"0": "Off", "1": "On — Preserve GPU-written mips (default)"},
    ),
    "VICTORY_WARM": SettingMeta(
        key="VICTORY_WARM",
        title="Prepare Pipelines Before Opening Game",
        group="Performance & Memory",
        summary=(
            "When ON (default), VIctory compiles missing GPU pipelines ahead of time before entering gameplay so you "
            "don't hitch on shader compilation. Turn OFF only for quick dev tests."
        ),
        default_label="Default (On — Pre-compile pipelines)",
        choice_labels={"0": "Off — Compile on first draw (stutters)", "1": "On — Pre-warm pipelines before play"},
    ),
    "VICTORY_WARM_JOBS": SettingMeta(
        key="VICTORY_WARM_JOBS",
        title="Pipeline Compiler Worker Processes",
        group="Performance & Memory",
        summary=(
            "Number of parallel processes used during pipeline warming (1–64). Unset automatically picks half your CPU "
            "threads (up to 16). Lower this if warming stalls or uses too much RAM."
        ),
        default_label="Default (Auto: half of CPU threads, max 16)",
        choice_labels={},
        kind="text",
    ),
    "VICTORY_LIST_JOBS": SettingMeta(
        key="VICTORY_LIST_JOBS",
        title="Command-List Workers",
        group="Performance & Memory",
        summary=(
            "Threads that prepare graphics commands during play. Automatic uses up to 10. "
            "Once pipelines are ready, try fewer workers if the game still stutters. "
            "Applies on the next launch."
        ),
        default_label="Default (Auto)",
    ),
    "VICTORY_RECORD_PLACES": SettingMeta(
        key="VICTORY_RECORD_PLACES",
        title="Fast Texture Descriptor Lookup",
        group="Performance & Memory",
        summary=(
            "Lets shaders look up texture slots directly from their record instead of hashing keys. "
            "Keep at 1 (default). Changing this re-warms pipelines."
        ),
        default_label="Default (1 — Fast texture lookup)",
        choice_labels={
            "0": "Off (0) — Legacy hash lookup",
            "1": "Textures (1 — Default, fastest)",
            "2": "Textures + typed buffers (2)",
        },
        impacts=("FPS: Medium", "Re-warms pipelines"),
        rewarms_pipelines=True,
    ),
    "VICTORY_RECORD_RANGES": SettingMeta(
        key="VICTORY_RECORD_RANGES",
        title="Fast Buffer Range Lookup",
        group="Performance & Memory",
        summary=(
            "Lets shaders read raw and constant buffer ranges directly from their record. "
            "Keep at 1 (default). Changing this re-warms pipelines."
        ),
        default_label="Default (1 — Fast buffer lookup)",
        choice_labels={"0": "Off (0) — Host range table", "1": "On (1 — Default, fastest)"},
        impacts=("FPS: Medium", "Re-warms pipelines"),
        rewarms_pipelines=True,
    ),
    "VICTORY_RECORDS_VSHARP": SettingMeta(
        key="VICTORY_RECORDS_VSHARP",
        title="Direct GPU Descriptors",
        group="Performance & Memory",
        summary=(
            "Automatic uses direct buffer and texture descriptors when supported by the driver. "
            "Try Compatibility if the game still stutters once pipelines are ready. "
            "Let pipeline preparation finish after restarting before comparing."
        ),
        default_label="Default (Auto)",
        choice_labels={"0": "Compatibility — Use the fallback descriptor path"},
        rewarms_pipelines=True,
    ),
    # --- Controls, Audio & UI ---
    "VICTORY_NATIVE_INPUT": SettingMeta(
        key="VICTORY_NATIVE_INPUT",
        title="Native PC Keyboard & Mouse",
        group="Controls, Audio & UI",
        summary=(
            "Context-aware PC keyboard and mouse bindings (WASD movement and car throttle, "
            "direct 1:1 camera, world-map mouse, radial wheels, and aircraft controls)."
        ),
        default_label="Default (On)",
        choice_labels={"0": "Off — Static/fallback pad", "1": "On — Native PC layout"},
    ),
    "VICTORY_MOUSE_CAMERA": SettingMeta(
        key="VICTORY_MOUSE_CAMERA",
        title="Mouse Camera Mode",
        group="Controls, Audio & UI",
        summary=(
            "Direct injects 1:1 raw mouse motion straight into the game's camera with no "
            "stick deadzone or smoothing. Stick uses emulated right-stick movement."
        ),
        default_label="Default (Direct 1:1)",
        choice_labels={"direct": "Direct 1:1 — Raw camera hook", "stick": "Stick — Emulated right stick"},
    ),
    "VICTORY_MOUSE_SENS": SettingMeta(
        key="VICTORY_MOUSE_SENS",
        title="Mouse Sensitivity",
        group="Controls, Audio & UI",
        summary="Multiplier for mouse camera look speed (default 1.0).",
        default_label="Default (1.0)",
        choice_labels={
            "0.5": "0.5x (Slow)",
            "0.75": "0.75x",
            "1.0": "1.0x (Default)",
            "1.25": "1.25x",
            "1.5": "1.5x",
            "2.0": "2.0x (Fast)",
        },
    ),
    "VICTORY_ADS_SENS": SettingMeta(
        key="VICTORY_ADS_SENS",
        title="Mouse ADS Sensitivity",
        group="Controls, Audio & UI",
        summary="Sensitivity multiplier while aiming a weapon on foot (0.1 to 2.0).",
        default_label="Default (1.0)",
        choice_labels={
            "0.4": "0.4x (Precise)",
            "0.6": "0.6x",
            "0.8": "0.8x",
            "1.0": "1.0x (Match hip-fire)",
            "1.25": "1.25x",
        },
    ),
    "VICTORY_MOUSE_INVERT_Y": SettingMeta(
        key="VICTORY_MOUSE_INVERT_Y",
        title="Invert Mouse Y Axis",
        group="Controls, Audio & UI",
        summary="Flips vertical mouse look up/down.",
        default_label="Default (Off)",
        choice_labels={"0": "Off — Standard", "1": "On — Inverted Y"},
    ),
    "VICTORY_MAP_MOUSE": SettingMeta(
        key="VICTORY_MAP_MOUSE",
        title="World Map Mouse",
        group="Controls, Audio & UI",
        summary=(
            "Full shows a real mouse cursor on the world map with click select, drag pan, "
            "and cursor-pivot scroll zoom. Wheel keeps scroll zoom only."
        ),
        default_label="Default (Full)",
        choice_labels={
            "full": "Full — Cursor, drag & zoom",
            "wheel": "Wheel — Scroll zoom only",
            "0": "Off — Gamepad map only",
        },
    ),
    "VICTORY_VEHICLE_AUTO_CENTER": SettingMeta(
        key="VICTORY_VEHICLE_AUTO_CENTER",
        title="Vehicle Camera Auto-Center",
        group="Controls, Audio & UI",
        summary=(
            "Auto holds the vehicle camera for 1.5 s after mouse movement before re-centering. "
            "Off disables auto-centering completely. Press F8 in-game to cycle live."
        ),
        default_label="Default (Auto)",
        choice_labels={
            "auto": "Auto — Hold 1.5s after look",
            "off": "Off — Never auto-center",
            "on": "On — Stock auto-center",
        },
    ),
    "VICTORY_LMB_MELEE": SettingMeta(
        key="VICTORY_LMB_MELEE",
        title="Left Click Unarmed Melee",
        group="Controls, Audio & UI",
        summary="On foot while unarmed, left mouse click also triggers melee punch (X).",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — LMB punches unarmed"},
    ),
    "VICTORY_PROMPTS": SettingMeta(
        key="VICTORY_PROMPTS",
        title="On-Screen Button Prompts",
        group="Controls, Audio & UI",
        summary=(
            "Replaces the game's on-screen Xbox icons with PC keyboard keycaps or PlayStation "
            "button symbols at launch. Auto picks PlayStation for DualSense/DualShock, Xbox for "
            "Xbox/generic controllers, or PC keycaps for keyboard & mouse."
        ),
        default_label="Default (Auto)",
        choice_labels={
            "auto": "Auto — Detect controller / DualSense / KB&M",
            "xbox": "Xbox — Stock icons",
            "keyboard": "Keyboard — PC keycaps",
            "playstation": "PlayStation — PS symbols",
        },
    ),
    "VICTORY_KBM_PC": SettingMeta(
        key="VICTORY_KBM_PC",
        title="Static PC Pad Layout (Legacy)",
        group="Controls, Audio & UI",
        summary=(
            "Legacy static controller-style PC mapping, only used when Native PC Keyboard & "
            "Mouse is turned off. Safe to leave off."
        ),
        default_label="Default (Off)",
        choice_labels={"0": "Off — Use Native PC layout", "1": "On — Static fallback pad"},
    ),
    "VICTORY_DUALSENSE": SettingMeta(
        key="VICTORY_DUALSENSE",
        title="PlayStation DualSense Features (USB)",
        group="Controls, Audio & UI",
        summary="Enables PS5 DualSense light bar, adaptive trigger resistance (including vehicle R2 notch), and haptics over USB.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Adaptive triggers, haptics & light bar"},
    ),
    "VICTORY_DUALSHOCK": SettingMeta(
        key="VICTORY_DUALSHOCK",
        title="PlayStation DualShock 4 Light Bar",
        group="Controls, Audio & UI",
        summary="Syncs DualShock 4 light bar colors over USB or Bluetooth.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Dynamic light bar colors"},
    ),
    "VICTORY_DUALSENSE_RUMBLE": SettingMeta(
        key="VICTORY_DUALSENSE_RUMBLE",
        title="Sony Controller Rumble",
        group="Controls, Audio & UI",
        summary="Controls whether VIctory drives the rumble motors on DualSense / DualShock controllers.",
        default_label="Default (On)",
        choice_labels={"0": "Off — Disable rumble motors", "1": "On — Enable rumble"},
    ),
    "VICTORY_RUMBLE_GAIN": SettingMeta(
        key="VICTORY_RUMBLE_GAIN",
        title="Controller Rumble Strength",
        group="Controls, Audio & UI",
        summary="Multiplier for Sony controller vibration strength (0.5 to 8.0).",
        default_label="Default (2)",
        choice_labels={},
        kind="text",
    ),
    "VICTORY_HAPTICS_GAIN_DB": SettingMeta(
        key="VICTORY_HAPTICS_GAIN_DB",
        title="DualSense Haptics Strength",
        group="Controls, Audio & UI",
        summary="Audio-haptics gain in decibels for USB DualSense controllers.",
        default_label="Default (8 dB)",
        choice_labels={"0": "0 dB (Gentle)", "4": "4 dB (Light)", "8": "8 dB (Standard)", "12": "12 dB (Strong)", "14": "14 dB (Maximum)"},
    ),
    "MUTE": SettingMeta(
        key="MUTE",
        title="Mute Game Audio",
        group="Controls, Audio & UI",
        summary="Starts the game completely muted.",
        default_label="Default (Sound enabled)",
        choice_labels={"0": "Off — Sound on", "1": "On — Muted"},
    ),
    "VICTORY_SKIP_INTRO": SettingMeta(
        key="VICTORY_SKIP_INTRO",
        title="Skip Intro Movie Only",
        group="Controls, Audio & UI",
        summary="Jumps straight past the startup intro movie to the main menu while leaving other cutscenes intact.",
        default_label="Default (Off — Play intro)",
        choice_labels={"0": "Off", "1": "On — Skip startup intro"},
    ),
    "VICTORY_SKIP_BINK": SettingMeta(
        key="VICTORY_SKIP_BINK",
        title="Skip Intro Movie (Legacy)",
        group="Controls, Audio & UI",
        summary=(
            "Legacy alias for intro-only movie skipping (broad skipping can crash in-game videos). "
            "Prefer Skip Intro Movie Only instead."
        ),
        default_label="Default (Off — Play all movies)",
        choice_labels={
            "1": "Intro Only (1) — Legacy safe intro skip",
        },
    ),
    "VICTORY_PANEL": SettingMeta(
        key="VICTORY_PANEL",
        title="In-Game Performance Overlay (F3)",
        group="Controls, Audio & UI",
        summary="Chooses what the built-in performance overlay displays on startup. Press F3 in-game to toggle or Shift+F3 to cycle.",
        default_label="Default (full — Graph & detailed metrics)",
        choice_labels={
            "full": "Full — Frame graph & detailed stats",
            "compact": "Compact — Graph and summary line",
            "fps": "FPS Only — Minimal frame rate counter",
            "off": "Hidden — Off at startup",
        },
    ),
    "VICTORY_LOG": SettingMeta(
        key="VICTORY_LOG",
        title="Log Verbosity",
        group="Controls, Audio & UI",
        summary="Controls how much diagnostic text is written to local/run/last.log. Quieter levels slightly reduce CPU logging overhead.",
        default_label="Default (info — Standard logs)",
        choice_labels={
            "info": "Normal (info — Needed for performance analysis)",
            "warn": "Warnings & errors only (warn)",
            "error": "Errors only (error)",
            "off": "Silent (off)",
        },
    ),
    # --- Advanced & Experimental ---
    "VICTORY_BVH_HARDWARE": SettingMeta(
        key="VICTORY_BVH_HARDWARE",
        title="Hardware Ray-Tracing Node Test",
        group="Advanced & Experimental",
        summary="Uses the GPU's native BVH intersection instruction when ray tracing is on (0 disables hardware node testing).",
        default_label="Default (On)",
        choice_labels={"0": "Off — Software fallback", "1": "On — Hardware node test"},
    ),
    "VICTORY_BVH_LOOKAHEAD": SettingMeta(
        key="VICTORY_BVH_LOOKAHEAD",
        title="Ray-Tracing Memory Look-Ahead",
        group="Advanced & Experimental",
        summary="Experimental: after shader faults in ray tracing, maps up to four following 4 MiB memory cells ahead of time.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Experimental look-ahead"},
    ),
    "VICTORY_HW_RT_REFIT": SettingMeta(
        key="VICTORY_HW_RT_REFIT",
        title="Hardware RT: Refit Updates",
        group="Advanced & Experimental",
        summary="With Hardware Ray Tracing enabled, updates matching BLAS geometry in place via DXR refit (0 forces full rebuilds).",
        default_label="Default (On — Refit)",
        choice_labels={"0": "Off — Full rebuild each update", "1": "On — DXR refit (default)"},
    ),
    "VICTORY_HW_RT_ARENA": SettingMeta(
        key="VICTORY_HW_RT_ARENA",
        title="Hardware RT: Shared BLAS Blocks",
        group="Advanced & Experimental",
        summary="With Hardware Ray Tracing enabled, sub-allocates BLAS buffers from shared 64 MiB blocks instead of per-BLAS buffers.",
        default_label="Default (On — Shared blocks)",
        choice_labels={"0": "Off — Separate buffer per BLAS", "1": "On — Shared 64 MiB blocks"},
    ),
    "VICTORY_HW_RT_DEMOTE": SettingMeta(
        key="VICTORY_HW_RT_DEMOTE",
        title="Hardware RT: Compact Idle Structures",
        group="Advanced & Experimental",
        summary="Auto by default with Hardware Ray Tracing: compacts idle updatable BLAS when VRAM is tight (8–12 GB GPUs) and skips redundant rebuilds on 16–24 GB GPUs.",
        default_label="Default (Auto — VRAM-aware)",
        choice_labels={"auto": "Auto — VRAM-aware (default)", "0": "Off — Keep updatable BLAS uncompacted", "1": "On — Always compact idle BLAS"},
        impacts=("VRAM: Lower on 8–12 GB",),
    ),
    "VICTORY_HW_RT_COMPACT": SettingMeta(
        key="VICTORY_HW_RT_COMPACT",
        title="Hardware RT: BLAS Compaction",
        group="Advanced & Experimental",
        summary="Controls DXR BLAS compaction: Auto compacts only when VRAM headroom is tight, saving GPU build/copy time on 16–24 GB cards.",
        default_label="Default (Auto — VRAM-aware)",
        choice_labels={"auto": "Auto — VRAM-aware (default)", "1": "On — Always compact BLAS", "0": "Off — Never compact BLAS"},
        impacts=("FPS: Higher on 16–24 GB",),
    ),
    "VICTORY_HW_RT_PACK": SettingMeta(
        key="VICTORY_HW_RT_PACK",
        title="Hardware RT: Return Sparse Blocks",
        group="Advanced & Experimental",
        summary="Experimental: packs sparse long-lived HWRT BLAS blocks into fuller ones and returns freed 64 MiB blocks to the GPU.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Experimental defragment"},
    ),
    "VICTORY_HW_RT_REUSE": SettingMeta(
        key="VICTORY_HW_RT_REUSE",
        title="Hardware RT: Drop Overwritten Structures",
        group="Advanced & Experimental",
        summary=(
            "On by default with Hardware Ray Tracing: frees host BLAS structures whose title memory has been overwritten "
            "so HWRT VRAM stays bounded instead of growing until OOM."
        ),
        default_label="Default (On — Reclaim BLAS)",
        choice_labels={"0": "Off — Keep structures (VRAM grows)", "1": "On — Reclaim overwritten BLAS (default)"},
        impacts=("VRAM: Essential for HWRT",),
    ),
    "VICTORY_HW_RT_NAMED": SettingMeta(
        key="VICTORY_HW_RT_NAMED",
        title="Hardware RT: Count Overwritten Structures",
        group="Advanced & Experimental",
        summary="Diagnostic: logs counts of kept HWRT structures that the title overwrote or named in a TLAS.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Diagnostic counts"},
    ),
    "VICTORY_HW_RT_NAMED_DUMP": SettingMeta(
        key="VICTORY_HW_RT_NAMED_DUMP",
        title="Hardware RT: Dump Kept Structures",
        group="Advanced & Experimental",
        summary="Diagnostic (with Count Overwritten Structures = On): dumps every kept HWRT structure address once per minute.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Verbose minute dump"},
    ),
    "VICTORY_HW_RT_LEAN_BUILDER": SettingMeta(
        key="VICTORY_HW_RT_LEAN_BUILDER",
        title="Hardware RT: Lean Title Builder",
        group="Advanced & Experimental",
        summary="On by default with Hardware Ray Tracing: skips redundant title-side GPU BVH builds when lifted HWRT shaders trace host DXR structures instead.",
        default_label="Default (On — Skip title builder)",
        choice_labels={"0": "Off — Keep title builder", "1": "On — Skip title builder (default)"},
        impacts=("FPS: Higher with HWRT",),
    ),
    "VICTORY_HW_RT_LIFT": SettingMeta(
        key="VICTORY_HW_RT_LIFT",
        title="Hardware RT: Lift Traversal Loops",
        group="Advanced & Experimental",
        summary="Diagnostic: 0 finds and counts RT traversal loops without lifting them to DXR RayQuery (alters HWRT shader cache).",
        default_label="Default (On — Lift loops)",
        choice_labels={"0": "Off — Count only (no lift)", "1": "On — Lift to DXR RayQuery"},
        rewarms_pipelines=True,
    ),
    "VICTORY_HW_RT_WHY": SettingMeta(
        key="VICTORY_HW_RT_WHY",
        title="Hardware RT: Lift Diagnostic Detail",
        group="Advanced & Experimental",
        summary="Diagnostic for shader translation: prints to stderr why each RT traversal loop was lifted or kept in software.",
        default_label="Default (Off)",
        choice_labels={
            "1": "Level 1 — Summary reasons",
            "2": "Level 2 — Loop proofs & loads",
            "3": "Level 3 — Full lane-mask detail",
        },
    ),
    "VICTORY_WARM_SYNC": SettingMeta(
        key="VICTORY_WARM_SYNC",
        title="Fsync Every Warmed Pipeline File",
        group="Advanced & Experimental",
        summary=(
            "Flushes every compiled pipeline file to disk individually during warming. Much slower on btrfs/LUKS; "
            "leave OFF (incomplete files after a power cut are already detected by hash)."
        ),
        default_label="Default (Off — Faster warming)",
        choice_labels={"0": "Off — Fast buffered writes", "1": "On — Sync each file (slower)"},
    ),
    "VICTORY_KEEP_HOST_BUFFERS": SettingMeta(
        key="VICTORY_KEEP_HOST_BUFFERS",
        title="Retain Host Command Allocators",
        group="Advanced & Experimental",
        summary="Experimental: keeps host command allocators alive instead of recycling them after 60 s while under VRAM budget.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Experimental keep"},
    ),
    "VICTORY_UNIFORM_GUEST_LOADS": SettingMeta(
        key="VICTORY_UNIFORM_GUEST_LOADS",
        title="Uniform Guest Memory Loads",
        group="Advanced & Experimental",
        summary="Experimental shader pass for uniform descriptor selection across dispatches.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On (Experimental)"},
    ),
    "VICTORY_CLUSTER_GUEST_LOADS": SettingMeta(
        key="VICTORY_CLUSTER_GUEST_LOADS",
        title="Grouped Guest Memory Loads",
        group="Advanced & Experimental",
        summary="Experimental shader pass grouping up to eight consecutive loads sharing a memory page.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On (Experimental)"},
    ),
    "VICTORY_BAKE_SOURCES_ONLY": SettingMeta(
        key="VICTORY_BAKE_SOURCES_ONLY",
        title="Lighter Decoration Bakes",
        group="Advanced & Experimental",
        summary="Prepares only named source textures during decoration bakes when layouts match (on by default).",
        default_label="Default (On)",
        choice_labels={"0": "Off — Full texture pass before bakes", "1": "On — Named bake sources only (default)"},
    ),
    "VICTORY_PRESENT_TIMING": SettingMeta(
        key="VICTORY_PRESENT_TIMING",
        title="Log Present & Display Timestamps",
        group="Advanced & Experimental",
        summary="Logs detailed DXGI Present timings and frame-generation timestamps to the run log.",
        default_label="Default (Off)",
        choice_labels={"0": "Off", "1": "On — Verbose present logs"},
    ),
}

_FALLBACK_GROUP_MAP: dict[str, str] = {
    "Graphics": "Graphics & Detail",
    "Performance": "Performance & Memory",
    "Misc": "Controls, Audio & UI",
    "Menu": "Controls, Audio & UI",
}


def build_display_settings(defs: list[SettingDef]) -> list[DisplaySetting]:
    """Merge `run.conf.default` definitions with curated plain-English metadata."""
    merged: list[DisplaySetting] = []
    # PROTON is a shell-only path, not an in-game menu setting.
    if not any(sdef.name == "PROTON" for sdef in defs):
        defs = [*defs, SettingDef("PROTON", "Preferred Proton Folder", "", "", (), "")]
    for sdef in defs:
        meta = _CURATED.get(sdef.name)
        if meta is not None:
            merged.append(
                DisplaySetting(
                    key=sdef.name,
                    title=meta.title,
                    group=meta.group,
                    summary=meta.summary,
                    upstream_help=sdef.help_text,
                    choices=sdef.choices,
                    choice_labels=dict(meta.choice_labels),
                    default_value=sdef.default,
                    default_label=meta.default_label,
                    impacts=meta.impacts,
                    rewarms_pipelines=meta.rewarms_pipelines,
                    kind=meta.kind,
                    warning=meta.warning,
                )
            )
        else:
            fallback_group = _FALLBACK_GROUP_MAP.get(sdef.group, "Advanced & Experimental")
            default_label = (
                f"Default ({sdef.default})" if sdef.default else "Default (Unset)"
            )
            merged.append(
                DisplaySetting(
                    key=sdef.name,
                    title=sdef.label or sdef.name,
                    group=fallback_group,
                    summary=sdef.help_text or f"Sets {sdef.name} in run.conf.",
                    upstream_help=sdef.help_text,
                    choices=sdef.choices,
                    choice_labels={},
                    default_value=sdef.default,
                    default_label=default_label,
                    impacts=(),
                    rewarms_pipelines="cache key" in sdef.help_text.lower()
                    or "prepared again" in sdef.help_text.lower(),
                    kind="choice" if sdef.choices else "text",
                )
            )
    return merged


def group_display_settings(settings: list[DisplaySetting]) -> list[tuple[str, list[DisplaySetting]]]:
    """Group display settings in curated presentation order."""
    buckets: dict[str, list[DisplaySetting]] = {group: [] for group in GROUP_ORDER}
    for item in settings:
        buckets.setdefault(item.group, []).append(item)
    return [(group, items) for group, items in buckets.items() if items]


def lookup_setting(settings: list[DisplaySetting], key: str) -> DisplaySetting | None:
    """Find a setting by its variable name."""
    for item in settings:
        if item.key == key:
            return item
    return None
