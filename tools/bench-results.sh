#!/bin/bash
# Generates benchmark reports for a run:
#   - bench_results.txt: answers for PortWatch Lab (https://portwatch-vi.xyz/lab/#report)
#   - buildwatch_report.txt: review & benchmark summary for BuildWatch (https://buildwatch.online/)
#   - buildwatch_benchmark.json: structured BuildWatch telemetry matching builds.js
# usage: bench-results.sh FOLDER rt|nort EXIT_CODE ROOT
dir=$1 rt=$2 code=$3 root=$4
declare -A s
if [ -f "$dir/bench_stats.txt" ]; then
  while IFS='=' read -r k v; do [[ $k =~ ^[a-z0-9_]+$ ]] && s[$k]=$v; done < "$dir/bench_stats.txt"
fi
get() { echo "${s[$1]:-not measured}"; }

profile=${BENCH_PROFILE:-}
profile=${profile#"${profile%%[![:space:]]*}"}
profile=${profile%"${profile##*[![:space:]]}"}
profile=${profile,,}
if [ "${BENCH_USE_CONF:-0}" = 1 ]; then
  profile="custom"
elif [ "$profile" != "buildwatch" ]; then
  profile="portwatch"
fi

if [ -f "$dir/bench_stats.txt" ]; then
  crashes="none in this run"
  played="${VICTORY_BENCH_MINUTES:-5} min"
  run_finished=1
else
  played="the run did not finish: fill in how long you played"
  run_finished=0
  if (( code != 0 )); then crashes="yes, the game crashed or was killed (exit code $code); see local/run/last.log"
  else crashes="none seen (the game was closed before the time was up)"; fi
fi

format_fsr_preset() {
  case "${1,,}" in
    aa) echo "Native AA" ;;
    ultra-quality) echo "Ultra Quality" ;;
    quality) echo "Quality" ;;
    balanced) echo "Balanced" ;;
    performance) echo "Performance" ;;
    ultra-performance) echo "Ultra Performance" ;;
    native) echo "Native" ;;
    ""|0|off) echo "Off" ;;
    *) echo "$1" ;;
  esac
}

console_raw=${CONSOLE:-series-x}
if [ "${console_raw,,}" = "series-s" ]; then
  console_label="Xbox Series S"
else
  console_label="Xbox Series X"
fi

if [ "$profile" = "custom" ]; then
  xess_preset=$(format_fsr_preset "${VICTORY_XESS:-}")
  fsr_preset=$(format_fsr_preset "${VICTORY_FSR:-}")
  if [ "$xess_preset" != "Off" ]; then
    fsr="Intel XeSS, $xess_preset"
    upscaler_bw="XeSS $xess_preset"
    notes_upscaler="XeSS $xess_preset"
  elif [ "${VICTORY_XESS_HOST:-0}" = 1 ]; then
    fsr="Intel XeSS host (render scale ${VICTORY_RENDER_SCALE:-default})"
    upscaler_bw="XeSS Host (scale ${VICTORY_RENDER_SCALE:-default})"
    notes_upscaler="XeSS Host"
  elif [ "$fsr_preset" != "Off" ]; then
    fsr="FSR (FSR 4), $fsr_preset"
    upscaler_bw="FSR 4 $fsr_preset"
    notes_upscaler="FSR 4 $fsr_preset"
  elif [ "${VICTORY_FSR_HOST:-0}" = 1 ]; then
    fsr="FSR 4 host (render scale ${VICTORY_RENDER_SCALE:-default})"
    upscaler_bw="FSR 4 Host (scale ${VICTORY_RENDER_SCALE:-default})"
    notes_upscaler="FSR 4 Host"
  elif [ -n "${VICTORY_RENDER_SCALE:-}" ]; then
    fsr="Title built-in (render scale ${VICTORY_RENDER_SCALE})"
    upscaler_bw="Title built-in (scale ${VICTORY_RENDER_SCALE})"
    notes_upscaler="Render scale ${VICTORY_RENDER_SCALE}"
  else
    fsr="Off (title built-in)"
    upscaler_bw="Off (title built-in)"
    notes_upscaler="Title built-in"
  fi
  render_desc="${VICTORY_OUTPUT:-run.conf} (run.conf settings)"
  fps_header="== Frame rate (${VICTORY_OUTPUT:-run.conf}) =="
  notes_res="${notes_upscaler}, ${VICTORY_OUTPUT:-run.conf} (run.conf)"
elif [ "$profile" = "buildwatch" ]; then
  fsr="FSR (FSR 4), on Quality"
  upscaler_bw="FSR 4 Quality"
  render_desc="1706x960 upscaled to a 2560x1440 output (BuildWatch 1440p profile)"
  fps_header="== Frame rate (at a 1440p output) =="
  notes_res="FSR 4 Quality, 1440p output (BuildWatch profile)"
else
  fsr="FSR (FSR 4), on Quality"
  upscaler_bw="FSR 4 Quality"
  render_desc="2560x1440 upscaled to a 3840x2160 output"
  fps_header="== Frame rate (at a 4K output) =="
  notes_res="FSR 4 Quality, 1440p to 4K"
fi

fsr_invalid=0
if grep -q '^VICTORY_XESS=' "$root/local/attention" 2>/dev/null; then
  xess_reason=$(sed -n 's/^VICTORY_XESS=//p' "$root/local/attention")
  fsr="INVALID RUN: XeSS was turned off ($xess_reason)"
  upscaler_bw="INVALID: XeSS turned off ($xess_reason)"
  fsr_invalid=1
elif grep -q '^VICTORY_FSR=' "$root/local/attention" 2>/dev/null; then
  fsr_reason=$(sed -n 's/^VICTORY_FSR=//p' "$root/local/attention")
  fsr="INVALID RUN: FSR 4 was turned off ($fsr_reason)"
  upscaler_bw="INVALID: FSR 4 turned off ($fsr_reason)"
  fsr_invalid=1
fi

if [ -n "${s[width]:-}" ] && [ -n "${s[height]:-}" ]; then
  resolution_bw="${s[width]} × ${s[height]} output"
elif [ "$profile" = "buildwatch" ]; then
  resolution_bw="2560 × 1440 output"
elif [ "$profile" = "custom" ]; then
  out_pretty=${VICTORY_OUTPUT:-run.conf}
  out_pretty=${out_pretty/x/ × }
  resolution_bw="${out_pretty} output"
else
  resolution_bw="3840 × 2160 output"
fi

fg_active=0
fg_sources=()
if [[ "${VICTORY_FIDELITYFX_FRAMEGEN:-}" =~ ^(1|4)$ ]]; then
  fg_active=1
  fg_sources+=("VICTORY_FIDELITYFX_FRAMEGEN=${VICTORY_FIDELITYFX_FRAMEGEN}")
fi
if [ -n "${LSFGVK_PROFILE:-}" ]; then
  fg_active=1
  fg_sources+=("LSFGVK_PROFILE=${LSFGVK_PROFILE}")
fi
if [ -n "${LSFG_PROCESS:-}" ]; then
  fg_active=1
  fg_sources+=("LSFG_PROCESS=${LSFG_PROCESS}")
fi
if (( fg_active )); then
  fg_list=""
  for src in "${fg_sources[@]}"; do
    fg_list="${fg_list:+${fg_list}, }${src}"
  done
  frame_gen_bw="Enabled ($fg_list)"
  fg_note="FRAME GEN ENABLED ($fg_list): BuildWatch and PortWatch require frame generation disabled for comparable runs."
else
  frame_gen_bw="Disabled"
  fg_note=""
fi

if [ -f "$dir/screenshot.png" ]; then
  shot="$dir/screenshot.png (${s[width]:-?}x${s[height]:-?})"
  shot_bw="$dir/screenshot.png (${s[width]:-?}x${s[height]:-?})"
else
  shot="none saved: take one in the world at 4K with the panel showing"
  shot_bw="none saved: take one in the world with the HUD panel showing"
fi

gpu=$(lspci 2>/dev/null | sed -nE 's/.*(VGA compatible controller|3D controller): //p' | paste -sd ';')
best_vram=0
best_card=""
for f in /sys/class/drm/card*/device/mem_info_vram_total; do
  [ -r "$f" ] || continue
  v=$(cat "$f" 2>/dev/null || echo 0)
  if [[ $v =~ ^[0-9]+$ ]] && (( v > best_vram )); then
    best_vram=$v
    best_card=$(basename "$(readlink -f "$(dirname "$f")")")
  fi
done
gpu_primary=""
if [ -n "$best_card" ]; then
  gpu_primary=$(lspci -s "$best_card" 2>/dev/null | sed -nE 's/.*(VGA compatible controller|3D controller): //p' | head -1)
fi
if [ -z "$gpu_primary" ]; then
  gpu_primary=${gpu%%;*}
fi
if (( best_vram > 0 )); then
  vram_total_gb=$(awk -v b="$best_vram" 'BEGIN{printf "%.0f", b/1073741824}')
else
  vram_total_gb=""
fi
cpu=$(sed -nE 's/^model name\s*: //p' /proc/cpuinfo | head -1)
ram=$(awk '/MemTotal/{printf "%.0f GB", $2/1048576}' /proc/meminfo)
os=$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-Linux}")
kernel=$(uname -r)
version=$(git -C "$root" log -1 --format='%h (%cs)' 2>/dev/null)
git -C "$root" diff --quiet HEAD 2>/dev/null || version="$version, with local changes"

append_line() {
  local cur=$1 add=$2
  if [ -z "$add" ]; then printf '%s' "$cur"
  elif [ -z "$cur" ]; then printf '%s' "$add"
  else printf '%s\n%s' "$cur" "$add"; fi
}

if [ -n "${s[route]:-}" ]; then
  route_skip=${s[route_skip]:-30}
  if [ "$route_skip" = 0 ]; then
    measured_note="no route warm-up is left out"
  else
    measured_note="the first ${route_skip} s of the route are left out"
  fi
  route_display=${s[route]}
  if [ "${s[route_status]:-}" = stopped ]; then
    shared_banner="INCOMPLETE: route stopped at ${s[route_stopped_at]:-?} s after start; figures are cut at the stop."
  else
    shared_banner=""
  fi
  # The drive route is experimental: its path and scenes vary between runs.
  if [ "${s[route]}" = drive ]; then
    shared_banner=$(append_line "$shared_banner" "EXPERIMENTAL: drive figures are not comparable; do not submit them.")
  fi
elif [ "${s[route_invalid]:-0}" = 1 ] || [ "${s[route_status]:-}" = failed_after_setup ]; then
  measured_note="INVALID RUN: the route failed after setup; the run is not comparable and should not be submitted"
  route_display="none (route failed after setup)"
  shared_banner="INVALID RUN: route failed after setup; do not submit these figures."
elif [ "${s[route_failed]:-0}" = 1 ]; then
  measured_note="the route failed to start; the run is timed as a normal benchmark"
  route_display="none (route failed to start)"
  shared_banner=""
else
  measured_note="the first minute is left out of runs of 2 min or more"
  route_display="none (free roam)"
  shared_banner=""
fi

pw_banner=$shared_banner
bw_banner=$shared_banner
if [ "$profile" = "custom" ]; then
  pw_banner=$(append_line "$pw_banner" "CUSTOM SETTINGS (BENCH_USE_CONF=1): run.conf settings used; not for PortWatch 4K submission.")
elif [ "$profile" = "buildwatch" ]; then
  pw_banner=$(append_line "$pw_banner" "BUILDWATCH PROFILE (BENCH_PROFILE=buildwatch): 2560x1440 output used; not for PortWatch 4K submission.")
fi
if (( fsr_invalid )); then
  pw_banner=$(append_line "$pw_banner" "INVALID RUN: FSR 4 was disabled by runtime check (see local/attention).")
  bw_banner=$(append_line "$bw_banner" "INVALID RUN: FSR 4 was disabled by runtime check (see local/attention).")
fi
if (( fg_active )); then
  pw_banner=$(append_line "$pw_banner" "$fg_note")
  bw_banner=$(append_line "$bw_banner" "$fg_note")
fi
if (( ! run_finished )); then
  bw_banner=$(append_line "$bw_banner" "INCOMPLETE: benchmark did not write bench_stats.txt (exit code $code).")
fi

rt_label=$([ "$rt" = rt ] && echo "On" || echo "Off")
rt_short=$([ "$rt" = rt ] && echo "RT on" || echo "RT off")

# Optional extended frame-time & VRAM-growth summaries (present in bench_stats.txt from newer builds).
extra_fps_lines=""
if [ -n "${s[low_01pct]:-}" ]; then
  extra_fps_lines="0.1% low:     ${s[low_01pct]}    (for your notes)"
fi
if [ -n "${s[median_ms]:-}" ]; then
  ft_line="Frame times:  median ${s[median_ms]} ms, p90 ${s[p90_ms]:-?} ms, p95 ${s[p95_ms]:-?} ms, p99 ${s[p99_ms]:-?} ms, longest ${s[longest_ms]:-?} ms (>50 ms: ${s[over_50ms]:-?}, >100 ms: ${s[over_100ms]:-?})"
  extra_fps_lines=$(append_line "$extra_fps_lines" "$ft_line")
fi

# Compute stability breakdown percentages for BuildWatch report.
pct_ok="not measured"
pct_mid="not measured"
pct_bad="not measured"
if [[ "${s[frames]:-}" =~ ^[0-9]+$ ]] && (( s[frames] > 0 )) && [[ "${s[over_50ms]:-}" =~ ^[0-9]+$ ]] && [[ "${s[over_100ms]:-}" =~ ^[0-9]+$ ]]; then
  read -r pct_ok pct_mid pct_bad < <(awk -v t="${s[frames]}" -v o50="${s[over_50ms]}" -v o100="${s[over_100ms]}" 'BEGIN{
    ok = t - o50; if (ok < 0) ok = 0;
    mid = o50 - o100; if (mid < 0) mid = 0;
    printf "%.1f%% %.1f%% %.1f%%", (ok/t)*100, (mid/t)*100, (o100/t)*100
  }')
fi

vram_timeline=""
if [ -n "${s[vram_points]:-}" ]; then
  IFS=',' read -r -a vp <<< "${s[vram_points]}"
  labels=("Start" "20%" "40%" "60%" "80%" "End")
  for i in "${!vp[@]}"; do
    lbl=${labels[$i]:-"#${i}"}
    item="${lbl}: ${vp[$i]} GB"
    vram_timeline="${vram_timeline:+${vram_timeline} -> }${item}"
  done
fi
[ -n "$vram_timeline" ] || vram_timeline="not measured"

cat > "$dir/bench_results.txt" <<TXT
PortWatch Lab report: https://portwatch-vi.xyz/lab/#report
Copy each answer into the form. Lines marked "you:" are for you to answer.
$pw_banner

== What you tested ==
Build:    VIctory-xmem  (lobomfz/VIctory-xmem in the list)
PC:       you: add it under "My PC" (up to 3), with:
            Graphics card: ${gpu:-see lspci}
            Processor:     ${cpu:-see lscpu}
            RAM:           $ram
            System:        Linux ($os, kernel $kernel)
Version:  ${version:-you: git log -1 in the build folder}

== Your settings ==
Upscaler:     $fsr
Render:       $render_desc
Ray tracing:  $rt_label
Route:        $route_display
Route status: ${s[route_status]:-not applicable}
Route stop:   ${s[route_stopped_at]:-not stopped}${s[route_stopped_at]:+ s after start}
Frame generation, RSR, NIS: $( (( fg_active )) && echo "$frame_gen_bw" || echo "none" )
              you: also check nothing in your driver or desktop adds them
              (AFMF, lsfg-vk, gamescope upscaling).

== How far it got ==
you: Doesn't start / Exe runs / First frame / Main menu / In the world / Playable (you controlled a character)
Time played:  $played
Crashes:      $crashes

$fps_header
Average:      $(get average)
Lowest:       $(get lowest)    (slowest whole second)
Highest:      $(get highest)    (quickest whole second)
1% low:       $(get low_1pct)    (for your notes)
${extra_fps_lines:+$extra_fps_lines
}Measured:     $(get seconds) s, $(get frames) frames ($measured_note;
              loading screens or menus after it are counted: say so, or run again)
Frame-time log: not made by this benchmark. The form takes PresentMon, CapFrameX or OCAT recordings.

== Memory ==
Video memory used:     $(get vram_gb) GB (peak, this process)
RAM used by the game:  $(get ram_gb) GB (peak working set of the game's process; MangoHud procmem or htop RES to check)
Ran out of video memory: you: did you see heavy stutter, missing textures or a warning?
RAM was full:            you: did the PC slow down and page to disk?

== Graphical fidelity ==
you: compare each part of the picture with the Series X.

== Evidence and notes ==
Screenshot:   $shot
              you: post it in #evidence on PortWatch's Fluxer; the bot reacts to a 4K image. Right-click your
              message -> Copy message link, and paste that into "Screenshot link".
              The game draws its own 3840x2160 output, so no gamescope was used, whatever the screen's size.
Notes:        ${rt_short} benchmark run of VIctory-xmem ${version}: average $(get average) fps, 1% low $(get low_1pct) fps${s[low_01pct]:+, 0.1% low ${s[low_01pct]} fps} over $(get seconds) s. ${notes_res}, $( (( fg_active )) && echo "frame generation enabled" || echo "no frame generation" ), intro movies skipped.
TXT

cat > "$dir/buildwatch_report.txt" <<TXT
BuildWatch report: https://buildwatch.online/
Submit benchmark/review in BuildWatch Discord: https://discord.gg/CCP2ej65yg
Copy the summary below (and optionally attach buildwatch_benchmark.json + screenshot.png). Lines marked "you:" are for you to fill in.
$bw_banner

== Build & Test Rig ==
Build:           VIctory-xmem (https://github.com/lobomfz/VIctory-xmem)
Version:         ${version:-you: git log -1 in the build folder}
Profile:         $profile
Console profile: $console_label
GPU:             ${gpu_primary:-see lspci}${vram_total_gb:+ (${vram_total_gb} GB VRAM)}
CPU:             ${cpu:-see lscpu}
RAM:             $ram
OS / Kernel:     $os (Linux $kernel)

== Settings ==
Resolution:       $resolution_bw
Upscaling:        $upscaler_bw
Frame generation: $frame_gen_bw
Ray tracing:      $rt_label
Route:            $route_display (${s[route_status]:-not applicable}${s[route_stopped_at]:+, stopped at ${s[route_stopped_at]} s})
Measured window:  $(get seconds) s, $(get frames) frames ($measured_note)

== Performance (BuildWatch FPS Bars) ==
Average:      $(get average) FPS
1% Low:       $(get low_1pct) FPS
0.1% Low:     $(get low_01pct) FPS
Min Equiv:    $(get min_equiv) FPS
Lowest (1s):  $(get lowest) FPS
Highest (1s): $(get highest) FPS

== Frame-Time Stability ==
Median (p50):   $(get median_ms) ms
90th / 95th:    $(get p90_ms) / $(get p95_ms) ms
99th %ile:      $(get p99_ms) ms
Longest spike:  $(get longest_ms) ms
<= 50 ms:       $pct_ok
50-100 ms:      $pct_mid
> 50 ms count:  $(get over_50ms)
> 100 ms count: $(get over_100ms) ($pct_bad)

== Memory & VRAM Growth ==
Peak VRAM:     $(get vram_gb) GB${vram_total_gb:+ of ${vram_total_gb} GB total}
Peak RAM:      $(get ram_gb) GB (game process working set)
VRAM growth:   $vram_timeline

== Review & Evidence ==
Status:        you: Boot / Menu / In-World / Playable
Time played:   $played
Crashes:       $crashes
Visual parity: you: compare textures, lighting, shadows, and reflections with Xbox Series X
Screenshot:    $shot_bw
JSON telemetry: $dir/buildwatch_benchmark.json
Notes:         ${rt_short} ${profile} benchmark of VIctory-xmem ${version}: ${s[average]:-?} FPS avg, ${s[low_1pct]:-?} 1% low${s[low_01pct]:+, ${s[low_01pct]} 0.1% low}, median ${s[median_ms]:-?} ms, longest spike ${s[longest_ms]:-?} ms, peak ${s[vram_gb]:-?} GB VRAM / ${s[ram_gb]:-?} GB RAM over ${s[seconds]:-?} s (${route_display}).
TXT

bw_json_written=0
if command -v python3 >/dev/null 2>&1; then
  BW_DIR="$dir" \
  BW_RT="$rt_label" \
  BW_RT_SHORT="$rt_short" \
  BW_CODE="$code" \
  BW_PROFILE="$profile" \
  BW_CONSOLE="$console_label" \
  BW_GPU="${gpu_primary:-unknown}" \
  BW_VRAM_TOTAL_GB="$vram_total_gb" \
  BW_CPU="${cpu:-unknown}" \
  BW_RAM="$ram" \
  BW_OS="$os" \
  BW_KERNEL="$kernel" \
  BW_VERSION="${version:-unknown}" \
  BW_RESOLUTION="$resolution_bw" \
  BW_UPSCALER="$upscaler_bw" \
  BW_FRAME_GEN="$frame_gen_bw" \
  BW_FG_ACTIVE="$fg_active" \
  BW_FSR_INVALID="$fsr_invalid" \
  BW_RUN_FINISHED="$run_finished" \
  BW_MINUTES="${VICTORY_BENCH_MINUTES:-5}" \
  BW_ROUTE_DISPLAY="$route_display" \
  BW_BANNER="$bw_banner" \
  BW_SHOT="$shot_bw" \
  python3 - <<'PY' && bw_json_written=1
import json
import math
import os
from pathlib import Path

bench_dir = Path(os.environ["BW_DIR"])
stats = {}
stats_path = bench_dir / "bench_stats.txt"
if stats_path.is_file():
    for line in stats_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            stats[k.strip()] = v.strip()

def fnum(key):
    v = stats.get(key)
    if v is None or v == "":
        return None
    try:
        return float(v)
    except ValueError:
        return None

def inum(key):
    v = stats.get(key)
    if v is None or v == "":
        return None
    try:
        return int(round(float(v)))
    except ValueError:
        return None

seconds = inum("seconds")
frames = inum("frames")
avg = fnum("average")
low_1 = fnum("low_1pct")
low_01 = fnum("low_01pct")
min_eq = fnum("min_equiv")
lowest = fnum("lowest")
highest = fnum("highest")
median_ms = fnum("median_ms")
p90_ms = fnum("p90_ms")
p95_ms = fnum("p95_ms")
p99_ms = fnum("p99_ms")
longest_ms = fnum("longest_ms")
over_50 = inum("over_50ms")
over_100 = inum("over_100ms")
vram_gb = fnum("vram_gb")
ram_gb = fnum("ram_gb")
vram_total_raw = os.environ.get("BW_VRAM_TOTAL_GB", "").strip()
vram_total = int(vram_total_raw) if vram_total_raw.isdigit() else None

warnings = [w.strip() for w in os.environ.get("BW_BANNER", "").splitlines() if w.strip()]
valid = (
    os.environ.get("BW_RUN_FINISHED") == "1"
    and os.environ.get("BW_CODE") == "0"
    and os.environ.get("BW_FG_ACTIVE") != "1"
    and os.environ.get("BW_FSR_INVALID") != "1"
    and (frames or 0) > 0
    and stats.get("route") != "drive"
    and stats.get("route_status") not in ("stopped", "failed_after_setup")
    and stats.get("route_invalid") != "1"
)

minutes = os.environ.get("BW_MINUTES", "5")
if seconds is not None:
    mins_whole, secs_rem = divmod(seconds, 60)
    if secs_rem == 0 and mins_whole > 0:
        footer_right = f"{mins_whole} minutes ({seconds} seconds)"
    elif mins_whole > 0:
        footer_right = f"{mins_whole}m {secs_rem}s ({seconds} seconds)"
    else:
        footer_right = f"{seconds} seconds"
else:
    footer_right = f"{minutes} minutes (incomplete)"

bars = []
if avg is not None:
    bars.append({"label": "Average", "value": avg})
if low_1 is not None:
    bars.append({"label": "1% Low", "value": low_1})
if low_01 is not None:
    bars.append({"label": "0.1% Low", "value": low_01})
if min_eq is not None:
    bars.append({"label": "Min Equiv", "value": min_eq})
elif lowest is not None:
    bars.append({"label": "Min (1s)", "value": lowest})

footer_left_parts = []
if frames is not None:
    footer_left_parts.append(f"{frames:,} total frames")
if highest is not None:
    footer_left_parts.append(f"Max {highest:.1f} FPS")
footer_left = " · ".join(footer_left_parts) if footer_left_parts else "Not measured"

frame_time = {}
if frames is not None:
    frame_time["totalFrames"] = frames
    frame_time["subtitle"] = f"{frames:,} frames · {seconds}s" if seconds is not None else f"{frames:,} frames"
if median_ms is not None:
    frame_time["medianMs"] = median_ms
if p90_ms is not None:
    frame_time["p90Ms"] = p90_ms
if p95_ms is not None:
    frame_time["p95Ms"] = p95_ms
if p99_ms is not None:
    frame_time["p99Ms"] = p99_ms
if over_50 is not None:
    frame_time["over50Ms"] = over_50
if over_100 is not None:
    frame_time["over100Ms"] = over_100
if longest_ms is not None:
    frame_time["longestMs"] = longest_ms

vram_growth = None
raw_pts = stats.get("vram_points", "").strip()
if raw_pts:
    vals = []
    for item in raw_pts.split(","):
        try:
            vals.append(round(float(item.strip()), 2))
        except ValueError:
            pass
    if vals:
        labels = ["Start", "20%", "40%", "60%", "80%", "End"]
        pts = [
            {"label": labels[i] if i < len(labels) else f"#{i}", "gb": v}
            for i, v in enumerate(vals)
        ]
        peak_ref = max(vals + ([vram_gb] if vram_gb is not None else []))
        budget = vram_total if vram_total is not None else int(math.ceil(peak_ref))
        min_y = max(0, int(math.floor(min(vals) - 1)))
        max_y = max(budget, int(math.ceil(peak_ref + 1)))
        dur_label = f"{seconds}s" if seconds is not None else f"{minutes}-minute"
        vram_growth = {
            "subtitle": f"Dedicated VRAM over the {dur_label} run ({budget} GB total).",
            "minY": min_y,
            "maxY": max_y,
            "budgetGb": budget,
            "points": pts,
        }

if not valid:
    verdict = "Incomplete / Non-Comparable"
elif avg is not None and avg >= 30.0 and (low_1 is None or low_1 >= 20.0):
    verdict = "Playable (30+ FPS Target Met)"
elif avg is not None and avg >= 20.0:
    verdict = "Experimental – Playable (AMD)"
else:
    verdict = "In-World / Sub-20 FPS"

gpu = os.environ["BW_GPU"]
gpu_spec = f"{gpu} ({vram_total} GB)" if vram_total is not None and f"{vram_total} GB" not in gpu else gpu
route_disp = os.environ["BW_ROUTE_DISPLAY"]
note_parts = [
    f"Test system: {os.environ['BW_CPU']}, {os.environ['BW_RAM']}, {gpu_spec}, {os.environ['BW_OS']} (Linux {os.environ['BW_KERNEL']}).",
    f"{os.environ['BW_CONSOLE']} profile, {os.environ['BW_RESOLUTION']}, {os.environ['BW_UPSCALER']}, Frame Gen {os.environ['BW_FRAME_GEN']}, Ray Tracing {os.environ['BW_RT']}.",
    f"VIctory-xmem {os.environ['BW_VERSION']}, route: {route_disp}.",
]
if vram_gb is not None and ram_gb is not None:
    note_parts.append(f"Peak {vram_gb:.1f} GB VRAM, {ram_gb:.1f} GB process RAM.")

payload = {
    "title": f"VIctory-xmem – GTA VI {minutes}-Minute Benchmark ({os.environ['BW_RT_SHORT']})",
    "verdict": verdict,
    "specs": {
        "consoleProfile": os.environ["BW_CONSOLE"],
        "gpu": gpu_spec,
        "resolution": os.environ["BW_RESOLUTION"],
        "upscaling": os.environ["BW_UPSCALER"],
        "frameGen": os.environ["BW_FRAME_GEN"],
        "rayTracing": os.environ["BW_RT"],
    },
    "performance": {
        "targetFps": 30,
        "bars": bars,
        "footerLeft": footer_left,
        "footerRight": footer_right,
    },
    "frameTime": frame_time,
    "note": " ".join(note_parts),
    "meta": {
        "source": "VIctory-xmem",
        "repo": "https://github.com/lobomfz/VIctory-xmem",
        "version": os.environ["BW_VERSION"],
        "profile": os.environ["BW_PROFILE"],
        "valid": valid,
        "warnings": warnings,
        "route": stats.get("route", "none"),
        "routeStatus": stats.get("route_status", "not applicable"),
        "cpu": os.environ["BW_CPU"],
        "ram": os.environ["BW_RAM"],
        "os": os.environ["BW_OS"],
        "kernel": os.environ["BW_KERNEL"],
        "peakVramGb": vram_gb,
        "peakRamGb": ram_gb,
        "lowestFps": lowest,
        "highestFps": highest,
        "screenshot": os.environ["BW_SHOT"],
    },
}
if vram_growth is not None:
    payload["vramGrowth"] = vram_growth

out = bench_dir / "buildwatch_benchmark.json"
out.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
PY
fi

echo "Benchmark results: $dir/bench_results.txt"
echo "BuildWatch report: $dir/buildwatch_report.txt"
if (( bw_json_written )); then
  echo "BuildWatch JSON:   $dir/buildwatch_benchmark.json"
fi
