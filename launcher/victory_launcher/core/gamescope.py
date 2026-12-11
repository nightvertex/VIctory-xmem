"""Gamescope wrapper options: catalog for the launcher's dropdowns and a safe argv builder.

Gamescope (Valve's micro-compositor) runs the game in a nested session of its own. When
enabled, Xmemlauncher starts `gamescope <options> -- bash run.sh play` on the host: the
environment gamescope gives its child (its own Xwayland `DISPLAY`) is passed down through
`systemd-run --scope` to Wine, and gamescope closes when `run.sh` exits, including after
an in-game restart, which `run.sh` does inside the same process.

Options are stored in `~/.config/xmemlauncher/launcher.json` (key `gamescope`), never in
`run.conf`, because they wrap the script rather than configure the game.
"""

from __future__ import annotations

import re
import shlex
from collections.abc import Mapping
from dataclasses import asdict, dataclass, fields


@dataclass(frozen=True)
class Choice:
    """One entry of a dropdown: stored value, short label, and a plain-English detail."""

    value: str
    label: str
    detail: str = ""


WINDOW_MODES: tuple[Choice, ...] = (
    Choice("fullscreen", "Fullscreen", "Takes the whole screen (-f). Best for playing."),
    Choice("borderless", "Borderless Window", "A window without decorations (-b)."),
    Choice("windowed", "Windowed", "A normal window you can move and resize."),
)

RESOLUTIONS: tuple[Choice, ...] = (
    Choice("auto", "Automatic", "Gamescope picks the size of the display or window."),
    Choice("1280x720", "1280 × 720", "720p"),
    Choice("1920x1080", "1920 × 1080", "1080p"),
    Choice("2560x1440", "2560 × 1440", "1440p"),
    Choice("3440x1440", "3440 × 1440", "Ultrawide 1440p"),
    Choice("3840x2160", "3840 × 2160", "4K"),
)

GAME_RESOLUTIONS: tuple[Choice, ...] = (
    Choice(
        "match",
        "Same as Game Output",
        "Uses VICTORY_OUTPUT from run.conf, so gamescope and the game agree on the size.",
    ),
    *RESOLUTIONS,
)

REFRESH_RATES: tuple[Choice, ...] = (
    Choice("auto", "Display Default", "Uses the refresh rate of the display."),
    Choice("30", "30 Hz", ""),
    Choice("60", "60 Hz", ""),
    Choice("75", "75 Hz", ""),
    Choice("120", "120 Hz", ""),
    Choice("144", "144 Hz", ""),
    Choice("165", "165 Hz", ""),
    Choice("240", "240 Hz", ""),
)

FILTERS: tuple[Choice, ...] = (
    Choice("linear", "Linear", "Smooth scaling. The default."),
    Choice("fsr", "AMD FSR 1", "Sharpened spatial upscaling, for a game resolution below the output."),
    Choice("nis", "NVIDIA Image Scaling", "Spatial upscaling with its own sharpening."),
    Choice("nearest", "Nearest Neighbour", "Sharp, blocky pixels."),
    Choice("pixel", "Pixel Art", "Integer-friendly scaling for pixel art."),
)

SCALERS: tuple[Choice, ...] = (
    Choice("auto", "Automatic", "Gamescope decides how the picture fits the output."),
    Choice("fit", "Fit", "Keeps the aspect ratio, with black bars if needed."),
    Choice("fill", "Fill", "Keeps the aspect ratio and crops what does not fit."),
    Choice("stretch", "Stretch", "Fills the output and ignores the aspect ratio."),
    Choice("integer", "Integer", "Whole-number multiples only, for crisp pixels."),
)

BACKENDS: tuple[Choice, ...] = (
    Choice("auto", "Automatic", "Gamescope picks the best way to show its window."),
    Choice("wayland", "Wayland", "A window on your Wayland desktop."),
    Choice("sdl", "SDL", "An SDL window, works on X11 and Wayland."),
    Choice("drm", "DRM (Own Session)", "Takes over the display, from a TTY only."),
)

SHARPNESS_MIN = 0
SHARPNESS_MAX = 20

# Dropdown catalogs by option name, so the UI and the tests agree on the valid values.
CATALOG: dict[str, tuple[Choice, ...]] = {
    "window_mode": WINDOW_MODES,
    "output_resolution": RESOLUTIONS,
    "game_resolution": GAME_RESOLUTIONS,
    "refresh_rate": REFRESH_RATES,
    "filter": FILTERS,
    "scaler": SCALERS,
    "backend": BACKENDS,
}

_RES_RE = re.compile(r"^\s*(\d{3,5})\s*[xX×]\s*(\d{3,5})\s*$")


def parse_resolution(text: str) -> tuple[int, int] | None:
    """Parse `2560x1440` into `(2560, 1440)`; None when it is not a size."""
    m = _RES_RE.match(text or "")
    if not m:
        return None
    return int(m.group(1)), int(m.group(2))


@dataclass(frozen=True)
class GamescopeOptions:
    """Every option the launcher exposes for gamescope. Defaults are a plain fullscreen session."""

    enabled: bool = False
    window_mode: str = "fullscreen"
    output_resolution: str = "auto"
    game_resolution: str = "match"
    refresh_rate: str = "auto"
    filter: str = "linear"
    scaler: str = "auto"
    sharpness: int = 5
    hdr: bool = False
    adaptive_sync: bool = False
    immediate_flips: bool = False
    mangoapp: bool = False
    grab_cursor: bool = False
    backend: str = "auto"
    extra_args: str = ""

    @classmethod
    def from_mapping(cls, raw: Mapping[str, object] | None) -> GamescopeOptions:
        """Build options from launcher.json data, dropping anything unknown or invalid."""
        if not isinstance(raw, Mapping):
            return cls()
        default = cls()
        values: dict[str, object] = {}
        for f in fields(cls):
            if f.name not in raw:
                continue
            value = raw[f.name]
            current = getattr(default, f.name)
            if isinstance(current, bool):
                values[f.name] = bool(value)
            elif isinstance(current, int):
                try:
                    values[f.name] = max(SHARPNESS_MIN, min(SHARPNESS_MAX, int(value)))  # type: ignore[arg-type]
                except (TypeError, ValueError):
                    continue
            else:
                text = str(value)
                choices = CATALOG.get(f.name)
                if choices is not None and text not in {c.value for c in choices}:
                    continue
                values[f.name] = text
        return cls(**values)  # type: ignore[arg-type]

    def to_mapping(self) -> dict[str, object]:
        return asdict(self)


@dataclass(frozen=True)
class Preset:
    key: str
    label: str
    detail: str
    values: Mapping[str, object]


PRESETS: tuple[Preset, ...] = (
    Preset(
        "fullscreen",
        "Fullscreen",
        "Full screen at the display's own size and refresh rate.",
        {"window_mode": "fullscreen", "output_resolution": "auto", "game_resolution": "match",
         "refresh_rate": "auto", "filter": "linear", "scaler": "auto", "hdr": False},
    ),
    Preset(
        "fsr-1080p",
        "Upscale 1080p with FSR 1",
        "The game draws at 1920 × 1080 and gamescope upscales it to the display.",
        {"window_mode": "fullscreen", "output_resolution": "auto", "game_resolution": "1920x1080",
         "refresh_rate": "auto", "filter": "fsr", "scaler": "fit", "sharpness": 5},
    ),
    Preset(
        "hdr",
        "HDR + VRR Fullscreen",
        "Fullscreen with --hdr-enabled and --adaptive-sync (pair with VICTORY_HDR=1 in Game Settings).",
        {"window_mode": "fullscreen", "output_resolution": "auto", "game_resolution": "match",
         "refresh_rate": "auto", "hdr": True, "adaptive_sync": True},
    ),
    Preset(
        "windowed",
        "Windowed 1080p",
        "A 1920 × 1080 window on the desktop, handy for testing.",
        {"window_mode": "windowed", "output_resolution": "1920x1080", "game_resolution": "match",
         "refresh_rate": "auto", "filter": "linear", "scaler": "fit", "hdr": False},
    ),
)


def apply_preset(opts: GamescopeOptions, key: str) -> GamescopeOptions:
    """Return `opts` with the values of preset `key` applied (unchanged for an unknown key)."""
    for preset in PRESETS:
        if preset.key == key:
            merged = opts.to_mapping()
            merged.update(preset.values)
            return GamescopeOptions.from_mapping(merged)
    return opts


def matching_preset(opts: GamescopeOptions) -> str:
    """Key of the preset whose values `opts` has, or "custom"."""
    data = opts.to_mapping()
    for preset in PRESETS:
        if all(data.get(k) == v for k, v in preset.values.items()):
            return preset.key
    return "custom"


def parse_extra_args(text: str) -> tuple[list[str], str]:
    """Split free-form extra arguments the way a shell would; returns (args, error)."""
    if not text.strip():
        return [], ""
    try:
        args = shlex.split(text)
    except ValueError as exc:
        return [], f"Extra arguments could not be read: {exc}"
    if "--" in args:
        return [], "Extra arguments must not contain “--”; the launcher adds it before run.sh."
    return args, ""


def build_gamescope_argv(opts: GamescopeOptions, *, game_output: str = "") -> list[str]:
    """Build `gamescope …` up to (and including) the `--` that precedes the game command.

    `game_output` is VICTORY_OUTPUT from run.conf; it fills the game (nested) resolution when
    the user picked "Same as Game Output".
    """
    argv: list[str] = ["gamescope"]

    out = parse_resolution(opts.output_resolution)
    if out:
        argv += ["-W", str(out[0]), "-H", str(out[1])]

    nested = parse_resolution(game_output) if opts.game_resolution == "match" else parse_resolution(
        opts.game_resolution
    )
    if nested:
        argv += ["-w", str(nested[0]), "-h", str(nested[1])]

    if opts.refresh_rate.isdigit():
        argv += ["-r", opts.refresh_rate]

    if opts.window_mode == "fullscreen":
        argv.append("-f")
    elif opts.window_mode == "borderless":
        argv.append("-b")

    if opts.filter != "linear":
        argv += ["-F", opts.filter]
        if opts.filter in ("fsr", "nis"):
            argv += ["--sharpness", str(max(SHARPNESS_MIN, min(SHARPNESS_MAX, opts.sharpness)))]
    if opts.scaler != "auto":
        argv += ["-S", opts.scaler]
    if opts.backend != "auto":
        argv += ["--backend", opts.backend]

    if opts.hdr:
        argv.append("--hdr-enabled")
    if opts.adaptive_sync:
        argv.append("--adaptive-sync")
    if opts.immediate_flips:
        argv.append("--immediate-flips")
    if opts.mangoapp:
        argv.append("--mangoapp")
    if opts.grab_cursor:
        argv.append("--force-grab-cursor")

    extra, _err = parse_extra_args(opts.extra_args)
    argv += extra
    argv.append("--")
    return argv


def describe_command(argv: list[str]) -> str:
    """Shell-quoted one-line preview of an argv for display."""
    return " ".join(shlex.quote(a) for a in argv)


def parse_gamescope_version(output: str) -> str:
    """Extract the version from `gamescope --version` output (e.g. `gamescope version 3.16.4`)."""
    m = re.search(r"gamescope[^\n]*?version\s+v?([0-9][^\s(]*)", output, re.IGNORECASE)
    if m:
        return m.group(1).strip().lstrip("v")
    m = re.search(r"\b(\d+\.\d+(?:\.\d+)?)\b", output)
    return m.group(1) if m else ""
