"""Pure argv builders for executing VIctory-xmem scripts and host tools.

Follows the Dailies and pindu-launcher conventions:
- Always build argument lists, never shell-interpolated strings from user data.
- Inside Flatpak, wrap host commands with `flatpak-spawn --host` (never
  `--watch-bus`, passing `--directory=` and `--env=` explicitly, terminated by
  `--`).
"""

from __future__ import annotations

import shlex
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

# Error returned by flatpak-session-helper when HostCommand is probed with empty args.
# Reaching the helper proves `--talk-name=org.freedesktop.Flatpak` is granted.
HELPER_REJECTED_ARGS = "org.freedesktop.DBus.Error.InvalidArgs"


@dataclass(frozen=True)
class HostCommand:
    """A host command represented as a safe argv list with optional cwd and env."""

    argv: tuple[str, ...]
    cwd: Path | None = None
    env: dict[str, str] = field(default_factory=dict)

    def to_spawn_argv(self, *, in_flatpak: bool) -> list[str]:
        """Build the final argv to execute directly or via `flatpak-spawn --host`."""
        if not in_flatpak:
            return list(self.argv)
        out = ["flatpak-spawn", "--host"]
        if self.cwd is not None:
            out.append(f"--directory={self.cwd}")
        for key in sorted(self.env):
            out.append(f"--env={key}={self.env[key]}")
        out.append("--")
        out.extend(self.argv)
        return out


def wrap_nix_shell(cmd: HostCommand, shell_file: str) -> HostCommand:
    """Run an explicitly selected Nix expression, preserving cwd and argv."""
    if not shell_file:
        return cmd
    path = Path(shell_file).expanduser()
    if not path.is_absolute():
        path = (cmd.cwd or Path.cwd()) / path
    # nix-shell --run takes a shell string; quote every argument independently.
    # Preserve the script's environment even if the shell hook changes it.
    inner = ("env", *(f"{k}={v}" for k, v in cmd.env.items()), *cmd.argv)
    run = "exec " + shlex.join(inner)
    if cmd.cwd is not None:
        run = "cd -- " + shlex.quote(str(cmd.cwd)) + " && " + run
    return HostCommand(
        argv=("nix-shell", str(path), "--run", run),
        cwd=cmd.cwd,
        env=cmd.env,
    )


def host_access_granted(dbus_error_name: str | None) -> bool:
    """Return True only when the D-Bus HostCommand probe reached flatpak-session-helper."""
    return dbus_error_name == HELPER_REJECTED_ARGS


def wrap_distrobox(
    argv: Sequence[str],
    *,
    distrobox_name: str = "",
    use_distrobox: bool = False,
) -> tuple[str, ...]:
    """Optionally wrap a build/setup command inside `distrobox enter <name> -- ...`."""
    if use_distrobox and distrobox_name.strip():
        return ("distrobox", "enter", "--no-tty", distrobox_name.strip(), "--", *argv)
    return tuple(argv)


def run_script_command(
    repo: Path,
    mode: str,
    *,
    extra_vars: Mapping[str, str] | None = None,
    run_stale: bool = False,
    wrapper: Sequence[str] = (),
) -> HostCommand:
    """Build command for `./run.sh play|shaders|warm`.

    `wrapper` (for example `gamescope -f --`) goes in front of `bash run.sh`; it is only
    accepted for `play`, so shader translation and warming never open a compositor.
    """
    if mode not in {"play", "shaders", "warm"}:
        raise ValueError(f"Unsupported run.sh mode: {mode!r}")
    if wrapper and mode != "play":
        raise ValueError("A launch wrapper is only used for run.sh play")
    argv: list[str] = [*wrapper, "bash", str(repo / "run.sh"), mode]
    if extra_vars:
        for k, v in extra_vars.items():
            argv.append(f"{k}={v}")
    env: dict[str, str] = {}
    if run_stale:
        env["RUN_STALE"] = "1"
    return HostCommand(argv=tuple(argv), cwd=repo, env=env)


def setup_script_command(
    repo: Path,
    steps: Sequence[str] = (),
    *,
    distrobox_name: str = "",
    use_distrobox: bool = False,
) -> HostCommand:
    """Build command for `./setup.sh [step...]` (optionally via distrobox)."""
    valid_steps = {"sdk", "dlls", "mesa", "vkd3d", "wine", "prefix", "victory", "fsr4", "xess"}
    for step in steps:
        if step not in valid_steps:
            raise ValueError(f"Unsupported setup.sh step: {step!r}")
    inner = ["bash", str(repo / "setup.sh"), *steps]
    return HostCommand(
        argv=wrap_distrobox(inner, distrobox_name=distrobox_name, use_distrobox=use_distrobox),
        cwd=repo,
    )


def build_script_command(
    repo: Path,
    *,
    pkg: str = "victory",
    distrobox_name: str = "",
    use_distrobox: bool = False,
) -> HostCommand:
    """Build command for `PKG=victory ./build.sh build` (optionally via distrobox)."""
    inner = ["env", f"PKG={pkg}", "bash", str(repo / "build.sh"), "build"]
    return HostCommand(
        argv=wrap_distrobox(inner, distrobox_name=distrobox_name, use_distrobox=use_distrobox),
        cwd=repo,
    )


def list_active_scopes_command() -> HostCommand:
    """Query active VIctory systemd user scopes (`um-*.scope`)."""
    return HostCommand(
        argv=(
            "systemctl",
            "--user",
            "list-units",
            "--state=active",
            "--no-legend",
            "--plain",
            "um-*.scope",
        )
    )


def stop_scopes_command(units: Sequence[str]) -> HostCommand:
    """Stop one or more active `um-*.scope` systemd user units."""
    clean = [u for u in units if u.startswith("um-") and u.endswith(".scope")]
    if not clean:
        raise ValueError("No valid um-*.scope units to stop")
    return HostCommand(argv=("systemctl", "--user", "stop", *clean))


def parse_active_scopes(output: str) -> list[str]:
    """Extract `um-*.scope` unit names from `systemctl --user list-units` output."""
    units: list[str] = []
    for raw in output.splitlines():
        line = raw.strip()
        if not line:
            continue
        first = line.split()[0]
        if first.startswith("um-") and first.endswith(".scope"):
            units.append(first)
    return units


def parse_distrobox_list(output: str) -> list[str]:
    """Parse container names from `distrobox list` table output."""
    names: list[str] = []
    for line in output.splitlines():
        if "|" not in line:
            continue
        parts = [p.strip() for p in line.split("|")]
        if len(parts) < 2:
            continue
        header_id = parts[0].upper()
        name = parts[1]
        if header_id == "ID" or not name or name.upper() == "NAME":
            continue
        if name not in names:
            names.append(name)
    return names


def git_command(repo: Path, *args: str) -> HostCommand:
    """Build a read-only or explicit git command scoped to `repo`."""
    return HostCommand(argv=("git", "-C", str(repo), *args), cwd=repo)


# Relative path of the Xbox title's saves & profile settings folder inside a checkout.
PROFILE_DIR_REL = Path(
    "local/data/7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a"
)


def profile_dir_path(repo: Path) -> Path:
    """Return the saves & profile directory path for `repo`."""
    return repo / PROFILE_DIR_REL


def which_command(program: str) -> HostCommand:
    """`command -v <program>` on the host (exit 0 when it is installed)."""
    return HostCommand(argv=("sh", "-c", 'command -v "$1"', "sh", program))


def open_path_command(path: Path) -> HostCommand:
    """Build a host command to open a local folder or file in the desktop file manager."""
    return HostCommand(argv=("xdg-open", str(path)))
