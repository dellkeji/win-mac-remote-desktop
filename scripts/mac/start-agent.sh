#!/usr/bin/env bash
# 安装并启动 Mac 端 agent（LaunchAgent，只监听内网，不做开机自启以免误连）。
#
# 用法：
#   ./start-agent.sh [--port 40443] [--stop]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
LABEL="com.winmacremote.agent"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOG_DIR="$HOME/Library/Logs/remote-agent"
AGENT_APP="$ROOT/dist/WinMacRemoteAgent.app"
AGENT="$AGENT_APP/Contents/MacOS/remote-agent"
HELPER="$AGENT_APP/Contents/MacOS/remote-agent-helper"
PORT="${PORT:-40443}"

if [[ "${1:-}" == "--stop" ]]; then
  launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
  rm -f "$PLIST"
  echo "已停止 agent"
  exit 0
fi

mkdir -p "$LOG_DIR"

cat > "$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$AGENT</string>
    <string>--helper</string>
    <string>$HELPER</string>
    <string>--port</string>
    <string>$PORT</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$LOG_DIR/agent.log</string>
  <key>StandardErrorPath</key><string>$LOG_DIR/agent.log</string>
</dict>
</plist>
PLIST

launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"
sleep 2
echo "已启动，日志：$LOG_DIR/agent.log"
tail -20 "$LOG_DIR/agent.log"
