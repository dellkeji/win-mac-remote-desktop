#!/usr/bin/env bash
# 生成一张固定的自签名代码签名身份（只做一次，私钥留在构建机）。
#
# 为什么必须是固定证书：macOS 的 TCC（录屏、辅助功能）按代码签名的"指定要求"
# 识别应用。ad-hoc 签名每次构建都会变，升级一次就要重新授权；
# 用同一张证书 + 同一个 bundle id，授权才能跨版本保留。
#
# 用法：
#   ./create-signing-identity.sh            # 生成并导入到登录钥匙串
#   security find-identity -v -p codesigning # 确认能看到 "WinMacRemote Self-Signed"
set -euo pipefail

IDENTITY_NAME="${IDENTITY_NAME:-WinMacRemote Self-Signed}"
WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

echo "==> 生成自签名证书：$IDENTITY_NAME"
openssl req -x509 -newkey rsa:2048 -sha256 -days 3650 -nodes \
  -keyout "$WORKDIR/key.pem" \
  -out "$WORKDIR/cert.pem" \
  -subj "/CN=$IDENTITY_NAME" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" \
  -addext "basicConstraints=critical,CA:false"

openssl pkcs12 -export \
  -inkey "$WORKDIR/key.pem" \
  -in "$WORKDIR/cert.pem" \
  -out "$WORKDIR/identity.p12" \
  -passout pass:

echo "==> 导入登录钥匙串（允许 codesign 使用，不弹窗）"
security import "$WORKDIR/identity.p12" \
  -k "$HOME/Library/Keychains/login.keychain-db" \
  -P "" \
  -T /usr/bin/codesign

echo
echo "完成。检查是否可用："
security find-identity -v -p codesigning | grep "$IDENTITY_NAME" || {
  echo "未找到身份。若 codesign 提示证书不受信任，可在\"钥匙串访问\"里把该证书设为始终信任。" >&2
  exit 1
}
