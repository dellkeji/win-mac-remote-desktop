#!/usr/bin/env bash
# 从构建机安装 / 升级 Mac 端 agent。通过 SSH 完成，不需要 MDM。
#
# 用法：
#   ./deploy.sh --role headless mac-mini-1 mac-studio-2
#   ./deploy.sh --role desk macbook-a
#
# 角色：
#   headless  无头机：关闭睡眠，保证随时可连
#   desk      办公机：不改用户电源设置
#
# 前提：
#   - 目标 Mac 已开启"远程登录"（系统设置 → 通用 → 共享）
#   - 构建机上已有签名身份（见 create-signing-identity.sh）
#   - 目标目录 ~/Applications 可写（每用户安装，不需要 root）
#
# 升级说明：用同一个 bundle id 与签名证书覆盖安装，TCC 授权可保留；
# 若系统重装了 agent 的路径或 bundle，会需要重新授权，见设计文档"人工操作手册"。
set -euo pipefail

BUNDLE_ID="com.winmacremote.agent"
APP_NAME="RemoteAgent.app"
IDENTITY="${CODESIGN_IDENTITY:-WinMacRemote Self-Signed}"
BUILD_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
ROLE="headless"
HOSTS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --role) ROLE="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) HOSTS+=("$1"); shift ;;
  esac
done

if [[ ${#HOSTS[@]} -eq 0 ]]; then
  echo "至少指定一台主机，例如：$0 --role headless mac-mini-1" >&2
  exit 1
fi

echo "==> 构建 release 版 agent"
cd "$BUILD_DIR"
cargo build --release -p mac-agent

echo "==> 打包 $APP_NAME"
STAGE="$BUILD_DIR/dist"
mkdir -p "$STAGE/$APP_NAME/Contents/MacOS"
cp "$BUILD_DIR/target/release/remote-agent" "$STAGE/$APP_NAME/Contents/MacOS/remote-agent"

cat > "$STAGE/$APP_NAME/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>RemoteAgent</string>
  <key>CFBundleExecutable</key><string>remote-agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>用于把 Mac 屏幕画面发送给你授权的 Windows 客户端。</string>
</dict>
</plist>
PLIST

echo "==> 签名（$IDENTITY）"
codesign --force --deep --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$STAGE/$APP_NAME"
codesign --verify --deep --strict "$STAGE/$APP_NAME"

for host in "${HOSTS[@]}"; do
  echo "==> 部署到 $host"
  REMOTE_HOME="$(ssh "$host" 'echo $HOME')"
  ssh "$host" 'mkdir -p ~/Applications ~/Library/LaunchAgents ~/Library/Logs/remote-agent'
  scp -q -r "$STAGE/$APP_NAME" "$host:~/Applications/"

  ssh "$host" "cat > ~/Library/LaunchAgents/$BUNDLE_ID.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$BUNDLE_ID</string>
  <key>ProgramArguments</key>
  <array><string>$REMOTE_HOME/Applications/$APP_NAME/Contents/MacOS/remote-agent</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$REMOTE_HOME/Library/Logs/remote-agent/stdout.log</string>
  <key>StandardErrorPath</key><string>$REMOTE_HOME/Library/Logs/remote-agent/stderr.log</string>
</dict>
</plist>
PLIST

  ssh "$host" "launchctl bootout gui/\$(id -u) ~/Library/LaunchAgents/$BUNDLE_ID.plist 2>/dev/null || true"
  ssh "$host" "launchctl bootstrap gui/\$(id -u) ~/Library/LaunchAgents/$BUNDLE_ID.plist"

  if [[ "$ROLE" == "headless" ]]; then
    echo "==> $host：无头机，关闭睡眠（需要 sudo）"
    ssh -t "$host" 'sudo pmset -a sleep 0 displaysleep 0 disksleep 0'
  fi
done

echo
echo "部署完成。还需人工在每台 Mac 的\"系统设置 → 隐私与安全性\"里授予："
echo "  - 屏幕与系统音频录制"
echo "  - 辅助功能"
echo "首次授权可用系统自带\"屏幕共享\"远程操作，详见设计文档第 9 节。"
