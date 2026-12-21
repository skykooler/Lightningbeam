#!/bin/bash
# The Xcode project's build phase: put the app that scripts/build-ios.sh builds into Xcode's bundle,
# which Xcode then signs. Set PREBUILT_APP to use a bundle that's already built, such as one from
# another account on the same Mac.
set -euo pipefail

APP=${PREBUILT_APP:-}
if [ -z "$APP" ]; then
  # Xcode doesn't read shell profiles
  export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
  ROOT=$(cd "$SRCROOT/../.." && pwd)
  PROFILE=debug ARGS=()
  if [ "$CONFIGURATION" = Release ]; then PROFILE=release; ARGS=(--release); fi
  "$ROOT/scripts/build-ios.sh" device ${ARGS[@]+"${ARGS[@]}"}
  cd "$ROOT/lightningbeam-ui"
  APP=${CARGO_TARGET_DIR:-target}/aarch64-apple-ios/$PROFILE/Lightningbeam.app
fi
[ -x "$APP/$EXECUTABLE_NAME" ] || { echo "error: no app at $APP" >&2; exit 1; }

BUNDLE=$TARGET_BUILD_DIR/$WRAPPER_NAME
rsync -a --delete --exclude /Info.plist --exclude /_CodeSignature --exclude /embedded.mobileprovision "$APP/" "$BUNDLE/"
# The app's own Info.plist is the one that counts, so that changes to it arrive with the app even when
# this project is a copy. Xcode's adds only what Xcode knows (SDK and build keys); the bundle ID is
# the one Xcode signs with.
PLIST=$TARGET_BUILD_DIR/$INFOPLIST_PATH
MERGED=$(mktemp)
cp "$APP/Info.plist" "$MERGED"
/usr/libexec/PlistBuddy -c "Merge \"$PLIST\"" "$MERGED" >/dev/null 2>&1 || true # skips keys the app has
plutil -replace CFBundleIdentifier -string "$PRODUCT_BUNDLE_IDENTIFIER" "$MERGED"
plutil -convert binary1 "$MERGED"
mv "$MERGED" "$PLIST"
