#!/usr/bin/env bash
# Builds the disposable AppKit fixture used by the macOS desktop fill lab.
# Usage: build-fixture.sh [output-directory]   (default: target/macos_desktop_lab)
set -euo pipefail

lab_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_dir=$(cd "$lab_dir/../.." && pwd)
out_dir=${1:-"$repo_dir/target/macos_desktop_lab"}
app="$out_dir/AgentenvFixture.app"

rm -rf -- "$app"
mkdir -p "$app/Contents/MacOS"
swiftc -O -o "$app/Contents/MacOS/AgentenvFixture" "$lab_dir/fixture/Fixture.swift"
cat >"$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.agentenv.desktop-fixture</string>
  <key>CFBundleName</key><string>AgentenvFixture</string>
  <key>CFBundleExecutable</key><string>AgentenvFixture</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
PLIST
codesign --force --sign - "$app" >/dev/null 2>&1
printf '%s\n' "$app"
