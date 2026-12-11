"""Gamescope page: run the game inside Valve's gamescope compositor, with every option as a dropdown."""

from __future__ import annotations

from collections.abc import Callable

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gtk, Pango

from victory_launcher.core.gamescope import (
    CATALOG,
    PRESETS,
    SHARPNESS_MAX,
    SHARPNESS_MIN,
    Choice,
    GamescopeOptions,
    apply_preset,
    build_gamescope_argv,
    describe_command,
    matching_preset,
    parse_extra_args,
)
from victory_launcher.ui.markup import esc, make_action_row, make_combo_row, make_entry_row, make_switch_row
from victory_launcher.ui.responsive import ResponsivePage

_PRESET_CHOICES: tuple[Choice, ...] = (
    Choice("custom", "Custom", "Your own combination of the options below."),
    *(Choice(p.key, p.label, p.detail) for p in PRESETS),
)


class GamescopePage(Gtk.Box):
    """Instant-apply preferences for wrapping `./run.sh play` in gamescope."""

    def __init__(self, *, on_changed: Callable[[GamescopeOptions], None]) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._on_changed = on_changed
        self._opts = GamescopeOptions()
        self._game_output = ""
        self._loading = False
        self._installed: bool | None = None
        self._version = ""

        page = ResponsivePage()
        self.append(page)

        # --- Page header (an Adw.StatusPage would scroll on its own inside this scrolled page) ---
        header = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, halign=Gtk.Align.CENTER)
        header.add_css_class("page-header")
        icon = Gtk.Image(icon_name="video-display-symbolic", pixel_size=64)
        icon.add_css_class("dimmed")
        title = Gtk.Label(label="Gamescope", justify=Gtk.Justification.CENTER)
        title.add_css_class("title-1")
        desc = Gtk.Label(
            label=(
                "Run the game inside gamescope, Valve's gaming compositor: a fixed output size and refresh "
                "rate, FSR 1 upscaling, HDR and variable refresh rate, whatever your desktop does."
            ),
            justify=Gtk.Justification.CENTER,
            wrap=True,
            max_width_chars=60,
        )
        desc.add_css_class("dimmed")
        header.append(icon)
        header.append(title)
        header.append(desc)
        page.add(header)

        # --- Enable + availability ---
        main_group = Adw.PreferencesGroup()
        self._enable_row = make_switch_row(
            "Launch With Gamescope",
            "Play starts gamescope, which starts ./run.sh play. Shaders and warming never use it.",
        )
        self._enable_row.connect("notify::active", self._on_any_changed)
        main_group.add(self._enable_row)

        self._avail_row = make_action_row("Gamescope on This PC", "Checking…")
        self._avail_icon = Gtk.Image(icon_name="content-loading-symbolic", valign=Gtk.Align.CENTER)
        self._avail_row.add_prefix(self._avail_icon)
        main_group.add(self._avail_row)

        self._preset_row = self._combo("Preset", _PRESET_CHOICES)
        self._preset_row.connect("notify::selected", self._on_preset_selected)
        main_group.add(self._preset_row)
        page.add(main_group)

        # --- Display ---
        self._options_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=24)
        display_group = Adw.PreferencesGroup(
            title="Display",
            description=esc("How big gamescope's picture is, and at what refresh rate."),
        )
        self._window_row = self._combo("Window Mode", CATALOG["window_mode"])
        self._output_row = self._combo("Output Resolution", CATALOG["output_resolution"])
        self._game_row = self._combo("Game Resolution", CATALOG["game_resolution"])
        self._refresh_row = self._combo("Refresh Rate", CATALOG["refresh_rate"])
        for row in (self._window_row, self._output_row, self._game_row, self._refresh_row):
            row.connect("notify::selected", self._on_any_changed)
            display_group.add(row)
        self._options_box.append(display_group)

        # --- Upscaling ---
        scale_group = Adw.PreferencesGroup(
            title="Scaling",
            description=esc("Used when the game resolution is smaller or larger than the output."),
        )
        self._filter_row = self._combo("Upscaling Filter", CATALOG["filter"])
        self._scaler_row = self._combo("Scaling Mode", CATALOG["scaler"])
        for row in (self._filter_row, self._scaler_row):
            row.connect("notify::selected", self._on_any_changed)
            scale_group.add(row)
        self._sharpness_row = Adw.SpinRow.new_with_range(SHARPNESS_MIN, SHARPNESS_MAX, 1)
        self._sharpness_row.set_title("Sharpness")
        self._sharpness_row.set_subtitle("0 is the sharpest, 20 the softest (FSR 1 and NIS only).")
        self._sharpness_row.connect("notify::value", self._on_any_changed)
        scale_group.add(self._sharpness_row)
        self._options_box.append(scale_group)

        # --- Features ---
        feat_group = Adw.PreferencesGroup(title="Features")
        self._hdr_row = make_switch_row(
            "HDR Output",
            "--hdr-enabled. Enables an HDR10 surface inside Gamescope (pair with HDR10 Output = On in Game Settings).",
        )
        self._vrr_row = make_switch_row("Variable Refresh Rate", "--adaptive-sync. For FreeSync displays.")
        self._tearing_row = make_switch_row(
            "Allow Tearing", "--immediate-flips. Lowest latency, at the cost of tearing."
        )
        self._mango_row = make_switch_row(
            "Performance Overlay", "--mangoapp. Shows MangoHud's overlay; needs MangoHud installed."
        )
        self._grab_row = make_switch_row(
            "Keep Mouse in Window", "--force-grab-cursor. Helps when the camera spins or the cursor escapes."
        )
        for row in (self._hdr_row, self._vrr_row, self._tearing_row, self._mango_row, self._grab_row):
            row.connect("notify::active", self._on_any_changed)
            feat_group.add(row)
        self._options_box.append(feat_group)

        # --- Advanced ---
        adv_group = Adw.PreferencesGroup(title="Advanced")
        self._backend_row = self._combo("Backend", CATALOG["backend"])
        self._backend_row.connect("notify::selected", self._on_any_changed)
        adv_group.add(self._backend_row)
        self._extra_row = make_entry_row("Extra Arguments")
        self._extra_row.set_show_apply_button(True)
        self._extra_row.connect("apply", self._on_any_changed)
        adv_group.add(self._extra_row)

        self._preview = Gtk.Label(xalign=0, wrap=True, selectable=True)
        self._preview.set_wrap_mode(Pango.WrapMode.CHAR)
        self._preview.add_css_class("monospace")
        self._preview.add_css_class("command-preview")
        preview_row = Adw.PreferencesRow(activatable=False, focusable=False)
        preview_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, margin_top=12,
                              margin_bottom=12, margin_start=12, margin_end=12)
        caption = Gtk.Label(label="Command", xalign=0)
        caption.add_css_class("caption-heading")
        caption.add_css_class("dimmed")
        preview_box.append(caption)
        preview_box.append(self._preview)
        preview_row.set_child(preview_box)
        adv_group.add(preview_row)
        self._options_box.append(adv_group)
        page.add(self._options_box)

        self._refresh_derived()

    # --- helpers ---

    @staticmethod
    def _combo(title: str, choices: tuple[Choice, ...]) -> Adw.ComboRow:
        row = make_combo_row(title, model=Gtk.StringList.new([c.label for c in choices]))
        row.choices = choices  # type: ignore[attr-defined]
        return row

    @staticmethod
    def _value(row: Adw.ComboRow) -> str:
        choices: tuple[Choice, ...] = row.choices  # type: ignore[attr-defined]
        idx = row.get_selected()
        return choices[idx].value if 0 <= idx < len(choices) else choices[0].value

    @staticmethod
    def _select(row: Adw.ComboRow, value: str) -> None:
        choices: tuple[Choice, ...] = row.choices  # type: ignore[attr-defined]
        for i, c in enumerate(choices):
            if c.value == value:
                row.set_selected(i)
                return
        row.set_selected(0)

    @staticmethod
    def _show_detail(row: Adw.ComboRow) -> None:
        choices: tuple[Choice, ...] = row.choices  # type: ignore[attr-defined]
        idx = row.get_selected()
        row.set_subtitle(choices[idx].detail if 0 <= idx < len(choices) else "")

    def _collect(self) -> GamescopeOptions:
        return GamescopeOptions.from_mapping(
            {
                "enabled": self._enable_row.get_active(),
                "window_mode": self._value(self._window_row),
                "output_resolution": self._value(self._output_row),
                "game_resolution": self._value(self._game_row),
                "refresh_rate": self._value(self._refresh_row),
                "filter": self._value(self._filter_row),
                "scaler": self._value(self._scaler_row),
                "sharpness": int(self._sharpness_row.get_value()),
                "hdr": self._hdr_row.get_active(),
                "adaptive_sync": self._vrr_row.get_active(),
                "immediate_flips": self._tearing_row.get_active(),
                "mangoapp": self._mango_row.get_active(),
                "grab_cursor": self._grab_row.get_active(),
                "backend": self._value(self._backend_row),
                "extra_args": self._extra_row.get_text(),
            }
        )

    # --- public API ---

    @property
    def options(self) -> GamescopeOptions:
        return self._opts

    def load_options(self, opts: GamescopeOptions) -> None:
        self._loading = True
        try:
            self._opts = opts
            self._enable_row.set_active(opts.enabled)
            self._select(self._window_row, opts.window_mode)
            self._select(self._output_row, opts.output_resolution)
            self._select(self._game_row, opts.game_resolution)
            self._select(self._refresh_row, opts.refresh_rate)
            self._select(self._filter_row, opts.filter)
            self._select(self._scaler_row, opts.scaler)
            self._sharpness_row.set_value(opts.sharpness)
            self._hdr_row.set_active(opts.hdr)
            self._vrr_row.set_active(opts.adaptive_sync)
            self._tearing_row.set_active(opts.immediate_flips)
            self._mango_row.set_active(opts.mangoapp)
            self._grab_row.set_active(opts.grab_cursor)
            self._select(self._backend_row, opts.backend)
            self._extra_row.set_text(opts.extra_args)
            self._select(self._preset_row, matching_preset(opts))
        finally:
            self._loading = False
        self._refresh_derived()

    def set_game_output(self, game_output: str) -> None:
        """VICTORY_OUTPUT from run.conf, shown for "Same as Game Output"."""
        self._game_output = game_output
        self._refresh_derived()

    def set_availability(self, installed: bool, version: str) -> None:
        self._installed = installed
        self._version = version
        if installed:
            self._avail_row.set_subtitle(f"Installed{f' (version {version})' if version else ''}")
            self._avail_icon.set_from_icon_name("emblem-ok-symbolic")
            self._avail_icon.remove_css_class("error")
            self._avail_icon.add_css_class("success")
        else:
            self._avail_row.set_subtitle(
                "Not found. Install the “gamescope” package from your distribution "
                "(Bazzite and SteamOS ship it)."
            )
            self._avail_icon.set_from_icon_name("dialog-warning-symbolic")
            self._avail_icon.remove_css_class("success")
            self._avail_icon.add_css_class("error")

    # --- signal handlers ---

    def _on_preset_selected(self, *_args: object) -> None:
        if self._loading:
            return
        key = self._value(self._preset_row)
        if key == "custom":
            return
        new = apply_preset(self._collect(), key)
        self.load_options(new)
        self._opts = new
        self._on_changed(new)

    def _on_any_changed(self, *_args: object) -> None:
        if self._loading:
            return
        self._opts = self._collect()
        self._loading = True
        try:
            self._select(self._preset_row, matching_preset(self._opts))
        finally:
            self._loading = False
        self._refresh_derived()
        self._on_changed(self._opts)

    def _refresh_derived(self) -> None:
        opts = self._opts
        self._options_box.set_sensitive(opts.enabled)
        self._preset_row.set_sensitive(opts.enabled)
        for row in (self._window_row, self._output_row, self._refresh_row, self._filter_row,
                    self._scaler_row, self._backend_row, self._preset_row):
            self._show_detail(row)
        if opts.game_resolution == "match":
            self._game_row.set_subtitle(
                f"VICTORY_OUTPUT in run.conf: {self._game_output}" if self._game_output
                else "VICTORY_OUTPUT is not set, so gamescope picks the size."
            )
        else:
            self._show_detail(self._game_row)
        self._sharpness_row.set_sensitive(opts.filter in ("fsr", "nis"))

        _args, err = parse_extra_args(opts.extra_args)
        if err:
            self._extra_row.add_css_class("error")
            self._extra_row.set_tooltip_text(err)
        else:
            self._extra_row.remove_css_class("error")
            self._extra_row.set_tooltip_text("Passed to gamescope as written, before “--”.")
        argv = build_gamescope_argv(opts, game_output=self._game_output)
        self._preview.set_label(describe_command([*argv, "./run.sh", "play"]))
