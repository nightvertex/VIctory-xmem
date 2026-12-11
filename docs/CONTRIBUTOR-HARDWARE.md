# Contributor Hardware & Host Environment Notes

Reference notes for maintainer/contributor test machines and host-level environment quirks that can affect frame-time logs, benchmarks, or playtests.

## Primary Measurement Machine (RX 7900 XT)

- **GPU:** AMD Radeon RX 7900 XT 20 GB (RDNA 3 / GFX11)
- **Display:** 2560×1440 (1440p)
- **OS / Desktop:** Bazzite Linux, GNOME Shell 51.1 (Wayland)
- **Runtime:** GE-Proton11-16 (`run.sh` launches Wine inside a transient `um-play-*.scope` user unit; `xmemlauncher` manual play wraps `./run.sh play` in nested `gamescope -w 2560 -h 1440 -W 2560 -H 1440 -f`)
- **Settings (`run.conf`, not tracked in git):** `VICTORY_FRAME_INTERVAL_MS=10` for measured runs, `33` for normal play.

---

## Known Host-Environment Issues

### 1. Periodic Exact `10.000 s` Single-Frame Stutter Under GNOME Shell Wayland + Nested Gamescope

**Observed:** 2026-12-10 – 2026-12-11 on GNOME Shell 51.1 (Wayland) after ~24–31 hours of desktop session uptime.

#### Symptoms
- During manual play launched through nested `gamescope` (`immediate_flips=false`, `adaptive_sync=false`, `VK_EXT_swapchain_maintenance1` / `presentTiming: on`), a single-frame hitch fires every **exact `10.000 s`** with zero drift, locked to one integer wall-clock second (`sec % 10 == k.00` UTC).
- In `local/run/play-20261211-024615.log` (`k = 9`):
  - On `sec % 10 == 9`: median `longest_ms = 47.8 ms` (mean `46.7 ms`), `22/42` seconds `>= 45 ms` (`17` `>= 50 ms`, up to `86.3 ms`).
  - On the other 9 seconds (`0..8`): median `longest_ms = 26.7–28.9 ms` (`0–4` `>= 45 ms` each).
  - External sysfs telemetry (`local/perf/samples-20261211-024617.csv`) shows the GPU momentarily starving at `:x9.01–07`: `30` samples with `gpu_busy <= 95%` (vs `9–11` on every other second digit) and `sclk` dipping from `~2750 MHz` down to `1571 MHz` (`104 W`).
  - Even on the static pause menu (`~101 fps`), `longest_ms` jumps from `10.5 ms` to `19.6 ms` with `present pacing` as the only wait and zero change in draws, UM, RADV, or texture counters.
- Most noticeable when driving fast on the highway (`9k–12k` draws, `25–30 ms` baseline), where `+20 ms` pushes single frames past `50–68 ms`.

#### Root Cause (Verified Live on Host)
- **Not a game, shader, Mesa/RADV, or vkd3d-proton regression:**
  - Across historical logs from the same desktop session (started `2026-12-09 19:42`), runs from Dec 4 through Dec 10 14:50 were flat; starting Dec 10 16:56 (`~21 h` uptime), four separate game launches over 2+ hours all spiked on the exact same wall-clock digit `sec % 10 == 3.000` (zero drift across a 32-minute run, growing from `+7 ms` to `+19–21 ms` across every subsequent manual Gamescope playtest regardless of branch).
  - Live per-thread `/proc/<pid>/task/*/stat` sampling **30+ minutes after the game closed** confirmed **`gnome-shell` (GNOME Shell 51.1)** burning **`40–50 ms` of pure userspace CPU (`utime`, `0 ms` kernel `stime`, `0` child spawns, `0` session D-Bus events)** on its main compositor thread every exact `10.000 s` at `XX:XX:X9.00` UTC, immediately followed by `KMS thread` (`10 ms`) and `gnome-shel:cs0` (`10 ms`).
- **Why nested Gamescope feels it while automated benchmarks do not:**
  - Direct non-Gamescope automated benchmarks (`./run.sh play VICTORY_BENCH=...`) run during the exact same session were completely flat across all 10 `sec % 10` buckets (both in `stats: clock` and sysfs `samples-*.csv`).
  - `[inference]` Under nested Wayland Gamescope with `immediate_flips=false` and `presentTiming: on`, a `50 ms` freeze on `gnome-shell`'s main compositor thread stalls Gamescope's Wayland pageflip through Mutter, backing up the swapchain and stalling `victory.exe` inside `present pacing` while the GPU goes idle.
  - `[inference]` The pure-userspace `10.000 s` burst growing over 24–31 hours of session uptime points to GNOME Shell / GJS's `10 s` housekeeping/GC cycle slowing down as JS heap state accumulates (or a shell extension accumulating heap objects over long uptime).

#### How to Tell It Apart from a Game/Driver Regression
1. Bucket `stats: clock` `longest_ms` and sysfs `samples-*.csv` `gpu_busy`/`sclk` by `int(second) % 10`. A single wall-clock digit spiking with zero drift across separate game launches (or on the pause menu) indicates a host-compositor timer, not a game/driver stall.
2. With the game closed, sample `/proc/$(pgrep -x gnome-shell)/task/*/stat` at `100 ms` intervals for `25 s` and check whether `gnome-shell`'s main thread burns `40–50 ms` every `10.000 s`.

#### Workarounds / Mitigations
- Log out and back into GNOME (fresh `gnome-shell` session) before sensitive playtests or frame-pacing evaluations if the session has been up for >24 hours; if it recurs rapidly, bisect enabled GNOME Shell extensions.
- `[inference]` Running without nested Gamescope (as automated benchmarks do) or enabling `adaptive_sync` / `immediate_flips` in Gamescope avoids compositor-throttled frame pacing stalls.
