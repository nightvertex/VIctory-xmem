"""Human-readable, searchable, proportional-width `run.conf` settings editor."""

from __future__ import annotations

from collections.abc import Callable

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
gi.require_version("Pango", "1.0")

from gi.repository import Adw, Gio, GLib, GObject, Gtk, Pango

from victory_launcher.core.recommendations import (
    needs_ui_plane_for_scaling,
    render_scale_exceeds_4k_budget,
)
from victory_launcher.core.run_conf import RunConfDocument
from victory_launcher.core.settings_catalog import (
    GROUP_DESCRIPTIONS,
    DisplaySetting,
    build_display_settings,
    group_display_settings,
)
from victory_launcher.ui.markup import esc, make_action_row, make_combo_row, make_entry_row
from victory_launcher.ui.responsive import ProportionalBin, ResponsivePage


class _ChoiceOption(GObject.Object):
    """One selectable item in a setting dropdown (concise closed label + full popover detail)."""

    def __init__(self, raw_value: str | None, short_label: str, full_label: str) -> None:
        super().__init__()
        self.raw_value = raw_value
        self.short_label = short_label
        self.full_label = full_label
        if " — " in full_label:
            _, detail = full_label.split(" — ", 1)
            self.detail = detail.strip()
        elif full_label != short_label:
            self.detail = full_label
        else:
            self.detail = ""


def _build_selected_factory() -> Gtk.SignalListItemFactory:
    """Render the closed right-side selected value without cutting it off."""
    factory = Gtk.SignalListItemFactory()

    def _setup(_f: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        lbl = Gtk.Label(
            xalign=1.0,
            halign=Gtk.Align.END,
            valign=Gtk.Align.CENTER,
            single_line_mode=True,
            ellipsize=Pango.EllipsizeMode.NONE,
        )
        lbl.add_css_class("combo-selected-value")
        list_item.set_child(lbl)

    def _bind(_f: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        opt = list_item.get_item()
        lbl = list_item.get_child()
        if isinstance(opt, _ChoiceOption) and isinstance(lbl, Gtk.Label):
            lbl.set_label(opt.short_label)
            lbl.set_tooltip_text(opt.full_label)

    factory.connect("setup", _setup)
    factory.connect("bind", _bind)
    return factory


def _build_popover_factory() -> Gtk.SignalListItemFactory:
    """Render full plain-English options cleanly inside the open dropdown popover."""
    factory = Gtk.SignalListItemFactory()

    def _setup(_f: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        box.add_css_class("combo-popover-item")
        primary = Gtk.Label(xalign=0.0, wrap=True, max_width_chars=48)
        detail = Gtk.Label(xalign=0.0, wrap=True, max_width_chars=48)
        detail.add_css_class("combo-popover-detail")
        box.append(primary)
        box.append(detail)
        list_item.set_child(box)

    def _bind(_f: Gtk.SignalListItemFactory, list_item: Gtk.ListItem) -> None:
        opt = list_item.get_item()
        box = list_item.get_child()
        if isinstance(opt, _ChoiceOption) and isinstance(box, Gtk.Box):
            primary = box.get_first_child()
            detail = primary.get_next_sibling() if primary is not None else None
            if isinstance(primary, Gtk.Label):
                primary.set_label(opt.short_label)
            if isinstance(detail, Gtk.Label):
                if opt.detail:
                    detail.set_label(opt.detail)
                    detail.set_visible(True)
                else:
                    detail.set_label("")
                    detail.set_visible(False)

    factory.connect("setup", _setup)
    factory.connect("bind", _bind)
    return factory


class SettingsPage(Gtk.Box):
    """Plain-English grouped editor over `run.conf.default` and `run.conf`."""

    def __init__(
        self,
        *,
        on_save: Callable[[dict[str, str | None]], None],
        on_reload: Callable[[], None],
    ) -> None:
        super().__init__(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._on_save = on_save
        self._on_reload = on_reload

        self._doc: RunConfDocument | None = None
        self._display_settings: list[DisplaySetting] = []
        self._pending: dict[str, str | None] = {}
        self._rebuilding = False
        self._row_index: list[tuple[Adw.PreferencesGroup, Gtk.Widget, str]] = []
        self._selected_factory = _build_selected_factory()
        self._popover_factory = _build_popover_factory()

        # --- Proportional Search Bar aligned with the settings boxes ---
        search_bar_bin = ProportionalBin()
        search_box = Gtk.Box(
            orientation=Gtk.Orientation.HORIZONTAL,
            spacing=8,
            margin_top=12,
            margin_bottom=6,
            hexpand=True,
        )
        self._search_entry = Gtk.SearchEntry(
            placeholder_text="Search settings in plain English or by variable name…",
            hexpand=True,
        )
        self._search_entry.connect("search-changed", self._on_search_changed)
        reload_btn = Gtk.Button(label="Reload from Disk", tooltip_text="Re-read run.conf without modifying it")
        reload_btn.connect("clicked", lambda _b: self._on_reload())
        search_box.append(self._search_entry)
        search_box.append(reload_btn)
        search_bar_bin.set_child(search_box)
        self.append(search_bar_bin)

        self._attention_banner = Adw.Banner(revealed=False)
        self.append(self._attention_banner)

        self._fg_banner = Adw.Banner(
            title="Frame Generation works best with Direct Frame Generation = On and Separate 4K HUD = 3840×2160.",
            button_label="Enable Companion Settings",
            revealed=False,
        )
        self._fg_banner.connect("button-clicked", self._on_apply_framegen_trio)
        self.append(self._fg_banner)

        self._ui_plane_banner = Adw.Banner(
            title="Running below 4K without Separate 4K HUD Plane = On — menus and HUD may not scale properly.",
            button_label="Enable 4K HUD",
            revealed=False,
        )
        self._ui_plane_banner.connect("button-clicked", self._on_enable_ui_plane)
        self.append(self._ui_plane_banner)

        self._render_scale_banner = Adw.Banner(
            title=(
                "Built-in Render Scale above 0.67 at 4K (3840×2160) automatically expands Pool 2 "
                "and transient page budgets (recommended: 16 GiB+ VRAM)."
            ),
            button_label="Reset Render Scale",
            revealed=False,
        )
        self._render_scale_banner.connect("button-clicked", self._on_reset_render_scale)
        self.append(self._render_scale_banner)

        self._hdr_banner = Adw.Banner(
            title=(
                "HDR10 Output needs an HDR-capable surface: enable Native Wayland (VICTORY_WAYLAND=1) "
                "on an HDR desktop, or enable Gamescope --hdr-enabled."
            ),
            button_label="Enable Native Wayland",
            revealed=False,
        )
        self._hdr_banner.connect("button-clicked", self._on_enable_wayland_for_hdr)
        self.append(self._hdr_banner)
        self._gamescope_hdr = False

        self._hwrt_banner = Adw.Banner(
            title=(
                "Hardware RT needs HWRT shader translation and pipeline warming after saving; "
                "enable Drop Overwritten Structures to keep VRAM bounded."
            ),
            button_label="Enable VRAM Reuse",
            revealed=False,
        )
        self._hwrt_banner.connect("button-clicked", self._on_enable_hwrt_reuse)
        self.append(self._hwrt_banner)

        # --- Proportional Scrollable Preferences Content ---
        self._scroll_container = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, vexpand=True, hexpand=True)
        self._prefs_page: ResponsivePage | None = None
        self.append(self._scroll_container)

        # --- Sticky Unsaved Changes Bar ---
        self._unsaved_bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10)
        self._unsaved_bar.add_css_class("unsaved-bar")
        self._unsaved_bar.set_visible(False)

        self._unsaved_label = Gtk.Label(label="", xalign=0, hexpand=True)
        self._unsaved_label.add_css_class("heading")
        discard_btn = Gtk.Button(label="Discard")
        discard_btn.connect("clicked", lambda _b: self.discard_changes())
        save_btn = Gtk.Button(label="Save to run.conf")
        save_btn.add_css_class("suggested-action")
        save_btn.connect("clicked", lambda _b: self.commit_changes())
        self._unsaved_bar.append(self._unsaved_label)
        self._unsaved_bar.append(discard_btn)
        self._unsaved_bar.append(save_btn)
        self.append(self._unsaved_bar)

    @property
    def display_settings(self) -> list[DisplaySetting]:
        return list(self._display_settings)

    @property
    def has_unsaved_changes(self) -> bool:
        return bool(self._pending)

    @property
    def content_page(self) -> ResponsivePage | None:
        return self._prefs_page

    def focus_search(self) -> None:
        self._search_entry.grab_focus()

    def load_document(self, doc: RunConfDocument) -> None:
        """Render `doc` freshly without modifying `run.conf`."""
        self._doc = doc
        self._pending.clear()
        self._display_settings = build_display_settings(doc.defaults)
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def discard_changes(self) -> None:
        if self._doc is None:
            return
        self._pending.clear()
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def commit_changes(self) -> None:
        if not self._pending:
            return
        edits = dict(self._pending)
        self._on_save(edits)

    def _current_explicit(self, key: str) -> str | None:
        if key in self._pending:
            return self._pending[key]
        if self._doc is None:
            return None
        return self._doc.explicit.get(key)

    def _record_edit(self, key: str, value: str | None) -> bool:
        if self._doc is None:
            return False
        needs_rebuild = self._doc.record_setting_edit(self._pending, key, value)
        self._refresh_banners()
        self._refresh_unsaved_bar()
        return needs_rebuild

    def _on_apply_framegen_trio(self, _banner: Adw.Banner) -> None:
        self._record_edit("VICTORY_FIDELITYFX_FRAMEGEN", "1")
        self._record_edit("VICTORY_FIDELITYFX_FRAMEGEN_DIRECT", "1")
        self._record_edit("VICTORY_UI_PLANE", "3840x2160")
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def _on_enable_ui_plane(self, _banner: Adw.Banner) -> None:
        self._record_edit("VICTORY_UI_PLANE", "3840x2160")
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def _on_reset_render_scale(self, _banner: Adw.Banner) -> None:
        self._record_edit("VICTORY_RENDER_SCALE", None)
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def _on_enable_wayland_for_hdr(self, _banner: Adw.Banner) -> None:
        self._record_edit("VICTORY_WAYLAND", "1")
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def set_gamescope_hdr(self, enabled: bool) -> None:
        """Record whether Gamescope is active with `--hdr-enabled`, so HDR banners stay accurate."""
        self._gamescope_hdr = bool(enabled)
        self._refresh_banners()

    def _on_enable_hwrt_reuse(self, _banner: Adw.Banner) -> None:
        self._record_edit("VICTORY_HW_RT_REUSE", "1")
        self._rebuild_ui()
        self._refresh_banners()
        self._refresh_unsaved_bar()

    def _refresh_banners(self) -> None:
        if self._doc is None:
            self._attention_banner.set_revealed(False)
            self._fg_banner.set_revealed(False)
            self._ui_plane_banner.set_revealed(False)
            self._render_scale_banner.set_revealed(False)
            self._hdr_banner.set_revealed(False)
            self._hwrt_banner.set_revealed(False)
            return

        if self._doc.attention:
            first_key, first_reason = next(iter(self._doc.attention.items()))
            extra = f" (+{len(self._doc.attention) - 1} more)" if len(self._doc.attention) > 1 else ""
            self._attention_banner.set_title(f"Last start turned off {first_key}: {first_reason}{extra}")
            self._attention_banner.set_revealed(True)
        else:
            self._attention_banner.set_revealed(False)

        fg_val, _ = self._doc.effective_value("VICTORY_FIDELITYFX_FRAMEGEN", pending=self._pending)
        fg_dir, _ = self._doc.effective_value("VICTORY_FIDELITYFX_FRAMEGEN_DIRECT", pending=self._pending)
        ui_plane, _ = self._doc.effective_value("VICTORY_UI_PLANE", pending=self._pending)
        output_val, _ = self._doc.effective_value("VICTORY_OUTPUT", pending=self._pending)
        console_val, _ = self._doc.effective_value("CONSOLE", pending=self._pending)
        fsr_val, _ = self._doc.effective_value("VICTORY_FSR", pending=self._pending)
        xess_val, _ = self._doc.effective_value("VICTORY_XESS", pending=self._pending)
        render_scale_val, _ = self._doc.effective_value("VICTORY_RENDER_SCALE", pending=self._pending)
        hdr_val, _ = self._doc.effective_value("VICTORY_HDR", pending=self._pending)
        wayland_val, _ = self._doc.effective_value("VICTORY_WAYLAND", pending=self._pending)
        hwrt_val, _ = self._doc.effective_value("VICTORY_HW_RT", pending=self._pending)
        hwrt_reuse_val, _ = self._doc.effective_value("VICTORY_HW_RT_REUSE", pending=self._pending)

        need_fg_hint = fg_val == "1" and (fg_dir != "1" or ui_plane != "3840x2160")
        self._fg_banner.set_revealed(need_fg_hint)
        need_ui_hint = not need_fg_hint and needs_ui_plane_for_scaling(
            output=output_val,
            console=console_val,
            fsr=fsr_val,
            ui_plane=ui_plane,
        )
        self._ui_plane_banner.set_revealed(need_ui_hint)
        need_scale_hint = render_scale_exceeds_4k_budget(
            output=output_val,
            console=console_val,
            render_scale=render_scale_val,
        )
        if need_scale_hint:
            fsr_on = (fsr_val or "").strip().lower() not in ("", "0", "off", "false", "none")
            xess_on = (xess_val or "").strip().lower() not in ("", "0", "off", "false", "none")
            if xess_on or fsr_on:
                active_name = "Intel XeSS" if xess_on else "FSR 4"
                self._render_scale_banner.set_title(
                    f"Built-in Render Scale has no effect while {active_name} is active; if its DLLs are "
                    "missing, scales above 0.67 at 4K auto-expand Pool 2 (16 GiB+ VRAM recommended)."
                )
            else:
                self._render_scale_banner.set_title(
                    "Built-in Render Scale above 0.67 at 4K (3840×2160) automatically expands Pool 2 "
                    "and transient page budgets — 16 GiB+ VRAM is recommended for native 4K."
                )
        self._render_scale_banner.set_revealed(need_scale_hint)
        wayland_on = (wayland_val or "").strip().lower() in ("1", "true", "yes", "on")
        self._hdr_banner.set_revealed(hdr_val == "1" and not wayland_on and not self._gamescope_hdr)

        if hwrt_val == "1":
            if hwrt_reuse_val == "0":
                self._hwrt_banner.set_title(
                    "Disabling Drop Overwritten Structures (VICTORY_HW_RT_REUSE=0) with Hardware RT "
                    "lets structure VRAM grow unbounded; keep it enabled unless diagnosing."
                )
                self._hwrt_banner.set_button_label("Re-enable VRAM Reuse")
                self._hwrt_banner.set_revealed(True)
            elif "VICTORY_HW_RT" in self._pending:
                self._hwrt_banner.set_title(
                    "After saving, run Translate Shaders and Warm Pipelines on Play & Status (Run Needed Steps) for HWRT."
                )
                self._hwrt_banner.set_button_label("")
                self._hwrt_banner.set_revealed(True)
            else:
                self._hwrt_banner.set_revealed(False)
        elif self._pending.get("VICTORY_HW_RT") == "0":
            self._hwrt_banner.set_title(
                "Switching to Software RT fallback (VICTORY_HW_RT=0) uses the software-RT shader & pipeline cache."
            )
            self._hwrt_banner.set_button_label("")
            self._hwrt_banner.set_revealed(True)
        else:
            self._hwrt_banner.set_revealed(False)

    def _refresh_unsaved_bar(self) -> None:
        count = len(self._pending)
        if count > 0:
            noun = "setting" if count == 1 else "settings"
            self._unsaved_label.set_label(
                f"{count} unsaved {noun} — existing comments and other lines in run.conf stay intact"
            )
            self._unsaved_bar.set_visible(True)
        else:
            self._unsaved_bar.set_visible(False)

    def _rebuild_ui(self) -> None:
        self._rebuilding = True
        prev_scroll = 0.0
        try:
            if self._prefs_page is not None:
                vadj = self._prefs_page.get_vadjustment()
                if vadj is not None:
                    prev_scroll = vadj.get_value()
                self._scroll_container.remove(self._prefs_page)
            self._row_index.clear()

            page = ResponsivePage()
            self._prefs_page = page
            self._scroll_container.append(page)

            if self._doc is None:
                empty = Adw.PreferencesGroup()
                empty.add(
                    Adw.StatusPage(
                        icon_name="preferences-system-symbolic",
                        title="No Repository Selected",
                        description="Select your VIctory-xmem repository folder to edit run.conf.",
                    )
                )
                page.add(empty)
                return

            grouped = group_display_settings(self._display_settings)
            known_keys = {item.key for item in self._display_settings}

            for group_name, items in grouped:
                group = Adw.PreferencesGroup(
                    title=esc(group_name),
                    description=esc(GROUP_DESCRIPTIONS.get(group_name, "")),
                )
                for item in items:
                    row = self._build_setting_row(item)
                    group.add(row)
                    haystack = f"{item.title} {item.summary} {item.upstream_help} {item.key} {group_name}".lower()
                    self._row_index.append((group, row, haystack))
                page.add(group)

            # Show any extra keys already present in user's run.conf (preserved verbatim on save).
            extra_keys = sorted(k for k in self._doc.explicit if k not in known_keys)
            if extra_keys:
                extra_group = Adw.PreferencesGroup(
                    title="Other Preserved run.conf Lines",
                    description="These extra variables in your run.conf are read and preserved untouched.",
                )
                for key in extra_keys:
                    val = self._doc.explicit[key]
                    row = make_action_row(key, val)
                    row.add_css_class("property")
                    row.set_subtitle_selectable(True)
                    extra_group.add(row)
                    self._row_index.append((extra_group, row, f"{key} {val} extra preserved".lower()))
                page.add(extra_group)
        finally:
            self._rebuilding = False
        self._apply_search_filter()
        if prev_scroll > 0.0 and self._prefs_page is not None:
            target_page = self._prefs_page

            def _restore_scroll() -> bool:
                if self._prefs_page is target_page:
                    vadj = target_page.get_vadjustment()
                    if vadj is not None:
                        vadj.set_value(prev_scroll)
                return False

            GLib.idle_add(_restore_scroll)

    def _build_setting_row(self, item: DisplaySetting) -> Gtk.Widget:
        assert self._doc is not None
        explicit_val = self._current_explicit(item.key)
        effective_val, source = self._doc.effective_value(item.key, pending=self._pending)
        if item.key == "VICTORY_PRESET":
            displayed_val = self._doc.display_preset_name(self._pending)
        elif explicit_val is not None:
            displayed_val = explicit_val
        elif source.startswith("preset:"):
            displayed_val = effective_val
        else:
            displayed_val = None

        subtitle_parts = [item.summary]
        if item.key == "VICTORY_PRESET":
            diverged = self._doc.preset_diverged_from(self._pending)
            if diverged is not None:
                subtitle_parts.append(
                    f"Customized from '{diverged}' preset — choose a named preset to reset, or edit any preset setting to save as Custom."
                )
        elif source.startswith("preset:") and explicit_val is None:
            preset_name = source.split(":", 1)[1]
            subtitle_parts.append(f"Set by '{preset_name}' preset.")
        if item.rewarms_pipelines:
            subtitle_parts.append("Note: changing this alters the shader/pipeline cache key.")
        subtitle_text = " ".join(subtitle_parts)

        tooltip = f"run.conf variable: {item.key}"
        if item.default_value:
            tooltip += f"  (default: {item.default_value})"
        if item.impacts:
            tooltip += f"\nImpact: {', '.join(item.impacts)}"
        if item.warning:
            tooltip += f"\nWarning: {item.warning}"

        if item.kind == "text" or not item.choices:
            entry_row = make_entry_row(item.title)
            entry_row.set_tooltip_text(f"{subtitle_text}\n\n{tooltip}")
            entry_row.set_text(displayed_val or "")
            entry_row.set_show_apply_button(True)

            def _on_apply(er: Adw.EntryRow, key: str = item.key) -> None:
                if self._rebuilding:
                    return
                if self._record_edit(key, er.get_text().strip()):
                    self._rebuild_ui()

            entry_row.connect("apply", _on_apply)
            key_lbl = Gtk.Label(label=item.key, valign=Gtk.Align.CENTER)
            key_lbl.add_css_class("setting-key-tag")
            entry_row.add_suffix(key_lbl)
            return entry_row

        # Choice ComboRow backed by Gio.ListStore of _ChoiceOption so closed right-side shows
        # crisp un-truncated value while open popover displays the full plain-English tradeoff.
        store = Gio.ListStore.new(_ChoiceOption)
        raw_values: list[str | None] = [None, *item.choices]
        store.append(_ChoiceOption(None, item.short_label_for(None), item.label_for(None)))
        for choice in item.choices:
            store.append(_ChoiceOption(choice, item.short_label_for(choice), item.label_for(choice)))

        # Preserve any custom value already present in the user's run.conf (e.g. 10 or 33)
        if displayed_val is not None and displayed_val not in item.choices:
            raw_values.append(displayed_val)
            full_custom = item.label_for(displayed_val)
            short_custom = item.short_label_for(displayed_val)
            if full_custom == displayed_val:
                full_custom = f"Custom ({displayed_val})"
                short_custom = f"Custom ({displayed_val})"
            store.append(_ChoiceOption(displayed_val, short_custom, full_custom))

        selected_idx = 0
        if displayed_val is not None:
            try:
                selected_idx = raw_values.index(displayed_val)
            except ValueError:
                selected_idx = 0

        combo = make_combo_row(item.title, subtitle_text)
        combo.set_model(store)
        combo.set_factory(self._selected_factory)
        combo.set_list_factory(self._popover_factory)
        combo.set_selected(selected_idx)
        combo.set_tooltip_text(tooltip)

        if item.warning:
            warn_chip = Gtk.Label(label="Broken", valign=Gtk.Align.CENTER)
            warn_chip.add_css_class("impact-chip")
            warn_chip.add_css_class("impact-chip-error")
            warn_chip.set_tooltip_text(item.warning)
            combo.add_suffix(warn_chip)

        if item.rewarms_pipelines:
            chip = Gtk.Label(label="Re-warms", valign=Gtk.Align.CENTER)
            chip.add_css_class("impact-chip")
            chip.add_css_class("impact-chip-warn")
            combo.add_suffix(chip)

        def _on_selected(
            row: Adw.ComboRow,
            _pspec: object,
            key: str = item.key,
            vals: list[str | None] = raw_values,
        ) -> None:
            if self._rebuilding:
                return
            idx = row.get_selected()
            if 0 <= idx < len(vals):
                if self._record_edit(key, vals[idx]):
                    self._rebuild_ui()

        combo.connect("notify::selected", _on_selected)
        return combo

    def _on_search_changed(self, _entry: Gtk.SearchEntry) -> None:
        self._apply_search_filter()

    def _apply_search_filter(self) -> None:
        query = self._search_entry.get_text().strip().lower()
        terms = [t for t in query.split() if t]
        group_visible: dict[Adw.PreferencesGroup, bool] = {}
        for group, row, haystack in self._row_index:
            matched = all(term in haystack for term in terms) if terms else True
            row.set_visible(matched)
            if matched:
                group_visible[group] = True
            else:
                group_visible.setdefault(group, False)
        for group, vis in group_visible.items():
            group.set_visible(vis)
