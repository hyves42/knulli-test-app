#!/usr/bin/env bash
# Optional: ADB_SERIAL=<serial> to pick a device.
set -euo pipefail

SDK_NAME="${1:-a133}"
HERE="$(cd "$(dirname "$0")" && pwd)"
LAUNCHER="$HERE/assets/knulli/Test App.sh"
BINARY="$HERE/target/$SDK_NAME/aarch64-unknown-linux-gnu/release/knulli-test-app"
DEST=/userdata/roms/ports

for f in "$LAUNCHER" "$BINARY"; do
	[ -f "$f" ] || { echo "Missing: $f" >&2; exit 1; }
done

ADB=(adb)
[ -n "${ADB_SERIAL:-}" ] && ADB+=(-s "$ADB_SERIAL")

rm app.log
"${ADB[@]}" pull "$DEST/test-app/app.log"

