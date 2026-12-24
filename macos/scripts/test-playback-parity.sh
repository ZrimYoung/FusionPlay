#!/bin/bash
set -euo pipefail
source "$(dirname "$0")/env.sh"
WORK="$(mktemp -d /tmp/fusionplay-playback-parity-check.XXXXXX)"
CHECK="$WORK/PlaybackParityCheck.app"
mkdir -p "$CHECK/Contents/MacOS" "$CHECK/Contents/Frameworks" "$CHECK/Contents/Resources" "$WORK/home/Library/Preferences"
cp -R "$REPO/macos/Sources" "$WORK/Sources"
cp -R "$PROJECT/build/bindings" "$WORK/bindings"
cp "$PROJECT/artifacts/FusionPlay Mac.app/Contents/Frameworks/libfusionplay_host.dylib" "$CHECK/Contents/Frameworks/"
cp "$REPO/macos/Info.plist" "$CHECK/Contents/Info.plist"
cp -R "$REPO/macos/Resources/"*.lproj "$CHECK/Contents/Resources/"
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier tech.zrim.fusionplay.playback-parity-check' "$CHECK/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleExecutable PlaybackParityCheck' "$CHECK/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :LSUIElement true' "$CHECK/Contents/Info.plist"
GENERATED="$WORK/bindings"
xcrun swiftc -D FUSIONPLAY_UI_CHECKS -swift-version 5 -parse-as-library -target arm64-apple-macosx14.0 \
  -module-cache-path "$PROJECT/cache/swift" -I "$GENERATED" -Xcc "-fmodule-map-file=$GENERATED/FusionPlayBridgeFFI.modulemap" \
  -L "$CHECK/Contents/Frameworks" -lfusionplay_host -Xlinker -rpath -Xlinker '@executable_path/../Frameworks' \
  -framework SwiftUI -framework AppKit -framework MediaPlayer -framework CoreImage \
  "$GENERATED/FusionPlayBridge.swift" "$WORK"/Sources/*.swift "$REPO/macos/Tests/PlaybackParitySmoke.swift" \
  -o "$CHECK/Contents/MacOS/PlaybackParityCheck"
codesign --force --sign - "$CHECK/Contents/Frameworks/libfusionplay_host.dylib"
codesign --force --sign - "$CHECK"
codesign --verify --deep --strict "$CHECK"
CFFIXED_USER_HOME="$WORK/home" "$CHECK/Contents/MacOS/PlaybackParityCheck" "$WORK/receiver"
