#!/usr/bin/env bash
# 构建并签名 60fps 动态测试画面。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
APP="$ROOT/dist/MotionWindow.app"
BUNDLE_ID="com.winmacremote.motion"

echo "==> 编译动态测试画面"
mkdir -p "$APP/Contents/MacOS"
swiftc -O -parse-as-library "$ROOT/spikes/motion-window/MotionWindow.swift" \
  -o "$APP/Contents/MacOS/motion-window" \
  -framework AppKit -framework QuartzCore

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>MotionWindow</string>
  <key>CFBundleExecutable</key><string>motion-window</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST

codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$APP"
echo "完成：$APP"
