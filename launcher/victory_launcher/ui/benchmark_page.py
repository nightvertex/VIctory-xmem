"""Benchmarks page: GNOME Resources & Mission Center-inspired runner and telemetry dashboard."""

from __future__ import annotations

import math
from collections.abc import Callable
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gdk, Gio, GLib, Gtk, Pango

from victory_launcher.core.benchmark import (
    DURATION_CHOICES,
    ROUTE_CHOICES,
    BenchmarkConfig,
    BenchmarkProfile,
    BenchmarkRun,
    FrameSample,
    GpuSample,
    MyConfigSummary,
    build_benchmark_command,
    compute_run_delta,
    describe_benchmark_command,
    format_markdown_summary,
    summarize_my_config,
)
from victory_launcher.core.hardware import HardwareProfile
from victory_launcher.core.run_conf import RunConfDocument
from victory_launcher.ui.charts import (
    BarItem,
    ChartSeries,
    HorizontalBarChart,
    PercentileLadderChart,
    ReferenceLine,
    SparklineWidget,
    TimeSeriesChart,
)
from victory_launcher.ui.markup import esc, make_action_row
from victory_launcher.ui.responsive import ResponsivePage


def _make_dot(color_key: str) -> Gtk.Box:
    dot = Gtk.Box(valign=Gtk.Align.CENTER)
    dot.add_css_class("bench-dot")
    dot.add_css_class(f"bench-dot-{color_key}")
    return dot


def _format_mmss(seconds: float) -> str:
    s = max(0, int(round(seconds)))
    return f"{s // 60}:{s % 60:02d}"


class _KpiTile(Gtk.Box):
    """GNOME Resources-style hero metric card with tabular numerals and delta badge."""

    def __init__(self, title: str, *, accent_css: str) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, spacing=4, hexpand=True)
        self.add_css_class("card")
        self.add_css_class("bench-kpi-card")
        self.add_css_class(accent_css)

        top = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        self._eyebrow = Gtk.Label(label=title.upper(), xalign=0, hexpand=True)
        self._eyebrow.add_css_class("bench-eyebrow")
        self._delta = Gtk.Label(label="", valign=Gtk.Align.CENTER)
        self._delta.add_css_class("bench-delta-pill")
        self._delta.set_visible(False)
        top.append(self._eyebrow)
        top.append(self._delta)
        self.append(top)

        val_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=5)
        self._val = Gtk.Label(label="—", xalign=0)
        self._val.add_css_class("bench-kpi-value")
        self._unit = Gtk.Label(label="", xalign=0, valign=Gtk.Align.END, margin_bottom=4)
        self._unit.add_css_class("bench-kpi-unit")
        val_row.append(self._val)
        val_row.append(self._unit)
        self.append(val_row)

        self._sub = Gtk.Label(label="", xalign=0, ellipsize=Pango.EllipsizeMode.END)
        self._sub.add_css_class("bench-kpi-sub")
        self.append(self._sub)

    def update(
        self,
        value: str,
        unit: str,
        subtitle: str,
        *,
        delta_text: str = "",
        delta_good: bool | None = None,
    ) -> None:
        self._val.set_label(value)
        self._unit.set_label(unit)
        self._sub.set_label(subtitle)
        for cls in ("bench-delta-good", "bench-delta-bad", "bench-delta-neutral"):
            self._delta.remove_css_class(cls)
        if delta_text:
            self._delta.set_label(delta_text)
            if delta_good is True:
                self._delta.add_css_class("bench-delta-good")
            elif delta_good is False:
                self._delta.add_css_class("bench-delta-bad")
            else:
                self._delta.add_css_class("bench-delta-neutral")
            self._delta.set_visible(True)
        else:
            self._delta.set_visible(False)


class _LiveTelemetryTile(Gtk.Box):
    """Mission Center-style compact live hardware tile with scrolling sparkline."""

    def __init__(self, title: str, *, color_key: str, y_max: float = 100.0) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, spacing=6, hexpand=True)
        self.add_css_class("card")
        self.add_css_class("bench-live-tile")

        hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        hdr.append(_make_dot(color_key))
        lbl = Gtk.Label(label=title.upper(), xalign=0, hexpand=True)
        lbl.add_css_class("bench-eyebrow")
        hdr.append(lbl)
        self._sub = Gtk.Label(label="", xalign=1)
        self._sub.add_css_class("caption")
        self._sub.add_css_class("dimmed")
        hdr.append(self._sub)
        self.append(hdr)

        self._val = Gtk.Label(label="—", xalign=0)
        self._val.add_css_class("bench-live-value")
        self.append(self._val)

        self.sparkline = SparklineWidget(color_key=color_key, height=44)
        self._y_max = y_max
        self.append(self.sparkline)

    def push_reading(self, value_num: float, value_text: str, sub_text: str = "", *, y_max: float | None = None) -> None:
        self._val.set_label(value_text)
        self._sub.set_label(sub_text)
        self.sparkline.push(value_num, y_max=y_max or self._y_max)


class BenchmarkPage(Gtk.Box):
    """Native Libadwaita Benchmarks tab with runner, live telemetry, and interactive graphs."""

    def __init__(
        self,
        *,
        on_start_benchmark: Callable[[BenchmarkConfig], None],
        on_stop_benchmark: Callable[[], None],
        on_open_settings: Callable[[], None],
        on_open_path: Callable[[Path], None],
        on_refresh_runs: Callable[[], None],
        on_config_changed: Callable[[BenchmarkConfig], None],
        on_toast: Callable[[str], None],
    ) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._on_start = on_start_benchmark
        self._on_stop = on_stop_benchmark
        self._on_open_settings = on_open_settings
        self._on_open_path = on_open_path
        self._on_refresh_runs = on_refresh_runs
        self._on_config_changed = on_config_changed
        self._on_toast = on_toast

        self._repo: Path | None = None
        self._doc: RunConfDocument | None = None
        self._hw: HardwareProfile | None = None
        self._cfg = BenchmarkConfig()
        self._my_summary: MyConfigSummary = summarize_my_config(None)
        self._can_play = False
        self._running_any = False
        self._running_benchmark = False
        self._gamescope_enabled_globally = False
        self._gamescope_wrapper: tuple[str, ...] = ()
        self._syncing_controls = False

        self._runs: list[BenchmarkRun] = []
        self._selected_run: BenchmarkRun | None = None
        self._compare_run: BenchmarkRun | None = None
        self._main_chart_mode = "fps"   # fps | frametime | breakdown | draws
        self._gpu_chart_mode = "vram"   # vram | busy | power | clocks

        self._live_frames: list[FrameSample] = []
        self._live_target_s: float = 360.0

        self._page = ResponsivePage(max_width=1680)
        self.append(self._page)

        self._build_runner_section()
        self._build_live_system_strip()
        self._build_running_panel()
        self._build_empty_state()
        self._build_results_dashboard()

        self._apply_config_to_widgets()
        self._update_command_preview()

    # ------------------------------------------------------------------
    # Section 1: Hero Benchmark Runner & Profile Picker
    # ------------------------------------------------------------------

    def _build_runner_section(self) -> None:
        group = Adw.PreferencesGroup()
        card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=14)
        card.add_css_class("card")
        card.add_css_class("hero-card")

        # Top title + primary Launch/Stop CTA row
        top_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14)
        title_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=3, hexpand=True)
        title_line = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        hero_icon = Gtk.Image(icon_name="power-profile-performance-symbolic", pixel_size=24)
        title_lbl = Gtk.Label(label="Benchmark Suite", xalign=0)
        title_lbl.add_css_class("title-2")
        self._runner_pill = Gtk.Label(label="Ready", valign=Gtk.Align.CENTER)
        self._runner_pill.add_css_class("status-pill")
        self._runner_pill.add_css_class("pill-ok")
        title_line.append(hero_icon)
        title_line.append(title_lbl)
        title_line.append(self._runner_pill)

        self._runner_subtitle = Gtk.Label(
            label="Run automated routes with your own run.conf or standardized presets, then inspect frame pacing and VRAM graphs.",
            xalign=0,
            wrap=True,
        )
        self._runner_subtitle.add_css_class("dimmed")
        title_col.append(title_line)
        title_col.append(self._runner_subtitle)

        btn_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8, valign=Gtk.Align.CENTER)
        self._edit_conf_btn = Gtk.Button(label="Edit Config")
        self._edit_conf_btn.set_tooltip_text("Open Game Settings to tweak your run.conf before benchmarking")
        self._edit_conf_btn.add_css_class("pill")
        self._edit_conf_btn.connect("clicked", lambda _b: self._on_open_settings())

        self._run_btn = Gtk.Button()
        self._run_btn_content = Adw.ButtonContent(
            icon_name="media-playback-start-symbolic",
            label="Run Benchmark",
        )
        self._run_btn.set_child(self._run_btn_content)
        self._run_btn.add_css_class("pill")
        self._run_btn.add_css_class("suggested-action")
        self._run_btn.connect("clicked", self._on_run_clicked)

        btn_box.append(self._edit_conf_btn)
        btn_box.append(self._run_btn)
        top_row.append(title_col)
        top_row.append(btn_box)
        card.append(top_row)

        # 3 Interactive Profile Cards (My Config first!)
        cards_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10, homogeneous=True)
        self._profile_cards: dict[BenchmarkProfile, Gtk.Box] = {}
        self._profile_checks: dict[BenchmarkProfile, Gtk.Image] = {}
        self._my_chips_box = Gtk.FlowBox(
            selection_mode=Gtk.SelectionMode.NONE,
            row_spacing=4,
            column_spacing=5,
            max_children_per_line=6,
        )
        self._my_cap_note = Gtk.Label(label="", xalign=0, wrap=True)
        self._my_cap_note.add_css_class("caption")
        self._my_cap_note.add_css_class("dimmed")
        self._my_cap_note.set_visible(False)

        for profile in (
            BenchmarkProfile.MY_CONFIG,
            BenchmarkProfile.BUILDWATCH,
            BenchmarkProfile.PORTWATCH,
        ):
            pcard = self._make_profile_card(profile)
            self._profile_cards[profile] = pcard
            cards_row.append(pcard)
        card.append(cards_row)

        # Inline Controls Row: Ray Tracing | Route | Duration
        controls_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14, hexpand=True)

        # Ray Tracing linked toggle
        rt_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        rt_lbl = Gtk.Label(label="RAY TRACING", xalign=0)
        rt_lbl.add_css_class("bench-eyebrow")
        rt_seg = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL)
        rt_seg.add_css_class("linked")
        rt_seg.add_css_class("bench-segmented")
        self._rt_on_btn = Gtk.ToggleButton(label="RT On")
        self._rt_off_btn = Gtk.ToggleButton(label="RT Off", group=self._rt_on_btn)
        self._rt_on_btn.connect("toggled", self._on_rt_toggled)
        rt_seg.append(self._rt_on_btn)
        rt_seg.append(self._rt_off_btn)
        rt_col.append(rt_lbl)
        rt_col.append(rt_seg)
        controls_row.append(rt_col)

        # Route selector
        route_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, hexpand=True)
        route_lbl = Gtk.Label(label="ROUTE", xalign=0)
        route_lbl.add_css_class("bench-eyebrow")
        self._route_dropdown = Gtk.DropDown.new_from_strings([label for _, label, _ in ROUTE_CHOICES])
        self._route_dropdown.set_hexpand(True)
        self._route_dropdown.connect("notify::selected", self._on_route_changed)
        route_col.append(route_lbl)
        route_col.append(self._route_dropdown)
        controls_row.append(route_col)

        # Duration selector
        dur_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, hexpand=True)
        dur_lbl = Gtk.Label(label="DURATION", xalign=0)
        dur_lbl.add_css_class("bench-eyebrow")
        self._duration_dropdown = Gtk.DropDown.new_from_strings([label for _, label in DURATION_CHOICES])
        self._duration_dropdown.set_hexpand(True)
        self._duration_dropdown.connect("notify::selected", self._on_duration_changed)
        dur_col.append(dur_lbl)
        dur_col.append(self._duration_dropdown)
        controls_row.append(dur_col)

        card.append(controls_row)

        # Compact Advanced Options & Command Preview Expander
        adv_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        adv_list.add_css_class("boxed-list")
        adv_exp = Adw.ExpanderRow(
            title=esc("Advanced Options & Command Preview"),
            subtitle=esc("Ground streaming wait, Gamescope wrapper, and exact CLI invocation"),
        )

        self._ground_wait_row = Adw.SpinRow.new_with_range(60, 300, 15)
        self._ground_wait_row.set_title("Route Ground Wait (seconds)")
        self._ground_wait_row.set_subtitle("Increase on cold shader/pipeline caches if downtown streaming takes longer than 60 s.")
        self._ground_wait_row.connect("notify::value", self._on_ground_wait_changed)
        adv_exp.add_row(self._ground_wait_row)

        self._gamescope_row = Adw.SwitchRow(
            title="Wrap Benchmark in Gamescope",
            subtitle="Off by default for clean timing; enable to test your Gamescope configuration.",
        )
        self._gamescope_row.connect("notify::active", self._on_gamescope_toggled)
        adv_exp.add_row(self._gamescope_row)

        cmd_row = Adw.ActionRow(title="Command Preview")
        self._cmd_preview_lbl = Gtk.Label(
            label="",
            xalign=0,
            wrap=True,
            wrap_mode=Pango.WrapMode.WORD_CHAR,
            max_width_chars=64,
            width_chars=24,
            selectable=True,
        )
        self._cmd_preview_lbl.add_css_class("monospace")
        self._cmd_preview_lbl.add_css_class("command-preview")
        self._cmd_preview_lbl.add_css_class("dimmed")
        cmd_copy = Gtk.Button(icon_name="edit-copy-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Copy command")
        cmd_copy.add_css_class("flat")
        cmd_copy.connect("clicked", self._on_copy_command)
        cmd_row.add_suffix(cmd_copy)
        # Put preview text neatly in a sub-row box
        cmd_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, margin_start=12, margin_end=12, margin_top=6, margin_bottom=10)
        cmd_box.append(self._cmd_preview_lbl)
        adv_exp.add_row(cmd_row)
        adv_exp.add_row(cmd_box)

        adv_list.append(adv_exp)
        card.append(adv_list)

        group.add(card)
        self._page.add(group)

    def _make_profile_card(self, profile: BenchmarkProfile) -> Gtk.Box:
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, hexpand=True)
        box.add_css_class("bench-profile-card")

        hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        title = Gtk.Label(label=profile.label, xalign=0, hexpand=True)
        title.add_css_class("heading")
        badge = Gtk.Label(label=profile.short_badge, valign=Gtk.Align.CENTER)
        badge.add_css_class("bench-conf-chip")
        if profile is BenchmarkProfile.MY_CONFIG:
            badge.add_css_class("bench-conf-chip-accent")
        chk = Gtk.Image(icon_name="object-select-symbolic", pixel_size=14, valign=Gtk.Align.CENTER)
        chk.set_visible(False)
        self._profile_checks[profile] = chk
        hdr.append(title)
        hdr.append(badge)
        hdr.append(chk)
        box.append(hdr)

        if profile is BenchmarkProfile.MY_CONFIG:
            box.append(self._my_chips_box)
            box.append(self._my_cap_note)
        else:
            preset_tags = (
                ("2560×1440", "FSR 4 Quality", "Series X", "FG Off")
                if profile is BenchmarkProfile.BUILDWATCH
                else ("3840×2160", "FSR 4 Quality", "Series X", "FG Off")
            )
            chips = Gtk.FlowBox(
                selection_mode=Gtk.SelectionMode.NONE,
                row_spacing=4,
                column_spacing=5,
                max_children_per_line=6,
            )
            for idx, tag in enumerate(preset_tags):
                lbl = Gtk.Label(label=tag)
                lbl.add_css_class("bench-conf-chip")
                if idx == 0:
                    lbl.add_css_class("bench-conf-chip-accent")
                chips.append(lbl)
            box.append(chips)
            short_note = (
                "Standardized 1440p preset for repeatable build-to-build comparisons."
                if profile is BenchmarkProfile.BUILDWATCH
                else "Reference 4K UHD workload for cross-hardware PortWatch reports."
            )
            desc = Gtk.Label(label=short_note, xalign=0, wrap=True)
            desc.add_css_class("caption")
            desc.add_css_class("dimmed")
            box.append(desc)

        click = Gtk.GestureClick()
        click.connect("released", lambda _g, _n, _x, _y, p=profile: self._select_profile(p))
        box.add_controller(click)
        return box

    # ------------------------------------------------------------------
    # Section 2: Live System Telemetry Strip (Mission Center / Resources)
    # ------------------------------------------------------------------

    def _build_live_system_strip(self) -> None:
        self._live_strip_group = Adw.PreferencesGroup(
            title="Live GPU Telemetry",
            description="Real-time host sensors sampled at 1 Hz while viewing this tab.",
        )
        self._hw_badge_lbl = Gtk.Label(label="", xalign=1, valign=Gtk.Align.CENTER)
        self._hw_badge_lbl.add_css_class("caption")
        self._hw_badge_lbl.add_css_class("dimmed")
        self._live_strip_group.set_header_suffix(self._hw_badge_lbl)

        row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10, homogeneous=True)
        self._tile_gpu_busy = _LiveTelemetryTile("GPU Load", color_key="blue", y_max=100.0)
        self._tile_vram = _LiveTelemetryTile("VRAM Used", color_key="emerald", y_max=20.0)
        self._tile_power = _LiveTelemetryTile("Board Power", color_key="orange", y_max=320.0)
        self._tile_temp = _LiveTelemetryTile("Temperature", color_key="purple", y_max=100.0)
        for tile in (self._tile_gpu_busy, self._tile_vram, self._tile_power, self._tile_temp):
            row.append(tile)
        self._live_strip_group.add(row)
        self._page.add(self._live_strip_group)

    # ------------------------------------------------------------------
    # Section 3: Live Running Benchmark Panel (Revealed during run)
    # ------------------------------------------------------------------

    def _build_running_panel(self) -> None:
        self._running_revealer = Gtk.Revealer(
            transition_type=Gtk.RevealerTransitionType.SLIDE_DOWN,
            reveal_child=False,
        )
        card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        card.add_css_class("card")
        card.add_css_class("bench-live-banner")

        hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        self._live_spinner = Gtk.Spinner()
        self._live_phase_lbl = Gtk.Label(label="Starting benchmark…", xalign=0, hexpand=True)
        self._live_phase_lbl.add_css_class("heading")
        self._live_elapsed_lbl = Gtk.Label(label="0:00 / 6:00", xalign=1)
        self._live_elapsed_lbl.add_css_class("monospace")
        self._live_elapsed_lbl.add_css_class("caption")
        hdr.append(self._live_spinner)
        hdr.append(self._live_phase_lbl)
        hdr.append(self._live_elapsed_lbl)
        card.append(hdr)

        self._live_progress = Gtk.ProgressBar(fraction=0.0)
        card.append(self._live_progress)

        self._live_chart = TimeSeriesChart(height=180)
        self._live_chart.set_data(
            [],
            y_unit="FPS",
            accent_key="blue",
            empty_text="Waiting for first 3D world frame stats…",
        )
        card.append(self._live_chart)

        # Collapsible live output log
        log_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        log_list.add_css_class("boxed-list")
        log_exp = Adw.ExpanderRow(title="Live Benchmark Output", subtitle="Real-time stdout from run.sh")
        self._live_log_buf = Gtk.TextBuffer()
        tv = Gtk.TextView(
            buffer=self._live_log_buf,
            editable=False,
            cursor_visible=False,
            monospace=True,
            wrap_mode=Gtk.WrapMode.WORD_CHAR,
        )
        tv.add_css_class("log-view")
        sw = Gtk.ScrolledWindow(
            min_content_height=140,
            max_content_height=220,
            hscrollbar_policy=Gtk.PolicyType.NEVER,
            propagate_natural_width=False,
        )
        sw.add_css_class("log-frame")
        sw.set_child(tv)
        log_exp.add_row(sw)
        log_list.append(log_exp)
        card.append(log_list)

        self._running_revealer.set_child(card)
        self._page.add(self._running_revealer)

    # ------------------------------------------------------------------
    # Section 4: Empty "Before First Benchmark" Onboarding Card
    # ------------------------------------------------------------------

    def _build_empty_state(self) -> None:
        self._empty_group = Adw.PreferencesGroup()
        card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12, halign=Gtk.Align.FILL)
        card.add_css_class("card")
        card.add_css_class("bench-empty-card")

        icon = Gtk.Image(icon_name="power-profile-performance-symbolic", pixel_size=48)
        icon.add_css_class("dimmed")
        title = Gtk.Label(label="No Benchmark Results Yet")
        title.add_css_class("title-2")
        desc = Gtk.Label(
            label=(
                "Run your first automated benchmark above to plot FPS, 1% & 0.1% lows, "
                "frame-time pacing percentiles, VRAM growth, live GPU telemetry, and an "
                "in-game frame capture."
            ),
            wrap=True,
            justify=Gtk.Justification.CENTER,
            max_width_chars=66,
        )
        desc.add_css_class("dimmed")

        quick_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10, halign=Gtk.Align.CENTER, margin_top=6)
        self._quick_my_btn = Gtk.Button(label="Quick 2-Min Test (My Config)")
        self._quick_my_btn.add_css_class("pill")
        self._quick_my_btn.add_css_class("suggested-action")
        self._quick_my_btn.connect("clicked", self._on_quick_my_config)

        self._quick_bw_btn = Gtk.Button(label="Standard BuildWatch 1440p (6 min)")
        self._quick_bw_btn.add_css_class("pill")
        self._quick_bw_btn.connect("clicked", self._on_quick_buildwatch)

        quick_row.append(self._quick_my_btn)
        quick_row.append(self._quick_bw_btn)

        card.append(icon)
        card.append(title)
        card.append(desc)
        card.append(quick_row)
        self._empty_group.add(card)
        self._page.add(self._empty_group)

    # ------------------------------------------------------------------
    # Section 5: After-Benchmark Results Dashboard (Resources / Mission Center)
    # ------------------------------------------------------------------

    def _build_results_dashboard(self) -> None:
        self._results_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=18, hexpand=True)
        self._results_box.set_visible(False)

        # --- 5A. Run Selector & Compare Bar ---
        bar_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        bar_card.add_css_class("card")
        bar_card.add_css_class("bench-section-card")

        top_bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        res_hdr = Gtk.Label(label="Benchmark Results", xalign=0)
        res_hdr.add_css_class("title-3")
        self._verdict_pill = Gtk.Label(label="", valign=Gtk.Align.CENTER)
        self._verdict_pill.add_css_class("status-pill")
        self._verdict_pill.add_css_class("pill-ok")
        spacer = Gtk.Box(hexpand=True)

        self._copy_md_btn = Gtk.Button(icon_name="edit-copy-symbolic", tooltip_text="Copy Markdown summary")
        self._copy_md_btn.add_css_class("flat")
        self._copy_md_btn.connect("clicked", self._on_copy_markdown)
        self._open_dir_btn = Gtk.Button(icon_name="folder-open-symbolic", tooltip_text="Open benchmark folder")
        self._open_dir_btn.add_css_class("flat")
        self._open_dir_btn.connect("clicked", self._on_open_run_folder)
        self._refresh_runs_btn = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Rescan local/benchmark")
        self._refresh_runs_btn.add_css_class("flat")
        self._refresh_runs_btn.connect("clicked", lambda _b: self._on_refresh_runs())

        top_bar.append(res_hdr)
        top_bar.append(self._verdict_pill)
        top_bar.append(spacer)
        top_bar.append(self._copy_md_btn)
        top_bar.append(self._open_dir_btn)
        top_bar.append(self._refresh_runs_btn)
        bar_card.append(top_bar)

        pickers = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12, homogeneous=True)
        run_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        rlbl = Gtk.Label(label="SELECTED RUN", xalign=0)
        rlbl.add_css_class("bench-eyebrow")
        self._run_dropdown = Gtk.DropDown()
        self._run_dropdown.set_hexpand(True)
        self._run_dropdown.connect("notify::selected", self._on_run_selected)
        run_col.append(rlbl)
        run_col.append(self._run_dropdown)

        cmp_col = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        clbl = Gtk.Label(label="COMPARE WITH (OVERLAY & DELTAS)", xalign=0)
        clbl.add_css_class("bench-eyebrow")
        self._compare_dropdown = Gtk.DropDown()
        self._compare_dropdown.set_hexpand(True)
        self._compare_dropdown.connect("notify::selected", self._on_compare_selected)
        cmp_col.append(clbl)
        cmp_col.append(self._compare_dropdown)

        pickers.append(run_col)
        pickers.append(cmp_col)
        bar_card.append(pickers)

        self._validity_banner = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        self._validity_banner.add_css_class("status-pill")
        self._validity_banner.add_css_class("pill-warning")
        self._validity_banner.set_visible(False)
        self._validity_lbl = Gtk.Label(label="", xalign=0, wrap=True)
        self._validity_banner.append(Gtk.Image(icon_name="dialog-warning-symbolic", pixel_size=14))
        self._validity_banner.append(self._validity_lbl)
        bar_card.append(self._validity_banner)

        self._results_box.append(bar_card)

        # --- 5B. 4 Hero KPI Metric Tiles ---
        kpi_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10, homogeneous=True)
        self._kpi_avg = _KpiTile("Average FPS", accent_css="bench-kpi-blue")
        self._kpi_lows = _KpiTile("1% & 0.1% Lows", accent_css="bench-kpi-cyan")
        self._kpi_ft = _KpiTile("Frame Time (Median)", accent_css="bench-kpi-orange")
        self._kpi_vram = _KpiTile("Peak VRAM", accent_css="bench-kpi-emerald")
        for tile in (self._kpi_avg, self._kpi_lows, self._kpi_ft, self._kpi_vram):
            kpi_row.append(tile)
        self._results_box.append(kpi_row)

        # --- 5C. Hero Full-Width Interactive Time-Series Chart (Mission Center Style) ---
        main_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        main_card.add_css_class("card")
        main_card.add_css_class("bench-section-card")

        m_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        m_title_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True)
        self._main_chart_title = Gtk.Label(label="Frame Rate Over Time", xalign=0, ellipsize=Pango.EllipsizeMode.END)
        self._main_chart_title.add_css_class("heading")
        self._main_chart_sub = Gtk.Label(
            label="Hover across the timeline for exact window values",
            xalign=0,
            ellipsize=Pango.EllipsizeMode.END,
        )
        self._main_chart_sub.add_css_class("caption")
        self._main_chart_sub.add_css_class("dimmed")
        m_title_box.append(self._main_chart_title)
        m_title_box.append(self._main_chart_sub)

        mode_seg = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, valign=Gtk.Align.CENTER)
        mode_seg.add_css_class("linked")
        mode_seg.add_css_class("bench-segmented")
        self._mode_btns: dict[str, Gtk.ToggleButton] = {}
        first_btn: Gtk.ToggleButton | None = None
        for key, lbl in (
            ("fps", "FPS"),
            ("frametime", "Frame Time"),
            ("breakdown", "CPU / GPU"),
            ("draws", "Draws"),
        ):
            btn = Gtk.ToggleButton(label=lbl, group=first_btn)
            if first_btn is None:
                first_btn = btn
                btn.set_active(True)
            btn.connect("toggled", self._on_main_chart_mode_toggled, key)
            mode_seg.append(btn)
            self._mode_btns[key] = btn

        m_hdr.append(m_title_box)
        m_hdr.append(mode_seg)
        main_card.append(m_hdr)

        self._main_legend = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14)
        main_card.append(self._main_legend)

        self._main_chart = TimeSeriesChart(height=248)
        main_card.append(self._main_chart)

        # Mission Center bottom 2x4 stats footer grid
        self._footer_grid = Gtk.Grid(column_spacing=8, row_spacing=8, column_homogeneous=True)
        self._footer_cells: dict[str, Gtk.Label] = {}
        footer_defs = [
            ("frames", "Total Frames", 0, 0),
            ("window", "Measured Window", 1, 0),
            ("draws", "Mean Draws / Frame", 2, 0),
            ("ols", "OLS @ 6.5k Draws", 3, 0),
            ("gpu_wait", "Mean GPU Wait", 0, 1),
            ("prep", "Mean CPU Preparing", 1, 1),
            ("hitches", "Spikes >50 / >100 ms", 2, 1),
            ("gpu_pwr", "Mean GPU Load / Power", 3, 1),
        ]
        for key, label, col, row in footer_defs:
            cell = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
            cell.add_css_class("bench-stat-cell")
            cl = Gtk.Label(label=label, xalign=0)
            cl.add_css_class("bench-stat-label")
            cv = Gtk.Label(label="—", xalign=0)
            cv.add_css_class("bench-stat-val")
            cell.append(cl)
            cell.append(cv)
            self._footer_grid.attach(cell, col, row, 1, 1)
            self._footer_cells[key] = cv
        main_card.append(self._footer_grid)
        self._results_box.append(main_card)

        # --- 5D. 2-Column Secondary Graphs Row ---
        mid_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14, homogeneous=True)

        # Left card: FPS Tiers + Frame Time Percentiles
        left_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        left_card.add_css_class("card")
        left_card.add_css_class("bench-section-card")

        l_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        l_title = Gtk.Label(label="FPS Tiers & Frame-Time Percentiles", xalign=0, hexpand=True)
        l_title.add_css_class("heading")
        self._hitch_pill = Gtk.Label(label="", valign=Gtk.Align.CENTER)
        self._hitch_pill.add_css_class("status-pill")
        self._hitch_pill.add_css_class("pill-neutral")
        l_hdr.append(l_title)
        l_hdr.append(self._hitch_pill)
        left_card.append(l_hdr)

        self._fps_bars = HorizontalBarChart(height=138)
        left_card.append(self._fps_bars)
        left_card.append(Gtk.Separator(orientation=Gtk.Orientation.HORIZONTAL))
        self._pct_ladder = PercentileLadderChart(height=154)
        left_card.append(self._pct_ladder)

        # Right card: VRAM Growth & GPU Telemetry (with metric switcher)
        right_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        right_card.add_css_class("card")
        right_card.add_css_class("bench-section-card")

        r_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        r_tbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True)
        self._gpu_chart_title = Gtk.Label(label="VRAM & GPU Telemetry", xalign=0, ellipsize=Pango.EllipsizeMode.END)
        self._gpu_chart_title.add_css_class("heading")
        self._gpu_chart_sub = Gtk.Label(
            label="Dedicated VRAM across benchmark run",
            xalign=0,
            ellipsize=Pango.EllipsizeMode.END,
        )
        self._gpu_chart_sub.add_css_class("caption")
        self._gpu_chart_sub.add_css_class("dimmed")
        r_tbox.append(self._gpu_chart_title)
        r_tbox.append(self._gpu_chart_sub)

        gpu_seg = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, valign=Gtk.Align.CENTER)
        gpu_seg.add_css_class("linked")
        gpu_seg.add_css_class("bench-segmented")
        self._gpu_mode_btns: dict[str, Gtk.ToggleButton] = {}
        first_g: Gtk.ToggleButton | None = None
        for gkey, glbl in (("vram", "VRAM"), ("busy", "GPU %"), ("power", "Power"), ("clocks", "Clocks")):
            gb = Gtk.ToggleButton(label=glbl, group=first_g)
            if first_g is None:
                first_g = gb
                gb.set_active(True)
            gb.connect("toggled", self._on_gpu_chart_mode_toggled, gkey)
            gpu_seg.append(gb)
            self._gpu_mode_btns[gkey] = gb
        r_hdr.append(r_tbox)
        r_hdr.append(gpu_seg)
        right_card.append(r_hdr)

        self._gpu_legend_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12)
        right_card.append(self._gpu_legend_box)

        self._gpu_chart = TimeSeriesChart(height=224)
        right_card.append(self._gpu_chart)

        self._gpu_summary_lbl = Gtk.Label(label="", xalign=0, wrap=True)
        self._gpu_summary_lbl.add_css_class("caption")
        self._gpu_summary_lbl.add_css_class("dimmed")
        right_card.append(self._gpu_summary_lbl)

        mid_row.append(left_card)
        mid_row.append(right_card)
        self._results_box.append(mid_row)

        # --- 5E. Bottom Row: Run Config/Hardware Snapshot + Captured Screenshot ---
        bot_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14, homogeneous=True)

        # Left: Run Specs
        spec_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        spec_card.add_css_class("card")
        spec_card.add_css_class("bench-section-card")
        spec_title = Gtk.Label(label="Run Configuration & System", xalign=0)
        spec_title.add_css_class("heading")
        spec_card.append(spec_title)
        self._spec_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        self._spec_list.add_css_class("boxed-list")
        spec_card.append(self._spec_list)

        # Right: Captured Benchmark Screenshot
        shot_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        shot_card.add_css_class("card")
        shot_card.add_css_class("bench-section-card")

        shot_hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        shot_title = Gtk.Label(label="Captured Benchmark Frame", xalign=0, hexpand=True)
        shot_title.add_css_class("heading")
        self._shot_zoom_btn = Gtk.Button(icon_name="view-fullscreen-symbolic", tooltip_text="View full-size screenshot")
        self._shot_zoom_btn.add_css_class("flat")
        self._shot_zoom_btn.connect("clicked", self._on_open_lightbox)
        self._shot_open_btn = Gtk.Button(icon_name="folder-open-symbolic", tooltip_text="Open image in viewer")
        self._shot_open_btn.add_css_class("flat")
        self._shot_open_btn.connect("clicked", self._on_open_screenshot_external)
        shot_hdr.append(shot_title)
        shot_hdr.append(self._shot_zoom_btn)
        shot_hdr.append(self._shot_open_btn)
        shot_card.append(shot_hdr)

        shot_aspect = Gtk.AspectFrame(ratio=16.0 / 9.0, obey_child=False, hexpand=True, vexpand=True, valign=Gtk.Align.CENTER)
        self._shot_overlay = Gtk.Overlay(hexpand=True, vexpand=True)
        self._shot_frame = Gtk.Box(hexpand=True, vexpand=True)
        self._shot_frame.add_css_class("bench-screenshot-frame")
        self._shot_frame.set_overflow(Gtk.Overflow.HIDDEN)
        self._shot_frame.set_size_request(-1, 200)
        self._shot_picture = Gtk.Picture(hexpand=True, vexpand=True)
        self._shot_picture.set_content_fit(Gtk.ContentFit.COVER)
        self._shot_picture.set_can_shrink(True)
        self._shot_empty_lbl = Gtk.Label(label="No screenshot captured for this run", hexpand=True, vexpand=True)
        self._shot_empty_lbl.add_css_class("dimmed")
        self._shot_frame.append(self._shot_picture)
        self._shot_frame.append(self._shot_empty_lbl)
        self._shot_overlay.set_child(self._shot_frame)

        self._shot_badge = Gtk.Label(
            label="",
            halign=Gtk.Align.END,
            valign=Gtk.Align.END,
            margin_end=10,
            margin_bottom=10,
        )
        self._shot_badge.add_css_class("bench-screenshot-badge")
        self._shot_overlay.add_overlay(self._shot_badge)

        shot_click = Gtk.GestureClick()
        shot_click.connect("released", lambda *_a: self._on_open_lightbox(None))
        self._shot_frame.add_controller(shot_click)

        shot_aspect.set_child(self._shot_overlay)
        shot_card.append(shot_aspect)

        self._shot_caption = Gtk.Label(
            label="Click preview to inspect full-resolution capture (screenshot.png)",
            xalign=0,
            wrap=True,
        )
        self._shot_caption.add_css_class("caption")
        self._shot_caption.add_css_class("dimmed")
        shot_card.append(self._shot_caption)
        bot_row.append(spec_card)
        bot_row.append(shot_card)
        self._results_box.append(bot_row)

        # --- 5F. Collapsible Raw Reports & Export ---
        raw_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        raw_list.add_css_class("boxed-list")
        raw_exp = Adw.ExpanderRow(
            title=esc("Raw Benchmark Report & Export"),
            subtitle=esc("Copy BuildWatch JSON, plain-text report, or Markdown summary"),
        )
        export_bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8, margin_start=12, margin_end=12, margin_top=8, margin_bottom=6)
        b_md = Gtk.Button(label="Copy Markdown")
        b_md.add_css_class("pill")
        b_md.connect("clicked", self._on_copy_markdown)
        b_txt = Gtk.Button(label="Copy Text Report")
        b_txt.add_css_class("pill")
        b_txt.connect("clicked", self._on_copy_text_report)
        b_json = Gtk.Button(label="Copy BuildWatch JSON")
        b_json.add_css_class("pill")
        b_json.connect("clicked", self._on_copy_json)
        for b in (b_md, b_txt, b_json):
            export_bar.append(b)
        raw_exp.add_row(export_bar)

        self._raw_report_buf = Gtk.TextBuffer()
        raw_tv = Gtk.TextView(
            buffer=self._raw_report_buf,
            editable=False,
            cursor_visible=False,
            monospace=True,
            wrap_mode=Gtk.WrapMode.WORD_CHAR,
        )
        raw_tv.add_css_class("log-view")
        raw_sw = Gtk.ScrolledWindow(
            min_content_height=140,
            max_content_height=240,
            hscrollbar_policy=Gtk.PolicyType.NEVER,
            propagate_natural_width=False,
            margin_start=12,
            margin_end=12,
            margin_bottom=10,
        )
        raw_sw.add_css_class("log-frame")
        raw_sw.set_child(raw_tv)
        raw_exp.add_row(raw_sw)

        raw_list.append(raw_exp)
        self._results_box.append(raw_list)

        self._page.add(self._results_box)

    # ------------------------------------------------------------------
    # Public State Update API (called by VictoryLauncherWindow)
    # ------------------------------------------------------------------

    def load_config(self, cfg: BenchmarkConfig) -> None:
        self._cfg = cfg
        self._apply_config_to_widgets()
        self._update_command_preview()

    def update_context(
        self,
        repo: Path | None,
        doc: RunConfDocument | None,
        *,
        can_play: bool,
        gamescope_enabled: bool,
        gamescope_wrapper: tuple[str, ...],
    ) -> None:
        self._repo = repo
        self._doc = doc
        self._can_play = can_play
        self._gamescope_enabled_globally = gamescope_enabled
        self._gamescope_wrapper = gamescope_wrapper
        self._my_summary = summarize_my_config(doc)
        self._rebuild_my_config_chips()
        self._gamescope_row.set_sensitive(gamescope_enabled)
        if not gamescope_enabled:
            self._gamescope_row.set_subtitle("Enable Gamescope on the Gamescope page first to use it here.")
        else:
            self._gamescope_row.set_subtitle("Off by default for clean timing; enable to test your Gamescope setup.")
        self._sync_run_button()
        self._update_command_preview()

    def update_hardware(self, hw: HardwareProfile | None) -> None:
        self._hw = hw
        if hw is None:
            self._hw_badge_lbl.set_label("")
            return
        self._hw_badge_lbl.set_label(f"{hw.gpu.model} · {hw.gpu.vram_gb_label} · {hw.cpu.physical_cores}C/{hw.cpu.logical_threads}T")

    def push_live_gpu_sample(self, sample: GpuSample) -> None:
        if sample.gpu_busy_pct is not None:
            clk = f"{sample.sclk_mhz:.0f} MHz" if sample.sclk_mhz else ""
            self._tile_gpu_busy.push_reading(sample.gpu_busy_pct, f"{sample.gpu_busy_pct:.0f}%", clk, y_max=100.0)
        if sample.vram_used_gb is not None:
            tot = sample.vram_total_gb or (self._hw.gpu.vram_mib / 1024.0 if self._hw else 20.0)
            self._tile_vram.push_reading(
                sample.vram_used_gb,
                f"{sample.vram_used_gb:.2f} GB",
                f"of {tot:.0f} GB" if tot > 0 else "",
                y_max=max(tot, 4.0),
            )
        if sample.power_w is not None:
            self._tile_power.push_reading(sample.power_w, f"{sample.power_w:.0f} W", "TBP", y_max=320.0)
        if sample.temp_c is not None:
            self._tile_temp.push_reading(sample.temp_c, f"{sample.temp_c:.0f} °C", "Junction", y_max=100.0)

    def set_running_state(self, *, any_running: bool, benchmark_running: bool) -> None:
        self._running_any = any_running
        self._running_benchmark = benchmark_running
        self._running_revealer.set_reveal_child(benchmark_running)
        if benchmark_running:
            self._live_spinner.start()
        else:
            self._live_spinner.stop()
        self._sync_run_button()

    def begin_live_benchmark(self, cfg: BenchmarkConfig) -> None:
        self._live_frames = []
        self._live_target_s = float(cfg.minutes * 60)
        self._live_phase_lbl.set_label("Launching benchmark…")
        self._live_elapsed_lbl.set_label(f"0:00 / {_format_mmss(self._live_target_s)}")
        self._live_progress.set_fraction(0.0)
        self._live_log_buf.set_text("")
        self._live_chart.set_data(
            [],
            y_unit="FPS",
            accent_key="blue",
            empty_text="Waiting for 3D world frames (auto-entering start screen)…",
        )

    def update_live_progress(
        self,
        *,
        phase: str | None = None,
        elapsed_s: float | None = None,
        frame_sample: FrameSample | None = None,
        log_line: str | None = None,
    ) -> None:
        if phase:
            self._live_phase_lbl.set_label(phase)
        if elapsed_s is not None:
            self._live_elapsed_lbl.set_label(f"{_format_mmss(elapsed_s)} / {_format_mmss(self._live_target_s)}")
            frac = min(1.0, elapsed_s / max(1.0, self._live_target_s))
            self._live_progress.set_fraction(frac)
        if log_line is not None:
            end_it = self._live_log_buf.get_end_iter()
            self._live_log_buf.insert(end_it, log_line)
        if frame_sample is not None:
            self._live_frames.append(frame_sample)
            if len(self._live_frames) > 200:
                self._live_frames = self._live_frames[-200:]
            pts = tuple((s.elapsed_s, s.fps) for s in self._live_frames)
            extras = tuple(f"{s.frame_ms:.1f} ms · {s.draws:.0f} draws" for s in self._live_frames)
            self._live_chart.set_data(
                [ChartSeries(name="Live FPS", points=pts, color_key="blue", unit="FPS", extra_lines=extras)],
                references=[ReferenceLine(30.0, "30 FPS", "yellow"), ReferenceLine(60.0, "60 FPS", "emerald")],
                y_unit="FPS",
                accent_key="blue",
            )

    def set_runs(self, runs: list[BenchmarkRun], *, select_run_id: str = "") -> None:
        self._runs = list(runs)
        if not self._runs:
            self._selected_run = None
            self._compare_run = None
            self._empty_group.set_visible(True)
            self._results_box.set_visible(False)
            self._sync_runner_pill()
            return

        self._empty_group.set_visible(False)
        self._results_box.set_visible(True)

        self._syncing_controls = True
        try:
            labels = [r.short_label for r in self._runs]
            self._run_dropdown.set_model(Gtk.StringList.new(labels))
            pick_idx = 0
            if select_run_id:
                for i, r in enumerate(self._runs):
                    if r.run_id == select_run_id:
                        pick_idx = i
                        break
            elif self._selected_run is not None:
                for i, r in enumerate(self._runs):
                    if r.run_id == self._selected_run.run_id:
                        pick_idx = i
                        break
            self._run_dropdown.set_selected(pick_idx)
            self._selected_run = self._runs[pick_idx]
            self._rebuild_compare_model()
        finally:
            self._syncing_controls = False

        self._render_selected_run()
        self._sync_runner_pill()

    def select_compare_by_index(self, index: int) -> None:
        """Select a comparison run by dropdown index (`0` = None, `1..N` = saved run)."""
        model = self._compare_dropdown.get_model()
        if model is None or index < 0 or index >= model.get_n_items():
            return
        self._compare_dropdown.set_selected(index)

    def set_main_chart_mode(self, mode: str) -> None:
        btn = self._mode_btns.get(mode)
        if btn is not None:
            btn.set_active(True)

    def set_gpu_chart_mode(self, mode: str) -> None:
        btn = self._gpu_mode_btns.get(mode)
        if btn is not None and btn.get_sensitive():
            btn.set_active(True)

    # ------------------------------------------------------------------
    # Internal UI Helpers & Event Handlers
    # ------------------------------------------------------------------

    def _rebuild_my_config_chips(self) -> None:
        while (child := self._my_chips_box.get_first_child()) is not None:
            self._my_chips_box.remove(child)
        for idx, tag in enumerate(self._my_summary.pill_tags):
            lbl = Gtk.Label(label=tag)
            lbl.add_css_class("bench-conf-chip")
            if idx == 0:
                lbl.add_css_class("bench-conf-chip-accent")
            self._my_chips_box.append(lbl)
        if self._my_summary.fps_cap_note:
            self._my_cap_note.set_label(self._my_summary.fps_cap_note)
            self._my_cap_note.set_visible(True)
        else:
            self._my_cap_note.set_visible(False)

    def _apply_config_to_widgets(self) -> None:
        self._syncing_controls = True
        try:
            for prof, card in self._profile_cards.items():
                selected = prof is self._cfg.profile
                if selected:
                    card.add_css_class("bench-profile-selected")
                else:
                    card.remove_css_class("bench-profile-selected")
                self._profile_checks[prof].set_visible(selected)

            if self._cfg.ray_tracing:
                self._rt_on_btn.set_active(True)
            else:
                self._rt_off_btn.set_active(True)

            route_idx = next(
                (i for i, (val, _, _) in enumerate(ROUTE_CHOICES) if val == self._cfg.route),
                0,
            )
            self._route_dropdown.set_selected(route_idx)

            dur_idx = next(
                (i for i, (mins, _) in enumerate(DURATION_CHOICES) if mins == self._cfg.minutes),
                0,
            )
            self._duration_dropdown.set_selected(dur_idx)
            self._ground_wait_row.set_value(float(self._cfg.ground_wait_s))
            self._gamescope_row.set_active(self._cfg.use_gamescope)
        finally:
            self._syncing_controls = False
        self._sync_runner_pill()

    def _emit_config(self, cfg: BenchmarkConfig) -> None:
        self._cfg = cfg
        self._apply_config_to_widgets()
        self._update_command_preview()
        self._on_config_changed(cfg)

    def _select_profile(self, profile: BenchmarkProfile) -> None:
        if self._running_any:
            return
        rt = self._my_summary.ray_tracing_on if profile is BenchmarkProfile.MY_CONFIG else self._cfg.ray_tracing
        self._emit_config(
            BenchmarkConfig(
                profile=profile,
                ray_tracing=rt,
                route=self._cfg.route,
                minutes=self._cfg.minutes,
                ground_wait_s=self._cfg.ground_wait_s,
                use_gamescope=self._cfg.use_gamescope,
            )
        )

    def _on_rt_toggled(self, _btn: Gtk.ToggleButton) -> None:
        if self._syncing_controls:
            return
        self._emit_config(
            BenchmarkConfig(
                profile=self._cfg.profile,
                ray_tracing=self._rt_on_btn.get_active(),
                route=self._cfg.route,
                minutes=self._cfg.minutes,
                ground_wait_s=self._cfg.ground_wait_s,
                use_gamescope=self._cfg.use_gamescope,
            )
        )

    def _on_route_changed(self, dropdown: Gtk.DropDown, _pspec: object) -> None:
        if self._syncing_controls:
            return
        idx = dropdown.get_selected()
        if 0 <= idx < len(ROUTE_CHOICES):
            route = ROUTE_CHOICES[idx][0]
            self._emit_config(
                BenchmarkConfig(
                    profile=self._cfg.profile,
                    ray_tracing=self._cfg.ray_tracing,
                    route=route,
                    minutes=self._cfg.minutes,
                    ground_wait_s=self._cfg.ground_wait_s,
                    use_gamescope=self._cfg.use_gamescope,
                )
            )

    def _on_duration_changed(self, dropdown: Gtk.DropDown, _pspec: object) -> None:
        if self._syncing_controls:
            return
        idx = dropdown.get_selected()
        if 0 <= idx < len(DURATION_CHOICES):
            mins = DURATION_CHOICES[idx][0]
            self._emit_config(
                BenchmarkConfig(
                    profile=self._cfg.profile,
                    ray_tracing=self._cfg.ray_tracing,
                    route=self._cfg.route,
                    minutes=mins,
                    ground_wait_s=self._cfg.ground_wait_s,
                    use_gamescope=self._cfg.use_gamescope,
                )
            )

    def _on_ground_wait_changed(self, row: Adw.SpinRow, _pspec: object) -> None:
        if self._syncing_controls:
            return
        self._emit_config(
            BenchmarkConfig(
                profile=self._cfg.profile,
                ray_tracing=self._cfg.ray_tracing,
                route=self._cfg.route,
                minutes=self._cfg.minutes,
                ground_wait_s=int(row.get_value()),
                use_gamescope=self._cfg.use_gamescope,
            )
        )

    def _on_gamescope_toggled(self, row: Adw.SwitchRow, _pspec: object) -> None:
        if self._syncing_controls:
            return
        self._emit_config(
            BenchmarkConfig(
                profile=self._cfg.profile,
                ray_tracing=self._cfg.ray_tracing,
                route=self._cfg.route,
                minutes=self._cfg.minutes,
                ground_wait_s=self._cfg.ground_wait_s,
                use_gamescope=row.get_active(),
            )
        )

    def _update_command_preview(self) -> None:
        repo = self._repo or Path("<repo>")
        wrapper = self._gamescope_wrapper if self._gamescope_enabled_globally else ()
        cmd = build_benchmark_command(repo, self._cfg, wrapper=wrapper)
        self._cmd_preview_lbl.set_label(describe_benchmark_command(cmd))

    def _sync_runner_pill(self) -> None:
        for cls in ("pill-ok", "pill-running", "pill-warning", "pill-neutral"):
            self._runner_pill.remove_css_class(cls)
        if self._running_benchmark:
            self._runner_pill.set_label("Benchmark Running")
            self._runner_pill.add_css_class("pill-running")
        elif self._running_any:
            self._runner_pill.set_label("Game / Build Active")
            self._runner_pill.add_css_class("pill-warning")
        elif self._runs:
            self._runner_pill.set_label(f"{len(self._runs)} saved runs")
            self._runner_pill.add_css_class("pill-ok")
        else:
            self._runner_pill.set_label(f"Ready · {self._cfg.profile.label}")
            self._runner_pill.add_css_class("pill-neutral")

    def _sync_run_button(self) -> None:
        for cls in ("suggested-action", "destructive-action"):
            self._run_btn.remove_css_class(cls)
        if self._running_benchmark:
            self._run_btn_content.set_icon_name("media-playback-stop-symbolic")
            self._run_btn_content.set_label("Stop Benchmark")
            self._run_btn.add_css_class("destructive-action")
            self._run_btn.set_sensitive(True)
        else:
            self._run_btn_content.set_icon_name("media-playback-start-symbolic")
            self._run_btn_content.set_label("Run Benchmark")
            self._run_btn.add_css_class("suggested-action")
            ready = self._repo is not None and self._can_play and not self._running_any
            self._run_btn.set_sensitive(ready)
            self._quick_my_btn.set_sensitive(ready)
            self._quick_bw_btn.set_sensitive(ready)
        self._sync_runner_pill()

    def _on_run_clicked(self, _btn: Gtk.Button) -> None:
        if self._running_benchmark:
            self._on_stop()
        else:
            self._on_start(self._cfg)

    def _on_quick_my_config(self, _btn: Gtk.Button) -> None:
        cfg = BenchmarkConfig(
            profile=BenchmarkProfile.MY_CONFIG,
            ray_tracing=self._my_summary.ray_tracing_on,
            route="downtown",
            minutes=2,
            ground_wait_s=self._cfg.ground_wait_s,
            use_gamescope=False,
        )
        self._emit_config(cfg)
        self._on_start(cfg)

    def _on_quick_buildwatch(self, _btn: Gtk.Button) -> None:
        cfg = BenchmarkConfig(
            profile=BenchmarkProfile.BUILDWATCH,
            ray_tracing=True,
            route="downtown",
            minutes=6,
            ground_wait_s=self._cfg.ground_wait_s,
            use_gamescope=False,
        )
        self._emit_config(cfg)
        self._on_start(cfg)

    # ------------------------------------------------------------------
    # Results Selection & Rendering
    # ------------------------------------------------------------------

    def _rebuild_compare_model(self) -> None:
        options = ["None (Single Run)"] + [r.short_label for r in self._runs]
        self._compare_dropdown.set_model(Gtk.StringList.new(options))
        keep_idx = 0
        if self._compare_run is not None:
            for i, r in enumerate(self._runs):
                if r.run_id == self._compare_run.run_id and (
                    self._selected_run is None or r.run_id != self._selected_run.run_id
                ):
                    keep_idx = i + 1
                    break
        self._compare_dropdown.set_selected(keep_idx)
        self._compare_run = self._runs[keep_idx - 1] if keep_idx > 0 else None

    def _on_run_selected(self, dropdown: Gtk.DropDown, _pspec: object) -> None:
        if self._syncing_controls:
            return
        idx = dropdown.get_selected()
        if 0 <= idx < len(self._runs):
            self._selected_run = self._runs[idx]
            if self._compare_run is not None and self._compare_run.run_id == self._selected_run.run_id:
                self._syncing_controls = True
                self._compare_dropdown.set_selected(0)
                self._compare_run = None
                self._syncing_controls = False
            self._render_selected_run()

    def _on_compare_selected(self, dropdown: Gtk.DropDown, _pspec: object) -> None:
        if self._syncing_controls:
            return
        idx = dropdown.get_selected()
        if idx == 0 or idx > len(self._runs):
            self._compare_run = None
        else:
            cand = self._runs[idx - 1]
            self._compare_run = None if (self._selected_run and cand.run_id == self._selected_run.run_id) else cand
        self._render_selected_run()

    def _on_main_chart_mode_toggled(self, btn: Gtk.ToggleButton, mode: str) -> None:
        if btn.get_active():
            self._main_chart_mode = mode
            self._render_main_chart()

    def _on_gpu_chart_mode_toggled(self, btn: Gtk.ToggleButton, mode: str) -> None:
        if btn.get_active():
            self._gpu_chart_mode = mode
            self._render_gpu_chart()

    def _render_selected_run(self) -> None:
        run = self._selected_run
        if run is None:
            return
        cmp_run = self._compare_run
        delta = compute_run_delta(run, cmp_run) if cmp_run is not None else None

        # Verdict pill
        for cls in ("pill-ok", "pill-warning", "pill-error"):
            self._verdict_pill.remove_css_class(cls)
        self._verdict_pill.set_label(run.verdict)
        if not run.valid:
            self._verdict_pill.add_css_class("pill-warning")
        elif run.avg_fps >= 30.0:
            self._verdict_pill.add_css_class("pill-ok")
        else:
            self._verdict_pill.add_css_class("pill-error")

        if run.warnings:
            self._validity_lbl.set_label(" · ".join(run.warnings))
            self._validity_banner.set_visible(True)
        else:
            self._validity_banner.set_visible(False)

        # KPI Tiles
        self._kpi_avg.update(
            f"{run.avg_fps:.1f}",
            "FPS",
            f"Lowest 1s {run.lowest_1s_fps:.1f} · Peak {run.highest_1s_fps:.1f}",
            delta_text=f"{delta.avg_fps_delta:+.1f} FPS ({delta.avg_fps_pct:+.1f}%)" if delta else "",
            delta_good=(delta.avg_fps_delta >= 0.0) if delta else None,
        )
        self._kpi_lows.update(
            f"{run.low_1pct_fps:.1f}",
            "1% Low",
            f"0.1% Low {run.low_01pct_fps:.1f} · Min Equiv {run.min_equiv_fps:.1f}",
            delta_text=f"{delta.low_1pct_delta:+.1f} FPS" if delta else "",
            delta_good=(delta.low_1pct_delta >= 0.0) if delta else None,
        )
        ft_sub = (
            f"p99 {run.p99_ms:.1f} ms · OLS@6.5k {run.ols_6500_ms:.2f} ms"
            if run.ols_6500_ms is not None
            else f"p95 {run.p95_ms:.1f} ms · p99 {run.p99_ms:.1f} ms"
        )
        self._kpi_ft.update(
            f"{run.median_ms:.1f}",
            "ms",
            ft_sub,
            delta_text=f"{delta.median_ms_delta:+.1f} ms" if delta else "",
            delta_good=(delta.median_ms_delta <= 0.0) if delta else None,
        )
        vram_delta_str = f" · {run.vram_delta_gb:+.2f} GB" if run.vram_delta_gb is not None else ""
        self._kpi_vram.update(
            f"{run.peak_vram_gb:.1f}",
            "GB",
            f"of {run.vram_budget_gb:.0f} GB · RAM {run.peak_ram_gb:.1f} GB{vram_delta_str}",
            delta_text=f"{delta.peak_vram_delta:+.2f} GB" if delta else "",
            delta_good=(delta.peak_vram_delta <= 0.0) if delta else None,
        )

        # Footer cells under main chart
        self._footer_cells["frames"].set_label(f"{run.total_frames:,}")
        self._footer_cells["window"].set_label(f"{_format_mmss(run.measured_seconds)} ({run.measured_seconds:.0f}s)")
        self._footer_cells["draws"].set_label(f"{run.mean_draws:,.0f}" if run.mean_draws is not None else "—")
        if run.ols_6500_ms is not None and run.ols_6500_fps is not None:
            ols_txt = f"{run.ols_6500_ms:.2f} ms ({run.ols_6500_fps:.1f} FPS)"
        else:
            ols_txt = "—"
        self._footer_cells["ols"].set_label(ols_txt)
        self._footer_cells["gpu_wait"].set_label(f"{run.mean_gpu_wait_ms:.2f} ms" if run.mean_gpu_wait_ms is not None else "—")
        self._footer_cells["prep"].set_label(f"{run.mean_preparing_ms:.2f} ms" if run.mean_preparing_ms is not None else "—")
        self._footer_cells["hitches"].set_label(f"{run.over_50ms} / {run.over_100ms}")
        if run.mean_gpu_busy_pct is not None and run.mean_power_w is not None:
            self._footer_cells["gpu_pwr"].set_label(f"{run.mean_gpu_busy_pct:.0f}% · {run.mean_power_w:.0f} W")
        else:
            self._footer_cells["gpu_pwr"].set_label("—")

        # Hitch summary pill on breakdown card
        for cls in ("pill-ok", "pill-warning", "pill-error", "pill-neutral"):
            self._hitch_pill.remove_css_class(cls)
        self._hitch_pill.set_label(f"{run.over_50ms} >50ms · {run.over_100ms} >100ms")
        if run.over_100ms > 0:
            self._hitch_pill.add_css_class("pill-error")
        elif run.over_50ms > 15:
            self._hitch_pill.add_css_class("pill-warning")
        else:
            self._hitch_pill.add_css_class("pill-ok")

        # Enable/disable GPU telemetry sub-tabs based on available samples
        has_gpu_busy = any(g.gpu_busy_pct is not None for g in run.gpu_samples)
        has_power = any(g.power_w is not None for g in run.gpu_samples)
        has_clocks = any(g.sclk_mhz is not None for g in run.gpu_samples)
        self._gpu_mode_btns["busy"].set_sensitive(has_gpu_busy)
        self._gpu_mode_btns["power"].set_sensitive(has_power)
        self._gpu_mode_btns["clocks"].set_sensitive(has_clocks)
        if not self._gpu_mode_btns[self._gpu_chart_mode].get_sensitive():
            self._gpu_mode_btns["vram"].set_active(True)
            self._gpu_chart_mode = "vram"

        # Enable/disable main chart modes if no time-series
        has_ts = len(run.frame_samples) >= 2
        for k in ("breakdown", "draws"):
            self._mode_btns[k].set_sensitive(has_ts)
        if not has_ts and self._main_chart_mode in {"breakdown", "draws"}:
            self._mode_btns["fps"].set_active(True)
            self._main_chart_mode = "fps"

        self._render_main_chart()
        self._render_breakdown_charts()
        self._render_gpu_chart()
        self._render_specs_and_screenshot()

    def _set_legend(self, items: list[tuple[str, str, bool]]) -> None:
        while (child := self._main_legend.get_first_child()) is not None:
            self._main_legend.remove(child)
        for color_key, text, dashed in items:
            item = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
            item.append(_make_dot(color_key))
            lbl = Gtk.Label(label=f"{text} (dashed)" if dashed else text)
            lbl.add_css_class("caption")
            lbl.add_css_class("dimmed")
            item.append(lbl)
            self._main_legend.append(item)

    def _render_main_chart(self) -> None:
        run = self._selected_run
        if run is None:
            return
        cmp_run = self._compare_run
        mode = self._main_chart_mode
        samples = run.frame_samples
        cmp_samples = cmp_run.frame_samples if cmp_run is not None else ()

        if not samples:
            self._main_chart_title.set_label("Frame Rate & Pacing Over Time")
            self._main_chart_sub.set_label(
                "Summary-only run (run from Benchmarks tab to record full 5 s frame-time & GPU curves)."
            )
            self._set_legend([])
            self._main_chart.set_data(
                [],
                y_unit="FPS",
                accent_key="blue",
                empty_text="No time-series samples stored for this historical run — see FPS Tiers, Percentiles & VRAM below.",
            )
            return

        series: list[ChartSeries] = []
        legend: list[tuple[str, str, bool]] = []
        refs: list[ReferenceLine] = []

        if mode == "fps":
            self._main_chart_title.set_label("Frame Rate Over Time")
            self._main_chart_sub.set_label("5-second moving windows across the benchmark route · hover for exact breakdown")
            pts = tuple((s.elapsed_s, s.fps) for s in samples)
            ext = tuple(f"{s.frame_ms:.1f} ms · {s.draws:,.0f} draws · GPU wait {s.gpu_wait_ms:.1f} ms" for s in samples)
            series.append(
                ChartSeries(
                    name=f"{run.profile.label} ({run.avg_fps:.1f} avg)",
                    points=pts,
                    color_key="blue",
                    unit="FPS",
                    filled=True,
                    spike_below=30.0,
                    extra_lines=ext,
                )
            )
            legend.append(("blue", f"{run.display_time} ({run.avg_fps:.1f} FPS)", False))
            if cmp_run is not None and cmp_samples:
                cpts = tuple((s.elapsed_s, s.fps) for s in cmp_samples)
                series.append(
                    ChartSeries(
                        name=f"Baseline · {cmp_run.display_time}",
                        points=cpts,
                        color_key="purple",
                        unit="FPS",
                        filled=False,
                        dashed=True,
                        line_width=2.0,
                    )
                )
                legend.append(("purple", f"vs {cmp_run.display_time} ({cmp_run.avg_fps:.1f} FPS)", True))
            refs = [ReferenceLine(30.0, "30 FPS Target", "yellow"), ReferenceLine(60.0, "60 FPS", "emerald")]
            self._main_chart.set_data(
                series,
                references=refs,
                y_unit="FPS",
                y_min=0.0,
                warmup_end_x=run.route_skip_s,
                accent_key="blue",
            )

        elif mode == "frametime":
            self._main_chart_title.set_label("Frame Time Pacing Over Time")
            self._main_chart_sub.set_label("Lower is smoother · 16.7 ms = 60 FPS, 33.3 ms = 30 FPS")
            pts = tuple((s.elapsed_s, s.frame_ms) for s in samples)
            ext = tuple(f"{s.fps:.1f} FPS · {s.draws:,.0f} draws" for s in samples)
            series.append(
                ChartSeries(
                    name="Frame Time",
                    points=pts,
                    color_key="orange",
                    unit="ms",
                    filled=True,
                    spike_above=33.3,
                    extra_lines=ext,
                )
            )
            legend.append(("orange", f"Frame Time (median {run.median_ms:.1f} ms)", False))
            if cmp_run is not None and cmp_samples:
                cpts = tuple((s.elapsed_s, s.frame_ms) for s in cmp_samples)
                series.append(
                    ChartSeries(
                        name="Compare",
                        points=cpts,
                        color_key="purple",
                        unit="ms",
                        filled=False,
                        dashed=True,
                        line_width=2.0,
                    )
                )
                legend.append(("purple", f"vs {cmp_run.display_time} ({cmp_run.median_ms:.1f} ms)", True))
            refs = [
                ReferenceLine(16.67, "16.7 ms (60 FPS)", "emerald"),
                ReferenceLine(33.33, "33.3 ms (30 FPS)", "yellow"),
            ]
            self._main_chart.set_data(
                series,
                references=refs,
                y_unit="ms",
                y_min=0.0,
                warmup_end_x=run.route_skip_s,
                accent_key="orange",
            )

        elif mode == "breakdown":
            self._main_chart_title.set_label("Frame Time Breakdown (Total vs GPU Wait vs CPU Preparing)")
            self._main_chart_sub.set_label("Shows whether frame pacing is bounded by GPU execution or CPU submission")
            series = [
                ChartSeries(
                    name="Total Frame",
                    points=tuple((s.elapsed_s, s.frame_ms) for s in samples),
                    color_key="blue",
                    unit="ms",
                    filled=True,
                ),
                ChartSeries(
                    name="GPU Wait",
                    points=tuple((s.elapsed_s, s.gpu_wait_ms) for s in samples),
                    color_key="orange",
                    unit="ms",
                    filled=True,
                    line_width=1.9,
                ),
                ChartSeries(
                    name="CPU Preparing",
                    points=tuple((s.elapsed_s, s.preparing_ms) for s in samples),
                    color_key="emerald",
                    unit="ms",
                    filled=False,
                    line_width=1.9,
                ),
            ]
            legend = [
                ("blue", "Total Frame Time (ms)", False),
                ("orange", "GPU Wait (ms)", False),
                ("emerald", "CPU Preparing (ms)", False),
            ]
            self._main_chart.set_data(
                series,
                references=[ReferenceLine(16.67, "16.7 ms", "emerald")],
                y_unit="ms",
                y_min=0.0,
                warmup_end_x=run.route_skip_s,
                accent_key="blue",
            )

        else:  # draws
            self._main_chart_title.set_label("Scene Complexity (Draw Calls per Frame)")
            self._main_chart_sub.set_label("Frame time scales ~1.2 ms per 1,000 draws across the city loop")
            pts = tuple((s.elapsed_s, s.draws / 1000.0) for s in samples)
            ext = tuple(f"{s.fps:.1f} FPS · {s.frame_ms:.1f} ms" for s in samples)
            series.append(
                ChartSeries(
                    name="Draws",
                    points=pts,
                    color_key="cyan",
                    unit="k",
                    filled=True,
                    extra_lines=ext,
                )
            )
            legend.append(("cyan", "Draw Calls (thousands / frame)", False))
            if cmp_run is not None and cmp_samples:
                series.append(
                    ChartSeries(
                        name="Compare Draws",
                        points=tuple((s.elapsed_s, s.draws / 1000.0) for s in cmp_samples),
                        color_key="purple",
                        unit="k",
                        filled=False,
                        dashed=True,
                        line_width=1.9,
                    )
                )
                legend.append(("purple", f"vs {cmp_run.display_time}", True))
            self._main_chart.set_data(
                series,
                references=[ReferenceLine(6.5, "6.5k OLS ref", "yellow")],
                y_unit="k",
                y_min=0.0,
                warmup_end_x=run.route_skip_s,
                accent_key="cyan",
            )

        self._set_legend(legend)

    def _render_breakdown_charts(self) -> None:
        run = self._selected_run
        if run is None:
            return
        cmp_run = self._compare_run
        self._fps_bars.set_items(
            [
                BarItem("Average", run.avg_fps, "blue", cmp_run.avg_fps if cmp_run else None),
                BarItem("1% Low", run.low_1pct_fps, "cyan", cmp_run.low_1pct_fps if cmp_run else None),
                BarItem("0.1% Low", run.low_01pct_fps, "orange", cmp_run.low_01pct_fps if cmp_run else None),
                BarItem("Min Equiv", run.min_equiv_fps, "red", cmp_run.min_equiv_fps if cmp_run else None),
            ]
        )
        self._pct_ladder.set_percentiles(
            [
                ("Median", run.median_ms, cmp_run.median_ms if cmp_run else None),
                ("p90", run.p90_ms, cmp_run.p90_ms if cmp_run else None),
                ("p95", run.p95_ms, cmp_run.p95_ms if cmp_run else None),
                ("p99", run.p99_ms, cmp_run.p99_ms if cmp_run else None),
                ("Longest", run.longest_ms, cmp_run.longest_ms if cmp_run else None),
            ]
        )

    def _set_gpu_legend(self, items: list[tuple[str, str, bool]]) -> None:
        while (child := self._gpu_legend_box.get_first_child()) is not None:
            self._gpu_legend_box.remove(child)
        for color_key, label, dashed in items:
            entry = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=5)
            entry.append(_make_dot(color_key))
            txt = f"{label} (dashed)" if dashed else label
            lbl = Gtk.Label(label=txt, xalign=0)
            lbl.add_css_class("caption")
            lbl.add_css_class("dimmed")
            entry.append(lbl)
            self._gpu_legend_box.append(entry)

    def _render_gpu_chart(self) -> None:
        run = self._selected_run
        if run is None:
            return
        cmp_run = self._compare_run
        mode = self._gpu_chart_mode
        gpu_legend: list[tuple[str, str, bool]] = []

        if mode == "vram":
            self._gpu_chart_title.set_label("Dedicated VRAM Usage")
            self._gpu_chart_sub.set_label(f"Checkpoints across {run.measured_seconds:.0f}s run ({run.vram_budget_gb:.0f} GB GPU budget)")
            vram_live = [(g.elapsed_s, g.vram_used_gb) for g in run.gpu_samples if g.vram_used_gb is not None]
            series: list[ChartSeries] = []
            if len(vram_live) >= 4:
                series.append(ChartSeries("VRAM Used", tuple(vram_live), color_key="emerald", unit="GB"))
                gpu_legend.append(("emerald", f"VRAM Used (peak {run.peak_vram_gb:.2f} GB)", False))
                if cmp_run is not None:
                    cv = [(g.elapsed_s, g.vram_used_gb) for g in cmp_run.gpu_samples if g.vram_used_gb is not None]
                    if len(cv) >= 4:
                        series.append(ChartSeries(f"Baseline · {cmp_run.display_time}", tuple(cv), color_key="purple", unit="GB", filled=False, dashed=True))
                        gpu_legend.append(("purple", f"Baseline ({cmp_run.peak_vram_gb:.2f} GB)", True))
                self._gpu_chart.set_data(
                    series,
                    references=[ReferenceLine(run.vram_budget_gb, f"{run.vram_budget_gb:.0f} GB Budget", "yellow")],
                    y_unit="GB",
                    y_min=0.0,
                    y_max=max(run.vram_budget_gb, float(math.ceil(run.peak_vram_gb / 2.0) * 2)),
                    accent_key="emerald",
                )
            elif run.vram_points:
                pts = tuple((float(i), gb) for i, (_, gb) in enumerate(run.vram_points))
                x_labels = [lbl for lbl, _ in run.vram_points]
                series.append(ChartSeries("VRAM", pts, color_key="emerald", unit="GB"))
                gpu_legend.append(("emerald", f"VRAM ({run.peak_vram_gb:.2f} GB peak)", False))
                all_gbs = [gb for _, gb in run.vram_points]
                if cmp_run is not None and cmp_run.vram_points:
                    cpts = tuple((float(i), gb) for i, (_, gb) in enumerate(cmp_run.vram_points))
                    series.append(ChartSeries(f"Baseline · {cmp_run.display_time}", cpts, color_key="purple", unit="GB", filled=False, dashed=True))
                    gpu_legend.append(("purple", f"Baseline ({cmp_run.peak_vram_gb:.2f} GB)", True))
                    all_gbs.extend(gb for _, gb in cmp_run.vram_points)
                y_top = max(run.vram_budget_gb, float(math.ceil(max(all_gbs) / 2.0) * 2))
                y_lo = max(0.0, float(int(min(all_gbs) // 2) * 2 - 2))
                # Ensure (y_top - y_lo) divides cleanly into 4 nice intervals.
                span = y_top - y_lo
                if span % 4.0 != 0.0 and y_lo >= 2.0:
                    y_lo = max(0.0, y_lo - (4.0 - (span % 4.0)))
                self._gpu_chart.set_data(
                    series,
                    references=[ReferenceLine(run.vram_budget_gb, f"{run.vram_budget_gb:.0f} GB Budget", "yellow")],
                    y_unit="GB",
                    y_min=y_lo,
                    y_max=y_top,
                    x_labels=x_labels,
                    accent_key="emerald",
                )
            else:
                self._gpu_chart.set_data([], y_unit="GB", accent_key="emerald", empty_text="No VRAM checkpoints recorded.")

            delta_txt = (
                f"Growth across window: {run.vram_delta_gb:+.2f} GB"
                if run.vram_delta_gb is not None
                else ""
            )
            self._gpu_summary_lbl.set_label(
                f"Peak VRAM: {run.peak_vram_gb:.2f} GB · Peak Process RAM: {run.peak_ram_gb:.1f} GB"
                + (f" · {delta_txt}" if delta_txt else "")
            )

        elif mode == "busy":
            self._gpu_chart_title.set_label("GPU & Memory Controller Load")
            self._gpu_chart_sub.set_label("Hardware utilization sampled during benchmark")
            gpu_pts = tuple((g.elapsed_s, g.gpu_busy_pct) for g in run.gpu_samples if g.gpu_busy_pct is not None)
            mem_pts = tuple((g.elapsed_s, g.mem_busy_pct) for g in run.gpu_samples if g.mem_busy_pct is not None)
            series = [ChartSeries("GPU Busy", gpu_pts, color_key="blue", unit="%")]
            gpu_legend.append(("blue", "GPU Busy %", False))
            if mem_pts:
                series.append(ChartSeries("Memory Busy", mem_pts, color_key="cyan", unit="%", filled=False, line_width=1.8))
                gpu_legend.append(("cyan", "Memory Controller %", False))
            self._gpu_chart.set_data(
                series,
                references=[ReferenceLine(95.0, "95% GPU-bound", "emerald")],
                y_unit="%",
                y_min=0.0,
                y_max=100.0,
                accent_key="blue",
            )
            mean_b = f"{run.mean_gpu_busy_pct:.1f}%" if run.mean_gpu_busy_pct is not None else "—"
            self._gpu_summary_lbl.set_label(f"Mean GPU busy: {mean_b} ({len(gpu_pts)} samples)")

        elif mode == "power":
            self._gpu_chart_title.set_label("GPU Board Power (TBP)")
            self._gpu_chart_sub.set_label("Board power draw over benchmark")
            pts = tuple((g.elapsed_s, g.power_w) for g in run.gpu_samples if g.power_w is not None)
            series = [ChartSeries("Board Power", pts, color_key="orange", unit="W")]
            gpu_legend.append(("orange", "Board Power (W)", False))
            if cmp_run is not None:
                cpts = tuple((g.elapsed_s, g.power_w) for g in cmp_run.gpu_samples if g.power_w is not None)
                if cpts:
                    series.append(ChartSeries(f"Baseline · {cmp_run.display_time}", cpts, color_key="purple", unit="W", filled=False, dashed=True))
                    gpu_legend.append(("purple", f"Baseline ({cmp_run.display_time})", True))
            self._gpu_chart.set_data(series, y_unit="W", y_min=0.0, accent_key="orange")
            vals = [v for _, v in pts]
            if vals:
                self._gpu_summary_lbl.set_label(f"Mean: {sum(vals) / len(vals):.0f} W · Peak: {max(vals):.0f} W")
            else:
                self._gpu_summary_lbl.set_label("")

        else:  # clocks
            self._gpu_chart_title.set_label("GPU Core & Memory Clocks")
            self._gpu_chart_sub.set_label("SCLK (shader) & MCLK (memory) frequency in MHz")
            sclk = tuple((g.elapsed_s, g.sclk_mhz) for g in run.gpu_samples if g.sclk_mhz is not None)
            mclk = tuple((g.elapsed_s, g.mclk_mhz) for g in run.gpu_samples if g.mclk_mhz is not None)
            series = [ChartSeries("Shader Clock", sclk, color_key="purple", unit="MHz")]
            gpu_legend.append(("purple", "Shader Clock (SCLK)", False))
            if mclk:
                series.append(ChartSeries("Memory Clock", mclk, color_key="cyan", unit="MHz", filled=False, line_width=1.8))
                gpu_legend.append(("cyan", "Memory Clock (MCLK)", False))
            self._gpu_chart.set_data(series, y_unit="MHz", y_min=0.0, accent_key="purple")
            svals = [v for _, v in sclk]
            self._gpu_summary_lbl.set_label(
                f"Mean SCLK: {sum(svals) / len(svals):.0f} MHz · Peak: {max(svals):.0f} MHz" if svals else ""
            )

        self._set_gpu_legend(gpu_legend)

    def _render_specs_and_screenshot(self) -> None:
        run = self._selected_run
        if run is None:
            return

        while (child := self._spec_list.get_first_child()) is not None:
            self._spec_list.remove(child)

        rt_str = "Ray Tracing On" if run.ray_tracing else "Ray Tracing Off"
        rows = [
            ("Profile & Route", f"{run.profile.label} · {run.route or 'Free-roam'} ({run.route_status or 'completed'})"),
            ("Display & Upscaling", f"{run.resolution} · {run.upscaling} · {run.console}"),
            ("Ray Tracing & Frame Gen", f"{rt_str} · Frame Gen: {run.frame_gen}"),
            ("GPU", run.gpu or "Unknown"),
            ("CPU & OS", " · ".join(p for p in (run.cpu, run.ram, run.os_name) if p) or "Unknown"),
            ("Build", run.version or run.run_id),
        ]
        for title, sub in rows:
            self._spec_list.append(make_action_row(title, sub))

        # Screenshot preview
        if run.screenshot_path is not None and run.screenshot_path.is_file():
            self._shot_picture.set_filename(str(run.screenshot_path))
            self._shot_picture.set_visible(True)
            self._shot_empty_lbl.set_visible(False)
            self._shot_badge.set_label(f"{run.resolution.replace(' output', '')} · {run.avg_fps:.1f} FPS")
            self._shot_badge.set_visible(True)
            self._shot_zoom_btn.set_sensitive(True)
            self._shot_open_btn.set_sensitive(True)
        else:
            self._shot_picture.set_filename(None)
            self._shot_picture.set_visible(False)
            self._shot_empty_lbl.set_visible(True)
            self._shot_badge.set_visible(False)
            self._shot_zoom_btn.set_sensitive(False)
            self._shot_open_btn.set_sensitive(False)

        # Raw text report
        text = run.report_text or run.results_text or format_markdown_summary(run, compare=self._compare_run)
        self._raw_report_buf.set_text(text)

    # ------------------------------------------------------------------
    # Clipboard, Lightbox & Folder Actions
    # ------------------------------------------------------------------

    def _copy_to_clipboard(self, text: str, label: str) -> None:
        display = Gdk.Display.get_default()
        if display is not None:
            display.get_clipboard().set(text)
        self._on_toast(f"Copied {label} to clipboard.")

    def _on_copy_command(self, _btn: Gtk.Button) -> None:
        self._copy_to_clipboard(self._cmd_preview_lbl.get_label(), "benchmark command")

    def _on_copy_markdown(self, _btn: Gtk.Button) -> None:
        if self._selected_run is None:
            return
        md = format_markdown_summary(self._selected_run, compare=self._compare_run)
        self._copy_to_clipboard(md, "Markdown benchmark summary")

    def _on_copy_text_report(self, _btn: Gtk.Button) -> None:
        if self._selected_run is None:
            return
        text = self._selected_run.report_text or self._selected_run.results_text
        if text:
            self._copy_to_clipboard(text, "benchmark report")

    def _on_copy_json(self, _btn: Gtk.Button) -> None:
        if self._selected_run is None or not self._selected_run.json_text:
            self._on_toast("This run has no buildwatch_benchmark.json file.")
            return
        self._copy_to_clipboard(self._selected_run.json_text, "BuildWatch JSON")

    def _on_open_run_folder(self, _btn: Gtk.Button) -> None:
        if self._selected_run is not None:
            self._on_open_path(self._selected_run.run_dir)

    def _on_open_screenshot_external(self, _btn: Gtk.Button) -> None:
        if self._selected_run is not None and self._selected_run.screenshot_path is not None:
            self._on_open_path(self._selected_run.screenshot_path)

    def _on_open_lightbox(self, _btn: Gtk.Button | None) -> None:
        run = self._selected_run
        if run is None or run.screenshot_path is None or not run.screenshot_path.is_file():
            return
        dlg = Adw.Dialog(
            title=f"{run.display_time} · {run.profile.label} ({run.avg_fps:.1f} FPS)",
            content_width=1024,
            content_height=640,
        )
        tv = Adw.ToolbarView()
        hb = Adw.HeaderBar()
        open_btn = Gtk.Button(label="Open File")
        open_btn.connect("clicked", lambda _b: self._on_open_path(run.screenshot_path))  # type: ignore[arg-type]
        hb.pack_end(open_btn)
        tv.add_top_bar(hb)

        pic = Gtk.Picture.new_for_filename(str(run.screenshot_path))
        pic.set_content_fit(Gtk.ContentFit.CONTAIN)
        pic.set_can_shrink(True)
        pic.set_margin_start(12)
        pic.set_margin_end(12)
        pic.set_margin_bottom(12)
        tv.set_content(pic)
        dlg.set_child(tv)
        dlg.present(self.get_root())  # type: ignore[arg-type]
