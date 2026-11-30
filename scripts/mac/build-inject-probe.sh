#!/usr/bin/env bash
# 构建并签名键鼠注入探针。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
APP="$ROOT/dist/InjectProbe.app"
BUNDLE_ID="com.winmacremote.probe"   # 与采集探针共用 bundle id，集中授权管理

mkdir -p "$APP/Contents/MacOS"

echo "==> 编译注入探针"
swiftc -O -parse-as-library "$ROOT/spikes/inject-probe/InjectProbe.swift" \
  -o "$APP/Contents/MacOS/inject-probe" \
  -framework AppKit -framework ApplicationServices -framework CoreGraphics

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>InjectProbe</string>
  <key>CFBundleExecutable</key><string>inject-probe</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSAppleEventsUsageDescription</key><string>验证远程键鼠注入。</string>
</dict>
</plist>
PLIST

codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$APP"
echo "完成：$APP"
