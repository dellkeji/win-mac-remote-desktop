# 更新日志

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 格式，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

## [0.1.0] - 2026-12-12

首个公开版本。

### 新增

- 远程桌面核心链路：ScreenCaptureKit 采集 → H.264 硬编 → QUIC 传输 → 客户端软解。
- 无头 Mac 支持：Mac 端创建并常驻一块虚拟显示器，不接显示器也能连。
- 键鼠注入与文本剪贴板；Windows 风格修饰键（`Ctrl` = Mac 的 `Command`）。
- 文件传输：浏览 Mac 的 home、下载、上传（支持拖拽），上传落到 `~/Downloads/wmr-incoming`。
- 权限自愈：检测到缺少录屏权限时，客户端自动重启 Mac 端服务让授权生效。
- 会话内「更新 Mac 端」：上传、验签、替换、重启，不需要 SSH。
- 多客户端同时连接同一台 Mac。
- 统一构建脚本 `scripts/build.sh`（客户端、Mac 端、远程构建、打包分发）。
- 逐步对照的操作手册 `docs/使用手册.md`。

### 修复

- 点击界面按钮后键盘全部失效（焦点门控误伤）。
- `:` `+` `?` `!` `{` `}` 等符号键发不出去（逻辑键未映射）。
- Mac 端注入按键不设置修饰键 flags，导致 `Ctrl+C` 等快捷键全部无效。
- 脚本在 Windows 上写成 CRLF 后在 macOS 上无法执行。

### 安全

- 构建时重映射 cargo / rustup 路径，发布产物不再携带构建机用户名与目录。
- 仓库、文档与提交历史中的内网 IP、账号统一替换为示例数据。

### 已知限制

- 必须已有图形会话；锁屏与登录窗口不可用。
- macOS 15+ 约每月一次录屏确认，需要有人在 Mac 上点「允许」。
- 输入不仲裁，多人同时操作会互相干扰，建议一次一人操作。
- 音频仅验证到数据侧，未确认扬声器实际出声。
- 登录后自启、双屏并存切换尚未实测。

[0.1.0]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.1.0
