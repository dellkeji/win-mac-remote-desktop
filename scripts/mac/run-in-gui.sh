#!/usr/bin/env bash
# 在用户 GUI 会话里运行一个可执行文件，并把 stdout/stderr 收回来。
#
# 为什么需要：SSH 会话属于后台会话，拿不到 WindowServer，ScreenCaptureKit
# 与截屏都会失败；只有 gui/<uid> 域下的 LaunchAgent 才有显示访问权限。
#
# 用法：
#   ./run-in-gui.sh --label captureprobe --log /tmp/probe.log --wait 12 -- \
#       ~/win-mac-remote/dist/CaptureProbe.app/Contents/MacOS/capture-probe --dump
set -euo pipefail

LABEL=""
LOG=""
WAIT=10
while [[ $# -gt 0 ]]; do
  case "$1" in
    --label) LABEL="$2"; shift 2 ;;
    --log) LOG="$2"; shift 2 ;;
    --wait) WAIT="$2"; shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done

if [[ -z "$LABEL" || -z "$LOG" || $# -lt 1 ]]; then
  echo "用法：$0 --label <名字> --log <日志路径> [--wait 秒数] -- <可执行文件> [参数...]" >&2
  exit 2
fi

UID_NUM="$(id -u)"
PLIST="$HOME/Library/LaunchAgents/local.$LABEL.plist"
mkdir -p "$HOME/Library/LaunchAgents" "$(dirname "$LOG")"

{
  echo '<?xml version="1.0" encoding="UTF-8"?>'
  echo '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
  echo '<plist version="1.0"><dict>'
  echo "  <key>Label</key><string>local.$LABEL</string>"
  echo '  <key>ProgramArguments</key><array>'
  for argument in "$@"; do
    echo "    <string>$argument</string>"
  done
  echo '  </array>'
  echo '  <key>RunAtLoad</key><true/>'
  echo "  <key>StandardOutPath</key><string>$LOG</string>"
  echo "  <key>StandardErrorPath</key><string>$LOG</string>"
  echo '</dict></plist>'
} > "$PLIST"

launchctl bootout "gui/$UID_NUM" "$PLIST" 2>/dev/null || true
launchctl bootstrap "gui/$UID_NUM" "$PLIST"
sleep "$WAIT"
launchctl bootout "gui/$UID_NUM" "$PLIST" 2>/dev/null || true
rm -f "$PLIST"

cat "$LOG"
