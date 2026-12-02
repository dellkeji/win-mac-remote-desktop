#!/usr/bin/env bash
# 一键安装：构建签名 → 选择认证方式 → 安装并启动 LaunchAgent。
#
# 这是需要在 Mac 上执行的**唯一一步**。之后所有连接都从 Windows 客户端完成，
# 不再需要碰 Mac。
#
# 为什么不能在客户端里做：客户端连接之前必须有 agent 在监听，
# 而构建签名需要本机钥匙串授权、且要读写本机文件，只能在本机执行。
#
# 用法：
#   ./install.sh                 构建并安装（认证方式默认用系统账户密码）
#   ./install.sh --no-build      跳过构建，直接安装现有 App
#   AUTH=password ./install.sh   改用独立远程账号（需再运行 set-password.sh 设置）
#   AUTH=allowlist ./install.sh  改用客户端证书白名单
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
CONFIG_DIR="$HOME/.config/win-mac-remote"
AUTH_FILE="$CONFIG_DIR/auth"
SKIP_BUILD=false
case "${1:-}" in
  --no-build) SKIP_BUILD=true ;;
  "" | --rebuild) ;;
  *) echo "未知参数：$1" >&2; exit 1 ;;
esac

fail() {
  echo "错误：$*" >&2
  exit 1
}

[[ "$(uname -s)" == Darwin ]] || fail "本脚本只能在 macOS 上运行"

echo "==> 1/4 构建并签名"
if [[ "$SKIP_BUILD" == true ]]; then
  codesign --verify --deep --strict "$ROOT/dist/WinMacRemoteAgent.app" \
    || fail "已安装的 App 签名无效；去掉 --no-build 重新构建"
  echo "按要求跳过构建"
else
  # 默认总是重建：源码更新后跳过构建会让人以为已经升级，实际仍是旧二进制。
  bash "$ROOT/scripts/mac/build-agent.sh"
fi

echo "==> 2/4 配置认证方式"
mkdir -p "$CONFIG_DIR"
chmod 700 "$CONFIG_DIR" 2>/dev/null || true
requested="${AUTH:-}"
if [[ -n "$requested" ]]; then
  case "$requested" in
    account|password|allowlist) ;;
    *) fail "AUTH 只能是 account、password 或 allowlist" ;;
  esac
  if [[ "$requested" == "allowlist" ]]; then
    rm -f "$AUTH_FILE"
  else
    printf '%s\n' "$requested" > "$AUTH_FILE"
    chmod 600 "$AUTH_FILE"
  fi
  echo "认证方式已设为：$requested"
elif [[ -f "$AUTH_FILE" ]] || [[ -f "$CONFIG_DIR/password" ]]; then
  echo "沿用已配置的认证方式（$(bash "$ROOT/scripts/mac/set-password.sh" --show | head -1)）"
else
  # 首次安装：默认用 macOS 账户密码，客户端登录时填本机用户名和登录密码。
  printf 'account\n' > "$AUTH_FILE"
  chmod 600 "$AUTH_FILE"
  echo "首次安装：已默认使用「macOS 账户密码」认证"
  echo "  客户端登录时填这台 Mac 的用户名（$(id -un)）和登录密码即可。"
  echo "  想改用独立远程账号：AUTH=password ./install.sh 后再运行 set-password.sh"
  echo "  想改用客户端指纹白名单：AUTH=allowlist ./install.sh"
fi

echo "==> 3/4 安装并启动服务（登录自启 + 崩溃恢复）"
bash "$ROOT/scripts/mac/start-agent.sh" \
  --port "${PORT:-40443}" \
  --virtual-display "${VIRTUAL_DISPLAY:-always}" \
  --width "${WIDTH:-1920}" \
  --height "${HEIGHT:-1080}"

echo "==> 4/4 状态"
bash "$ROOT/scripts/mac/start-agent.sh" --status || true

cat <<EOF

安装完成。接下来：
  - 如果这是全新的 Mac，第一次仍需要在本机（或系统屏幕共享）里批准一次
    “屏幕与系统音频录制”和“辅助功能”权限，否则客户端看不到画面、键鼠无效。
  - 之后在 Windows 客户端里「＋ 添加」，填地址 <这台 Mac 的 IP>:${PORT:-40443}，
    用户名 $(id -un)，密码为登录密码，双击连接即可。

日志：~/Library/Logs/remote-agent/agent.log
EOF
