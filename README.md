# knulli-test-app

Test project for SDL2 in Rust. Opens a 640x480 window painted red; exits on any key press or window close.

## Native build (host)

Requires the SDL2 development package (and `pkg-config`).

```
cargo run
```

## Cross-compile for aarch64

### Prerequisite

A a Knulli/Buildroot SDK is required. If not already present it must be built from sources as there is no recent binary release from Knulli.

#### Clone Knulli

```
git clone https://github.com/knulli-cfw/knulli-linux knulli-linux
cd knulli-linux
git submodule init
git submodule update
```

#### Build for all Knulli devices

We need sdl2 and alsa-lib in the toolchain for cross-compilation
```
make build-docker-image
#TrimUI devices
make a133-config
make a133-build CMD=toolchain
make a133-build CMD=sdl2
make a133-build CMD=alsa-lib
#Anbernic
make h700-config
make h700-build CMD=toolchain
make h700-build CMD=sdl2
make h700-build CMD=alsa-lib
```

#### Copy toolchains to /opt
```
sudo mkdir -p /opt/knulli-toolchain/a133
sudo cp -rf output/a133/host/* /opt/knulli-toolchain/a133/

sudo mkdir -p /opt/knulli-toolchain/h700
sudo cp -rf output/h700/host/* /opt/knulli-toolchain/h700
```

### Targets

The target is `aarch64-unknown-linux-gnu`, using a Knulli/Buildroot SDK pointed to by `ARM_TOOLCHAIN`.
The default compiler prefix is `aarch64-buildroot-linux-gnu`; override it with `ARM_CROSS_PREFIX`.

Output: `target/<sdk-dir-name>/aarch64-unknown-linux-gnu/release/knulli-test-app`
(each SDK gets its own target directory).

For example, in case of a133: `target/a133/aarch64-unknown-linux-gnu/release/knulli-test-app`

### Option 1: directly on the host

Requires `rustup target add aarch64-unknown-linux-gnu`. May not work on ubuntu<24.04 because of glibc incompatibility with the Knulli build docker.

```
ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./build-arm.sh
```

Extra arguments are passed to `cargo build`.

### Option 2: in Docker (recommended)

Uses `Dockerfile.build` (Ubuntu 24.04 + Rust, aligned with Knulli DockerFile)
The first run builds the image; the cargo registry is cached in `~/.cache/knulli-test-app-cargo`.

```
ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./build-arm-docker.sh
```

Options:

| Option     | Effect |
|------------|--------|
| `--clean`  | Remove `target/<sdk-name>` before building |
| other args | Passed through to `cargo build` (e.g. `--verbose`) |

Environment variables:

| Variable           | Effect |
|--------------------|--------|
| `ARM_TOOLCHAIN`    | Path to the SDK (required) |
| `ARM_CROSS_PREFIX` | Compiler prefix (default `aarch64-buildroot-linux-gnu`) |
| `DOCKER`           | Container engine, e.g. `DOCKER=podman` (default `docker`) |

Examples:

```
ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./build-arm-docker.sh --clean
DOCKER=podman ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./build-arm-docker.sh
```

### Deploy files to the device via adb

```
./push-adb.sh            # pushes the build in target/a133/...
```

Or
```
./push-adb.sh other-sdk  # pushes the build in target/other-sdk/...
ADB_SERIAL=<serial> ./push-adb.sh
```

Adb push on lunux requires an a udev rule for the device. In `/etc/udev/rules.d/51-knulli.rules` :
```
#TrimUI brick
SUBSYSTEM=="usb", ATTR{idVendor}=="1d6b", MODE="0666", GROUP="plugdev"
```

### Run unit tests on the device

`test-arm.sh` cross-compiles the unit tests, pushes them to the device and runs them via adb in one step:

```
ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./test-arm.sh            # builds in target/a133/...
ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./test-arm.sh other-sdk  # builds in target/other-sdk/...
ADB_SERIAL=<serial> ARM_TOOLCHAIN=/opt/knulli-toolchain/a133 ./test-arm.sh
```

It builds with `cargo build --tests` (release), then pushes the newest `knulli_test_app-<hash>` test binary from
`target/<sdk-name>/aarch64-unknown-linux-gnu/release/build/knulli-test-app/` to
`/userdata/roms/ports/test-app/` and runs it there. The script exits with the test binary's exit code
(0 = all tests passed).

## Notes

- `sdl2` is pinned to 0.37 with the `use-pkgconfig` feature: 0.39 requires
  SDL >= 2.28 and fails to link with the version available on Knulli.

## Troubleshooting adb push


