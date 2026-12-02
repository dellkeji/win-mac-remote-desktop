#!/usr/bin/env bash
# 设置、查看或清除 Mac 端远程密码。
#
# 密码文件：$HOME/.config/win-mac-remote/password
# 文件格式：salt_hex:hash_hex
# 哈希算法：
#   hash = SHA-256(salt_hex 的 ASCII 字节 || 密码的 UTF-8 字节)
#   salt 由 `openssl rand -hex 16` 生成，是 32 个十六进制字符；
#   参与哈希的是这 32 个 ASCII 字符本身，不是解码后的 16 字节。
#   crates/mac-agent/src/main.rs 的 PasswordCheck 使用完全相同的定义。
#
# 用法：
#   ./set-password.sh          交互式设置密码（两次输入，至少 8 位）
#   ./set-password.sh --show   查看是否已设置（不显示密码）
#   ./set-password.sh --clear  删除密码，恢复客户端证书白名单模式
set -euo pipefail
umask 077

CONFIG_DIR="${HOME}/.config/win-mac-remote"
PASSWORD_FILE="${CONFIG_DIR}/password"

usage() {
  cat >&2 <<'EOF'
用法：
  set-password.sh          设置密码
  set-password.sh --show   查看是否已设置
  set-password.sh --clear  删除密码
EOF
}

show_status() {
  if [[ -f "$PASSWORD_FILE" ]]; then
    echo "已设置密码：$PASSWORD_FILE"
  else
    echo "未设置密码（当前使用客户端证书白名单）"
  fi
}

clear_password() {
  if [[ -f "$PASSWORD_FILE" ]]; then
    rm -f "$PASSWORD_FILE"
    echo "已删除密码：$PASSWORD_FILE"
    echo "重启 agent 后恢复客户端证书白名单模式。"
  else
    echo "未设置密码，无需删除。"
  fi
}

set_password() {
  local password confirm salt hash

  if ! read -r -s -p "输入新密码（至少 8 位）：" password; then
    echo "读取密码失败" >&2
    exit 1
  fi
  echo
  if ! read -r -s -p "再次输入密码：" confirm; then
    echo "读取密码失败" >&2
    exit 1
  fi
  echo

  if [[ "$password" != "$confirm" ]]; then
    echo "两次输入的密码不一致" >&2
    exit 1
  fi
  if (( ${#password} < 8 )); then
    echo "密码至少需要 8 位" >&2
    exit 1
  fi
  if [[ -z "${password//[[:space:]]/}" ]]; then
    echo "密码不能全是空白字符" >&2
    exit 1
  fi

  salt="$(openssl rand -hex 16)"
  hash="$(printf '%s' "$salt$password" | shasum -a 256 | awk '{print $1}')"
  if [[ ! "$hash" =~ ^[0-9a-f]{64}$ ]]; then
    echo "计算密码哈希失败" >&2
    exit 1
  fi

  mkdir -p "$CONFIG_DIR"
  printf '%s:%s\n' "$salt" "$hash" > "$PASSWORD_FILE"
  chmod 600 "$PASSWORD_FILE"

  echo "已设置密码：$PASSWORD_FILE"
  echo "重启 agent 后生效：launchctl kickstart -k gui/\$(id -u)/com.winmacremote.agent"
}

case "${1:-}" in
  "")
    set_password
    ;;
  --show)
    [[ $# -eq 1 ]] || { usage; exit 1; }
    show_status
    ;;
  --clear)
    [[ $# -eq 1 ]] || { usage; exit 1; }
    clear_password
    ;;
  -h|--help)
    usage
    ;;
  *)
    echo "未知参数：$1" >&2
    usage
    exit 1
    ;;
esac
