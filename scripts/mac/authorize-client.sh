#!/usr/bin/env bash
# 把一台 Windows 客户端加入某台 Mac 的授权名单。
#
# 用法：
#   ./authorize-client.sh <Mac 主机> <客户端指纹>
#
# 指纹从哪来：客户端界面点「本机指纹」即可看到，也可以运行
# `win-client.exe --print` 得到。
# 授权名单保存在 Mac 上的 ~/.config/win-mac-remote/authorized_clients，每行一个指纹。
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "用法：$0 <主机> <客户端指纹>" >&2
  exit 1
fi

HOST="$1"
FINGERPRINT="$(echo "$2" | tr -d ':[:space:]' | tr 'A-F' 'a-f')"

if [[ ! "$FINGERPRINT" =~ ^[0-9a-f]{64}$ ]]; then
  echo "指纹格式不对：应为 64 个十六进制字符" >&2
  exit 1
fi

echo "==> 在 $HOST 上授权 $FINGERPRINT"
ssh "$HOST" "
  mkdir -p ~/.config/win-mac-remote
  touch ~/.config/win-mac-remote/authorized_clients
  grep -qxF '$FINGERPRINT' ~/.config/win-mac-remote/authorized_clients \
    || echo '$FINGERPRINT' >> ~/.config/win-mac-remote/authorized_clients
  echo '当前授权名单：'
  cat ~/.config/win-mac-remote/authorized_clients
"

echo "==> 重启 agent 使名单生效"
ssh "$HOST" "launchctl kickstart -k gui/\$(id -u)/com.winmacremote.agent"
