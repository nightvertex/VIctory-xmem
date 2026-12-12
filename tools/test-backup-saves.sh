#!/bin/bash
# Verify tools/backup-saves.sh dereferences symlinked save directories and
# honors DATA_DIR from run.conf (#1095).
set -euo pipefail

root=$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# 1. Symlinked saves/ inside --data DIR must back up real files, not a 0-byte link.
mkdir -p "$tmp/external/0009000000000001/00000000-0000-0000-0000-00007952987a/Player~abc/v1"
printf 'save-payload' > "$tmp/external/0009000000000001/00000000-0000-0000-0000-00007952987a/Player~abc/v1/0"
mkdir -p "$tmp/data/7952987A/storage"
printf 'settings-payload' > "$tmp/data/7952987A/storage/settings"
ln -s "$tmp/external" "$tmp/data/7952987A/saves"

"$root/tools/backup-saves.sh" --data "$tmp/data/7952987A" --dest "$tmp/backups" >/dev/null
archive=$(ls "$tmp/backups"/victory-saves-7952987A-*.tar.gz)
listing=$(tar -tzf "$archive")
grep -qx 'saves/0009000000000001/00000000-0000-0000-0000-00007952987a/Player~abc/v1/0' <<<"$listing" || {
  echo "FAIL: symlinked saves payload missing from archive:" >&2
  echo "$listing" >&2
  exit 1
}
grep -qx 'storage/settings' <<<"$listing" || {
  echo "FAIL: storage/settings missing from archive" >&2
  exit 1
}

# Verify restored payload matches byte-for-byte.
mkdir -p "$tmp/restore"
tar -xzf "$archive" -C "$tmp/restore"
[ "$(cat "$tmp/restore/saves/0009000000000001/00000000-0000-0000-0000-00007952987a/Player~abc/v1/0")" = "save-payload" ] || {
  echo "FAIL: restored save payload mismatch" >&2
  exit 1
}

# 2. DATA_DIR in run.conf is honored when --data is omitted.
mkdir -p "$tmp/fake-repo/tools" "$tmp/custom-data/7952987A/saves/slot/v1"
cp "$root/tools/backup-saves.sh" "$tmp/fake-repo/tools/backup-saves.sh"
chmod +x "$tmp/fake-repo/tools/backup-saves.sh"
printf 'custom-save' > "$tmp/custom-data/7952987A/saves/slot/v1/0"
printf 'DATA_DIR=%s\n' "$tmp/custom-data" > "$tmp/fake-repo/run.conf"

"$tmp/fake-repo/tools/backup-saves.sh" --dest "$tmp/backups-conf" >/dev/null
archive2=$(ls "$tmp/backups-conf"/victory-saves-7952987A-*.tar.gz)
tar -tzf "$archive2" | grep -qx 'saves/slot/v1/0' || {
  echo "FAIL: DATA_DIR from run.conf not picked up by backup-saves.sh" >&2
  exit 1
}

echo "test-backup-saves: all passed"
