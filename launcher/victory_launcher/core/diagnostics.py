"""Crash & diagnostic report: one plain-text file of the logs and facts a maintainer asks for first.

Pure logic (no GTK): the caller passes a `runner` that executes a `HostCommand` on the host and
returns `(returncode, stdout)`, so tests can feed canned output. Everything that could identify
the user (home folder, user name) is replaced before the text is written.
"""

from __future__ import annotations

import datetime as _dt
import os
import re
import urllib.parse
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass, field
from pathlib import Path

from victory_launcher.core.commands import HostCommand, git_command
from victory_launcher.core.run_conf import parse_conf_values

# Where bug reports go. The RDNA 2/3 line becomes the main line of this repository.
ISSUES_REPO = "lobomfz/VIctory-xmem"
ISSUES_NEW_URL = f"https://github.com/{ISSUES_REPO}/issues/new"
FLUXER_NOTE = (
    "Prefer not to post logs in public? Send the report file in a private message to the "
    "maintainers on Fluxer instead."
)

# Keep the file easy to attach (GitHub allows 25 MB; this stays far below that).
LAST_LOG_TAIL_BYTES = 384 * 1024
OTHER_LOG_TAIL_BYTES = 64 * 1024
MAX_HIGHLIGHTS = 60
# GitHub refuses very long URLs; keep the prefilled issue body well under ~8 KB once encoded.
MAX_ISSUE_URL = 7000

Runner = Callable[[HostCommand], tuple[int, str]]

_HIGHLIGHT_RE = re.compile(
    r"(unhandled exception|unhandled page fault|page fault|segmentation fault|sigsegv|sigabrt|"
    r"title hang watchdog:|hang watch:|"
    r"panicked at|\bpanic\b|fatal|device[_ ]lost|vk_error|gpu reset|ring \S+ timeout|"
    r"amdgpu.*(?:error|fault|timeout|reset)|out of memory|oom-kill|killed process|core dumped|"
    r"\bstop:|the game is built from an older version|not enough free memory|exited with code [1-9]|no game:|^err:|\berror:)",
    re.IGNORECASE,
)


_DRM_PANIC_REGISTRATION_RE = re.compile(
    r"\[drm\]\s+Registered \d+ planes? with drm panic\s*$", re.IGNORECASE
)


_PLAY_EXIT_RE = re.compile(r"=== VIctory Play(?: \(gamescope\))? exited with code [1-9][0-9]* ===", re.IGNORECASE)
_WINE_EXIT_RE = re.compile(r"^Wine exited with code [1-9][0-9]*\b", re.IGNORECASE)


_SYSRQ_HELP_RE = re.compile(r"(?:^|\s)sysrq:\s+HELP\s*:", re.IGNORECASE)


@dataclass
class DiagnosticReport:
    """The finished report text plus a short summary for the issue form."""

    text: str
    summary: dict[str, str] = field(default_factory=dict)
    highlights: list[str] = field(default_factory=list)


def redact(text: str, *, home: str = "", user: str = "") -> str:
    """Replace the home folder with `~` and the user name with `<user>`."""
    if home and home not in ("/", ""):
        text = text.replace(home.rstrip("/"), "~")
    if user and len(user) >= 3:
        text = re.sub(rf"(?<![A-Za-z0-9_.-]){re.escape(user)}(?![A-Za-z0-9_-])", "<user>", text)
    return text


def tail_file(path: Path, max_bytes: int) -> str:
    """Read at most the last `max_bytes` of `path`, starting at a whole line."""
    try:
        with path.open("rb") as fh:
            fh.seek(0, os.SEEK_END)
            size = fh.tell()
            start = max(0, size - max_bytes)
            fh.seek(start)
            data = fh.read()
    except OSError as exc:
        return f"(could not read {path.name}: {exc})"
    text = data.decode("utf-8", errors="replace")
    if start > 0:
        nl = text.find("\n")
        text = f"[… first {start + nl + 1:,} bytes left out …]\n" + text[nl + 1 :]
    return text


def find_highlights(lines: Iterable[str], limit: int = MAX_HIGHLIGHTS) -> list[str]:
    """Lines that look like crashes or errors, newest last, de-duplicated."""
    seen: set[str] = set()
    out: list[str] = []
    for line in lines:
        clean = line.rstrip()
        if (
            not clean
            or _DRM_PANIC_REGISTRATION_RE.search(clean)
            or _SYSRQ_HELP_RE.search(clean)
            or not _HIGHLIGHT_RE.search(clean)
        ):
            continue
        key = re.sub(r"\d+", "#", clean)[:200]
        if key in seen:
            continue
        seen.add(key)
        out.append(clean[:400])
    return out[-limit:]


def _section(title: str, body: str) -> str:
    bar = "=" * 78
    return f"\n{bar}\n== {title}\n{bar}\n{body.rstrip()}\n"


def _run(runner: Runner, cmd: HostCommand, *, max_lines: int = 0) -> str:
    try:
        code, out = runner(cmd)
    except Exception as exc:  # noqa: BLE001 - one failed probe must not lose the report
        return f"(failed: {exc})"
    out = out.rstrip()
    if max_lines and out.count("\n") >= max_lines:
        lines = out.splitlines()
        out = "\n".join(lines[-max_lines:])
        out = f"[… {len(lines) - max_lines} earlier lines left out …]\n{out}"
    if code != 0:
        return f"(exit {code})\n{out}" if out else f"(exit {code}, no output)"
    return out or "(no output)"


def _os_release(paths: Sequence[Path]) -> tuple[str, str]:
    for p in paths:
        try:
            text = p.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        pretty = ""
        for line in text.splitlines():
            if line.startswith("PRETTY_NAME="):
                pretty = line.split("=", 1)[1].strip().strip('"')
        return pretty, text
    return "", "(os-release not found)"


def recent_logs(run_dir: Path, limit: int = 12) -> list[Path]:
    """Newest `*.log` files in `local/run/` (symlinks such as last.log excluded)."""
    try:
        logs = [p for p in run_dir.glob("*.log") if p.is_file() and not p.is_symlink()]
    except OSError:
        return []
    logs.sort(key=lambda p: p.stat().st_mtime, reverse=True)
    return logs[:limit]


def report_filename(now: _dt.datetime | None = None) -> str:
    stamp = (now or _dt.datetime.now(_dt.timezone.utc)).strftime("%Y%m%d-%H%M%S")
    return f"xmem-diagnostic-{stamp}.txt"


def collect_report(
    repo: Path | None,
    *,
    runner: Runner,
    launcher_version: str,
    in_flatpak: bool,
    hardware_summary: Sequence[tuple[str, str]] = (),
    readiness_lines: Sequence[str] = (),
    gamescope_command: str = "",
    live_log: str = "",
    os_release_paths: Sequence[Path] = (Path("/run/host/os-release"), Path("/etc/os-release")),
    home: str | None = None,
    user: str | None = None,
    now: _dt.datetime | None = None,
) -> DiagnosticReport:
    """Gather everything into one text. Each probe is best-effort; failures are written down."""
    now = now or _dt.datetime.now(_dt.timezone.utc)
    home = os.path.expanduser("~") if home is None else home
    user = (os.environ.get("USER") or os.path.basename(home)) if user is None else user

    summary: dict[str, str] = {}
    parts: list[str] = []

    pretty, os_text = _os_release(os_release_paths)
    kernel = _run(runner, HostCommand(argv=("uname", "-srmo")))
    summary["Distribution"] = pretty or "unknown"
    summary["Kernel"] = kernel.splitlines()[0] if kernel else "unknown"
    summary["Xmemlauncher"] = f"{launcher_version} ({'Flatpak' if in_flatpak else 'from source'})"
    for key, value in hardware_summary:
        summary[key] = value

    # --- Repository facts ---
    repo_lines: list[str] = []
    if repo is None:
        repo_lines.append("No repository selected in the launcher.")
    else:
        try:
            runtime_config = parse_conf_values((repo / "run.conf").read_text(encoding="utf-8", errors="replace"))
        except FileNotFoundError:
            runtime_config = {}
        except OSError:
            runtime_config = None
        if runtime_config is None:
            summary["Proton override"] = "Unknown (run.conf unreadable)"
        else:
            summary["Proton override"] = runtime_config.get("PROTON") or (
                "System Wine" if runtime_config.get("USE_SYSTEM_WINE") == "1" else "Auto-detect"
            )
        repo_lines.append(f"Path:    {repo}")
        head = _run(runner, git_command(repo, "log", "-1", "--format=%h %s (%cI)"))
        branch = _run(runner, git_command(repo, "rev-parse", "--abbrev-ref", "HEAD"))
        summary["Commit"] = head.splitlines()[0] if head else "unknown"
        summary["Branch"] = branch.splitlines()[0] if branch else "unknown"
        repo_lines.append(f"Branch:  {branch}")
        repo_lines.append(f"Commit:  {head}")
        repo_lines.append("Remotes:\n" + _run(runner, git_command(repo, "remote", "-v")))
        repo_lines.append(
            "Changed files (git status --short):\n"
            + _run(runner, git_command(repo, "status", "--short"), max_lines=40)
        )
        for src in sorted(repo.glob("target/*/release/victory.source")) + sorted(
            repo.glob("target/release/victory.source")
        ):
            repo_lines.append(f"{src.relative_to(repo)}:\n{tail_file(src, 4096)}")

    # --- Highlights from the logs (gathered first, written at the top) ---
    log_texts: list[tuple[str, str]] = []
    newest_play: Path | None = None
    if repo is not None:
        run_dir = repo / "local" / "run"
        last = run_dir / "last.log"
        last_target: Path | None = None
        if last.exists():
            try:
                last_target = last.resolve()
            except OSError:
                last_target = None
            log_texts.append((f"local/run/last.log → {last_target.name if last_target else '?'}",
                              tail_file(last, LAST_LOG_TAIL_BYTES)))
        newest_play = next((p for p in recent_logs(run_dir) if p.name.startswith("play-")), None)
        if newest_play is not None and newest_play != last_target:
            log_texts.append((f"local/run/{newest_play.name} (newest play log)",
                              tail_file(newest_play, OTHER_LOG_TAIL_BYTES)))
    if live_log.strip():
        log_texts.append(("Launcher live output", live_log[-OTHER_LOG_TAIL_BYTES:]))

    kernel_log = _run(
        runner,
        HostCommand(argv=("sh", "-c", "journalctl -k -b --no-pager -o short-iso 2>&1 | "
                          "grep -iE 'amdgpu|drm|gpu|ring|oom|segfault' | tail -n 150")),
    )
    highlight_src: list[str] = []
    for _name, text in log_texts:
        highlight_src.extend(text.splitlines())
    # The play filename uses the host's local time, as does journalctl --since.
    # Preserve the full boot journal below, but only highlight current-session errors.
    if newest_play is not None:
        try:
            start = _dt.datetime.strptime(newest_play.name, "play-%Y%m%d-%H%M%S.log")
        except ValueError:
            pass
        else:
            session_kernel_log = _run(
                runner,
                HostCommand(argv=("sh", "-c",
                    'journalctl -k -b --no-pager -o short-iso --since "$1" 2>&1 | '
                    "grep -iE 'amdgpu|drm|gpu|ring|oom|segfault' | tail -n 150",
                    "sh", start.strftime("%Y-%m-%d %H:%M:%S"))),
            )
            highlight_src.extend(session_kernel_log.splitlines())
    highlights = [redact(h, home=home, user=user) for h in find_highlights(highlight_src)]

    # --- Assemble ---
    header = [
        "VIctory xmem diagnostic report",
        f"Created: {now.strftime('%Y-%m-%d %H:%M:%S')} UTC",
        f"Bugs:    {ISSUES_NEW_URL}",
        "",
        "Review this file before sharing it: home folder and user name are replaced, but",
        "paths of your own (such as the game folder) and log contents are kept.",
    ]
    parts.append("\n".join(header) + "\n")
    parts.append(_section("Summary", "\n".join(f"{k + ':':<14} {v}" for k, v in summary.items())))
    parts.append(_section(
        "Possible problems found in the logs",
        "\n".join(highlights) if highlights else "(no error-looking lines found)",
    ))
    if readiness_lines:
        parts.append(_section("Readiness checklist", "\n".join(readiness_lines)))
    parts.append(_section("Repository", "\n".join(repo_lines)))
    if repo is not None:
        conf = repo / "run.conf"
        parts.append(_section(
            "run.conf",
            tail_file(conf, 64 * 1024) if conf.is_file() else "(no run.conf: the defaults are used)",
        ))
    parts.append(_section(
        "Launch wrapper",
        gamescope_command or "(none: the game starts with ./run.sh play directly)",
    ))
    parts.append(_section("Operating system", f"Kernel: {kernel}\n{os_text}"))
    parts.append(_section("Vulkan (vulkaninfo --summary)",
                          _run(runner, HostCommand(argv=("vulkaninfo", "--summary")), max_lines=120)))
    parts.append(_section("Memory (free -m)", _run(runner, HostCommand(argv=("free", "-m")))))
    if repo is not None:
        parts.append(_section("Disk (df -h)", _run(runner, HostCommand(argv=("df", "-h", str(repo))))))
    parts.append(_section(
        "Versions",
        "\n".join(
            f"{name}: {(_run(runner, HostCommand(argv=argv)).splitlines() or [''])[0]}"
            for name, argv in (
                ("flatpak", ("flatpak", "--version")),
                ("gamescope", ("sh", "-c", "gamescope --version 2>&1 | head -n 1")),
                ("distrobox", ("distrobox", "version")),
            )
        ),
    ))
    parts.append(_section(
        "Running game sessions (um-*.scope)",
        _run(runner, HostCommand(argv=("systemctl", "--user", "list-units", "--no-legend", "--plain", "um-*.scope"))),
    ))
    parts.append(_section("Kernel messages about the GPU and memory (this boot)", kernel_log))
    parts.append(_section(
        "Recent crashes (coredumpctl, last 2 days)",
        _run(runner, HostCommand(argv=("coredumpctl", "list", "--no-pager", "--since=-2d")), max_lines=25),
    ))
    if repo is not None:
        listing = []
        for p in recent_logs(repo / "local" / "run"):
            st = p.stat()
            when = _dt.datetime.fromtimestamp(st.st_mtime, _dt.timezone.utc).strftime("%Y-%m-%d %H:%M")
            listing.append(f"{when} UTC  {st.st_size:>12,} B  {p.name}")
        parts.append(_section("Logs in local/run", "\n".join(listing) or "(none yet)"))
    for name, text in log_texts:
        parts.append(_section(name, text))

    text = redact("".join(parts), home=home, user=user)
    summary = {k: redact(v, home=home, user=user) for k, v in summary.items()}
    return DiagnosticReport(text=text, summary=summary, highlights=highlights)


_GPU_JOURNAL_RE = re.compile(
    r"^(?P<time>\S+)\s+.*?\bkernel:\s+(?P<message>amdgpu\s+(?P<device>[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]):.*)$",
    re.IGNORECASE,
)
_GPU_RESET_RE = re.compile(r"\b(?:ring\s+\S+\s+reset|starting\s+\S+\s+ring reset|GPU (?:smu )?mode1 reset|GPU reset|MODE1 reset)\b", re.IGNORECASE)
_GPU_FAULT_RE = re.compile(r"\bpage fault\b", re.IGNORECASE)
_GPU_TIMEOUT_RE = re.compile(r"\bring\s+\S+\s+timeout\b", re.IGNORECASE)


def _gpu_incident_title(
    first: str, highlights: Sequence[str], *, index: int | None = None
) -> tuple[str, str]:
    """Prefer a nearby fault/timeout on the same adapter over its recovery message."""
    reset = _GPU_JOURNAL_RE.match(first)
    if reset is None or not _GPU_RESET_RE.search(reset["message"]):
        return first, first
    try:
        reset_at = _dt.datetime.fromisoformat(reset["time"])
    except ValueError:
        return first, first

    if index is None:
        index = next((i for i in range(len(highlights) - 1, -1, -1) if highlights[i] == first), 0)
    fault = timeout = None
    for line in reversed(highlights[:index]):
        entry = _GPU_JOURNAL_RE.match(line)
        if entry is None or entry["device"].lower() != reset["device"].lower():
            continue
        try:
            age = (reset_at - _dt.datetime.fromisoformat(entry["time"])).total_seconds()
        except (ValueError, TypeError):
            continue
        if not 0 <= age <= 10:
            continue
        if fault is None and _GPU_FAULT_RE.search(entry["message"]):
            fault = (line, entry["message"])
        if timeout is None and _GPU_TIMEOUT_RE.search(entry["message"]):
            timeout = (line, entry["message"])
    return fault or timeout or (first, reset["message"])


def build_issue_url(report: DiagnosticReport, *, filename: str) -> str:
    """Prefilled 'new issue' URL: summary table and the first error lines; the file is attached by hand."""
    title = "Crash report: "
    # Launcher and Wine exit-code lines are generic wrappers; prefer an actual preceding error.
    first_idx, first = next(
        (
            (i, line)
            for i in range(len(report.highlights) - 1, -1, -1)
            if not _PLAY_EXIT_RE.fullmatch((line := report.highlights[i]).strip())
            and not _WINE_EXIT_RE.match(line.strip())
        ),
        next(
            (
                (i, line)
                for i in range(len(report.highlights) - 1, -1, -1)
                if not _PLAY_EXIT_RE.fullmatch((line := report.highlights[i]).strip())
            ),
            (len(report.highlights) - 1, report.highlights[-1]) if report.highlights else (0, ""),
        ),
    )
    first, title_text = _gpu_incident_title(first, report.highlights, index=first_idx)
    title_text = title_text.strip()
    title += (title_text[:110] + "…") if len(title_text) > 110 else (title_text or "describe what happened")

    def body_for(n_highlights: int) -> str:
        rows = "\n".join(f"| {k} | {v.replace('|', '/')} |" for k, v in report.summary.items())
        lines = [
            "### What happened",
            "<!-- What did you do, what did you expect, what happened instead? -->",
            "",
            "### System",
            "| | |",
            "|---|---|",
            rows,
            "",
        ]
        if n_highlights and report.highlights:
            recent = report.highlights[-n_highlights:]
            if first and first not in recent:
                recent = [first, *recent[-(n_highlights - 1):]]
            lines += ["### First error lines", "```", *recent, "```", ""]
        lines += [
            "### Diagnostic report",
            f"Drag `{filename}` (created by Xmemlauncher) into this box to attach it.",
            "",
            "_Created with Xmemlauncher's Create Diagnostic Report._",
        ]
        return "\n".join(lines)

    for n in (10, 5, 2, 0):
        url = f"{ISSUES_NEW_URL}?" + urllib.parse.urlencode(
            {"title": title, "body": body_for(n), "labels": "bug"}, quote_via=urllib.parse.quote
        )
        if len(url) <= MAX_ISSUE_URL:
            return url
    # Keep the attachment prompt even when the summary itself is too long.
    for prompt in (
        f"Attach the diagnostic report `{filename}` here. Full system details are in the file.",
        "Attach the diagnostic report created by Xmemlauncher here.",
    ):
        body = "### What happened\n\n### Diagnostic report\n" + prompt
        url = f"{ISSUES_NEW_URL}?" + urllib.parse.urlencode(
            {"title": title, "body": body, "labels": "bug"}, quote_via=urllib.parse.quote
        )
        if len(url) <= MAX_ISSUE_URL:
            return url
    return f"{ISSUES_NEW_URL}?" + urllib.parse.urlencode({"title": title}, quote_via=urllib.parse.quote)


def write_report(report: DiagnosticReport, out_dir: Path, filename: str) -> Path:
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / filename
    tmp = path.with_suffix(".tmp")
    tmp.write_text(report.text, encoding="utf-8")
    os.replace(tmp, path)
    return path
