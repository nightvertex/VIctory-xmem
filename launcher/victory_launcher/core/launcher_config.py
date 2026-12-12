"""Persistent launcher-only configuration stored in ~/.config/xmemlauncher/launcher.json.

Transparently migrates from legacy `~/.config/victory-launcher/launcher.json` if
present so upgrading from earlier builds preserves the recorded repository path,
distrobox choice, and declined hardware prompt without ever touching `run.conf`.
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass, field
from pathlib import Path


def legacy_config_path(home: Path | None = None) -> Path:
    """Return the previous config path used before the rename to Xmemlauncher."""
    base_home = home if home is not None else Path.home()
    return base_home / ".config" / "victory-launcher" / "launcher.json"


def default_config_path(home: Path | None = None) -> Path:
    """Return the host-shared launcher config path.

    Inside Flatpak with `--filesystem=host`, `$XDG_CONFIG_HOME` points inside
    `~/.var/app/<APP_ID>/config`, whereas `install-launcher.sh` runs on the host
    and writes to `~/.config/xmemlauncher/launcher.json`. Always prefer
    `$HOME/.config/xmemlauncher/launcher.json` unless overridden by
    `LAUNCHER_CONFIG_FILE` (for tests).
    """
    override = os.environ.get("LAUNCHER_CONFIG_FILE")
    if override:
        return Path(override)
    base_home = home if home is not None else Path.home()
    return base_home / ".config" / "xmemlauncher" / "launcher.json"


@dataclass
class LauncherConfig:
    """Launcher preferences stored outside the VIctory-xmem repository."""

    repo_path: str = ""
    distrobox_name: str = ""
    use_distrobox_for_build: bool = False
    nix_shell_file: str = ""
    declined_hardware_signature: str = ""
    declined_recommendation_revision: int = 0
    acknowledged_low_vram_notice_revision: int = 0
    last_launcher_version: str = ""
    gamescope: dict[str, object] = field(default_factory=dict)
    benchmark: dict[str, object] = field(default_factory=dict)
    revert_origin_branches: dict[str, str] = field(default_factory=dict)
    extra: dict[str, object] = field(default_factory=dict)

    @classmethod
    def load(cls, path: Path | None = None, *, home: Path | None = None) -> LauncherConfig:
        """Load launcher config from disk, falling back to legacy path if needed."""
        cfg_path = path if path is not None else default_config_path(home=home)
        read_path = cfg_path
        if not read_path.is_file() and path is None and not os.environ.get("LAUNCHER_CONFIG_FILE"):
            legacy = legacy_config_path(home=home)
            if legacy.is_file():
                read_path = legacy
        if not read_path.is_file():
            return cls()
        try:
            raw = json.loads(read_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return cls()
        if not isinstance(raw, dict):
            return cls()
        known_keys = {
            "repo_path",
            "distrobox_name",
            "use_distrobox_for_build",
            "nix_shell_file",
            "declined_hardware_signature",
            "declined_recommendation_revision",
            "acknowledged_low_vram_notice_revision",
            "last_launcher_version",
            "gamescope",
            "benchmark",
            "revert_origin_branches",
        }
        extra = {k: v for k, v in raw.items() if k not in known_keys}
        raw_reverts = raw.get("revert_origin_branches")
        revert_map = (
            {str(k): str(v) for k, v in raw_reverts.items() if str(k) and str(v)}
            if isinstance(raw_reverts, dict)
            else {}
        )
        def _int_field(name: str) -> int:
            val = raw.get(name, 0)
            if isinstance(val, bool):
                return 0
            try:
                return max(0, int(val))
            except (TypeError, ValueError):
                return 0

        return cls(
            repo_path=str(raw.get("repo_path", "") or ""),
            distrobox_name=str(raw.get("distrobox_name", "") or ""),
            use_distrobox_for_build=bool(raw.get("use_distrobox_for_build", False)),
            nix_shell_file=raw["nix_shell_file"] if isinstance(raw.get("nix_shell_file"), str) else "",
            declined_hardware_signature=str(raw.get("declined_hardware_signature", "") or ""),
            declined_recommendation_revision=_int_field("declined_recommendation_revision"),
            acknowledged_low_vram_notice_revision=_int_field("acknowledged_low_vram_notice_revision"),
            last_launcher_version=str(raw.get("last_launcher_version", "") or ""),
            gamescope=dict(raw["gamescope"]) if isinstance(raw.get("gamescope"), dict) else {},
            benchmark=dict(raw["benchmark"]) if isinstance(raw.get("benchmark"), dict) else {},
            revert_origin_branches=revert_map,
            extra=extra,
        )

    def save(self, path: Path | None = None, *, home: Path | None = None) -> Path:
        """Atomically save launcher config, preserving unknown keys."""
        cfg_path = path if path is not None else default_config_path(home=home)
        cfg_path.parent.mkdir(parents=True, exist_ok=True)
        payload: dict[str, object] = dict(self.extra)
        payload["repo_path"] = self.repo_path
        payload["distrobox_name"] = self.distrobox_name
        payload["use_distrobox_for_build"] = self.use_distrobox_for_build
        payload["nix_shell_file"] = self.nix_shell_file
        payload["declined_hardware_signature"] = self.declined_hardware_signature
        if self.declined_recommendation_revision:
            payload["declined_recommendation_revision"] = self.declined_recommendation_revision
        if self.acknowledged_low_vram_notice_revision:
            payload["acknowledged_low_vram_notice_revision"] = self.acknowledged_low_vram_notice_revision
        if self.last_launcher_version:
            payload["last_launcher_version"] = self.last_launcher_version
        if self.gamescope:
            payload["gamescope"] = dict(self.gamescope)
        if self.benchmark:
            payload["benchmark"] = dict(self.benchmark)
        if self.revert_origin_branches:
            payload["revert_origin_branches"] = dict(self.revert_origin_branches)
        tmp = cfg_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.replace(tmp, cfg_path)
        return cfg_path


def validate_repo_dir(path: str | Path) -> tuple[bool, str]:
    """Check whether `path` is a valid VIctory-xmem repository checkout."""
    if not path:
        return False, "No repository folder selected."
    repo = Path(path).expanduser()
    if not repo.is_dir():
        return False, f"Folder does not exist: {repo}"
    if not (repo / "run.sh").is_file():
        return False, f"Missing run.sh in {repo}"
    if not (repo / "run.conf.default").is_file():
        return False, f"Missing run.conf.default in {repo}"
    return True, f"Valid VIctory-xmem checkout ({repo})"


def detect_repo_candidates(home: Path | None = None) -> list[Path]:
    """Return existing valid VIctory-xmem repository directories in common locations."""
    base_home = home if home is not None else Path.home()
    candidates = [
        Path.cwd(),
        base_home / "Games" / "VIctory-xmem",
        base_home / "Git" / "VIctory-xmem",
        base_home / "Git" / "VIctory-xmem-RDNA3",
        base_home / "git" / "VIctory-xmem",
        base_home / "src" / "VIctory-xmem",
        base_home / "VIctory-xmem",
        base_home / "VIctory-xmem-RDNA3",
    ]
    found: list[Path] = []
    seen: set[Path] = set()
    for cand in candidates:
        try:
            resolved = cand.resolve()
        except OSError:
            continue
        if resolved in seen:
            continue
        ok, _ = validate_repo_dir(resolved)
        if ok:
            seen.add(resolved)
            found.append(resolved)
    return found
