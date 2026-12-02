#!/usr/bin/env bash
# 设置、查看或清除 Mac 端的远程登录账号（用户名 + 密码）。
#
# 账号文件：$HOME/.config/win-mac-remote/password
# 文件格式：username:salt_hex:hash_hex
# 哈希算法：
#   hash = SHA-256(salt_hex 的 ASCII 字节 || 密码的 UTF-8 字节)
#   salt 由 `openssl rand -hex 16` 生成，是 32 个十六进制字符；
#   参与哈希的是这 32 个 ASCII 字符本身，不是解码后的 16 字节。
#   crates/mac-agent/src/main.rs 的 PasswordCheck 使用完全相同的定义。
#   旧格式（只有 salt:hash）仍然兼容，此时不校验用户名。
#
# 这是客户端连接用的独立账号，**不是** macOS 系统登录密码。
#
# 用法：
#   ./set-password.sh               设置一个独立的远程账号（推荐，与系统密码隔离）
#   ./set-password.sh --use-account 直接用 macOS 账户密码登录（不保存密码）
#   ./set-password.sh --show        查看当前认证方式
#   ./set-password.sh --clear       删除配置，恢复客户端证书白名单模式
set -euo pipefail
umask 077

CONFIG_DIR="${HOME}/.config/win-mac-remote"
PASSWORD_FILE="${CONFIG_DIR}/password"
AUTH_FILE="${CONFIG_DIR}/auth"

usage() {
  cat >&2 <<'EOF'
用法：
  set-password.sh          设置用户名和密码
  set-password.sh --show   查看是否已设置
  set-password.sh --clear  删除账号
EOF
}

show_status() {
  local mode=""
  [[ -f "$AUTH_FILE" ]] && mode="$(tr -d '[:space:]' < "$AUTH_FILE")"
  case "$mode" in
    account)
      echo "认证方式：macOS 账户密码（登录时填系统用户名和密码）"
      ;;
    password)
      echo "认证方式：独立远程账号"
      ;;
    "")
      if [[ -f "$AUTH_FILE" ]]; then :; fi
      ;;
  esac
  if [[ -f "$PASSWORD_FILE" ]]; then
    local user
    user="$(cut -d: -f1 "$PASSWORD_FILE")"
    if [[ "$(awk -F: '{print NF}' "$PASSWORD_FILE")" == "3" ]]; then
      echo "已设置远程账号：$user（$PASSWORD_FILE）"
    else
      echo "已设置密码（旧格式，不校验用户名）：$PASSWORD_FILE"
    fi
  elif [[ "$mode" != "account" ]]; then
    echo "未设置账号（客户端证书白名单模式）"
  fi
}

use_account() {
  mkdir -p "$CONFIG_DIR"
  printf 'account\n' > "$AUTH_FILE"
  chmod 600 "$AUTH_FILE"
  cat <<'EOF'
已切换为「macOS 账户密码」认证：
  客户端登录时填这台 Mac 的用户名和登录密码。
  密码不保存到磁盘，每次连接时通过加密通道送到 agent，用系统认证栈校验。

注意：
  - 这是系统账户凭据，价值高于独立密码；输错会走系统自身的失败处理。
  - 仍然需要在 Mac 上首次批准录屏和辅助功能权限，这一步无法远程代劳。
EOF
  echo "重启 agent 后生效：launchctl kickstart -k gui/\$(id -u)/com.winmacremote.agent"
}

clear_password() {
  rm -f "$AUTH_FILE"
  if [[ -f "$PASSWORD_FILE" ]]; then
    rm -f "$PASSWORD_FILE"
    echo "已删除远程账号：$PASSWORD_FILE"
    echo "重启 agent 后恢复客户端证书白名单模式。"
  else
    echo "未设置账号，无需删除。"
  fi
}

set_password() {
  local user default_user password confirm salt hash

  default_user="$(id -un)"
  if ! read -r -p "用户名（直接回车使用 $default_user）：" user; then
    echo "读取用户名失败" >&2
    exit 1
  fi
  [[ -n "$user" ]] || user="$default_user"
  if [[ "$user" == *:* ]]; then
    echo "用户名不能包含冒号" >&2
    exit 1
  fi

  if ! read -r -s -p "输入密码（至少 8 位）：" password; then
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
  printf '%s:%s:%s\n' "$user" "$salt" "$hash" > "$PASSWORD_FILE"
  chmod 600 "$PASSWORD_FILE"
  printf 'password\n' > "$AUTH_FILE"
  chmod 600 "$AUTH_FILE"

  echo "已设置远程账号：$user"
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
  --use-account)
    [[ $# -eq 1 ]] || { usage; exit 1; }
    use_account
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
