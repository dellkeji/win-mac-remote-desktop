#!/usr/bin/env bash
# 生成并安装一份只含 TCC 授权的配置描述文件，替代 MDM。
#
# 背景：没有 MDM 时，录屏/辅助功能权限只能人工点。本脚本尝试用本地安装的
# com.apple.TCC.configuration-profile-policy（PPPC）描述文件预先授权，
# 效果取决于 macOS 版本是否接受本地安装的 TCC 描述文件 —— 这正是 P5 要验证的。
#
# 用法：
#   sudo ./grant-permissions-profile.sh <app 路径> [bundle id]
set -euo pipefail

APP="${1:?用法：$0 <app 路径> [bundle id]}"
BUNDLE_ID="${2:-$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Contents/Info.plist")}"
REQUIREMENT="$(codesign -dr - "$APP" 2>&1 | sed 's/^executable .*designated => //; s/^designated => //')"
OUT="/tmp/winmacremote-tcc.mobileconfig"

if [[ $EUID -ne 0 ]]; then
  echo "需要 sudo 运行（安装描述文件）" >&2
  exit 1
fi

UUID1="$(uuidgen)"
UUID2="$(uuidgen)"
UUID3="$(uuidgen)"

cat > "$OUT" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>PayloadContent</key>
  <array>
    <dict>
      <key>PayloadType</key><string>com.apple.TCC.configuration-profile-policy</string>
      <key>PayloadVersion</key><integer>1</integer>
      <key>PayloadIdentifier</key><string>com.winmacremote.pppc.$UUID1</string>
      <key>PayloadUUID</key><string>$UUID1</string>
      <key>PayloadDisplayName</key><string>WinMacRemote TCC</string>
      <key>Services</key>
      <dict>
        <key>ScreenCapture</key>
        <array>
          <dict>
            <key>Identifier</key><string>$BUNDLE_ID</string>
            <key>IdentifierType</key><string>bundleID</string>
            <key>CodeRequirement</key><string>$REQUIREMENT</string>
            <key>Authorization</key><string>Allow</string>
          </dict>
        </array>
        <key>Accessibility</key>
        <array>
          <dict>
            <key>Identifier</key><string>$BUNDLE_ID</string>
            <key>IdentifierType</key><string>bundleID</string>
            <key>CodeRequirement</key><string>$REQUIREMENT</string>
            <key>Authorization</key><string>Allow</string>
          </dict>
        </array>
      </dict>
    </dict>
  </array>
  <key>PayloadType</key><string>Configuration</string>
  <key>PayloadVersion</key><integer>1</integer>
  <key>PayloadIdentifier</key><string>com.winmacremote.profile.$UUID2</string>
  <key>PayloadUUID</key><string>$UUID2</string>
  <key>PayloadDisplayName</key><string>WinMacRemote 权限</string>
  <key>PayloadDescription</key><string>为远程桌面 agent 预先授权屏幕录制与辅助功能</string>
  <key>PayloadOrganization</key><string>win-mac-remote</string>
  <key>PayloadScope</key><string>System</string>
  <key>PayloadRemovalDisallowed</key><false/>
</dict>
</plist>
PLIST

echo "==> 描述文件已生成：$OUT"
echo "    bundle id: $BUNDLE_ID"
echo "    指定要求: $REQUIREMENT"
echo "==> 安装"
profiles install -path "$OUT" 2>&1 || {
  echo "本地安装被拒绝。macOS 可能要求通过 MDM 下发（详见设计文档 P5）。" >&2
  exit 1
}
echo "==> 当前已安装描述文件"
profiles show 2>/dev/null | grep -A1 "WinMacRemote" || true
