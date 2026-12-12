<div align="center">

<img src="docs/brand/readme-banner.svg" alt="VIctory xmem in white on black, beside the launcher's white and orange X: VIctory on Linux for AMD cards, set up and played from Xmemlauncher.">

[Install](#install) · [Xmemlauncher](#xmemlauncher) · [Benchmarks](benchmarks/README.md) · [Settings](#all-settings) · [Troubleshooting](#when-something-goes-wrong) ·
[Report a bug](https://github.com/lobomfz/VIctory-xmem/issues/new) ·
[Open questions](https://github.com/lobomfz/VIctory-xmem/issues?q=is%3Aissue+is%3Aopen+label%3Ainvestigate)

[![Xmemlauncher build](https://github.com/lobomfz/VIctory-xmem/actions/workflows/xmemlauncher-release.yml/badge.svg?branch=main)](https://github.com/lobomfz/VIctory-xmem/actions/workflows/xmemlauncher-release.yml)
[![Xmemlauncher Flatpak](https://img.shields.io/badge/Xmemlauncher-Flatpak%20%C2%B7%20GNOME%2051-4A90D9?logo=flatpak&logoColor=white)](https://github.com/lobomfz/VIctory-xmem/releases/tag/xmemlauncher-latest)
[![AMD RDNA 2, 3 and 4](https://img.shields.io/badge/AMD-RDNA%202%20%7C%203%20%7C%204-ED1C24?logo=amd&logoColor=white)](#what-you-need)
[![RADV from Mesa 26.3.1](https://img.shields.io/badge/RADV-Mesa%2026.3.1-AC162C?logo=vulkan&logoColor=white)](#patches)
[![Proton](https://img.shields.io/badge/Proton-GE%20%7C%20Experimental-1A9FFF?logo=steam&logoColor=white)](#what-you-need)
[![Rust 1.98.1](https://img.shields.io/badge/Rust-1.98.1-CE422B?logo=rust&logoColor=white)](rust-toolchain.toml)
[![Open questions](https://img.shields.io/github/issues/lobomfz/VIctory-xmem/investigate?label=open%20questions&color=8250DF)](https://github.com/lobomfz/VIctory-xmem/issues?q=is%3Aissue+is%3Aopen+label%3Ainvestigate)
[![Licence](https://img.shields.io/github/license/lobomfz/VIctory-xmem)](LICENSE)
[![Last commit](https://img.shields.io/github/last-commit/lobomfz/VIctory-xmem)](https://github.com/lobomfz/VIctory-xmem/commits/main)

VIctory xmem was created by [lobomfz](https://github.com/lobomfz).<br>
It is now developed and maintained by [Tim van Oudheusden](https://github.com/Tim-van-Oudheusden) and [goldfishdev](https://github.com/goldfishdev).<br>
Special thanks to [Tommie Hansen](https://github.com/tommiehansen) for his extensive contributions across the project (hardware ray tracing, shader compiler and GPU/RADV fixes, Wine and HLE stability, setup and SDK reliability, and Xmemlauncher features and diagnostics), to [delacor](https://github.com/delacor) for his many fixes and improvements across GPU descriptors, shaders, vkd3d, controller input, and launcher tuning, to [LOCKhart07](https://github.com/LOCKhart07) and [dyshay](https://github.com/dyshay) for the original HWRT research and foundation, and to [all contributors](https://github.com/lobomfz/VIctory-xmem/graphs/contributors) and testers who keep pushing the project forward.

</div>

## Quick install

Open a terminal in the folder you want VIctory xmem in (for example `~/Games`) and run:

```sh
curl -fsSL https://raw.githubusercontent.com/lobomfz/VIctory-xmem/main/install.sh | bash
```

> [!IMPORTANT]
> The installer puts everything in a new `VIctory-xmem` folder **inside the folder you run it from**, and asks you to
> confirm that folder first. If you run it from your **home folder** it warns you: most people keep it in a subfolder
> such as `~/Games`, and builds, caches and saves need about 20 GB there.

It downloads the code with `git`, installs or updates Xmemlauncher, and tells you what to do next: open Xmemlauncher
from your app menu, and it runs the remaining steps for you. Run the same command again in the same folder to update.
Options go after `bash -s --`: `--dir <path>` picks the folder without asking, `--yes` takes the current folder,
`--no-launcher` only downloads the code. To read the script before running it, open
[`install.sh`](install.sh).

## Status

Playable, and not finished. On the machine it is measured on, an RX 7900 XT at 2560x1440 (FSR 4 Quality, Series X
profile, frame generation off), the standardized 6-minute `downtown` route on `main` runs at **44.4 fps average /
24.8 fps 1% low** with hardware ray tracing on and **50.0 fps average / 32.0 fps 1% low** with ray tracing off, with
`0` frames over 100 ms and textures arriving cleanly. On the bleeding-edge `unstable` branch, the newer HWRT and RADV
optimizations bring that same 6-minute ray-traced route to **49.0–49.3 fps average / 31.2–31.9 fps 1% low** (and native
4K without FSR to **26.7 fps average / 21.2 fps 1% low** on a 2-minute check). Full results, hardware stack and PR
benchmark instructions live in [`benchmarks/`](benchmarks/README.md) and under
[How it runs here](#how-it-runs-here-2026-12-11). An RX 6900 XT (RDNA 2) runs it well too.

VIctory xmem supports every AMD RDNA generation: RDNA 2 (RX 6000), RDNA 3 (RX 7000) and RDNA 4 (RX 9000). lobomfz
created it on an RX 9070 XT (RDNA 4); it is now developed and measured on an RX 7900 XT (RDNA 3), and a change stays
only after a measured run. Work from other VIctory projects is taken in batches, each after such a run.
[docs/CHANGES-FROM-UPSTREAM.md](docs/CHANGES-FROM-UPSTREAM.md) keeps the history of how the RDNA 2 and 3 work came
together.

If your card is not the one measured here, a report is worth a lot, whether the game runs or not. See
[Testing](#testing).

## About

[VIctory](https://github.com/Marvisak/VIctory) lets a PC run a game made for the Xbox Series consoles. VIctory xmem
runs it on Linux with an AMD graphics card, and patches the card's driver (RADV, from Mesa) so that the game's memory
is shared with the card the way the console shares it. That saves copying it back and forth every frame. The patched
driver is built into your checkout and only used for this game, so nothing is installed system-wide.

Xmemlauncher is the desktop app that goes with it. It shows what is still missing and runs the setup and build steps
for you. It explains each setting in plain language and writes `run.conf` only when you save, starts and stops the
game, and tells you when there are new commits to pull.

There are no game files here. You need your own dump of the game, made from a copy you obtained lawfully; this
project does not help you get one.

## What you need

| | |
|---|---|
| Graphics card | An AMD card of the RDNA 2, RDNA 3 or RDNA 4 generation (RX 6000, RX 7000 or RX 9000). Measured on an RX 7900 XT with 20 GB (RDNA 3), confirmed on an RX 6900 XT (RDNA 2), and first written for an RX 9070 XT (RDNA 4). On RX 9000 cards set `VICTORY_CROSS_QUEUE_JOIN=0`, as the launcher suggests when it finds one. NVIDIA and Intel cards do not work, because the driver patch is for AMD's RADV driver. |
| Resizable BAR | On, in the PC's firmware settings (often called "Resizable BAR" or "Above 4G decoding"). Without it the game's memory stays in RAM, which is slower. The launcher's Hardware & Tuning page shows whether it is on. |
| RAM | 32 GB is what it is tested with. 16 GB is tight: the launcher notices it and suggests settings that use less memory, such as the Series S streaming heap (`VICTORY_TILE_HEAP_MB=3977`). |
| Disk | About 20 GB free on top of the game dump: 9 GB for what gets built and 8 GB for prepared pipelines. Each update that changes the pipeline cache key adds another 8 GB folder until you prune the old one. Prefer an NVMe SSD for the game dump: SATA SSD streaming stalls were reported in [#636](https://github.com/lobomfz/VIctory-xmem/issues/636) (the comparison also changed the filesystem/cache state). |
| Linux | Any recent distribution, with Flatpak for the launcher. Tested on Bazzite 45 with kernel 7.3.5. |
| Steam with Proton | GE-Proton or Proton Experimental, installed through Steam. The scripts find it by themselves. Tested with GE-Proton11-16. Without Proton the system's Wine is used, which is untested here. |
| The game | Your own dump, in a folder on your disk. |

## Install

Everything runs from a clone of this repository. [Quick install](#quick-install) above does the clone and the
launcher in one command; this section does the same by hand. The launcher is the easy way in; the terminal way below
runs the same steps by hand.

### With Xmemlauncher

```sh
git clone https://github.com/lobomfz/VIctory-xmem.git
cd VIctory-xmem
./install-launcher.sh
```

`install-launcher.sh` downloads the launcher's Flatpak bundle from the
[`xmemlauncher-latest` release](https://github.com/lobomfz/VIctory-xmem/releases/tag/xmemlauncher-latest),
checks its SHA-256 sum and installs it for your user. It needs `flatpak`, `python3`, and `curl` or `wget`, which most
distributions have. Flatpak fetches the GNOME 51 runtime from Flathub if you do not have it yet. The script writes the
path of your checkout to `~/.config/xmemlauncher/launcher.json` so the launcher can find it, and it does not create or
change `run.conf`. Run it as your normal user, not with `sudo`. If you already have a checkout, pull and run
`./install-launcher.sh` in it: the launcher reads your `run.conf` as it is.

An older Xmemlauncher is updated in place, with its settings kept, however it was installed: an earlier bundle, a
build from source, the old `VictoryLauncher` app or a system-wide install (removing that one asks for your password).
The launcher itself also notices when your checkout holds a newer version and offers to update with one click.

Then open Xmemlauncher from your app menu:

1. On Play & Status, press Browse… next to Game Dump Folder and pick the folder of your dump, the one that holds
   `game_scarlett_master.exe`. The launcher writes it to `run.conf` as `GAME=`.
2. On Hardware & Tuning, read the settings it suggests for your card, processor, RAM and screen, tick the ones you
   want and press Apply Selected. If you decline, nothing in `run.conf` changes.
3. On Prepare & Build, press Run Missing Steps. It runs what the readiness checklist still needs, one step after
   another: setup (the Windows SDK, the patched Mesa, vkd3d-proton and a Wine prefix), FSR 4 when your settings use
   it, the VIctory build, shader translation and pipeline warming. The first setup takes a while.
4. Press Play on Play & Status.

The setup step will most likely stop early the first time, with a line that starts with `install first:` and names
the programs or libraries it is missing. That is normal. Prepare & Build then shows them under Missing Programs, and
Install installs them with your package manager (dnf, apt or pacman; the system asks for your password). Run Setup
again afterwards. In a terminal, install them yourself and run the step again; for the driver's own libraries it also
prints the package names for Fedora, Ubuntu and Arch.

On Bazzite, Silverblue and SteamOS you cannot install packages that way. Press Create next to Create a Build Container
on Prepare & Build: it makes a Fedora [distrobox](https://distrobox.it/) container named `development` and turns on
Build Inside Distrobox Container. Install then puts the missing programs inside that container. Setup and the build
run inside it; shader translation, warming and playing always run on the host.

If you have no checkout yet, Xmemlauncher can make one too: installed from the bundle alone, it offers Download
VIctory xmem… on Play & Status, which clones the repository into a folder you pick.

### The first start

The first start can take a while. If the pipelines are not prepared yet, `play` prepares them before the game opens:
about 100,000 of them, which took ten minutes and 8 GB of disk on the test machine. A stopped run continues where it
left off at the next start. When fewer than 20,000 pipelines are known, the game also opens once to learn them: it
presses Enter by itself, says so in a box at the bottom left, closes, prepares them and opens again. Leave it alone
until then.

If the game still stutters once pipelines are ready, see [Command-list workers](#command-list-workers) and
[Direct GPU Descriptors](#try-the-descriptor-compatibility-path). Try one setting at a time.

Saves, caches and logs all stay in the `local/` folder of your checkout.

### Other ways to install the launcher

`install-launcher.sh` has options for other cases, and `--help` lists them:

| Command | What it does |
|---|---|
| `./install-launcher.sh --bundle <file>` | Installs a bundle you downloaded yourself, for example on a PC without internet |
| `./install-launcher.sh --from-source` | Builds the launcher from `launcher/` with `flatpak-builder` and installs it, for work on the launcher |
| `./install-launcher.sh --make-bundle [path]` | Builds a `.flatpak` bundle and its `.sha256` file, to copy to another PC |
| `./install-launcher.sh --repo <path>` | Records another checkout as the one the launcher uses |
| `./install-launcher.sh --check` | Shows what is installed and what is missing, and changes nothing |
| `./install-launcher.sh --build-only` | Builds from source as a test, without installing |
| `./install-launcher.sh --uninstall` | Removes the launcher. Your checkout and `run.conf` stay as they are |

When the download fails and `flatpak-builder` is installed, the plain `./install-launcher.sh` builds from source
instead.

The bundle also installs without the script. Download `xmemlauncher-x86_64.flatpak` from the
[release](https://github.com/lobomfz/VIctory-xmem/releases/tag/xmemlauncher-latest) and run:

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user xmemlauncher-x86_64.flatpak
```

Installed that way, the launcher looks for your checkout in a few usual places, such as `~/VIctory-xmem` and
`~/Git/VIctory-xmem`. If it finds none, Download VIctory xmem… on Play & Status clones one; if it picks the wrong
one, set it with Change…. From a terminal
it starts with `flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher` (add `--play` to boot straight into the game without opening the launcher window). The release has an x86_64 bundle only.

### Without the launcher

Run each of these from inside the checkout.

Build everything:

```sh
./setup.sh
```

This downloads and builds the graphics driver (Mesa), the Direct3D 12 layer (vkd3d-proton), a Windows toolkit and
VIctory itself. The `install first:` loop and the distrobox advice above apply here too: on Bazzite, Silverblue and
SteamOS, run `./setup.sh` inside the container and play outside it.

Tell it where the game is:

```sh
cp run.conf.example run.conf
```

Open `run.conf` in a text editor and change the `GAME=` line to the folder of your dump. The other lines are the
test machine's settings, with FSR at `performance` (the measured figures below use `quality`). Change
`VICTORY_OUTPUT` and `VICTORY_FULLSCREEN_RES` to your screen's size. The example uses FSR 4 upscaling, which needs one
more step (or remove the `VICTORY_FSR` line to play without it):

```sh
./setup.sh fsr4
```

Translate the game's shaders and warm the pipelines (once, and again after an update that says so):

```sh
./run.sh shaders
./run.sh warm
```

Play:

```sh
./run.sh play
```

## Xmemlauncher

Xmemlauncher is a GTK 4 and libadwaita app in a Flatpak (`io.github.tim_van_oudheusden.Xmemlauncher`, on the GNOME 51
runtime). It holds no drivers and no build tools. It runs the scripts in your checkout on the host (`./run.sh`,
`./build.sh`, `./setup.sh`, `git` and `systemctl --user`) and edits `run.conf` in place, which keeps the bundle under
100 KB.

| Page | What it does |
|---|---|
| Play & Status | Starts and stops the game. The red Create Diagnostic Report card collects every useful log and system detail into one file and opens a prefilled GitHub issue (see [When something goes wrong](#when-something-goes-wrong)). Shows the readiness checklist and the live log (or `local/run/last.log`), and notices a game started from a terminal or from Steam. Open Folder opens the saves. When the build is older than the checkout, Run Stale Build starts it anyway |
| Gamescope | Runs the game inside [gamescope](https://github.com/ValveSoftware/gamescope) when switched on. Every option is a dropdown or switch: window mode, output and game resolution, refresh rate, upscaling filter (FSR 1, NIS and others) and sharpness, scaling mode, HDR, variable refresh rate, tearing, MangoHud overlay, mouse grab and backend, plus presets and a field for extra arguments. The exact command is shown as you change it. The settings live in `~/.config/xmemlauncher/launcher.json`, not in `run.conf` |
| Game Settings | Lists every setting of `run.conf.default` and the presets with what it does and what it costs. Your comments, order and unknown lines stay as they are, and nothing is written until you press Save to run.conf. When frame generation is on without its companion settings, or the 4K interface plane is off below 4K, a banner turns them on in one click |
| Prepare & Build | Runs setup, FSR 4, the build, shader translation and warming, one at a time or all missing steps in a row, on the host or in a distrobox container. Installs the programs setup asks for, and creates a build container on image-based systems. Mesa, vkd3d-proton and the Wine prefix can each be rebuilt on their own |
| Shader & Pipeline Cache | Shows the translated shaders and every pipeline cache folder with its size, and prunes old folders after a confirmation that lists them and the space they free. The active folder is never deleted, and nothing is pruned while the game or warming runs |
| Hardware & Tuning | Reads your card and its memory, Resizable BAR, processor (X3D chips included), RAM and screen, warns about what will not work, and suggests settings to match. They go into `run.conf` only when you press Apply Selected. If you decline, it remembers that for this hardware |

At start and once an hour the launcher asks the remote with `git ls-remote` whether your branch has new commits. It
only reads. When there are new commits it offers a fast-forward pull (`git pull --ff-only`), and the checklist then
shows what to rebuild.

The Flatpak asks for two permissions that a plain desktop app does not need.
`--talk-name=org.freedesktop.Flatpak` lets it run the scripts and `git` on the host through `flatpak-spawn --host`.
`--filesystem=host` lets it read and write your checkout and `run.conf`, read the hardware under `/sys/class/drm` and
`/proc`, and keep its own settings in `~/.config/xmemlauncher/`. The rest (network for the update check, Wayland with
an X11 fallback, IPC and the GPU) is the usual set. [launcher/README.md](launcher/README.md) has more on the launcher
and how to run its tests.

## Updating

With the launcher, let it pull when it reports new commits, then run what Prepare & Build marks as missing. After most
updates that is only the VIctory build (Rebuild VIctory on the checklist).

In a terminal:

```sh
git pull
./setup.sh victory
```

If you use FSR, also run `./setup.sh fsr4` once: frame generation needs a file it fetches. Your `run.conf`, saves and
caches stay as they are.

This project marks a commit that changes shader translation or the pipeline cache key with a `!` in its subject and a
`BREAKING CHANGE:` note that says what to run. After one, translate the shaders and warm the pipelines again
(`./run.sh shaders` and `./run.sh warm`, or Translate Shaders and Warm Pipelines in the launcher), then prune the old
cache folder on the Shader & Pipeline Cache page. The update of 2026-12-06 is one of them.

To update Xmemlauncher itself, run `./install-launcher.sh` again. The release bundle is rebuilt whenever the launcher
changes on `main`.

If you forget the build, `./run.sh` does not start the old game. It stops with
`the game is built from an older version` and what to run, in the terminal and as a desktop notification (KDE, GNOME,
Hyprland), so you also see it when you start the game from Steam or another launcher.

### Defaults that changed

These came with recent updates and apply without a setting. Each switch named here has a row in
[All settings](#all-settings) that says how to turn it off.

With the update of 2026-12-06:

- Fewer flickering surfaces, from quad-masked pixel shaders (`VICTORY_QUAD_MASK`), bounded shader LDS access
  (`VICTORY_LDS_BOUNDS`), clamped HDR exports (`VICTORY_HDR_CLAMP`), far-depth occlusion stand-ins
  (`VICTORY_OCCLUSION_FAR`), snapshots of UAV tables in ReBAR memory (`VICTORY_SNAPSHOT_UAV_TABLES`) and colour-only
  neutral stand-ins for textures.
- Ray tracing writes its BVH data without waiting on texture stalls, and the hardware BVH64 traversal fixes now cover
  RDNA 2, 3 and 4.
- Less VRAM and smoother streaming, from demand-promoted VRAM pools (`VICTORY_DEMAND_VRAM`), compaction of sparse
  texture blocks (`VICTORY_POOL_MOVE`), zero-copy alias casts (`VICTORY_DIRECT_ALIAS`) and staging memory that goes
  back to the system sooner on PCs with little RAM (`VICTORY_STAGING_LINGER_MB`).
- Less audio stutter: Opus is decoded off the game's thread (`VICTORY_APU_THREADS`) and DSP convolutions run on a
  thread of their own (`VICTORY_DSP_ASYNC`).

With the update of 2026-12-03:

- `F1` opens a settings menu, and saving in it writes to `run.conf` (`VICTORY_MENU=0` turns the menu off).
- Without a `VICTORY_FRAME_INTERVAL_MS` line the game runs at its own pace, about 30 fps in the world. It used to run
  uncapped; `VICTORY_FRAME_INTERVAL_MS=10` brings that back, and `run.conf.example` has the line.
- On the keyboard the arrow keys are the d-pad (`VICTORY_ARROWS_DPAD=0` for the old keys).
- At `VICTORY_OUTPUT=1920x1080` without FSR the interface is drawn on a 4K plane of its own (`VICTORY_UI_PLANE=0` for
  none).
- Wine and vkd3d-proton no longer write to the log (`VERBOSE=1` brings them back).

## Saves

The game saves by itself as you play, and you do not have to set anything up. Its saves land in this folder, which
Open Folder on the launcher's Play & Status page opens:

```
local/data/7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a/
```

`local/data` is created on demand by `./run.sh` (and is git-ignored), so you can symlink `local/data` or any subfolder under it to an external folder, or set `DATA_DIR=/path/to/data` in `run.conf` to store saves outside the checkout. The game makes the folders under it the first time it opens its saves, so after your first start the whole path is there.

To use a save you already have, copy it into that folder while the game is closed. Before a first start the folder
does not exist yet, so make it yourself:

```sh
mkdir -p local/data/7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a
```

A save is several folders, each with a `~` in its name (`Player~...`, `SARC0000~...` and so on), and inside each a
folder per version. Copy all of them, as they are, from the same place in the other installation. Folders from an
older VIctory, without the `~`, are converted the next time the game starts.

To back up your saves, run `./tools/backup-saves.sh`: it writes the saves and the game's settings to `saves-backup/`
in this checkout (dereferencing symlinks and honoring `DATA_DIR` from `run.conf`) and keeps the newest 10 (`--help` for more). Or copy that folder somewhere else. `git pull` and `./setup.sh` never touch it, because git ignores everything under `local/`.

## Settings you will probably want

A setting goes in `run.conf`, one per line, or after the command for a single start. Game Settings in the launcher
lists the same settings with an explanation of each.

```sh
./run.sh play VICTORY_FSR=balanced VICTORY_FRAME_INTERVAL_MS=33
```

| Setting | What it does |
|---|---|
| `VICTORY_OUTPUT=1920x1080` | The size the picture is shown at |
| `VICTORY_FULLSCREEN_RES=1920x1080` | The full-screen size, if it should differ from your screen's |
| `VICTORY_FSR=quality` | FSR 4 upscaling: `quality`, `balanced` or `performance`. A lower setting renders fewer pixels and runs faster |
| `VICTORY_FRAME_INTERVAL_MS=33` | `33` holds the game at about 30 fps, which feels steadier. `10` lets it run as fast as it can |
| `CONSOLE=series-s` | Run the game with the Series S profile instead of Series X |
| `VICTORY_BVH_BUILDER=0` | Ray tracing off. The example settings have it off |
| `VICTORY_SKIP_INTRO=1` | Skip the intro movie |
| `MUTE=1` | No sound |

Every other setting is listed under [All settings](#all-settings).

`F1` in the game opens a menu with these settings: it shows what is in `run.conf`, writes a change there and leaves
your other lines alone. Most changes apply at the next start, which the menu offers. `F3` hides the performance panel.
Keyboard, mouse and Sony controllers are covered in [docs/CONTROLS.md](docs/CONTROLS.md).

### Command-list workers

Start with **Default (Auto)** under **Game Settings → Performance & Memory → Command-List Workers**. Once
pipelines are ready, try a lower count if the game still stutters. For example, try **8** on a 16-thread CPU.
Restart the game and compare the same scene. Select **Default (Auto)** to restore the automatic count.
From a terminal, try a single launch with `./run.sh play VICTORY_LIST_JOBS=8`.

### Frame generation

> [!WARNING]
> Frame generation needs three settings together, not one:
>
> ```
> VICTORY_FIDELITYFX_FRAMEGEN=1
> VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1
> VICTORY_UI_PLANE=3840x2160
> ```
>
> Without `VICTORY_UI_PLANE` the interface is generated along with the picture and glitches badly. Without
> `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT` the game renders about a quarter fewer frames (22 fps where 29 were, on the
> test machine). It also needs `VICTORY_FSR` and `./setup.sh fsr4`. On the launcher's Game Settings page, Enable
> Companion Settings sets the other two.
>
> Fast moving objects ghost even with all three. It is off by default.

With direct generation the test machine showed about 58 frames a second from 29 rendered (measured without the
interface plane).

## When something goes wrong

The quickest way to get help: in Xmemlauncher, press **Create Diagnostic Report** (the red card on Play & Status, or
the main menu). It writes one file to `local/diagnostics/` with the logs of the last session, your `run.conf`, the
readiness checklist, your hardware, driver, kernel and distribution, kernel messages about the GPU and recent crashes,
with your home folder and user name replaced. Report on GitHub then opens a
[new issue](https://github.com/lobomfz/VIctory-xmem/issues/new) with your system details filled in; drag the file into
it. If you would rather not post logs in public, send the file in a private message to the maintainers on Fluxer.

| What you see | What to do |
|---|---|
| `Missing dependency: flatpak` from `install-launcher.sh` | Install Flatpak with your package manager. The script prints the command for Fedora, Ubuntu and Arch |
| `Could not download prebuilt release bundle` | Check the connection. Or download the bundle yourself and run `./install-launcher.sh --bundle <file>`, or install `flatpak-builder` and run `./install-launcher.sh --from-source` |
| The launcher says host command access is unavailable | It lost `--talk-name=org.freedesktop.Flatpak`, usually through a permission override. `flatpak override --user --reset io.github.tim_van_oudheusden.Xmemlauncher` gives it back |
| The launcher asks for your VIctory-xmem repository | It has no checkout recorded. Pick it with Change… on Play & Status, or run `./install-launcher.sh` from the checkout |
| `install first: ...` | Install the listed programs or libraries, then run `./setup.sh` again |
| `not built yet: run .../setup.sh` | The build did not finish. Run `./setup.sh` and read its last lines |
| `no game: write GAME=...` | `run.conf` is missing or its `GAME=` line does not point at a folder |
| `the game is built from an older version: ...` | The code is newer than the build, as after `git pull`. Run `./setup.sh victory`, or Rebuild VIctory in the launcher. `RUN_STALE=1` starts the old build anyway |
| `frame generation is not installed: ...` | `VICTORY_FIDELITYFX_FRAMEGEN=1` is set and its file is not there. Run `./setup.sh fsr4` |
| The game does not start from Steam or a launcher and nothing shows | These messages also come as a desktop notification. Run `./run.sh play` in a terminal to read them |
| Menus or benchmarks work, but story loading never finishes in Distrobox | Run `./run.sh play` on the host, not inside the build container. Check that the host audio service (PipeWire/PulseAudio) is available. Missing Wine audio libraries caused this symptom in [#619](https://github.com/lobomfz/VIctory-xmem/issues/619); not every loading hang has that cause. |
| A build step fails | The last 30 lines of that step's log are printed. The full log is `deps/<name>.log` |
| The log says the CPU reaches too little of the card's memory | Resizable BAR is off. Turn it on in the firmware settings |
| The game is very slow or closes | Look at the newest file in `local/run/`. `local/run/last.log` always points at it |
| Repeated `x86/split lock detection` / `bus_lock trap` messages (reported on Zen 5) | See [#570](https://github.com/lobomfz/VIctory-xmem/issues/570). These are kernel bus-lock diagnostics, not GPU resets. The kernel's [bus-lock documentation](https://docs.kernel.org/arch/x86/buslock.html) explains `split_lock_detect` and `kernel.split_lock_mitigate`. Changing these affects the entire host and weakens protection against bus-lock-induced denial of service; keep the defaults on shared systems. The report confirmed reduced log spam, not a measured FPS gain or crash fix. |
| Poor frame rate on a 6-core CPU, Ryzen 5800X3D, or an RDNA 4 (RX 9000) card | Set `VICTORY_CROSS_QUEUE_JOIN=0` in `run.conf`. Cross-queue submission joining is on by default (`1`) and can cost a lot of frame rate on those setups |

### Try the descriptor compatibility path

If the game still stutters once pipelines are ready, try **Compatibility** under **Game Settings →
Performance & Memory → Direct GPU Descriptors**. From a terminal, use `./run.sh play VICTORY_RECORDS_VSHARP=0`.
This uses fallback buffer and texture descriptors. After restarting, let pipeline preparation finish and
compare the same scene. Select **Default (Auto)** or remove the override from `run.conf` to restore automatic
driver selection.

If you are stuck, open an [issue](https://github.com/lobomfz/VIctory-xmem/issues) and attach the diagnostic report
(or that log file), or send it privately to the maintainers on Fluxer. The next section says what else to include.

## Helping out

### Testing

The most useful thing you can do is run it on your machine and say what happened. The launcher's diagnostic report
holds everything below in one file. Open an [issue](https://github.com/lobomfz/VIctory-xmem/issues) with:

- your graphics card, CPU and amount of RAM,
- your distribution, kernel version (`uname -r`) and Proton version,
- your `run.conf` without the `GAME=` line,
- what you did and what you saw,
- the log of that session from `local/run/`. It is large, so compress it first.

The launcher's Hardware & Tuning page shows your card, CPU and RAM in one place.

To get frame rates out of a log without sending all of it:

```sh
grep 'stats: frame' local/run/last.log | tail -20
```

Each line is an average over five seconds. `fps` and `frame_ms` are what you would expect, and `draws` tells how busy
the scene was. Frame time follows the scene: about 1.2 ms more for every 1,000 draws on the test machine. Two numbers
from different places in the game therefore say little, so name the place.

For a proper measurement there are two scripts. Start the sampler in a second terminal before the game; it waits for
the game and records the card's load, power and clocks twice a second until the game closes:

```sh
./tools/sample.sh
```

Play, and note the time when you reach the place you want to measure (`date -u +%Y-%m-%dT%H:%M:%S`). After you close
the game, the sampler prints the name of its file. Give that, the log and your noted time to the second script:

```sh
python3 tools/analyze.py local/run/last.log local/perf/samples-<time>.csv <your noted time>
```

It prints the average frame rate and frame time from that moment on, how busy the card was, and one line for every
five seconds. That output is short enough to paste into an issue. The runs in this project's record are a minute on
foot and a minute driving, measured this way.

### Benchmark routes

See [`benchmarks/README.md`](benchmarks/README.md) for the standardized benchmark workflow, published reference
results, system stack and the copy-pasteable PR proof template ([`benchmarks/PR-TEMPLATE.md`](benchmarks/PR-TEMPLATE.md)).

```sh
./run.sh play VICTORY_BENCH=nort VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1
./run.sh play VICTORY_BENCH=rt VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1
./run.sh play VICTORY_BENCH=nort BENCH_PROFILE=buildwatch VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1
./run.sh play VICTORY_BENCH_ROUTE=downtown   # watch the route without benchmark timing
```

`VICTORY_BENCH_ROUTE` moves the player along a fixed route built into VIctory (no mods needed, game build 1.0.2.1;
credit in [THIRD-PARTY.md](THIRD-PARTY.md)). After a 15 s settle, once the ground and the car have streamed in, it
stops the clock at 12:00, holds clear, sunny weather, turns off the wanted level and makes the player invincible:

- `downtown` is a noclip flight around a 2400 m square over the city (`-2600, -1000`) in a Dinka Blista with a
  sweeping camera, at 30 m/s and 40 m above the smoothed ground. One lap takes about 5 min 20 s. The first 30 s are
  left out of the benchmark figures, so use `VICTORY_BENCH_MINUTES=6` for a full lap.
- `drive` is experimental and not comparable between runs. The game's AI drives a Blista through traffic between fixed
  road points and may pick different roads each time.

With `VICTORY_BENCH=nort|rt`, a benchmark run forces `VICTORY_FRAME_INTERVAL_MS=0` (uncapped), taps Enter while the
start screen is showing (up to 5 minutes, stopping as soon as real content renders), saves `screenshot.png`,
`bench_stats.txt`, `bench_results.txt`, `buildwatch_report.txt` and `buildwatch_benchmark.json` under
`local/benchmark/`, and closes the game after `VICTORY_BENCH_MINUTES`. `run.sh` then starts the game again with your
normal settings, unless you add `BENCH_NO_RESTART=1`, which makes it exit instead; use that for unattended runs.
`bench_stats.txt` records average, 1% low, 0.1% low, `Min Equiv`, slowest/quickest whole second, frame-time percentiles
(`median`, `p90`, `p95`, `p99`, longest spike), `> 50 ms` / `> 100 ms` frame counts, peak VRAM/RAM and 6-point VRAM
growth across the measured window. By default a benchmark uses fixed settings (4K, FSR quality, the
[PortWatch Lab](https://portwatch-vi.xyz/lab/#report) standard). `BENCH_PROFILE=buildwatch` runs the
[BuildWatch](https://buildwatch.online/) 1440p FSR quality profile (Series X, frame generation off, output in
`*-buildwatch/`) alongside `buildwatch_report.txt` and `buildwatch_benchmark.json` for posting in the BuildWatch
Discord. `BENCH_USE_CONF=1` keeps the resolution, FSR preset and console of your `run.conf` instead; those results go
to `local/benchmark/<ts>-<mode>-conf/` and are marked as custom settings, not for a PortWatch 4K submission. A
`VICTORY_BENCH_ROUTE=...` run without `VICTORY_BENCH` does not close by itself.

### Working on the code

Open questions that someone could pick up are filed as
[issues with the label `investigate`](https://github.com/lobomfz/VIctory-xmem/issues?q=is%3Aissue+is%3Aopen+label%3Ainvestigate).
Each starts with a short explanation in plain words and continues with what is known, which files to read and what
result would settle it.

Three files describe how the work is done here:

- `AGENTS.md`: how a change is built, tested and measured, and how commits are written. It is written for coding
  agents and is just as valid for people.
- `docs/PLAN.md`: one screen of what is done, what was tried and dropped, and what might be worth a look.
- `docs/ARCHITECTURE-PERF.md`: the full record. Every change made for frame rate and every measured run has a
  section, including the ones that failed.

The habit this project keeps: before a run, write down what it should show. After it, report what it did show, also
where the guess was wrong. A change that does not improve anything is taken out and kept as a patch in `docs/tried/`,
so nobody builds it twice.

The launcher lives in `launcher/`. Its logic has no GTK dependency, and its tests run with the Python standard
library:

```sh
PYTHONPATH=launcher python3 -m unittest discover -s launcher/tests -v
```

## How it runs here (2026-12-11)

| | |
|---|---|
| CPU, GPU, RAM | Ryzen 7 7800X3D, RX 7900 XT 20 GB (ReBAR on), 32 GB |
| System | Bazzite 45 (`bazzite-dx-gnome`, GNOME on Wayland), kernel `7.3.6-ogc4.1.fc45.x86_64` |
| Runtime | `GE-Proton11-16`, patched Mesa `26.3.1` (RADV), patched `vkd3d-proton` (`71cae091`), FSR 4 SDK `v2.4.0` |
| Profile | `BENCH_PROFILE=buildwatch`: Series X, `2560x1440`, FSR 4 `quality`, frame generation off, uncapped (`VICTORY_PAGES=0`) |

On the automated `downtown` benchmark route (`330 s` measured on 6-minute laps or `90 s` on 2-minute checks, after
`30 s` warm-up skip), all with `0` frames over `100 ms`, `0` kernel GPU errors, and `0` clock gaps `> 1.4 s` during
the measured route:

| Branch & mode | Run (commit) | Window | Avg FPS | 1% low | 0.1% low | Median / max ms | Draws/f | Peak VRAM / RAM |
|---|---|---|---:|---:|---:|---|---:|---|
| **`main` — HWRT ON** | `20261209-224941-rt-buildwatch` (`0540cc2`) | 330 s | **44.4** | **24.8** | 13.9 | 22.0 / 82.8 | 6,392 | 15.7 / 4.4 GB |
| **`main` — RT OFF** | `20261208-202633-nort-buildwatch` (`a8ec875`) | 330 s | **50.0** | **32.0** | 20.0 | 20.2 / 87.0 | 6,634 | 15.3 / 4.5 GB |
| `unstable` — HWRT ON (Wave 2) | `20261211-023141-rt-buildwatch` (`2f657ad`) | 330 s | **49.0** | **31.2** | 20.0 | 20.5 / 71.7 | 6,596 | 15.0 GB |
| `unstable` — HWRT ON (Stage 6–7) | `20261210-141031-rt-buildwatch` (`e5a3eba`) | 330 s | **49.3** | **31.9** | 19.6 | 20.0 / 78.0 | 6,474 | 15.6 GB |
| `unstable` — RT OFF (quick check) | `20261210-143318-nort-buildwatch` (`e5a3eba`) | 90 s | **50.6** | **35.7** | 24.6 | 19.6 / 59.3 | — | 15.8 GB |
| `unstable` — Native 4K, HWRT ON | `20261211-012105-rt-conf` (`3f0dff5`) | 90 s | **26.7** | **21.2** | 16.3 | 37.3 / 62.0 | ~6,789 | 16.7 GB |

- **Hardware ray tracing is now the default RT backend on `main`** (`a609056`, with automatic software fallback if the
  GPU lacks DXR 1.1). Compared to software RT at the same 1440p FSR 4 Quality profile (`20261208-213348`: `36.7 fps`
  avg / `22.6` 1% low), HWRT on `main` adds **+7.7 fps** while holding `981 MB` of HWRT structure memory (`0` losses
  across `71.1M` BLAS lookups). A 2-minute check on `a609056` confirmed RT OFF unchanged on the unified HWRT cache
  (`20261210-005311-nort-buildwatch`: `49.4 fps` avg, `33.7` 1% low, `15.1 GB` peak VRAM, `0` BLAS builds).
- **On `unstable`**, the HWRT +5 FPS stack (`e5a3eba`) and Wave 2 RADV winsys/UM changes (`2f657ad`, `47.97 fps`
  draw-normalized at 6.5k draws, `34.3 fps` lowest 1 s, `0` losses across `78.85M` BLAS lookups) bring ray-traced
  1440p FSR 4 Quality nearly even with RT OFF, and Wave 1 (`3f0dff5`) unlocks true native 4K (`VICTORY_RENDER_SCALE=1.0`,
  FSR off).

See [`docs/ARCHITECTURE-PERF.md`](docs/ARCHITECTURE-PERF.md) for the full telemetry logs behind every run,
[`benchmarks/README.md`](benchmarks/README.md) for the reference progression table and how to run and attach benchmark
proof to a pull request, and
[`benchmarks/results/2026-12-07-rx7900xt-reference.md`](benchmarks/results/2026-12-07-rx7900xt-reference.md) for the
earlier Dec 7 software-RT reference archive.

The command behind the 1440p FSR 4 Quality runs above:

```sh
./run.sh play VICTORY_BENCH=rt BENCH_PROFILE=buildwatch VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown BENCH_NO_RESTART=1
```

Swap `VICTORY_BENCH=nort` for ray tracing off.

## What has been measured on this card

- A page of game memory that the card reads gets a copy on the card and keeps its place in RAM
  (`docs/DESIGN-UM-COPIES.md`). A thread that touched such a page used to wait 20 to 42 ms for it to move back. Now
  the longest such wait in five seconds is 3 to 14 ms on average, and in many stretches there is none.
- Textures are brought up to date on a thread of their own (`docs/DESIGN-TEXTURE-PASS.md`). Averaged over a session
  they used to appear 1.6 s after the game wrote them. In the measured two minutes it is now 25 to 45 ms. Driving
  costs about 1.3 ms a frame more for it.
- Game memory that the card reads has to be on the card. With one large pool kept in RAM as a trial, every frame
  took 6 to 7 ms longer.
- Twelve commits from [RDNA-proton-line](https://github.com/kroeeee-eeee/RDNA-proton-line), aimed at the threads
  that record and submit a frame, took about 1 ms off a frame in the one run that compared them.
- Still open: textures arrive 60 to 300 ms late for a few seconds at a time while driving, when the card fills up and
  copies are thrown away to make room.

## All settings

| Setting | Effect |
|---------|--------|
| `CONSOLE=series-s` | Series S profile. Its output is 1920x1080 unless set, and no larger; it uses the title's own upscaler unless `VICTORY_UPSCALER` is set |
| `VICTORY_TILE_HEAP_MB=3977` | Series X with a smaller streaming heap (the title's own is 6236 MiB, Series S's 3977): that much less RAM, for PCs with 16 GB. Off by default: Series X may count on the larger heap (more reloading, late or blurry textures) |
| `VICTORY_STAGING_LINGER_MB=<MB>` | Emptied texture upload staging blocks kept in RAM for 2 min, in MiB (`0` to `2560`, rounded up to 16 MiB blocks). Unset: `0` on hosts with 18 GiB RAM or less (reclaims emptied blocks past 32 MiB after the 5 s rest), `2560` above that |
| `VICTORY_OUTPUT=2560x1440` | Render size |
| `VICTORY_FULLSCREEN=1` | Borderless full screen |
| `VICTORY_FULLSCREEN_RES=2560x1440` | Its size, if not the screen's |
| `VICTORY_FSR=quality` | FSR 4 (`quality`, `balanced`, `performance`) to the `VICTORY_OUTPUT` size, after `./setup.sh fsr4` |
| `VICTORY_FSR_SHARPNESS=0.0` | FSR RCAS sharpening strength (`0.0` to `1.0`, off at `0.0`) |
| `VICTORY_XESS=quality` | Intel XeSS Super Resolution (`aa`, `ultra-quality`, `quality`, `balanced`, `performance`) to the `VICTORY_OUTPUT` size, after `./setup.sh xess`. Overrides `VICTORY_FSR` when set and runs via DP4a compute kernels on AMD RDNA 2/3/4, Intel Arc, and NVIDIA GPUs |
| `VICTORY_XESS_HOST=1` | Without `VICTORY_XESS`: Intel XeSS serves the title's own upscaling at its own sizes on any profile (works on Series S 720p to 1080p too, after `./setup.sh xess`) |
| `VICTORY_XESS_DIR=<dir>` | Folder containing `libxess.dll` (set automatically by `run.sh` from `deps/xess/` after `./setup.sh xess`) |
| `VICTORY_XESS_MV=<x,y>`, `VICTORY_XESS_JITTER=<x,y>` | Optional velocity and jitter scale multipliers for Intel XeSS (default `1,1`), useful if testing motion-vector or jitter sign orientation |
| `VICTORY_XESS_LOG=<level>` | Forward Intel XeSS internal messages to the log (`debug`, `info`, `warn`, `error`, or `1` for `info`; off by default) |
| `VICTORY_RENDER_SCALE=1.0` | Internal render scale for the title's built-in upscaler on Series X when `VICTORY_FSR` and `VICTORY_XESS` are off (`0.5` to `1.0`; unset is `2/3`, `1.0` renders true native; internal render sizes above `2560x1440` automatically expand Pool 2 and transient page budgets, 16 GiB+ VRAM recommended at 4K) |
| `VICTORY_POOL2_MB=<MB>`, `VICTORY_TRANSIENT_MB=<MB>` | Manual overrides for the title's Pool 2 (`2199`–`4095` MiB) and transient page pool (`710`–`4095` MiB, auto-relocating the transient page pointer array above `1024` MiB); normally sized automatically when internal render resolution exceeds `2560x1440` |
| `VICTORY_VRS=<mode>` | Opt-in hardware Variable Rate Shading (`off`, `native`, `opaque_1x2`, `opaque_2x1`, `blended`, `opaque_1x2_blended_1x2`, `opaque_1x2_blended_2x2`, `force_opaque_2x2`, `force_opaque_2x2_blended_2x2`; default `off`). Blacklisted draws (UI, MSAA, quad-mask, screen passes, UAV/discard/oMask/sample-rate shaders) always stay at `1x1` |
| `VICTORY_MIP_DROP=0` | Drop the finest `0`, `1` or `2` streamed mip bands across all streamed textures (`0`: default full detail) |
| `VICTORY_FRAME_INTERVAL_MS=33` | Frame pacing: `33` caps at about 30 fps for steadier frame times, `10` leaves the frame rate uncapped here |
| `VICTORY_BVH_BUILDER=0` | No ray tracing |
| `VICTORY_HW_RT=0` | Force software ray tracing fallback (default `1`: DXR 1.1 hardware ray tracing on RDNA 2/3/4, with automatic software fallback if the GPU lacks DXR 1.1; see [docs/HWRT.md](docs/HWRT.md)) |
| `VICTORY_HW_RT_GPU_DECODE=0` | Disable GPU compute decoding of Quant24 vertex buffers and rehydrated meshlet index buffers in HWRT (default `1`: runs `decode_quant24` and `decode_meshlet_ib` on the GPU, falling back to CPU decode if disabled) |
| `VICTORY_BVH_HARDWARE=0` | Software ray tracing without the card's own node test |
| `VICTORY_BVH_LOOKAHEAD=1` | Experimental, off by default. After serving shader faults, try to show up to four adjacent 4 MiB cells in existing in-place mirrors. Compare page faults, frame times and rendering against the same run with `0` |
| `VICTORY_WEATHER=game\|fix\|varied` | Optional weather fixes for build 1.0.2.1. `game` (default) leaves stock weather untouched; `fix` repairs the title's 3 schedule bugs in place while preserving story and seasons (PengVIn `#1209`); `varied` cycles all weather types on the game clock (Darner / VI-Patch). Restart required; ignored for benchmark runs/routes. |
| `VICTORY_AMBIENT_ALPHA=1` | Dust and particles indoors: their light volume is held to this multiple of the light around, so the walls' sky light does not turn them into white specks and haze (0: the title's own) |
| `VICTORY_PAGES=1` | Enable dynamic 64 KiB page residency migration between RAM and VRAM (off by default: static 2 MiB VRAM pools `1w`/`5w` stay on VRAM via `VICTORY_STATIC_VRAM`, while disabling dynamic 64 KiB moves removes `anchor_va` GPU stalls and CPU touch waits) |
| `VICTORY_STATIC_VRAM=0` | Keep static write-combined pools (`1w`/`5w`) as 64 KiB paged pools instead of contiguous 2 MiB-aligned VRAM allocations when card room has at least 2 GiB headroom |
| `VICTORY_CARD_MARKS=0` | On by default: when the title maps or unmaps part of a pool of the card's memory, only the marks that change are written to the map of pages on the card (the marks are the same). `0` marks every place of the pool again at each change, as before, which for a pool shown page by page costs time in the square of its places |
| `VICTORY_CROSS_QUEUE_JOIN=0` | On by default (`1`): joins ready submissions across console queues (Direct and Compute) into one `ExecuteCommandLists` batch. Can hurt frame rate badly on 6-core CPUs, Ryzen 5800X3D, and RDNA 4 (RX 9000) setups; set it to `0` there to restrict joining to one queue at a time |
| `VICTORY_CORES=fast` | CPU thread placement (`fast`, `title`, `free`). Default `fast` binds title threads to the highest-L3 / fastest core class and pins background workers to secondary cores on hybrid or dual-CCD CPUs, while passing valid title affinity through untouched on uniform single-CCD CPUs (dropping masks that exceed the process's logical CPUs); `free` drops all title affinity masks and disables worker pinning; `title` maps Xbox cores 0 to 13 onto distinct physical cores on CPUs with 14 cores or more |
| `VICTORY_RECORDING_THREADS=auto` | Parallel title command-recording worker threads (`auto`, `5`, `6`, `7`, `8`). Default `auto` scales to high-core-count CPUs (`8` on 24+ logical CPUs, `6` on 20–23, built-in `5` below 20 to avoid SMT contention on 6C/12T and 8C/16T hosts) on retail build 1.0.2.1 with async compute enabled; `5` leaves the title's built-in five threads untouched |
| `VICTORY_RECORDING_ASYNC_COMPUTE=1` | Keep async compute enabled when `VICTORY_RECORDING_THREADS` raises recording workers above 5 (default `1`; `0` disables async compute for A/B comparison) |
| `VICTORY_SSBO_VECTORIZE=0` | Keep `robustBufferAccess2` on SSBOs/UBOs instead of relaxing them to `VK_EXT_pipeline_robustness` `ROBUST_BUFFER_ACCESS_EXT` in `vkd3d-proton` (changes the pipeline cache key; off reuses the unvectorized cache) |
| `VICTORY_PAGES_SEEN=1` | Title memory the card was shown and the processor never touched moves to the card too. Off by default |
| `VICTORY_PAGE_AUDIT=1` | Measurement: a page that goes to the card is summed, and summed again from the card when the processor first reaches it or it comes down; the `page touches:` line counts the pages the card changed. Touch waits are longer with it, and pages move whole (as with `VICTORY_PAGE_COPIES=0`). Off by default |
| `VICTORY_PAGE_READS=1` | Measurement: the `page reads:` line counts what asks the card to read title memory where it lies (geometry, descriptor tables, the buffers they name, ray-tracing structures, title buffers in place), by pool and by whether the pages were on the card or in RAM, and each pool's pages the card read lately by why they are where they are. Every such ask looks its pages up. Off by default |
| `VICTORY_PAGE_COPIES=0` | A page that goes to the card moves there whole, and back at the processor's next touch, which waits for the move. By default it gets a copy on the card and keeps its own memory, and no touch waits |
| `VICTORY_TITLE_VRAM_MB=<MB>` | The card's room for title memory. By default what the processor reaches of the card minus 12 GiB on >14 GiB cards (8 GiB on a 20 GB card), or `5/16` of reachable VRAM on <=14 GiB cards (~2.5 GiB on an 8 GB card), clamped to `[1 GiB, reached - 4 GiB]` |
| `VICTORY_ONWARD_MB=<MB>` | How far past the address of a root buffer the card is shown the title's memory as it is mapped (64; 4 to 1024, and 1024 is what it was). Fewer pages are written into the card's page tables with less; 16 was tried and showed more flicker and wrong textures for no gain. Geometry or textures that are missing or wrong with the default and right with 1024 are read further on than that |
| `VICTORY_TEXTURE_ROOM_PERCENT`, `VICTORY_TEXTURE_ROOM_CAP_PERCENT` | Where new host textures stop (86, or 90 on >=16 GiB budgets) and the hard cap (92, or 94 on >=16 GiB budgets), in percent of the card's budget |
| `VICTORY_TEXTURE_KEEP=line` | Idle texture copies are let go by the room line instead of at a fixed 80/86/92 %. Needed with a room line under 80. Off by default |
| `VICTORY_LATE_MOST=<n>` | Host lists in flight before a submission waits for them (512; 64 to 1024) |
| `VICTORY_PRESENT_PACE=0` | On by default. Paces each non-framegen `Present` against the prior presented frame's GPU landing (after submitting the current frame's copy list) to prevent back-to-back 2x frame-time combs while keeping the GPU fed |
| `VICTORY_SKIP_BINK=1` | Legacy alias for intro-only skipping (`all` also falls back to intro-only). Broad skipping can crash in-game videos (#358); prefer `VICTORY_SKIP_INTRO=1`. Off by default |
| `VICTORY_SKIP_INTRO=1` | Skip only the intro movie, straight to the menu (the other movies play) |
| `VICTORY_WARM=0\|all` | `0`: open the game without preparing pipelines first (made at first use). Unset: warms the early-use startup subset (`config/early-pipelines.seed.txt` + learned `early-pipelines.txt`) before play, leaving the tail for idle background warming. `all`: warm the entire catalog synchronously |
| `VICTORY_WARM_ALL=1` | With `./run.sh warm`: warm the entire pipeline catalog instead of the default early-use subset (`--used`) |
| `VICTORY_WARM_REST=0` | Disable the idle (`Nice=19`, `CPUSchedulingPolicy=idle`) background `um-warm-rest.service` tail-warming job launched after a clean non-benchmark play exit |
| `VICTORY_PSO_PRELOAD=0` | Disable background RAM preloading of early `.pso` blobs (up to 256 MiB, scaled down on low-RAM hosts) during game startup |
| `VICTORY_GFX12_HIZ_WA=0` | Opt out of the default `radv_gfx12_hiz_wa=partial` RDNA 4 (GFX12) HiZ workaround exported by `run.sh` (no-op on RDNA 2/3; any explicit `radv_gfx12_hiz_wa` env var always wins) |
| `VICTORY_MESH_ONE_DIM=0` | Indirect mesh records with a zero second or third count run no group, as before (beaches shaded black). By default they run as their first count alone |
| `VICTORY_THIN_URGENT=0` | Lists the title submitted wait behind lists still being recorded, as before. By default they are translated first |
| `VICTORY_DSTORAGE_ORDER=fair`, `VICTORY_DSTORAGE_WAKE=all` | DirectStorage shares its workers between queues and wakes them all for a read, as before. By default the oldest batch goes first and one worker wakes for each read |
| `VICTORY_DSTORAGE_LIBDEFLATE=0` | On by default: DirectStorage zlib streams are inflated by libdeflate (C, MIT; Rust bindings libdeflater, Apache-2.0; pinned 1.26.1) in one call instead of by zlib-rs. Set to `0` to revert to zlib-rs |
| `VICTORY_BCPACK_SCALAR=1` | Force the scalar BCPack decoder instead of the default AVX2/SSE4.1/SSSE3 SIMD path |
| `VICTORY_DETILE_AVX2=1` | Opt-in zero-alloc AVX2 64 KiB BCn texture detiling (default off; preserves legacy detile path by default; aimed at low-power/CPU-limited systems) |
| `VICTORY_SKIP_SDK_CHECK=1` | Skip the `clang-cl`/`lld-link` Windows SDK compiler probe in `build.sh`/`setup.sh` (still checks `VC` and `Windows Kits` exist) |
| `VICTORY_SKIP_LIB32_CHECK=1` | Skip the old-WoW64 32-bit `glibc`/`FreeType` check before creating a fresh Wine prefix in `setup.sh prefix` |
| `PATCHED_WINESERVER=/path/to/wineserver` | Explicit wineserver override for the selected Wine runtime. Must match the client's protocol version. Do not mix Wine builds in a running prefix; close its other sessions before switching. |
| `VICTORY_CARD_DIRTY_SCAN=1` | Every copy in the card's memory is walked at each submission, as before. By default only the copies touched since the last one |
| `VICTORY_QUAD_GUARD=1` | Pixel quad reads give 0 from lanes that did not run the block, for glass that flashes colored blocks. Changes the shader cache key. Off by default |
| `VICTORY_POOL_MOVE=0` | On by default (`1`): relocate live textures out of sparse/draining 64 MiB texture blocks so fragmented heaps empty and return to the driver (`VICTORY_POOL_MOVE_MB`, default `128`, sets the pressure budget). Set to `0` to disable |
| `VICTORY_PLACED_COPIED=1` | A GPU copy into a texture also goes into the views the title placed over it before (baked prints, tattoos, make-up). Off by default |
| `VICTORY_ODD_VIEWS=<0..3>` | Which placed texture views name no texture, so that nothing is made or read for them and their slot shows the null or neutral view. `3` by default: a view at an address whose low byte is not zero (no console texture starts there), and an `R9G9B9E5` view at a bare 4 GiB boundary from 4 to 128 GiB where no texture the host writes starts; such a view also claims no memory in the table of placed views. `1`: only an address with a low byte. `2`: also every view at such a boundary (streamed textures placed there then show grey). `0`: off |
| `VICTORY_DIRECT_ALIAS=0` | Disable zero-copy `R32_UINT` / `R32_TYPELESS` to `R9G9B9E5_SHAREDEXP` relaxed format casting (`CreateCommittedResource3`) and fall back to duplicate host alias textures + copies. On by default when the driver supports it |
| `VICTORY_DEMAND_VRAM=0` | Disable demand-promoted VRAM for large write-combined unified-memory pools (`1w` at 2 MiB huge-page chunks, `5w` at 64 KiB physical pages, starting in system RAM and promoting only GPU-read pages to VRAM) and fall back to monolithic static VRAM (`VICTORY_STATIC_VRAM`). On by default |
| `NOSAM=1` | RADV keeps its command buffers and uploads in system memory (`RADV_PERFTEST=nosam`). Off by default: the picture flickers less without it |
| `KEEP_FREE=<MiB>` | RAM left to the system when setting the game's memory cap (2048 on hosts with up to 18 GiB of RAM, 8192 above that) |
| `MUTE=1` | No sound |
| `LSFGVK_PROFILE=<profile>` | [lsfg-vk](https://lsfg-vk.dev) 2.x frame generation with that profile of its `conf.toml` (`LSFG_PROCESS=<entry>` for lsfg-vk 1.0; `run.sh` then sets `VICTORY_LSFG_V1_BRIDGE=1`, which gives the game's Vulkan device the surface and swap chain extensions that version looks for). Off by default |
| `VICTORY_MENU=0` | No settings menu on `F1`. Its rows, descriptions and defaults come from `run.conf.default`; it edits `run.conf`. In it, `F10` saves and restarts the game |
| `VICTORY_PANEL=full` | The performance panel: `full`, `compact`, `fps` or `off` (`F3` hides it, `Shift+F3` steps through modes, `F3+Arrows` moves corner, `F3+ +/-/0` resizes, `F3+R` resets rolling lows/hitches) |
| `VICTORY_PANEL_LOCATION=topleft` | Performance panel startup location: `topleft`, `topright`, `bottomleft`, `bottomright`. Shorthand `tl`,`tr`,`bl`,`br` also accepted |
| `VICTORY_LOG=info` | Log level: `info`, `warn`, `error`, `off` |
| `VERBOSE=1` | Wine, vkd3d-proton and DXVK log lines back on (off by default) |
| `VICTORY_PRESET=<name>` | `potato`, `low`, `medium`, `high`, `ultra` or `custom`: a named preset loads `presets/<name>.conf` under `run.conf` and the command line; `custom` leaves all settings purely to `run.conf` (selected automatically by Xmemlauncher and the `F1` menu when you edit any preset setting) |
| `VICTORY_FIDELITYFX_FRAMEGEN=1` | AMD frame generation on the frames FSR 4 upscales (needs `VICTORY_FSR` and `./setup.sh fsr4` once more for its DLL). Off by default. **Set it together with `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1` and `VICTORY_UI_PLANE=3840x2160`**: see [Frame generation](#frame-generation) |
| `VICTORY_FIDELITYFX_FRAMEGEN_DIRECT=1` | With frame generation: frames are generated on our own queue, without AMD's proxy swap chain; the real frame is shown half a frame after the generated one. **Set it whenever frame generation is on**: the proxy costs about a quarter of the rendered frames here |
| `VICTORY_FIDELITYFX_FRAMEGEN_DEBUG=<flags>` | Frame generation's debug flags; the log counts replaced and missing inputs |
| `VICTORY_PRESENT_TIMING=1` | Logs each present: time in Present, generated frames, display timestamps |
| `VICTORY_FSR_HOST=1` | Without `VICTORY_FSR`: PC FSR 4 serves the title's own upscaling at its own sizes, on any profile |
| `VICTORY_UI_PLANE=3840x2160` | The interface on a 4K plane of its own over the scene, with FSR too. **Set it whenever frame generation is on**: without it the interface glitches. Regular Series X play at `2560x1440` defaults to the 4K plane to keep map selections aligned (#887), including with FSR. Fixed benchmark profiles retain their previous defaults. At `1920x1080` without FSR a split plane is on by default. `VICTORY_UI_PLANE=0` opts out. |
| `VICTORY_PILLARBOX=1` | With `VICTORY_FULLSCREEN=1`: black bars on a screen that is not 16:9 |
| `VICTORY_ULTRAWIDE=1` | Enable native ultrawide / custom aspect-ratio patching (`21:9`, `32:9`, `16:10`) on build 1.0.2.1; allows custom `<w>x<h>` values in `VICTORY_OUTPUT` (e.g. `3440x1440`, `2560x1080`, `5120x1440`, `2560x1600`) with corrected horizontal FOV, HUD layout, and map cursor bounds (default `0`, leaving 16:9 untouched) |
| `VICTORY_HUD_SCALE=1.0` | Optional HUD scale multiplier when `VICTORY_ULTRAWIDE=1` (`0.8` to `1.5`, default `1.0`) |
| `VICTORY_HDR=1` | HDR10 output: the game is told the display is HDR (`VICTORY_HDR_NITS`, 1000, is the peak brightness it is told) and presents ST.2084 PQ/BT.2020, including two-plane 4K SDR UI and F3/F1 HUD compositing at 203-nit reference white. Needs an HDR display with `VICTORY_WAYLAND=1` (sets `DXVK_HDR=1` automatically) or `gamescope --hdr-enabled`; without one the log says so and the frame goes out as SDR. Off by default |
| `VICTORY_WAYLAND=1` | Opt-in native Wayland Wine driver (`WINE_GRAPHICS_DRIVER=wayland`, `WINE_USE_EGL=1`, `WINE_DISABLE_FULLSCREEN_HACK=1`) for direct Wayland VRR and desktop HDR10 without Gamescope (requires a Wayland session and Proton with `winewayland.drv`, e.g. GE-Proton). Off by default (`0` = X11/XWayland). Skipped automatically inside Gamescope unless `--expose-wayland` is active |
| `VICTORY_WAYLAND_MONITOR=<output>` | Optional primary output connector for native Wayland (e.g. `DP-1`, `HDMI-1`; sets `WAYLANDDRV_PRIMARY_MONITOR`). Unset or `auto` uses automatic selection |
| `VICTORY_PRESENT_MODE=<mode>` | Optional Vulkan swapchain present mode (`auto`, `mailbox`, `fifo`, `immediate`, `fifo_relaxed`, `fifo_latest_ready`; sets `VKD3D_SWAPCHAIN_PRESENT_MODE`). `auto`/`mailbox` is recommended for VRR (avoids compositor present-wait stalls); `fifo` enforces strict 1:1 VSync capped at monitor refresh rate; `immediate` allows tearing where supported |
| `VICTORY_NATIVE_INPUT=0` | On by default (`1`): context-aware PC keyboard/mouse bindings (`config/native-keys.default.txt`, override with `VICTORY_NATIVE_KEYS=<file>`, `VICTORY_KEYBOARD_EVENTS=0\|1\|log`), direct 1:1 mouse camera, native world-map mouse, and aircraft/vehicle controls. Set `=0` for the fallback or static (`VICTORY_KBM_PC=1`) pad layouts; see [docs/CONTROLS.md](docs/CONTROLS.md) |
| `VICTORY_MOUSE_CAMERA=direct` | Mouse camera mode: `direct` (default, 1:1 raw look hook without stick smoothing/deadzone; `VICTORY_MOUSE_SENS`, `VICTORY_ADS_SENS`, `VICTORY_MOUSE_CAMERA_SENS`, `VICTORY_MOUSE_INVERT_Y=1`) or `stick` (emulated right stick). Hold `Left Alt` for 360° right-stick minigame drag |
| `VICTORY_MOUSE_SINK=0` | Opt-out for the dedicated raw mouse input thread (on by default: registers `RIDEV_INPUTSINK` on a hidden window thread so raw mouse packets reach direct camera look immediately instead of clumping on the title's ~40 ms message pump; set `=0` to keep `WM_INPUT` on the title window) |
| `VICTORY_MAP_MOUSE=full` | World map mouse control: `full` (default: real cursor, click=`A`, drag pan, cursor-pivot scroll zoom, RMB=`B`, MMB=`X`, X1/X2=`LB`/`RB`; `VICTORY_MAP_DRAG_SENS`, `VICTORY_MAP_DRAG_INVERT=1`, `VICTORY_MAP_WHEEL_INVERT=1`), `wheel` (scroll zoom only), or `0` (off) |
| `VICTORY_VEHICLE_AUTO_CENTER=auto` | Vehicle camera auto-center: `auto` (default, 1.5 s hold after mouse movement), `off` (never auto-centers), or `on` (stock behavior). Press `F8` in-game to cycle live |
| `VICTORY_LMB_MELEE=1` | Off by default: on foot while unarmed, LMB also presses `X` (melee punch) |
| `VICTORY_PROMPTS=auto` | On-screen button prompts: `auto` (default: PlayStation for connected DualSense/DualShock or Sony flags, Xbox for XInput/HID gamepads, else PC keyboard keycaps), `xbox` (stock), `keyboard` (PC keycaps), or `playstation` (PS symbols) |
| `VICTORY_KBM_PC=1` | Static controller-style PC keyboard/mouse layout when paired with `VICTORY_NATIVE_INPUT=0` (setting `VICTORY_KBM_PC=1` alone keeps Native PC mode active); see [docs/CONTROLS.md](docs/CONTROLS.md) |
| `VICTORY_PAD_FOCUS=0` | On by default (`1`): physical controller input is neutral while the window is unfocused, without disconnecting the controller. Set `0` to accept input while unfocused. |
| `VICTORY_ONE_PAD=0` | On by default (`1`): merge keyboard and host controllers into one persistent gamepad. Set `0` to expose individual controllers and a stand-in only when none are connected. |
| `VICTORY_DEBUG_PAD=1` | Diagnostic: logs stand-in pad state changes; see [docs/CONTROLS.md](docs/CONTROLS.md) |
| `VICTORY_INPUT_TIMING=1` | Diagnostic: logs one bounded 1 s GameInput timing aggregate per second (poll/source/publish/callback/lock/backlog microseconds; no input values logged). Off by default |
| `VICTORY_DUALSENSE=1` | DualSense on USB: light bar, adaptive triggers and haptics as the PS5 build sends them (`VICTORY_HAPTICS_GAIN_DB`, 8), with its notch on R2 in vehicles, its split of rumble between the motors and vibration per zone (`VICTORY_PAD_EFFECTS_LOG=1` logs each change of a trigger's effect) |
| `VICTORY_DUALSHOCK=1` | DualShock 4: light bar colours |
| `VICTORY_RUMBLE_GAIN=2` | Controller motor strength (0.5 to 8); `VICTORY_DUALSENSE_RUMBLE=0` leaves a Sony controller's motors alone |
| `VICTORY_LOD_SCALE`, `VICTORY_SMALL_CULL`, `VICTORY_VEHICLE_LOD_BIAS` | How far detailed models reach (0.05 to 1.0), when small objects are left out (1.0 to 16.0), how soon far vehicles are simplified. Fewer draws, more pop-in |
| `VICTORY_LOW_SHADOWS`, `VICTORY_SHADOW_CASCADES`, `VICTORY_SHADOW_DIST`, `VICTORY_GRASS_SHADOWS`, `VICTORY_SHADOW_EXTRAS`, `VICTORY_LOW_VOLUMETRIC`, `VICTORY_VOLUMETRIC_QUALITY`, `VICTORY_TREE_QUALITY`, `VICTORY_TREE_DIST_SCALE`, `VICTORY_TREE_TESS`, `VICTORY_FOLIAGE_TIER`, `VICTORY_TESS_LOW`, `VICTORY_ITER_TIER`, `VICTORY_WORLD_DIST_SCALE` | The engine's own shadow, volumetric, tree/foliage and world distance settings; values and what each does are in `run.conf.default`. Unset leaves the title's own except `VICTORY_TREE_QUALITY` and `VICTORY_FOLIAGE_TIER`, which default to Ultra (`3`) on Series X to push out the 3D-to-impostor tree switch and unlock the sharpest octahedral impostor tier (`title` restores stock; Series S keeps stock) |
| `VICTORY_GLASS_DITHER_OFF=1`, `VICTORY_GLASS_DIRT_OPACITY=0.4`, `VICTORY_KILL_CONTINUE=1` | House window glass: no stripes that blink every other frame, no grey drips, no frosted-glass lines. Each changes the shader cache key. Off by default |
| `VICTORY_WARM_JOBS=<n>`, `VICTORY_WARM_SYNC=1` | Processes that prepare pipelines (half the processors, at most 16; lower it if preparing stalls); sync each prepared file to the disk as before |
| `VICTORY_LIST_JOBS=<n>` | Threads that translate command lists during play. Accepts 1–16 and uses at most the available logical CPUs. Automatic uses up to 10 |
| `VICTORY_KEEP_HOST_BUFFERS=0` | On by default. Keeps host list and prelude command memory instead of recreating allocators every 60 s while VRAM stays within 92% of budget, avoiding AMDGPU GPUVM unmap/TLB flush bursts |
| `VICTORY_BATCH_FINAL=0`, `VICTORY_RENEW_IN_PASS=0` | Both on by default: keep indirect clamp batches across title barriers that do not finalize indirect arguments, and fold the list's first budget renewal into its single-group clamp pass |
| `VICTORY_INDIRECT_BATCH_WIDE=0`, `VICTORY_INDIRECT_BATCH_SOURCES=8` | Wide 1,024-job / 4-source chunked indirect clamp table is on by default (`VICTORY_INDIRECT_BATCH_WIDE=0` returns to 256-job tables; `VICTORY_INDIRECT_BATCH_SOURCES=8` widens to 8 sources per table) |
| `VICTORY_INDIRECT_SPLIT_AFTER_WRITE=0` | On by default. Reclamps indirect draw and mesh arguments after compute writes to avoid reusing stale culling counts. |
| `VICTORY_RECORD_PLACES=0`, `VICTORY_RECORD_RANGES=0` | Both on by default (`1`): textures read their slot-table places from their record (`2` for typed buffers too when ranges are off), and raw/constant buffers read their address range from their record without the host range table. Changing either changes the shader cache key |
| `VICTORY_RECORDS_VSHARP=0` | On by default when `VK_EXT_descriptor_heap` 32-byte raw buffer `V#` probe succeeds (`VICTORY_RECORDS_COPY` and `VICTORY_RECORD_RANGES` on): embeds `heap_copy`, `uav_aside`, and `aside` table slots inside `HostHeap` with direct hardware 16-byte raw `V#` descriptors so buffer loads/stores skip `record_carried` indirection and software bounds checks. Changes the shader cache key |
| `VICTORY_RECORDS_TSHARP=0` | On by default when `VICTORY_RECORDS_VSHARP` and the 32-byte `T#` staging probe succeed: mirrors live canonical texture and typed-buffer descriptors directly at `+TSHARP_DELTA` inside `HostHeap` so shaders skip `RECORDS_SELF -> heap_copy.word3 -> HostHeap[slot]` SMEM indirection. Changes the shader cache key |
| `VICTORY_EARLY_DEPTH=0` | On by default: emit `ForceEarlyDepthStencil` on every pixel shader that asks for early depth without exporting depth/stencil/coverage (`0`: cell-window prepass only). Changes the shader cache key |
| `VICTORY_CACHE_PRUNE=1` | Off by default: have `victory shaders` remove translations unused for 14+ days and `victory warm` remove older pipeline-cache key folders (keeping the newest) |
| `VICTORY_BENCH=rt`, `VICTORY_BENCH=nort` | A benchmark run with fixed settings (4K, FSR quality, `VICTORY_FRAME_INTERVAL_MS=0`, ray tracing on or off) that closes itself after `VICTORY_BENCH_MINUTES` (5); writes `bench_stats.txt`, `bench_results.txt` ([PortWatch](https://portwatch-vi.xyz/lab/#report)), `buildwatch_report.txt` and `buildwatch_benchmark.json` ([BuildWatch](https://buildwatch.online/)) under `local/benchmark/`. The `F1` menu's benchmark rows start the same run. Add `BENCH_NO_RESTART=1` to exit instead of restarting into normal play, `BENCH_PROFILE=buildwatch` for BuildWatch's 1440p FSR quality profile (`*-buildwatch/`), or `BENCH_USE_CONF=1` to keep your `run.conf` resolution/FSR/console settings (`*-conf/`, marked non-PortWatch) |
| `VICTORY_METER_OCCLUDED=1` | The frame meter also counts frames the swap chain did not show because the window is covered, for timing runs behind other windows. Off by default |
| `VICTORY_BENCH_ROUTE=downtown` | Fixed benchmark route (`downtown` for reproducible comparisons, or experimental `drive`); see [Benchmark routes](#benchmark-routes) |
| `VICTORY_BENCH_GROUND_WAIT=<60..300>` | Ground-streaming wait timeout in seconds before route timing starts (default `60`; use the same value in both A/B arms on cold-cache runs) |
| `VICTORY_AUTO_ENTER=1` | Taps Enter past the title start screen on plain play runs too (stops permanently once menus or the world draw `>= 100` calls/frame for 8 consecutive frames; up to 5 minutes) |
| `VICTORY_KEYS=1` | Log game-side keyboard events as the title reads them |
| `VICTORY_KEYS_FILE=<file>` | Diagnostics build: holds the keys the file names, to drive a running game from a shell |
| `VICTORY_DSP_CONVOLVE=0` | On by default: disable mono audio DSP convolutions (falls back to short pass-through / silence) to isolate DSP CPU load. Either way, an impulse response the game says is longer than `0x80000` floats (about 5 s; its longest is 2.5 s) is not read, and its stream is silent; with convolutions on, the log's `audio DSP response in a layout not known` line gives its `floats` |
| `VICTORY_DSP_ASYNC=0` | On by default: convolutions complete on a DSP thread of ours, beside the title's mixing thread, as on the console's coprocessor. 0 runs them on the title's thread when submitted. See docs/AUDIO-STUTTER.md |
| `VICTORY_APU_THREADS=<n>` | Threads decoding Opus (`xapu`), default a quarter of the cores, 2-4; a stream's commands in order, streams at once. 0 decodes on the title's thread when queued. See docs/AUDIO-STUTTER.md |
| `VICTORY_DSP_DUMP=1` | Saves each distinct impulse response the game hands the audio DSP (phone and radio voices, reverbs) to `local/dsp/`, for `tools/dsp-ir.py` to work out their layout |
| `VICTORY_OCCLUSION_FAR=0` | On by default: binds a `128x72` `R32_FLOAT` far-depth (`1e6`) stand-in instead of null/neutral when the CPU occlusion depth image is pending or unmade, preventing single-frame scene occlusion culling drops |
| `VICTORY_PLACED_BY_VIEW=0` | On by default: derives buffer extent from the view's element range when a placed buffer resource description has width 0 (used by prop and tree batch culling UAVs) |
| `VICTORY_SNAPSHOT_UAV_TABLES=0` | On by default: snapshots sparse `by_descriptor` slots of non-indexed compute UAV descriptor tables into a 16 MiB ReBAR VRAM ring (`records::uav_aside`) so next-frame `HEAP_COPY` updates cannot overwrite culling tables still in flight |
| `VICTORY_QUAD_MASK=0` | On by default: compiles lazy non-blocking quad-masked pixel shader variants (`USER_QUAD_MASK`) for partial `SetQuadSampleMask` draws (LOD cross-fade / foliage fade stippling) instead of drawing masked quads whole |
| `VICTORY_HIDE_TEX_PAGES=0` | On by default: keeps interior 64 KiB pages of live placed textures and `CopyPageMappingsBatchX` `r.kind == 1` tiled mappings hidden from the GPU VM at `lazy::bind` (with automatic `want()` reclaim for buffers), reducing kernel VM update stalls on `cs_submit` |
| `VICTORY_SKIP_IMAGE_HEAP_CLEAR=0` | On by default (`run.sh`): passes `memory_allocator_skip_image_heap_clear` in `VKD3D_CONFIG` to skip redundant GPU `FillBuffer` zero-clears on `DENY_BUFFERS` texture pool heaps |
| `VICTORY_HEAP_ROBUSTNESS=<1\|strict\|0>` | Default `1` (`run.sh` keeps vkd3d-proton's global descriptor-heap bounds clamp on for third-party DXIL shaders like RDNA 4 FP8 FSR 4 and Frame Generation, while Victory tags its own preclamped lifted pipelines via `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP` to elide redundant per-descriptor `s_min_u32` clamps); set `=strict` to clamp lifted pipelines too, or `=0` to disable globally (`VKD3D_CONFIG=no_default_heap_robustness`) |
| `VICTORY_SMEM_MITIGATION=1` | Off by default (`run.sh` passes `nosmemmitigation` in `RADV_DEBUG`): re-enables RADV's sparse-residency-buffer null-PRT SMEM descriptor bit-clear (`s_bitset0_b32 14` + 4-SGPR descriptor copies on `s_buffer_load`; Victory only creates reserved tiled textures, never sparse residency buffers) |
| `VICTORY_DISABLE_DCC_STORES=0` | On by default (`run.sh`): sets Mesa's `radv_disable_dcc_stores=true` (GFX10–GFX11.5 / RDNA 2–3 only) so `STORAGE` images stay hardware L2-coherent on `tcc_rb_non_coherent` GPUs instead of forcing per-barrier L2 invalidations, while keeping DCC/HTILE active on non-`STORAGE` render and depth targets |
| `VICTORY_TEXTURE_PREWARM_MB=<MB>` | Pre-warmed 64 MiB texture-pool VRAM blocks allocated during startup (defaults to `8192` MiB / 128 blocks on ≥16 GiB budgets, `0` disables) to avoid mid-gameplay `bo_create` / `vm_update_wait` stalls |
| `VICTORY_IMAGE_FENCE=<0\|1>` | Auto by default: always fences newly allocated committed buffers before shared descriptor publication, and fences committed textures unless RADV confirms inline `RADEON_FLAG_UM_IMAGE_WAIT` (large image chunks and dedicated VRAM images) via `VK_MEMORY_ALIAS_IMAGE_WAIT_BIT_RADV`; set `=1` to force full graphics-fence waits on all committed textures too, or `=0` to disable |
| `VICTORY_PLACE_COMPUTE_COPY=0` | On by default: routes eligible placed-buffer copies through the compute copy shader instead of `CopyBufferRegion` to avoid transfer-queue / PFP synchronization overhead |
| `VICTORY_BAKE_SOURCES_ONLY=0` | On by default: restricts placed-copy source tracking to active bake sources rather than scanning every placed resource |
| `VICTORY_THIN_PRIORITY=<n>` | Optional Win32 thread priority override for `list::thin` background translation workers |
| `VICTORY_DSTORAGE_WORKERS=<n>` | Optional DirectStorage worker count override (`1..=64`; default `(logical / 4).clamp(2, 4)`, 4 on 16-thread CPUs) |
| `VICTORY_DSTORAGE_PRIORITY=<n>` | Optional Win32 thread priority for DirectStorage workers (default `-2` / `THREAD_PRIORITY_LOWEST`, Wine `nice +6`) |
| `VICTORY_LDS_BOUNDS=0` | On by default: bounds shader LDS accesses to the title's declared shared memory size (out-of-bounds reads return 0, writes and atomics are dropped), matching console hardware. Changes the shader cache key when disabled |
| `VICTORY_HDR_CLAMP=0` | On by default: clamps 32-bit float pixel colour exports to `[-65024, 65024]` (largest finite `R11G11B10_FLOAT`) in addition to zeroing NaNs, preventing finite HDR spikes from overflowing FP16/R11G11B10 targets to `+Inf`. Changes the shader cache key when disabled |
| `VICTORY_COMING_WAITS=0` | On by default: defers texture staging/uploads when DirectStorage is actively writing into overlapping 64 KiB pages, re-queuing the texture once the write finishes |
| `VICTORY_PASS_REFRESH=<0..4>` | Threads (the texture-slot pass's own among them) that read, hash and detile the textures the pass's list uploads before the list goes to a submission, so that the submission's refresh finds their staging buffers filled. `3` by default. `0`: off, and nothing is read before the submission (this does not bring back the pass thread's earlier read of every upload of its list) |
| `VICTORY_TABLED_FIRST_DUE=0` | On by default: preserves a queued tabled texture slot's earliest due frame when rewritten every frame so it does not starve |
| `VICTORY_PARTLY_CLAMP=0` | On by default: clamps SRV `MostDetailedMip` on partly mapped placed textures to the first fully mapped level until all mip pages arrive |
| `VICTORY_KEEP_GPU_WRITTEN=0` | On by default: preserves individual GPU-written mip levels across deferred uploads from title memory |
| `VICTORY_UNIFORM_GUEST_LOADS=1` | Off by default, experimental: uniform descriptor selection for guest loads proven uniform across a dispatch |
| `VICTORY_CLUSTER_GUEST_LOADS=1` | Off by default, experimental: group up to eight consecutive guest loads proven on a common page |
| `VICTORY_BAKE_SOURCES_ONLY=0` | On by default: prepare only named source textures for decoration bakes when the layout is recognized (`=0` forces the full broad texture pass before every bake) |
| `VICTORY_PLACE_COMPUTE_COPY=0` | On by default: run aligned non-overlapping placed buffer copies (up to 4 MiB) on a compute copy shader instead of `CopyBufferRegion` to avoid `TRANSFER_WRITE` CB/DB EOP flushes and intermediate copy buffers (`=0` uses `CopyBufferRegion`) |
| `RADV_UM_AHEAD_WAIT=0` | On by default (RADV winsys): waits in userspace before taking winsys/UM locks or kernel `vm->root.bo->resv` when a queue approaches `amdgpu.sched_jobs` ahead of the GPU, with a zero-syscall user-fence (`fence_map`) fast path |
| `RADV_UM_AHEAD_LIMIT=<n>` | Overrides the userspace pre-lock ahead-wait threshold (default `amdgpu.sched_jobs - 2`, clamped to `sched_jobs`) |
| `RADV_UM_AHEAD_STATS=1` | Prints 5 s RADV `ahead_wait` telemetry (`submits`, `prewaits`, `in_lock`, `uf_skips`, `slept_over_20us`, `wait_ms`, `capped`, `held`). Off by default (zero hot-path overhead) |
| `RADV_QUEUE_BO_LOG=<file>` | Appends queue-owned preamble/scratch/ring BO lifecycle and last-fence busy/completion records to `<file>` for GPUVM fault forensics. Off by default |
| `RADV_SHADER_VA_LOG=<file>` | Appends compiled RADV shader binary VA ranges (`[va_start, va_end)`) and stage/hash metadata to `<file>` for GPUVM instruction-page fault forensics. Off by default |
| `VICTORY_RADV_BRIDGES=<mask>` | On by default (`15` on patched RADV; `0` disables): bitmask of direct DXIL → `dxil-spirv` → RADV hardware shader bridges (`1` = `RADV.alu` `fma_f32_to_f16_amd`, `2` = `RADV.tex_gather` for `image_gather4`/`_l`/`_l_o`/`_b`, `4` = `RADV.cube_raw` pre-projected cube coords + native `image_sample_d`, `8` = `RADV.alu` `pack_2xf16`/`f32_to_f16_lo` feeding RADV's native hardware `d16` pass). Included in the shader cache key |
| `VICTORY_NO_FWPOOL_GUARD=1` | Disable the load-time re-entrant `CRITICAL_SECTION` guard on `title+0x5247960` (8-worker `fwPool` archetype race fix; active by default on build 1.0.2.1). Set to `1` only for A/B comparison or troubleshooting |

To compare raw SRV load reuse across branches, use `VICTORY_SHADER_OPT=319` for the default passes (which include
write-free buffer / host-table `FIXED` reuse) and `VICTORY_SHADER_OPT=447` to add the experimental `DOM_LOADS` pass.
The shader cache keys include this setting. Compare the same capture with warm pipelines and check both the resulting
image and GPU frame time.

## Patches

`patches/` holds what changes in Mesa, vkd3d-proton and Wine (`<name>.<submodule>.patch`: in a submodule of it).
`patches/linux-pv/` also carries optional GFX12 (RDNA 4) `amdgpu` kernel recovery and devcoredump patches (not applied automatically by `./setup.sh`; see `patches/linux-pv/README.md`).
Edit under `deps/<name>`, rebuild with `./setup.sh <name>`, save with `tools/patch.sh <name>`. RADV's pipeline cache
key is pinned (`RADV_BUILD_ID` in `setup.sh`), so a Mesa rebuild keeps the pipelines unless the Mesa version or the
patch's compiler part changed: `./setup.sh mesa` then stops and asks for a new id, and the pipelines are prepared
again at the next `play`.

## Credits

[VIctory](https://github.com/Marvisak/VIctory) by Marvisak and contributors,
through [avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX),
[fxceless](https://github.com/fxceless/victory-fork),
[DexNom](https://github.com/DexNom/VIctory),
[Belobug](https://github.com/Belobug/VIctory-Belobug-AMD),
[FQY55kai](https://github.com/FQY55kai/ZJOU-VICTORY),
[myokex](https://github.com/myokex/victory-amd),
[triippywhale](https://github.com/triippywhale/VIctory-7900XTX),
[trustno1-coder](https://github.com/trustno1-coder/VIctory-NVIDIA),
[PastiiJay](https://github.com/PastiiJay/klbf-lab), Geckomacabre,
cxy0072019-sketch and [gassy](https://codeberg.org/erry/coasting/src/branch/sex) for being a larper

VIctory xmem was created by [lobomfz](https://github.com/lobomfz) ([VIctory-xmem](https://github.com/lobomfz/VIctory-xmem))
and is developed and maintained by [Tim van Oudheusden](https://github.com/Tim-van-Oudheusden) and [goldfishdev](https://github.com/goldfishdev), with major contributions across the whole stack from [Tommie Hansen](https://github.com/tommiehansen), ongoing GPU, shader, vkd3d, input, and tuning work from [delacor](https://github.com/delacor), and the rest of its contributors. Changes taken from pull
requests keep their authors in the commit log.

[RDNA-proton-line](https://github.com/kroeeee-eeee/RDNA-proton-line) by kroeeee-eeee and
[RDNA2-proton-cherrypick](https://codeberg.org/PRBC/RDNA2-proton-cherrypick) by PedroRBC, for the twelve commits
taken from there. Those carry work from [Vertex](https://github.com/proneonn/Vertex) by proneonn,
[legendary](https://github.com/maakiopus/Legendary) by maakiopus,
[dfm](https://github.com/dfmbrollins/victory-linux-nvidia),
[VIctory-NVIDIA](https://github.com/asdaasdsaddf/VIctory-NVIDIA),
[ReVIctory](https://github.com/ReTerryDavis/ReVIctory) by zeex64 and
[victory-linux-perf](https://github.com/zocram4cc/victory-linux-perf) by zocram4cc and AscilCH.

Parts of the benchmark route follow [ViceHook](https://github.com/0x000NULL/vicehook) (MIT).
The optional weather schedule fix (`VICTORY_WEATHER=fix`), Pool 2 / transient page expansion, even render-size clamp, FSR 4 pre-exposure scaling, FrameGen HDR resize handling, indirect batch limit cleanup, early pipeline warming / `.pso` preloading / RSS compile gating, and RDNA 4 `radv_gfx12_hiz_wa=partial` default incorporate fixes and designs ported from [PengVIn](https://github.com/lobomfz/PengVIn) (GPL-3.0-or-later, including leads from [sov87/larp-weather-fix](https://github.com/sov87/larp-weather-fix)).
The optional varied weather cycle (`VICTORY_WEATHER=varied`) is adapted from [Darner](https://github.com/tyr0nsur/Darner) (GPL-3.0, building on CNF-Larp and [ZiZc3's VI-Patch](https://github.com/ZiZc3/VI-Patch)).
Intel XeSS Super Resolution support (`VICTORY_XESS`, `VICTORY_XESS_HOST`) uses reference work from [VIctory-INTEL](https://github.com/djesseazy/VIctory-INTEL) for XeSS dispatch and flag mapping and [larpcity/larp](https://github.com/larpcity/larp) for FidelityFX query handling.
[THIRD-PARTY.md](THIRD-PARTY.md) has its notice and the other attributions.

## Licence

GPL-3.0-or-later. See [LICENSE](LICENSE).

Third-party code built in from source: [libdeflate](https://github.com/ebiggers/libdeflate) (MIT, Copyright 2016 Eric
Biggers, 2024 Google LLC) through the crates `libdeflate-sys` and `libdeflater` (Apache-2.0), pinned to 1.26.1 in
`Cargo.lock`, used by `VICTORY_DSTORAGE_LIBDEFLATE`. Cargo compiles its C files with `clang-cl` against the Windows
SDK of `setup.sh sdk`, which the build uses already, so there is no extra step.


### Low-memory Linux hosts

`SWAP_MAX_MB` sets the systemd scope's swap limit in MiB (default 2048; 0 disables swap). It does not create swap or increase GPU memory. Increase it only if the host has sufficient configured swap. During play startup, a warning names each AMD DRM card with less than 10 GiB of GTT; check the selected GPU before changing kernel settings. The warning does not automatically change kernel parameters or cap memory.
