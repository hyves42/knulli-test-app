#!/usr/bin/env bash
# Cross-compile for aarch64 using the SDK in $ARM_TOOLCHAIN.
# Usage: ARM_TOOLCHAIN=/path/to/sdk ./build-arm.sh [extra cargo args]
# Optional: ARM_CROSS_PREFIX (default: aarch64-buildroot-linux-gnu)
set -euo pipefail

: "${ARM_TOOLCHAIN:?ARM_TOOLCHAIN must point to the target SDK}"
PREFIX="${ARM_CROSS_PREFIX:-aarch64-buildroot-linux-gnu}"
TARGET=aarch64-unknown-linux-gnu
TARGET_ENV=${TARGET//-/_}
TARGET_VAR=$(echo "$TARGET_ENV" | tr a-z A-Z)
SYSROOT="$ARM_TOOLCHAIN/aarch64-buildroot-linux-gnu/sysroot"
GCC="$ARM_TOOLCHAIN/bin/$PREFIX-gcc"

[ -x "$GCC" ] || { echo "Compiler not found: $GCC" >&2; exit 1; }
[ -d "$SYSROOT/usr/lib/pkgconfig" ] || { echo "Missing pkgconfig dir in $SYSROOT" >&2; exit 1; }

export "CARGO_TARGET_${TARGET_VAR}_LINKER=$GCC"
export "CC_${TARGET_ENV}=$GCC"
export "CARGO_TARGET_${TARGET_VAR}_RUSTFLAGS=-C link-arg=--sysroot=$SYSROOT"
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR="$SYSROOT"
export PKG_CONFIG_LIBDIR="$SYSROOT/usr/lib/pkgconfig"
unset PKG_CONFIG_PATH

# Separate target dir per SDK so different devices don't mix builds.
SDK_NAME=$(basename "$(realpath "$ARM_TOOLCHAIN")")

exec cargo build --release --target "$TARGET" \
  --target-dir "target/$SDK_NAME" "$@"
