#!/usr/bin/env bash
# Use the same XcodeGen binary and bundled settings presets for checks and release builds.
set -euo pipefail
version=2.49.1
sha256=85a9fc411a8d0c1679093b9cd56f6cc4d6b360758eb8a0819cc730e10730f63b
cd "$RUNNER_TEMP"
curl -fsSL --retry 3 -o xcodegen.zip \
  "https://github.com/yonaskolb/XcodeGen/releases/download/$version/xcodegen.zip"
echo "$sha256  xcodegen.zip" | shasum -a 256 -c -
unzip -q xcodegen.zip
"$RUNNER_TEMP/xcodegen/bin/xcodegen" --version
echo "$RUNNER_TEMP/xcodegen/bin" >> "$GITHUB_PATH"
