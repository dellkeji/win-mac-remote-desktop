#!/usr/bin/env bash
# 构建并签名探针 App。签名身份来自 create-signing-identity.sh。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
APP="$ROOT/dist/CaptureProbe.app"
BUNDLE_ID="com.winmacremote.probe"

echo "==> 编译 Swift 探针"
mkdir -p "$APP/Contents/MacOS"
swiftc -O -parse-as-library "$ROOT/spikes/capture-probe/CaptureProbe.swift" \
  -o "$APP/Contents/MacOS/capture-probe" \
  -framework ScreenCaptureKit \
  -framework CoreMedia \
  -framework CoreVideo \
  -framework CoreImage \
  -framework AppKit \
  -framework QuartzCore

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>CaptureProbe</string>
  <key>CFBundleExecutable</key><string>capture-probe</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSScreenCaptureUsageDescription</key>
  <string>验证远程桌面采集管线用，只在测试时抓取本机画面。</string>
</dict>
</plist>
PLIST

echo "==> 签名"
codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --strict "$APP"

echo "==> 指定要求（TCC 用它识别本 App）"
codesign -dr - "$APP" 2>&1 | sed 's/^designated => //'
