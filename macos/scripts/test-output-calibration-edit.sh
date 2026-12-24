#!/bin/bash
set -euo pipefail
source "$(dirname "$0")/env.sh"
CHECK_DIR="$(mktemp -d "$TMPDIR/calibration-edit.XXXXXX")"
trap 'rm -rf -- "$CHECK_DIR"' EXIT
xcrun swiftc -swift-version 5 -parse-as-library -module-cache-path "$CHECK_DIR/modules" \
  "$REPO/macos/Sources/OutputCalibrationEditSession.swift" \
  "$REPO/macos/Tests/OutputCalibrationEditSessionSmoke.swift" -o "$CHECK_DIR/check"
"$CHECK_DIR/check"
