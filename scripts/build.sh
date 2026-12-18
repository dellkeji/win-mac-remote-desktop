#!/usr/bin/env bash
# 统一构建入口：检查、测试、客户端（普通 / 静态单文件）、Mac 端、分发打包。
#
# 用法（Windows 用 Git Bash；macOS 直接跑）：
#   bash scripts/build.sh all        # clippy + 测试 + 客户端 + 静态单文件版
#   bash scripts/build.sh client     # 只编客户端（依赖 VC++ 运行库）
#   bash scripts/build.sh static     # 只编单文件客户端（分发用，无运行库依赖）
#   bash scripts/build.sh test       # 全量测试
#   bash scripts/build.sh clippy     # clippy -D warnings
#   bash scripts/build.sh mac        # 仅 macOS：在本机构建并签名 Mac 端 App
#   bash scripts/build.sh mac-remote <user@主机>   # 从 Windows 远程同步源码、构建、取回 App
#   bash scripts/build.sh fetch-app <user@主机>    # 只取回 Mac 上已构建好的 App
#   bash scripts/build.sh deploy-app <user@主机>   # 把本机 dist/ 的包推到目标 Mac 并重启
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

# 版本号单一来源：Cargo 工作区版本必须等于 CHANGELOG 最新版本号。
# 握手 Welcome 里回报的 agent_version 取的就是 Cargo 版本；不同步会让「版本不一致」提示和发版号对不上。
cargo_version="$(sed -n 's/^version = "\([0-9][^"]*\)"/\1/p' Cargo.toml | head -1)"
changelog_version="$(grep -m1 -E '^## \[[0-9]+\.[0-9]+\.[0-9]+\]' CHANGELOG.md | sed -E 's/^## \[([^]]+)\].*/\1/')"
[[ -n "$cargo_version" && "$cargo_version" == "$changelog_version" ]] \
  || fail "版本不一致：Cargo.toml=$cargo_version，CHANGELOG 最新=$changelog_version；请同步后再构建"

# 发布产物不携带构建机的用户目录：把 cargo 缓存路径重映射成通用前缀。
# （panic 信息里的 file!() 会带绝对路径，不处理会泄露构建机用户名。）
remap_flags() {
  local cargo_home="${CARGO_HOME:-$HOME/.cargo}"
  local rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
  if command -v cygpath >/dev/null 2>&1; then
    cargo_home="$(cygpath -w "$cargo_home" 2>/dev/null || printf '%s' "$cargo_home")"
    rustup_home="$(cygpath -w "$rustup_home" 2>/dev/null || printf '%s' "$rustup_home")"
  fi
  # 依赖源码在 cargo 缓存里；标准库的 panic 位置在 rustup 工具链里，两边都要重映射。
  printf '%s' "--remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rustup_home=/rustup"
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
  RUSTFLAGS="${RUSTFLAGS:-} $(remap_flags)" cargo build --release -p win-client
  echo "产物：target/release/win-client.exe"
}

cmd_static() {
  need_cargo
  echo "==> 客户端（静态 CRT 单文件）"
  RUSTFLAGS="-C target-feature=+crt-static $(remap_flags)" \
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

check_bundle() {
  local app="$1"
  [[ -f "$app/Contents/MacOS/remote-agent" && -f "$app/Contents/MacOS/remote-agent-helper" ]] \
    || fail "取回的 App 不完整：$app"
}

# 只从 Mac 取回已构建签名的 App，替换本机 dist/ 下的旧包。
cmd_fetch_app() {
  local target="${1:-}"
  [[ -n "$target" ]] || fail "用法：bash scripts/build.sh fetch-app <user@主机>"
  command -v ssh >/dev/null 2>&1 || fail "没有 ssh"
  echo "==> 从 $target 取回 WinMacRemoteAgent.app"
  mkdir -p "$ROOT/dist"
  local tmp="$ROOT/dist/.fetch.$$"
  rm -rf "$tmp"
  mkdir -p "$tmp"
  # 先解到临时目录，成功后再替换，失败不会弄丢本机现有的包。
  if ! ssh -o BatchMode=yes "$target" \
      'tar czf - -C "$HOME/win-mac-remote/dist" WinMacRemoteAgent.app' \
      | tar xzf - -C "$tmp"; then
    rm -rf "$tmp"
    fail "取回失败：确认已配置免密 SSH（ssh-copy-id $target），且 Mac 上已构建过"
  fi
  check_bundle "$tmp/WinMacRemoteAgent.app"
  rm -rf "$ROOT/dist/WinMacRemoteAgent.app"
  mv "$tmp/WinMacRemoteAgent.app" "$ROOT/dist/"
  rmdir "$tmp" 2>/dev/null || true
  echo "完成：dist/WinMacRemoteAgent.app"
}

# 远程构建：同步源码 → 解锁钥匙串并签名 → 取回。需要免密 SSH。
cmd_mac_remote() {
  local target="${1:-}"
  [[ -n "$target" ]] || fail "用法：bash scripts/build.sh mac-remote <user@主机>"
  command -v ssh >/dev/null 2>&1 || fail "没有 ssh"
  command -v tar >/dev/null 2>&1 || fail "没有 tar"

  echo "==> 检查 $target 的构建环境"
  local missing
  missing="$(ssh -o BatchMode=yes "$target" \
    'export PATH="$HOME/.cargo/bin:$PATH"
     m=""
     command -v cargo >/dev/null 2>&1 || m="$m cargo"
     command -v swiftc >/dev/null 2>&1 || m="$m swiftc"
     command -v codesign >/dev/null 2>&1 || m="$m codesign"
     printf "%s" "$m"')" \
    || fail "无法通过 SSH 连接 $target（确认已配置免密登录）"
  if [[ -n "$missing" ]]; then
    printf '目标 Mac 缺少构建工具：%s\n' "$missing" >&2
    cat >&2 <<'TIP'
这台机器只能接收已构建好的包，不能在它上面编译。可选：
  1) 用一台装了 Rust + Xcode 的 Mac 当构建机（例如 192.168.1.10）；
  2) 在构建机上构建：bash scripts/build.sh mac-remote <构建机>;
  3) 把成品推到这台机器：bash scripts/build.sh deploy-app <这台机器>;
  4) 或在该机安装工具链：curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
     以及 xcode-select --install（装完重跑本命令）。
TIP
    exit 1
  fi

  echo "==> 同步源码到 $target"
  tar -czf - --exclude=target --exclude=target-static --exclude=dist --exclude=.git \
      Cargo.toml Cargo.lock crates scripts spikes README.md \
    | ssh -o BatchMode=yes "$target" \
      'mkdir -p "$HOME/win-mac-remote" && tar xzf - -C "$HOME/win-mac-remote"' \
    || fail "源码同步失败：确认已配置免密 SSH（ssh-copy-id $target）"

  local password="${WMR_MAC_PASSWORD:-}"
  if [[ -z "$password" ]]; then
    printf 'Mac 登录密码（仅用于解锁钥匙串，不回显）: ' >&2
    read -rs password || true
    echo >&2
  fi

  echo "==> 在 $target 上构建并签名"
  printf '%s\n' "$password" | ssh -o BatchMode=yes "$target" '
    read -r PW
    [ -z "$PW" ] || security unlock-keychain -p "$PW" "$HOME/Library/Keychains/login.keychain-db" >/dev/null 2>&1 || true
    export PATH="$HOME/.cargo/bin:$PATH"
    cd "$HOME/win-mac-remote" && bash scripts/mac/build-agent.sh
  ' || fail "Mac 端构建失败（钥匙串未解锁或缺少 Xcode/证书）"

  cmd_fetch_app "$target"
  echo "接下去可运行：bash scripts/build.sh package"
}

# 把本机 dist/ 里的签名包推到目标 Mac（目标机不需要任何工具链）。
cmd_deploy_app() {
  local target="${1:-}"
  [[ -n "$target" ]] || fail "用法：bash scripts/build.sh deploy-app <user@主机>"
  local app="$ROOT/dist/WinMacRemoteAgent.app"
  check_bundle "$app"
  command -v scp >/dev/null 2>&1 || fail "没有 scp"

  # 放在仓库内：Windows 的 TMPDIR 可能带盘符（D:），tar/scp 会把它当远程主机。
  local tmpdir="$ROOT/.build-tmp"
  mkdir -p "$tmpdir"
  local archive="$tmpdir/wmr-app.tgz"
  echo "==> 打包 $app"
  if ! tar -czf "$archive" -C "$ROOT/dist" WinMacRemoteAgent.app; then
    rm -rf "$tmpdir"
    fail "打包 App 失败"
  fi
  if ! scp -q "$archive" "$target:/tmp/wmr-app.tgz"; then
    rm -rf "$tmpdir"
    fail "上传失败（确认免密 SSH 可用）"
  fi
  rm -rf "$tmpdir"

  echo "==> 在 $target 上替换并重启服务"
  ssh -o BatchMode=yes "$target" 'bash -s' <<'DEPLOY' || fail "目标机替换失败"
set -eu
APP="$HOME/win-mac-remote/dist/WinMacRemoteAgent.app"
PLIST="$HOME/Library/LaunchAgents/com.winmacremote.agent.plist"
TMP="$(mktemp -d "$HOME/win-mac-remote/.deploy.XXXXXX")"
trap 'rm -rf "$TMP" /tmp/wmr-app.tgz' EXIT
tar xzf /tmp/wmr-app.tgz -C "$TMP"
NEW="$TMP/WinMacRemoteAgent.app"
[ -d "$NEW" ] || { echo "上传包不完整"; exit 2; }
chmod 755 "$NEW/Contents/MacOS"/* 2>/dev/null || true
codesign --verify --deep --strict "$NEW" || { echo "新包验签失败"; exit 3; }
mkdir -p "$HOME/win-mac-remote/dist"
launchctl bootout "gui/$(id -u)/com.winmacremote.agent" 2>/dev/null || true
rm -rf "$APP.previous"
[ ! -d "$APP" ] || mv "$APP" "$APP.previous"
mv "$NEW" "$APP"
codesign --verify --deep --strict "$APP" || { echo "替换后验签失败"; exit 4; }
if [ -f "$PLIST" ]; then
  launchctl bootstrap "gui/$(id -u)" "$PLIST" || { echo "启动失败"; exit 5; }
else
  bash "$HOME/win-mac-remote/scripts/mac/start-agent.sh" >/dev/null 2>&1 || { echo "启动失败"; exit 5; }
fi
echo DEPLOYED
DEPLOY
  echo "完成：$target 已换成 dist/ 里的版本"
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
  if [[ -f "$ROOT/docs/使用手册.md" ]]; then
    cp "$ROOT/docs/使用手册.md" "$out/使用手册.md"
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
  mac-remote) cmd_mac_remote "${2:-}" ;;
  fetch-app) cmd_fetch_app "${2:-}" ;;
  deploy-app) cmd_deploy_app "${2:-}" ;;
  package) cmd_package ;;
  help | -h | --help) usage ;;
  *) usage; fail "未知命令：$command" ;;
esac
