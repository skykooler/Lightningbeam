#!/bin/bash
# Build the Android app, for 64-bit ARM.
#
#   scripts/build-android.sh [--release] [--run]
#
# The package goes to lightningbeam-ui/target/aarch64-linux-android/<profile>/Lightningbeam.apk. It's signed
# with the debug key, or for --release with the key named by ANDROID_KEYSTORE, ANDROID_KEYSTORE_PASSWORD,
# ANDROID_KEY_ALIAS and ANDROID_KEY_PASSWORD, if those are set. --run installs and opens it on the connected device or emulator.
#
# Needs the Rust target aarch64-linux-android, Gradle, Java, the Android SDK in ANDROID_HOME, its NDK in
# ANDROID_NDK_HOME, and FFmpeg built by scripts/build-macos-ffmpeg.sh, in $FFMPEG_DIR or
# ~/.local/opt/ffmpeg-8.0-android.
set -euo pipefail

PROFILE=debug RUN=
CARGO_ARGS=()
for arg in "$@"; do
  case $arg in
    --release) PROFILE=release; CARGO_ARGS+=(--release) ;;
    --run) RUN=1 ;;
    *) echo "usage: $0 [--release] [--run]" >&2; exit 1 ;;
  esac
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
: "${ANDROID_HOME:?set it to the Android SDK}" "${ANDROID_NDK_HOME:?set it to the Android NDK}"
TARGET=aarch64-linux-android
LLVM=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*)
CLANG=$LLVM/bin/${TARGET}29-clang # minSdk in packaging/android

export FFMPEG_DIR=${FFMPEG_DIR:-$HOME/.local/opt/ffmpeg-8.0-android}
[ -d "$FFMPEG_DIR/lib" ] || { echo "No FFmpeg in $FFMPEG_DIR; run: scripts/build-macos-ffmpeg.sh arm64 $FFMPEG_DIR android" >&2; exit 1; }
export CC_aarch64_linux_android=$CLANG CXX_aarch64_linux_android=$CLANG++ AR_aarch64_linux_android=$LLVM/bin/llvm-ar
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$CLANG
export CARGO_NDK_SYSROOT_PATH=$LLVM/sysroot # for ffmpeg-sys-next
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="--sysroot=$LLVM/sysroot --target=${TARGET}29"

cd "$ROOT/lightningbeam-ui"
cargo build -p lightningbeam-editor --example lightningbeam --features lightningbeam-editor/android \
  --target $TARGET ${CARGO_ARGS[@]+"${CARGO_ARGS[@]}"}

OUT=$(cd "${CARGO_TARGET_DIR:-target}/$TARGET/$PROFILE" && pwd)
STAGING=$OUT/android
rm -rf "$STAGING/lib" "$STAGING/assets" "$STAGING/res"
mkdir -p "$STAGING/lib/arm64-v8a" "$STAGING/assets" "$STAGING/res/mipmap-xxxhdpi"
"$LLVM/bin/llvm-strip" -o "$STAGING/lib/arm64-v8a/liblightningbeam.so" "$OUT/examples/liblightningbeam.so"
cp "$LLVM/sysroot/usr/lib/$TARGET/libc++_shared.so" "$STAGING/lib/arm64-v8a/"
cp lightningbeam-editor/assets/icons/256x256.png "$STAGING/res/mipmap-xxxhdpi/icon.png"
# The app unpacks these when it starts, if this list isn't the one it had before
cp -R "$OUT/presets" "$STAGING/assets/presets"
(
  cd "$STAGING/assets/presets"
  find . -type f | LC_ALL=C sort | sed 's|^\./||' > ../files.txt
  { tr '\n' '\0' < ../files.txt | xargs -0 cat | shasum -a 256 | cut -d' ' -f1; cat ../files.txt; } > ../presets.txt
  rm ../files.txt
)

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' lightningbeam-editor/Cargo.toml | head -1)
IFS=. read -r major minor patch <<< "${VERSION%%-*}"
(cd "$ROOT/packaging/android" && "${GRADLE:-gradle}" --no-daemon -q "-Pstaging=$STAGING" "-PappVersion=$VERSION" \
  "-PappVersionCode=$((major * 10000 + minor * 100 + patch))" --project-cache-dir "$STAGING/gradle-cache" "assemble$PROFILE")
cp "$STAGING/gradle/outputs/apk/$PROFILE/app-$PROFILE.apk" "$OUT/Lightningbeam.apk"
echo "Built $OUT/Lightningbeam.apk"

if [ -n "$RUN" ]; then
  "$ANDROID_HOME/platform-tools/adb" install -r "$OUT/Lightningbeam.apk"
  "$ANDROID_HOME/platform-tools/adb" shell am start -n com.lightningbeam.editor/.MainActivity
fi
