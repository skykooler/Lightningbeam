#!/bin/bash
# Build the static FFmpeg used by macOS, iOS and Android builds, with every encoder the editor offers:
# H.264/H.265 (VideoToolbox, or MediaCodec on Android), VP8/VP9 (libvpx), Opus (libopus), MP3 (LAME) and WebP (libwebp).
#
#   scripts/build-macos-ffmpeg.sh <arm64|x86_64> <install-prefix> [macos|ios|ios-sim|android|sailfish]
#
# Then build the editor with FFMPEG_DIR=<install-prefix>. Used by CI (build.yml) and for local
# development, so both link the same thing. Needs nasm, pkg-config and the Xcode command line tools,
# or for iOS, the full Xcode (set DEVELOPER_DIR if xcode-select points elsewhere), or for Android, the
# NDK in ANDROID_NDK_HOME.
# JOBS limits parallelism (default: all cores).
set -euo pipefail

ARCH=${1:?usage: $0 <arm64|x86_64> <install-prefix> [macos|ios|ios-sim|android|sailfish]}
PREFIX=${2:?usage: $0 <arm64|x86_64> <install-prefix> [macos|ios|ios-sim|android|sailfish]}
PLATFORM=${3:-macos}
JOBS=${JOBS:-$(sysctl -n hw.ncpu)}

FFMPEG_TAG=n8.0.4
LAME_VERSION=3.100
LAME_SHA=ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e
OPUS_VERSION=1.6.1
OPUS_SHA=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1
VPX_VERSION=1.17.0
VPX_SHA=1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a
WEBP_VERSION=1.6.0
WEBP_SHA=e4ab7009bf0629fd11982d4c2aa83964cf244cffba7347ecd39019a9e38c4564

case $ARCH in
  arm64)  HOST=aarch64-apple-darwin; VPX_TARGET=arm64-darwin20-gcc ;;
  x86_64) HOST=x86_64-apple-darwin;  VPX_TARGET=x86_64-darwin20-gcc ;;
  armv7)  HOST=arm-linux-gnueabihf;  VPX_TARGET=armv7-linux-gcc ;;
  *) echo "unsupported arch: $ARCH" >&2; exit 1 ;;
esac

CC=cc CXX=c++
# TARGET_FLAGS picks the platform and SDK, for both compiling and linking
case $PLATFORM in
  macos)
    export MACOSX_DEPLOYMENT_TARGET=11.0 # matches LSMinimumSystemVersion in the app bundle
    TARGET_FLAGS="-arch $ARCH"
    ;;
  ios|ios-sim)
    [ "$ARCH" = arm64 ] || { echo "iOS builds are arm64 only" >&2; exit 1; }
    IOS_MIN=16.0 # matches MinimumOSVersion in packaging/ios/Info.plist
    if [ "$PLATFORM" = ios ]; then SDK=iphoneos SUFFIX=; else SDK=iphonesimulator SUFFIX=-simulator; fi
    SDK_PATH=$(xcrun --sdk $SDK --show-sdk-path)
    TARGET_FLAGS="-target arm64-apple-ios$IOS_MIN$SUFFIX -isysroot $SDK_PATH"
    ;;
  android)
    [ "$ARCH" = arm64 ] || { echo "Android builds are arm64 only" >&2; exit 1; }
    : "${ANDROID_NDK_HOME:?set it to the Android NDK}"
    NDK_BIN=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/darwin-x86_64/bin
    CC=$NDK_BIN/aarch64-linux-android29-clang CXX=$CC++ # 29 matches minSdk in packaging/android
    export AR=$NDK_BIN/llvm-ar RANLIB=$NDK_BIN/llvm-ranlib NM=$NDK_BIN/llvm-nm STRIP=$NDK_BIN/llvm-strip
    HOST=aarch64-linux-android
    TARGET_FLAGS=
    ;;
  sailfish)
    # Sailfish OS's armv7hl userland, built with Zig for its glibc 2.30 (Zig needs to be on PATH)
    [ "$ARCH" = armv7 ] || { echo "Sailfish builds are armv7 only" >&2; exit 1; }
    command -v zig >/dev/null || { echo "zig isn't on PATH" >&2; exit 1; }
    HOST=arm-linux-gnueabihf
    TARGET_FLAGS=
    ;;
  *) echo "unsupported platform: $PLATFORM" >&2; exit 1 ;;
esac
[ "$PLATFORM" = sailfish ] || [ "$ARCH" != armv7 ] || { echo "armv7 is for Sailfish builds only" >&2; exit 1; }
FLAGS="$TARGET_FLAGS -O2 -fPIC"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
if [ "$PLATFORM" = sailfish ]; then
  # Wrapper commands, since some configure scripts can't take a compiler with arguments.
  # Cortex-A7 is ARMv7-A with NEON and VFPv4, which every Sailfish armv7 phone has.
  mkdir "$WORK/bin"
  # -march is dropped: -mcpu sets the architecture, and Zig reads "-march=armv7-a" as a CPU name.
  # zig-as is the compiler with -c, as libvpx assembles without it.
  for tool in cc:cc c++:c++ as:"cc -c"; do
    cat >"$WORK/bin/zig-${tool%%:*}" <<SH
#!/bin/sh
for arg; do shift; case \$arg in -march=*) ;; *) set -- "\$@" "\$arg" ;; esac; done
exec zig ${tool#*:} -target arm-linux-gnueabihf.2.30 -mcpu=cortex_a7 "\$@"
SH
  done
  for tool in ar ranlib; do printf '#!/bin/sh\nexec zig %s "$@"\n' $tool >"$WORK/bin/zig-$tool"; done
  chmod +x "$WORK"/bin/*
  CC=$WORK/bin/zig-cc CXX=$WORK/bin/zig-c++
  export AR=$WORK/bin/zig-ar RANLIB=$WORK/bin/zig-ranlib
fi
DEPS=$WORK/deps
cd "$WORK"

fetch() { # url sha256
  curl -fsSL --retry 3 -o src.tar.gz "$1"
  echo "$2  src.tar.gz" | shasum -a 256 -c -
  tar xzf src.tar.gz
}

# Run quietly, showing the end of the log only on failure
run() {
  echo "+ $*"
  "$@" >log.txt 2>&1 || { tail -60 log.txt >&2; exit 1; }
}

echo "=== LAME $LAME_VERSION ($ARCH)"
fetch "https://downloads.sourceforge.net/project/lame/lame/$LAME_VERSION/lame-$LAME_VERSION.tar.gz" $LAME_SHA
cd "lame-$LAME_VERSION"
run ./configure --prefix="$DEPS" --host=$HOST --enable-static --disable-shared \
  --disable-frontend --disable-decoder --disable-gtktest CC="$CC" CFLAGS="$FLAGS" LDFLAGS="$TARGET_FLAGS"
run make -j"$JOBS"
run make install
cd "$WORK"

echo "=== Opus $OPUS_VERSION ($ARCH)"
fetch "https://downloads.xiph.org/releases/opus/opus-$OPUS_VERSION.tar.gz" $OPUS_SHA
cd "opus-$OPUS_VERSION"
run ./configure --prefix="$DEPS" --host=$HOST --enable-static --disable-shared \
  --disable-doc --disable-extra-programs CC="$CC" CFLAGS="$FLAGS" LDFLAGS="$TARGET_FLAGS"
run make -j"$JOBS"
run make install
cd "$WORK"

echo "=== libvpx $VPX_VERSION ($ARCH)"
fetch "https://github.com/webmproject/libvpx/archive/refs/tags/v$VPX_VERSION.tar.gz" $VPX_SHA
mkdir vpx-build && cd vpx-build
VPX_ENV=()
case $PLATFORM in
  ios) VPX_TARGET=arm64-darwin-gcc ;; # libvpx's iOS target, which finds the SDK itself
  ios-sim)
    # libvpx has no arm64 Simulator target, so build its plain C code (slow, but only for testing)
    VPX_TARGET=generic-gnu
    VPX_ENV=(env CC=cc CXX=c++ LD=c++ AR=ar "CFLAGS=$FLAGS" "CXXFLAGS=$FLAGS" "LDFLAGS=$TARGET_FLAGS")
    ;;
  android)
    VPX_TARGET=arm64-android-gcc
    VPX_ENV=(env CC="$CC" CXX="$CXX" LD="$CXX" AS="$CC")
    ;;
  sailfish) VPX_ENV=(env CC="$CC" CXX="$CXX" LD="$CXX" AS="$WORK/bin/zig-as" AR="$AR" STRIP=true) ;;
esac
run ${VPX_ENV[@]+"${VPX_ENV[@]}"} "../libvpx-$VPX_VERSION/configure" --prefix="$DEPS" --target=$VPX_TARGET --enable-pic \
  --enable-static --disable-shared --disable-examples --disable-tools --disable-docs --disable-unit-tests
run make -j"$JOBS"
run make install
cd "$WORK"

echo "=== libwebp $WEBP_VERSION ($ARCH)"
fetch "https://storage.googleapis.com/downloads.webmproject.org/releases/webp/libwebp-$WEBP_VERSION.tar.gz" $WEBP_SHA
cd "libwebp-$WEBP_VERSION"
run ./configure --prefix="$DEPS" --host=$HOST --enable-static --disable-shared --enable-libwebpmux \
  --disable-png --disable-jpeg --disable-tiff --disable-gif --disable-gl --disable-sdl --disable-wic \
  CC="$CC" CFLAGS="$FLAGS" LDFLAGS="$TARGET_FLAGS"
run make -j"$JOBS"
run make install
cd "$WORK"

echo "=== FFmpeg $FFMPEG_TAG ($ARCH)"
run git clone --depth 1 -b $FFMPEG_TAG https://github.com/FFmpeg/FFmpeg ffmpeg
cd ffmpeg
CROSS=()
[ "$PLATFORM/$ARCH" = "macos/$(uname -m)" ] || CROSS=(--enable-cross-compile)
# Autodetect is off so nothing from the build machine (e.g. Homebrew) leaks in; PKG_CONFIG_LIBDIR
# likewise limits pkg-config to the libraries built above.
export PKG_CONFIG_LIBDIR=$DEPS/lib/pkgconfig
if [ "$PLATFORM" = android ]; then
  TARGET_OS=android
  SYSTEM=(--enable-jni --enable-mediacodec --ar="$AR" --ranlib="$RANLIB" --nm="$NM" --strip="$STRIP")
elif [ "$PLATFORM" = sailfish ]; then
  # No hardware encoder is reachable through FFmpeg on Sailfish, so video is VP8/VP9 only
  TARGET_OS=linux
  SYSTEM=(--ar="$AR" --ranlib="$RANLIB" --nm="zig nm" --strip=true --enable-neon)
else
  TARGET_OS=darwin
  SYSTEM=(--enable-videotoolbox)
fi
FFMPEG_ARCH=$ARCH
[ "$ARCH" != armv7 ] || FFMPEG_ARCH=arm
run ./configure --prefix="$PREFIX" ${CROSS[@]+"${CROSS[@]}"} --arch="$FFMPEG_ARCH" --target-os=$TARGET_OS \
  --cc="$CC${TARGET_FLAGS:+ $TARGET_FLAGS}" --pkg-config=pkg-config --pkg-config-flags=--static \
  --extra-cflags="-I$DEPS/include" --extra-ldflags="-L$DEPS/lib" \
  --enable-static --disable-shared --enable-pthreads --enable-pic \
  --disable-autodetect --disable-programs --disable-doc --disable-debug \
  "${SYSTEM[@]}" --enable-libmp3lame --enable-libopus --enable-libvpx --enable-libwebp
if [ "$PLATFORM" = sailfish ]; then
  # glibc 2.30 still links sysctl(), but Zig's headers (from newer glibc) have no sys/sysctl.h. Linux
  # counts CPUs with sched_getaffinity anyway.
  sed -i '' 's/^#define HAVE_SYSCTL 1$/#define HAVE_SYSCTL 0/' config.h
fi
run make -j"$JOBS"
run make install

# ffmpeg-sys-next only links FFmpeg's own libraries when given FFMPEG_DIR, so fold the codec
# libraries into libavcodec.a.
LIBS=("$PREFIX/lib/libavcodec.a" "$DEPS"/lib/lib{mp3lame,opus,vpx,webp,webpmux,sharpyuv}.a)
if [ "$PLATFORM" = android ] || [ "$PLATFORM" = sailfish ]; then
  { echo "create $WORK/libavcodec.a"; printf 'addlib %s\n' "${LIBS[@]}"; echo save; echo end; } | "$AR" -M
else
  libtool -static -no_warning_for_no_symbols -o "$WORK/libavcodec.a" "${LIBS[@]}"
fi
mv "$WORK/libavcodec.a" "$PREFIX/lib/libavcodec.a"

# Prove it links using only the installed files, and that every encoder is registered
cat > "$WORK/check.c" <<'C'
#include <libavcodec/avcodec.h>
#include <stdio.h>
int main(void) {
#if defined(__ANDROID__)
#define SYSTEM "mediacodec"
#elif defined(__linux__)
#define SYSTEM ""
#else
#define SYSTEM "videotoolbox"
#endif
  const char *all[] = {"h264_" SYSTEM, "hevc_" SYSTEM, "libvpx", "libvpx-vp9", "libopus", "libmp3lame", "libwebp"};
  /* Linux (Sailfish) has no hardware encoders here */
  const char **names = all;
  unsigned count = sizeof all / sizeof *all;
  if (!*SYSTEM) { names += 2; count -= 2; }
  int missing = 0;
  for (unsigned i = 0; i < count; i++) {
    int ok = avcodec_find_encoder_by_name(names[i]) != NULL;
    printf("  %-18s %s\n", names[i], ok ? "ok" : "MISSING");
    missing += !ok;
  }
  return missing;
}
C
case $PLATFORM in
  android) SYSTEM_LIBS="-static-libstdc++ -lc++abi -lmediandk -landroid -llog -lm" ;;
  sailfish) SYSTEM_LIBS="-lm -lpthread" ;;
  *) SYSTEM_LIBS="-framework VideoToolbox -framework CoreMedia -framework CoreVideo -framework CoreFoundation" ;;
esac
[ "$PLATFORM" != macos ] || SYSTEM_LIBS="$SYSTEM_LIBS -framework CoreServices"
# shellcheck disable=SC2086 # these are several arguments
"$CC" $TARGET_FLAGS -I"$PREFIX/include" "$WORK/check.c" -L"$PREFIX/lib" -lavcodec -lswresample -lavutil -lc++ \
  $SYSTEM_LIBS -o "$WORK/check"
echo "=== Encoders"
if [ "$PLATFORM" != macos ]; then
  cp "$WORK/check" "$PREFIX/check-encoders"
  echo "  linked OK (run $PREFIX/check-encoders with simctl spawn, adb shell, or on a device, to list them)"
elif arch -"$ARCH" /usr/bin/true 2>/dev/null; then
  "$WORK/check"
else
  echo "  linked OK (cannot run $ARCH binaries on this machine)"
fi
echo "Installed to $PREFIX"
