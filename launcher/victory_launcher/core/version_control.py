"""Repeatable one-commit version rollback and checkout impact analysis (pure stdlib, no GTK).

All rollback actions keep the user's named branch intact by stepping backward via
`git checkout --detach HEAD~1` (repeatable one commit at a time) while remembering
the origin branch so the user can return to it (or pull latest) with one click.
Never modifies `run.conf`, saves, or caches, and always refuses dirty tracked files.
"""

from __future__ import annotations

import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

from victory_launcher.core.commands import HostCommand, git_command

_UNIT_SEP = "\x1f"
_BRANCH_NAME_SAFE_RE = re.compile(r"^[A-Za-z0-9._/@+\-]+$")
_REMOTE_NAME_SAFE_RE = re.compile(r"^[A-Za-z0-9._\-]+$")

# Curated release channels shown on the Play & Status homescreen when present on the
# remote or locally. New channels (such as `unstable`) appear automatically once published
# on GitHub without requiring a launcher update.
CURATED_CHANNELS: tuple[tuple[str, str, str], ...] = (
    ("main", "Main (Stable)", "Default stable branch recommended for everyday play."),
    ("test", "Test", "Pre-release fixes and changes ready for testing before Main."),
    ("unstable", "Unstable", "Experimental work-in-progress changes; expect rougher edges."),
)


@dataclass(frozen=True)
class CommitInfo:
    """Short summary of one git commit."""

    sha: str
    short_sha: str
    date_iso: str
    subject: str

    @property
    def label(self) -> str:
        bits = [self.short_sha]
        if self.date_iso:
            bits.append(f"({self.date_iso})")
        if self.subject:
            bits.append(f"— {self.subject}")
        return " ".join(bits)


@dataclass(frozen=True)
class VersionHistoryState:
    """Current checkout version, rollback depth, and one-step revert availability."""

    head: CommitInfo | None = None
    parent: CommitInfo | None = None
    current_branch: str = ""
    return_branch: str = ""
    return_target: CommitInfo | None = None
    commits_behind_return: int = 0
    is_shallow: bool = False
    dirty_tracked: bool = False
    dirty_reason: str = ""

    @property
    def is_detached(self) -> bool:
        return self.head is not None and not self.current_branch

    @property
    def can_revert(self) -> bool:
        return self.head is not None and self.parent is not None

    @property
    def can_return_to_branch(self) -> bool:
        return bool(self.is_detached and self.return_branch)

    @property
    def summary_text(self) -> str:
        if self.head is None:
            return "Git history unavailable"
        if self.is_detached:
            if self.return_branch and self.commits_behind_return > 0:
                n = self.commits_behind_return
                noun = "commit" if n == 1 else "commits"
                prefix = f"Reverted {n} {noun} behind {self.return_branch} · "
            elif self.return_branch:
                prefix = f"Detached from {self.return_branch} · "
            else:
                prefix = "Detached HEAD · "
            return f"{prefix}{self.head.label}"
        return f"{self.current_branch} · {self.head.label}"

    @property
    def revert_unavailable_reason(self) -> str:
        if self.head is None:
            return "Not a git repository."
        if self.parent is not None:
            return ""
        if self.is_shallow:
            return "Shallow clone has no older commit in local history."
        return "Already at the oldest commit in local history."


def parse_commit_line(output: str) -> CommitInfo | None:
    """Parse `git show -s --format=%H%x1f%h%x1f%cs%x1f%s <ref>` output."""
    for raw_line in output.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(_UNIT_SEP, 3)
        if len(parts) < 2:
            continue
        sha = parts[0].strip().lower()
        short_sha = parts[1].strip().lower()
        date_iso = parts[2].strip() if len(parts) > 2 else ""
        subject = parts[3].strip() if len(parts) > 3 else ""
        if len(sha) != 40 or not all(c in "0123456789abcdef" for c in sha):
            continue
        return CommitInfo(
            sha=sha,
            short_sha=short_sha or sha[:7],
            date_iso=date_iso,
            subject=subject,
        )
    return None


def validate_branch_name(branch: str) -> str:
    """Validate a local branch name before passing it to `git checkout`."""
    cleaned = branch.strip()
    if (
        not cleaned
        or cleaned.startswith("-")
        or ".." in cleaned
        or cleaned.startswith("/")
        or cleaned.endswith("/")
        or not _BRANCH_NAME_SAFE_RE.match(cleaned)
    ):
        raise ValueError(f"Invalid branch name: {branch!r}")
    return cleaned


def validate_remote_name(remote: str) -> str:
    """Validate a git remote name before passing it to `git fetch` or `git merge`."""
    cleaned = remote.strip()
    if not cleaned or cleaned.startswith("-") or not _REMOTE_NAME_SAFE_RE.match(cleaned):
        raise ValueError(f"Invalid remote name: {remote!r}")
    return cleaned


@dataclass(frozen=True)
class BranchChannel:
    """One selectable release channel / branch for the homescreen branch switcher."""

    branch: str
    title: str
    description: str
    remote: str = ""
    available_on_remote: bool = False
    available_locally: bool = False
    remote_sha: str = ""
    is_curated: bool = True

    @property
    def remote_short(self) -> str:
        return self.remote_sha[:7] if self.remote_sha else ""

    @property
    def is_selectable(self) -> bool:
        return self.available_on_remote or self.available_locally


@dataclass(frozen=True)
class BranchCatalogState:
    """Discovered release channels (`main`, `test`, `unstable`, plus any active custom branch)."""

    remote: str = ""
    current_branch: str = ""
    is_detached: bool = False
    channels: tuple[BranchChannel, ...] = ()
    remote_checked: bool = False
    future_channels: tuple[str, ...] = ()

    def channel_for(self, branch: str) -> BranchChannel | None:
        for ch in self.channels:
            if ch.branch == branch:
                return ch
        return None

    @property
    def active_channel(self) -> BranchChannel | None:
        if self.is_detached or not self.current_branch:
            return None
        return self.channel_for(self.current_branch)


def parse_ls_remote_heads(output: str) -> dict[str, str]:
    """Parse `git ls-remote --heads <remote>` into `{branch_name: 40-hex-sha}`."""
    heads: dict[str, str] = {}
    prefix = "refs/heads/"
    for raw_line in output.splitlines():
        parts = raw_line.strip().split()
        if len(parts) < 2:
            continue
        sha, ref = parts[0].lower(), parts[1]
        if len(sha) != 40 or not all(c in "0123456789abcdef" for c in sha):
            continue
        if ref.startswith(prefix):
            name = ref[len(prefix) :]
            if name:
                heads[name] = sha
    return heads


def resolve_channel_remote(remotes: Sequence[str], preferred_remote: str = "") -> str:
    """Choose the git remote for release channels (prefers `origin`, then `preferred_remote`)."""
    cleaned = [r.strip() for r in remotes if r.strip()]
    if "origin" in cleaned:
        return "origin"
    if preferred_remote and preferred_remote in cleaned:
        return preferred_remote
    return cleaned[0] if cleaned else ""


def build_branch_catalog(
    *,
    remote: str,
    current_branch: str,
    is_detached: bool,
    remote_heads: Mapping[str, str],
    local_branches: Sequence[str],
    local_remote_refs: Sequence[str] = (),
    remote_checked: bool = False,
) -> BranchCatalogState:
    """Build the ordered list of selectable homescreen branches from remote and local refs."""
    local_set = {b.strip() for b in local_branches if b.strip()}
    cached_remote_set = {b.strip() for b in local_remote_refs if b.strip()}
    channels: list[BranchChannel] = []
    future: list[str] = []

    for branch, title, desc in CURATED_CHANNELS:
        on_remote = branch in remote_heads or branch in cached_remote_set
        on_local = branch in local_set
        if on_remote or on_local or (not is_detached and branch == current_branch):
            channels.append(
                BranchChannel(
                    branch=branch,
                    title=title,
                    description=desc,
                    remote=remote,
                    available_on_remote=on_remote,
                    available_locally=on_local,
                    remote_sha=remote_heads.get(branch, ""),
                    is_curated=True,
                )
            )
        else:
            future.append(branch)

    if current_branch and not is_detached and all(c.branch != current_branch for c in channels):
        on_remote = current_branch in remote_heads or current_branch in cached_remote_set
        channels.append(
            BranchChannel(
                branch=current_branch,
                title=f"Custom ({current_branch})",
                description="Custom local branch currently checked out in this repository.",
                remote=remote,
                available_on_remote=on_remote,
                available_locally=True,
                remote_sha=remote_heads.get(current_branch, ""),
                is_curated=False,
            )
        )

    return BranchCatalogState(
        remote=remote,
        current_branch=current_branch,
        is_detached=is_detached,
        channels=tuple(channels),
        remote_checked=remote_checked,
        future_channels=tuple(future),
    )


def revert_one_commit_command(repo: Path) -> HostCommand:
    """Build `git -C <repo> checkout --detach HEAD~1` (repeatable one-commit rollback)."""
    return git_command(repo, "checkout", "--detach", "HEAD~1")


def return_to_branch_command(repo: Path, branch: str) -> HostCommand:
    """Build `git -C <repo> checkout <branch>` to return from detached rollback state."""
    safe_branch = validate_branch_name(branch)
    return git_command(repo, "checkout", safe_branch)


def fetch_branch_command(repo: Path, remote: str, branch: str) -> HostCommand:
    """Build `git -C <repo> fetch --progress <remote> refs/heads/<branch>:refs/remotes/<remote>/<branch>`."""
    safe_remote = validate_remote_name(remote)
    safe_branch = validate_branch_name(branch)
    refspec = f"refs/heads/{safe_branch}:refs/remotes/{safe_remote}/{safe_branch}"
    return git_command(repo, "fetch", "--progress", safe_remote, refspec)


def add_remote_branch_command(repo: Path, remote: str, branch: str) -> HostCommand:
    """Build `git -C <repo> remote set-branches --add <remote> <branch>` for single-branch clones."""
    safe_remote = validate_remote_name(remote)
    safe_branch = validate_branch_name(branch)
    return git_command(repo, "remote", "set-branches", "--add", safe_remote, safe_branch)


def checkout_new_tracking_branch_command(repo: Path, remote: str, branch: str) -> HostCommand:
    """Build `git -C <repo> checkout -b <branch> --track <remote>/<branch>`."""
    safe_remote = validate_remote_name(remote)
    safe_branch = validate_branch_name(branch)
    return git_command(repo, "checkout", "-b", safe_branch, "--track", f"{safe_remote}/{safe_branch}")


def set_upstream_command(repo: Path, remote: str, branch: str) -> HostCommand:
    """Build `git -C <repo> branch --set-upstream-to=<remote>/<branch> <branch>`."""
    safe_remote = validate_remote_name(remote)
    safe_branch = validate_branch_name(branch)
    return git_command(repo, "branch", f"--set-upstream-to={safe_remote}/{safe_branch}", safe_branch)


def ff_merge_remote_branch_command(repo: Path, remote: str, branch: str) -> HostCommand:
    """Build `git -C <repo> merge --ff-only <remote>/<branch>`."""
    safe_remote = validate_remote_name(remote)
    safe_branch = validate_branch_name(branch)
    return git_command(repo, "merge", "--ff-only", f"{safe_remote}/{safe_branch}")


_SETUP_VAR_CHANGE_RE = re.compile(r"^[+-]\s*([A-Z0-9_]+)=", re.MULTILINE)
_SHADER_REV_CHANGE_RE = re.compile(
    r"^[+-]\s*(?:pub\s+)?const\s+(?:TRANSLATOR_VERSION|FORK_TRANSLATOR_REVISION|RECORDS_REVISION)\b",
    re.MULTILINE,
)
_PIPELINE_REV_CHANGE_RE = re.compile(
    r"^[+-]\s*(?:pub\s+)?const\s+(?:SHADOW_REVISION|DESCRIPTOR_ABI)\b",
    re.MULTILINE,
)

# Dependency order matching `setup.sh` and `readiness.py`.
STEP_ORDER: tuple[str, ...] = (
    "sdk",
    "dlls",
    "mesa",
    "vkd3d",
    "prefix",
    "fsr4",
    "xess",
    "build",
    "shaders",
    "warm",
)

STEP_HUMAN_LABELS: dict[str, str] = {
    "setup": "Full Setup (./setup.sh)",
    "sdk": "Windows SDK (./setup.sh sdk)",
    "dlls": "Core DLLs (./setup.sh dlls)",
    "mesa": "Rebuild Patched Mesa (./setup.sh mesa)",
    "vkd3d": "Rebuild vkd3d-proton (./setup.sh vkd3d)",
    "prefix": "Refresh Wine Prefix (./setup.sh prefix)",
    "fsr4": "Update AMD FSR 4 (./setup.sh fsr4)",
    "xess": "Update Intel XeSS (./setup.sh xess)",
    "build": "Rebuild VIctory (./build.sh build)",
    "shaders": "Translate Shaders (./run.sh shaders)",
    "warm": "Warm GPU Pipelines (./run.sh warm)",
}


def format_step_list(steps: Sequence[str]) -> str:
    """Format an ordered list of step ids into a short readable chain."""
    return " → ".join(STEP_HUMAN_LABELS.get(s, s) for s in steps)


def detect_changed_setup_steps(
    changed_paths: Sequence[str],
    *,
    setup_sh_diff: str = "",
    revision_diff: str = "",
) -> list[str]:
    """Predict which setup/build/cache steps a commit transition affects.

    Used both to preview impact before confirming Revert/Return and to track
    `setup.sh` download pins (such as `DXC`/`DXVK`/`XWIN`) whose archives are
    deleted after extraction.
    """
    needed: set[str] = set()
    for raw in changed_paths:
        path = raw.strip().replace("\\", "/")
        if not path:
            continue
        if path == "patches/mesa.patch" or (path.startswith("patches/mesa.") and path.endswith(".patch")):
            needed.add("mesa")
        elif path == "patches/vkd3d.patch" or (path.startswith("patches/vkd3d.") and path.endswith(".patch")):
            needed.add("vkd3d")
        elif (
            path.startswith("crates/")
            or path.startswith("apps/")
            or path in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml")
        ):
            needed.add("build")
            # Matches `crates/victory-shader/build.rs`: any `.rs` change under
            # `crates/victory-shader/src/` (except `emit/by_hash.rs` and
            # `emit/by_hash/*`) changes `VICTORY_SHADER_SOURCE_HASH`, invalidating
            # both translated shaders and the pipeline cache fingerprint.
            if (
                path.startswith("crates/victory-shader/src/")
                and path.endswith(".rs")
                and path != "crates/victory-shader/src/emit/by_hash.rs"
                and not path.startswith("crates/victory-shader/src/emit/by_hash/")
            ):
                needed.add("shaders")
                needed.add("warm")

    if setup_sh_diff:
        changed_vars = set(_SETUP_VAR_CHANGE_RE.findall(setup_sh_diff))
        if "XWIN" in changed_vars:
            needed.add("sdk")
        if changed_vars & {"DXC", "DXVK", "D3DCOMPILER"}:
            needed.add("dlls")
            if changed_vars & {"DXVK", "D3DCOMPILER"}:
                needed.add("prefix")
        if "MESA" in changed_vars or "RADV_BUILD_ID" in changed_vars:
            needed.add("mesa")
        if "RADV_BUILD_ID" in changed_vars:
            needed.add("warm")
        if "VKD3D" in changed_vars:
            needed.add("vkd3d")
        if changed_vars & {"FSR4", "FSR4_FG", "FSR4_DRIVER"}:
            needed.add("fsr4")
        if "XESS" in changed_vars:
            needed.add("xess")

    if revision_diff:
        if _SHADER_REV_CHANGE_RE.search(revision_diff):
            needed.add("shaders")
            needed.add("warm")
        if _PIPELINE_REV_CHANGE_RE.search(revision_diff):
            needed.add("warm")

    return [step for step in STEP_ORDER if step in needed]
