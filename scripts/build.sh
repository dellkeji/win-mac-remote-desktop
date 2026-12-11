#!/usr/bin/env bash
# 统一构建入口：检查、测试、客户端（普通 / 静态单文件）、Mac 端、分发打包。
#
# 用法（Windows 用 Git Bash；macOS 直接跑）：
#   bash scripts/build.sh all        # clippy + 测试 + 客户端 + 静态单文件版
#   bash scripts/build.sh client     # 只编客户端（依赖 VC++ 运行库）
#   bash scripts/build.sh static     # 只编单文件客户端（分发用，无运行库依赖）
#   bash scripts/build.sh test       # 全量测试
#   bash scripts/build.sh clippy     # clippy -D warnings
#   bash scripts/build.sh mac        # 仅 macOS：构建并签名 Mac 端 App
#   bash scripts/build.sh package    # 收集 exe + Mac App 到 dist-share/，并尽量打 zip
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"
# rustup 默认只把 cargo 放进 ~/.cargo/bin，登录终端和 SSH 的 PATH 通常没有它。
export PATH="$HOME/.cargo/bin:$PATH"
STATIC_DIR="$ROOT/target-static"

fail() {
  echo "错误：$*" >&2
  exit 1
}

need_cargo() {
  command -v cargo >/dev/null 2>&1 \
    || fail "找不到 cargo。请安装 rustup（cargo 会放在 ~/.cargo/bin）。"
}

cmd_clippy() {
  need_cargo
  echo "==> clippy -D warnings"
  cargo clippy --workspace --all-targets -- -D warnings
}

cmd_test() {
  need_cargo
  echo "==> cargo test --workspace"
  cargo test --workspace
}

cmd_client() {
  need_cargo
  echo "==> 客户端（release）"
  cargo build --release -p win-client
  echo "产物：target/release/win-client.exe"
}

cmd_static() {
  need_cargo
  echo "==> 客户端（静态 CRT 单文件）"
  RUSTFLAGS="-C target-feature=+crt-static" \
    CARGO_TARGET_DIR="$STATIC_DIR" \
    cargo build --release -p win-client
  echo "产物：target-static/release/win-client.exe"
}

cmd_mac() {
  [[ "$(uname -s)" == Darwin ]] \
    || fail "Mac 端只能在 macOS 上构建（需要 Xcode 与签名证书）。可在 Mac 上运行本脚本。"
  echo "==> Mac 端（构建 + 签名）"
  bash "$ROOT/scripts/mac/build-agent.sh"
}

# 收集可分发文件：单文件 exe + Mac 安装包 + 简短说明。
cmd_package() {
  local out="$ROOT/dist-share"
  local exe="$STATIC_DIR/release/win-client.exe"
  if [[ ! -f "$exe" ]]; then
    cmd_static
  elif [[ -n "$(find "$ROOT/crates" "$ROOT/Cargo.toml" "$ROOT/Cargo.lock" \
      -type f -newer "$exe" -print -quit 2>/dev/null)" ]]; then
    echo "==> 源码比现有 exe 新，先重新构建静态版"
    cmd_static
  else
    echo "==> 复用现有静态版 exe（没有更新的源码）"
  fi
  rm -rf "$out"
  mkdir -p "$out"
  cp "$STATIC_DIR/release/win-client.exe" "$out/"
  if [[ -d "$ROOT/dist/WinMacRemoteAgent.app" ]]; then
    cp -R "$ROOT/dist/WinMacRemoteAgent.app" "$out/"
  else
    echo "警告：dist/WinMacRemoteAgent.app 不存在；对方将无法初始化/更新 Mac 端" >&2
  fi
  cat > "$out/使用说明.txt" <<'TXT'
Win → Mac 远程桌面 使用说明

1. 双击 win-client.exe。
2. 点「+ 添加」，填名称、Mac 的地址（例如 192.168.1.10:40443）、
   Mac 的用户名和登录密码，勾选「记住用户名和密码」，确定。
3. 双击设备连接；首次连接会记住该 Mac 的证书指纹。
4. 连上后：
   - 顶部「📁 文件」打开文件面板（浏览/下载/上传，拖拽文件到面板即可上传）。
   - Windows 键 Ctrl = Mac 的 Command，复制粘贴就是 Ctrl+C / Ctrl+V。
   - Win 键 = Mac 的 Control。
   - 本地快捷键：Ctrl+Alt+Q 断开，Ctrl+Alt+S 统计信息，Ctrl+Alt+1..9 切换显示器。
5. 如果 Mac 端需要安装或升级：把 WinMacRemoteAgent.app 与本文件放在同一目录，
   连上后点顶部「更新 Mac 端」；新机器可用「初始化这台 Mac（SSH）」。

注意：本目录的 exe 未签名，Windows 首次运行会提示「已保护你的电脑」，
点「更多信息 → 仍要运行」。不要把地址簿文件（hosts.json）发给别人，里面有明文密码。
TXT
  echo "已收集：$out"
  if command -v python >/dev/null 2>&1; then
    rm -f "$ROOT/dist-share.zip"
    # 在目标目录内打包，zip 根目录就是文件本身，解压不会多一层文件夹。
    if (cd "$out" && python -m zipfile -c "$ROOT/dist-share.zip" *) >/dev/null 2>&1; then
      echo "已打包：dist-share.zip"
    else
      echo "警告：打 zip 失败，直接拷 dist-share/ 即可" >&2
    fi
  else
    echo "提示：没找到 python，未打 zip；直接拷 dist-share/ 即可"
  fi
}

cmd_all() {
  cmd_clippy
  cmd_test
  if [[ "$(uname -s)" == Darwin ]]; then
    cmd_mac
  else
    cmd_client
    cmd_static
  fi
  echo
  echo "完成。分发用 target-static/release/win-client.exe"
}

usage() {
  awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"
}

command="${1:-help}"
case "$command" in
  all) cmd_all ;;
  client) cmd_client ;;
  static) cmd_static ;;
  test) cmd_test ;;
  clippy) cmd_clippy ;;
  mac) cmd_mac ;;
  package) cmd_package ;;
  help | -h | --help) usage ;;
  *) usage; fail "未知命令：$command" ;;
esac
