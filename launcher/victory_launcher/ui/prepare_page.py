"""Prepare & Build page: run setup.sh, build.sh, shaders, and warm with live progress output."""

from __future__ import annotations

from collections.abc import Callable

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gtk

from victory_launcher.core.readiness import ReadinessReport, StepStatus
from victory_launcher.ui.markup import (
    esc,
    make_action_row,
    make_combo_row,
    make_expander_row,
    make_switch_row,
)
from victory_launcher.ui.responsive import ResponsivePage


def _step_badge(status: StepStatus) -> tuple[str, str]:
    if status is StepStatus.OK:
        return "Ready", "pill-ok"
    if status is StepStatus.NEEDS_ACTION:
        return "Needed", "pill-error"
    if status is StepStatus.WARNING:
        return "Recommended", "pill-warning"
    return "Optional", "pill-neutral"


class PreparePage(Gtk.Box):
    """Setup, build, shader translation, and pipeline warming workflow page."""

    def __init__(
        self,
        *,
        on_run_step: Callable[[str], None],
        on_run_missing: Callable[[], None],
        on_stop_task: Callable[[], None],
        on_build_env_changed: Callable[[bool, str], None],
        on_install_missing: Callable[[], None],
        on_create_distrobox: Callable[[], None],
        on_nix_shell_changed: Callable[[str], None],
    ) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._on_run_step = on_run_step
        self._on_run_missing = on_run_missing
        self._on_stop_task = on_stop_task
        self._on_build_env_changed = on_build_env_changed
        self._on_nix_shell_changed = on_nix_shell_changed
        self._updating_env = False
        self._distroboxes: list[str] = []
        self._task_running = False
        self._step_buttons: list[Gtk.Button] = []

        page = ResponsivePage()
        self.append(page)

        # --- One-Click Prepare All Missing ---
        auto_group = Adw.PreferencesGroup(
            title="Prepare Workflow",
            description=(
                "Run setup, compile VIctory, translate game shaders, and warm GPU pipelines directly from the launcher."
            ),
        )
        self._auto_row = make_action_row(
            "Prepare All Missing Steps",
            "Checking repository status…",
        )
        auto_btns = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8, valign=Gtk.Align.CENTER)
        self._stop_btn = Gtk.Button(label="Stop")
        self._stop_btn.add_css_class("destructive-action")
        self._stop_btn.set_visible(False)
        self._stop_btn.connect("clicked", lambda _b: self._on_stop_task())

        self._prepare_all_btn = Gtk.Button(label="Run Missing Steps")
        self._prepare_all_btn.add_css_class("suggested-action")
        self._prepare_all_btn.connect("clicked", lambda _b: self._on_run_missing())
        auto_btns.append(self._stop_btn)
        auto_btns.append(self._prepare_all_btn)
        self._auto_row.add_suffix(auto_btns)
        auto_group.add(self._auto_row)
        page.add(auto_group)

        # --- Missing host programs (filled from setup.sh's "install first:" lines) ---
        self._missing_group = Adw.PreferencesGroup(
            title="Setup Dependencies",
            description=esc(
                "Setup requires these programs or library versions. The launcher can install or update them; "
                "your password is asked for by the system, not by the launcher."
            ),
        )
        self._missing_row = make_action_row("Programs and Libraries", "")
        self._missing_row.set_subtitle_selectable(True)
        self._missing_icon = Gtk.Image(icon_name="dialog-warning-symbolic", valign=Gtk.Align.CENTER)
        self._missing_icon.add_css_class("warning")
        self._missing_row.add_prefix(self._missing_icon)
        self._install_missing_btn = Gtk.Button(label="Install", valign=Gtk.Align.CENTER)
        self._install_missing_btn.add_css_class("suggested-action")
        self._install_missing_btn.connect("clicked", lambda _b: on_install_missing())
        self._missing_row.add_suffix(self._install_missing_btn)
        self._missing_group.add(self._missing_row)
        self._missing_group.set_visible(False)
        self._step_buttons.append(self._install_missing_btn)
        page.add(self._missing_group)

        # --- Build Environment (Host vs Distrobox) ---
        env_group = Adw.PreferencesGroup(
            title="Build Environment",
            description=esc(
                "Distrobox applies to setup and builds only. An explicit Nix shell instead applies to setup, builds, "
                "shader translation, pipeline warming and play."
            ),
        )
        self._use_db_row = make_switch_row(
            "Build Inside Distrobox Container",
            "Recommended on immutable systems (Bazzite, Silverblue, SteamOS).",
        )
        self._use_db_row.connect("notify::active", self._emit_env_changed)
        env_group.add(self._use_db_row)

        self._db_combo = make_combo_row(
            "Distrobox Container",
            "Container with Rust, clang-cl, mingw, and Mesa build dependencies.",
            model=Gtk.StringList.new(["(none detected)"]),
        )
        self._db_combo.connect("notify::selected", self._emit_env_changed)
        env_group.add(self._db_combo)

        self._create_db_row = make_action_row(
            "Create a Build Container",
            "Makes a Fedora distrobox named “development” for setup and builds. Needs distrobox and podman.",
        )
        create_btn = Gtk.Button(label="Create", valign=Gtk.Align.CENTER)
        create_btn.connect("clicked", lambda _b: on_create_distrobox())
        self._create_db_row.add_suffix(create_btn)
        self._step_buttons.append(create_btn)
        env_group.add(self._create_db_row)
        self._nix_row = Adw.EntryRow(title="Nix shell file (optional)")
        self._nix_row.set_show_apply_button(True)
        self._nix_row.set_tooltip_text("Path to your trusted shell.nix, relative to the checkout or absolute. Blank disables Nix.")
        self._nix_row.connect("apply", lambda row: self._on_nix_shell_changed(row.get_text()))
        env_group.add(self._nix_row)
        page.add(env_group)

        # --- Individual Prepare Steps ---
        steps_group = Adw.PreferencesGroup(title=esc("Setup & Preparation Steps"))
        self._step_rows: dict[str, tuple[Adw.ActionRow, Gtk.Label, Gtk.Button]] = {}
        step_defs = [
            ("setup", "1. Full Setup (./setup.sh)", "Downloads & builds MSVC SDK, DXC, patched Mesa RADV, vkd3d-proton, prefix & VIctory.", "Run Setup"),
            ("fsr4", "2. Install AMD FSR 4 & Frame Gen (./setup.sh fsr4)", "Fetches FidelityFX FSR 4 upscaler & frame-generation DLLs into deps/fsr4/.", "Install FSR 4"),
            ("xess", "3. Install Intel XeSS (./setup.sh xess)", "Fetches Intel XeSS Super Resolution (libxess.dll) into deps/xess/.", "Install XeSS"),
            ("build", "4. Build VIctory Binary (./build.sh build)", "Compiles victory.exe and updates victory.source to match HEAD.", "Build"),
            ("shaders", "5. Translate Game Shaders (./run.sh shaders)", "Translates shaders from your game dump into local/cache/shaders/.", "Run Shaders"),
            ("warm", "6. Warm GPU Pipelines (./run.sh warm)", "Pre-compiles known pipelines so gameplay avoids shader-compilation hitches.", "Run Warm"),
        ]
        for step_id, title, subtitle, btn_label in step_defs:
            row = make_action_row(title, subtitle)
            pill = Gtk.Label(label="…", valign=Gtk.Align.CENTER)
            pill.add_css_class("status-pill")
            pill.add_css_class("pill-neutral")
            btn = Gtk.Button(label=btn_label, valign=Gtk.Align.CENTER)
            btn.connect("clicked", lambda _b, sid=step_id: self._on_run_step(sid))
            row.add_suffix(pill)
            row.add_suffix(btn)
            steps_group.add(row)
            self._step_rows[step_id] = (row, pill, btn)
            self._step_buttons.append(btn)
        page.add(steps_group)

        # --- Advanced Component Rebuilds ---
        adv_group = Adw.PreferencesGroup(title=esc("Driver & Prefix Maintenance"))
        exp = make_expander_row(
            "Individual Component Steps",
            "Rebuild patched Mesa, vkd3d-proton, DLLs, or refresh the Wine prefix independently.",
        )
        self._adv_expander = exp
        self._component_rows: dict[str, tuple[Adw.ActionRow, Gtk.Label]] = {}
        for step_id, title, sub, lbl in (
            ("mesa", "Rebuild Patched Mesa RADV (./setup.sh mesa)", "Rebuilds Mesa into deps/mesa-inst/ (keeps pipelines when RADV_BUILD_ID is unchanged).", "Rebuild Mesa"),
            ("vkd3d", "Rebuild vkd3d-proton (./setup.sh vkd3d)", "Rebuilds D3D12 translation DLLs and updates the Wine prefix.", "Rebuild vkd3d"),
            ("dlls", "Refresh Core DLLs (./setup.sh dlls)", "Downloads or verifies DXC, DXGI, and d3dcompiler_47.dll against setup.sh.", "Refresh DLLs"),
            ("prefix", "Refresh Wine Prefix (./setup.sh prefix)", "Creates or updates local/prefix with vkd3d, DXGI, and FSR 4 DLLs.", "Refresh Prefix"),
        ):
            r = make_action_row(title, sub)
            p = Gtk.Label(label="…", valign=Gtk.Align.CENTER)
            p.add_css_class("status-pill")
            p.add_css_class("pill-neutral")
            b = Gtk.Button(label=lbl, valign=Gtk.Align.CENTER)
            b.connect("clicked", lambda _b, sid=step_id: self._on_run_step(sid))
            r.add_suffix(p)
            r.add_suffix(b)
            exp.add_row(r)
            self._component_rows[step_id] = (r, p)
            self._step_buttons.append(b)
        adv_group.add(exp)
        page.add(adv_group)

        # --- Live Console Output ---
        console_group = Adw.PreferencesGroup(
            title="Live Progress Output",
            description="Streams output from the active setup, build, shader, or warm command.",
        )
        clear_btn = Gtk.Button(icon_name="edit-clear-symbolic", tooltip_text="Clear Output", valign=Gtk.Align.CENTER)
        clear_btn.add_css_class("flat")
        clear_btn.connect("clicked", lambda _b: self.clear_log())
        console_group.set_header_suffix(clear_btn)

        self._log_buffer = Gtk.TextBuffer()
        self._log_view = Gtk.TextView(
            buffer=self._log_buffer,
            editable=False,
            cursor_visible=False,
            wrap_mode=Gtk.WrapMode.WORD_CHAR,
            monospace=True,
        )
        self._log_view.add_css_class("log-view")
        scroller = Gtk.ScrolledWindow(min_content_height=210, max_content_height=340, hexpand=True)
        scroller.add_css_class("log-frame")
        scroller.set_child(self._log_view)
        self._scroller = scroller
        console_group.add(scroller)
        page.add(console_group)

    def set_nix_shell(self, value: str) -> None:
        self._nix_row.set_text(value)

    def set_distroboxes(self, containers: list[str], *, selected: str, use_distrobox: bool) -> None:
        self._updating_env = True
        try:
            self._distroboxes = list(containers)
            self._create_db_row.set_visible(not containers)
            if not containers:
                self._db_combo.set_model(Gtk.StringList.new(["(no distrobox detected)"]))
                self._db_combo.set_selected(0)
                self._db_combo.set_sensitive(False)
                self._use_db_row.set_active(False)
                self._use_db_row.set_sensitive(False)
            else:
                self._db_combo.set_model(Gtk.StringList.new(containers))
                idx = containers.index(selected) if selected in containers else 0
                self._db_combo.set_selected(idx)
                self._use_db_row.set_sensitive(True)
                self._use_db_row.set_active(use_distrobox)
                self._db_combo.set_sensitive(use_distrobox)
        finally:
            self._updating_env = False

    def show_missing_programs(self, names: list[str], target: str, outdated: dict[str, str] | None = None) -> None:
        """Show missing or outdated dependencies and where Install will put them."""
        if not names:
            self._missing_group.set_visible(False)
            return
        outdated = outdated or {}
        old = [name for name in names if name in outdated]
        missing = [name for name in names if name not in outdated]
        parts = []
        if missing:
            parts.append("Missing or unavailable: " + " ".join(missing))
        if old:
            parts.extend(f"{name}: {outdated[name]}" for name in old)
            parts.append("If no newer package is available, use a newer supported build environment.")
        parts.append(target + ".")
        self._missing_row.set_title(f"{len(missing)} Missing / {len(old)} Outdated" if old else f"{len(missing)} Missing")
        self._missing_row.set_subtitle(esc("\n".join(parts)))
        self._install_missing_btn.set_label("Install / Update" if old else "Install")
        self._install_missing_btn.set_visible(not target.startswith("Add these dependencies"))
        self._missing_group.set_visible(True)

    def _emit_env_changed(self, *_args: object) -> None:
        if self._updating_env:
            return
        use_db = self._use_db_row.get_active()
        self._db_combo.set_sensitive(use_db and bool(self._distroboxes))
        idx = self._db_combo.get_selected()
        name = self._distroboxes[idx] if (self._distroboxes and 0 <= idx < len(self._distroboxes)) else ""
        self._on_build_env_changed(use_db, name)

    def _set_pill(self, pill: Gtk.Label, status: StepStatus) -> None:
        label, cls = _step_badge(status)
        pill.set_label(label)
        for old in ("pill-ok", "pill-error", "pill-warning", "pill-neutral"):
            pill.remove_css_class(old)
        pill.add_css_class(cls)

    def update_readiness(self, readiness: ReadinessReport | None) -> None:
        if readiness is None:
            self._auto_row.set_subtitle("Select a valid VIctory-xmem repository first.")
            self._prepare_all_btn.set_sensitive(False)
            return

        by_id = {item.step_id: item for item in readiness.items}
        # Synthesize overall status for step 1 ("setup") from granular component statuses when not fresh.
        if "setup" in self._step_rows:
            row, pill, _btn = self._step_rows["setup"]
            setup_item = by_id.get("setup")
            if setup_item is not None:
                row.set_subtitle(esc(setup_item.summary))
                self._set_pill(pill, setup_item.status)
            else:
                needed_components = [
                    s for s in ("sdk", "dlls", "mesa", "vkd3d", "prefix") if s in readiness.missing_prepare_steps
                ]
                if needed_components:
                    row.set_subtitle(esc(f"Needs re-run: {', '.join(needed_components)} (see Driver & Prefix Maintenance below)."))
                    self._set_pill(pill, StepStatus.NEEDS_ACTION)
                else:
                    row.set_subtitle(esc("Patched Mesa RADV, vkd3d-proton, SDK, DLLs, and Wine prefix are up to date."))
                    self._set_pill(pill, StepStatus.OK)

        for step_id, (row, pill, _btn) in self._step_rows.items():
            if step_id == "setup":
                continue
            item = by_id.get(step_id)
            if item is None:
                continue
            row.set_subtitle(esc(item.summary))
            self._set_pill(pill, item.status)

        comp_statuses: dict[str, tuple[StepStatus, str]] = {
            "mesa": (
                StepStatus.NEEDS_ACTION if (not readiness.mesa_icd_exists or readiness.mesa_stale) else StepStatus.OK,
                readiness.mesa_reason
                or (
                    "Patched Mesa RADV is missing — run ./setup.sh mesa."
                    if not readiness.mesa_icd_exists
                    else "Matches patches/mesa.patch and setup.sh."
                ),
            ),
            "vkd3d": (
                StepStatus.NEEDS_ACTION if (not readiness.prefix_exists or readiness.vkd3d_stale) else StepStatus.OK,
                readiness.vkd3d_reason
                or (
                    "vkd3d-proton (d3d12.dll) is missing — run ./setup.sh vkd3d."
                    if not readiness.prefix_exists
                    else "Matches patches/vkd3d.patch and prefix DLLs."
                ),
            ),
            "dlls": (
                StepStatus.NEEDS_ACTION if (not readiness.dxc_exists or readiness.dlls_stale) else StepStatus.OK,
                readiness.dlls_reason
                or (
                    "DXC / DXGI / d3dcompiler_47 DLLs are missing — run ./setup.sh dlls."
                    if not readiness.dxc_exists
                    else "DXC, DXGI, and d3dcompiler_47 match setup.sh."
                ),
            ),
            "prefix": (
                StepStatus.NEEDS_ACTION if (not readiness.prefix_exists or readiness.prefix_stale) else StepStatus.OK,
                readiness.prefix_reason
                or (
                    "Wine prefix has not been created yet — run ./setup.sh prefix."
                    if not readiness.prefix_exists
                    else "Wine prefix DLLs match deps/."
                ),
            ),
        }
        any_component_needed = False
        for step_id, (row, pill) in self._component_rows.items():
            status, summary = comp_statuses[step_id]
            row.set_subtitle(esc(summary))
            self._set_pill(pill, status)
            if status is StepStatus.NEEDS_ACTION:
                any_component_needed = True
        if any_component_needed:
            self._adv_expander.set_expanded(True)

        missing = readiness.missing_prepare_steps
        if missing:
            self._auto_row.set_subtitle(f"Next steps needed: {' → '.join(missing)}")
            self._prepare_all_btn.set_sensitive(not self._task_running)
        else:
            self._auto_row.set_subtitle("All setup, build, shader, and pipeline steps are complete.")
            self._prepare_all_btn.set_sensitive(False)

    def set_running(self, running: bool, label: str = "") -> None:
        self._task_running = running
        self._stop_btn.set_visible(running)
        if running:
            self._auto_row.set_subtitle(f"Running: {label}…")
        for btn in self._step_buttons:
            btn.set_sensitive(not running)
        if running:
            self._prepare_all_btn.set_sensitive(False)

    def append_log(self, line: str) -> None:
        end_iter = self._log_buffer.get_end_iter()
        self._log_buffer.insert(end_iter, line)
        if self._log_buffer.get_line_count() > 4000:
            start = self._log_buffer.get_start_iter()
            ok, cut = self._log_buffer.get_iter_at_line(1000)
            if ok:
                self._log_buffer.delete(start, cut)
        adj = self._scroller.get_vadjustment()
        if adj is not None:
            adj.set_value(adj.get_upper() - adj.get_page_size())

    def clear_log(self) -> None:
        self._log_buffer.set_text("")
