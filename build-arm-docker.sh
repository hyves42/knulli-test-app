#!/usr/bin/env bash
# Run build-arm.sh inside a container (newer glibc than most hosts).
# Usage: ARM_TOOLCHAIN=/path/to/sdk ./build-arm-docker.sh [--clean] [extra cargo args]
#   --clean  remove this SDK's target dir (target/<sdk-name>) before building
# Optional: DOCKER (default: docker; set to podman if preferred),
#           ARM_CROSS_PREFIX (passed through to build-arm.sh).
set -euo pipefail

: "${ARM_TOOLCHAIN:?ARM_TOOLCHAIN must point to the target SDK}"
DOCKER="${DOCKER:-docker}"
IMAGE=knulli-test-app-build
HERE="$(cd "$(dirname "$0")" && pwd)"
SDK="$(realpath "$ARM_TOOLCHAIN")"
CACHE="${HOME}/.cache/knulli-test-app-cargo"   # cargo registry cache
mkdir -p "$CACHE"

CLEAN=0
ARGS=()
for a in "$@"; do
	if [ "$a" = "--clean" ]; then CLEAN=1; else ARGS+=("$a"); fi
done

if [ "$CLEAN" = 1 ]; then
	DIR="$HERE/target/$(basename "$SDK")"
	echo "Cleaning $DIR"
	rm -rf "$DIR"
fi

"$DOCKER" build -t "$IMAGE" -f "$HERE/Dockerfile.build" "$HERE"

# SDK is mounted read-only at the same path so absolute paths inside it match.
"$DOCKER" run --rm \
	--user "$(id -u):$(id -g)" \
	-e HOME=/tmp \
	-e ARM_TOOLCHAIN="$SDK" \
	${ARM_CROSS_PREFIX:+-e ARM_CROSS_PREFIX="$ARM_CROSS_PREFIX"} \
	-v "$HERE":/work \
	-v "$SDK":"$SDK":ro \
	-v "$CACHE":/cargo-cache \
	-e CARGO_HOME=/cargo-cache \
	-e PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
	"$IMAGE" ./build-arm.sh ${ARGS[@]+"${ARGS[@]}"}
