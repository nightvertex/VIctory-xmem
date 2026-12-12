#!/bin/bash
# Back up the title's saves and settings.
# usage: tools/backup-saves.sh [--dest DIR] [--keep N] [--data DIR]
set -euo pipefail
umask 077

root=$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)
dest=${SAVES_BACKUP_DIR:-$root/saves-backup}
keep=${SAVES_BACKUP_KEEP:-10}
data=${SAVES_DATA_DIR:-}

usage() {
  cat <<'EOF'
usage: tools/backup-saves.sh [--dest DIR] [--keep N] [--data DIR]

  --dest DIR   where the archives go (default: <checkout>/saves-backup)
  --keep N     keep the newest N archives per data directory (default: 10; 0 keeps all)
  --data DIR   one title data directory instead of local/data/*

The environment variables SAVES_BACKUP_DIR, SAVES_BACKUP_KEEP and
SAVES_DATA_DIR set the same defaults.
EOF
}

while (( $# )); do
  case $1 in
    --dest) dest=${2:?--dest needs a directory}; shift 2;;
    --keep) keep=${2:?--keep needs a number}; shift 2;;
    --data) data=${2:?--data needs a directory}; shift 2;;
    -h|--help) usage; exit 0;;
    *) usage >&2; exit 2;;
  esac
done

if ! [[ $keep =~ ^[0-9]+$ ]]; then
  echo "saves: --keep must be a number" >&2
  exit 2
fi
if [ -n "$data" ]; then
  sources=("$data")
  where=$data
else
  data_root=$root/local/data
  if [ -f "$root/run.conf" ]; then
    conf_data=$(sed -n 's/^DATA_DIR=//p' "$root/run.conf" | tail -n 1)
    conf_data=${conf_data%\"}; conf_data=${conf_data#\"}
    conf_data=${conf_data%\'}; conf_data=${conf_data#\'}
    if [ -n "$conf_data" ]; then
      data_root=${conf_data/#\~/$HOME}
    fi
  fi
  shopt -s nullglob
  sources=("$data_root"/*)
  shopt -u nullglob
  where=$data_root
fi

found=0
for src in "${sources[@]}"; do
  [ -d "$src" ] || continue
  files=()
  [ -d "$src/saves" ] && files+=(saves)
  [ -e "$src/storage/settings" ] && files+=(storage/settings)
  (( ${#files[@]} )) || continue

  found=1
  id=$(basename "$src")
  id=${id//[^A-Za-z0-9._-]/_}
  mkdir -p "$dest"
  out=$dest/victory-saves-$id-$(date +%Y%m%d-%H%M%S).tar.gz
  if [ -e "$out" ]; then
    out=$dest/victory-saves-$id-$(date +%Y%m%d-%H%M%S)-$$.tar.gz
  fi
  if ! tar chzf "$out.part" -C "$src" "${files[@]}"; then
    rm -f "$out.part"
    echo "saves: backup of $src failed; not updating" >&2
    exit 1
  fi
  mv "$out.part" "$out"
  chmod 600 "$out"
  echo "saves: $out"
  echo "saves: restore with: tar xzf \"$out\" -C \"$src\""

  if (( keep > 0 )); then
    (
      cd "$dest"
      mapfile -t old < <(ls -1t victory-saves-$id-*.tar.gz 2>/dev/null | tail -n +$((keep + 1)))
      if (( ${#old[@]} )); then
        rm -f -- "${old[@]}"
      fi
    )
  fi
done

if (( ! found )); then
  echo "saves: none found under $where, nothing to back up"
fi
