#!/usr/bin/env bash
# Cross-compile the unit tests for aarch64, push them to the device and run them via adb.
# Usage: ARM_TOOLCHAIN=/path/to/sdk ./test-arm.sh [sdk-name]   (default: a133)
# Optional: ADB_SERIAL=<serial> to pick a device.
# Exits with the test binary's exit code (0 = all tests passed).
set -euo pipefail

: "${ARM_TOOLCHAIN:?ARM_TOOLCHAIN must point to the target SDK}"
SDK_NAME="${1:-a133}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BUILD_DIR="$HERE/target/$SDK_NAME/aarch64-unknown-linux-gnu/release/build/knulli-test-app"
DEST=/userdata/roms/ports/test-app

# Build (release) with the regular build scripts. Prefer the Docker wrapper when
# a container engine is available, matching the recommended app build path.
if command -v "${DOCKER:-docker}" >/dev/null 2>&1; then
	"$HERE/build-arm-docker.sh" --tests
else
	"$HERE/build-arm.sh" --tests
fi

# Cargo 1.8x+ artifact layout: test binaries live in
# build/knulli-test-app/<hash>/out/knulli_test_app-<hash> (plus a .d next to it).
TEST_BIN=$(ls -1t "$BUILD_DIR"/*/out/knulli_test_app-* 2>/dev/null | grep -v '\.d$' | head -n1 || true)
[ -n "$TEST_BIN" ] || { echo "Test binary not found under $BUILD_DIR" >&2; exit 1; }

ADB=(adb)
[ -n "${ADB_SERIAL:-}" ] && ADB+=(-s "$ADB_SERIAL")

BIN_NAME=$(basename "$TEST_BIN")
"${ADB[@]}" shell mkdir -p "$DEST"
"${ADB[@]}" push "$TEST_BIN" "$DEST/"
"${ADB[@]}" shell chmod +x "$DEST/$BIN_NAME"
"${ADB[@]}" shell chown knulli:knulli "$DEST/$BIN_NAME"

echo "Running $BIN_NAME on device"
exec "${ADB[@]}" shell "$DEST/$BIN_NAME"
