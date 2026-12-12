"""Host command execution, D-Bus host-access probe, live streaming, and host queries.

Inside Flatpak (`/.flatpak-info` exists), every host script and tool executes
via `flatpak-spawn --host` (argv lists only, never `--watch-bus`). Outside
Flatpak, commands execute directly via `subprocess`.
"""

from __future__ import annotations

import functools
import logging
import os
import signal
import subprocess
import threading
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from victory_launcher.core.commands import (
    HostCommand,
    git_command,
    host_access_granted,
    list_active_scopes_command,
    open_path_command,
    parse_active_scopes,
    parse_distrobox_list,
    stop_scopes_command,
    which_command,
)
from victory_launcher.core.hardware import (
    HardwareProfile,
    build_hardware_profile,
    scan_sysfs_drm,
)
from victory_launcher.core.readiness import compute_source_id_from_rev_parse
from victory_launcher.core.updates import (
    UpdateStatus,
    can_safely_fast_forward,
    classify_update_check,
    parse_ls_remote_sha,
    parse_upstream_ref,
)
from victory_launcher.core.version_control import (
    BranchCatalogState,
    CommitInfo,
    VersionHistoryState,
    add_remote_branch_command,
    build_branch_catalog,
    detect_changed_setup_steps,
    parse_commit_line,
    parse_ls_remote_heads,
    resolve_channel_remote,
)

log = logging.getLogger(__name__)

_FLATPAK_NAME = "org.freedesktop.Flatpak"
_DEVELOPMENT_PATH = "/org/freedesktop/Flatpak/Development"
_DEVELOPMENT_INTERFACE = "org.freedesktop.Flatpak.Development"


@functools.cache
def in_flatpak() -> bool:
    """Return True when running inside a Flatpak sandbox."""
    return Path("/.flatpak-info").exists()


@functools.cache
def probe_host_access() -> bool:
    """Probe whether `flatpak-spawn --host` is permitted (Dailies opener.py pattern)."""
    if not in_flatpak():
        return True
    try:
        import gi

        gi.require_version("Gio", "2.0")
        from gi.repository import Gio, GLib

        error_name: str | None = None
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            bus.call_sync(
                _FLATPAK_NAME,
                _DEVELOPMENT_PATH,
                _DEVELOPMENT_INTERFACE,
                "HostCommand",
                None,
                None,
                Gio.DBusCallFlags.NONE,
                2000,
                None,
            )
        except GLib.Error as exc:
            error_name = Gio.DBusError.get_remote_error(exc)
            log.debug("HostCommand probe error: %s", exc.message)
        return host_access_granted(error_name)
    except Exception:
        # Fallback smoke test if GI bus probe is unavailable.
        res = run_sync(HostCommand(argv=("true",)), timeout=5)
        return res.returncode == 0


@dataclass(frozen=True)
class CommandResult:
    """Captured result of a short host command."""

    returncode: int
    stdout: str
    stderr: str


def run_sync(cmd: HostCommand, *, timeout: float = 15.0) -> CommandResult:
    """Run a short host command synchronously and capture stdout/stderr."""
    flatpak = in_flatpak()
    argv = cmd.to_spawn_argv(in_flatpak=flatpak)
    env = None
    cwd = None
    if not flatpak:
        cwd = str(cmd.cwd) if cmd.cwd is not None else None
        if cmd.env:
            env = dict(os.environ)
            env.update(cmd.env)
    try:
        proc = subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            timeout=timeout,
            check=False,
        )
        return CommandResult(proc.returncode, proc.stdout, proc.stderr)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return CommandResult(127, "", str(exc))


class StreamingTask:
    """Runs one long-lived host command in a background thread and streams output lines."""

    def __init__(
        self,
        label: str,
        cmd: HostCommand,
        *,
        on_line: Callable[[str], None],
        on_exit: Callable[[int], None],
    ) -> None:
        self.label = label
        self.cmd = cmd
        self._on_line = on_line
        self._on_exit = on_exit
        self._proc: subprocess.Popen[str] | None = None
        self._lock = threading.Lock()
        self._thread: threading.Thread | None = None

    @property
    def is_running(self) -> bool:
        with self._lock:
            return self._proc is not None and self._proc.poll() is None

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, name=f"task-{self.label}", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        flatpak = in_flatpak()
        argv = self.cmd.to_spawn_argv(in_flatpak=flatpak)
        env = None
        cwd = None
        start_new_session = not flatpak
        if not flatpak:
            cwd = str(self.cmd.cwd) if self.cmd.cwd is not None else None
            if self.cmd.env:
                env = dict(os.environ)
                env.update(self.cmd.env)
        try:
            proc = subprocess.Popen(
                argv,
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                errors="replace",
                bufsize=1,
                start_new_session=start_new_session,
            )
        except OSError as exc:
            self._on_line(f"[launcher] Failed to start {self.label}: {exc}\n")
            self._on_exit(127)
            return

        with self._lock:
            self._proc = proc

        assert proc.stdout is not None
        try:
            for line in proc.stdout:
                self._on_line(line)
        except OSError:
            pass
        code = proc.wait()
        with self._lock:
            self._proc = None
        self._on_exit(code)

    def terminate(self) -> None:
        """Ask the spawned process (or its process group) to terminate cleanly."""
        with self._lock:
            proc = self._proc
        if proc is None or proc.poll() is not None:
            return
        try:
            if not in_flatpak():
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            else:
                proc.terminate()
        except OSError:
            try:
                proc.terminate()
            except OSError:
                pass


def query_active_scopes() -> list[str]:
    """Return active `um-*.scope` systemd user units on the host."""
    res = run_sync(list_active_scopes_command(), timeout=5.0)
    if res.returncode != 0:
        return []
    return parse_active_scopes(res.stdout)


def stop_active_scopes(units: list[str] | None = None) -> tuple[bool, str]:
    """Cleanly stop active `um-*.scope` units on the host via `systemctl --user stop`."""
    target = units if units is not None else query_active_scopes()
    if not target:
        return True, "No active VIctory scope running."
    res = run_sync(stop_scopes_command(target), timeout=15.0)
    if res.returncode == 0:
        return True, f"Stopped {', '.join(target)}"
    return False, res.stderr.strip() or f"systemctl stop exited with {res.returncode}"


def query_expected_source_id(repo: Path) -> str:
    """Compute `tools/built.sh::source_id` via read-only `git rev-parse`."""
    res = run_sync(
        git_command(
            repo,
            "rev-parse",
            "HEAD:crates",
            "HEAD:apps",
            "HEAD:Cargo.toml",
            "HEAD:Cargo.lock",
            "HEAD:rust-toolchain.toml",
        ),
        timeout=8.0,
    )
    if res.returncode != 0:
        return ""
    return compute_source_id_from_rev_parse(res.stdout)


def query_distroboxes() -> list[str]:
    """Detect available host distrobox containers (empty list if none)."""
    res = run_sync(HostCommand(argv=("distrobox", "list")), timeout=8.0)
    if res.returncode != 0:
        return []
    return parse_distrobox_list(res.stdout)


def host_has_native_build_tools() -> bool:
    """Return True if host PATH has `cargo` and `clang-cl` natively."""
    res = run_sync(
        HostCommand(argv=("sh", "-c", "command -v cargo >/dev/null && command -v clang-cl >/dev/null")),
        timeout=5.0,
    )
    return res.returncode == 0


def detect_host_hardware(*, fallback_resolution: str = "") -> HardwareProfile:
    """Collect host hardware info (sysfs DRM + /proc + vulkaninfo + lspci)."""
    cards, modes = scan_sysfs_drm()
    try:
        cpuinfo = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace")
    except OSError:
        cpuinfo = ""
    try:
        meminfo = Path("/proc/meminfo").read_text(encoding="utf-8", errors="replace")
    except OSError:
        meminfo = ""

    vk_res = run_sync(HostCommand(argv=("vulkaninfo", "--summary")), timeout=8.0)
    lspci_res = run_sync(HostCommand(argv=("lspci", "-nn")), timeout=5.0)

    return build_hardware_profile(
        cards=cards,
        connected_modes=modes,
        cpuinfo_text=cpuinfo,
        meminfo_text=meminfo,
        vulkaninfo_text=vk_res.stdout if vk_res.returncode == 0 else "",
        lspci_text=lspci_res.stdout if lspci_res.returncode == 0 else "",
        fallback_resolution=fallback_resolution,
    )


_COMMIT_FMT = "%H%x1f%h%x1f%cs%x1f%s"
_REVISION_DIFF_PATHS: tuple[str, ...] = (
    "crates/victory-shader/src/lib.rs",
    "crates/victory-shader/src/fork.rs",
    "crates/victory-shader/src/emit/shader.rs",
    "crates/victory-gpu/src/pipeline/known.rs",
)


def _query_commit_info(repo: Path, ref: str) -> CommitInfo | None:
    res = run_sync(
        git_command(repo, "show", "-s", f"--format={_COMMIT_FMT}", ref),
        timeout=5.0,
    )
    if res.returncode != 0:
        return None
    return parse_commit_line(res.stdout)


def _resolve_return_branch(repo: Path, saved_return_branch: str = "") -> str:
    """Resolve which local branch a detached rollback should return to."""
    if saved_return_branch:
        chk = run_sync(
            git_command(repo, "show-ref", "--verify", "--quiet", f"refs/heads/{saved_return_branch}"),
            timeout=5.0,
        )
        if chk.returncode == 0:
            return saved_return_branch

    # Otherwise prefer a local branch whose history contains HEAD (preferring `main`).
    branches_res = run_sync(
        git_command(repo, "for-each-ref", "--format=%(refname:short)", "refs/heads/"),
        timeout=5.0,
    )
    if branches_res.returncode != 0:
        return ""
    branches = [b.strip() for b in branches_res.stdout.splitlines() if b.strip()]
    if not branches:
        return ""

    ordered = (["main"] if "main" in branches else []) + [b for b in branches if b != "main"]
    best_branch = ""
    best_distance: int | None = None
    for branch in ordered:
        anc = run_sync(
            git_command(repo, "merge-base", "--is-ancestor", "HEAD", f"refs/heads/{branch}"),
            timeout=5.0,
        )
        if anc.returncode != 0:
            continue
        cnt = run_sync(
            git_command(repo, "rev-list", "--count", f"HEAD..refs/heads/{branch}"),
            timeout=5.0,
        )
        try:
            dist = int(cnt.stdout.strip()) if cnt.returncode == 0 else 0
        except ValueError:
            dist = 0
        if branch == "main":
            return "main"
        if best_distance is None or dist < best_distance:
            best_distance = dist
            best_branch = branch
    return best_branch


def query_version_history(repo: Path, *, saved_return_branch: str = "") -> VersionHistoryState:
    """Query current commit, `HEAD~1`, rollback depth, and clean-tree state (read-only)."""
    head = _query_commit_info(repo, "HEAD")
    if head is None:
        return VersionHistoryState()

    parent = _query_commit_info(repo, "HEAD~1")
    branch_res = run_sync(git_command(repo, "symbolic-ref", "--short", "HEAD"), timeout=5.0)
    current_branch = branch_res.stdout.strip() if branch_res.returncode == 0 else ""

    shallow_res = run_sync(git_command(repo, "rev-parse", "--is-shallow-repository"), timeout=5.0)
    is_shallow = shallow_res.returncode == 0 and shallow_res.stdout.strip().lower() == "true"

    clean, reason = check_clean_for_pull(repo)

    return_branch = ""
    return_target: CommitInfo | None = None
    commits_behind = 0
    if not current_branch:
        return_branch = _resolve_return_branch(repo, saved_return_branch)
        if return_branch:
            return_target = _query_commit_info(repo, f"refs/heads/{return_branch}")
            cnt_res = run_sync(
                git_command(repo, "rev-list", "--count", f"HEAD..refs/heads/{return_branch}"),
                timeout=5.0,
            )
            if cnt_res.returncode == 0:
                try:
                    commits_behind = int(cnt_res.stdout.strip())
                except ValueError:
                    commits_behind = 0

    return VersionHistoryState(
        head=head,
        parent=parent,
        current_branch=current_branch,
        return_branch=return_branch,
        return_target=return_target,
        commits_behind_return=commits_behind,
        is_shallow=is_shallow,
        dirty_tracked=not clean,
        dirty_reason="" if clean else reason,
    )


def local_branch_exists(repo: Path, branch: str) -> bool:
    """Return True if `refs/heads/<branch>` exists locally."""
    res = run_sync(
        git_command(repo, "show-ref", "--verify", "--quiet", f"refs/heads/{branch}"),
        timeout=5.0,
    )
    return res.returncode == 0


def remote_tracking_ref_exists(repo: Path, remote: str, branch: str) -> bool:
    """Return True if `refs/remotes/<remote>/<branch>` exists locally."""
    res = run_sync(
        git_command(repo, "show-ref", "--verify", "--quiet", f"refs/remotes/{remote}/{branch}"),
        timeout=5.0,
    )
    return res.returncode == 0


def ensure_remote_branch_refspec(repo: Path, remote: str, branch: str) -> None:
    """Ensure `<remote>`'s fetch refspec covers `<branch>` (needed on `--single-branch` clones)."""
    cfg = run_sync(git_command(repo, "config", "--get-all", f"remote.{remote}.fetch"), timeout=5.0)
    if cfg.returncode == 0:
        for line in cfg.stdout.splitlines():
            spec = line.strip()
            if "refs/heads/*:" in spec or f"refs/heads/{branch}:" in spec:
                return
    try:
        run_sync(add_remote_branch_command(repo, remote, branch), timeout=5.0)
    except ValueError:
        return


def can_fast_forward_to_ref(repo: Path, target_ref: str) -> bool:
    """Return True when `HEAD` is a strict ancestor of `target_ref` (safe `--ff-only`)."""
    head_res = run_sync(git_command(repo, "rev-parse", "HEAD"), timeout=5.0)
    tgt_res = run_sync(git_command(repo, "rev-parse", target_ref), timeout=5.0)
    if head_res.returncode != 0 or tgt_res.returncode != 0:
        return False
    head_sha = head_res.stdout.strip()
    tgt_sha = tgt_res.stdout.strip()
    if not head_sha or not tgt_sha or head_sha == tgt_sha:
        return False
    anc = run_sync(
        git_command(repo, "merge-base", "--is-ancestor", head_sha, tgt_sha),
        timeout=5.0,
    )
    return anc.returncode == 0


def query_branch_catalog(
    repo: Path,
    *,
    check_remote: bool = True,
    cached_remote_heads: dict[str, str] | None = None,
) -> BranchCatalogState:
    """Discover curated release channels (`main`, `test`, `unstable`) plus active branch."""
    head_res = run_sync(git_command(repo, "rev-parse", "--verify", "--quiet", "HEAD"), timeout=5.0)
    if head_res.returncode != 0:
        return BranchCatalogState()

    branch_res = run_sync(git_command(repo, "symbolic-ref", "--short", "HEAD"), timeout=5.0)
    current_branch = branch_res.stdout.strip() if branch_res.returncode == 0 else ""
    is_detached = not current_branch

    local_res = run_sync(
        git_command(repo, "for-each-ref", "--format=%(refname:short)", "refs/heads/"),
        timeout=5.0,
    )
    local_branches = (
        [b.strip() for b in local_res.stdout.splitlines() if b.strip()]
        if local_res.returncode == 0
        else []
    )

    remotes_res = run_sync(git_command(repo, "remote"), timeout=5.0)
    remotes = (
        [r.strip() for r in remotes_res.stdout.splitlines() if r.strip()]
        if remotes_res.returncode == 0
        else []
    )
    remote = resolve_channel_remote(remotes)

    local_remote_refs: list[str] = []
    if remote:
        prefix = f"{remote}/"
        rrefs_res = run_sync(
            git_command(repo, "for-each-ref", "--format=%(refname:short)", f"refs/remotes/{remote}/"),
            timeout=5.0,
        )
        if rrefs_res.returncode == 0:
            for line in rrefs_res.stdout.splitlines():
                ref = line.strip()
                if ref.startswith(prefix) and ref != f"{prefix}HEAD":
                    local_remote_refs.append(ref[len(prefix) :])

    remote_heads: dict[str, str] = dict(cached_remote_heads) if cached_remote_heads else {}
    remote_checked = bool(cached_remote_heads)
    if check_remote and remote:
        ls_res = run_sync(git_command(repo, "ls-remote", "--heads", remote), timeout=12.0)
        if ls_res.returncode == 0:
            remote_heads = parse_ls_remote_heads(ls_res.stdout)
            remote_checked = True

    return build_branch_catalog(
        remote=remote,
        current_branch=current_branch,
        is_detached=is_detached,
        remote_heads=remote_heads,
        local_branches=local_branches,
        local_remote_refs=local_remote_refs,
        remote_checked=remote_checked,
    )


def preview_checkout_impact(repo: Path, target_ref: str) -> list[str]:
    """Predict which setup/build/cache steps switching from `HEAD` to `target_ref` affects."""
    names_res = run_sync(
        git_command(repo, "diff", "--name-only", "HEAD", target_ref),
        timeout=8.0,
    )
    if names_res.returncode != 0:
        return []
    changed_paths = [line.strip() for line in names_res.stdout.splitlines() if line.strip()]
    if not changed_paths:
        return []

    setup_diff = ""
    if "setup.sh" in changed_paths:
        sd = run_sync(
            git_command(repo, "diff", "-U0", "HEAD", target_ref, "--", "setup.sh"),
            timeout=8.0,
        )
        if sd.returncode == 0:
            setup_diff = sd.stdout

    rev_files = [p for p in _REVISION_DIFF_PATHS if p in changed_paths]
    rev_diff = ""
    if rev_files:
        rd = run_sync(
            git_command(repo, "diff", "-U0", "HEAD", target_ref, "--", *rev_files),
            timeout=8.0,
        )
        if rd.returncode == 0:
            rev_diff = rd.stdout

    return detect_changed_setup_steps(
        changed_paths,
        setup_sh_diff=setup_diff,
        revision_diff=rev_diff,
    )


def check_repo_updates(repo: Path, *, saved_return_branch: str = "") -> UpdateStatus:
    """Run a non-destructive `git ls-remote` check against the checkout's upstream branch."""
    head_res = run_sync(git_command(repo, "rev-parse", "HEAD"), timeout=8.0)
    if head_res.returncode != 0:
        return classify_update_check(
            local_sha="",
            local_branch="",
            tracking_ref="",
            remote_sha="",
            ls_remote_ok=False,
        )
    local_sha = head_res.stdout.strip()

    branch_res = run_sync(git_command(repo, "symbolic-ref", "--short", "HEAD"), timeout=5.0)
    local_branch = branch_res.stdout.strip() if branch_res.returncode == 0 else ""

    return_branch = ""
    commits_behind_branch = 0
    if not local_branch:
        return_branch = _resolve_return_branch(repo, saved_return_branch)
        if return_branch:
            cnt_res = run_sync(
                git_command(repo, "rev-list", "--count", f"HEAD..refs/heads/{return_branch}"),
                timeout=5.0,
            )
            if cnt_res.returncode == 0:
                try:
                    commits_behind_branch = int(cnt_res.stdout.strip())
                except ValueError:
                    commits_behind_branch = 0

    ref_branch = local_branch or return_branch
    up_target = "@{u}" if local_branch else (f"{return_branch}@{{u}}" if return_branch else "")
    tracking_ref = ""
    if up_target:
        up_res = run_sync(
            git_command(repo, "rev-parse", "--abbrev-ref", "--symbolic-full-name", up_target),
            timeout=5.0,
        )
        tracking_ref = up_res.stdout.strip() if up_res.returncode == 0 else ""
    if not tracking_ref and ref_branch:
        # Fallback: check if `origin/<branch>` or `fork/<branch>` exists in remotes.
        remotes_res = run_sync(git_command(repo, "remote"), timeout=5.0)
        remotes = [r.strip() for r in remotes_res.stdout.splitlines() if r.strip()]
        for preferred in ("origin", "fork"):
            if preferred in remotes:
                tracking_ref = f"{preferred}/{ref_branch}"
                break

    parsed = parse_upstream_ref(tracking_ref)
    if parsed is None:
        return classify_update_check(
            local_sha=local_sha,
            local_branch=local_branch,
            tracking_ref="",
            remote_sha="",
            ls_remote_ok=False,
            return_branch=return_branch,
            commits_behind_branch=commits_behind_branch,
        )
    remote_name, remote_branch = parsed
    ls_res = run_sync(
        git_command(repo, "ls-remote", remote_name, f"refs/heads/{remote_branch}"),
        timeout=15.0,
    )
    remote_sha = parse_ls_remote_sha(ls_res.stdout, remote_branch) if ls_res.returncode == 0 else ""

    remote_is_ancestor = False
    if remote_sha and remote_sha != local_sha:
        anc_res = run_sync(
            git_command(repo, "merge-base", "--is-ancestor", remote_sha, "HEAD"),
            timeout=5.0,
        )
        remote_is_ancestor = anc_res.returncode == 0

    return classify_update_check(
        local_sha=local_sha,
        local_branch=local_branch,
        tracking_ref=tracking_ref,
        remote_sha=remote_sha,
        ls_remote_ok=(ls_res.returncode == 0),
        ls_remote_error=ls_res.stderr,
        remote_is_ancestor_of_local=remote_is_ancestor,
        return_branch=return_branch,
        commits_behind_branch=commits_behind_branch,
    )


def check_clean_for_pull(repo: Path) -> tuple[bool, str]:
    """Check whether `repo` can safely fast-forward pull without risking tracked edits."""
    res = run_sync(git_command(repo, "status", "--porcelain"), timeout=8.0)
    if res.returncode != 0:
        return False, res.stderr.strip() or "Could not inspect git status."
    return can_safely_fast_forward(res.stdout)


def open_path(path: Path) -> tuple[bool, str]:
    """Open an existing file or folder on the host via `xdg-open`."""
    if not path.exists():
        return False, f"Path does not exist: {path}"
    cmd = open_path_command(path)
    argv = cmd.to_spawn_argv(in_flatpak=in_flatpak())
    try:
        subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError as exc:
        return False, f"Could not open {path.name}: {exc}"
    return True, str(path)


def open_directory(path: Path, *, create: bool = True) -> tuple[bool, str]:
    """Open `path` in the host desktop file manager (creating it first if requested)."""
    try:
        if create:
            path.mkdir(parents=True, exist_ok=True)
        elif not path.is_dir():
            return False, f"Folder does not exist: {path}"
    except OSError as exc:
        return False, f"Could not prepare folder {path}: {exc}"

    cmd = open_path_command(path)
    argv = cmd.to_spawn_argv(in_flatpak=in_flatpak())
    try:
        subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError as exc:
        return False, f"Could not open folder in file manager: {exc}"
    return True, str(path)


def query_gamescope() -> tuple[bool, str]:
    """Whether `gamescope` is on the host PATH, and its version when it says."""
    from victory_launcher.core.gamescope import parse_gamescope_version

    res = run_sync(which_command("gamescope"), timeout=5.0)
    if res.returncode != 0:
        return False, ""
    ver = run_sync(HostCommand(argv=("sh", "-c", "gamescope --version 2>&1 | head -n 3")), timeout=5.0)
    return True, parse_gamescope_version(ver.stdout)


def query_host_os() -> tuple[str, bool]:
    """(host os-release text, whether the host is an ostree/immutable image)."""
    res = run_sync(HostCommand(argv=("cat", "/etc/os-release")), timeout=5.0)
    text = res.stdout if res.returncode == 0 else ""
    ostree = run_sync(HostCommand(argv=("test", "-e", "/run/ostree-booted")), timeout=5.0).returncode == 0
    return text, ostree


def diagnostic_runner(cmd: HostCommand) -> tuple[int, str]:
    """Runner for core.diagnostics: stdout and stderr together, 20 s per probe."""
    res = run_sync(cmd, timeout=20.0)
    out = res.stdout
    if res.stderr.strip():
        out = f"{out}\n{res.stderr}" if out.strip() else res.stderr
    return res.returncode, out


_PORTAL_DOC_PREFIX = "/run/flatpak/doc/"


def is_flatpak_portal_path(path: Path | str) -> bool:
    """Return True when `path` is a sandbox-only `/run/flatpak/doc/...` FUSE mount."""
    text = str(path)
    return text == "/run/flatpak/doc" or text.startswith(_PORTAL_DOC_PREFIX)


def resolve_portal_path(path: Path) -> Path | None:
    """Resolve a Flatpak document-portal path (`/run/flatpak/doc/<id>/...`) to its real host path.

    Returns `path` unchanged for normal paths, the real host `Path` if resolution
    succeeds, or `None` if `path` is a `/run/flatpak/doc/` path that cannot be resolved (#950).
    """
    text = str(path)
    if not is_flatpak_portal_path(text):
        return path

    # 1. Preferred: FUSE extended attribute exposed by xdg-document-portal.
    try:
        raw = os.getxattr(text, "user.document-portal.host-path")
        resolved = raw.rstrip(b"\x00").decode("utf-8", errors="replace").strip()
        if resolved and not is_flatpak_portal_path(resolved):
            return Path(resolved)
    except OSError:
        pass

    # Extract `<doc_id>` and any relative suffix under `/run/flatpak/doc/<doc_id>/...`.
    rest = text[len(_PORTAL_DOC_PREFIX):].strip("/")
    parts = rest.split("/", 1) if rest else []
    doc_id = parts[0] if parts else ""
    rel_suffix = parts[1] if len(parts) > 1 else ""
    if not doc_id:
        return None

    # 2. D-Bus `org.freedesktop.portal.Documents.GetHostPaths([doc_id])`.
    try:
        import gi

        gi.require_version("Gio", "2.0")
        from gi.repository import Gio, GLib

        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        res = bus.call_sync(
            "org.freedesktop.portal.Documents",
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.Documents",
            "GetHostPaths",
            GLib.Variant("(as)", ([doc_id],)),
            None,
            Gio.DBusCallFlags.NONE,
            2000,
            None,
        )
        mapping = res.unpack()[0] if res is not None else {}
        host_bytes = mapping.get(doc_id)
        if isinstance(host_bytes, (bytes, bytearray)):
            origin = bytes(host_bytes).rstrip(b"\x00").decode("utf-8", errors="replace").strip()
        elif isinstance(host_bytes, str):
            origin = host_bytes.rstrip("\x00").strip()
        else:
            origin = ""
        if origin and not is_flatpak_portal_path(origin):
            origin_path = Path(origin)
            # GetHostPaths returns the exported host path (often already ending in rel_suffix).
            if rel_suffix and origin_path.name != rel_suffix and not str(origin_path).endswith("/" + rel_suffix):
                return origin_path / rel_suffix
            return origin_path
    except Exception:
        pass

    # 3. Host `flatpak document-info <doc_id>` fallback.
    info = run_sync(HostCommand(argv=("flatpak", "document-info", doc_id)), timeout=5.0)
    if info.returncode == 0:
        for line in info.stdout.splitlines():
            if line.lower().startswith("origin:"):
                origin = line.split(":", 1)[1].strip()
                if origin and not is_flatpak_portal_path(origin):
                    origin_path = Path(origin)
                    if rel_suffix and origin_path.name != rel_suffix and not str(origin_path).endswith("/" + rel_suffix):
                        return origin_path / rel_suffix
                    return origin_path
    return None


def check_game_dir(game_dir: str) -> bool:
    """Verify `game_scarlett_master.exe` exists in `game_dir`, checking on the host inside Flatpak (#950)."""
    cleaned = game_dir.strip()
    if not cleaned or is_flatpak_portal_path(cleaned):
        return False
    exe = Path(cleaned).expanduser() / "game_scarlett_master.exe"
    if exe.is_file():
        return True
    if in_flatpak():
        res = run_sync(HostCommand(argv=("test", "-f", str(exe))), timeout=5.0)
        return res.returncode == 0
    return False
