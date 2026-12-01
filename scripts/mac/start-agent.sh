#!/usr/bin/env bash
# 安装并启动 Mac 端 agent（LaunchAgent：用户登录后自启，崩溃后自动恢复）。
# 无头 Mac 仍需已登录的图形会话，不提供登录前的服务。
#
# 用法（CLI 覆盖同名环境变量）：
#   ./start-agent.sh [--port 40443] [--width 1920] [--height 1080] \
#     [--virtual-display auto|always|off] [--stop|--status]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
LABEL="com.winmacremote.agent"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOG_DIR="$HOME/Library/Logs/remote-agent"
AGENT_APP="$ROOT/dist/WinMacRemoteAgent.app"
AGENT="$AGENT_APP/Contents/MacOS/remote-agent"
HELPER="$AGENT_APP/Contents/MacOS/remote-agent-helper"
PORT="${PORT:-40443}"
WIDTH="${WIDTH:-1920}"
HEIGHT="${HEIGHT:-1080}"
VIRTUAL_DISPLAY="${VIRTUAL_DISPLAY:-auto}"
STOP=false
STATUS=false

fail() {
  echo "错误：$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --port|--width|--height|--virtual-display)
      [[ $# -ge 2 && "${2:-}" != --* ]] || fail "$1 缺少参数值"
      case "$1" in
        --port) PORT="$2" ;;
        --width) WIDTH="$2" ;;
        --height) HEIGHT="$2" ;;
        --virtual-display) VIRTUAL_DISPLAY="$2" ;;
      esac
      shift 2
      ;;
    --stop)
      STOP=true
      shift
      ;;
    --status)
      STATUS=true
      shift
      ;;
    *) fail "未知参数：$1" ;;
  esac
done

if [[ "$STATUS" == true ]]; then
  [[ "$STOP" == false ]] || fail "--status 与 --stop 不能同时使用"
  # 只读诊断：不创建目录、不写 plist、不启动/停止服务，也不要求启动参数有效。
  STATUS_RESULT=0
  echo "App：$AGENT_APP"
  if codesign --verify --deep --strict "$AGENT_APP"; then
    echo "App 签名验证通过"
  else
    echo "App 不存在或签名无效" >&2
    STATUS_RESULT=1
  fi
  if ! launchctl print "gui/$(id -u)/$LABEL"; then
    echo "当前 GUI 会话未加载此 LaunchAgent" >&2
    STATUS_RESULT=1
  fi
  exit "$STATUS_RESULT"
fi

validate_number() {
  local name="$1" value="$2" minimum="$3" maximum="$4"
  [[ "$value" =~ ^[0-9]+$ && ${#value} -le 5 ]] \
    || fail "$name 必须是 $minimum..$maximum 的十进制整数"
  value=$((10#$value))
  (( value >= minimum && value <= maximum )) \
    || fail "$name 必须在 $minimum..$maximum 范围内"
  printf -v "$name" '%d' "$value"
}

validate_number PORT "$PORT" 1 65535
validate_number WIDTH "$WIDTH" 320 8192
validate_number HEIGHT "$HEIGHT" 320 8192
(( WIDTH % 2 == 0 && HEIGHT % 2 == 0 )) || fail "WIDTH 和 HEIGHT 必须是偶数"
case "$VIRTUAL_DISPLAY" in
  auto|always|off) ;;
  *) fail "VIRTUAL_DISPLAY 必须是 auto、always 或 off" ;;
esac

if [[ "$STOP" == true ]]; then
  launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
  rm -f "$PLIST"
  echo "已停止 agent，并移除当前服务的登录自启配置"
  exit 0
fi

[[ -x "$AGENT" ]] || fail "agent 不存在或不可执行：$AGENT（请先运行 build-agent.sh）"
[[ -x "$HELPER" ]] || fail "helper 不存在或不可执行：$HELPER（请先运行 build-agent.sh）"
# 在写 plist 或 bootout 之前验签，坏包不能导致当前可用服务被停止。
codesign --verify --deep --strict "$AGENT_APP" \
  || fail "App 签名无效；未修改配置或重启服务，请先运行 build-agent.sh 修复：$AGENT_APP"

xml_escape() {
  local value="$1"
  value="${value//&/\&amp;}"
  value="${value//</\&lt;}"
  value="${value//>/\&gt;}"
  value="${value//\"/\&quot;}"
  value="${value//\'/\&apos;}"
  printf '%s' "$value"
}

AGENT_XML="$(xml_escape "$AGENT")"
HELPER_XML="$(xml_escape "$HELPER")"
LOG_XML="$(xml_escape "$LOG_DIR/agent.log")"

PLIST_CONTENT="$(cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$AGENT_XML</string>
    <string>--helper</string>
    <string>$HELPER_XML</string>
    <string>--port</string>
    <string>$PORT</string>
    <string>--width</string>
    <string>$WIDTH</string>
    <string>--height</string>
    <string>$HEIGHT</string>
    <string>--virtual-display</string>
    <string>$VIRTUAL_DISPLAY</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>$LOG_XML</string>
  <key>StandardErrorPath</key><string>$LOG_XML</string>
</dict>
</plist>
PLIST
)"

# 先校验内存中的 XML，失败时不覆盖已有 plist，也不停止当前服务。
printf '%s\n' "$PLIST_CONTENT" | plutil -lint -
mkdir -p "$HOME/Library/LaunchAgents" "$LOG_DIR"
printf '%s\n' "$PLIST_CONTENT" > "$PLIST"

launchctl bootout "gui/$(id -u)" "$PLIST" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"
echo "已安装登录自启 + 崩溃恢复，日志：$LOG_DIR/agent.log"
launchctl print "gui/$(id -u)/$LABEL" || true
