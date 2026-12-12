"""Main application window coordinating all launcher pages, background tasks, and timers."""

from __future__ import annotations

import logging
import threading
import time
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gdk, Gio, GLib, Gtk

from victory_launcher import config, host
from victory_launcher.core.benchmark import (
    BenchmarkConfig,
    BenchmarkRun,
    FrameSample,
    GpuSample,
    build_benchmark_command,
    discover_benchmark_runs,
    find_primary_drm_device,
    parse_bench_dir_line,
    parse_bench_phase,
    parse_stats_frame_line,
    read_live_gpu_sample,
    save_launcher_telemetry,
)
from victory_launcher.core.cache_status import CacheReport, format_bytes, inspect_cache, prune_old_pipeline_caches
from victory_launcher.core.commands import (
    HostCommand,
    build_script_command,
    git_command,
    profile_dir_path,
    run_script_command,
    setup_script_command,
    wrap_nix_shell,
)
from victory_launcher.core.diagnostics import (
    FLUXER_NOTE,
    DiagnosticReport,
    build_issue_url,
    collect_report,
    report_filename,
    write_report,
)
from victory_launcher.core.gamescope import GamescopeOptions, build_gamescope_argv, describe_command
from victory_launcher.core.hardware import HardwareProfile
from victory_launcher.core.install import (
    clone_command,
    create_distrobox_command,
    distrobox_install_command,
    host_install_command,
    install_script,
    is_immutable_os,
    is_newer,
    parse_install_first,
    parse_outdated_modules,
    read_checkout_launcher_version,
    reinstall_launcher_command,
)
from victory_launcher.core.launcher_config import (
    LauncherConfig,
    detect_repo_candidates,
    validate_repo_dir,
)
from victory_launcher.core.readiness import (
    ReadinessReport,
    inspect_readiness,
    preferred_pipeline_folder_for_doc,
    protected_pipeline_folders_for_checkout,
    record_completed_step_stamp,
    snapshot_mode_stamps,
    snapshot_stamps_before_checkout,
)
from victory_launcher.core.recommendations import (
    RECOMMENDATION_REVISION,
    HardwarePromptDecision,
    RecommendationPlan,
    evaluate_hardware_prompt,
    generate_recommendations,
)
from victory_launcher.core.run_conf import RunConfDocument
from victory_launcher.core.updates import (
    UpdateState,
    UpdateStatus,
    should_recheck_updates_after_scope_change,
)
from victory_launcher.core.version_control import (
    BranchCatalogState,
    BranchChannel,
    VersionHistoryState,
    checkout_new_tracking_branch_command,
    fetch_branch_command,
    ff_merge_remote_branch_command,
    format_step_list,
    return_to_branch_command,
    revert_one_commit_command,
    set_upstream_command,
)
from victory_launcher.ui import dialogs
from victory_launcher.ui.benchmark_page import BenchmarkPage
from victory_launcher.ui.cache_page import CachePage
from victory_launcher.ui.dashboard_page import DashboardPage
from victory_launcher.ui.gamescope_page import GamescopePage
from victory_launcher.ui.hardware_page import HardwarePage
from victory_launcher.ui.prepare_page import PreparePage
from victory_launcher.ui.settings_page import SettingsPage

log = logging.getLogger(__name__)

SCOPE_POLL_INTERVAL_SECS = 3


@Gtk.Template(resource_path=f"{config.PREFIX}/ui/window.ui")
class VictoryLauncherWindow(Adw.ApplicationWindow):
    """Primary native Libadwaita window for VIctory Launcher."""

    __gtype_name__ = "VictoryLauncherWindow"

    toast_overlay: Adw.ToastOverlay = Gtk.Template.Child()
    split_view: Adw.NavigationSplitView = Gtk.Template.Child()
    sidebar: Adw.Sidebar = Gtk.Template.Child()
    dashboard_item: Adw.SidebarItem = Gtk.Template.Child()
    benchmark_item: Adw.SidebarItem = Gtk.Template.Child()
    settings_item: Adw.SidebarItem = Gtk.Template.Child()
    gamescope_item: Adw.SidebarItem = Gtk.Template.Child()
    prepare_item: Adw.SidebarItem = Gtk.Template.Child()
    cache_item: Adw.SidebarItem = Gtk.Template.Child()
    hardware_item: Adw.SidebarItem = Gtk.Template.Child()
    content_page: Adw.NavigationPage = Gtk.Template.Child()
    content_stack: Gtk.Stack = Gtk.Template.Child()
    running_badge: Gtk.Label = Gtk.Template.Child()
    host_access_banner: Adw.Banner = Gtk.Template.Child()
    update_banner: Adw.Banner = Gtk.Template.Child()
    hardware_banner: Adw.Banner = Gtk.Template.Child()
    launcher_update_banner: Adw.Banner = Gtk.Template.Child()

    dashboard_slot: Gtk.Box = Gtk.Template.Child()
    benchmark_slot: Gtk.Box = Gtk.Template.Child()
    settings_slot: Gtk.Box = Gtk.Template.Child()
    gamescope_slot: Gtk.Box = Gtk.Template.Child()
    prepare_slot: Gtk.Box = Gtk.Template.Child()
    cache_slot: Gtk.Box = Gtk.Template.Child()
    hardware_slot: Gtk.Box = Gtk.Template.Child()

    def __init__(self, *, application: Adw.Application, state: Gio.Settings | None) -> None:
        super().__init__(application=application)
        self._state = state
        self._cfg = LauncherConfig.load()
        self._previous_launcher_version: str = self._cfg.last_launcher_version
        self._had_existing_config: bool = bool(
            self._cfg.repo_path
            or self._cfg.declined_hardware_signature
            or self._cfg.last_launcher_version
        )
        self._repo: Path | None = None
        self._doc: RunConfDocument | None = None
        self._cache_report: CacheReport | None = None
        self._readiness: ReadinessReport | None = None
        self._expected_source_id: str = ""
        self._hw_profile: HardwareProfile | None = None
        self._hw_plan: RecommendationPlan | None = None
        self._hw_prompt: HardwarePromptDecision | None = None
        self._low_vram_dialog_shown: bool = False
        self._update_status: UpdateStatus | None = None
        self._update_check_in_flight: bool = False
        self._update_check_notify: bool = False
        self._version_history: VersionHistoryState | None = None
        self._branch_catalog: BranchCatalogState | None = None
        self._remote_branch_heads: dict[str, dict[str, str]] = {}
        self._distroboxes: list[str] = []
        self._gamescope_installed: bool | None = None
        self._host_os_text = ""
        self._host_immutable = False
        self._missing_programs: tuple[list[str], list[str]] = ([], [])
        self._task_install_first: list[str] = []
        self._outdated_modules: dict[str, str] = {}
        self._checkout_launcher_version = ""

        self._active_task: host.StreamingTask | None = None
        self._active_step_id: str = ""
        self._pending_transition_toast: str = ""
        self._queued_steps: list[str] = []
        self._external_scopes: list[str] = []
        self._timers: list[int] = []

        # Live benchmark & GPU telemetry state
        self._benchmark_active: bool = False
        self._bench_drm_device: Path | None = None
        self._bench_drm_probed: bool = False
        self._bench_gpu_poll_busy: bool = False
        self._bench_start_mono: float = 0.0
        self._bench_route_origin_epoch: float | None = None
        self._bench_skip_s: float = 30.0
        self._bench_run_dir: Path | None = None
        self._bench_live_frames: list[FrameSample] = []
        self._bench_live_gpus: list[GpuSample] = []
        self._pending_bench_select_id: str = ""

        if self._state is not None:
            for key, prop in (("width", "default-width"), ("height", "default-height"), ("is-maximized", "maximized")):
                self._state.bind(key, self, prop, Gio.SettingsBindFlags.DEFAULT)

        self._items = {
            "dashboard": self.dashboard_item,
            "benchmark": self.benchmark_item,
            "settings": self.settings_item,
            "gamescope": self.gamescope_item,
            "prepare": self.prepare_item,
            "cache": self.cache_item,
            "hardware": self.hardware_item,
        }
        self._section_titles = {
            "dashboard": "Play & Status",
            "benchmark": "Benchmarks",
            "settings": "Game Settings",
            "gamescope": "Gamescope",
            "prepare": "Prepare & Build",
            "cache": "Shader & Pipeline Cache",
            "hardware": "Hardware & Tuning",
        }
        self._ids = {item: key for key, item in self._items.items()}

        # Build pages
        self._dashboard = DashboardPage(
            on_play=self.start_game,
            on_stop=self.stop_active,
            on_choose_repo=self.prompt_choose_repo,
            on_choose_game_dir=self.prompt_choose_game_dir,
            on_open_profile_dir=self.open_profile_dir,
            on_check_updates=self.trigger_update_check,
            on_open_update_dialog=self._open_update_dialog,
            on_switch_branch=self._prompt_switch_branch,
            on_revert_commit=self._prompt_revert_commit,
            on_return_to_branch=self._prompt_return_to_branch,
            on_open_prepare=lambda: self.select_section("prepare"),
            on_run_missing_steps=self._run_all_missing_steps,
            on_recheck_setup=self._recheck_setup_status,
            on_quick_step=self._handle_quick_step,
            on_load_last_log=self._load_latest_play_log,
            on_create_report=self.create_diagnostic_report,
            on_get_code=self.prompt_clone_repo,
        )
        self._benchmark = BenchmarkPage(
            on_start_benchmark=self.start_benchmark,
            on_stop_benchmark=self.stop_active,
            on_open_settings=lambda: self.select_section("settings"),
            on_open_path=self._open_host_path,
            on_refresh_runs=lambda: self._refresh_benchmark_runs_async(notify=True),
            on_config_changed=self._on_benchmark_config_changed,
            on_toast=self.toast,
        )
        self._benchmark.load_config(BenchmarkConfig.from_mapping(self._cfg.benchmark))
        self._settings = SettingsPage(
            on_save=self._save_run_conf_edits,
            on_reload=self._reload_run_conf_from_disk,
        )
        self._prepare = PreparePage(
            on_run_step=self._run_prepare_step,
            on_run_missing=self._run_all_missing_steps,
            on_stop_task=self.stop_active,
            on_build_env_changed=self._on_build_env_changed,
            on_install_missing=self._install_missing_programs,
            on_create_distrobox=self._create_distrobox,
            on_nix_shell_changed=self._on_nix_shell_changed,
        )
        self._prepare.set_nix_shell(self._cfg.nix_shell_file)
        self._gamescope = GamescopePage(on_changed=self._on_gamescope_changed)
        self._gamescope.load_options(GamescopeOptions.from_mapping(self._cfg.gamescope))
        self._cache = CachePage(
            on_prune_clicked=self._prompt_prune_caches,
            on_run_shaders=lambda: self._run_prepare_step("shaders"),
            on_run_warm=lambda: self._run_prepare_step("warm"),
            on_refresh=self.refresh_all,
        )
        self._hardware = HardwarePage(
            on_apply_recommendations=self._apply_hardware_recommendations,
            on_decline_recommendations=self._decline_hardware_recommendations,
            on_rescan=self.scan_hardware_async,
        )

        self.dashboard_slot.append(self._dashboard)
        self.benchmark_slot.append(self._benchmark)
        self.settings_slot.append(self._settings)
        self.gamescope_slot.append(self._gamescope)
        self.prepare_slot.append(self._prepare)
        self.cache_slot.append(self._cache)
        self.hardware_slot.append(self._hardware)

        self._add_window_actions()

        last_section = self._state.get_string("last-section") if self._state is not None else "dashboard"
        if last_section not in self._items:
            last_section = "dashboard"
        self.select_section(last_section)
        self.sidebar.connect("notify::selected-item", self._on_sidebar_selection_changed)
        self.connect("close-request", self._on_close_request)

        # Auto-resolve repo path without ever altering run.conf.
        self._resolve_initial_repo()

    def start_background_services(self) -> None:
        """Called once after window maps: probes host access, loads state, starts timers."""
        threading.Thread(target=self._probe_host_access_worker, daemon=True).start()
        self.refresh_all()
        self.scan_hardware_async()
        self.detect_build_env_async()
        self.detect_gamescope_async()
        self.trigger_update_check(silent_if_ok=True)

        # Live scope poller + 1 Hz GPU telemetry ticker (only active on Benchmarks tab or while benchmarking).
        self._timers.append(
            GLib.timeout_add_seconds(SCOPE_POLL_INTERVAL_SECS, self._on_scope_poll_tick)
        )
        self._timers.append(
            GLib.timeout_add_seconds(1, self._on_bench_telemetry_tick)
        )

    def _on_close_request(self, _win: Gtk.Window) -> bool:
        for src in self._timers:
            GLib.source_remove(src)
        self._timers.clear()
        return False

    def _add_window_actions(self) -> None:
        actions = [
            ("refresh", lambda: self.refresh_all()),
            ("choose-repo", self.prompt_choose_repo),
            ("open-profile-dir", self.open_profile_dir),
            ("check-updates", lambda: self.trigger_update_check(silent_if_ok=False)),
            ("reload-conf", self._reload_run_conf_from_disk),
            ("toggle-play", self._toggle_play_action),
            ("open-benchmarks", lambda: self.select_section("benchmark")),
            ("save-settings", self._save_settings_shortcut),
            ("search-settings", self._search_settings_shortcut),
            ("diagnostic-report", self.create_diagnostic_report),
            ("report-issue", self._open_issue_page),
        ]
        for name, cb in actions:
            act = Gio.SimpleAction(name=name)
            act.connect("activate", lambda _a, _p, fn=cb: fn())
            self.add_action(act)

    def _toggle_play_action(self) -> None:
        if self._is_anything_running():
            self.stop_active()
        elif self._readiness and self._readiness.can_play:
            self.start_game(False)

    def _save_settings_shortcut(self) -> None:
        if self._settings.has_unsaved_changes:
            self._settings.commit_changes()

    def _search_settings_shortcut(self) -> None:
        self.select_section("settings")
        self._settings.focus_search()

    def toast(self, message: str, *, button_label: str = "", action_name: str = "") -> None:
        toast = Adw.Toast(title=message)
        if button_label and action_name:
            toast.set_button_label(button_label)
            toast.set_action_name(action_name)
        self.toast_overlay.add_toast(toast)

    # --- Sidebar Navigation ---

    def select_section(self, section: str) -> None:
        if section not in self._items:
            return
        idx = list(self._items.keys()).index(section)
        self.sidebar.set_selected(idx)
        self._show_section(section)

    @Gtk.Template.Callback()
    def on_sidebar_activated(self, _sidebar: Adw.Sidebar, _index: int) -> None:
        self.split_view.set_show_content(True)

    def _on_sidebar_selection_changed(self, sidebar: Adw.Sidebar, _pspec: object) -> None:
        item = sidebar.get_selected_item()
        section = self._ids.get(item)
        if section:
            self._show_section(section)

    def _show_section(self, section: str) -> None:
        self.content_stack.set_visible_child_name(section)
        self.content_page.set_title(self._section_titles.get(section, "Xmemlauncher"))
        if self._state is not None:
            self._state.set_string("last-section", section)
        if section == "benchmark":
            self._trigger_live_gpu_poll()

    # --- Host Access Probe ---

    def _probe_host_access_worker(self) -> None:
        granted = host.probe_host_access()
        GLib.idle_add(self._apply_host_access_result, granted)

    def _apply_host_access_result(self, granted: bool) -> bool:
        self.host_access_banner.set_revealed(not granted)
        return GLib.SOURCE_REMOVE

    # --- Repo Resolution & Loading ---

    def _resolve_initial_repo(self) -> None:
        if self._cfg.repo_path:
            ok, _ = validate_repo_dir(self._cfg.repo_path)
            if ok:
                self._repo = Path(self._cfg.repo_path).expanduser().resolve()
                return
        cands = detect_repo_candidates()
        if cands:
            self._repo = cands[0]
            self._cfg.repo_path = str(self._repo)
            self._cfg.save()

    def prompt_choose_repo(self) -> None:
        dialogs.choose_folder(
            self,
            title="Select VIctory-xmem Repository Folder",
            initial_path=str(self._repo) if self._repo else str(Path.home()),
            on_selected=self._set_repo_path,
        )

    def _set_repo_path(self, path: Path) -> None:
        if host.is_flatpak_portal_path(path):
            self.toast(
                "Flatpak could not resolve that folder's host path (/run/flatpak/doc/…). "
                "Grant filesystem access in Flatseal or move the repo into your home folder."
            )
            return
        ok, msg = validate_repo_dir(path)
        if not ok:
            self.toast(msg)
            return
        self._repo = path.resolve()
        self._cfg.repo_path = str(self._repo)
        self._cfg.save()
        self.toast(f"Repository set to {self._repo.name}")
        self.refresh_all()
        self.trigger_update_check(silent_if_ok=True)

    def prompt_choose_game_dir(self) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        initial = self._doc.explicit.get("GAME", "") if self._doc else ""
        dialogs.choose_folder(
            self,
            title="Select Game Dump Folder (containing game_scarlett_master.exe)",
            initial_path=initial or str(Path.home()),
            on_selected=self._set_game_dir,
        )

    def _set_game_dir(self, path: Path) -> None:
        if host.is_flatpak_portal_path(path):
            self.toast(
                "Flatpak returned a sandbox-only path (/run/flatpak/doc/…) that run.sh cannot use. "
                "Set GAME=/real/host/path in run.conf or grant folder access in Flatseal."
            )
            return
        if not host.check_game_dir(str(path)):
            self.toast("That folder does not contain game_scarlett_master.exe.")
            return
        resolved = path if host.in_flatpak() and not path.exists() else path.resolve()
        self._save_run_conf_edits({"GAME": str(resolved)})

    def open_profile_dir(self) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        pdir = profile_dir_path(self._repo)
        ok, detail = host.open_directory(pdir, create=True)
        if ok:
            self.toast("Opened saves & profile folder.")
            self.refresh_all()
        else:
            self.toast(detail)

    # --- Refreshing Repository, run.conf, Readiness, and Cache ---

    def refresh_all(self, *, completed_step: str = "") -> None:
        """Reload run.conf (read-only) and scan readiness, version history, branches & cache off the main thread."""
        if self._repo is None:
            self._dashboard.update_repo_and_readiness(None, None, None)
            self._dashboard.update_version_history(None)
            self._dashboard.update_branch_catalog(None)
            self._prepare.update_readiness(None)
            self._cache.update_status(None, None)
            self._benchmark.set_runs([])
            self._sync_benchmark_context()
            return

        repo = self._repo
        self._doc = RunConfDocument.load(repo)
        self._settings.load_document(self._doc)
        self._cache.set_scanning()
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")
        cached_heads = dict(self._remote_branch_heads.get(str(repo), {}))
        doc = self._doc
        gamescope_hdr = bool(self._gamescope.options.enabled and self._gamescope.options.hdr)
        self._settings.set_gamescope_hdr(gamescope_hdr)

        def _worker() -> None:
            expected_id = host.query_expected_source_id(repo)
            if completed_step:
                raw_cache = inspect_cache(repo) if completed_step == "warm" else None
                record_completed_step_stamp(repo, completed_step, cache=raw_cache, doc=doc)
            protected = protected_pipeline_folders_for_checkout(repo)
            preferred = preferred_pipeline_folder_for_doc(repo, doc)
            cache = inspect_cache(
                repo,
                protected_folders=protected,
                preferred_active_folder=preferred,
            )
            game_dir = doc.explicit.get("GAME", "")
            game_dir_ok = host.check_game_dir(game_dir)
            readiness = inspect_readiness(
                repo,
                doc,
                expected_source_id=expected_id,
                cache=cache,
                gamescope_hdr=gamescope_hdr,
                game_dir_valid=game_dir_ok,
            )
            history = host.query_version_history(repo, saved_return_branch=saved_branch)
            catalog = host.query_branch_catalog(
                repo,
                check_remote=False,
                cached_remote_heads=cached_heads or None,
            )
            scopes = host.query_active_scopes()
            GLib.idle_add(self._apply_refresh_results, repo, expected_id, cache, readiness, history, catalog, scopes)

        threading.Thread(target=_worker, name="refresh-status", daemon=True).start()

    def _apply_refresh_results(
        self,
        repo: Path,
        expected_id: str,
        cache: CacheReport,
        readiness: ReadinessReport,
        history: VersionHistoryState,
        catalog: BranchCatalogState,
        scopes: list[str],
    ) -> bool:
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        self._expected_source_id = expected_id
        self._cache_report = cache
        self._readiness = readiness
        self._version_history = history
        self._branch_catalog = catalog
        self._external_scopes = scopes

        # If the user returned to a named branch (here or from a terminal), clear saved rollback origin.
        if history.current_branch and str(repo) in self._cfg.revert_origin_branches:
            self._cfg.revert_origin_branches.pop(str(repo), None)
            self._cfg.save()

        self._dashboard.update_repo_and_readiness(repo, self._doc, readiness)
        self._dashboard.update_version_history(history)
        self._dashboard.update_branch_catalog(catalog)
        self._prepare.update_readiness(readiness)
        if self._doc is not None:
            output, _ = self._doc.effective_value("VICTORY_OUTPUT")
            self._gamescope.set_game_output(output or "")
        self._check_launcher_version(repo)
        self._cache.update_status(readiness.binary, cache)
        self._sync_benchmark_context()
        self._refresh_benchmark_runs_async()
        self._sync_running_ui()
        if self._hw_profile is not None:
            self._rebuild_hardware_plan()

        if self._pending_transition_toast:
            prefix = self._pending_transition_toast
            self._pending_transition_toast = ""
            missing = readiness.missing_prepare_steps
            if missing:
                self.toast(f"{prefix} — needs re-run: {format_step_list(missing)}.")
            else:
                self.toast(f"{prefix} — all setup and build checks are up to date.")
        return GLib.SOURCE_REMOVE

    def _reload_run_conf_from_disk(self) -> None:
        if self._repo is None:
            return
        self._doc = RunConfDocument.load(self._repo)
        self._settings.load_document(self._doc)
        self.toast("Reloaded run.conf from disk (unchanged).")
        self.refresh_all()

    def _save_run_conf_edits(self, edits: dict[str, str | None]) -> None:
        if self._repo is None or self._doc is None:
            return
        if "VICTORY_HW_RT" in edits or "VICTORY_HW_RT_LIFT" in edits:
            snapshot_mode_stamps(self._repo, self._readiness, doc=self._doc)
        try:
            wrote = self._doc.save_changes(edits)
        except OSError as exc:
            self.toast(f"Could not write run.conf: {exc}")
            return
        self._settings.load_document(self._doc)
        self._sync_benchmark_context()
        if wrote:
            hdr_val, _ = self._doc.effective_value("VICTORY_HDR")
            wl_val, _ = self._doc.effective_value("VICTORY_WAYLAND")
            gs_hdr = bool(self._gamescope.options.enabled and self._gamescope.options.hdr)
            wl_on = (wl_val or "").strip().lower() in ("1", "true", "yes", "on")
            if edits.get("VICTORY_HDR") == "1" and not wl_on and not gs_hdr:
                self.toast(
                    "Saved run.conf — tip: enable Native Wayland (VICTORY_WAYLAND=1) or Gamescope --hdr-enabled for HDR10."
                )
            elif "VICTORY_HW_RT" in edits:
                mode_label = "Software RT fallback" if edits.get("VICTORY_HW_RT") == "0" else "Hardware RT"
                self.toast(f"Saved {mode_label} — check Setup & Readiness on Play & Status if shaders/warm are needed.")
            else:
                self.toast("Saved changes to run.conf.")
        else:
            self.toast("run.conf already matched — no changes written.")
        self.refresh_all()

    # --- Build Environment (Host vs Distrobox) ---

    def detect_build_env_async(self) -> None:
        def _worker() -> None:
            containers = host.query_distroboxes()
            native_ok = host.host_has_native_build_tools()
            GLib.idle_add(self._apply_build_env, containers, native_ok)

        threading.Thread(target=_worker, name="detect-distrobox", daemon=True).start()

    def _apply_build_env(self, containers: list[str], native_ok: bool) -> bool:
        self._distroboxes = containers
        selected = self._cfg.distrobox_name
        use_db = self._cfg.use_distrobox_for_build
        if not selected and containers:
            selected = "development" if "development" in containers else containers[0]
            if not native_ok:
                use_db = True
                self._cfg.distrobox_name = selected
                self._cfg.use_distrobox_for_build = True
                self._cfg.save()
        self._prepare.set_distroboxes(containers, selected=selected, use_distrobox=use_db)
        return GLib.SOURCE_REMOVE

    def _on_nix_shell_changed(self, value: str) -> None:
        self._cfg.nix_shell_file = value.strip()
        self._cfg.save()
        self._show_missing_programs()
        self.toast("Nix shell preference saved.")

    def _on_build_env_changed(self, use_distrobox: bool, container_name: str) -> None:
        self._cfg.use_distrobox_for_build = use_distrobox
        self._cfg.distrobox_name = container_name
        self._cfg.save()

    # --- Start / Stop Game & Prepare Workflows ---

    def _is_anything_running(self) -> bool:
        return (self._active_task is not None and self._active_task.is_running) or bool(self._external_scopes)

    def _sync_running_ui(self) -> None:
        task_running = self._active_task is not None and self._active_task.is_running
        any_running = task_running or bool(self._external_scopes)
        label = (
            self._active_task.label
            if task_running and self._active_task is not None
            else ("Game running" if self._external_scopes else "")
        )

        self._dashboard.set_running_state(
            running=any_running,
            label=label,
            active_scopes=self._external_scopes,
        )
        self._prepare.set_running(any_running, label)
        self._cache.set_game_running(any_running)
        self._benchmark.set_running_state(
            any_running=any_running,
            benchmark_running=self._benchmark_active and task_running,
        )

        for cls in ("pill-running", "pill-neutral"):
            self.running_badge.remove_css_class(cls)
        if any_running:
            self.running_badge.set_label(f"Running · {label}" if label else "Running")
            self.running_badge.add_css_class("pill-running")
        else:
            self.running_badge.set_label("Stopped")
            self.running_badge.add_css_class("pill-neutral")

    def _on_scope_poll_tick(self) -> bool:
        def _worker() -> None:
            scopes = host.query_active_scopes()
            GLib.idle_add(self._apply_polled_scopes, scopes)

        threading.Thread(target=_worker, daemon=True).start()
        return GLib.SOURCE_CONTINUE

    def _apply_polled_scopes(self, scopes: list[str]) -> bool:
        if scopes != self._external_scopes:
            just_exited = should_recheck_updates_after_scope_change(self._external_scopes, scopes)
            self._external_scopes = scopes
            self._sync_running_ui()
            if just_exited:
                self.trigger_update_check(silent_if_ok=True)
        return GLib.SOURCE_REMOVE

    def _start_streaming_task(
        self,
        label: str,
        cmd: HostCommand,
        *,
        on_finished: object = None,
        step_id: str = "",
    ) -> None:
        if self._is_anything_running():
            self.toast("A game or build task is already running.")
            return

        if self._cfg.nix_shell_file and step_id:
            cmd = wrap_nix_shell(cmd, self._cfg.nix_shell_file)

        self._active_step_id = step_id
        self._task_install_first = []
        banner = f"\n=== Starting {label} ===\n"
        self._dashboard.append_log(banner)
        self._prepare.append_log(banner)

        def _on_line(line: str) -> None:
            GLib.idle_add(self._append_task_output, line)

        def _on_exit(code: int) -> None:
            GLib.idle_add(self._on_task_exited, label, code, on_finished)

        task = host.StreamingTask(label, cmd, on_line=_on_line, on_exit=_on_exit)
        self._active_task = task
        task.start()
        self._sync_running_ui()

    def _append_task_output(self, line: str) -> bool:
        if "install first:" in line or "does not satisfy requirement)" in line:
            self._task_install_first.append(line)
        self._dashboard.append_log(line)
        self._prepare.append_log(line)
        if self._benchmark_active:
            self._handle_benchmark_output_line(line)
        return GLib.SOURCE_REMOVE

    def _on_task_exited(self, label: str, code: int, on_finished: object) -> bool:
        footer = f"\n=== {label} exited with code {code} ===\n"
        self._dashboard.append_log(footer)
        self._prepare.append_log(footer)
        completed_step = self._active_step_id
        self._active_step_id = ""
        self._active_task = None
        self._sync_running_ui()

        if self._task_install_first:
            self._missing_programs = parse_install_first(self._task_install_first)
            self._outdated_modules = parse_outdated_modules(
                self._task_install_first, self._missing_programs[1]
            )
            self._task_install_first = []
            self._show_missing_programs()
            if code != 0:
                self.select_section("prepare")
                self.toast("Setup dependencies need installation or updates — see Setup Dependencies.")
                self._queued_steps.clear()
                self.refresh_all()
                return GLib.SOURCE_REMOVE
        elif code == 0 and "Setup" in label:
            self._missing_programs = ([], [])
            self._outdated_modules = {}
            self._show_missing_programs()

        if callable(on_finished):
            on_finished(code)
            return GLib.SOURCE_REMOVE

        if code == 0:
            self.toast(f"{label} finished cleanly.")
            if self._queued_steps:
                next_step = self._queued_steps.pop(0)
                if completed_step and self._repo is not None:
                    repo = self._repo
                    doc = self._doc

                    def _stamp_then_next() -> None:
                        raw_cache = inspect_cache(repo) if completed_step == "warm" else None
                        record_completed_step_stamp(repo, completed_step, cache=raw_cache, doc=doc)
                        GLib.idle_add(self._run_prepare_step_idle, next_step)

                    threading.Thread(target=_stamp_then_next, daemon=True).start()
                    return GLib.SOURCE_REMOVE
                self._run_prepare_step(next_step)
                return GLib.SOURCE_REMOVE
            self.refresh_all(completed_step=completed_step)
            self.trigger_update_check(silent_if_ok=True)
            return GLib.SOURCE_REMOVE
        else:
            self._queued_steps.clear()
            hint = (
                f"{label} exited with code 53 (missing Windows DLL / outdated Proton) — see log."
                if code == 53
                else f"{label} exited with code {code} — see log."
            )
            self.toast(hint, button_label="Create Report", action_name="win.diagnostic-report")
        self.refresh_all()
        self.trigger_update_check(silent_if_ok=True)
        return GLib.SOURCE_REMOVE

    def start_game(self, run_stale: bool = False) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        wrapper: list[str] = []
        label = "VIctory Play"
        opts = self._gamescope.options
        if opts.enabled:
            if self._gamescope_installed is False and not self._cfg.nix_shell_file:
                self.toast("Gamescope is not installed. Install it, or turn it off on the Gamescope page.")
                return
            wrapper = self._gamescope_argv()
            label = "VIctory Play (gamescope)"
        cmd = run_script_command(self._repo, "play", run_stale=run_stale, wrapper=wrapper)
        self._start_streaming_task(label, wrap_nix_shell(cmd, self._cfg.nix_shell_file))

    def _gamescope_argv(self) -> list[str]:
        output = ""
        if self._doc is not None:
            output, _ = self._doc.effective_value("VICTORY_OUTPUT")
        return build_gamescope_argv(self._gamescope.options, game_output=output or "")

    # --- Benchmarks & Live GPU Telemetry ---

    def _sync_benchmark_context(self) -> None:
        can_play = bool(self._readiness is not None and self._readiness.can_play)
        gs_enabled = bool(self._gamescope.options.enabled)
        gs_wrapper = tuple(self._gamescope_argv()) if gs_enabled else ()
        self._benchmark.update_context(
            self._repo,
            self._doc,
            can_play=can_play,
            gamescope_enabled=gs_enabled,
            gamescope_wrapper=gs_wrapper,
        )

    def _on_benchmark_config_changed(self, cfg: BenchmarkConfig) -> None:
        self._cfg.benchmark = cfg.to_mapping()
        self._cfg.save()

    def _open_host_path(self, path: Path) -> None:
        ok, detail = host.open_path(path)
        if not ok:
            self.toast(detail)

    def _refresh_benchmark_runs_async(
        self,
        *,
        select_run_id: str = "",
        notify: bool = False,
    ) -> None:
        repo = self._repo
        if repo is None:
            self._benchmark.set_runs([])
            return

        def _worker() -> None:
            runs = discover_benchmark_runs(repo)
            GLib.idle_add(self._apply_benchmark_runs, repo, runs, select_run_id, notify)

        threading.Thread(target=_worker, name="scan-benchmarks", daemon=True).start()

    def _apply_benchmark_runs(
        self,
        repo: Path,
        runs: list[BenchmarkRun],
        select_run_id: str,
        notify: bool,
    ) -> bool:
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        chosen = select_run_id or self._pending_bench_select_id
        if chosen and any(r.run_id == chosen for r in runs):
            self._pending_bench_select_id = ""
        self._benchmark.set_runs(runs, select_run_id=chosen)
        if notify:
            self.toast(f"Loaded {len(runs)} benchmark run(s).")
        return GLib.SOURCE_REMOVE

    def _on_bench_telemetry_tick(self) -> bool:
        visible = self.content_stack.get_visible_child_name() == "benchmark"
        if visible or self._benchmark_active:
            self._trigger_live_gpu_poll()
        return GLib.SOURCE_CONTINUE

    def _trigger_live_gpu_poll(self) -> None:
        if self._bench_gpu_poll_busy:
            return
        self._bench_gpu_poll_busy = True
        active = self._benchmark_active
        start_mono = self._bench_start_mono

        def _worker() -> None:
            if not self._bench_drm_probed:
                self._bench_drm_device = find_primary_drm_device()
                self._bench_drm_probed = True
            elapsed = max(0.0, time.monotonic() - start_mono) if active else 0.0
            sample = read_live_gpu_sample(self._bench_drm_device, elapsed_s=elapsed)
            GLib.idle_add(self._apply_live_gpu_sample, sample)

        threading.Thread(target=_worker, name="gpu-telemetry", daemon=True).start()

    def _apply_live_gpu_sample(self, sample: GpuSample | None) -> bool:
        self._bench_gpu_poll_busy = False
        if sample is not None:
            self._benchmark.push_live_gpu_sample(sample)
            if self._benchmark_active:
                self._bench_live_gpus.append(sample)
                elapsed = max(0.0, time.monotonic() - self._bench_start_mono)
                self._benchmark.update_live_progress(elapsed_s=elapsed)
        return GLib.SOURCE_REMOVE

    def start_benchmark(self, cfg: BenchmarkConfig) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        if self._is_anything_running():
            self.toast("A game or build task is already running.")
            return

        wrapper: list[str] = []
        if cfg.use_gamescope:
            if not self._gamescope.options.enabled:
                self.toast("Enable Gamescope on the Gamescope page before wrapping benchmarks.")
                return
            if self._gamescope_installed is False and not self._cfg.nix_shell_file:
                self.toast("Gamescope is not installed. Disable the Gamescope benchmark option.")
                return
            wrapper = self._gamescope_argv()

        self._cfg.benchmark = cfg.to_mapping()
        self._cfg.save()

        cmd = build_benchmark_command(self._repo, cfg, wrapper=wrapper)
        cmd = wrap_nix_shell(cmd, self._cfg.nix_shell_file)
        rt_tag = "RT" if cfg.ray_tracing else "No-RT"
        label = f"Benchmark · {cfg.profile.label} ({rt_tag}, {cfg.minutes} min)"

        self._benchmark_active = True
        self._bench_start_mono = time.monotonic()
        self._bench_route_origin_epoch = None
        self._bench_skip_s = 30.0 if cfg.route == "downtown" else 0.0
        self._bench_run_dir = None
        self._bench_live_frames = []
        self._bench_live_gpus = []
        self._benchmark.begin_live_benchmark(cfg)
        self._start_streaming_task(label, cmd, on_finished=self._on_benchmark_finished)

    def _handle_benchmark_output_line(self, line: str) -> None:
        if self._bench_run_dir is None:
            found_dir = parse_bench_dir_line(line)
            if found_dir is not None:
                if not found_dir.is_absolute() and self._repo is not None:
                    found_dir = self._repo / found_dir
                self._bench_run_dir = found_dir

        phase = parse_bench_phase(line)
        if phase and "Running benchmark route" in phase and self._bench_route_origin_epoch is None:
            self._bench_route_origin_epoch = time.time()
            self._bench_start_mono = time.monotonic()
            self._bench_live_gpus.clear()

        parsed_frame = parse_stats_frame_line(line, origin_epoch=self._bench_route_origin_epoch)
        frame_sample: FrameSample | None = None
        elapsed_s: float | None = None
        if parsed_frame is not None:
            ep, raw_sample = parsed_frame
            # Skip pre-world loading/menu frames (high FPS, tiny draw counts).
            if not (raw_sample.draws < 100.0 and raw_sample.fps > 200.0):
                if self._bench_route_origin_epoch is None:
                    self._bench_route_origin_epoch = ep if ep is not None else time.time()
                    self._bench_start_mono = time.monotonic()
                    self._bench_live_gpus.clear()
                    elapsed_s = 0.0
                elif ep is not None:
                    elapsed_s = max(0.0, ep - self._bench_route_origin_epoch)
                else:
                    elapsed_s = max(0.0, time.monotonic() - self._bench_start_mono)
                frame_sample = FrameSample(
                    elapsed_s=elapsed_s,
                    fps=raw_sample.fps,
                    frame_ms=raw_sample.frame_ms,
                    preparing_ms=raw_sample.preparing_ms,
                    gpu_wait_ms=raw_sample.gpu_wait_ms,
                    copy_ms=raw_sample.copy_ms,
                    draws=raw_sample.draws,
                    dropped=raw_sample.dropped,
                    in_window=(elapsed_s >= self._bench_skip_s),
                )
                self._bench_live_frames.append(frame_sample)

        self._benchmark.update_live_progress(
            phase=phase,
            elapsed_s=elapsed_s,
            frame_sample=frame_sample,
            log_line=line,
        )

    def _on_benchmark_finished(self, code: int) -> None:
        self._benchmark_active = False
        run_dir = self._bench_run_dir
        frames = list(self._bench_live_frames)
        gpus = list(self._bench_live_gpus)
        self._bench_run_dir = None
        self._bench_live_frames.clear()
        self._bench_live_gpus.clear()
        self._sync_running_ui()

        def _persist_and_reload() -> None:
            select_id = ""
            if run_dir is not None and run_dir.is_dir():
                select_id = run_dir.name
                if frames or gpus:
                    try:
                        save_launcher_telemetry(run_dir, frames, gpus)
                    except OSError:
                        log.debug("Could not persist launcher_telemetry.json", exc_info=True)
            GLib.idle_add(self._after_benchmark_persisted, code, select_id)

        threading.Thread(target=_persist_and_reload, name="save-bench-telemetry", daemon=True).start()

    def _after_benchmark_persisted(self, code: int, select_id: str) -> bool:
        if code == 0:
            self.toast("Benchmark finished — graphs and telemetry updated.")
        else:
            self.toast(f"Benchmark stopped (exit code {code}).")
        if select_id:
            self._pending_bench_select_id = select_id
        self.refresh_all()
        return GLib.SOURCE_REMOVE

    # --- Gamescope ---

    def detect_gamescope_async(self) -> None:
        def _worker() -> None:
            installed, version = host.query_gamescope()
            os_text, immutable = host.query_host_os()
            GLib.idle_add(self._apply_gamescope_detection, installed, version, os_text, immutable)

        threading.Thread(target=_worker, name="detect-gamescope", daemon=True).start()

    def _apply_gamescope_detection(self, installed: bool, version: str, os_text: str, immutable: bool) -> bool:
        self._gamescope_installed = installed
        self._host_os_text = os_text
        self._host_immutable = is_immutable_os(os_text, immutable)
        self._gamescope.set_availability(installed, version)
        return GLib.SOURCE_REMOVE

    def _on_gamescope_changed(self, opts: GamescopeOptions) -> None:
        prev_hdr = bool(self._cfg.gamescope.get("enabled") and self._cfg.gamescope.get("hdr"))
        curr_hdr = bool(opts.enabled and opts.hdr)
        self._cfg.gamescope = opts.to_mapping()
        self._cfg.save()
        self._settings.set_gamescope_hdr(curr_hdr)
        self._sync_benchmark_context()
        if prev_hdr != curr_hdr and self._repo is not None:
            self.refresh_all()

    def stop_active(self) -> None:
        """Stop active game/warm via `systemctl --user stop um-*.scope` + child terminate fallback."""
        self._queued_steps.clear()
        task = self._active_task

        def _worker() -> None:
            scopes = host.query_active_scopes()
            msg = "Stopping active task…"
            if scopes:
                ok, stop_msg = host.stop_active_scopes(scopes)
                msg = stop_msg if ok else f"Stop warning: {stop_msg}"
            if task is not None:
                task.terminate()
            GLib.idle_add(self._after_stop_requested, msg)

        threading.Thread(target=_worker, name="stop-game", daemon=True).start()

    def _after_stop_requested(self, msg: str) -> bool:
        self.toast(msg)
        self._dashboard.append_log(f"[launcher] {msg}\n")
        return GLib.SOURCE_REMOVE

    def _recheck_setup_status(self) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        self._pending_transition_toast = "Setup check complete"
        self.refresh_all()

    def _handle_quick_step(self, step_id: str) -> None:
        if step_id == "game":
            self.prompt_choose_game_dir()
            return
        if step_id == "enable_wayland_for_hdr":
            self._enable_wayland_for_hdr()
            return
        self._run_prepare_step(step_id)

    def _enable_wayland_for_hdr(self) -> None:
        if self._doc is None:
            return
        try:
            self._doc.save_changes({"VICTORY_WAYLAND": "1"})
            self._settings.load_document(self._doc)
        except OSError as exc:
            self.toast(f"Could not write run.conf: {exc}")
            return
        self.toast("Enabled Native Wayland (VICTORY_WAYLAND=1) for HDR10 output.")
        self.refresh_all()

    def _run_all_missing_steps(self) -> None:
        if self._readiness is None:
            return
        steps = list(self._readiness.missing_prepare_steps)
        if not steps:
            self.toast("Nothing missing — ready to play!")
            return
        first = steps.pop(0)
        self._queued_steps = steps
        self._run_prepare_step(first)

    def _run_prepare_step_idle(self, step_id: str) -> bool:
        self._run_prepare_step(step_id)
        return GLib.SOURCE_REMOVE

    def _run_prepare_step(self, step_id: str) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        use_db = self._cfg.use_distrobox_for_build and not self._cfg.nix_shell_file
        db_name = self._cfg.distrobox_name

        if step_id == "setup":
            cmd = setup_script_command(self._repo, (), distrobox_name=db_name, use_distrobox=use_db)
            self._start_streaming_task("Full Setup (./setup.sh)", cmd, step_id="setup")
        elif step_id in ("sdk", "dlls", "fsr4", "xess", "mesa", "vkd3d", "prefix"):
            cmd = setup_script_command(self._repo, [step_id], distrobox_name=db_name, use_distrobox=use_db)
            self._start_streaming_task(f"Setup {step_id}", cmd, step_id=step_id)
        elif step_id == "build":
            cmd = build_script_command(self._repo, distrobox_name=db_name, use_distrobox=use_db)
            self._start_streaming_task("Build VIctory", cmd, step_id="build")
        elif step_id == "shaders":
            cmd = run_script_command(self._repo, "shaders")
            self._start_streaming_task("Translate Shaders", cmd, step_id="shaders")
        elif step_id == "warm":
            cmd = run_script_command(self._repo, "warm")
            self._start_streaming_task("Warm Pipelines", cmd, step_id="warm")

    def _load_latest_play_log(self) -> None:
        if self._repo is None:
            return
        last_log = self._repo / "local" / "run" / "last.log"
        if not last_log.is_file():
            self.toast("No local/run/last.log found yet.")
            return
        try:
            with last_log.open("rb") as fh:
                fh.seek(0, 2)
                size = fh.tell()
                start = max(0, size - 65536)
                fh.seek(start)
                tail = fh.read().decode("utf-8", errors="replace")
            header = f"--- Tail of {last_log.resolve()} ---\n"
            self._dashboard.set_log_text(header + tail)
        except OSError as exc:
            self.toast(f"Could not read last.log: {exc}")

    # --- Cache Pruning ---

    def _prompt_prune_caches(self) -> None:
        if self._repo is None or self._cache_report is None:
            return
        if self._is_anything_running():
            self.toast("Stop the running game or warm job before pruning caches.")
            return
        prunable = self._cache_report.prunable_folders
        if not prunable:
            self.toast("No old pipeline cache folders to prune.")
            return
        dialogs.show_prune_confirmation_dialog(
            self,
            prunable=prunable,
            active=self._cache_report.active_folder,
            on_confirm=self._execute_prune_caches,
        )

    def _execute_prune_caches(self) -> None:
        if self._repo is None:
            return
        repo = self._repo
        doc = self._doc
        running = self._is_anything_running()

        def _worker() -> None:
            protected = protected_pipeline_folders_for_checkout(repo)
            preferred = preferred_pipeline_folder_for_doc(repo, doc)
            res = prune_old_pipeline_caches(
                repo,
                game_running=running,
                protected_folders=protected,
                preferred_active_folder=preferred,
            )
            GLib.idle_add(self._after_prune_done, res)

        threading.Thread(target=_worker, name="prune-caches", daemon=True).start()

    def _after_prune_done(self, res: object) -> bool:
        from victory_launcher.core.cache_status import PruneResult

        assert isinstance(res, PruneResult)
        if res.removed:
            self.toast(f"Removed {len(res.removed)} old cache folder(s), freed {format_bytes(res.freed_bytes)}.")
        elif res.skipped:
            self.toast(res.skipped[0][1])
        self.refresh_all()
        return GLib.SOURCE_REMOVE

    # --- Hardware Detection & Opt-In Recommendations ---

    def scan_hardware_async(self) -> None:
        fallback_res = self._detect_gdk_resolution()

        def _worker() -> None:
            profile = host.detect_host_hardware(fallback_resolution=fallback_res)
            GLib.idle_add(self._apply_hardware_profile, profile)

        threading.Thread(target=_worker, name="scan-hardware", daemon=True).start()

    def _detect_gdk_resolution(self) -> str:
        display = Gdk.Display.get_default()
        if display is None:
            return ""
        monitors = display.get_monitors()
        if monitors.get_n_items() <= 0:
            return ""
        mon = monitors.get_item(0)
        if mon is None:
            return ""
        geo = mon.get_geometry()
        scale = mon.get_scale_factor() or 1
        return f"{geo.width * scale}x{geo.height * scale}"

    def _apply_hardware_profile(self, profile: HardwareProfile) -> bool:
        self._hw_profile = profile
        self._benchmark.update_hardware(profile)
        self._rebuild_hardware_plan()
        return GLib.SOURCE_REMOVE

    def _rebuild_hardware_plan(self) -> None:
        if self._hw_profile is None:
            return
        self._hw_plan = generate_recommendations(self._hw_profile, self._doc)
        has_existing_run_conf = bool(
            self._doc is not None and self._doc.exists and bool(self._doc.explicit)
        )
        decision = evaluate_hardware_prompt(
            self._hw_plan,
            has_repo=self._repo is not None,
            declined_signature=self._cfg.declined_hardware_signature,
            declined_revision=self._cfg.declined_recommendation_revision,
            acknowledged_low_vram_revision=self._cfg.acknowledged_low_vram_notice_revision,
            previous_launcher_version=self._previous_launcher_version,
            current_launcher_version=config.VERSION,
            had_existing_config=self._had_existing_config,
            has_existing_run_conf=has_existing_run_conf,
        )
        self._hw_prompt = decision
        self._hardware.update_plan(
            self._hw_plan,
            self._settings.display_settings,
            declined=decision.is_declined,
        )
        if decision.show_banner:
            self.hardware_banner.set_title(decision.banner_title)
            self.hardware_banner.set_button_label(decision.banner_button_label)
        self.hardware_banner.set_revealed(decision.show_banner)

        cfg_dirty = False
        if self._cfg.last_launcher_version != config.VERSION:
            self._cfg.last_launcher_version = config.VERSION
            cfg_dirty = True

        if (
            self._repo is not None
            and decision.is_compact_vram
            and not self._hw_plan.actionable_changes
            and self._cfg.acknowledged_low_vram_notice_revision < RECOMMENDATION_REVISION
        ):
            self._cfg.acknowledged_low_vram_notice_revision = RECOMMENDATION_REVISION
            cfg_dirty = True

        if decision.auto_prompt_dialog and not self._low_vram_dialog_shown:
            self._low_vram_dialog_shown = True
            self._cfg.acknowledged_low_vram_notice_revision = RECOMMENDATION_REVISION
            cfg_dirty = True
            self._cfg.save()
            cfg_dirty = False
            self._open_hardware_recommendations_dialog()

        if cfg_dirty:
            self._cfg.save()

    def _open_hardware_recommendations_dialog(self) -> None:
        if self._hw_plan is None:
            return
        decision = self._hw_prompt
        dialogs.show_hardware_recommendations_dialog(
            self,
            plan=self._hw_plan,
            display_settings=self._settings.display_settings,
            on_apply=self._apply_hardware_recommendations,
            on_decline=self._decline_hardware_recommendations,
            heading=decision.dialog_heading if decision else "",
            intro_override=decision.dialog_intro if decision else "",
            apply_label=decision.dialog_apply_label if decision else "",
        )

    @Gtk.Template.Callback()
    def on_hardware_banner_clicked(self, _banner: Adw.Banner) -> None:
        self._open_hardware_recommendations_dialog()

    def _apply_hardware_recommendations(self, edits: dict[str, str]) -> None:
        if self._cfg.acknowledged_low_vram_notice_revision < RECOMMENDATION_REVISION:
            self._cfg.acknowledged_low_vram_notice_revision = RECOMMENDATION_REVISION
            self._cfg.last_launcher_version = config.VERSION
            self._cfg.save()
        self._save_run_conf_edits(dict(edits))
        self.hardware_banner.set_revealed(False)

    def _decline_hardware_recommendations(self) -> None:
        if self._hw_profile is not None:
            self._cfg.declined_hardware_signature = self._hw_profile.signature
            self._cfg.declined_recommendation_revision = RECOMMENDATION_REVISION
            self._cfg.acknowledged_low_vram_notice_revision = RECOMMENDATION_REVISION
            self._cfg.last_launcher_version = config.VERSION
            self._cfg.save()
        self.hardware_banner.set_revealed(False)
        self._rebuild_hardware_plan()
        self.toast("Kept your current run.conf settings untouched.")

    # --- Startup, Post-Session & On-Demand Repository Update Checker ---

    def trigger_update_check(self, *, silent_if_ok: bool = False) -> None:
        if self._repo is None:
            return
        if not silent_if_ok:
            self._update_check_notify = True
        if self._update_check_in_flight:
            return
        self._update_check_in_flight = True
        repo = self._repo
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")

        def _worker() -> None:
            status = host.check_repo_updates(repo, saved_return_branch=saved_branch)
            catalog = host.query_branch_catalog(repo, check_remote=True)
            GLib.idle_add(self._apply_update_status, repo, status, catalog)

        threading.Thread(target=_worker, name="check-updates", daemon=True).start()

    def _apply_update_status(
        self,
        repo: Path,
        status: UpdateStatus,
        catalog: BranchCatalogState,
    ) -> bool:
        self._update_check_in_flight = False
        notify_if_ok = self._update_check_notify
        self._update_check_notify = False
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        self._update_status = status
        self._branch_catalog = catalog
        if catalog.remote_checked:
            self._remote_branch_heads[str(repo)] = {
                ch.branch: ch.remote_sha for ch in catalog.channels if ch.remote_sha
            }
        self._dashboard.update_version_status(status)
        self._dashboard.update_branch_catalog(catalog)
        if status.state is UpdateState.UPDATE_AVAILABLE:
            self.update_banner.set_title(status.message)
            self.update_banner.set_revealed(True)
        else:
            self.update_banner.set_revealed(False)
            if notify_if_ok:
                self.toast(status.message)
        return GLib.SOURCE_REMOVE

    # --- Release Branch / Channel Switcher ---

    def _prompt_switch_branch(self, branch: str) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        if self._is_anything_running():
            self.toast("Stop the running game or build task before switching branches.")
            return
        repo = self._repo
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")

        def _worker() -> None:
            clean, reason = host.check_clean_for_pull(repo)
            history = host.query_version_history(repo, saved_return_branch=saved_branch)
            catalog = host.query_branch_catalog(repo, check_remote=True)
            target = catalog.channel_for(branch)
            predicted: list[str] = []
            if target is not None:
                if target.remote and host.remote_tracking_ref_exists(repo, target.remote, target.branch):
                    predicted = host.preview_checkout_impact(repo, f"refs/remotes/{target.remote}/{target.branch}")
                elif host.local_branch_exists(repo, target.branch):
                    predicted = host.preview_checkout_impact(repo, f"refs/heads/{target.branch}")
            GLib.idle_add(self._present_switch_branch_dialog, repo, clean, reason, history, catalog, branch, predicted)

        threading.Thread(target=_worker, name="check-switch-branch", daemon=True).start()

    def _present_switch_branch_dialog(
        self,
        repo: Path,
        clean: bool,
        reason: str,
        history: VersionHistoryState,
        catalog: BranchCatalogState,
        branch: str,
        predicted: list[str],
    ) -> bool:
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        self._version_history = history
        self._branch_catalog = catalog
        if catalog.remote_checked:
            self._remote_branch_heads[str(repo)] = {
                ch.branch: ch.remote_sha for ch in catalog.channels if ch.remote_sha
            }
        self._dashboard.update_version_history(history)
        self._dashboard.update_branch_catalog(catalog)

        if not clean:
            self.toast(reason or "Working tree has modified tracked files.")
            return GLib.SOURCE_REMOVE
        target = catalog.channel_for(branch)
        if target is None:
            self.toast(f"Branch '{branch}' is not available on this repository.")
            return GLib.SOURCE_REMOVE
        if not history.is_detached and history.current_branch == target.branch:
            self.toast(f"Already on {target.title} ({target.branch}).")
            return GLib.SOURCE_REMOVE

        dialogs.show_switch_branch_dialog(
            self,
            current_label=history.summary_text,
            target=target,
            predicted_steps=predicted,
            will_fetch=bool(target.available_on_remote and target.remote),
            on_confirm=lambda: self._execute_switch_branch(repo, target),
        )
        return GLib.SOURCE_REMOVE

    def _execute_switch_branch(self, repo: Path, target: BranchChannel) -> None:
        if self._repo != repo:
            return

        def _finish(code: int, err_detail: str = "") -> None:
            if code == 0:
                self._cfg.revert_origin_branches.pop(str(repo), None)
                self._cfg.save()
                self._pending_transition_toast = f"Switched to {target.title} ({target.branch})"
                self.refresh_all()
                self.trigger_update_check(silent_if_ok=True)
            else:
                self.toast(err_detail or f"Switching to {target.branch} exited with code {code} — see log.")
                self.refresh_all()

        def _maybe_ff_after_checkout() -> None:
            def _ff_worker() -> None:
                can_ff = False
                if target.remote and host.remote_tracking_ref_exists(repo, target.remote, target.branch):
                    try:
                        host.run_sync(set_upstream_command(repo, target.remote, target.branch), timeout=5.0)
                    except ValueError:
                        pass
                    can_ff = host.can_fast_forward_to_ref(repo, f"refs/remotes/{target.remote}/{target.branch}")
                GLib.idle_add(_run_ff_if_needed, can_ff)

            def _run_ff_if_needed(can_ff: bool) -> bool:
                if not can_ff or not target.remote:
                    _finish(0)
                    return GLib.SOURCE_REMOVE
                try:
                    ff_cmd = ff_merge_remote_branch_command(repo, target.remote, target.branch)
                except ValueError as exc:
                    _finish(1, str(exc))
                    return GLib.SOURCE_REMOVE
                self._start_streaming_task(
                    f"Fast-Forward {target.branch}",
                    ff_cmd,
                    on_finished=lambda c: _finish(c, f"git merge --ff-only exited with code {c} — see log."),
                )
                return GLib.SOURCE_REMOVE

            threading.Thread(target=_ff_worker, name="branch-ff-check", daemon=True).start()

        def _checkout_after_fetch() -> None:
            def _prep_worker() -> None:
                if target.remote:
                    host.ensure_remote_branch_refspec(repo, target.remote, target.branch)
                has_local = host.local_branch_exists(repo, target.branch)
                has_remote = bool(target.remote and host.remote_tracking_ref_exists(repo, target.remote, target.branch))
                ref = f"refs/remotes/{target.remote}/{target.branch}" if has_remote else f"refs/heads/{target.branch}"
                predicted = host.preview_checkout_impact(repo, ref)
                snapshot_stamps_before_checkout(repo, self._readiness, predicted_steps=predicted, doc=self._doc)
                GLib.idle_add(_start_checkout, has_local, has_remote)

            def _start_checkout(has_local: bool, has_remote: bool) -> bool:
                try:
                    if has_local:
                        cmd = return_to_branch_command(repo, target.branch)
                        after = lambda c: _maybe_ff_after_checkout() if c == 0 else _finish(
                            c, f"git checkout {target.branch} exited with code {c} — see log."
                        )
                    elif has_remote and target.remote:
                        cmd = checkout_new_tracking_branch_command(repo, target.remote, target.branch)
                        after = lambda c: _finish(
                            c, f"git checkout -b {target.branch} exited with code {c} — see log."
                        )
                    else:
                        _finish(1, f"Branch '{target.branch}' was not found locally or on {target.remote or 'remote'}.")
                        return GLib.SOURCE_REMOVE
                except ValueError as exc:
                    _finish(1, str(exc))
                    return GLib.SOURCE_REMOVE

                self._start_streaming_task(
                    f"Switch to {target.branch}",
                    cmd,
                    on_finished=after,
                )
                return GLib.SOURCE_REMOVE

            threading.Thread(target=_prep_worker, name="branch-checkout-prep", daemon=True).start()

        if target.available_on_remote and target.remote:
            try:
                fetch_cmd = fetch_branch_command(repo, target.remote, target.branch)
            except ValueError as exc:
                self.toast(str(exc))
                return

            def _after_fetch(code: int) -> None:
                if code == 0:
                    _checkout_after_fetch()
                else:
                    _finish(code, f"Could not fetch {target.remote}/{target.branch} (exit {code}) — see log.")

            self._start_streaming_task(
                f"Fetch {target.remote}/{target.branch}",
                fetch_cmd,
                on_finished=_after_fetch,
            )
        else:
            _checkout_after_fetch()

    @Gtk.Template.Callback()
    def on_update_banner_clicked(self, _banner: Adw.Banner) -> None:
        self._open_update_dialog()

    def _open_update_dialog(self) -> None:
        if self._update_status is None:
            return
        dialogs.show_update_details_dialog(
            self,
            status=self._update_status,
            on_pull_and_check=self._safe_git_pull,
        )

    # --- Repeatable One-Commit Version Rollback ---

    def _prompt_revert_commit(self) -> None:
        if self._repo is None:
            self.toast("Select your VIctory-xmem repository first.")
            return
        if self._is_anything_running():
            self.toast("Stop the running game or build task before changing versions.")
            return
        repo = self._repo
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")

        def _worker() -> None:
            history = host.query_version_history(repo, saved_return_branch=saved_branch)
            predicted = host.preview_checkout_impact(repo, "HEAD~1") if history.can_revert else []
            GLib.idle_add(self._present_revert_dialog, repo, history, predicted)

        threading.Thread(target=_worker, name="check-revert", daemon=True).start()

    def _present_revert_dialog(
        self,
        repo: Path,
        history: VersionHistoryState,
        predicted: list[str],
    ) -> bool:
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        self._version_history = history
        self._dashboard.update_version_history(history)
        if not history.can_revert:
            self.toast(history.revert_unavailable_reason or "Cannot revert any further.")
            return GLib.SOURCE_REMOVE
        if history.dirty_tracked:
            self.toast(history.dirty_reason or "Working tree has modified tracked files.")
            return GLib.SOURCE_REMOVE
        dialogs.show_revert_confirmation_dialog(
            self,
            history=history,
            predicted_steps=predicted,
            on_confirm=lambda: self._execute_revert_commit(repo, history, predicted),
        )
        return GLib.SOURCE_REMOVE

    def _execute_revert_commit(
        self,
        repo: Path,
        history: VersionHistoryState,
        predicted: list[str],
    ) -> None:
        if self._repo != repo or history.parent is None:
            return
        if history.current_branch:
            self._cfg.revert_origin_branches[str(repo)] = history.current_branch
            self._cfg.save()
        snapshot_stamps_before_checkout(repo, self._readiness, predicted_steps=predicted, doc=self._doc)
        target_short = history.parent.short_sha

        def _after_revert(code: int) -> None:
            if code == 0:
                self._pending_transition_toast = f"Reverted to {target_short}"
                self.refresh_all()
                self.trigger_update_check(silent_if_ok=True)
            else:
                self.toast(f"git checkout HEAD~1 exited with code {code} — see log.")
                self.refresh_all()

        self._start_streaming_task(
            f"Revert 1 Commit ({target_short})",
            revert_one_commit_command(repo),
            on_finished=_after_revert,
        )

    def _prompt_return_to_branch(self) -> None:
        if self._repo is None:
            return
        if self._is_anything_running():
            self.toast("Stop the running game or build task before switching branches.")
            return
        repo = self._repo
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")

        def _worker() -> None:
            history = host.query_version_history(repo, saved_return_branch=saved_branch)
            predicted = (
                host.preview_checkout_impact(repo, f"refs/heads/{history.return_branch}")
                if history.can_return_to_branch
                else []
            )
            GLib.idle_add(self._present_return_dialog, repo, history, predicted)

        threading.Thread(target=_worker, name="check-return-branch", daemon=True).start()

    def _present_return_dialog(
        self,
        repo: Path,
        history: VersionHistoryState,
        predicted: list[str],
    ) -> bool:
        if self._repo != repo:
            return GLib.SOURCE_REMOVE
        self._version_history = history
        self._dashboard.update_version_history(history)
        if not history.can_return_to_branch:
            self.toast("Already on a branch (or no return branch recorded).")
            return GLib.SOURCE_REMOVE
        if history.dirty_tracked:
            self.toast(history.dirty_reason or "Working tree has modified tracked files.")
            return GLib.SOURCE_REMOVE
        dialogs.show_return_to_branch_dialog(
            self,
            history=history,
            predicted_steps=predicted,
            on_confirm=lambda: self._execute_return_to_branch(repo, history.return_branch, predicted),
        )
        return GLib.SOURCE_REMOVE

    def _execute_return_to_branch(self, repo: Path, branch: str, predicted: list[str]) -> None:
        if self._repo != repo:
            return
        try:
            cmd = return_to_branch_command(repo, branch)
        except ValueError as exc:
            self.toast(str(exc))
            return
        snapshot_stamps_before_checkout(repo, self._readiness, predicted_steps=predicted, doc=self._doc)

        def _after_return(code: int) -> None:
            if code == 0:
                self._cfg.revert_origin_branches.pop(str(repo), None)
                self._cfg.save()
                self._pending_transition_toast = f"Returned to {branch}"
                self.refresh_all()
                self.trigger_update_check(silent_if_ok=True)
            else:
                self.toast(f"git checkout {branch} exited with code {code} — see log.")
                self.refresh_all()

        self._start_streaming_task(
            f"Return to {branch}",
            cmd,
            on_finished=_after_return,
        )

    def _safe_git_pull(self) -> None:
        if self._repo is None:
            return
        repo = self._repo
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "")

        def _check_worker() -> None:
            clean, reason = host.check_clean_for_pull(repo)
            history = host.query_version_history(repo, saved_return_branch=saved_branch)
            GLib.idle_add(self._start_git_pull_if_clean, repo, clean, reason, history)

        threading.Thread(target=_check_worker, name="check-pull-clean", daemon=True).start()

    def _start_git_pull_if_clean(
        self,
        repo: Path,
        clean: bool,
        reason: str,
        history: VersionHistoryState,
    ) -> bool:
        if not clean:
            self.toast(reason)
            return GLib.SOURCE_REMOVE

        snapshot_stamps_before_checkout(repo, self._readiness, doc=self._doc)

        def _run_pull() -> None:
            def _after_pull(code: int) -> None:
                if code == 0:
                    self._pending_transition_toast = "Pulled latest commits safely (run.conf preserved)"
                    self.refresh_all()
                    self.trigger_update_check(silent_if_ok=True)
                else:
                    self.toast(f"git pull --ff-only exited with code {code} — see log.")
                    self.refresh_all()

            self._start_streaming_task(
                "Git Pull (--ff-only)",
                git_command(repo, "pull", "--ff-only"),
                on_finished=_after_pull,
            )

        if history.can_return_to_branch:
            branch = history.return_branch
            try:
                checkout_cmd = return_to_branch_command(repo, branch)
            except ValueError as exc:
                self.toast(str(exc))
                return GLib.SOURCE_REMOVE

            def _after_checkout(code: int) -> None:
                if code == 0:
                    self._cfg.revert_origin_branches.pop(str(repo), None)
                    self._cfg.save()
                    _run_pull()
                else:
                    self.toast(f"git checkout {branch} exited with code {code} — see log.")
                    self.refresh_all()

            self._start_streaming_task(
                f"Return to {branch}",
                checkout_cmd,
                on_finished=_after_checkout,
            )
        else:
            _run_pull()
        return GLib.SOURCE_REMOVE

    # --- Installing Everything From the Launcher ---

    def _install_target(self) -> tuple[str, str]:
        """("host"|"distrobox"|"", description) for where missing programs get installed."""
        if self._cfg.nix_shell_file:
            return "nix", "Add these dependencies to your Nix shell expression and retry"
        if self._cfg.use_distrobox_for_build and self._cfg.distrobox_name:
            return "distrobox", f"Installs inside the “{self._cfg.distrobox_name}” distrobox container"
        if self._host_immutable:
            return "", "Installs into a distrobox container (create one under Build Environment first)"
        return "host", "Installs on this PC with your package manager"

    def _show_missing_programs(self) -> None:
        programs, modules = self._missing_programs
        names = [*programs, *modules]
        _kind, where = self._install_target()
        self._prepare.show_missing_programs(names, where, self._outdated_modules)

    def _install_missing_programs(self) -> None:
        programs, modules = self._missing_programs
        if not programs and not modules:
            return
        kind, _where = self._install_target()
        if kind == "nix":
            self.toast("Add the missing dependencies to your Nix shell file, then rerun Setup.")
            return
        script = install_script(programs, modules)
        if kind == "distrobox":
            cmd = distrobox_install_command(self._cfg.distrobox_name, script)
        elif kind == "host":
            cmd = host_install_command(script)
        else:
            self.toast("This system is image-based: create a build container first, then install into it.")
            return

        def _after(code: int) -> None:
            if code == 0:
                self._missing_programs = ([], [])
                self._outdated_modules = {}
                self._show_missing_programs()
                self.toast("Installed. Run Setup again to continue.")
            else:
                self.toast(f"Installing exited with code {code} — see the output below.")
            self.refresh_all()

        self._start_streaming_task("Install Missing Programs", cmd, on_finished=_after)

    def _create_distrobox(self) -> None:
        def _after(code: int) -> None:
            if code == 0:
                self._cfg.distrobox_name = "development"
                self._cfg.use_distrobox_for_build = True
                self._cfg.save()
                self.toast("Created the “development” container. Setup and builds now run inside it.")
                self._show_missing_programs()
            else:
                self.toast(f"distrobox create exited with code {code} — is distrobox installed?")
            self.detect_build_env_async()

        self._start_streaming_task("Create Build Container", create_distrobox_command(), on_finished=_after)

    def prompt_clone_repo(self) -> None:
        dialogs.ask_clone_location(self, default_parent=Path.home(), on_confirm=self._clone_repo)

    def _clone_repo(self, parent: Path, name: str) -> None:
        dest = parent / name
        if dest.exists() and any(dest.iterdir()):
            ok, _ = validate_repo_dir(dest)
            if ok:
                self.toast("That folder already holds a checkout; using it.")
                self._set_repo_path(dest)
            else:
                self.toast(f"{dest} already exists and is not empty. Pick another name.")
            return
        try:
            cmd = clone_command(parent, name)
        except ValueError as exc:
            self.toast(str(exc))
            return

        def _after(code: int) -> None:
            if code == 0:
                self._set_repo_path(dest)
                self.select_section("prepare")
            else:
                self.toast(f"git clone exited with code {code} — see the log.")

        self._start_streaming_task("Download VIctory xmem", cmd, on_finished=_after)

    def _check_launcher_version(self, repo: Path) -> None:
        version = read_checkout_launcher_version(repo)
        self._checkout_launcher_version = version
        newer = is_newer(version, config.VERSION)
        if newer:
            self.launcher_update_banner.set_title(
                f"Xmemlauncher {version} is in your checkout (you run {config.VERSION})."
            )
        self.launcher_update_banner.set_revealed(newer)

    @Gtk.Template.Callback()
    def on_launcher_update_clicked(self, _banner: Adw.Banner) -> None:
        if self._repo is None:
            return
        version = self._checkout_launcher_version

        def _after(code: int) -> None:
            if code == 0:
                self.launcher_update_banner.set_revealed(False)
                self.toast(f"Xmemlauncher {version} is installed. Close and reopen it to use it.")
            else:
                self.toast(f"Updating the launcher exited with code {code} — see the log.")

        self._start_streaming_task("Update Xmemlauncher", reinstall_launcher_command(self._repo), on_finished=_after)

    # --- Crash & Diagnostic Report ---

    def _hardware_summary(self) -> list[tuple[str, str]]:
        hw = self._hw_profile
        if hw is None:
            return []
        return [
            ("GPU", f"{hw.gpu.model} ({hw.gpu.arch.value}, {hw.gpu.vram_gb_label}, ReBAR {hw.gpu.rebar.value})"),
            ("CPU", f"{hw.cpu.model} ({hw.cpu.physical_cores}C/{hw.cpu.logical_threads}T)"),
            ("RAM", hw.ram_gb_label),
            ("Display", hw.display_resolution or "unknown"),
        ]

    def create_diagnostic_report(self) -> None:
        repo = self._repo
        readiness_lines = (
            [f"[{item.status.value}] {item.title}: {item.summary}" for item in self._readiness.items]
            if self._readiness is not None
            else []
        )
        wrapper = ""
        if self._gamescope.options.enabled:
            wrapper = describe_command([*self._gamescope_argv(), "./run.sh", "play"])
        live_log = self._dashboard.get_log_text()
        hardware = self._hardware_summary()
        if self._gamescope.options.enabled:
            hardware.append(("Gamescope", "on"))
        self._dashboard.set_report_busy(True)
        saved_branch = self._cfg.revert_origin_branches.get(str(repo), "") if repo is not None else ""

        def _worker() -> None:
            name = report_filename()
            fresh_update: UpdateStatus | None = None
            if repo is not None:
                try:
                    fresh_update = host.check_repo_updates(repo, saved_return_branch=saved_branch)
                except Exception:  # noqa: BLE001 - never block diagnostic report creation
                    log.debug("pre-report update check failed", exc_info=True)
            try:
                report = collect_report(
                    repo,
                    runner=host.diagnostic_runner,
                    launcher_version=config.VERSION,
                    in_flatpak=host.in_flatpak(),
                    hardware_summary=hardware,
                    readiness_lines=readiness_lines,
                    gamescope_command=wrapper,
                    live_log=live_log,
                )
                out_dir = (repo / "local" / "diagnostics") if repo is not None else Path.home()
                path = write_report(report, out_dir, name)
                GLib.idle_add(self._after_report, repo, report, path, "", fresh_update)
            except Exception as exc:  # noqa: BLE001 - surface any failure to the user
                log.exception("diagnostic report failed")
                GLib.idle_add(self._after_report, repo, None, None, str(exc), fresh_update)

        threading.Thread(target=_worker, name="diagnostic-report", daemon=True).start()

    def _after_report(
        self,
        repo: Path | None,
        report: DiagnosticReport | None,
        path: Path | None,
        error: str,
        fresh_update: UpdateStatus | None = None,
    ) -> bool:
        self._dashboard.set_report_busy(False)
        if fresh_update is not None and repo is not None and self._repo == repo:
            self._update_status = fresh_update
            self._dashboard.update_version_status(fresh_update)
            if fresh_update.state is UpdateState.UPDATE_AVAILABLE:
                self.update_banner.set_title(fresh_update.message)
                self.update_banner.set_revealed(True)
            else:
                self.update_banner.set_revealed(False)
        if report is None or path is None:
            self.toast(f"Could not create the report: {error}")
            return GLib.SOURCE_REMOVE
        text = report.text

        def _copy() -> None:
            display = Gdk.Display.get_default()
            if display is not None:
                display.get_clipboard().set(text)

        on_pull = self._safe_git_pull if (repo is not None and not self._is_anything_running()) else None
        dialogs.show_diagnostic_report_dialog(
            self,
            report_path=path,
            issue_url=build_issue_url(report, filename=path.name),
            highlights=report.highlights,
            fluxer_note=FLUXER_NOTE,
            on_copy=_copy,
            update_status=self._update_status,
            on_pull_update=on_pull,
        )
        return GLib.SOURCE_REMOVE

    def _open_issue_page(self) -> None:
        from victory_launcher.core.diagnostics import ISSUES_NEW_URL

        dialogs.open_uri(self, ISSUES_NEW_URL)
