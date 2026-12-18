#!/usr/bin/env bash
# 构建 Mac 端：把主进程与采集编码助手放进同一个已签名 App 包。
#
# 为什么必须同一个包：TCC 按"负责进程"判断权限。agent 拉起助手时，助手继承
# 父进程的身份；如果 agent 自己是裸二进制，录屏权限就不成立。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
DIST="$ROOT/dist"
APP="$DIST/WinMacRemoteAgent.app"
BUILD="$DIST/build"
BUNDLE_ID="com.winmacremote.probe"   # 与探针共用，复用已授予的录屏/辅助功能

fail() {
  echo "错误：$*" >&2
  exit 1
}

signing_fail() {
  echo "请在此 Mac 本地解锁 login 钥匙串，确认准确指纹的证书及私钥有效，并在本地授权 codesign 使用私钥。" >&2
  echo "只读检查：security find-identity -v -p codesigning。脚本不索要密码，不自动解锁或修改钥匙串授权。" >&2
  fail "$*"
}

# 不允许将构建、发布或清理重定向到符号链接指向的其他目录。
[[ "$(uname -s)" == Darwin ]] || fail "本脚本只能在 macOS 上构建"
# rustup 默认只把 cargo 装进 ~/.cargo/bin，登录终端和 SSH 的默认 PATH 都不含它；
# 放在编译前检查，别等 Swift 编译完才发现缺工具。
export PATH="$HOME/.cargo/bin:$PATH"
for tool in cargo swiftc clang lipo codesign ditto security openssl; do
  command -v "$tool" >/dev/null 2>&1 \
    || fail "找不到 $tool。cargo 需要 rustup 安装（~/.cargo/bin），其余需要 Xcode 命令行工具（xcode-select --install）"
done
for directory in "$DIST" "$BUILD" "$APP"; do
  [[ ! -L "$directory" ]] || fail "拒绝符号链接路径：$directory"
  [[ ! -e "$directory" || -d "$directory" ]] || fail "不是目录：$directory"
done
HAD_APP=false
[[ ! -d "$APP" ]] || HAD_APP=true
if [[ -n "${CODESIGN_IDENTITY+x}" ]]; then
  [[ -n "$CODESIGN_IDENTITY" ]] || signing_fail "CODESIGN_IDENTITY 不能为空；请指定证书 SHA1 或唯一的完整名称"
else
  [[ "$HAD_APP" == true ]] || signing_fail "首次构建没有可继承的 App；请显式设置 CODESIGN_IDENTITY=<证书 SHA1>"
  [[ -x "$APP/Contents/MacOS/remote-agent" && -x "$APP/Contents/MacOS/remote-agent-helper" ]] \
    || signing_fail "当前 App 不完整；请显式指定原证书 SHA1 后重建"
  codesign --verify --deep --strict "$APP" \
    || signing_fail "当前 App 签名无效，不能推断固定身份；请显式指定原证书 SHA1"
fi
VALID_IDENTITIES="$(security find-identity -v -p codesigning)" \
  || signing_fail "无法列出有效代码签名身份"

mkdir -p "$DIST" "$BUILD"
LOCK="$BUILD/.build-agent.lock"
mkdir "$LOCK" 2>/dev/null || fail "已有构建或遗留锁：$LOCK；确认没有构建进程后才可手动 rmdir 此空目录"
WORK=""
PUBLISH_DIR=""
KEEP_PREVIOUS=false

# 只删除本次 mktemp 创建的包中明确生成的文件；不递归删除任何 App。
clean_generated_app() {
  local app="$1"
  [[ ! -L "$app" && ! -L "$app/Contents" && ! -L "$app/Contents/MacOS" \
    && ! -L "$app/Contents/Resources" && ! -L "$app/Contents/_CodeSignature" ]] || return 0
  rm -f "$app/Contents/MacOS/remote-agent" "$app/Contents/MacOS/remote-agent-helper" \
    "$app/Contents/Info.plist" "$app/Contents/_CodeSignature/CodeResources"
  rmdir "$app/Contents/_CodeSignature" "$app/Contents/MacOS" "$app/Contents/Resources" \
    "$app/Contents" "$app" 2>/dev/null || true
}

cleanup() {
  local certificate
  if [[ -n "$WORK" && "$WORK" == "$BUILD"/agent-stage.* && ! -L "$WORK" ]]; then
    clean_generated_app "$WORK/WinMacRemoteAgent.app"
    rm -f "$WORK/VirtualDisplay.o" "$WORK/publish-app"
    for certificate in "$WORK"/current-cert-[0-9]*; do
      [[ ! -e "$certificate" && ! -L "$certificate" ]] || rm -f "$certificate"
    done
    rmdir "$WORK" 2>/dev/null || true
  fi
  if [[ -n "$PUBLISH_DIR" && "$PUBLISH_DIR" == "$DIST"/.agent-publish.* && ! -L "$PUBLISH_DIR" ]]; then
    if [[ "$KEEP_PREVIOUS" == true ]]; then
      echo "保留整包（旧进程可能仍在使用；失败时也可能是待发布包）：$PUBLISH_DIR/WinMacRemoteAgent.app" >&2
    else
      clean_generated_app "$PUBLISH_DIR/WinMacRemoteAgent.app"
      rmdir "$PUBLISH_DIR" 2>/dev/null || true
    fi
  fi
  rmdir "$LOCK" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
WORK="$(mktemp -d "$BUILD/agent-stage.XXXXXX")"
STAGE_APP="$WORK/WinMacRemoteAgent.app"

if [[ -n "${CODESIGN_IDENTITY+x}" ]]; then
  IDENTITY="$CODESIGN_IDENTITY"
  if [[ ! "$IDENTITY" =~ ^[[:xdigit:]]{40}$ ]]; then
    # 名称必须完整且唯一；包含无效身份在内的同名不同证书也不允许误选。
    ALL_IDENTITIES="$(security find-identity -p codesigning)" \
      || signing_fail "无法检查同名代码签名身份"
    MATCH_COUNT=0
    MATCH_HASH=""
    SEEN_HASHES=" "
    while IFS= read -r line; do
      if [[ "$line" =~ ^[[:space:]]*[0-9]+\)[[:space:]]+([[:xdigit:]]{40})[[:space:]]+\"(.*)\"([[:space:]].*)?$ ]]; then
        hash="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
        name="${BASH_REMATCH[2]}"
        if [[ "$name" == "$IDENTITY" && "$SEEN_HASHES" != *" $hash "* ]]; then
          MATCH_COUNT=$((MATCH_COUNT + 1))
          MATCH_HASH="$hash"
          SEEN_HASHES="$SEEN_HASHES$hash "
        fi
      fi
    done <<< "$ALL_IDENTITIES"
    [[ "$MATCH_COUNT" -gt 0 ]] || signing_fail "未找到完整名称为「$IDENTITY」的身份；请指定准确证书 SHA1"
    [[ "$MATCH_COUNT" -eq 1 ]] || signing_fail "名称「$IDENTITY」对应多张证书；拒绝按列表顺序选择，请显式指定 SHA1"
    IDENTITY="$MATCH_HASH"
  fi
else
  # 显示当前指定要求，但不能把 requirement 中的 root/anchor 哈希误当 leaf。
  # codesign 导出的 0 号 DER 证书才是实际 leaf；只暂存公开证书，不写持久指纹。
  # 注意必须写成 --extract-certificates=前缀：写成空格分隔时，前缀会被当成待检查的目标路径。
  codesign -d -r- --extract-certificates="$WORK/current-cert-" "$APP" \
    || signing_fail "不能提取当前 App 的签名证书；请显式指定原证书 SHA1"
  [[ -f "$WORK/current-cert-0" && ! -L "$WORK/current-cert-0" ]] \
    || signing_fail "当前 App 没有 leaf 证书（可能是 ad-hoc 签名）；请显式指定证书 SHA1"
  FINGERPRINT="$(openssl x509 -inform DER -in "$WORK/current-cert-0" -noout -fingerprint -sha1)" \
    || signing_fail "不能读取当前 App 的 leaf SHA1"
  IDENTITY="${FINGERPRINT#*=}"
  IDENTITY="${IDENTITY//:/}"
fi
IDENTITY="$(printf '%s' "$IDENTITY" | tr '[:lower:]' '[:upper:]')"
[[ "$IDENTITY" =~ ^[[:xdigit:]]{40}$ ]] || signing_fail "签名身份必须解析为准确的 40 位 SHA1"
FOUND=false
while IFS= read -r line; do
  if [[ "$line" =~ ^[[:space:]]*[0-9]+\)[[:space:]]+([[:xdigit:]]{40})[[:space:]]+\" ]]; then
    hash="$(printf '%s' "${BASH_REMATCH[1]}" | tr '[:lower:]' '[:upper:]')"
    [[ "$hash" != "$IDENTITY" ]] || FOUND=true
  fi
done <<< "$VALID_IDENTITIES"
[[ "$FOUND" == true ]] || signing_fail "有效代码签名身份列表中没有固定 SHA1：$IDENTITY；不会改选其他同名证书"
echo "==> 固定签名 SHA1：$IDENTITY"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

# macOS 的 mv 无法原子覆盖非空目录。使用同卷 RENAME_SWAP；不退化为先移走旧包。
# 首次安装使用 RENAME_EXCL，拒绝覆盖预检后意外出现的目标。
clang -O2 -Wall -Wextra -Werror -x c - -o "$WORK/publish-app" <<'C'
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

int main(int argc, char **argv) {
    struct stat source, target;
    if (argc != 4) return 2;
    if (lstat(argv[1], &source) != 0 || !S_ISDIR(source.st_mode)) {
        fprintf(stderr, "发布源不是普通目录：%s\n", argv[1]);
        return 1;
    }
    unsigned int flags;
    if (strcmp(argv[3], "swap") == 0) {
        if (lstat(argv[2], &target) != 0 || !S_ISDIR(target.st_mode)) {
            fprintf(stderr, "待替换 App 不是普通目录：%s\n", argv[2]);
            return 1;
        }
        flags = RENAME_SWAP;
    } else if (strcmp(argv[3], "install") == 0) {
        flags = RENAME_EXCL;
    } else {
        return 2;
    }
    if (renameatx_np(AT_FDCWD, argv[1], AT_FDCWD, argv[2], flags) != 0) {
        fprintf(stderr, "原子发布失败（未进行逐文件覆盖）：%s\n", strerror(errno));
        return 1;
    }
    return 0;
}
C

echo "==> 编译 Objective-C 虚拟显示器封装"
clang -c -fobjc-arc -fmodules -O2 \
  "$ROOT/spikes/virtual-display/VirtualDisplay.m" \
  -o "$WORK/VirtualDisplay.o"

echo "==> 编译采集编码助手（arm64）"
swiftc -O -parse-as-library \
  -import-objc-header "$ROOT/spikes/virtual-display/VirtualDisplay.h" \
  "$ROOT/spikes/mac-helper/RemoteAgentHelper.swift" \
  "$WORK/VirtualDisplay.o" \
  -o "$STAGE_APP/Contents/MacOS/remote-agent-helper" \
  -framework AppKit -framework ScreenCaptureKit -framework VideoToolbox \
  -framework CoreMedia -framework CoreVideo -framework CoreGraphics

# 同时带上 x86_64 切片（Intel Mac 也能跑）：Swift 助手与 Rust 主进程都做 universal。
# 需要 ~/.rustup 里装了 x86_64-apple-darwin 目标（rustup target add x86_64-apple-darwin）；
# 没装时只产出本机架构并给出提示。
HAVE_X86=false
X86_LIBDIR="$("$HOME/.cargo/bin/rustc" --print target-libdir --target x86_64-apple-darwin 2>/dev/null || true)"
if [[ -n "$X86_LIBDIR" && -d "$X86_LIBDIR" ]]; then
  HAVE_X86=true
fi
if [[ "$HAVE_X86" == true ]]; then
  echo "==> 编译采集编码助手（x86_64）"
  clang -c -fobjc-arc -fmodules -O2 -arch x86_64 -mmacosx-version-min=14.0 \
    "$ROOT/spikes/virtual-display/VirtualDisplay.m" \
    -o "$WORK/VirtualDisplay-x86_64.o"
  swiftc -O -parse-as-library -target x86_64-apple-macos14.0 \
    -import-objc-header "$ROOT/spikes/virtual-display/VirtualDisplay.h" \
    "$ROOT/spikes/mac-helper/RemoteAgentHelper.swift" \
    "$WORK/VirtualDisplay-x86_64.o" \
    -o "$WORK/remote-agent-helper-x86_64" \
    -framework AppKit -framework ScreenCaptureKit -framework VideoToolbox \
    -framework CoreMedia -framework CoreVideo -framework CoreGraphics
  lipo -create "$STAGE_APP/Contents/MacOS/remote-agent-helper" \
    "$WORK/remote-agent-helper-x86_64" \
    -output "$STAGE_APP/Contents/MacOS/remote-agent-helper"
else
  echo "提示：未安装 x86_64-apple-darwin Rust 目标，只构建本机架构（Intel Mac 上无法运行）" >&2
fi

cat > "$STAGE_APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>WinMacRemoteAgent</string>
  <key>CFBundleExecutable</key><string>remote-agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSScreenCaptureUsageDescription</key><string>把屏幕画面发送给你授权的 Windows 客户端。</string>
</dict>
</plist>
PLIST

echo "==> 编译 agent（release）"
cd "$ROOT"
# 发布产物不携带构建机的用户目录：panic 信息里的 file!() 会带绝对路径。
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME/.cargo=/cargo --remap-path-prefix=$HOME/.rustup=/rustup --remap-path-prefix=$ROOT=/src"
cargo build --release -p mac-agent
if [[ "$HAVE_X86" == true ]]; then
  cargo build --release -p mac-agent --target x86_64-apple-darwin
  lipo -create "$ROOT/target/release/remote-agent" \
    "$ROOT/target/x86_64-apple-darwin/release/remote-agent" \
    -output "$STAGE_APP/Contents/MacOS/remote-agent"
else
  cp "$ROOT/target/release/remote-agent" "$STAGE_APP/Contents/MacOS/remote-agent"
fi

echo "==> 签名独立 stage 整包"
codesign --force --deep --sign "$IDENTITY" --identifier "$BUNDLE_ID" "$STAGE_APP" \
  || signing_fail "stage 签名失败；当前 App 未被覆盖：$APP"
codesign --verify --deep --strict "$STAGE_APP" || fail "stage 验签失败；当前 App 未被覆盖：$APP"

echo "==> 复制到同卷临时发布目录并验证"
PUBLISH_DIR="$(mktemp -d "$DIST/.agent-publish.XXXXXX")"
PUBLISH_APP="$PUBLISH_DIR/WinMacRemoteAgent.app"
# ditto 仅复制到新建的空路径，绝不与已有 App 合并，避免旧杂物影响签名。
ditto "$STAGE_APP" "$PUBLISH_APP"
codesign --verify --deep --strict "$PUBLISH_APP" || fail "发布副本验签失败；当前 App 未被覆盖：$APP"

if [[ "$HAD_APP" == true ]]; then
  # 先保留备份标志，信号恰好发生在 swap 后也不能清理仍被旧进程使用的包。
  KEEP_PREVIOUS=true
  "$WORK/publish-app" "$PUBLISH_APP" "$APP" swap || fail "不能原子交换 App；原安装包未被覆盖"
  if ! codesign --verify --deep --strict "$APP"; then
    "$WORK/publish-app" "$PUBLISH_APP" "$APP" swap \
      || fail "发布后验证失败且回滚失败；旧整包仍保留在：$PUBLISH_APP"
    fail "发布后验证失败，已原子恢复原安装包"
  fi
else
  "$WORK/publish-app" "$PUBLISH_APP" "$APP" install || fail "首次安装失败；拒绝覆盖意外出现的目标"
fi

echo "完成：$APP"
echo "未停止或重启现有进程；运行中的旧代码不会就地覆盖。"
echo "旧主进程再次拉起 helper 时可能读取新包；请显式运行 start-agent.sh 一致切换版本，再人工清理保留的旧包。"
