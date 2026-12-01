# Win → Mac 远程桌面（内部自研）

Windows 控制 Mac 的低延迟远程桌面。组内几个人使用，局域网 / 公司 VPN 内直连，无服务端。

设计文档：

- [自研设计方案](docs/plans/2026-11-27-win-mac-remote-desktop-design.md)
- [方案对比与决策记录](docs/plans/2026-11-27-mac-remote-access-options.md)

## 工程结构

```text
crates/
  proto/        控制消息编解码（手写二进制，无 protoc 依赖）
  keymap/       Windows 扫描码 → macOS 虚拟键码
  transport/    QUIC 传输：证书固定、可靠通道、视频单向流
  mac-agent/    Mac 端进程（仅 macOS 编译，Windows 上为空 crate）
  win-client/   Windows 客户端
docs/plans/     设计与决策文档
scripts/        安装、升级、授权脚本
```

## 构建

```bash
cargo build --workspace
cargo test --workspace
```

- `proto`、`keymap`、`transport` 与 `win-client` 在 Windows / macOS 都能构建。
- `mac-agent` 的所有代码都在 `#[cfg(target_os = "macos")]` 下，非 macOS 上编译为空 crate，不影响其他 crate 的构建与测试。

## 当前进度

| 阶段 | 状态 |
|---|---|
| M0 技术验证 | 进行中。P1（采集 + 硬件编码）、P3（虚拟显示器）、P4（锁屏）、P6（键鼠注入与中文输入）已实测；P2 的 4:4:4 编码可用；P7（VPN）待做。详见 [M0 结果](docs/plans/2026-11-27-m0-results.md) |
| M1 局域网 MVP | 未开始 |
| M2 日常可用 | 未开始 |

已完成的模块：

- **proto**：控制消息编解码，带版本协商、未知标签/截断/越界枚举校验；视频帧头独立于控制通道
- **keymap**：扫描码 → 物理键 → macOS 键码；两套修饰键预设；未映射键返回 `None` 而不是猜
- **transport**：QUIC + 双向证书固定；控制通道长度前缀分帧；视频帧每帧一条单向流；含回环、指纹不匹配、未授权客户端三类集成测试
- **spikes/capture-probe**：ScreenCaptureKit 采集 + VideoToolbox HEVC 编码探针，可测帧率、采集/编码延迟、CPU，`--444` 切换 4:4:4
- **spikes/motion-window**：60fps 动态测试画面，用于给探针提供稳定负载
- **scripts/mac/run-in-gui.sh**：把任意程序放进用户 GUI 会话运行并回收日志。SSH 会话没有 WindowServer 权限，采集类程序必须这样启动

Mac 端与 Windows 客户端目前是骨架，功能随 M0 在 Mac 上验证后补齐。

## 跑起来（当前可用的最小闭环）

已打通：Mac 采集 → H.264 硬编 → QUIC → Windows 解码显示；Windows 键鼠 → QUIC → Mac 注入；
双向文本剪贴板；系统声音回传（48kHz 立体声 PCM，约 1.5 Mbps，播放缓冲 60–250ms）；右键注入。1080p 实测约 29fps，解码 ~2.3ms/帧。

窗口按工作区放大并用面积平均缩放（1080p 屏幕下约 1751×985，缩放比 0.91），小字比最近邻清楚很多。

多显示器：客户端按 `Ctrl+Alt+数字` 切换被采集的显示器（主屏为 1），启动时可用 `--display N`（从 0 起）；
分辨率不同的显示器会自动重建编码/解码器，宽高比不同时居中留黑边，鼠标坐标会扣掉黑边再映射。
注意：目前一次只看一块屏；目标机器是无物理显示器的 Mac Studio。不同尺寸虚拟屏的解码重建已验证，
两块同时存在的屏幕之间切换、副屏鼠标偏移仍待实测。

无头支持（2026-12-01 已验证桌面画面闭环）：助手可创建并常驻一块虚拟显示器，宽高由启动配置指定；
显示器变化或采集意外停止后重建采集，助手退出后由 LaunchAgent 重启整条服务链。
使用私有 `CGVirtualDisplay` API，系统升级后的兼容性仍需验证；不会按客户端窗口大小动态改分辨率。

暂未做：光标形状、文件传输、HEVC/4:4:4（当前 H.264 4:2:0）。
Windows 上做 HEVC 需要 HEVC 解码器：本机 Media Foundation 里数量为 0（要装商店的“HEVC 视频扩展”），
或改用 FFmpeg / NVDEC，这是一块独立工作。

### 1. Mac 端

```bash
# 首次：构建（需要 Xcode 命令行工具）
bash scripts/mac/create-signing-identity.sh      # 生成固定签名证书（只需一次）
KEYCHAIN_PASSWORD=<登录密码> bash scripts/mac/create-signing-identity.sh
CODESIGN_IDENTITY=<证书哈希> bash scripts/mac/build-agent.sh

# 授权客户端：把客户端指纹写进去
mkdir -p ~/.config/win-mac-remote
echo <客户端指纹> >> ~/.config/win-mac-remote/authorized_clients

# 无头 Mac Studio：固定虚拟屏，登录后自启、崩溃后恢复
bash scripts/mac/start-agent.sh --port 40443 --virtual-display always --width 1920 --height 1080
tail -f ~/Library/Logs/remote-agent/agent.log   # 看指纹与连接日志

# 停止
bash scripts/mac/start-agent.sh --stop
```

首次需要人工在"系统设置 → 隐私与安全性"里授予**屏幕与系统音频录制**和**辅助功能**（可用系统自带屏幕共享远程操作）。

虚拟屏模式：`always` 创建并保持虚拟屏（无头机推荐）；`auto` 是默认值，仅在 SCK 没有可用屏时创建；
`off` 禁止创建，适合有物理屏的办公机。无头 Mac 可能仍有系统兜底屏，所以不要依赖 `auto` 判断是否插屏。
宽高是虚拟屏尺寸，必须是 320–8192 的偶数；也可通过 `PORT`、`WIDTH`、`HEIGHT`、`VIRTUAL_DISPLAY`
环境变量配置，命令行优先。改分辨率需重新运行启动脚本，不能通过客户端窗口自动调整。

这是**登录后自启**，不是登录前可用：必须已有图形会话，不能处理 FileVault 解锁或系统锁屏 UI。
不要仅为测试修改机器的登录/锁屏安全策略，可保留系统屏幕共享作为应急通道。

2026-12-01：固定虚拟屏 → Mac 采集编码 → QUIC → Windows 解码显示已实测通过，
真实桌面、菜单栏及应用窗口可见；12 秒静止桌面测试解码失败为 0。
修复版已安装，录屏授权恢复正常，无重复弹框。自动恢复及登录自启仍需另行实测。

测试机有多张同名自签名证书，曾发生旧录屏授权与新签名不匹配：系统设置开关虽开启，TCC 仍拒绝。
后续升级应固定同一张证书指纹，不能每次按同名证书列表的第一项选择。
遇到此问题，先用 `start-agent.sh --stop` 停止服务。普通移除重加无法刷新时，可执行
`tccutil reset ScreenCapture com.winmacremote.probe`，仅清除本项目录屏授权，然后在系统设置中添加当前
`~/win-mac-remote/dist/WinMacRemoteAgent.app` 并开启，之后启动服务。不要省略 bundle id，避免影响其他应用。
不要直接修改 TCC 数据库。辅助功能同样绑定签名，需要时仅重新授权本项目。
助手使用非交互权限预检；SCK 返回录屏拒绝后暂停请求，避免每两秒弹框；授权恢复后重启服务即可重试。

### 2. Windows 端

```bash
cargo build --release -p win-client
./target/release/win-client.exe --print                     # 拿到本机指纹，填到 Mac 端
./target/release/win-client.exe --addr <Mac IP>:40443 --expect <Mac 端指纹> [--bitrate 20000]
```

`--bitrate` 单位 kbps，默认 12000；看代码可以把码率调到 20000。

> 全屏 1:1 模式暂时没做：Windows 会把无边框全屏窗口摆到屏幕外，先保留可用的窗口模式。

窗口出现后**点一下窗口**让它获得焦点，再用键盘输入。`--test-input` 会在连接后自动发几个按键，用于自检注入链路。


