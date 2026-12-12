#!/bin/bash
# The environment as given, for restarts: nothing set below is carried over.
mapfile -d '' given < <(env -0)
restart_env=()
for kv in "${given[@]}"; do
  case "$kv" in VICTORY_BENCH=*|VICTORY_BENCH_MINUTES=*|VICTORY_BENCH_ROUTE=*|VICTORY_BENCH_GROUND_WAIT=*|BENCH_NO_RESTART=*|BENCH_USE_CONF=*|BENCH_PROFILE=*) ;; *) restart_env+=("$kv");; esac
done
source "$(dirname "$(readlink -f "$0")")/env.sh"
source "$root/tools/built.sh"
mode=$1; shift
case "$mode" in
  shaders|warm|play) ;;
  *) echo "usage: run.sh shaders|warm|play [VAR=value...]"; exit 1;;
esac
if [ ! -d "${GAME:-}" ] && [ ! -f "$root/run.conf" ] && [ -t 0 ]; then
  # First run: ask where the game dump is and keep the answer in run.conf.
  echo "No run.conf yet. Where is your game folder (the one with game_scarlett_master.exe)?"
  while read -r -e -p "Game folder: " answer; do
    answer=${answer/#\~/$HOME}
    answer=${answer%/}
    if [ -f "$answer/game_scarlett_master.exe" ]; then
      GAME=$(cd "$answer" && pwd)
      # Based on run.conf.default: its settings come commented out, so nothing
      # changes until a line is uncommented.
      {
        printf 'GAME=%q\n' "$GAME"
        echo
        sed -E 's/^([A-Za-z0-9_]+=)/#\1/' "$root/run.conf.default" 2>/dev/null
      } > "$root/run.conf"
      echo "Saved to $root/run.conf"
      break
    fi
    echo "No game_scarlett_master.exe in '$answer'. Try again (Ctrl+C to quit)."
  done || exit 1
fi
if [ ! -d "${GAME:-}" ]; then stop "no game" "write GAME=/path/to/your/dump in $root/run.conf"; fi
# Stop any idle post-exit tail warming pass before starting a new session
# so it never contends for the Wine prefix or caches.
if [ "${VICTORY_WARM_REST_CHILD:-0}" != 1 ] && systemctl --user is-active -q um-warm-rest.service 2>/dev/null; then
  echo "Stopping background pipeline warming (um-warm-rest.service)..."
  systemctl --user stop um-warm-rest.service 2>/dev/null || true
fi
# One run at a time: two share the prefix and the caches, the second fails
# with "Access denied (os error 5)" and its exit stops the wineserver under
# the first (both runs of 11:09 and of 11:22 on 2026-12-02 ended together).
running=$(systemctl --user list-units --state=active --no-legend 'um-*.scope' 2>/dev/null | awk '{print $1; exit}')
if [ -n "$running" ]; then
  echo "already running ($running): it shows no window while it prepares shaders and pipelines."
  echo "Progress: tail -f $state/run/last.log    Stop it: systemctl --user stop $running"
  exit 1
fi
if [ -z "${EXE:-}" ]; then
  if [ -f "$root/target/x86_64-pc-windows-msvc/release/victory.exe" ]; then
    exe="$root/target/x86_64-pc-windows-msvc/release/victory.exe"
  else
    exe="$root/target/x86_64-pc-windows-msvc/diag/victory.exe"
  fi
else
  exe="$EXE"
fi
if [ ! -f "$exe" ] || [ ! -f "$VK_DRIVER_FILES" ]; then stop "not built yet" "run $root/setup.sh"; fi
# A binary built from other source than the checkout's (after a git pull):
# the new switches would do nothing, without a word. EXE names a binary of
# the user's own choice, and RUN_STALE=1 starts the one there is.
if [ -z "${EXE:-}" ] && [ "${RUN_STALE:-0}" != 1 ] && want=$(source_id) && [ "$(cat "${exe%.exe}.source" 2>/dev/null)" != "$want" ]; then
  stop "the game is built from an older version" "Run ./setup.sh victory in $root, then start again. (RUN_STALE=1 starts the old build.)"
fi
for dev in /sys/bus/pci/devices/*; do
  if [ "$(cat "$dev/vendor")" = 0x1002 ] && [[ $(cat "$dev/class") = 0x03* ]]; then
    echo on | sudo -n tee "$dev/power/control" >/dev/null 2>&1
  fi
done
for k in $(env | grep -o '^VICTORY_[A-Z0-9_]*'); do unset "$k"; done
# The menu used to keep its settings in local/menu.conf, over run.conf: put
# them in run.conf, once.
if [ -f "$root/local/menu.conf" ]; then
  touch "$root/run.conf"
  cp "$root/run.conf" "$root/local/run.conf.before-menu"
  [ -z "$(tail -c1 "$root/run.conf")" ] || echo >> "$root/run.conf"
  while IFS='=' read -r name value; do
    [[ $name =~ ^[A-Za-z0-9_]+$ && $value =~ ^[A-Za-z0-9._-]+$ ]] || continue
    grep -q "^$name=" "$root/run.conf.default" || continue
    if grep -q "^$name=" "$root/run.conf"; then
      sed -i "s|^$name=.*|$name=$value|" "$root/run.conf"
    elif grep -q "^#$name=" "$root/run.conf"; then
      sed -i "0,/^#$name=.*/s//$name=$value/" "$root/run.conf"
    else
      echo "$name=$value" >> "$root/run.conf"
    fi
  done < "$root/local/menu.conf"
  mv "$root/local/menu.conf" "$root/local/menu.conf.moved"
  echo "Moved the menu's settings from local/menu.conf into run.conf."
fi
export VICTORY_BVH_BUILDER=1 VICTORY_BVH_IN_PLACE=1
# A preset is a base below run.conf and the command line.
preset=
if [ -f "$root/run.conf" ]; then
  preset=$(sed -n 's/^VICTORY_PRESET=//p' "$root/run.conf" | tail -n 1)
fi
for kv in "$@"; do case "$kv" in VICTORY_PRESET=*) preset=${kv#VICTORY_PRESET=};; esac; done
case "$preset" in
  ""|custom) ;;
  potato|low|medium|high|ultra)
    if [ -f "$root/presets/$preset.conf" ]; then
      set -a
      source "$root/presets/$preset.conf"
      set +a
      echo "preset: $preset"
    else
      echo "warning: preset '$preset' has no presets/$preset.conf" >&2
    fi
    ;;
  *) echo "warning: unknown preset '$preset' (potato, low, medium, high, ultra, custom)" >&2;;
esac
mkdir -p "$state/cache" "$state/run" "$state/mesa-cache" "$state/vkd3d-cache"
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b;winemenubuilder.exe=d'
# Word of a pad plugged in during play comes from udev by a socket, which does
# not reach the network namespace below: SDL is to watch /dev/input instead.
export SDL_JOYSTICK_DISABLE_UDEV=1
export VICTORY_GAME_DIR=$(win "$GAME") VICTORY_CACHE_DIR=$(win "$state/cache")
export VICTORY_DXC=$(win "$root/deps/dxc") VICTORY_DXIL=$(win "$root/deps/dxc/dxil.dll")
if [ -f "$root/deps/fsr4/amd_fidelityfx_upscaler_dx12.dll" ]; then
  export VICTORY_FIDELITYFX_DIR=$(win "$root/deps/fsr4") FSR4_UPGRADE=1
fi
if [ -f "$root/deps/xess/libxess.dll" ]; then
  export VICTORY_XESS_DIR=$(win "$root/deps/xess")
fi
# Quiet: Wine, vkd3d-proton and DXVK log lines are off unless VERBOSE=1.
if [ "${VERBOSE:-0}" != 1 ]; then
  export WINEDEBUG=-all VKD3D_DEBUG=none VKD3D_SHADER_DEBUG=none DXVK_LOG_LEVEL=none
fi
unset MLFG_UPGRADE FSR_FG_WATERMARK || true
# Re-apply user overrides from run.conf (so VICTORY_* settings in run.conf stick),
# then apply explicit CLI VAR=value arguments on top.
if [ -f "$root/run.conf" ]; then
  set -a
  source "$root/run.conf"
  set +a
fi
export VICTORY_MENU_FILE=$(win "$root/run.conf") VICTORY_MENU_STATE=$(win "$root/local") VICTORY_MENU_DEFS=$(win "$root/run.conf.default")
for kv in "$@"; do case "$kv" in *=*) export "$kv";; esac; done
# Resolve DATA_DIR (or a POSIX VICTORY_DATA_DIR) through realpath before passing
# Z:\... to Wine: Wine's GetFinalPathNameByHandleW does not dereference POSIX
# symlinks on Z:, which otherwise makes ensure_outside_repo() reject symlinks
# placed under the checkout even when they point outside it (#1095).
if [ -z "${VICTORY_DATA_DIR:-}" ]; then
  data_dir=${DATA_DIR:-$state/data}
  data_dir=${data_dir/#\~/$HOME}
  resolved_data_dir=$(realpath -m -- "$data_dir")
  mkdir -p "$resolved_data_dir"
  export VICTORY_DATA_DIR=$(win "$resolved_data_dir")
elif [[ $VICTORY_DATA_DIR == /* || $VICTORY_DATA_DIR == ~* ]]; then
  data_dir=${VICTORY_DATA_DIR/#\~/$HOME}
  resolved_data_dir=$(realpath -m -- "$data_dir")
  mkdir -p "$resolved_data_dir"
  export VICTORY_DATA_DIR=$(win "$resolved_data_dir")
fi
# Hardware ray tracing (DXR 1.1) is the default RT path; VICTORY_HW_RT=0 falls
# back to software RT, and GPUs lacking DXR 1.1 fall back automatically inside victory.exe.
if [ "${VICTORY_HW_RT:-1}" != 0 ]; then
  export VICTORY_HW_RT=1
fi
# VICTORY_DSP_DUMP=1: the audio DSP's impulse responses go to local/dsp.
if [ "${VICTORY_DSP_DUMP:-}" = 1 ]; then mkdir -p "$root/local/dsp"; export VICTORY_DSP_DUMP=$(win "$root/local/dsp"); fi
# RADV keeps its command buffers and push-data uploads in system memory
# (nosam) only with NOSAM=1: without it small draws and dispatches cost less
# on the card and the picture flickers less (RESEARCH-FRAME-RATE-HOST.md (in the history, commit 71955de),
# section 3.3).
if [ "${NOSAM:-0}" = 1 ]; then export RADV_PERFTEST="${RADV_PERFTEST:+$RADV_PERFTEST,}nosam"; fi
# Skip redundant GPU FillBuffer zero-clears on DENY_BUFFERS texture pool heaps
# (every sampled texture is filled before its descriptor slot flips to it),
# reducing cross-queue semaphore waits and memory_transfers.mutex contention.
if [ "${VICTORY_SKIP_IMAGE_HEAP_CLEAR:-1}" != 0 ]; then
  case ",${VKD3D_CONFIG:-}," in
    *,memory_allocator_skip_image_heap_clear,*) ;;
    *) export VKD3D_CONFIG="${VKD3D_CONFIG:+$VKD3D_CONFIG,}memory_allocator_skip_image_heap_clear" ;;
  esac
fi
# Keep vkd3d-proton descriptor-heap bounds clamping (`s_min_u32`) on globally
# by default so third-party DXIL shaders (RDNA 4 FP8 FSR 4, Frame Generation)
# stay bounds-checked on small heaps, while `victory-shader`'s own `HostHeap`-
# pre-clamped title pipelines skip redundant per-handle clamping via
# `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP`. Set `VICTORY_HEAP_ROBUSTNESS=strict`
# (or `=2`) to force `s_min_u32` on title shaders too, or `=0` for global
# `no_default_heap_robustness`.
case "${VICTORY_HEAP_ROBUSTNESS:-1}" in
  0)
    case ",${VKD3D_CONFIG:-}," in
      *,no_default_heap_robustness,*) ;;
      *) export VKD3D_CONFIG="${VKD3D_CONFIG:+$VKD3D_CONFIG,}no_default_heap_robustness" ;;
    esac
    ;;
  2|strict)
    case ",${VKD3D_CONFIG:-}," in
      *,descriptor_heap_robustness,*) ;;
      *) export VKD3D_CONFIG="${VKD3D_CONFIG:+$VKD3D_CONFIG,}descriptor_heap_robustness" ;;
    esac
    ;;
esac
# Skip RADV's sparse-residency-buffer null-PRT SMEM workaround (`s_bitset0_b32 14`
# + 4-SGPR descriptor copies + broken SMEM clauses on every `s_buffer_load`):
# Victory never creates `VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT` buffers (only
# reserved tiled `VkImage`s).
if [ "${VICTORY_SMEM_MITIGATION:-0}" != 1 ]; then
  case ",${RADV_DEBUG:-}," in
    *,nosmemmitigation,*) ;;
    *) export RADV_DEBUG="${RADV_DEBUG:+$RADV_DEBUG,}nosmemmitigation" ;;
  esac
fi
# Disable DCC compression on STORAGE images (GFX10-GFX11.5 / RDNA 2-3 only):
# on tcc_rb_non_coherent GPUs (e.g. RX 7900 XT), DCC on STORAGE images makes
# them pipe-misaligned (`!image_is_coherent`), forcing ~135 full L2 invalidates
# per frame. Disabling DCC strictly on STORAGE images makes them hardware
# L2-coherent while keeping DCC/HTILE active on pure render and depth targets.
if [ "${VICTORY_DISABLE_DCC_STORES:-1}" != 0 ] && [ -z "${radv_disable_dcc_stores:-}" ]; then
  export radv_disable_dcc_stores=true
fi
# RDNA 4 (GFX12) HiZ workaround mode (PengVIn f0370ca6): partial avoids full
# HiZ disables on GFX12 while remaining a clean no-op on RDNA 2/3 (GFX10-11.5).
if [ "${VICTORY_GFX12_HIZ_WA:-1}" != 0 ] && [ -z "${radv_gfx12_hiz_wa:-}" ]; then
  export radv_gfx12_hiz_wa=partial
fi
if [ "$mode" = play ] && [ -n "${VICTORY_BENCH_ROUTE:-}" ]; then
  route=${VICTORY_BENCH_ROUTE}
  route=${route#"${route%%[![:space:]]*}"}
  route=${route%"${route##*[![:space:]]}"}
  route=${route,,}
  case "$route" in
    downtown|drive) ;;
    *) echo "VICTORY_BENCH_ROUTE must be downtown or drive (got '$VICTORY_BENCH_ROUTE')"; exit 1;;
  esac
fi
# A benchmark run (VICTORY_BENCH=rt|nort): PortWatch's 4K FSR Quality settings
# by default, BENCH_PROFILE=buildwatch for BuildWatch's 1440p FSR Quality
# profile (Series X, frame generation off), or BENCH_USE_CONF=1 to keep
# run.conf's display/upscaler settings while keeping automated route, panel,
# uncapped frame interval, and auto-close.
bench=
if [ "$mode" = play ] && [[ ${VICTORY_BENCH:-} =~ ^(rt|nort)$ ]]; then
  bench=$VICTORY_BENCH
  bench_profile=${BENCH_PROFILE:-}
  bench_profile=${bench_profile#"${bench_profile%%[![:space:]]*}"}
  bench_profile=${bench_profile%"${bench_profile##*[![:space:]]}"}
  bench_profile=${bench_profile,,}
  case "$bench_profile" in
    ""|portwatch|buildwatch) ;;
    *) echo "BENCH_PROFILE must be portwatch or buildwatch (got '$BENCH_PROFILE')"; exit 1;;
  esac
  if [ "${BENCH_USE_CONF:-0}" = 1 ] && [ "$bench_profile" = buildwatch ]; then
    echo "BENCH_USE_CONF=1 cannot be combined with BENCH_PROFILE=buildwatch"
    exit 1
  fi
  export BENCH_PROFILE="$bench_profile"
  if [ "${BENCH_USE_CONF:-0}" != 1 ]; then
    unset VICTORY_FIDELITYFX_FRAMEGEN VICTORY_FSR_HOST VICTORY_XESS VICTORY_XESS_HOST VICTORY_XESS_MV \
      VICTORY_XESS_JITTER VICTORY_XESS_LOG VICTORY_UI_PLANE VICTORY_RENDER_SCALE VICTORY_PILLARBOX \
      VICTORY_ULTRAWIDE VICTORY_HUD_SCALE \
      VICTORY_LOD_SCALE VICTORY_SMALL_CULL VICTORY_VEHICLE_LOD_BIAS VICTORY_QUAD_GUARD VICTORY_BVH_HARDWARE \
      VICTORY_PLACED_COPIED VICTORY_KEEP_GPU_WRITTEN VICTORY_WARM LSFGVK_PROFILE LSFG_PROCESS
    if [ "$bench_profile" = buildwatch ]; then
      export CONSOLE=series-x VICTORY_FSR=quality VICTORY_OUTPUT=2560x1440 VICTORY_SKIP_BINK=1 VICTORY_PANEL=full
    else
      export CONSOLE=series-x VICTORY_FSR=quality VICTORY_OUTPUT=3840x2160 VICTORY_SKIP_BINK=1 VICTORY_PANEL=full
    fi
  else
    export VICTORY_SKIP_BINK=1 VICTORY_PANEL=full
  fi
  # A play cap (run.conf or the title's settings) must not limit a benchmark.
  export VICTORY_FRAME_INTERVAL_MS=0
  export VICTORY_BVH_BUILDER=$([ "$bench" = rt ] && echo 1 || echo 0)
  export VICTORY_BENCH_MINUTES=${VICTORY_BENCH_MINUTES:-5}
  bench_tag=$bench
  bench_desc=""
  if [ "${BENCH_USE_CONF:-0}" = 1 ]; then
    bench_tag="${bench}-conf"
    bench_desc=", run.conf settings"
  elif [ "$bench_profile" = buildwatch ]; then
    bench_tag="${bench}-buildwatch"
    bench_desc=", BuildWatch 1440p"
  fi
  benchdir=$root/local/benchmark/$(date +%Y%m%d-%H%M%S)-$bench_tag
  mkdir -p "$benchdir"
  export VICTORY_BENCH_DIR=$(win "$benchdir")
  echo "Benchmark (ray tracing $([ "$bench" = rt ] && echo on || echo off)${VICTORY_BENCH_ROUTE:+, route $VICTORY_BENCH_ROUTE}${bench_desc}): the game closes itself after $VICTORY_BENCH_MINUTES min of frames. Results: $benchdir"
fi
source "$root/tools/ui-plane-default.sh"
ui_plane_default "$mode" "$bench"
source "$root/tools/display-env.sh"
display_env_apply "$mode"
if [ "${VICTORY_FIDELITYFX_FRAMEGEN:-}" = 1 ] && [ "$mode" = play ] && [ ! -f "$root/deps/fsr4/amd_fidelityfx_framegeneration_dx12.dll" ]; then
  stop "frame generation is not installed" "Run ./setup.sh fsr4 in $root, then start again. (Or take VICTORY_FIDELITYFX_FRAMEGEN out of run.conf.)"
fi
if [ "${MUTE:-0}" = 1 ]; then source "$root/tools/mute.sh"; mute; fi
# lsfg-vk (Lossless Scaling frame generation, a Vulkan layer) only when asked for, by naming the profile
# (lsfg-vk 2.x: LSFGVK_PROFILE=<profile name>) or the entry (lsfg-vk 1.0: LSFG_PROCESS=<exe name>) in the
# environment, run.conf or as an argument. victory.exe keeps it off in its pipeline workers (run.rs).
if [ -n "${LSFGVK_PROFILE:-}" ]; then unset DISABLE_LSFGVK; else export DISABLE_LSFGVK=1; fi
if [ -n "${LSFG_PROCESS:-}" ]; then
  unset DISABLE_LSFG
  export VICTORY_LSFG_V1_BRIDGE="${VICTORY_LSFG_V1_BRIDGE:-1}"
else
  export DISABLE_LSFG=1
fi
if [ "${VICTORY_NATIVE_COMPUTE:-}" = 1 ] && [ -z "${VICTORY_NATIVE_COMPUTE_ONLY:-}" ]; then
  export VICTORY_NATIVE_COMPUTE_ONLY=$(win "$root/config/native-compute.txt")
fi
total=$(awk '/^MemTotal:/{print int($2/1024)}' /proc/meminfo)
avail=$(awk '/^MemAvailable:/{print int($2/1024)}' /proc/meminfo)
kept=$(sudo -n cat /sys/kernel/debug/ttm/page_pool 2>/dev/null | awk '/^total/{for(i=1;i<NF;i++) if($(i+1)=="of"){print int($i/256); exit}}')
avail=$((avail+${kept:-0}))
keep_free=${KEEP_FREE:-$(( total <= 18432 ? 2048 : 8192 ))}
cap=$((avail-keep_free))
if (( cap < 2048 )); then
  if [ "$mode" != play ]; then echo "not enough free memory: $avail MiB available"; exit 1; fi
  cap=2048
fi
if [ ! -f /proc/self/fd/1 ]; then
  log=$state/run/$mode-$(date +%Y%m%d-%H%M%S).log
  ln -sfn "$log" "$state/run/last.log"
  exec > >(tee "$log") 2>&1
fi
echo "Runtime: ${PROTON_DIR:-$WINE_BIN} | Binary: $exe | RADV_PERFTEST=${RADV_PERFTEST:-}"
if [ "$mode" = play ]; then source "$root/tools/audio-preflight.sh"; audio_preflight; fi
source "$root/tools/memory-preflight.sh"
swap_limit=$(memory_swap_limit "${SWAP_MAX_MB:-}") || exit 1
if [ "$mode" = play ]; then gtt_preflight; fi
# Play in a world runs at 10 GiB and more of its own (besides the title's
# graphics memory, which is the driver's): under a cap below that it swaps,
# and frames take seconds (both sessions play-1201: an 8.2 GiB cap, reached,
# and all 2 GiB of swap used).
if [ "$mode" = play ] && (( cap < ${WANT_RAM:-12288} )); then
  echo "warning: the game may use $cap MiB of RAM ($avail MiB available, $keep_free kept free); below ${WANT_RAM:-12288} it swaps and stutters."
  echo "         Close what holds memory (largest now below), or set KEEP_FREE lower in run.conf."
  ps -eo rss=,comm= --sort=-rss | head -5 | awk '{printf "         %6d MiB  %s\n", $1/1024, $2}'
fi
cd "$root"
case "$mode" in
  shaders) args=(shaders "$(win "$GAME/shaders.rpf")");;
  warm)
    warm_flag=--used
    if [ "${VICTORY_WARM_ALL:-0}" = 1 ] || [ "${VICTORY_WARM:-}" = all ]; then
      warm_flag=--all
    fi
    for arg in "$@"; do
      if [ "$arg" = --all ]; then warm_flag=--all; fi
    done
    args=(warm "$warm_flag")
    ;;
  play) args=(run "$(win "$GAME/game_scarlett_master.exe")" --execute --console "${CONSOLE:-series-x}");;
esac
rm -f "$root/local/restart"
# While the game runs the PC neither sleeps nor counts as idle.
inhibit=()
if command -v systemd-inhibit >/dev/null && systemd-inhibit --what=sleep:idle true 2>/dev/null; then
  inhibit=(systemd-inhibit --what=sleep:idle --who=VIctory "--why=game running ($mode)")
fi
# Steam uses the caller's UID in its overlay socket name. Keep the existing
# root mapping outside Steam and for system Wine (which can bind-mount a patched server).
uid_map=-rnm
case "${STEAM_UID_MAP:-auto}" in
  auto)
    if [ "$mode" = play ] && [ -n "${PROTON_DIR:-}" ] &&
       [ -n "${SteamGameId:-}${SteamOverlayGameId:-}${SteamAppId:-}" ]; then
      uid_map=-cnm
    fi
    ;;
  0) ;;
  1)
    if [ -z "${PROTON_DIR:-}" ]; then
      echo "STEAM_UID_MAP=1 requires Proton; system Wine uses the root mapping." >&2
      exit 1
    fi
    uid_map=-cnm
    ;;
  *) echo "STEAM_UID_MAP must be auto, 0 or 1." >&2; exit 1;;
esac
if [ "${VICTORY_WARM_REST_CHILD:-0}" = 1 ]; then
  unshare "$uid_map" --propagation private "$root/tools/play-wine.sh" "$exe" "${args[@]}"
else
  "${inhibit[@]}" systemd-run --user --scope --collect -q --unit "um-$mode-$$" -p "MemoryMax=${cap}M" -p "MemorySwapMax=$swap_limit" -- \
    unshare "$uid_map" --propagation private "$root/tools/play-wine.sh" "$exe" "${args[@]}"
fi
code=$?
if [ "$code" -eq 53 ]; then
  echo "exit code 53 (STATUS_DLL_NOT_FOUND): Wine/Proton (${PROTON_DIR:-$WINE_BIN}) is missing a required Windows 10 DLL or the prefix is incomplete." >&2
  echo "  Install a newer GE-Proton / Proton Experimental, set PROTON=/path/to/proton in run.conf, or re-run with VERBOSE=1." >&2
fi
next=
if [ -f "$root/local/restart" ]; then
  # The in-game menu asked for a restart with the settings it saved.
  next=$(cat "$root/local/restart")
  rm -f "$root/local/restart"
  again=1
else
  again=
fi
if [ -n "$bench" ] && [ -z "$again" ]; then
  "$root/tools/bench-results.sh" "$benchdir" "$bench" "$code" "$root"
  # Back to the user's own settings, unless the run was closed by hand or BENCH_NO_RESTART=1.
  if [ "${BENCH_NO_RESTART:-0}" != 1 ] && { [ -f "$benchdir/bench_stats.txt" ] || (( code != 0 )); }; then again=1; fi
fi
if [ -n "$again" ]; then
  restart_args=()
  for kv in "$@"; do case "$kv" in VICTORY_BENCH=*|VICTORY_BENCH_MINUTES=*|VICTORY_BENCH_ROUTE=*|VICTORY_BENCH_GROUND_WAIT=*|BENCH_NO_RESTART=*|BENCH_USE_CONF=*|BENCH_PROFILE=*) ;; *) restart_args+=("$kv");; esac; done
  [[ $next =~ ^(rt|nort):([0-9]+)$ ]] && restart_args+=("VICTORY_BENCH=${BASH_REMATCH[1]}" "VICTORY_BENCH_MINUTES=${BASH_REMATCH[2]}")
  echo "Restarting the game..."
  # Let the old session give its memory back first: the RAM cap of the next
  # one is taken from what is available now. Wait for its unit to end, then
  # until available memory has stopped growing (at most 60 s).
  for _ in $(seq 30); do
    systemctl --user is-active -q "um-$mode-$$.scope" || break
    sleep 1
  done
  sync
  prev=0
  for _ in $(seq 60); do
    now=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
    (( prev > 0 && now - prev < 100 )) && break
    prev=$now
    sleep 1
  done
  sleep 3
  exec env -i "${restart_env[@]}" "$root/run.sh" "$mode" "${restart_args[@]}"
fi
# After a clean non-benchmark play session, warm any remaining cold pipelines
# in a detached, idle-priority background systemd unit (`VICTORY_WARM_REST=0` disables).
if [ "$mode" = play ] && [ "$code" -eq 0 ] && [ -z "$bench" ] &&
   [ "${VICTORY_WARM:-1}" != 0 ] && [ "${VICTORY_WARM_REST:-1}" != 0 ] &&
   command -v systemd-run >/dev/null; then
  for _ in $(seq 5); do
    systemctl --user is-active -q "um-$mode-$$.scope" || break
    sleep 1
  done
  rest_log="$state/run/warm-rest.log"
  if systemd-run --user --unit=um-warm-rest --collect -q \
       --working-directory="$root" \
       --setenv=VICTORY_WARM_REST_CHILD=1 \
       -p Nice=19 -p CPUSchedulingPolicy=idle \
       -p "MemoryMax=${cap}M" -p "MemorySwapMax=$swap_limit" \
       -p "StandardOutput=file:$rest_log" -p "StandardError=append:$rest_log" -- \
       "$root/run.sh" warm VICTORY_WARM_ALL=1 2>/dev/null; then
    echo "Background pipeline warming started (um-warm-rest.service; log: $rest_log)."
  fi
fi
exit $code
