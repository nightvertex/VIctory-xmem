# Working in this repository

Main line of `lobomfz/VIctory-xmem` (remote `origin`; personal fork `fork`). The work is frame rate and visual stability on one machine (RX 7900 XT 20 GB, 2560x1440): stable fps, more fps, less hitching.

**Branches (`origin` and `fork`):**
- `main`: stable default branch (RDNA 2, 3, and 4; built and measured on RX 7900 XT). Pushing `launcher/**`, `install-launcher.sh`, or `.github/workflows/xmemlauncher-release.yml` to `main` also builds and publishes the `xmemlauncher-latest` Flatpak bundle.
- `test`: playtesting and staging branch. Features, fixes, and candidate changes land here for CI verification and playtesting before promoting to `main`.
- `unstable`: bleeding-edge community PR landing branch, branched off `main`. External PRs can land here without disrupting `main` or breaking other open PRs, and maintainers promote verified work forward (`unstable` → `test` → `main` or direct targeted cherry-picks/merges).
- `origin/old-main`: archived prior RDNA 4 branch; changes from it come in only by cherry-pick ("Other people's changes").

**Branch & publishing flow:**
1. Work on a feature branch off `main` (or off `unstable` for bleeding-edge work). Push work-in-progress to `fork`; keep WIP branches off `origin`.
2. Never force-push or delete `main`, `test`, or `unstable`.
3. Verify offline checks and CI (`.github/workflows/ci.yml` runs `Linux checks & portable tests` and `Windows unit tests (MSVC)` on every PR and push to `main`, `test`, and `unstable`).
4. Land candidate changes on `test` for playtesting / measured runs as needed; once confirmed and the user approves, fast-forward `main` onto the verified commit and push `origin main` (and sync `test`, `unstable`, and `fork` as requested).

**GitHub branch rulesets (policy for the three release branches):**
- `main`: block deletion, block force-push (`non_fast_forward`), and require CI status checks (`Linux checks & portable tests`, `Windows unit tests (MSVC)`) with non-strict branch freshness (`strict_required_status_checks_policy: false` so open PRs do not need constant rebasing; commits already green on `test` fast-forward cleanly onto `main`). Repository Admin bypass only.
- `test`: block deletion and block force-push (`non_fast_forward`); CI runs as an informational check so candidate commits run the full suite before promoting to `main`. Repository Admin bypass only.
- `unstable`: block deletion and block force-push (`non_fast_forward`); CI runs as an informational check so community PRs can land and iterate freely without breaking existing PRs. Repository Admin bypass only.

## Start here

- `.claude/session-summary.md`: the hand-off notes. Where the last session stopped, what is open in order, gotchas. Read it first.
- `.claude/memory/corrections.tsv`: the correction log. Read it too; the rules it led to are in this file.
- `docs/ARCHITECTURE-PERF.md`: the record. Every change built for frame rate and every measured run has a section there.
- `docs/tried/`: changes that were built, measured and taken out, each kept as a patch.

## How a change goes

1. Build it complete and on by default. The comparison is the run before it at the same spot: one run for a change. A control run by a switch is the user's to ask for.
2. Before the run, write down what it should show, beside the figures of the run before. First read every run in the record that changed the same thing: what they showed bounds what this one can.
3. Check it offline: it builds, the test suites fail only where they are known to, the card test passes.
4. One measured run (below). Report what it showed against what was expected, also where the expectation was wrong.
5. Record it (below) and commit.
6. Nothing got better: take it out, keep its diff as `docs/tried/<name>.patch`, and say so in the record.
7. A large item is planned so that it needs few measured runs: two or three for the whole of it, each of a stage that stands by itself. No run for every small step, and no row of runs that differ by a switch. What can be settled by reading, a test, the harness or the logs already there is settled so. A counter that needs a session is added only after the source and a log already there show that the thing it counts happens: a count that reads 0 costs the user a session.

Mark every claim that was not measured or read in source as `[inference]`, in the docs and in reports.

## Build

Builds run in the distrobox `development`, from the repository root:

- tests: `PKG=victory-gpu ./build.sh test --lib --no-run` (and `PKG=victory-hle`)
- game: `PKG=victory ./build.sh build`
- Mesa or vkd3d-proton: edit under `deps/<name>`, save with `./tools/patch.sh <name>` on the host, build with `./setup.sh <name>`.
- `build.sh` writes what the game was built from beside the binary (`victory.source`: the trees of `crates`, `apps` and the files that pin the build, at `HEAD`), and `run.sh` stops when the checkout has moved on from it (`RUN_STALE=1` to start the binary there is; `EXE=` is not checked). After a commit that touches source, build before a run.

RADV's pipeline cache key is pinned (`RADV_BUILD_ID` in `setup.sh`): a Mesa rebuild keeps the pipelines. `./setup.sh mesa` stops when the Mesa version or the patch's compiler part changed (`src/compiler`, `radv_shader.c`, anything outside the winsys, the memory calls and the command buffer): give it a new id with the hash it prints, and every pipeline is made again before the game opens (about 10 minutes). Folders of older keys pile up in `local/cache/pipelines/` (7-8 GB each): ask before deleting them, and keep the newest.

## Test

Tests run on the host under Wine: `source ./env.sh`, `WINEDLLOVERRIDES` as `run.sh` sets it, inside `systemd-run --user --scope -p MemoryMax=20G`:

```
"$WINE_BIN" target/x86_64-pc-windows-msvc/release/deps/victory_gpu-*.exe --test-threads=1
```

- Expected failures: **0** across `victory-gpu`, `victory-hle`, and `victory-loader` under Wine (Wine-only OS limits in `watch` placeholder queries and `xgamesave` NTFS 1024-link limits are detected and skipped cleanly on Wine, while still running in full on Windows CI).
- GitHub Actions CI (`.github/workflows/ci.yml`) runs on every pull request and push targeting `main`, `test`, and `unstable`: `Linux checks & portable tests` (shell syntax, `tools/test-*.sh`, `launcher/tests`, and portable Rust crates) plus `Windows unit tests (MSVC)` (`victory-loader`, `victory-hle`, `victory-gpu`, and `victory` bins on `windows-latest`).
- The card test, after any change to page moves or to the RADV patch: `um::tests::pages_move_between_ram_and_card_with_their_bytes --ignored --nocapture --test-threads=1`.
- A baseline of another commit is built in a detached `git worktree` beside the repository, with `deps` linked into it, and removed after (the link first). The main checkout stays on the branch under test. The baseline is the commit before every batch in question; until it has run, report a failure as "not from this change", and as known only once the baseline shows it.

## A measured run

The user plays; the agent arms, marks and analyses.

1. Before: the game binary is built from the branch under test, the tree is clean, and nothing else builds, deletes or copies on this disk until the game has closed.
2. After a change to shaders, the translator or Mesa: `./run.sh shaders`, then `./run.sh warm`.
3. Arm `./tools/sample.sh` as one background job that tells when it prints `SESSION_START` and `SESSION_END`. It waits for `victory.exe run`. One sampler at a time; arm it again when its time limit has passed. Tell the user it is armed.
4. The user starts `./run.sh play` and says "go" at the spot: take `date -u +%Y-%m-%dT%H:%M:%S` at once, and the newest `local/run/play-*.log`.
5. The user walks about 60 s, drives about 60 s and closes the game. `SESSION_END` starts the analysis.
6. Analysis, from the go mark to the end:
   - `python3 tools/analyze.py <log> <samples.csv> <go UTC>`: fps, frame time, draws, the table of 5 s windows.
   - Frame time against draws: about 1.2 ms for each 1,000 draws. Fps alone moves with the route.
   - The `page residency:` line at the go mark and at the end: pages up, seen-only, down at a CPU touch, seconds moving, MB of the card free.
   - The driver's `unified memory page moves in` lines: pages a copy, and where the time went.
   - The `picked_textures` frame line: `longest_touch_wait_ms`, `longest_settle_ms`, `longest_page_move_ms`, `longest_print_parts_ms`.
   - The `texture_late` lines count since the start: take a kind's figure as the difference between the line at the go mark and the last line of play. A line after the game went to its menu (a `stats: frame` line near 100 fps) is left out: slots that waited for seconds are shown there at once and move a two-minute mean by tens of ms. Give the 5 s intervals with a mean over 50 ms beside the mean.
   - Copies of "a second and more", refused copies, gaps over 1.4 s between `stats: clock` lines, windows far under the rest.
7. Done when the report gives each expected figure beside the run before, names what did not move, and the record is written.

Output of `run.sh shaders`, `warm` and `play` goes to a file. Take the exit code and the summary lines from it with `tail`, `grep` or `awk`; only figures reach the context.

### Automated benchmark routes (`VICTORY_BENCH_ROUTE`)

Unattended, reproducible benchmarks use `VICTORY_BENCH=nort|rt`, `VICTORY_BENCH_ROUTE=downtown` (one full 2400 m lap takes ~5 min 20 s plus ~30 s warm-up skip → use `VICTORY_BENCH_MINUTES=6`; `drive` is experimental and non-comparable), and **`BENCH_NO_RESTART=1`**:

```sh
./run.sh play VICTORY_BENCH=nort VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1 > local/run/play-bench-nort.log 2>&1
```

- **Why `BENCH_NO_RESTART=1` matters:** by default, `VICTORY_BENCH` closes the game after `VICTORY_BENCH_MINUTES`, writes `local/benchmark/<ts>-<mode>/bench_stats.txt` + `bench_results.txt` + `buildwatch_report.txt` + `buildwatch_benchmark.json` + `screenshot.png`, and then **`run.sh` automatically restarts the game into normal play**. Passing `BENCH_NO_RESTART=1` stops `run.sh` cleanly right after the report files are written.
- **BuildWatch 1440p profile (`BENCH_PROFILE=buildwatch`) & custom `run.conf` settings (`BENCH_USE_CONF=1`):** pass `BENCH_PROFILE=buildwatch` for BuildWatch's 1440p FSR 4 Quality Series X profile (`local/benchmark/<ts>-<mode>-buildwatch/`, frame generation off), or `BENCH_USE_CONF=1` to benchmark the user's `run.conf` resolution, FSR preset, and `CONSOLE` (`local/benchmark/<ts>-<mode>-conf/`). Standard `VICTORY_BENCH=rt|nort` stays 4K FSR Quality (PortWatch standard). Pass `VICTORY_BENCH_GROUND_WAIT=60..300` on cold-cache runs if route ground streaming needs longer than 60 s.
- **Standalone routes never auto-close:** running `VICTORY_BENCH_ROUTE=downtown` (or `drive`) *without* `VICTORY_BENCH=nort|rt` does not stop the game on its own — stop it explicitly once done.
- **Closing the game reliably (scope vs. gamescope / manual launches):**
  - Always verify no game process remains after any automated or aborted run before finishing or starting another run.
  - When started via `./run.sh play`, Wine runs inside a transient user scope `um-play-<pid>.scope`: check `systemctl --user list-units --state=active 'um-*.scope'` and stop it with `systemctl --user stop 'um-play-*.scope'`.
  - When started manually or wrapped in `gamescope`, the process tree, PID, or systemd unit differs from a direct `./run.sh` launch. Do not assume a single hardcoded PID or unit name: also check `pgrep -af 'victory\.exe|game_scarlett_master'` and terminate any leftover `victory.exe` process cleanly (e.g. `pkill -TERM -f 'victory\.exe run'`, waiting for it to exit so `wineserver` flushes saves cleanly before escalating to `-KILL`).
- Arm `./tools/sample.sh` alongside automated benchmarks just like manual runs, and take the route start timestamp from the log (`bench_route:` line) for `tools/analyze.py` beside `bench_stats.txt`.

The trace needs the user's sudo: `sudo ./local/perf/wine-trace.sh --check`, then `sudo ./local/perf/wine-trace.sh` before the game. It writes `local/perf/wine-trace-<UTC>.log`; its offsets are for the ntdll.so of GE-Proton11-16.

## Recording

- `docs/ARCHITECTURE-PERF.md`: a section for the change (what changed, how it was checked, what the run should show), then its run (name, go time, figures beside the run before, what the expectation got wrong).
- `.claude/session-summary.md`: overwrite its "Latest session" at the end of the session, in the session's last commit. Keep it short: the figures and the reasoning belong in the record.
- `.claude/memory/corrections.tsv`: when the user or a review corrects how the work was done, append one line (date, what went wrong, the correction and where it is now written down), and write the rule into this file.
- A new switch gets a row in `README.md`, and one in `run.conf.default` if the `F1` menu is to show it.
- First-party sibling repositories maintained by the same authors are not third-party: keep existing entries in `THIRD-PARTY.md` as they are, do not add new entries for them, and do not cite them or their PR numbers in docs or commit messages.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/): `type(scope): description`.

- Type: `feat` (new behaviour or switch), `fix`, `perf` (meant to change frame time or stalls), `refactor`, `test`, `docs`, `build` (`setup.sh`, `build.sh`, `patches/`, dependencies), `chore`, `revert`.
- Scope: the part touched, as the code names it: `um`, `residency`, `radv`, `vkd3d`, `indirect`, `pipeline`, `texture`, `hle`, `loader`, `launcher`, `run`, `readme`. Leave it out when the change spans several.
- Description: lower case, imperative, no full stop, the whole subject within 72 characters: `perf(um): move a batch's pages in one copy submit`.
- Body, after a blank line: what changed and why, and for a `perf` commit the run and its figures beside the run before.
- A change others must act on (a renamed or removed switch, a new default, a cache key that changes) gets `!` after the type or scope and a `BREAKING CHANGE:` footer saying what to do.
- One commit holds one change with its record in `docs/`. A cherry-pick keeps its author and subject as they are; `-x` adds where it came from.

## Other people's changes

Changes from `origin/old-main`, pull requests, and other forks are taken by choice:

1. List what is new and test each item alone against `main`: `git merge-tree --write-tree --merge-base=<commit>^1 main <commit>`.
2. Decide with the user what to take, in groups, with a recommendation for each.
3. Cherry-pick with `-x` onto a branch off `main`. Port by hand what touches code rewritten here (the page mover: frame swap, `docs/DESIGN-UM-PAGE-MOVES.md`).
4. Build, test, one measured run.
5. Write what was taken, what was skipped and why into `docs/ARCHITECTURE-PERF.md`.

## This machine's settings

`run.conf` (not in git) holds them. `VICTORY_FRAME_INTERVAL_MS=10` for measured runs, 33 for play.
