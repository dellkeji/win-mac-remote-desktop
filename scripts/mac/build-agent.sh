#!/usr/bin/env bash
# 构建 Mac 端：把主进程与采集编码助手放进同一个已签名 App 包。
#
# 为什么必须同一个包：TCC 按"负责进程"判断权限。agent 拉起助手时，助手继承
# 父进程的身份；如果 agent 自己是裸二进制，录屏权限就不成立。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
APP="$ROOT/dist/WinMacRemoteAgent.app"
BUILD="$ROOT/dist/build"
BUNDLE_ID="com.winmacremote.probe"   # 与探针共用，复用已授予的录屏/辅助功能

mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$BUILD"

echo "==> 编译 Objective-C 虚拟显示器封装"
clang -c -fobjc-arc -fmodules -O2 \
  "$ROOT/spikes/virtual-display/VirtualDisplay.m" \
  -o "$BUILD/VirtualDisplay.o"

echo "==> 编译采集编码助手"
swiftc -O -parse-as-library \
  -import-objc-header "$ROOT/spikes/virtual-display/VirtualDisplay.h" \
  "$ROOT/spikes/mac-helper/RemoteAgentHelper.swift" \
  "$BUILD/VirtualDisplay.o" \
  -o "$APP/Contents/MacOS/remote-agent-helper" \
  -framework AppKit -framework ScreenCaptureKit -framework VideoToolbox \
  -framework CoreMedia -framework CoreVideo -framework CoreGraphics

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>WinMacRemoteAgent</string>
  <key>CFBundleExecutable</key><string>remote-agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSScreenCaptureUsageDescription</key><string>把屏幕画面发送给你授权的 Windows 客户端。</string>
</dict>
</plist>
PLIST

echo "==> 编译 agent（release）"
cd "$ROOT"
cargo build --release -p mac-agent
cp "$ROOT/target/release/remote-agent" "$APP/Contents/MacOS/remote-agent"

echo "==> 签名整个包"
codesign --force --deep --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --deep --strict "$APP"

echo "完成：$APP"
