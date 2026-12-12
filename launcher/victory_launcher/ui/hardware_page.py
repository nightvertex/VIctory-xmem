"""Hardware detection & strictly opt-in recommended settings page."""

from __future__ import annotations

from collections.abc import Callable

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gtk

from victory_launcher.core.hardware import RebarStatus
from victory_launcher.core.recommendations import RecommendationPlan
from victory_launcher.core.settings_catalog import DisplaySetting, lookup_setting
from victory_launcher.ui.markup import esc, make_action_row
from victory_launcher.ui.responsive import ResponsivePage


class HardwarePage(Gtk.Box):
    """Shows detected GPU/CPU/RAM/display specs and opt-in recommended settings."""

    def __init__(
        self,
        *,
        on_apply_recommendations: Callable[[dict[str, str]], None],
        on_decline_recommendations: Callable[[], None],
        on_rescan: Callable[[], None],
    ) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._on_apply = on_apply_recommendations
        self._on_decline = on_decline_recommendations
        self._plan: RecommendationPlan | None = None
        self._checks: dict[str, Gtk.CheckButton] = {}
        self._advisory_rows: list[Gtk.Widget] = []
        self._rec_rows: list[Gtk.Widget] = []

        page = ResponsivePage()
        self.append(page)

        # --- Detected Hardware ---
        hw_group = Adw.PreferencesGroup(
            title="Detected Hardware",
            description="Read locally from Linux DRM sysfs, /proc, vulkaninfo, and lspci.",
        )
        rescan_btn = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Rescan Hardware", valign=Gtk.Align.CENTER)
        rescan_btn.add_css_class("flat")
        rescan_btn.connect("clicked", lambda _b: on_rescan())
        hw_group.set_header_suffix(rescan_btn)

        self._gpu_row = make_action_row("Graphics Card", "Detecting…")
        self._rebar_pill = Gtk.Label(label="", valign=Gtk.Align.CENTER)
        self._rebar_pill.add_css_class("status-pill")
        self._rebar_pill.set_visible(False)
        self._gpu_row.add_suffix(self._rebar_pill)
        hw_group.add(self._gpu_row)

        self._cpu_row = make_action_row("Processor", "Detecting…")
        hw_group.add(self._cpu_row)

        self._ram_row = make_action_row("System Memory", "Detecting…")
        hw_group.add(self._ram_row)

        self._display_row = make_action_row("Display Resolution", "Detecting…")
        hw_group.add(self._display_row)
        page.add(hw_group)

        # --- Advisories ---
        self._adv_group = Adw.PreferencesGroup(title="Hardware Notes")
        self._adv_group.set_visible(False)
        page.add(self._adv_group)

        # --- Opt-In Recommendations ---
        self._rec_group = Adw.PreferencesGroup(
            title="Opt-In Recommended Settings",
            description=(
                "Tailored to your hardware. Nothing is changed automatically — review below and click Apply, or "
                "Decline to keep your existing run.conf untouched."
            ),
        )
        btn_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8, valign=Gtk.Align.CENTER)
        self._decline_btn = Gtk.Button(label="Decline / Keep Current")
        self._decline_btn.connect("clicked", lambda _b: self._on_decline())
        self._apply_btn = Gtk.Button(label="Apply Selected")
        self._apply_btn.add_css_class("suggested-action")
        self._apply_btn.set_sensitive(False)
        self._apply_btn.connect("clicked", self._on_apply_clicked)
        btn_box.append(self._decline_btn)
        btn_box.append(self._apply_btn)
        self._rec_group.set_header_suffix(btn_box)
        page.add(self._rec_group)

    def update_plan(
        self,
        plan: RecommendationPlan,
        display_settings: list[DisplaySetting],
        *,
        declined: bool,
    ) -> None:
        self._plan = plan
        hw = plan.profile
        gpu = hw.gpu
        cpu = hw.cpu

        self._gpu_row.set_subtitle(f"{gpu.model} · {gpu.arch.value} · {gpu.vram_gb_label}")
        for cls in ("pill-ok", "pill-warning", "pill-neutral"):
            self._rebar_pill.remove_css_class(cls)
        if gpu.rebar is RebarStatus.ENABLED:
            self._rebar_pill.set_label("ReBAR On")
            self._rebar_pill.add_css_class("pill-ok")
            self._rebar_pill.set_visible(True)
        elif gpu.rebar is RebarStatus.DISABLED:
            self._rebar_pill.set_label("ReBAR Off")
            self._rebar_pill.add_css_class("pill-warning")
            self._rebar_pill.set_visible(True)
        else:
            self._rebar_pill.set_visible(False)

        x3d_note = " · 3D V-Cache" if cpu.is_x3d else ""
        self._cpu_row.set_subtitle(
            f"{cpu.model} · {cpu.physical_cores} cores / {cpu.logical_threads} threads{x3d_note}"
        )
        self._ram_row.set_subtitle(hw.ram_gb_label)
        self._display_row.set_subtitle(hw.display_resolution or "Not detected (defaulting to 1440p)")

        # Advisories
        for old in self._advisory_rows:
            self._adv_group.remove(old)
        self._advisory_rows.clear()
        self._adv_group.set_visible(bool(plan.advisories))
        for adv in plan.advisories:
            row = make_action_row(adv.title, adv.detail)
            icon_name = (
                "dialog-error-symbolic"
                if adv.severity == "error"
                else ("dialog-warning-symbolic" if adv.severity == "warning" else "dialog-information-symbolic")
            )
            row.add_prefix(Gtk.Image.new_from_icon_name(icon_name))
            self._adv_group.add(row)
            self._advisory_rows.append(row)

        # Recommendations
        for old in self._rec_rows:
            self._rec_group.remove(old)
        self._rec_rows.clear()
        self._checks.clear()

        declined_note = " (Banner declined — you can still apply any time.)" if declined else ""
        self._rec_group.set_description(esc(f"Profile: {plan.tier_label}.{declined_note}"))

        for rec in plan.recommendations:
            meta = lookup_setting(display_settings, rec.key)
            title = meta.title if meta else rec.key
            cur_label = meta.label_for(rec.current) if meta else (rec.current or "Default")
            rec_label = meta.label_for(rec.recommended) if meta else rec.recommended
            comparison = (
                f"Matches current run.conf ({rec_label})"
                if rec.already_matches
                else f"Current: {cur_label}  →  Recommended: {rec_label}"
            )
            row = make_action_row(
                title,
                f"{comparison}\n{rec.reason}",
            )
            row.set_tooltip_text(f"{rec.key}={rec.recommended}")
            check = Gtk.CheckButton(active=(not rec.already_matches), valign=Gtk.Align.CENTER)
            if rec.already_matches:
                check.set_sensitive(False)
            row.add_prefix(check)
            self._checks[rec.key] = check

            if rec.already_matches:
                pill = Gtk.Label(label="Matches", valign=Gtk.Align.CENTER)
                pill.add_css_class("status-pill")
                pill.add_css_class("pill-ok")
                row.add_suffix(pill)

            self._rec_group.add(row)
            self._rec_rows.append(row)

        has_changes = bool(plan.actionable_changes)
        self._apply_btn.set_sensitive(has_changes)
        if not has_changes:
            self._apply_btn.set_label("Already Matches")
        elif plan.is_compact_vram:
            self._apply_btn.set_label("Apply 8 GB Profile")
        else:
            self._apply_btn.set_label("Apply Selected")
        self._decline_btn.set_sensitive(not declined)
        self._decline_btn.set_label("Kept Current" if declined else "Decline / Keep Current")

    def _on_apply_clicked(self, _btn: Gtk.Button) -> None:
        if self._plan is None:
            return
        selected = {k for k, cb in self._checks.items() if cb.get_active()}
        edits = self._plan.to_edits(selected)
        if edits:
            self._on_apply(edits)
