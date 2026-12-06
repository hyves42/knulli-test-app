#!/usr/bin/env bash
# Push the launcher script and the binary to the device via adb.
# Usage: ./push-adb.sh [sdk-name]     (default: a133, i.e. target/<sdk-name>/...)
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

"${ADB[@]}" push "$LAUNCHER" "$DEST/"
"${ADB[@]}" shell mkdir -p "$DEST/test-app"
"${ADB[@]}" push "$BINARY" "$DEST/test-app/"
"${ADB[@]}" shell chmod +x "$DEST/Test\ App.sh" "$DEST/test-app/knulli-test-app"
"${ADB[@]}" shell chown -R knulli:knulli "$DEST/Test\ App.sh" "$DEST/test-app"
