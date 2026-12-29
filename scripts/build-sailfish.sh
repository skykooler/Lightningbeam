#!/bin/bash
# Build the Sailfish OS app, for 32-bit ARM (armv7hl, Sailfish OS 4.x).
#
#   scripts/build-sailfish.sh [--release] [--run]
#
# The program and its presets go to lightningbeam-ui/target/armv7-unknown-linux-gnueabihf/<profile>/sailfish/.
# --run copies them to the phone named by SAILFISH_SSH (an ssh destination, such as nemo@phone) and starts the app
# there, with its output in ~/lightningbeam-test/run.log on the phone.
#
# Needs the Rust target armv7-unknown-linux-gnueabihf, cargo-zigbuild, Zig on PATH, FFmpeg built by
# `scripts/build-macos-ffmpeg.sh armv7 <prefix> sailfish`, in $FFMPEG_DIR or ~/.local/opt/ffmpeg-8.0-sailfish, and
# the phone's libasound.so.2 (alsa-lib), for linking only, in $SAILFISH_SYSROOT/usr/lib (default ~/Dev/sailfish-sysroot).
set -euo pipefail

PROFILE=debug RUN=
CARGO_ARGS=()
for arg in "$@"; do
  case $arg in
    # Stripped as it's linked; zig objcopy can't strip it afterwards
    --release) PROFILE=release; CARGO_ARGS+=(--release); export CARGO_PROFILE_RELEASE_STRIP=true ;;
    --run) RUN=1 ;;
    *) echo "usage: $0 [--release] [--run]" >&2; exit 1 ;;
  esac
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TARGET=armv7-unknown-linux-gnueabihf
GLIBC=2.30 # Sailfish OS 4's
command -v zig >/dev/null || { echo "zig isn't on PATH" >&2; exit 1; }

export FFMPEG_DIR=${FFMPEG_DIR:-$HOME/.local/opt/ffmpeg-8.0-sailfish}
[ -d "$FFMPEG_DIR/lib" ] || { echo "No FFmpeg in $FFMPEG_DIR; run: scripts/build-macos-ffmpeg.sh armv7 $FFMPEG_DIR sailfish" >&2; exit 1; }
SYSROOT=${SAILFISH_SYSROOT:-$HOME/Dev/sailfish-sysroot}
[ -e "$SYSROOT/usr/lib/libasound.so" ] || {
  echo "No libasound.so in $SYSROOT/usr/lib; copy /usr/lib/libasound.so.2.0.0 from a Sailfish phone there," >&2
  echo "with links libasound.so.2 and libasound.so, and a pkgconfig/alsa.pc for it" >&2
  exit 1
}
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR=$SYSROOT PKG_CONFIG_LIBDIR=$SYSROOT/usr/lib/pkgconfig
# Sailfish runs as Linux; `cfg(sailfish)` picks its platform code and the phone UI
export RUSTFLAGS="${RUSTFLAGS:-} --cfg sailfish"

cd "$ROOT/lightningbeam-ui"
cargo zigbuild -p lightningbeam-editor --bin lightningbeam-editor --target $TARGET.$GLIBC \
  ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"}

OUT=$(cd "${CARGO_TARGET_DIR:-target}/$TARGET/$PROFILE" && pwd)
STAGING=$OUT/sailfish
rm -rf "$STAGING"
mkdir -p "$STAGING"
cp "$OUT/lightningbeam-editor" "$STAGING/lightningbeam"
cp -R "$OUT/presets" "$STAGING/presets"
echo "Built $STAGING"

if [ -n "$RUN" ]; then
  : "${SAILFISH_SSH:?set it to the ssh destination of the phone, such as nemo@phone}"
  ssh "$SAILFISH_SSH" 'mkdir -p lightningbeam-test; pkill -x lightningbeam; true'
  # Copy to a new name, as a running program's file can't be replaced
  scp -q "$STAGING/lightningbeam" "$SAILFISH_SSH:lightningbeam-test/lightningbeam.new"
  rsync -a --delete "$STAGING/presets/" "$SAILFISH_SSH:lightningbeam-test/presets/"
  ssh "$SAILFISH_SSH" 'cd lightningbeam-test && mv -f lightningbeam.new lightningbeam &&
    export XDG_RUNTIME_DIR=/run/user/$(id -u) && export WAYLAND_DISPLAY=../../display/wayland-0 &&
    export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/dbus/user_bus_socket EGL_PLATFORM=wayland &&
    nohup ./lightningbeam > run.log 2>&1 & echo "Started on the phone"'
fi
