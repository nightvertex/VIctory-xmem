"""Shader & pipeline cache inspection and safe active-protected pruning.

Inspects `<repo>/local/cache/shaders/` and `<repo>/local/cache/pipelines/`:
- Counts translated shaders and `known-shaders.bin` / `known-pipelines.bin` sizes.
- Inspects `native-id.bin`, `warm-done.txt`, `warm-bad.txt`, `warm-refused.txt`.
- Lists every `native-*` pipeline cache directory with exact disk size, `.pso`
  count, and newest modification time.
- Identifies and strictly protects the ACTIVE cache folder (matched against
  recent run/warm log fingerprints and/or newest activity) so pruning can NEVER
  delete the active cache, non-`native-*` folders, symlinks, or paths outside
  `local/cache/pipelines/`.
"""

from __future__ import annotations

import os
import re
import shutil
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

_KEY_SUFFIX_RE = re.compile(r"-([0-9a-f]{16})$")
_LOG_FP_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bmade before \(([0-9a-f]{16})\)"),
    re.compile(r"\bnative-[A-Za-z0-9_+.-]+-([0-9a-f]{16})\b"),
)
_SHADER_LOG_TRANSLATOR_RE = re.compile(
    r"^translator\s+source=([0-9a-f]{32})\b.*\bhw_rt=(std|hwrt|hwrt-nolift)\b",
    re.MULTILINE,
)
_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;]*m")


def format_bytes(num_bytes: int) -> str:
    """Format byte counts cleanly in B / KiB / MiB / GiB."""
    if num_bytes < 1024:
        return f"{num_bytes} B"
    val = float(num_bytes)
    for unit in ("KiB", "MiB", "GiB", "TiB"):
        val /= 1024.0
        if val < 1024.0 or unit == "TiB":
            return f"{val:.2f} {unit}" if unit in ("GiB", "TiB") else f"{val:.1f} {unit}"
    return f"{num_bytes} B"


def _count_nonempty_lines(path: Path) -> int:
    if not path.is_file():
        return 0
    try:
        with path.open("r", encoding="utf-8", errors="replace") as fh:
            return sum(1 for line in fh if line.strip())
    except OSError:
        return 0


def _dir_stats(
    root: Path,
    *,
    suffix_filter: str | None = None,
    ignore_dotfiles: bool = False,
) -> tuple[int, int, float]:
    """Return `(total_bytes, matching_file_count, latest_mtime)` under `root` using fast scandir."""
    total_bytes = 0
    file_count = 0
    try:
        latest_mtime = os.stat(root).st_mtime
    except OSError:
        return 0, 0, 0.0

    stack = [str(root)]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as it:
                for entry in it:
                    if ignore_dotfiles and entry.name.startswith("."):
                        continue
                    try:
                        if entry.is_dir(follow_symlinks=False):
                            dm = entry.stat(follow_symlinks=False).st_mtime
                            if dm > latest_mtime:
                                latest_mtime = dm
                            stack.append(entry.path)
                        elif entry.is_file(follow_symlinks=False):
                            st = entry.stat(follow_symlinks=False)
                            total_bytes += st.st_size
                            if st.st_mtime > latest_mtime:
                                latest_mtime = st.st_mtime
                            if suffix_filter is None or entry.name.endswith(suffix_filter):
                                file_count += 1
                    except OSError:
                        continue
        except OSError:
            continue
    return total_bytes, file_count, latest_mtime


def detect_log_fingerprint_for_file(log_path: Path) -> str | None:
    """Return the last 16-hex pipeline fingerprint found near the top of `log_path`."""
    try:
        resolved = log_path.resolve()
        # Read first 64 KiB (startup warm summary lives near the top of play/warm logs).
        with resolved.open("r", encoding="utf-8", errors="replace") as fh:
            chunk = fh.read(65536)
    except OSError:
        return None
    # Exclude the prune-advisory line listing *older* pipeline folders so its
    # `native-*-<16hex>` entries are never mistaken for the active folder.
    filtered = "\n".join(
        line for line in chunk.splitlines() if "folders of pipelines of older keys" not in line
    )
    for pat in _LOG_FP_PATTERNS:
        matches = pat.findall(filtered)
        if matches:
            return matches[-1]
    return None


def detect_hwrt_shader_log_mtime(
    repo: Path,
    *,
    expected_source: str = "",
    hwrt_mode: str = "hwrt",
) -> float:
    """Return newest `shaders-*.log` mtime confirming an HWRT shader pass, or 0.0."""
    run_dir = repo / "local" / "run"
    if not run_dir.is_dir():
        return 0.0
    try:
        matched = sorted(run_dir.glob("shaders-*.log"), key=lambda p: p.stat().st_mtime, reverse=True)
    except OSError:
        return 0.0
    want_mode = hwrt_mode or "hwrt"
    for log_path in matched[:5]:
        try:
            text = _ANSI_ESCAPE_RE.sub("", log_path.read_text(encoding="utf-8", errors="replace"))
            m = _SHADER_LOG_TRANSLATOR_RE.search(text)
            if m:
                log_src, log_mode = m.group(1), m.group(2)
                if log_mode == want_mode and (not expected_source or log_src == expected_source):
                    return log_path.stat().st_mtime
                continue
            if want_mode == "hwrt" and (
                "compute programs with traversal loops:" in text
                or "the ray-tracing node test by the card's own instruction on=true" in text
            ):
                return log_path.stat().st_mtime
        except OSError:
            continue
    return 0.0


def detect_log_active_fingerprint(repo: Path) -> str | None:
    """Scan the newest play/warm log (tail/head) for the most recent 16-hex pipeline key."""
    run_dir = repo / "local" / "run"
    if not run_dir.is_dir():
        return None
    candidates: list[Path] = []
    last_log = run_dir / "last.log"
    if last_log.is_file():
        candidates.append(last_log)
    for pattern in ("warm-*.log", "play-*.log"):
        matched = sorted(run_dir.glob(pattern), key=lambda p: p.stat().st_mtime, reverse=True)
        candidates.extend(matched[:2])
    # Always inspect the most recently updated log first so a fresh `./run.sh warm`
    # log takes precedence over an older `last.log` from an earlier play session.
    candidates.sort(key=lambda p: p.stat().st_mtime, reverse=True)

    seen: set[Path] = set()
    for log_path in candidates:
        try:
            resolved = log_path.resolve()
        except OSError:
            continue
        if resolved in seen:
            continue
        seen.add(resolved)
        fp = detect_log_fingerprint_for_file(resolved)
        if fp:
            return fp
    return None


@dataclass(frozen=True)
class PipelineCacheFolder:
    """One `native-*` pipeline cache directory under `local/cache/pipelines/`."""

    name: str
    path: Path
    key_hash: str
    size_bytes: int
    pso_count: int
    last_modified: float
    is_active: bool
    active_reason: str = ""
    is_protected: bool = False
    protected_reason: str = ""

    @property
    def last_modified_iso(self) -> str:
        if self.last_modified <= 0:
            return "Unknown"
        return datetime.fromtimestamp(self.last_modified, tz=UTC).strftime("%Y-%m-%d %H:%M UTC")


@dataclass(frozen=True)
class CacheReport:
    """Full shader and pipeline cache summary for a VIctory-xmem checkout."""

    repo: Path
    shaders_dir_exists: bool
    shader_file_count: int
    shader_bytes: int
    known_shaders_exists: bool
    known_shaders_bytes: int
    known_pipelines_exists: bool
    known_pipelines_bytes: int
    native_id_exists: bool
    native_id_mtime: float
    warm_done_lines: int
    warm_bad_lines: int
    warm_refused_lines: int
    early_pipelines_lines: int
    seed_early_lines: int = 0
    pipeline_folders: tuple[PipelineCacheFolder, ...] = field(default_factory=tuple)

    @property
    def early_target_count(self) -> int:
        return max(self.early_pipelines_lines, self.seed_early_lines)

    @property
    def active_folder(self) -> PipelineCacheFolder | None:
        for folder in self.pipeline_folders:
            if folder.is_active:
                return folder
        return None

    @property
    def protected_folders(self) -> list[PipelineCacheFolder]:
        return [folder for folder in self.pipeline_folders if folder.is_active or folder.is_protected]

    @property
    def prunable_folders(self) -> list[PipelineCacheFolder]:
        return [
            folder
            for folder in self.pipeline_folders
            if not folder.is_active and not folder.is_protected
        ]

    @property
    def prunable_bytes(self) -> int:
        return sum(folder.size_bytes for folder in self.prunable_folders)

    @property
    def total_pipeline_bytes(self) -> int:
        return sum(folder.size_bytes for folder in self.pipeline_folders)

    @property
    def shaders_translated(self) -> bool:
        return self.shader_file_count > 0 or self.known_shaders_bytes > 0

    @property
    def pipelines_warmed(self) -> bool:
        active = self.active_folder
        return bool(active and active.pso_count > 0)


def inspect_cache(
    repo: Path,
    *,
    protected_folders: dict[str, str] | None = None,
    preferred_active_folder: str = "",
) -> CacheReport:
    """Inspect `<repo>/local/cache/` cleanly without modifying anything."""
    cache_dir = repo / "local" / "cache"
    shaders_dir = cache_dir / "shaders"
    pipelines_dir = cache_dir / "pipelines"

    shaders_exists = shaders_dir.is_dir()
    if shaders_exists:
        shader_bytes, shader_count, _ = _dir_stats(shaders_dir, ignore_dotfiles=True)
    else:
        shader_bytes, shader_count = 0, 0

    known_shaders = pipelines_dir / "known-shaders.bin"
    known_pipelines = pipelines_dir / "known-pipelines.bin"
    native_id = pipelines_dir / "native-id.bin"

    known_shaders_exists = known_shaders.is_file()
    known_shaders_bytes = known_shaders.stat().st_size if known_shaders_exists else 0
    known_pipelines_exists = known_pipelines.is_file()
    known_pipelines_bytes = known_pipelines.stat().st_size if known_pipelines_exists else 0
    native_id_exists = native_id.is_file()
    native_id_mtime = native_id.stat().st_mtime if native_id_exists else 0.0

    raw_folders: list[tuple[str, Path, str, int, int, float]] = []
    if pipelines_dir.is_dir():
        for entry in sorted(pipelines_dir.iterdir(), key=lambda p: p.name):
            # Strict rule matching crates/victory-gpu/src/pipeline/prepared.rs:57
            if not entry.name.startswith("native-"):
                continue
            if entry.is_symlink() or not entry.is_dir():
                continue
            size_b, pso_count, mtime = _dir_stats(entry, suffix_filter=".pso")
            m = _KEY_SUFFIX_RE.search(entry.name)
            key_hash = m.group(1) if m else entry.name
            raw_folders.append((entry.name, entry, key_hash, size_b, pso_count, mtime))

    # Sort newest activity first.
    raw_folders.sort(key=lambda item: item[5], reverse=True)

    # Determine the active protected folder:
    # 1. If the caller already knows the exact folder for the active mode (e.g. standard vs HWRT),
    #    prefer it when present and populated.
    # 2. Otherwise prefer a folder whose 16-hex fingerprint matches the newest play/warm log.
    # 3. Otherwise protect the newest `native-*` folder by modification time (matching
    #    native-id.bin activity / latest build).
    log_fp = detect_log_active_fingerprint(repo)
    active_name: str | None = None
    active_reason = ""
    extra_protected = protected_folders or {}
    if preferred_active_folder:
        for name, _path, key_hash, _size, pso_count, _mtime in raw_folders:
            if name == preferred_active_folder and pso_count > 0:
                active_name = name
                active_reason = extra_protected.get(name) or f"Active cache for current settings ({key_hash})"
                break
    if active_name is None and log_fp:
        for name, _path, key_hash, _size, _pso, _mtime in raw_folders:
            if key_hash == log_fp:
                active_name = name
                active_reason = f"Matches active fingerprint ({log_fp})"
                break
    if active_name is None and raw_folders:
        active_name = raw_folders[0][0]
        active_reason = (
            "Newest cache matching native-id.bin"
            if native_id_exists
            else "Newest pipeline cache folder"
        )

    folders = tuple(
        PipelineCacheFolder(
            name=name,
            path=path,
            key_hash=key_hash,
            size_bytes=size_b,
            pso_count=pso_count,
            last_modified=mtime,
            is_active=(name == active_name),
            active_reason=active_reason if name == active_name else "",
            is_protected=(name != active_name and name in extra_protected),
            protected_reason=extra_protected.get(name, "") if name != active_name else "",
        )
        for name, path, key_hash, size_b, pso_count, mtime in raw_folders
    )

    return CacheReport(
        repo=repo,
        shaders_dir_exists=shaders_exists,
        shader_file_count=shader_count,
        shader_bytes=shader_bytes,
        known_shaders_exists=known_shaders_exists,
        known_shaders_bytes=known_shaders_bytes,
        known_pipelines_exists=known_pipelines_exists,
        known_pipelines_bytes=known_pipelines_bytes,
        native_id_exists=native_id_exists,
        native_id_mtime=native_id_mtime,
        warm_done_lines=_count_nonempty_lines(pipelines_dir / "warm-done.txt"),
        warm_bad_lines=_count_nonempty_lines(pipelines_dir / "warm-bad.txt"),
        warm_refused_lines=_count_nonempty_lines(pipelines_dir / "warm-refused.txt"),
        early_pipelines_lines=_count_nonempty_lines(pipelines_dir / "early-pipelines.txt"),
        seed_early_lines=_count_nonempty_lines(repo / "config" / "early-pipelines.seed.txt"),
        pipeline_folders=folders,
    )


@dataclass(frozen=True)
class PruneResult:
    """Outcome of a safe old-cache prune operation."""

    removed: tuple[str, ...]
    skipped: tuple[tuple[str, str], ...]
    freed_bytes: int


def prune_old_pipeline_caches(
    repo: Path,
    *,
    folder_names: list[str] | None = None,
    game_running: bool = False,
    protected_folders: dict[str, str] | None = None,
    preferred_active_folder: str = "",
) -> PruneResult:
    """Safely delete non-active `native-*` pipeline cache folders.

    Safety invariants:
    - Refuses all deletions while the game or a warm process is running.
    - Re-inspects the repository fresh to identify the currently active and protected folders.
    - NEVER deletes the active or protected folders (e.g. standard + HWRT), even if explicitly passed in `folder_names`.
    - ONLY deletes real direct child directories of `<repo>/local/cache/pipelines/`
      whose name starts with `native-` and is not a symlink.
    """
    if game_running:
        return PruneResult(
            removed=(),
            skipped=(("*", "Cannot prune caches while the game or pipeline warming is running."),),
            freed_bytes=0,
        )

    report = inspect_cache(
        repo,
        protected_folders=protected_folders,
        preferred_active_folder=preferred_active_folder,
    )
    pipelines_root = (repo / "local" / "cache" / "pipelines").resolve()
    by_name = {folder.name: folder for folder in report.pipeline_folders}

    requested = (
        list(folder_names)
        if folder_names is not None
        else [folder.name for folder in report.prunable_folders]
    )

    removed: list[str] = []
    skipped: list[tuple[str, str]] = []
    freed_bytes = 0

    for name in requested:
        if "/" in name or "\\" in name or name in (".", "..") or not name.startswith("native-"):
            skipped.append((name, "Refused: not a valid native-* pipeline cache folder name."))
            continue
        folder = by_name.get(name)
        if folder is None:
            skipped.append((name, "Folder no longer exists."))
            continue
        if folder.is_active:
            skipped.append((name, "Protected: this is the active pipeline cache folder."))
            continue
        if folder.is_protected:
            reason = folder.protected_reason or "this pipeline cache folder is protected."
            skipped.append((name, f"Protected: {reason}"))
            continue
        candidate = folder.path
        if candidate.is_symlink() or not candidate.is_dir():
            skipped.append((name, "Refused: path is a symlink or not a directory."))
            continue
        try:
            resolved_parent = candidate.parent.resolve()
        except OSError as exc:
            skipped.append((name, f"Could not verify parent folder: {exc}"))
            continue
        if resolved_parent != pipelines_root:
            skipped.append((name, "Refused: path escapes local/cache/pipelines/."))
            continue
        try:
            shutil.rmtree(candidate)
            removed.append(name)
            freed_bytes += folder.size_bytes
        except OSError as exc:
            skipped.append((name, f"Delete failed: {exc}"))

    return PruneResult(
        removed=tuple(removed),
        skipped=tuple(skipped),
        freed_bytes=freed_bytes,
    )
