#!/bin/bash
# Build the iOS app bundle.
#
#   scripts/build-ios.sh <sim|device> [--release] [--run]
#
# The bundle goes to lightningbeam-ui/target/<target>/<profile>/Lightningbeam.app. --run installs and
# opens it in the booted Simulator. Device bundles are left unsigned; packaging/ios signs them.
#
# Needs the full Xcode, the Rust targets aarch64-apple-ios(-sim), and FFmpeg built by
# scripts/build-macos-ffmpeg.sh, in $FFMPEG_DIR or ~/.local/opt/ffmpeg-8.0-<ios|ios-sim>.
set -euo pipefail

usage() { echo "usage: $0 <sim|device> [--release] [--run]" >&2; exit 1; }
case ${1:-} in
  sim)    TARGET=aarch64-apple-ios-sim SDK=iphonesimulator PLATFORM=iPhoneSimulator FFMPEG=ios-sim ;;
  device) TARGET=aarch64-apple-ios     SDK=iphoneos        PLATFORM=iPhoneOS        FFMPEG=ios ;;
  *) usage ;;
esac
KIND=$1; shift
PROFILE=debug RUN=
CARGO_ARGS=()
for arg in "$@"; do
  case $arg in
    --release) PROFILE=release; CARGO_ARGS+=(--release) ;;
    --run) RUN=1 ;;
    *) usage ;;
  esac
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# xcode-select often points at the command line tools, which have no iOS SDK
if [ -z "${DEVELOPER_DIR:-}" ] && ! xcrun --sdk $SDK --show-sdk-path >/dev/null 2>&1; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
SDK_PATH=$(xcrun --sdk $SDK --show-sdk-path)
SDK_VERSION=$(xcrun --sdk $SDK --show-sdk-version)

export IPHONEOS_DEPLOYMENT_TARGET=16.0 # matches MinimumOSVersion in Info.plist
export FFMPEG_DIR=${FFMPEG_DIR:-$HOME/.local/opt/ffmpeg-8.0-$FFMPEG}
[ -d "$FFMPEG_DIR/lib" ] || { echo "No FFmpeg in $FFMPEG_DIR; run: scripts/build-macos-ffmpeg.sh arm64 $FFMPEG_DIR $FFMPEG" >&2; exit 1; }
# ffmpeg-sys-next only tells bindgen where the SDK is when it builds FFmpeg itself
export "BINDGEN_EXTRA_CLANG_ARGS_${TARGET//-/_}=-isysroot $SDK_PATH"
# Xcode sets these for its own target, which would break the build scripts that run on the Mac
unset SDKROOT LIBRARY_PATH CPATH

cd "$ROOT/lightningbeam-ui"
cargo build -p lightningbeam-editor --target $TARGET ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"}

OUT=${CARGO_TARGET_DIR:-target}/$TARGET/$PROFILE
APP=$OUT/Lightningbeam.app
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' lightningbeam-editor/Cargo.toml | head -1)
VERSION=${VERSION%%-*} # iOS only accepts numbers, so drop "-alpha"
rm -rf "$APP"
mkdir -p "$APP"
cp "$OUT/lightningbeam-editor" "$APP/"
cp -R "$OUT/presets" "$APP/presets"
cp "$ROOT/LICENSE" "$APP/"
cp "$ROOT/packaging/ios/Info.plist" "$APP/Info.plist"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP/Info.plist"
plutil -insert CFBundleSupportedPlatforms -json "[\"$PLATFORM\"]" "$APP/Info.plist"
plutil -insert DTPlatformName -string $SDK "$APP/Info.plist"
plutil -insert DTSDKName -string "$SDK$SDK_VERSION" "$APP/Info.plist"
for scale in 2 3; do
  size=$((60 * scale))
  sips -z $size $size lightningbeam-editor/assets/icons/256x256.png --out "$APP/AppIcon60x60@${scale}x.png" >/dev/null
done
echo "Built $PWD/$APP"

if [ "$KIND" = sim ]; then
  codesign --force --sign - "$APP"
  if [ -n "$RUN" ]; then
    xcrun simctl install booted "$APP"
    xcrun simctl launch --terminate-running-process booted com.lightningbeam.editor
  fi
elif [ -n "$RUN" ]; then
  echo "--run only works for the Simulator; use the Xcode project in packaging/ios for a device" >&2
  exit 1
fi
