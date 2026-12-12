"""Pure benchmark configuration, command builder, run discovery, and telemetry parser.

Zero GTK/GLib/Cairo imports (enforced by tests/test_packaging.py). Parses
`local/benchmark/*/` artifacts (`buildwatch_benchmark.json`, `bench_stats.txt`,
`launcher_telemetry.json`, matching play logs, and `local/perf/samples-*.csv`),
computes OLS draw-normalized frame times and run-to-run deltas, and reads live
Linux DRM sysfs GPU telemetry for Mission Center / Resources-style graphs.
"""

from __future__ import annotations

import csv
import json
import math
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime, timezone
from enum import Enum
from pathlib import Path

from victory_launcher.core.commands import HostCommand, run_script_command
from victory_launcher.core.run_conf import RunConfDocument

_ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_BENCH_DIR_TS_RE = re.compile(r"^(\d{8})-(\d{6})-(rt|nort)(?:-(buildwatch|conf|portwatch))?$")
_RESULTS_DIR_RE = re.compile(r"Results:\s*(.+?)\s*$")
_STATS_FRAME_RE = re.compile(
    r"^(?P<ts>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)?\s*INFO\s+stats:\s+frame\s+(?P<fields>.+)$"
)
_KV_FLOAT_RE = re.compile(r"([a-z0-9_]+)=(-?\d+(?:\.\d+)?)")
_ISO_TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)")
_SAMPLE_CSV_TS_RE = re.compile(r"^samples-(\d{8})-(\d{6})\.csv$")


class BenchmarkProfile(Enum):
    """Supported automated benchmark profiles in run.sh."""

    MY_CONFIG = "my_config"
    BUILDWATCH = "buildwatch"
    PORTWATCH = "portwatch"

    @property
    def label(self) -> str:
        return {
            BenchmarkProfile.MY_CONFIG: "My Config",
            BenchmarkProfile.BUILDWATCH: "BuildWatch 1440p",
            BenchmarkProfile.PORTWATCH: "PortWatch 4K",
        }[self]

    @property
    def short_badge(self) -> str:
        return {
            BenchmarkProfile.MY_CONFIG: "Uses run.conf",
            BenchmarkProfile.BUILDWATCH: "Standardized 1440p",
            BenchmarkProfile.PORTWATCH: "4K Reference",
        }[self]

    @property
    def description(self) -> str:
        return {
            BenchmarkProfile.MY_CONFIG: (
                "Benchmarks your exact run.conf resolution, upscaler, HDR, Wayland, and tuning."
            ),
            BenchmarkProfile.BUILDWATCH: (
                "1440p · FSR 4 Quality · Series X · Frame Gen Off — repeatable across builds."
            ),
            BenchmarkProfile.PORTWATCH: (
                "3840×2160 · FSR 4 Quality · Series X · Frame Gen Off — 4K reference benchmark."
            ),
        }[self]


ROUTE_CHOICES: tuple[tuple[str, str, str], ...] = (
    ("downtown", "Downtown Loop (Comparable)", "Fixed 2400 m city loop with 30 s warm-up skip (best for comparing runs)."),
    ("", "Free-Roam (No Route)", "Loads into the world and records from spawn with a 60 s warm-up skip."),
    ("drive", "AI Drive (Experimental)", "AI drives in traffic; paths vary, so scores are not comparable."),
)

DURATION_CHOICES: tuple[tuple[int, str], ...] = (
    (6, "6 min (Full Downtown Lap)"),
    (2, "2 min (Quick Check)"),
    (5, "5 min (Standard)"),
    (10, "10 min (Extended Soak)"),
    (1, "1 min (Smoke Test)"),
)


@dataclass(frozen=True)
class BenchmarkConfig:
    """User-selected options for launching a benchmark run."""

    profile: BenchmarkProfile = BenchmarkProfile.MY_CONFIG
    ray_tracing: bool = True
    route: str = "downtown"
    minutes: int = 6
    ground_wait_s: int = 60
    use_gamescope: bool = False

    def to_mapping(self) -> dict[str, object]:
        return {
            "profile": self.profile.value,
            "ray_tracing": self.ray_tracing,
            "route": self.route,
            "minutes": self.minutes,
            "ground_wait_s": self.ground_wait_s,
            "use_gamescope": self.use_gamescope,
        }

    @classmethod
    def from_mapping(cls, raw: Mapping[str, object] | None) -> BenchmarkConfig:
        if not raw:
            return cls()
        prof_raw = str(raw.get("profile", BenchmarkProfile.MY_CONFIG.value) or "")
        try:
            profile = BenchmarkProfile(prof_raw)
        except ValueError:
            profile = BenchmarkProfile.MY_CONFIG
        route = str(raw.get("route", "downtown") or "").strip().lower()
        if route not in {"", "downtown", "drive"}:
            route = "downtown"
        try:
            minutes = int(raw.get("minutes", 6))  # type: ignore[arg-type]
        except (TypeError, ValueError):
            minutes = 6
        minutes = max(1, min(240, minutes))
        try:
            ground_wait = int(raw.get("ground_wait_s", 60))  # type: ignore[arg-type]
        except (TypeError, ValueError):
            ground_wait = 60
        ground_wait = max(60, min(300, ground_wait))
        rt_val = raw.get("ray_tracing", True)
        ray_tracing = bool(rt_val) if isinstance(rt_val, bool) else str(rt_val).lower() not in {"0", "false", "off"}
        return cls(
            profile=profile,
            ray_tracing=ray_tracing,
            route=route,
            minutes=minutes,
            ground_wait_s=ground_wait,
            use_gamescope=bool(raw.get("use_gamescope", False)),
        )


@dataclass(frozen=True)
class MyConfigSummary:
    """Human-readable summary of the user's current `run.conf` for the My Config card."""

    resolution: str
    console: str
    upscaler: str
    ray_tracing_on: bool
    ray_tracing_label: str
    frame_gen_on: bool
    frame_gen_label: str
    display_tags: tuple[str, ...]
    extra_tags: tuple[str, ...]
    fps_cap_note: str = ""

    @property
    def pill_tags(self) -> tuple[str, ...]:
        tags = [self.resolution, self.upscaler, self.ray_tracing_label]
        if self.frame_gen_on:
            tags.append(self.frame_gen_label)
        tags.append(self.console)
        tags.extend(self.display_tags)
        tags.extend(self.extra_tags)
        return tuple(t for t in tags if t)


def _truthy(value: str | None) -> bool:
    return (value or "").strip().lower() in {"1", "true", "yes", "on"}


def summarize_my_config(doc: RunConfDocument | None) -> MyConfigSummary:
    """Extract concise display pills from the user's `run.conf`."""
    if doc is None:
        return MyConfigSummary(
            resolution="Default",
            console="Series X",
            upscaler="FSR 4 Quality",
            ray_tracing_on=True,
            ray_tracing_label="RT On",
            frame_gen_on=False,
            frame_gen_label="FG Off",
            display_tags=(),
            extra_tags=(),
        )

    out_val, _ = doc.effective_value("VICTORY_OUTPUT")
    resolution = (out_val or "Auto").strip().replace("x", "×")

    con_val, _ = doc.effective_value("CONSOLE")
    console = "Series S" if (con_val or "").strip().lower() == "series-s" else "Series X"

    xess_val, _ = doc.effective_value("VICTORY_XESS")
    fsr_val, _ = doc.effective_value("VICTORY_FSR")
    scale_val, _ = doc.effective_value("VICTORY_RENDER_SCALE")
    if xess_val and xess_val.strip().lower() not in {"", "0", "off", "none"}:
        upscaler = f"XeSS {xess_val.strip().replace('-', ' ').title()}"
    elif fsr_val and fsr_val.strip().lower() not in {"", "0", "off", "none"}:
        upscaler = f"FSR 4 {fsr_val.strip().replace('-', ' ').title()}"
    elif scale_val and scale_val.strip() not in {"", "1", "1.0"}:
        upscaler = f"Scale {scale_val.strip()}×"
    else:
        upscaler = "Native"

    bvh_val, _ = doc.effective_value("VICTORY_BVH_BUILDER")
    rt_on = True if not (bvh_val or "").strip() else _truthy(bvh_val)
    hw_rt_val, _ = doc.effective_value("VICTORY_HW_RT")
    hw_rt_on = True if not (hw_rt_val or "").strip() else _truthy(hw_rt_val)
    rt_tuning_val, _ = doc.effective_value("VICTORY_RT_TUNING")
    rt_tuning = (rt_tuning_val or "").strip().lower()
    if rt_on:
        rt_label = "HWRT" if hw_rt_on else "SWRT"
        if rt_tuning and rt_tuning != "stock":
            rt_label = f"{rt_label} · {rt_tuning}"
    else:
        rt_label = "RT Off"

    fg_val, _ = doc.effective_value("VICTORY_FIDELITYFX_FRAMEGEN")
    fg_on = _truthy(fg_val)
    fg_direct_val, _ = doc.effective_value("VICTORY_FIDELITYFX_FRAMEGEN_DIRECT")
    fg_label = "FG Direct" if (fg_on and _truthy(fg_direct_val)) else ("Frame Gen" if fg_on else "FG Off")

    display_tags: list[str] = []
    wl_val, _ = doc.effective_value("VICTORY_WAYLAND")
    hdr_val, _ = doc.effective_value("VICTORY_HDR")
    pm_val, _ = doc.effective_value("VICTORY_PRESENT_MODE")
    if _truthy(wl_val):
        display_tags.append("Wayland")
    if _truthy(hdr_val):
        display_tags.append("HDR10")
    if pm_val and pm_val.strip().lower() in {"mailbox", "fifo", "immediate"}:
        display_tags.append(pm_val.strip().upper())

    extra_tags: list[str] = []
    vrs_val, _ = doc.effective_value("VICTORY_VRS")
    if _truthy(vrs_val):
        extra_tags.append("VRS")
    preset_val, _ = doc.effective_value("VICTORY_PRESET")
    if preset_val and preset_val.strip():
        extra_tags.append(f"Preset: {preset_val.strip()}")

    cap_note = ""
    interval_val, _ = doc.effective_value("VICTORY_FRAME_INTERVAL_MS")
    try:
        interval_ms = int((interval_val or "0").strip())
    except ValueError:
        interval_ms = 0
    if interval_ms > 0:
        cap_note = f"Your {interval_ms} ms frame cap in run.conf is uncapped automatically during benchmarks."

    return MyConfigSummary(
        resolution=resolution,
        console=console,
        upscaler=upscaler,
        ray_tracing_on=rt_on,
        ray_tracing_label=rt_label,
        frame_gen_on=fg_on,
        frame_gen_label=fg_label,
        display_tags=tuple(display_tags),
        extra_tags=tuple(extra_tags),
        fps_cap_note=cap_note,
    )


def build_benchmark_command(
    repo: Path,
    cfg: BenchmarkConfig,
    *,
    run_stale: bool = False,
    wrapper: Sequence[str] = (),
) -> HostCommand:
    """Build a safe `./run.sh play ...` command for automated benchmarking.

    Always passes `BENCH_NO_RESTART=1` so the game exits cleanly after writing
    benchmark artifacts rather than restarting into normal play.
    """
    extra: dict[str, str] = {
        "VICTORY_BENCH": "rt" if cfg.ray_tracing else "nort",
        "VICTORY_BENCH_MINUTES": str(max(1, min(240, cfg.minutes))),
        "BENCH_NO_RESTART": "1",
    }
    if cfg.route in {"downtown", "drive"}:
        extra["VICTORY_BENCH_ROUTE"] = cfg.route
    if cfg.profile is BenchmarkProfile.MY_CONFIG:
        extra["BENCH_USE_CONF"] = "1"
    elif cfg.profile is BenchmarkProfile.BUILDWATCH:
        extra["BENCH_PROFILE"] = "buildwatch"
    # PortWatch 4K is the default when neither BENCH_USE_CONF nor BENCH_PROFILE=buildwatch is set.
    if cfg.ground_wait_s > 60:
        extra["VICTORY_BENCH_GROUND_WAIT"] = str(min(300, cfg.ground_wait_s))

    return run_script_command(
        repo,
        "play",
        extra_vars=extra,
        run_stale=run_stale,
        wrapper=wrapper if cfg.use_gamescope else (),
    )


def describe_benchmark_command(cmd: HostCommand) -> str:
    """Compact human-readable command preview for the launcher UI."""
    parts = list(cmd.argv)
    # Collapse `<repo>/run.sh` to `./run.sh` for display readability.
    for i, tok in enumerate(parts):
        if tok.endswith("/run.sh"):
            parts[i] = "./run.sh"
            if i > 0 and parts[i - 1] == "bash":
                parts.pop(i - 1)
            break
    prefix = "RUN_STALE=1 " if cmd.env.get("RUN_STALE") == "1" else ""
    return prefix + " ".join(parts)


@dataclass(frozen=True)
class FrameSample:
    """One periodic frame-pacing sample from `stats: frame`."""

    elapsed_s: float
    fps: float
    frame_ms: float
    preparing_ms: float = 0.0
    gpu_wait_ms: float = 0.0
    copy_ms: float = 0.0
    draws: float = 0.0
    dropped: float = 0.0
    in_window: bool = True

    def to_dict(self) -> dict[str, object]:
        return {
            "t": round(self.elapsed_s, 2),
            "fps": round(self.fps, 2),
            "ms": round(self.frame_ms, 2),
            "prep": round(self.preparing_ms, 2),
            "gpu_wait": round(self.gpu_wait_ms, 2),
            "copy": round(self.copy_ms, 2),
            "draws": round(self.draws, 1),
            "dropped": round(self.dropped, 1),
            "win": self.in_window,
        }

    @classmethod
    def from_dict(cls, raw: Mapping[str, object]) -> FrameSample | None:
        try:
            return cls(
                elapsed_s=float(raw["t"]),  # type: ignore[arg-type]
                fps=float(raw["fps"]),  # type: ignore[arg-type]
                frame_ms=float(raw["ms"]),  # type: ignore[arg-type]
                preparing_ms=float(raw.get("prep", 0.0)),  # type: ignore[arg-type]
                gpu_wait_ms=float(raw.get("gpu_wait", 0.0)),  # type: ignore[arg-type]
                copy_ms=float(raw.get("copy", 0.0)),  # type: ignore[arg-type]
                draws=float(raw.get("draws", 0.0)),  # type: ignore[arg-type]
                dropped=float(raw.get("dropped", 0.0)),  # type: ignore[arg-type]
                in_window=bool(raw.get("win", True)),
            )
        except (KeyError, TypeError, ValueError):
            return None


@dataclass(frozen=True)
class GpuSample:
    """One periodic host GPU telemetry reading (sysfs DRM or samples-*.csv)."""

    elapsed_s: float
    gpu_busy_pct: float | None = None
    mem_busy_pct: float | None = None
    vram_used_gb: float | None = None
    vram_total_gb: float | None = None
    power_w: float | None = None
    temp_c: float | None = None
    sclk_mhz: float | None = None
    mclk_mhz: float | None = None

    def to_dict(self) -> dict[str, object]:
        out: dict[str, object] = {"t": round(self.elapsed_s, 2)}
        for key, val in (
            ("gpu", self.gpu_busy_pct),
            ("mem", self.mem_busy_pct),
            ("vram", self.vram_used_gb),
            ("vram_tot", self.vram_total_gb),
            ("w", self.power_w),
            ("temp", self.temp_c),
            ("sclk", self.sclk_mhz),
            ("mclk", self.mclk_mhz),
        ):
            if val is not None:
                out[key] = round(val, 2)
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, object]) -> GpuSample | None:
        try:
            t = float(raw["t"])  # type: ignore[arg-type]
        except (KeyError, TypeError, ValueError):
            return None

        def _opt(key: str) -> float | None:
            v = raw.get(key)
            if v is None:
                return None
            try:
                return float(v)  # type: ignore[arg-type]
            except (TypeError, ValueError):
                return None

        return cls(
            elapsed_s=t,
            gpu_busy_pct=_opt("gpu"),
            mem_busy_pct=_opt("mem"),
            vram_used_gb=_opt("vram"),
            vram_total_gb=_opt("vram_tot"),
            power_w=_opt("w"),
            temp_c=_opt("temp"),
            sclk_mhz=_opt("sclk"),
            mclk_mhz=_opt("mclk"),
        )


@dataclass(frozen=True)
class BenchmarkRun:
    """Complete parsed representation of one saved benchmark run directory."""

    run_id: str
    run_dir: Path
    timestamp: datetime | None
    profile: BenchmarkProfile
    ray_tracing: bool
    title: str
    verdict: str
    valid: bool
    warnings: tuple[str, ...]
    console: str
    gpu: str
    resolution: str
    upscaling: str
    frame_gen: str
    route: str
    route_status: str
    route_skip_s: float
    total_frames: int
    measured_seconds: float
    avg_fps: float
    low_1pct_fps: float
    low_01pct_fps: float
    min_equiv_fps: float
    lowest_1s_fps: float
    highest_1s_fps: float
    median_ms: float
    p90_ms: float
    p95_ms: float
    p99_ms: float
    longest_ms: float
    over_50ms: int
    over_100ms: int
    peak_vram_gb: float
    peak_ram_gb: float
    vram_budget_gb: float
    vram_points: tuple[tuple[str, float], ...]
    cpu: str = ""
    ram: str = ""
    os_name: str = ""
    kernel: str = ""
    version: str = ""
    note: str = ""
    screenshot_path: Path | None = None
    frame_samples: tuple[FrameSample, ...] = ()
    gpu_samples: tuple[GpuSample, ...] = ()
    ols_6500_ms: float | None = None
    mean_draws: float | None = None
    mean_gpu_wait_ms: float | None = None
    mean_preparing_ms: float | None = None
    mean_gpu_busy_pct: float | None = None
    mean_power_w: float | None = None
    report_text: str = ""
    results_text: str = ""
    json_text: str = ""

    @property
    def display_time(self) -> str:
        if self.timestamp is None:
            return self.run_id
        return self.timestamp.strftime("%Y-%m-%d %H:%M")

    @property
    def short_label(self) -> str:
        rt_tag = "RT On" if self.ray_tracing else "RT Off"
        return f"{self.display_time} · {self.profile.label} · {rt_tag} · {self.avg_fps:.1f} FPS"

    @property
    def vram_delta_gb(self) -> float | None:
        if len(self.vram_points) < 2:
            return None
        return round(self.vram_points[-1][1] - self.vram_points[0][1], 2)

    @property
    def ols_6500_fps(self) -> float | None:
        if self.ols_6500_ms is None or self.ols_6500_ms <= 0:
            return None
        return 1000.0 / self.ols_6500_ms


@dataclass(frozen=True)
class RunDelta:
    """Comparison metrics (`primary - baseline`)."""

    avg_fps_delta: float
    avg_fps_pct: float
    low_1pct_delta: float
    low_01pct_delta: float
    median_ms_delta: float
    p99_ms_delta: float
    peak_vram_delta: float
    over_50ms_delta: int
    ols_6500_ms_delta: float | None = None


def compute_run_delta(primary: BenchmarkRun, baseline: BenchmarkRun) -> RunDelta:
    """Compute signed metric deltas (`primary - baseline`)."""
    avg_delta = primary.avg_fps - baseline.avg_fps
    avg_pct = (avg_delta / baseline.avg_fps * 100.0) if baseline.avg_fps > 0 else 0.0
    ols_delta = (
        primary.ols_6500_ms - baseline.ols_6500_ms
        if primary.ols_6500_ms is not None and baseline.ols_6500_ms is not None
        else None
    )
    return RunDelta(
        avg_fps_delta=avg_delta,
        avg_fps_pct=avg_pct,
        low_1pct_delta=primary.low_1pct_fps - baseline.low_1pct_fps,
        low_01pct_delta=primary.low_01pct_fps - baseline.low_01pct_fps,
        median_ms_delta=primary.median_ms - baseline.median_ms,
        p99_ms_delta=primary.p99_ms - baseline.p99_ms,
        peak_vram_delta=primary.peak_vram_gb - baseline.peak_vram_gb,
        over_50ms_delta=primary.over_50ms - baseline.over_50ms,
        ols_6500_ms_delta=ols_delta,
    )


def strip_ansi(text: str) -> str:
    """Remove ANSI escape sequences from a log line."""
    return _ANSI_RE.sub("", text)


def parse_bench_dir_line(line: str) -> Path | None:
    """Extract benchmark output directory from run.sh's `Results: <path>` banner."""
    clean = strip_ansi(line).strip()
    if "Benchmark (" not in clean or "Results:" not in clean:
        return None
    m = _RESULTS_DIR_RE.search(clean)
    if not m:
        return None
    raw_path = m.group(1).strip()
    return Path(raw_path) if raw_path else None


def parse_bench_phase(line: str) -> str | None:
    """Detect user-friendly benchmark progress phase from a live stdout line."""
    clean = strip_ansi(line)
    if "Benchmark (" in clean and "Results:" in clean:
        return "Starting game…"
    if "native pipelines restored" in clean:
        return "Restoring GPU pipelines…"
    if "host mesh shader support" in clean:
        return "Initializing renderer…"
    if "the player is in the world; setup starts" in clean:
        return "World loaded · preparing route…"
    if "bench route:" in clean and ("waiting for the ground" in clean or "waiting for ground" in clean):
        return "Streaming route ground…"
    if "bench route:" in clean and (": start" in clean or "route started" in clean):
        return "Running benchmark route…"
    if "bench_results.txt" in clean or "buildwatch_benchmark.json" in clean:
        return "Writing benchmark report…"
    return None


def _parse_iso_utc(ts_str: str) -> float | None:
    try:
        dt = datetime.fromisoformat(ts_str.replace("Z", "+00:00"))
        return dt.timestamp()
    except ValueError:
        return None


def parse_stats_frame_line(line: str, *, origin_epoch: float | None = None) -> tuple[float | None, FrameSample] | None:
    """Parse one `INFO stats: frame fps=...` line.

    Returns `(epoch_seconds, FrameSample)` so callers can align timestamps or
    compute relative `elapsed_s` cleanly.
    """
    clean = strip_ansi(line).strip()
    m = _STATS_FRAME_RE.match(clean)
    if not m:
        return None
    fields = {k: float(v) for k, v in _KV_FLOAT_RE.findall(m.group("fields"))}
    if "fps" not in fields or "frame_ms" not in fields:
        return None
    epoch = _parse_iso_utc(m.group("ts")) if m.group("ts") else None
    elapsed = (epoch - origin_epoch) if (epoch is not None and origin_epoch is not None) else 0.0
    sample = FrameSample(
        elapsed_s=max(0.0, elapsed),
        fps=fields["fps"],
        frame_ms=fields["frame_ms"],
        preparing_ms=fields.get("preparing_ms", 0.0),
        gpu_wait_ms=fields.get("gpu_wait_ms", 0.0),
        copy_ms=fields.get("copy_ms", 0.0),
        draws=fields.get("draws", 0.0),
        dropped=fields.get("dropped", 0.0),
        in_window=True,
    )
    return epoch, sample


def compute_ols_at_6500_draws(samples: Sequence[FrameSample], *, target_draws: float = 6500.0) -> float | None:
    """Ordinary least squares estimate of `frame_ms` at `target_draws` draws.

    Filters to active world windows (`in_window` and `draws >= 500`, `frame_ms > 0`)
    so loading/menu frames never skew the slope.
    """
    pts = [(s.draws, s.frame_ms) for s in samples if s.in_window and s.draws >= 500.0 and s.frame_ms > 0.0]
    if len(pts) < 4:
        return None
    n = float(len(pts))
    mean_x = sum(x for x, _ in pts) / n
    mean_y = sum(y for _, y in pts) / n
    var_x = sum((x - mean_x) ** 2 for x, _ in pts)
    if var_x <= 1e-6:
        return mean_y
    cov_xy = sum((x - mean_x) * (y - mean_y) for x, y in pts)
    slope = cov_xy / var_x
    intercept = mean_y - slope * mean_x
    est = intercept + slope * target_draws
    return est if math.isfinite(est) and est > 0.0 else None


def save_launcher_telemetry(
    run_dir: Path,
    frame_samples: Sequence[FrameSample],
    gpu_samples: Sequence[GpuSample],
) -> Path:
    """Persist live telemetry collected by Xmemlauncher beside `buildwatch_benchmark.json`."""
    out = run_dir / "launcher_telemetry.json"
    payload = {
        "schema": 1,
        "frames": [s.to_dict() for s in frame_samples],
        "gpu": [g.to_dict() for g in gpu_samples],
    }
    tmp = out.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
    tmp.replace(out)
    return out


def load_launcher_telemetry(run_dir: Path) -> tuple[list[FrameSample], list[GpuSample]] | None:
    """Load `launcher_telemetry.json` from a run directory if present."""
    path = run_dir / "launcher_telemetry.json"
    if not path.is_file():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(raw, dict):
        return None
    frames = [
        fs
        for item in raw.get("frames", [])
        if isinstance(item, dict)
        if (fs := FrameSample.from_dict(item)) is not None
    ]
    gpus = [
        gs
        for item in raw.get("gpu", [])
        if isinstance(item, dict)
        if (gs := GpuSample.from_dict(item)) is not None
    ]
    return frames, gpus


def _parse_play_log_telemetry(log_path: Path, *, skip_s: float = 30.0) -> tuple[list[FrameSample], float | None]:
    """Extract `stats: frame` time-series from a matching play log.

    Aligns `t=0` to the route start line when present, otherwise to the first
    3D world sample (`draws >= 500`). Returns `(samples, origin_epoch)`.
    """
    route_start_epoch: float | None = None
    first_world_epoch: float | None = None
    raw_frames: list[tuple[float, FrameSample]] = []

    try:
        with log_path.open("r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if "stats" not in line and "bench route" not in line:
                    continue
                clean = strip_ansi(line)
                if "bench route:" in clean and (": start" in clean or "route started" in clean):
                    m = _ISO_TS_RE.match(clean.strip())
                    if m:
                        ep = _parse_iso_utc(m.group(1))
                        if ep is not None and route_start_epoch is None:
                            route_start_epoch = ep
                elif "stats: frame " in clean:
                    parsed = parse_stats_frame_line(clean)
                    if parsed is not None:
                        ep, sample = parsed
                        if ep is not None:
                            if first_world_epoch is None and sample.draws >= 500.0:
                                first_world_epoch = ep
                            raw_frames.append((ep, sample))
    except OSError:
        return [], None

    origin = route_start_epoch or first_world_epoch
    if origin is None or not raw_frames:
        return [], None

    # Keep world frames (filter out pre-world menu frames at 900+ FPS / <100 draws).
    samples: list[FrameSample] = []
    for ep, s in raw_frames:
        if ep < origin - 1.0:
            continue
        if s.draws < 100.0 and s.fps > 200.0:
            continue
        elapsed = max(0.0, ep - origin)
        samples.append(
            FrameSample(
                elapsed_s=elapsed,
                fps=s.fps,
                frame_ms=s.frame_ms,
                preparing_ms=s.preparing_ms,
                gpu_wait_ms=s.gpu_wait_ms,
                copy_ms=s.copy_ms,
                draws=s.draws,
                dropped=s.dropped,
                in_window=elapsed >= skip_s,
            )
        )
    return samples, origin


def _parse_samples_csv(csv_path: Path, *, origin_epoch: float | None = None) -> list[GpuSample]:
    """Parse a `local/perf/samples-*.csv` telemetry capture into `GpuSample` entries."""
    out: list[GpuSample] = []
    first_epoch = origin_epoch
    try:
        with csv_path.open("r", encoding="utf-8", errors="replace") as fh:
            reader = csv.DictReader(fh)
            for row in reader:
                ts_raw = (row.get("utc") or "").strip()
                if not ts_raw:
                    continue
                ep = _parse_iso_utc(ts_raw + "Z" if not ts_raw.endswith("Z") else ts_raw)
                if ep is None:
                    continue
                if first_epoch is None:
                    first_epoch = ep
                if origin_epoch is not None and ep < origin_epoch - 1.0:
                    continue
                elapsed = max(0.0, ep - first_epoch)

                def _f(name: str) -> float | None:
                    v = (row.get(name) or "").strip()
                    if not v:
                        return None
                    try:
                        return float(v)
                    except ValueError:
                        return None

                out.append(
                    GpuSample(
                        elapsed_s=elapsed,
                        gpu_busy_pct=_f("gpu_busy"),
                        mem_busy_pct=_f("mem_busy"),
                        power_w=_f("power_w"),
                        sclk_mhz=_f("sclk_mhz"),
                        mclk_mhz=_f("mclk_mhz"),
                    )
                )
    except OSError:
        return []
    # Downsample to ~1.5 s spacing if huge so rendering stays snappy.
    if len(out) > 400:
        step = max(1, len(out) // 300)
        out = out[::step]
    return out


def _index_play_logs_by_bench_id(repo: Path) -> dict[str, Path]:
    """Quick header scan (first 4 KiB) of `local/run/play-*.log` matching benchmark run IDs."""
    run_dir = repo / "local" / "run"
    if not run_dir.is_dir():
        return {}
    mapping: dict[str, Path] = {}
    try:
        logs = sorted(run_dir.glob("play-*.log"), key=lambda p: p.stat().st_mtime, reverse=True)[:40]
    except OSError:
        return {}
    for log_path in logs:
        try:
            with log_path.open("rb") as fh:
                head = fh.read(4096).decode("utf-8", errors="replace")
        except OSError:
            continue
        for line in head.splitlines():
            bench_dir = parse_bench_dir_line(line)
            if bench_dir is not None:
                mapping.setdefault(bench_dir.name, log_path)
                break
    return mapping


def _find_matching_samples_csv(repo: Path, bench_ts: datetime | None) -> Path | None:
    """Match a `local/perf/samples-YYYYMMDD-HHMMSS.csv` within ±15 s of `bench_ts`."""
    if bench_ts is None:
        return None
    perf_dir = repo / "local" / "perf"
    if not perf_dir.is_dir():
        return None
    best: tuple[float, Path] | None = None
    try:
        entries = list(perf_dir.glob("samples-*.csv"))
    except OSError:
        return None
    for csv_path in entries:
        m = _SAMPLE_CSV_TS_RE.match(csv_path.name)
        if not m:
            continue
        try:
            csv_ts = datetime.strptime(f"{m.group(1)}-{m.group(2)}", "%Y%m%d-%H%M%S")
        except ValueError:
            continue
        diff = abs((csv_ts - bench_ts).total_seconds())
        if diff <= 15.0 and (best is None or diff < best[0]):
            best = (diff, csv_path)
    return best[1] if best is not None else None


def _parse_bench_stats_txt(path: Path) -> dict[str, str]:
    values: dict[str, str] = {}
    if not path.is_file():
        return values
    try:
        for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if "=" in raw:
                k, v = raw.split("=", 1)
                values[k.strip()] = v.strip()
    except OSError:
        return {}
    return values


def _parse_dir_metadata(run_id: str) -> tuple[datetime | None, bool, BenchmarkProfile]:
    m = _BENCH_DIR_TS_RE.match(run_id)
    if not m:
        return None, True, BenchmarkProfile.PORTWATCH
    try:
        ts = datetime.strptime(f"{m.group(1)}-{m.group(2)}", "%Y%m%d-%H%M%S")
    except ValueError:
        ts = None
    rt = m.group(3) == "rt"
    tag = m.group(4) or ""
    if tag == "conf":
        prof = BenchmarkProfile.MY_CONFIG
    elif tag == "buildwatch":
        prof = BenchmarkProfile.BUILDWATCH
    else:
        prof = BenchmarkProfile.PORTWATCH
    return ts, rt, prof


def parse_benchmark_run(
    run_dir: Path,
    *,
    matched_log: Path | None = None,
    matched_csv: Path | None = None,
) -> BenchmarkRun | None:
    """Parse one `local/benchmark/<run_id>` folder into a `BenchmarkRun`."""
    json_path = run_dir / "buildwatch_benchmark.json"
    stats_path = run_dir / "bench_stats.txt"
    if not json_path.is_file() and not stats_path.is_file():
        return None

    ts, dir_rt, dir_profile = _parse_dir_metadata(run_dir.name)
    stats = _parse_bench_stats_txt(stats_path)

    raw_json: dict[str, object] = {}
    json_text = ""
    if json_path.is_file():
        try:
            json_text = json_path.read_text(encoding="utf-8", errors="replace")
            parsed = json.loads(json_text)
            if isinstance(parsed, dict):
                raw_json = parsed
        except (OSError, json.JSONDecodeError):
            raw_json = {}

    specs = raw_json.get("specs") if isinstance(raw_json.get("specs"), dict) else {}
    perf = raw_json.get("performance") if isinstance(raw_json.get("performance"), dict) else {}
    ft = raw_json.get("frameTime") if isinstance(raw_json.get("frameTime"), dict) else {}
    meta = raw_json.get("meta") if isinstance(raw_json.get("meta"), dict) else {}
    vram_g = raw_json.get("vramGrowth") if isinstance(raw_json.get("vramGrowth"), dict) else {}

    def _fstat(key: str, default: float = 0.0) -> float:
        try:
            return float(stats.get(key, default))
        except (TypeError, ValueError):
            return default

    def _istat(key: str, default: int = 0) -> int:
        try:
            return int(float(stats.get(key, default)))
        except (TypeError, ValueError):
            return default

    bars: dict[str, float] = {}
    for item in perf.get("bars", []) if isinstance(perf.get("bars"), list) else []:
        if isinstance(item, dict) and "label" in item and "value" in item:
            try:
                bars[str(item["label"])] = float(item["value"])
            except (TypeError, ValueError):
                pass

    prof_meta = str(meta.get("profile", "") or "").strip().lower()
    if prof_meta == "conf":
        profile = BenchmarkProfile.MY_CONFIG
    elif prof_meta == "buildwatch":
        profile = BenchmarkProfile.BUILDWATCH
    elif prof_meta == "portwatch":
        profile = BenchmarkProfile.PORTWATCH
    else:
        profile = dir_profile

    rt_str = str(specs.get("rayTracing", "") or "").strip().lower()
    ray_tracing = dir_rt if not rt_str else (rt_str == "on")

    avg_fps = bars.get("Average", _fstat("average"))
    low_1pct = bars.get("1% Low", _fstat("low_1pct"))
    low_01pct = bars.get("0.1% Low", _fstat("low_01pct"))
    min_equiv = bars.get("Min Equiv", _fstat("min_equiv"))
    lowest_1s = float(meta.get("lowestFps", _fstat("lowest")) or 0.0)
    highest_1s = float(meta.get("highestFps", _fstat("highest")) or 0.0)

    total_frames = int(ft.get("totalFrames", _istat("frames")) or 0)
    measured_seconds = _fstat("seconds", 0.0)
    if measured_seconds <= 0.0 and avg_fps > 0 and total_frames > 0:
        measured_seconds = total_frames / avg_fps

    median_ms = float(ft.get("medianMs", _fstat("median_ms")) or 0.0)
    p90_ms = float(ft.get("p90Ms", _fstat("p90_ms")) or 0.0)
    p95_ms = float(ft.get("p95Ms", _fstat("p95_ms")) or 0.0)
    p99_ms = float(ft.get("p99Ms", _fstat("p99_ms")) or 0.0)
    longest_ms = float(ft.get("longestMs", _fstat("longest_ms")) or 0.0)
    over_50ms = int(ft.get("over50Ms", _istat("over_50ms")) or 0)
    over_100ms = int(ft.get("over100Ms", _istat("over_100ms")) or 0)

    peak_vram = float(meta.get("peakVramGb", _fstat("vram_gb")) or 0.0)
    peak_ram = float(meta.get("peakRamGb", _fstat("ram_gb")) or 0.0)
    vram_budget = float(vram_g.get("budgetGb", 0.0) or 0.0)

    vram_pts: list[tuple[str, float]] = []
    if isinstance(vram_g.get("points"), list):
        for pt in vram_g["points"]:
            if isinstance(pt, dict) and "label" in pt and "gb" in pt:
                try:
                    vram_pts.append((str(pt["label"]), float(pt["gb"])))
                except (TypeError, ValueError):
                    pass
    if not vram_pts and stats.get("vram_points"):
        raw_vals = [v.strip() for v in stats["vram_points"].split(",") if v.strip()]
        labels = ["Start", "20%", "40%", "60%", "80%", "End"]
        for i, v in enumerate(raw_vals):
            try:
                lbl = labels[i] if i < len(labels) else f"P{i + 1}"
                vram_pts.append((lbl, float(v)))
            except ValueError:
                pass
    if vram_budget <= 0.0 and peak_vram > 0.0:
        vram_budget = max(12.0, math.ceil(peak_vram / 4.0) * 4.0)

    route = str(meta.get("route", stats.get("route", "")) or "")
    route_status = str(meta.get("routeStatus", stats.get("route_status", "")) or "")
    route_skip = _fstat("route_skip", 30.0 if route else 60.0)

    w_width = stats.get("width", "")
    w_height = stats.get("height", "")
    default_res = f"{w_width} × {w_height}" if (w_width and w_height) else "Unknown"
    resolution = str(specs.get("resolution", default_res) or default_res)
    upscaling = str(specs.get("upscaling", "FSR 4 Quality") or "FSR 4 Quality")
    frame_gen = str(specs.get("frameGen", "Disabled") or "Disabled")
    console = str(specs.get("consoleProfile", "Xbox Series X") or "Xbox Series X")
    gpu = str(specs.get("gpu", "") or "")

    verdict = str(raw_json.get("verdict", "") or "")
    if not verdict:
        verdict = "Playable (30+ FPS Target Met)" if avg_fps >= 30.0 else "Below 30 FPS Target"
    title = str(raw_json.get("title", "") or f"VIctory-xmem Benchmark ({'RT on' if ray_tracing else 'RT off'})")
    valid = bool(meta.get("valid", True))
    raw_warns = meta.get("warnings", [])
    warnings = tuple(str(w) for w in raw_warns) if isinstance(raw_warns, list) else ()

    screenshot = run_dir / "screenshot.png"
    screenshot_path = screenshot if screenshot.is_file() else None

    report_path = run_dir / "buildwatch_report.txt"
    results_path = run_dir / "bench_results.txt"
    report_text = report_path.read_text(encoding="utf-8", errors="replace") if report_path.is_file() else ""
    results_text = results_path.read_text(encoding="utf-8", errors="replace") if results_path.is_file() else ""

    # Load rich time-series telemetry (launcher_telemetry.json preferred; fallback to matched play log & CSV).
    frame_samples: list[FrameSample] = []
    gpu_samples: list[GpuSample] = []
    loaded = load_launcher_telemetry(run_dir)
    if loaded is not None:
        frame_samples, gpu_samples = loaded
    else:
        origin_epoch: float | None = None
        if matched_log is not None and matched_log.is_file():
            frame_samples, origin_epoch = _parse_play_log_telemetry(matched_log, skip_s=route_skip)
        if matched_csv is not None and matched_csv.is_file():
            gpu_samples = _parse_samples_csv(matched_csv, origin_epoch=origin_epoch)

    in_win = [s for s in frame_samples if s.in_window and s.draws >= 500.0]
    ols_6500 = compute_ols_at_6500_draws(frame_samples)
    mean_draws = (sum(s.draws for s in in_win) / len(in_win)) if in_win else None
    mean_gpu_wait = (sum(s.gpu_wait_ms for s in in_win) / len(in_win)) if in_win else None
    mean_prep = (sum(s.preparing_ms for s in in_win) / len(in_win)) if in_win else None

    busy_vals = [g.gpu_busy_pct for g in gpu_samples if g.gpu_busy_pct is not None and g.gpu_busy_pct > 5.0]
    pow_vals = [g.power_w for g in gpu_samples if g.power_w is not None and g.power_w > 10.0]
    mean_busy = (sum(busy_vals) / len(busy_vals)) if busy_vals else None
    mean_pow = (sum(pow_vals) / len(pow_vals)) if pow_vals else None

    return BenchmarkRun(
        run_id=run_dir.name,
        run_dir=run_dir,
        timestamp=ts,
        profile=profile,
        ray_tracing=ray_tracing,
        title=title,
        verdict=verdict,
        valid=valid,
        warnings=warnings,
        console=console,
        gpu=gpu,
        resolution=resolution,
        upscaling=upscaling,
        frame_gen=frame_gen,
        route=route,
        route_status=route_status,
        route_skip_s=route_skip,
        total_frames=total_frames,
        measured_seconds=measured_seconds,
        avg_fps=avg_fps,
        low_1pct_fps=low_1pct,
        low_01pct_fps=low_01pct,
        min_equiv_fps=min_equiv,
        lowest_1s_fps=lowest_1s,
        highest_1s_fps=highest_1s,
        median_ms=median_ms,
        p90_ms=p90_ms,
        p95_ms=p95_ms,
        p99_ms=p99_ms,
        longest_ms=longest_ms,
        over_50ms=over_50ms,
        over_100ms=over_100ms,
        peak_vram_gb=peak_vram,
        peak_ram_gb=peak_ram,
        vram_budget_gb=vram_budget,
        vram_points=tuple(vram_pts),
        cpu=str(meta.get("cpu", "") or ""),
        ram=str(meta.get("ram", "") or ""),
        os_name=str(meta.get("os", "") or ""),
        kernel=str(meta.get("kernel", "") or ""),
        version=str(meta.get("version", "") or ""),
        note=str(raw_json.get("note", "") or ""),
        screenshot_path=screenshot_path,
        frame_samples=tuple(frame_samples),
        gpu_samples=tuple(gpu_samples),
        ols_6500_ms=ols_6500,
        mean_draws=mean_draws,
        mean_gpu_wait_ms=mean_gpu_wait,
        mean_preparing_ms=mean_prep,
        mean_gpu_busy_pct=mean_busy,
        mean_power_w=mean_pow,
        report_text=report_text,
        results_text=results_text,
        json_text=json_text,
    )


def discover_benchmark_runs(repo: Path, *, limit: int = 50) -> list[BenchmarkRun]:
    """Discover and parse saved benchmark runs under `<repo>/local/benchmark/`."""
    bench_root = repo / "local" / "benchmark"
    if not bench_root.is_dir():
        return []
    try:
        dirs = sorted(
            (p for p in bench_root.iterdir() if p.is_dir()),
            key=lambda p: p.name,
            reverse=True,
        )[:limit]
    except OSError:
        return []

    log_index = _index_play_logs_by_bench_id(repo)
    runs: list[BenchmarkRun] = []
    for d in dirs:
        ts, _, _ = _parse_dir_metadata(d.name)
        run = parse_benchmark_run(
            d,
            matched_log=log_index.get(d.name),
            matched_csv=_find_matching_samples_csv(repo, ts),
        )
        if run is not None:
            runs.append(run)
    return runs


def format_markdown_summary(run: BenchmarkRun, compare: BenchmarkRun | None = None) -> str:
    """Format a clean Markdown summary ready to paste into GitHub issues or chat."""
    rt_label = "RT On" if run.ray_tracing else "RT Off"
    lines = [
        f"### {run.title}",
        f"- **Profile:** {run.profile.label} ({rt_label}) · {run.resolution} · {run.upscaling} · FG: {run.frame_gen}",
        f"- **Route & Window:** {run.route or 'Free-roam'} · {run.total_frames:,} frames ({run.measured_seconds:.0f} s)",
        f"- **FPS:** Avg **{run.avg_fps:.1f}** · 1% Low **{run.low_1pct_fps:.1f}** · 0.1% Low **{run.low_01pct_fps:.1f}** · Min Equiv {run.min_equiv_fps:.1f}",
        f"- **Frame Time:** Median **{run.median_ms:.1f} ms** · p95 {run.p95_ms:.1f} ms · p99 {run.p99_ms:.1f} ms · Longest {run.longest_ms:.1f} ms ({run.over_50ms} >50 ms, {run.over_100ms} >100 ms)",
        f"- **Memory:** Peak VRAM **{run.peak_vram_gb:.2f} GB** (RAM {run.peak_ram_gb:.1f} GB)",
    ]
    if run.ols_6500_ms is not None and run.ols_6500_fps is not None:
        lines.append(f"- **Draw-Normalized (`OLS @ 6.5k`):** **{run.ols_6500_ms:.2f} ms** ({run.ols_6500_fps:.2f} FPS)")
    if run.version:
        lines.append(f"- **Build:** `{run.version}`")
    if compare is not None:
        d = compute_run_delta(run, compare)
        lines.append(
            f"- **vs `{compare.run_id}`:** Avg {d.avg_fps_delta:+.1f} FPS ({d.avg_fps_pct:+.1f}%), "
            f"1% Low {d.low_1pct_delta:+.1f} FPS, Median {d.median_ms_delta:+.1f} ms, "
            f"p99 {d.p99_ms_delta:+.1f} ms, VRAM {d.peak_vram_delta:+.2f} GB"
        )
    return "\n".join(lines) + "\n"


def _read_sysfs_int(path: Path) -> int | None:
    try:
        return int(path.read_text(encoding="utf-8").strip(), 0)
    except (OSError, ValueError):
        return None


def find_primary_drm_device(sysfs_drm: Path = Path("/sys/class/drm")) -> Path | None:
    """Locate the primary discrete GPU device folder under `/sys/class/drm/card*/device`."""
    if not sysfs_drm.is_dir():
        return None
    candidates: list[tuple[int, Path]] = []
    try:
        cards = sorted(sysfs_drm.glob("card[0-9]"))
    except OSError:
        return None
    for card in cards:
        dev = card / "device"
        if not dev.is_dir():
            continue
        vendor = _read_sysfs_int(dev / "vendor")
        vram = _read_sysfs_int(dev / "mem_info_vram_total") or 0
        busy = (dev / "gpu_busy_percent").is_file()
        # Rank discrete AMD/Intel/NVIDIA GPUs with large VRAM and busy counters highest.
        score = 0
        if vram >= 2 * 1024**3:
            score += 100
        if busy:
            score += 50
        if vendor == 0x1002:
            score += 20
        score += min(40, vram // (1024**3))
        candidates.append((score, dev))
    if not candidates:
        return None
    candidates.sort(key=lambda pair: pair[0], reverse=True)
    return candidates[0][1]


def read_live_gpu_sample(
    device_dir: Path | None = None,
    *,
    elapsed_s: float = 0.0,
) -> GpuSample | None:
    """Read an instantaneous GPU telemetry snapshot from Linux DRM sysfs."""
    dev = device_dir if device_dir is not None else find_primary_drm_device()
    if dev is None or not dev.is_dir():
        return None

    gpu_busy = _read_sysfs_int(dev / "gpu_busy_percent")
    mem_busy = _read_sysfs_int(dev / "mem_busy_percent")
    vram_used = _read_sysfs_int(dev / "mem_info_vram_used")
    vram_total = _read_sysfs_int(dev / "mem_info_vram_total")

    power_w: float | None = None
    temp_c: float | None = None
    sclk_mhz: float | None = None
    mclk_mhz: float | None = None

    hwmon_root = dev / "hwmon"
    if hwmon_root.is_dir():
        hwmons = sorted(hwmon_root.glob("hwmon*"))
        if hwmons:
            hw = hwmons[0]
            p_uw = _read_sysfs_int(hw / "power1_average")
            if p_uw is None:
                p_uw = _read_sysfs_int(hw / "power1_input")
            if p_uw is not None and p_uw > 0:
                power_w = p_uw / 1_000_000.0
            t_mc = _read_sysfs_int(hw / "temp2_input")
            if t_mc is None:
                t_mc = _read_sysfs_int(hw / "temp1_input")
            if t_mc is not None and t_mc > 0:
                temp_c = t_mc / 1000.0
            f1 = _read_sysfs_int(hw / "freq1_input")
            if f1 is not None and f1 > 0:
                sclk_mhz = f1 / 1_000_000.0
            f2 = _read_sysfs_int(hw / "freq2_input")
            if f2 is not None and f2 > 0:
                mclk_mhz = f2 / 1_000_000.0

    if all(v is None for v in (gpu_busy, mem_busy, vram_used, power_w, temp_c, sclk_mhz)):
        return None

    return GpuSample(
        elapsed_s=elapsed_s,
        gpu_busy_pct=float(gpu_busy) if gpu_busy is not None else None,
        mem_busy_pct=float(mem_busy) if mem_busy is not None else None,
        vram_used_gb=(vram_used / (1024.0**3)) if vram_used is not None else None,
        vram_total_gb=(vram_total / (1024.0**3)) if vram_total is not None else None,
        power_w=power_w,
        temp_c=temp_c,
        sclk_mhz=sclk_mhz,
        mclk_mhz=mclk_mhz,
    )
