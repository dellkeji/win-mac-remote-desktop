#!/usr/bin/env bash
# 构建虚拟显示器探针（Objective-C 私有 API + Swift 主程序）。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
APP="$ROOT/dist/VirtualDisplayProbe.app"
BUILD="$ROOT/dist/build"
BUNDLE_ID="com.winmacremote.probe"   # 与采集探针共用 bundle id，复用已授予的录屏权限

mkdir -p "$APP/Contents/MacOS" "$BUILD"

echo "==> 编译 Objective-C 私有 API 封装"
clang -c -fobjc-arc -fmodules -O2 \
  "$ROOT/spikes/virtual-display/VirtualDisplay.m" \
  -o "$BUILD/VirtualDisplay.o"

echo "==> 编译 Swift 探针"
swiftc -O -parse-as-library \
  -import-objc-header "$ROOT/spikes/virtual-display/VirtualDisplay.h" \
  "$ROOT/spikes/virtual-display/VirtualDisplayProbe.swift" \
  "$BUILD/VirtualDisplay.o" \
  -o "$APP/Contents/MacOS/vd-probe" \
  -framework AppKit -framework ScreenCaptureKit -framework CoreGraphics

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>VirtualDisplayProbe</string>
  <key>CFBundleExecutable</key><string>vd-probe</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
  <key>NSScreenCaptureUsageDescription</key><string>验证虚拟显示器能否被采集。</string>
</dict>
</plist>
PLIST

codesign --force --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$APP"
echo "完成：$APP"
