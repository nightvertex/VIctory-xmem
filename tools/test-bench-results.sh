#!/bin/bash
# Offline test suite for tools/bench-results.sh (PortWatch + BuildWatch outputs).
set -euo pipefail

root=$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)
script="$root/tools/bench-results.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Fake minimal root with clean local/ directory (no local/attention).
fake_root="$tmp/repo"
mkdir -p "$fake_root/local"

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }

assert_contains() {
  local file=$1 needle=$2 label=$3
  grep -Fq "$needle" "$file" || fail "$label: expected '$needle' in $file"
}

assert_not_contains() {
  local file=$1 needle=$2 label=$3
  ! grep -Fq "$needle" "$file" || fail "$label: did not expect '$needle' in $file"
}

# --- Case 1: Standard 4K PortWatch run with full extended bench_stats.txt ---
d1="$tmp/case1-4k"
mkdir -p "$d1"
cat > "$d1/bench_stats.txt" <<'EOF'
width=3840
height=2160
route=downtown
route_status=ran
route_skip=30
seconds=330
frames=10890
average=33.0
low_1pct=21.5
low_01pct=16.8
min_equiv=11.2
lowest=22.4
highest=50.1
median_ms=29.8
p90_ms=36.1
p95_ms=39.4
p99_ms=46.5
longest_ms=89.3
over_50ms=45
over_100ms=0
vram_gb=14.2
ram_gb=4.9
vram_points=10.50,11.90,12.80,13.40,13.90,14.10
EOF
: > "$d1/screenshot.png"

env -i PATH="$PATH" VICTORY_BENCH_MINUTES=6 "$script" "$d1" nort 0 "$fake_root" >/dev/null
assert_contains "$d1/bench_results.txt" "https://portwatch-vi.xyz/lab/#report" "case1 portwatch url"
assert_contains "$d1/bench_results.txt" "0.1% low:     16.8" "case1 portwatch 0.1% low"
assert_contains "$d1/bench_results.txt" "median 29.8 ms" "case1 portwatch frame times"
assert_not_contains "$d1/bench_results.txt" "not for PortWatch 4K" "case1 portwatch eligible"

assert_contains "$d1/buildwatch_report.txt" "https://buildwatch.online/" "case1 buildwatch url"
assert_contains "$d1/buildwatch_report.txt" "https://discord.gg/CCP2ej65yg" "case1 buildwatch discord"
assert_contains "$d1/buildwatch_report.txt" "3840 × 2160 output" "case1 buildwatch res"
assert_contains "$d1/buildwatch_report.txt" "0.1% Low:     16.8 FPS" "case1 buildwatch 0.1% low"
assert_contains "$d1/buildwatch_report.txt" "Min Equiv:    11.2 FPS" "case1 buildwatch min equiv"
assert_contains "$d1/buildwatch_report.txt" "Start: 10.50 GB -> 20%: 11.90 GB" "case1 buildwatch vram timeline"

python3 - "$d1/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["specs"]["consoleProfile"] == "Xbox Series X"
assert data["specs"]["resolution"] == "3840 × 2160 output"
assert data["specs"]["upscaling"] == "FSR 4 Quality"
assert data["specs"]["frameGen"] == "Disabled"
assert data["specs"]["rayTracing"] == "Off"
bars = {b["label"]: b["value"] for b in data["performance"]["bars"]}
assert bars == {"Average": 33.0, "1% Low": 21.5, "0.1% Low": 16.8, "Min Equiv": 11.2}, bars
assert "Max 50.1 FPS" in data["performance"]["footerLeft"]
assert data["frameTime"]["totalFrames"] == 10890
assert data["frameTime"]["medianMs"] == 29.8
assert data["frameTime"]["p90Ms"] == 36.1
assert data["frameTime"]["p95Ms"] == 39.4
assert data["frameTime"]["p99Ms"] == 46.5
assert data["frameTime"]["over50Ms"] == 45
assert data["frameTime"]["over100Ms"] == 0
assert data["frameTime"]["longestMs"] == 89.3
assert len(data["vramGrowth"]["points"]) == 6
assert data["vramGrowth"]["points"][0] == {"label": "Start", "gb": 10.5}
assert data["vramGrowth"]["points"][-1] == {"label": "End", "gb": 14.1}
assert data["meta"]["valid"] is True
assert data["meta"]["profile"] == "portwatch"
assert data["meta"]["warnings"] == []
PY
pass "Case 1: 4K PortWatch + BuildWatch report & JSON"

# --- Case 2: BENCH_PROFILE=buildwatch 1440p FSR Quality RT-on run ---
d2="$tmp/case2-bw"
mkdir -p "$d2"
cat > "$d2/bench_stats.txt" <<'EOF'
width=2560
height=1440
route=downtown
route_status=ran
route_skip=30
seconds=330
frames=11286
average=34.2
low_1pct=21.9
low_01pct=17.4
min_equiv=9.1
lowest=20.9
highest=71.2
median_ms=28.9
p90_ms=34.2
p95_ms=37.1
p99_ms=45.6
longest_ms=109.6
over_50ms=144
over_100ms=2
vram_gb=14.2
ram_gb=5.0
vram_points=10.10,11.40,12.30,13.10,13.80,14.20
EOF

env -i PATH="$PATH" BENCH_PROFILE=buildwatch VICTORY_BENCH_MINUTES=6 "$script" "$d2" rt 0 "$fake_root" >/dev/null
assert_contains "$d2/bench_results.txt" "BUILDWATCH PROFILE (BENCH_PROFILE=buildwatch)" "case2 portwatch banner"
assert_contains "$d2/buildwatch_report.txt" "2560 × 1440 output" "case2 buildwatch 1440p"
assert_contains "$d2/buildwatch_report.txt" "Ray tracing:      On" "case2 buildwatch RT on"
assert_not_contains "$d2/buildwatch_report.txt" "INVALID RUN" "case2 buildwatch clean"

python3 - "$d2/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["specs"]["resolution"] == "2560 × 1440 output"
assert data["specs"]["rayTracing"] == "On"
assert data["meta"]["profile"] == "buildwatch"
assert data["meta"]["valid"] is True
assert data["verdict"] == "Playable (30+ FPS Target Met)"
PY
pass "Case 2: BENCH_PROFILE=buildwatch 1440p RT on"

# --- Case 3: BENCH_USE_CONF=1 with frame generation enabled (invalid for comparison) ---
d3="$tmp/case3-fg"
mkdir -p "$d3"
cp "$d2/bench_stats.txt" "$d3/bench_stats.txt"

env -i PATH="$PATH" BENCH_USE_CONF=1 CONSOLE=series-x VICTORY_OUTPUT=2560x1440 VICTORY_FSR=balanced VICTORY_FIDELITYFX_FRAMEGEN=1 VICTORY_BENCH_MINUTES=6 \
  "$script" "$d3" rt 0 "$fake_root" >/dev/null
assert_contains "$d3/bench_results.txt" "CUSTOM SETTINGS (BENCH_USE_CONF=1)" "case3 custom banner"
assert_contains "$d3/buildwatch_report.txt" "FRAME GEN ENABLED" "case3 fg banner"
assert_contains "$d3/buildwatch_report.txt" "Upscaling:        FSR 4 Balanced" "case3 balanced fsr"

python3 - "$d3/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["specs"]["upscaling"] == "FSR 4 Balanced"
assert data["specs"]["frameGen"].startswith("Enabled")
assert data["meta"]["valid"] is False
assert any("FRAME GEN ENABLED" in w for w in data["meta"]["warnings"])
PY
pass "Case 3: BENCH_USE_CONF=1 with frame generation warning"

# --- Case 4: Legacy bench_stats.txt without percentiles or vram_points ---
d4="$tmp/case4-legacy"
mkdir -p "$d4"
cat > "$d4/bench_stats.txt" <<'EOF'
width=3840
height=2160
route=downtown
route_status=ran
route_skip=30
seconds=330
frames=10025
average=30.4
low_1pct=15.5
lowest=18.0
highest=49.8
vram_gb=13.1
ram_gb=4.5
EOF

env -i PATH="$PATH" VICTORY_BENCH_MINUTES=6 "$script" "$d4" nort 0 "$fake_root" >/dev/null
assert_contains "$d4/bench_results.txt" "Average:      30.4" "case4 legacy portwatch"
assert_contains "$d4/buildwatch_report.txt" "0.1% Low:     not measured FPS" "case4 legacy fallback"

python3 - "$d4/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["meta"]["valid"] is True
assert "vramGrowth" not in data
assert data["frameTime"]["totalFrames"] == 10025
assert "medianMs" not in data["frameTime"]
PY
pass "Case 4: Backwards compatibility with legacy bench_stats.txt"

# --- Case 5: Experimental drive route + crashed run ---
d5="$tmp/case5-drive"
mkdir -p "$d5"
cat > "$d5/bench_stats.txt" <<'EOF'
route=drive
route_status=stopped
route_stopped_at=120.5
route_skip=30
seconds=90
frames=2700
average=30.0
low_1pct=18.0
lowest=20.0
highest=40.0
vram_gb=12.0
ram_gb=4.2
EOF

env -i PATH="$PATH" VICTORY_BENCH_MINUTES=6 "$script" "$d5" nort 0 "$fake_root" >/dev/null
assert_contains "$d5/buildwatch_report.txt" "EXPERIMENTAL: drive figures are not comparable" "case5 drive warning"
assert_contains "$d5/buildwatch_report.txt" "INCOMPLETE: route stopped at 120.5 s" "case5 stopped warning"

python3 - "$d5/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["meta"]["valid"] is False
assert len(data["meta"]["warnings"]) == 2
PY

d6="$tmp/case6-crash"
mkdir -p "$d6"
env -i PATH="$PATH" VICTORY_BENCH_MINUTES=6 "$script" "$d6" rt 139 "$fake_root" >/dev/null
assert_contains "$d6/buildwatch_report.txt" "exit code 139" "case6 crash exit code"
python3 - "$d6/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["meta"]["valid"] is False
assert data["verdict"] == "Incomplete / Non-Comparable"
PY
pass "Case 5 & 6: Experimental drive, stopped route, and crash handling"

# --- Case 7: BENCH_USE_CONF=1 with Intel XeSS enabled ---
d7="$tmp/case7-xess"
mkdir -p "$d7"
cp "$d2/bench_stats.txt" "$d7/bench_stats.txt"

env -i PATH="$PATH" BENCH_USE_CONF=1 CONSOLE=series-x VICTORY_OUTPUT=2560x1440 VICTORY_XESS=quality VICTORY_BENCH_MINUTES=6 \
  "$script" "$d7" rt 0 "$fake_root" >/dev/null
assert_contains "$d7/bench_results.txt" "Intel XeSS, Quality" "case7 xess portwatch"
assert_contains "$d7/buildwatch_report.txt" "Upscaling:        XeSS Quality" "case7 xess buildwatch"
python3 - "$d7/buildwatch_benchmark.json" <<'PY'
import json, sys
data = json.load(open(sys.argv[1], encoding="utf-8"))
assert data["specs"]["upscaling"] == "XeSS Quality"
assert data["meta"]["valid"] is True
PY
pass "Case 7: BENCH_USE_CONF=1 with Intel XeSS Quality"

echo "All tools/bench-results.sh tests passed."
