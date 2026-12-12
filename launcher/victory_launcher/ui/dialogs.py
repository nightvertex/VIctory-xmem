"""Native Libadwaita dialogs for VIctory Launcher (folder picker, prune confirm, hardware opt-in, updates)."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gio, GLib, Gtk

from victory_launcher import host
from victory_launcher.core.cache_status import PipelineCacheFolder, format_bytes
from victory_launcher.core.recommendations import RecommendationPlan
from victory_launcher.core.settings_catalog import DisplaySetting, lookup_setting
from victory_launcher.core.updates import UpdateState, UpdateStatus, diagnostic_update_warning
from victory_launcher.core.version_control import (
    BranchChannel,
    VersionHistoryState,
    format_step_list,
)
from victory_launcher.ui.markup import esc, make_action_row
from victory_launcher.ui.responsive import ResponsivePage


def choose_folder(
    parent: Gtk.Window,
    *,
    title: str,
    initial_path: str = "",
    on_selected: Callable[[Path], None],
) -> None:
    """Open a native GTK4 folder chooser dialog."""
    dialog = Gtk.FileDialog(title=title)
    if initial_path:
        p = Path(initial_path).expanduser()
        if p.is_dir():
            dialog.set_initial_folder(Gio.File.new_for_path(str(p)))

    def _done(dlg: Gtk.FileDialog, res: Gio.AsyncResult) -> None:
        try:
            gfile = dlg.select_folder_finish(res)
        except GLib.Error:
            return
        if gfile is not None and (path := gfile.get_path()):
            raw = Path(path)
            resolved = host.resolve_portal_path(raw)
            on_selected(resolved if resolved is not None else raw)

    dialog.select_folder(parent, None, _done)


def show_prune_confirmation_dialog(
    parent: Gtk.Window,
    *,
    prunable: list[PipelineCacheFolder],
    active: PipelineCacheFolder | None,
    on_confirm: Callable[[], None],
) -> None:
    """Ask explicit confirmation listing exact old cache folders and GB to be freed."""
    total_bytes = sum(f.size_bytes for f in prunable)
    lines = [
        f"Remove {len(prunable)} old pipeline cache folder(s) and free {format_bytes(total_bytes)}?",
        "",
        "Folders to delete:",
    ]
    for folder in prunable:
        lines.append(f"• {folder.name}  ({format_bytes(folder.size_bytes)}, {folder.pso_count:,} PSOs)")
    if active is not None:
        lines.append("")
        lines.append(f"Active cache kept untouched: {active.name}")

    dialog = Adw.AlertDialog(
        heading="Prune Old Pipeline Caches?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("prune", f"Delete & Free {format_bytes(total_bytes)}")
    dialog.set_response_appearance("prune", Adw.ResponseAppearance.DESTRUCTIVE)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_response(_dlg: Adw.AlertDialog, response: str) -> None:
        if response == "prune":
            on_confirm()

    dialog.connect("response", _on_response)
    dialog.present(parent)


def show_hardware_recommendations_dialog(
    parent: Gtk.Window,
    *,
    plan: RecommendationPlan,
    display_settings: list[DisplaySetting],
    on_apply: Callable[[dict[str, str]], None],
    on_decline: Callable[[], None],
    heading: str = "",
    intro_override: str = "",
    apply_label: str = "",
) -> None:
    """Show side-by-side hardware recommendations with explicit Apply or Decline choices."""
    dialog = Adw.Dialog(
        title=heading or "Recommended Settings for Your Hardware",
        content_width=760,
        content_height=600,
    )

    toolbar = Adw.ToolbarView()
    header = Adw.HeaderBar()
    toolbar.add_top_bar(header)

    page = ResponsivePage()
    hw = plan.profile
    intro_text = intro_override or (
        f"Detected {hw.gpu.model} ({hw.gpu.arch.value}, {hw.gpu.vram_gb_label}), "
        f"{hw.cpu.model}, {hw.ram_gb_label} RAM"
        + (f", {hw.display_resolution}" if hw.display_resolution else "")
        + ". Nothing is written to run.conf unless you click Apply."
    )
    intro_group = Adw.PreferencesGroup(
        title=esc(plan.tier_label),
        description=esc(intro_text),
    )
    page.add(intro_group)

    if plan.advisories:
        adv_group = Adw.PreferencesGroup(title="Hardware Notes")
        for adv in plan.advisories:
            row = make_action_row(adv.title, adv.detail)
            icon_name = (
                "dialog-error-symbolic"
                if adv.severity == "error"
                else ("dialog-warning-symbolic" if adv.severity == "warning" else "dialog-information-symbolic")
            )
            row.add_prefix(Gtk.Image.new_from_icon_name(icon_name))
            adv_group.add(row)
        page.add(adv_group)

    rec_group = Adw.PreferencesGroup(
        title="Side-by-Side Comparison",
        description="Uncheck any row you prefer to leave untouched.",
    )
    checks: dict[str, Gtk.CheckButton] = {}
    for rec in plan.recommendations:
        meta = lookup_setting(display_settings, rec.key)
        title = meta.title if meta else rec.key
        cur_txt = meta.label_for(rec.current) if meta else (rec.current or "Default")
        rec_txt = meta.label_for(rec.recommended) if meta else rec.recommended
        status_line = (
            f"Already matches ({rec_txt})"
            if rec.already_matches
            else f"Current: {cur_txt}  →  Recommended: {rec_txt}"
        )
        row = make_action_row(
            title,
            f"{status_line}\n{rec.reason}",
        )
        row.set_tooltip_text(f"{rec.key}={rec.recommended}")
        check = Gtk.CheckButton(active=(not rec.already_matches), valign=Gtk.Align.CENTER)
        if rec.already_matches:
            check.set_sensitive(False)
        row.add_prefix(check)
        checks[rec.key] = check
        rec_group.add(row)
    page.add(rec_group)

    toolbar.set_content(page)

    footer = Gtk.Box(
        orientation=Gtk.Orientation.HORIZONTAL,
        spacing=12,
        margin_top=10,
        margin_bottom=10,
        margin_start=16,
        margin_end=16,
    )
    decline_btn = Gtk.Button(label="Decline & Keep Current Settings")
    spacer = Gtk.Box(hexpand=True)
    apply_btn = Gtk.Button(label=apply_label or "Apply Selected to run.conf")
    apply_btn.add_css_class("suggested-action")
    if not plan.actionable_changes:
        apply_btn.set_sensitive(False)
        apply_btn.set_label("Already Matches Recommendations")

    def _on_decline(_btn: Gtk.Button) -> None:
        on_decline()
        dialog.close()

    def _on_apply(_btn: Gtk.Button) -> None:
        selected = {k for k, cb in checks.items() if cb.get_active()}
        edits = plan.to_edits(selected)
        if edits:
            on_apply(edits)
        dialog.close()

    decline_btn.connect("clicked", _on_decline)
    apply_btn.connect("clicked", _on_apply)
    footer.append(decline_btn)
    footer.append(spacer)
    footer.append(apply_btn)
    toolbar.add_bottom_bar(footer)

    dialog.set_child(toolbar)
    dialog.present(parent)


def show_update_details_dialog(
    parent: Gtk.Window,
    *,
    status: UpdateStatus,
    on_pull_and_check: Callable[[], None],
) -> None:
    """Show commit comparison and offer a safe fast-forward pull (preserving run.conf)."""
    lines = [status.message]
    if status.local_short and status.remote_short:
        branch_desc = status.local_branch or (
            f"detached from {status.return_branch}" if status.return_branch else "detached"
        )
        lines.append("")
        lines.append(f"Local commit:  {status.local_short} ({branch_desc})")
        lines.append(f"Remote commit: {status.remote_short} ({status.tracking_ref})")
    if status.checked_at_utc:
        lines.append(f"Last checked:  {status.checked_at_utc}")
    lines.append("")
    if not status.local_branch and status.return_branch:
        lines.append(
            f"Pulling will first return to `{status.return_branch}`, then run `git pull --ff-only` "
            "(only when your working tree is clean) without touching run.conf. Setup & build checks run automatically afterwards."
        )
    else:
        lines.append(
            "Pulling runs `git pull --ff-only` (only when your working tree is clean) and never alters "
            "your existing run.conf. Setup, driver, and build checks run automatically afterwards."
        )

    dialog = Adw.AlertDialog(
        heading="Repository Update Status",
        body="\n".join(lines),
    )
    dialog.add_response("close", "Close")
    if status.state is UpdateState.UPDATE_AVAILABLE:
        btn_lbl = (
            f"Return to {status.return_branch} & Pull"
            if (not status.local_branch and status.return_branch)
            else "Pull Safely (ff-only)"
        )
        dialog.add_response("pull", btn_lbl)
        dialog.set_response_appearance("pull", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("close")
    dialog.set_close_response("close")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "pull":
            on_pull_and_check()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_revert_confirmation_dialog(
    parent: Gtk.Window,
    *,
    history: VersionHistoryState,
    predicted_steps: list[str],
    on_confirm: Callable[[], None],
) -> None:
    """Confirm stepping back one commit (`git checkout --detach HEAD~1`) with setup-impact preview."""
    if history.head is None or history.parent is None:
        return

    origin_branch = history.current_branch or history.return_branch
    next_depth = (history.commits_behind_return + 1) if history.is_detached else 1
    lines = [
        f"Current commit:  {history.head.label}",
        f"Previous commit: {history.parent.label}",
    ]
    if origin_branch:
        noun = "commit" if next_depth == 1 else "commits"
        lines.append(f"Rollback depth:  {next_depth} {noun} behind {origin_branch}")
    lines.append("")
    if predicted_steps:
        lines.append("Setup / build steps touched by this commit:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    else:
        lines.append("This commit did not change setup, driver, or Rust source files.")
    lines.append("")
    lines.append(
        "This checks out the previous commit in detached mode without changing your branch, "
        "run.conf, saves, or caches. Setup & readiness checks run automatically afterwards, "
        "and you can click Revert again to step back further."
    )

    dialog = Adw.AlertDialog(
        heading="Revert to Previous Version?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("revert", f"Revert to {history.parent.short_sha}")
    dialog.set_response_appearance("revert", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "revert":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_return_to_branch_dialog(
    parent: Gtk.Window,
    *,
    history: VersionHistoryState,
    predicted_steps: list[str],
    on_confirm: Callable[[], None],
) -> None:
    """Confirm returning from detached rollback back to the user's branch."""
    if not history.return_branch:
        return

    lines = []
    if history.head is not None:
        lines.append(f"Current commit: {history.head.label}")
    if history.return_target is not None:
        lines.append(f"Branch tip ({history.return_branch}): {history.return_target.label}")
    lines.append("")
    if predicted_steps:
        lines.append("Setup / build steps touched when returning:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    else:
        lines.append("No setup, driver, or Rust source changes detected between here and the branch tip.")
    lines.append("")
    lines.append(
        "Your run.conf, saves, and caches stay untouched. Setup & readiness checks will run automatically afterwards."
    )

    dialog = Adw.AlertDialog(
        heading=f"Return to {history.return_branch}?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("return", f"Return to {history.return_branch}")
    dialog.set_response_appearance("return", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "return":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_switch_branch_dialog(
    parent: Gtk.Window,
    *,
    current_label: str,
    target: BranchChannel,
    predicted_steps: list[str],
    will_fetch: bool,
    on_confirm: Callable[[], None],
) -> None:
    """Confirm switching the repository checkout to another GitHub release branch/channel."""
    remote_ref = f"{target.remote}/{target.branch}" if target.remote else target.branch
    sha_note = f" ({target.remote_short})" if target.remote_short else ""
    lines = [
        f"Current: {current_label}",
        f"Target:  {target.title} · {remote_ref}{sha_note}",
        "",
        target.description,
    ]
    if target.branch in ("test", "unstable"):
        lines.append("")
        lines.append(
            "Testing branches may require rebuilding patched Mesa, VIctory, shaders, or pipelines. "
            "You can switch back to Main (Stable) anytime from the home screen."
        )
    if predicted_steps:
        lines.append("")
        lines.append("Setup / build steps touched by this switch:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    elif will_fetch:
        lines.append("")
        lines.append(
            f"Xmemlauncher will fetch the latest commits from {remote_ref}, switch safely, and "
            "automatically check whether any setup, driver, build, or cache steps need to run again."
        )
    lines.append("")
    lines.append("Your run.conf, saves, and caches are never modified.")

    dialog = Adw.AlertDialog(
        heading=f"Switch to {target.title}?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("switch", f"Switch to {target.branch}")
    dialog.set_response_appearance("switch", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "switch":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def open_uri(parent: Gtk.Window, uri: str) -> None:
    """Open a web address in the default browser (through the OpenURI portal in Flatpak)."""
    Gtk.UriLauncher.new(uri).launch(parent, None, None, None)


def show_in_folder(parent: Gtk.Window, path: Path) -> None:
    """Open the file manager at `path`, with the file selected where the file manager supports it."""
    Gtk.FileLauncher.new(Gio.File.new_for_path(str(path))).open_containing_folder(parent, None, None, None)


def show_diagnostic_report_dialog(
    parent: Gtk.Window,
    *,
    report_path: Path,
    issue_url: str,
    highlights: list[str],
    fluxer_note: str,
    on_copy: Callable[[], None],
    update_status: UpdateStatus | None = None,
    on_pull_update: Callable[[], None] | None = None,
) -> None:
    """Tell the user where the report is and how to send it (GitHub issue or Fluxer DM)."""
    found = (
        f"It found {len(highlights)} line{'s' if len(highlights) != 1 else ''} that look like errors; "
        "they are listed at the top of the file."
        if highlights
        else "No error-looking lines were found, so describe what happened as well as you can."
    )
    stale_warning = diagnostic_update_warning(update_status)
    body_parts = []
    if stale_warning:
        body_parts.append(f"Update available: {stale_warning}")
    body_parts.append(found)
    body_parts.append(
        "Report on GitHub opens a new issue with your system details filled in. Attach the file by "
        "dragging it into the issue's text box."
    )
    body_parts.append(fluxer_note)
    dialog = Adw.AlertDialog(
        heading="Diagnostic Report Created",
        body="\n\n".join(body_parts),
    )

    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    path_label = Gtk.Label(label=report_path.name, xalign=0, selectable=True, wrap=True)
    path_label.add_css_class("report-path")
    path_label.set_tooltip_text(str(report_path))
    folder_label = Gtk.Label(label=str(report_path.parent), xalign=0, wrap=True, selectable=True)
    folder_label.add_css_class("caption")
    folder_label.add_css_class("dimmed")
    copy_btn = Gtk.Button()
    copy_btn.add_css_class("flat")
    copy_content = Adw.ButtonContent(icon_name="edit-copy-symbolic", label="Copy Report Text")
    copy_btn.set_child(copy_content)

    def _copied(_b: Gtk.Button) -> None:
        on_copy()
        copy_content.set_label("Copied")

    copy_btn.connect("clicked", _copied)
    card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
    card.add_css_class("card")
    card.set_margin_top(4)
    inner = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, margin_top=10, margin_bottom=10,
                    margin_start=12, margin_end=12)
    inner.append(path_label)
    inner.append(folder_label)
    card.append(inner)
    folder_btn = Gtk.Button()
    folder_btn.add_css_class("flat")
    folder_btn.set_child(Adw.ButtonContent(icon_name="folder-open-symbolic", label="Show in Folder"))
    folder_btn.connect("clicked", lambda _b: show_in_folder(parent, report_path))
    actions = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6, halign=Gtk.Align.CENTER)
    actions.append(folder_btn)
    actions.append(copy_btn)
    box.append(card)
    box.append(actions)
    dialog.set_extra_child(box)

    dialog.add_response("close", "Close")
    dialog.add_response("github", "Report on GitHub")
    if stale_warning and on_pull_update is not None:
        dialog.add_response("pull", "Pull Update First")
        dialog.set_response_appearance("pull", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("pull")
    else:
        dialog.set_response_appearance("github", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("github")
    dialog.set_close_response("close")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "pull" and on_pull_update is not None:
            on_pull_update()
        elif resp == "github":
            show_in_folder(parent, report_path)
            open_uri(parent, issue_url)

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def ask_clone_location(
    parent: Gtk.Window,
    *,
    default_parent: Path,
    on_confirm: Callable[[Path, str], None],
) -> None:
    """Ask where to put a new checkout: a parent folder and a folder name."""
    dialog = Adw.AlertDialog(
        heading="Download VIctory xmem",
        body=(
            "The launcher clones the repository with git into a new folder. Builds, caches and saves "
            "will live there too, so pick a disk with about 20 GB free."
        ),
    )
    chosen = {"parent": default_parent}
    group = Adw.PreferencesGroup()
    parent_row = make_action_row("Inside", str(default_parent))
    browse = Gtk.Button(label="Change…", valign=Gtk.Align.CENTER)
    parent_row.add_suffix(browse)
    name_row = Adw.EntryRow(title="Folder Name")
    name_row.set_text("VIctory-xmem")
    group.add(parent_row)
    group.add(name_row)
    dialog.set_extra_child(group)

    def _picked(path: Path) -> None:
        chosen["parent"] = path
        parent_row.set_subtitle(str(path))

    browse.connect(
        "clicked",
        lambda _b: choose_folder(parent, title="Folder to Download Into", initial_path=str(chosen["parent"]),
                                 on_selected=_picked),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("clone", "Download")
    dialog.set_response_appearance("clone", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("clone")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        name = name_row.get_text().strip()
        if resp == "clone" and name:
            on_confirm(chosen["parent"], name)

    dialog.connect("response", _on_resp)
    dialog.present(parent)
