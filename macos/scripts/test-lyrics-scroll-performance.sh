#!/bin/bash
set -euo pipefail
MACOS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOURCES="$MACOS/Sources"
WORK="$(mktemp -d /private/tmp/fusionplay-lyrics-scroll.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/home/Library/Preferences" "$WORK/cache"
xcrun swiftc -O -D FUSIONPLAY_REFLOW_BENCHMARK -D FUSIONPLAY_UI_CHECKS \
  -swift-version 5 -parse-as-library -target arm64-apple-macosx14.0 \
  -module-cache-path "$WORK/cache" -framework SwiftUI -framework AppKit \
  "$SOURCES/LyricsTypography.swift" "$SOURCES/AppTypography.swift" "$SOURCES/AppLanguage.swift" \
  "$SOURCES/LyricsDocument.swift" "$SOURCES/LyricsFollowPosition.swift" "$SOURCES/LyricsStaggerMotion.swift" \
  "$SOURCES/LyricsWordLayout.swift" "$SOURCES/NativeLyricsReflowText.swift" "$SOURCES/LyricsReflowText.swift" \
  "$SOURCES/LyricsViewportAnchor.swift" "$SOURCES/LyricsView.swift" \
  "$MACOS/Tests/LyricsScrollPerformanceSmoke.swift" -o "$WORK/lyrics-scroll"
CFFIXED_USER_HOME="$WORK/home" "$WORK/lyrics-scroll"
