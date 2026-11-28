#!/usr/bin/env bash
# 生成一张固定的自签名代码签名身份（只做一次，私钥留在构建机）。
#
# 为什么必须是固定证书：macOS 的 TCC（录屏、辅助功能）按代码签名的"指定要求"
# 识别应用。ad-hoc 签名每次构建都会变，升级一次就要重新授权；
# 用同一张证书 + 同一个 bundle id，授权才能跨版本保留。
#
# 用法：
#   KEYCHAIN_PASSWORD=<登录密码> ./create-signing-identity.sh
#   security find-identity -v -p codesigning   # 确认能看到 "WinMacRemote Self-Signed"
#
# 说明：
#   - 用 openssl 配置文件而不是 -addext，兼容 macOS 自带的 LibreSSL
#   - set-key-partition-list 让 codesign 能免弹窗使用私钥（SSH 会话必需）
set -euo pipefail

IDENTITY_NAME="${IDENTITY_NAME:-WinMacRemote Self-Signed}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
if [[ -z "${KEYCHAIN_PASSWORD:-}" ]]; then
  echo "需要 KEYCHAIN_PASSWORD 环境变量（登录钥匙串密码）" >&2
  exit 1
fi

WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

if security find-identity -p codesigning 2>/dev/null | grep -q "$IDENTITY_NAME"; then
  echo "已存在签名身份「$IDENTITY_NAME」，跳过创建："
  security find-identity -p codesigning | grep "$IDENTITY_NAME"
  exit 0
fi

cat > "$WORKDIR/openssl.cnf" <<'CONF'
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = WinMacRemote Self-Signed
[v3]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CONF

echo "==> 生成自签名证书：$IDENTITY_NAME"
openssl req -x509 -newkey rsa:2048 -sha256 -days 3650 -nodes \
  -config "$WORKDIR/openssl.cnf" \
  -keyout "$WORKDIR/key.pem" \
  -out "$WORKDIR/cert.pem"

openssl pkcs12 -export \
  -inkey "$WORKDIR/key.pem" \
  -in "$WORKDIR/cert.pem" \
  -out "$WORKDIR/identity.p12" \
  -passout pass:winmacremote-import

echo "==> 解锁登录钥匙串并导入"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN"
security import "$WORKDIR/identity.p12" -k "$KEYCHAIN" -P "winmacremote-import" -T /usr/bin/codesign

echo "==> 允许 codesign 免弹窗使用私钥"
security set-key-partition-list \
  -S apple-tool:,apple:,codesign: -s \
  -k "$KEYCHAIN_PASSWORD" "$KEYCHAIN" >/dev/null

echo
echo "导入完成。检查身份："
security find-identity -p codesigning | grep "$IDENTITY_NAME" || {
  echo "未找到身份。" >&2
  exit 1
}

if [[ "${1:-}" == "--trust" ]]; then
  if [[ $EUID -ne 0 ]]; then
    echo "--trust 需要 root（会写入系统钥匙串的信任设置）" >&2
    exit 1
  fi
  echo "==> 把证书设为仅\"代码签名\"用途受信任（不用于 TLS）"
  security find-certificate -c "$IDENTITY_NAME" -p \
    > "$WORKDIR/trusted.pem"
  security add-trusted-cert -d -r trustRoot -p codeSign \
    -k /Library/Keychains/System.keychain "$WORKDIR/trusted.pem"
  echo "==> 重新检查"
  security find-identity -v -p codesigning | grep "$IDENTITY_NAME" || {
    echo "信任设置后仍不可用。" >&2
    exit 1
  }
fi
