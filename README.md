# Win → Mac 远程桌面

[![CI](https://github.com/dellkeji/win-mac-remote-desktop/actions/workflows/ci.yml/badge.svg)](https://github.com/dellkeji/win-mac-remote-desktop/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Windows 控制 Mac 的低延迟远程桌面，适合小团队协作：局域网 / VPN 内直连，不需要服务端，
成员各自装一个客户端就能连到同一台 Mac。
目标机器可以是**没有显示器的 Mac**：Mac 端自己创建并常驻一块虚拟显示器。

设计文档：

- [操作手册（逐步对照版）](docs/使用手册.md)
- [设计方案](docs/plans/2026-11-27-win-mac-remote-desktop-design.md)
- [方案对比与决策记录](docs/plans/2026-11-27-mac-remote-access-options.md)
- [M0 验证结果](docs/plans/2026-11-27-m0-results.md)

## 特性

- **低延迟画面**：ScreenCaptureKit 采集 → H.264 硬编 → QUIC 传输 → 客户端软解。
- **无头 Mac 可用**：Mac 端自建并常驻一块虚拟显示器，不接显示器也能连；**分辨率随客户端窗口自适应**（连接与窗口尺寸稳定后自动调整）。
- **多显示器**：Mac 端汇报显示器列表，顶栏「显示」菜单里有多块屏时可切换。
- **键鼠与剪贴板**：Windows 风格修饰键（`Ctrl` = Mac 的 `Command`），中文由 Mac 端输入法处理；文本与 **PNG 图片**剪贴板双向同步；CapsLock 同步（见“已知限制”里的输入法说明）。
- **文件传输**：浏览 Mac 的 home、下载、上传（可直接拖拽）、整文件夹上传下载、断点续传、按路径下载，走独立通道，不占画面带宽。
- **清晰度可调**：默认按窗口等比缩放；顶栏「实际像素」1:1 不缩放（小字最锐利、可滚动），
  「画质」在标准 12 / 高清 20 / 超清 32 Mbps 之间运行时切换；**无损静帧**：画面静止约 0.6 秒后自动补一帧 PNG 静帧（逐像素无损、全色度 4:4:4，静止文字/代码最清晰）。
- **光标形状同步**：指针在画面上时绘制 Mac 当前光标形状（箭头 / I 形 / 手形等），不再固定本地箭头。
- **音频**：系统声音回传，Opus 压缩（48 kHz 立体声约 96 kbps，原始 PCM 的约 1/16）。
- **权限自愈**：检测到缺少录屏权限时，客户端自动重启 Mac 端服务让授权生效。
- **一键升级**：会话内点「更多 → 更新 Mac 端」即可替换安装包并重启服务，不需要 SSH。
- **多客户端**：允许多人同时连接同一台 Mac（输入不仲裁，建议一次一人操作）。

## 当前状态

**局域网 MVP：核心链路已在真机实测通过。**

| 能力 | 状态 |
|---|---|
| 无头虚拟屏 → 采集 → H.264 硬编 → QUIC → Windows 解码显示 | **已实测**（真实桌面画面，解码失败 0） |
| 证书互相固定、客户端授权名单 | **已实测** |
| 键盘、鼠标注入（Windows → Mac） | **已实测**：客户端点击使 Mac 应用获得焦点，输入后 Mac 文档正文确认为 `hello world` |
| 图形客户端（地址簿、免密码连接、首次自动记住服务器指纹） | 网络与解码路径**已实测**；窗口交互待试用确认 |
| 断线/崩溃恢复 | **已实测**：强杀助手后 launchd 拉起整条链（runs=2）、重建虚拟屏、客户端自动重连、无残留修饰键 |
| 权限状态回传到客户端 | **已实测**：辅助功能未授权时 Windows 浮层显示 `MISSING ACCESSIBILITY PERMISSION`，授权后自动变 `STATUS OK`（无需重启） |
| 中文输入（Mac 端输入法组字）、文本剪贴板（双向） | **已复测**：切到拼音后输入 `ni hao` 出现「你好」候选；剪贴板双向含中文，字节级核对一致。滚轮、右键未单独复测 |
| 系统声音回传（Opus） | **已实测（数据侧）**：`--audio-dump` 录制 6.86s、RMS −38.3 dBFS、峰值 −10.5 dBFS、欠载 0（Opus 编解码链路）。**扬声器实际出声**仍取决于本机音量与静音状态，未用耳朵确认 |
| 图片剪贴板（PNG 双向） | **已实测**：Mac 放 96×48 PNG → Windows 剪贴板出现 96×48 32bpp DIB；Windows 放 80×40 位图 → Mac 剪贴板出现 «class PNGf» 303 字节 |
| 虚拟屏分辨率自适应 | **已实测**：窗口 1280×800 → 虚拟屏 1280×768；窗口拉到 1700×1000 → 1680×912（助手 exec 重建，旧屏清理干净、会话不断）；`--snapshot`/`--audio-dump` 不参与 |
| 颜色还原（H.264 BT.709 限幅 + sRGB） | **已实测**：Mac 上纯色块经实时 H.264 解码后，白 255 / 黑 0 / 中灰 128，红绿蓝青品红黄偏差 ≤1；实时画面与无损静帧亮度一致 |
| Windows 硬件解码 | **已实测（NVIDIA RTX 2060）**：MF H.264 MFT + DXVA，解码线程 CPU ~29% → ~12%，每帧解码 8–9 → ~4 ms；失败自动回退 OpenH264（`WMR_HW_DECODE=0` 强制软解）；AMD/Intel 核显未测 |
| 视频解码线程 | **已实测**：动画负载（~12 Mbps）解码失败 3 → 0，客户端 CPU 54% → 44%；转换 ≈6 → 1.1 ms，上传 2.5 → 0.3 ms |
| 无损静帧 | **已实测**：BGRA 采集 + 静止后 PNG 静帧（1280×768 ≈ 1.05 MB、1920×1080 ≈ 2.8 MB）；`client.log` 记「无损静帧：WxH（KB）」；光标闪烁等细微变化不重复发；超过 8MB/失败退回 24 Mbps H.264 关键帧 |
| 光标形状同步 | **已实测**：鼠标移入 TextEdit 文本区，助手输出 `23x22 热点 12,11`，客户端在指针处画出 I 形光标；移出恢复箭头 |
| 输入释放（失焦/断线/退出）、统计浮层、Ctrl+Alt 热键、中键、本地光标 | 已实现，单元与集成测试通过；Mac 端未逐个项目手工验证 |
| 多客户端同时连接 | **已实测**：两个客户端同时收画面；会话隔离有单元测试兜底（输入不仲裁，见"已知限制"） |
| 文件传输（列目录 / 下载 / 上传 / 拖拽 / 文件夹 / 续传 / 按路径） | **已实测**：116 上按路径下载、续传（预置 `.part` 后接着收）、子目录上传；面板内下载选中、上传文件、下载文件夹、按路径下载（按钮与回车）均在真机走通；并发上限 4 条，超出排队 |
| 清晰度（实际像素 1:1 / 画质档位 / 过滤自适应） | **已实测**：1:1 模式文字明显更锐利且窗口不会被撑大；画质切换即时生效（`client.log` 有记录） |
| 登录自启 | 已配置；**未实测**（需重启 Mac，见“已知限制”） |
| 多显示器切换 | 列表下发 + 菜单切换已实现；**两块屏并存时的切换与副屏鼠标偏移仍未验证**（测试机均只有单屏） |

实时视频仍为 H.264 4:2:0：实测 VideoToolbox 只接受 10-bit 4:4:4 输入编码 HEVC 4:4:4，而 Windows 端 openH264 不支持 HEVC/4:4:4、Media Foundation HEVC 也只解 4:2:0；静止画面已用无损 PNG 静帧（4:4:4 全色度）达到无损清晰度。

## 工程结构

```text
crates/
  proto/        控制消息编解码（手写二进制，无 protoc 依赖）
  keymap/       Windows 扫描码 → macOS 虚拟键码
  transport/    QUIC 传输：证书固定、可靠通道、视频单向流
  mac-agent/    Mac 端进程（仅 macOS 编译，Windows 上为空 crate）
  win-client/   Windows 客户端
spikes/         Mac 采集编码助手（Swift）、虚拟显示器封装（Objective-C）、验证探针
scripts/        scripts/build.sh 统一构建入口；scripts/mac/ 构建、签名、安装与启动
docs/           使用手册（docs/使用手册.md）与设计、决策、验证记录
.github/        CI 工作流、Issue 与 PR 模板
```

构建与测试：

```bash
bash scripts/build.sh all        # clippy + 测试 + 客户端 + 静态单文件版（Windows）
bash scripts/build.sh client     # 只编客户端（依赖 VC++ 运行库）
bash scripts/build.sh static     # 单文件客户端（分发用，无运行库依赖）
bash scripts/build.sh package    # 收集并打 zip；exe 比源码旧时会先自动重建
bash scripts/build.sh mac        # 仅 macOS：构建并签名 Mac 端 App
bash scripts/build.sh test       # 全量测试
bash scripts/build.sh clippy     # clippy -D warnings
```

Windows 上在 Git Bash 里运行；macOS 上直接运行同一个脚本，`all` 会构建 Mac 端。
分发用的两个文件就是 `dist-share/` 里的 `win-client.exe` 与 `WinMacRemoteAgent.app`。

**更新 Mac 端安装包**（必须在 macOS 上构建签名）：

- 有 Mac 本地终端：在仓库里执行 `bash scripts/build.sh mac`。
- 只有 Windows：先给 Mac 配好免密 SSH（`ssh-copy-id user@host`），然后
  `bash scripts/build.sh mac-remote user@host`。它会同步源码、在 Mac 上构建签名、
  再把 `WinMacRemoteAgent.app` 取回到本机 `dist/`。过程中会提示输入 Mac 登录密码
  （只用于解锁登录钥匙串让 codesign 可用，不回显）。自动化场景可用环境变量
  `WMR_MAC_PASSWORD` 代替交互输入。
- 如果 Mac 上已经构建好、只想取回：`bash scripts/build.sh fetch-app user@host`。

**只有部分 Mac 装了工具链**：`mac-remote` 会先检查目标机的 `cargo`/`swiftc`/`codesign`，
缺了会直接说明并停止（不会尝试在线安装）。正确做法是固定一台“构建机”（装了 Rust + Xcode，
例如 `192.168.1.10`）：

```bash
bash scripts/build.sh mac-remote macuser@192.168.1.10   # 构建并取回 dist/
bash scripts/build.sh package                         # 刷新 dist-share.zip
bash scripts/build.sh deploy-app macuser@192.168.1.11   # 把成品推到没有工具链的机器
```

`deploy-app` 不需要目标机有任何工具链：上传、验签、替换、按现有 plist 重启服务，
认证配置与启动参数都不变。

拿到新包后再执行 `bash scripts/build.sh package`，`dist-share.zip` 里就是新版本。

`mac-agent` 的全部代码在 `#[cfg(target_os = "macos")]` 下，非 macOS 上编译为空 crate。

## 使用

### 1. Mac 端部署

前提：Xcode 命令行工具；Mac 已自动登录到图形桌面（无头机必须关闭锁屏，见“已知限制”）。

**首次**

```bash
# 1) 创建固定签名证书（只需一次；需要登录钥匙串密码）
KEYCHAIN_PASSWORD=<登录密码> bash scripts/mac/create-signing-identity.sh

# 2) 一键安装：构建签名 → 认证方式 → 登录自启 → 启动
bash scripts/mac/install.sh
```

`install.sh` 是**唯一需要在本机执行的一步**。首次运行默认使用「macOS 账户密码」认证，
之后客户端填本机用户名和登录密码即可；想换方式用 `AUTH=password` 或 `AUTH=allowlist` 重跑，
或直接改 `set-password.sh`。

> 为什么这一步不能从客户端触发：客户端连接之前必须有 agent 在监听，而构建签名要用本机钥匙串、
> 要读写本机文件，只能在 Mac 上执行。

**给其它 Mac 部署（不需要源码）**

客户端内置了「上传成品」模式：只要 Windows 这边有 `dist/WinMacRemoteAgent.app`
（从任意一台已构建的 Mac 拷过来即可，约 3 MB），在客户端点「初始化这台 Mac（SSH）」就会
压缩上传、`chmod`、验签、装 LaunchAgent 并启动。目标机不需要仓库、Xcode 或 Rust。

前提只有两条：目标 Mac 开启「远程登录」；首次仍需在该机批准一次录屏与辅助功能权限。

> 全部机器共用同一份签名包（TCC 授权按 bundle id + 签名证书绑定）。
> 构建脚本产出 **universal** 包（arm64 + x86_64），Apple Silicon 与 Intel Mac 用同一份（Apple Silicon 只加载 arm64 切片，无性能损失）。
> 构建机需装 x86_64 目标：`rustup target add x86_64-apple-darwin`；缺目标会直接报错，不会产出半成品。

随后在“系统设置 → 隐私与安全性”里为 **WinMacRemoteAgent** 授予**屏幕与系统音频录制**和**辅助功能**。
辅助功能没授权时，画面能看但键鼠不会生效，客户端 HUD 会显示 `MISSING ACCESSIBILITY PERMISSION`。

**升级**

```bash
bash scripts/mac/build-agent.sh                  # 自动沿用当前已安装 App 的签名身份
bash scripts/mac/start-agent.sh --virtual-display always   # 显式重启，切换到新版本
```

升级后把新的 `dist/WinMacRemoteAgent.app` 同步到 Windows 的 `dist/`，其它 Mac 就能通过
客户端的「初始化这台 Mac」拿到同一版本（它们通常没有源码，无法本地构建）。

`build-agent.sh` 的行为：
- 在临时目录完整构建并签名、验签，通过后才用原子交换替换 `dist/WinMacRemoteAgent.app`；**构建或签名失败不会破坏当前可用的 App**。
- **固定签名身份**：未指定 `CODESIGN_IDENTITY` 时沿用已安装 App 的证书；指定名称而该名称对应多张证书时直接报错，要求改用 SHA1。录屏/辅助功能授权绑定签名身份，身份变了授权就会失效。
- 不停止也不重启正在运行的进程。旧进程继续使用旧代码，直到你运行 `start-agent.sh`。
- 需要在 Mac 本机终端运行，并先解锁登录钥匙串；脚本不会索要或保存密码。

`start-agent.sh` 选项：`--port`、`--width`、`--height`、`--virtual-display auto|always|off`、`--status`（只读检查）、`--stop`（停止并移除自启）。也可用 `PORT`、`WIDTH`、`HEIGHT`、`VIRTUAL_DISPLAY` 环境变量，命令行优先。启动前会校验 App 签名，坏包不会导致正在运行的服务被停掉。

虚拟屏模式：`always` 常驻虚拟屏（无头机推荐）；`auto`（默认）仅在系统没有可采集屏时创建；`off` 不创建，适合有真实屏的机器。尺寸需为 320–8192 的偶数，改分辨率要重新运行启动脚本。

日志：`~/Library/Logs/remote-agent/agent.log`。

### 2. Windows 端

这是一个带地址簿的图形应用，不再需要记命令行参数。

```bash
cargo build --release -p win-client
./target/release/win-client.exe
```

**首次连接一台新 Mac**

1. 客户端点 **＋ 添加**，填名称、地址 `192.168.1.10:40443`、Mac 的**用户名和登录密码**。
2. 勾选"连接前自动初始化 Mac（通过 SSH）"和"记住用户名和密码"，点登录。
3. 客户端会用同一组账号通过 SSH 连上 Mac，执行：
   - 用密码解锁登录钥匙串（`security unlock-keychain`）；
   - 运行 `scripts/mac/install.sh`：构建签名、设为账户密码认证、安装登录自启并启动；
   - 日志实时显示在弹出窗口里，完成后自动切到远程桌面。
4. 以后双击设备直接连，不再走 SSH。

前提：Mac 已开启"系统设置 → 通用 → 共享 → 远程登录"，且 `~/win-mac-remote` 里已有本项目源码
（新机器需要先放一次）。首次仍要在 Mac 上批准一次录屏/辅助功能权限。

也可以不走 SSH，登录后如果连接被拒绝会提示手动执行 `bash scripts/mac/install.sh`。

如果 Mac 端**没有**设置账号（走客户端证书白名单），就不需要用户名密码：
在客户端点 **本机指纹**，把显示的命令在 Mac 上执行一次（或从别的机器跑
`bash scripts/mac/authorize-client.sh <Mac 主机> <客户端指纹>`），之后双击即连。

无论哪种方式，首次连接都会自动记住该 Mac 的证书指纹，之后指纹变化会拒绝连接。

**清晰度**：连上后顶栏右侧的「显示：…」菜单里切换——显示模式（适应窗口 / 实际像素 1:1 可滚动）与画质档位
（标准 12 / 高清 20 / 超清 32 Mbps），选中项打勾，运行时立即生效。缩小显示时文字偏软属正常，1:1 最清晰。
顶栏其余低频操作收在「更多」菜单（诊断 / 更新 Mac 端 / 初始化这台 Mac），只有「详细信息」和「📁 文件」常驻；「更多 → 滚轮方向」可选 Mac 风格（自然，默认）或 Windows 风格（传统，两轴反向），保存在 `settings.json`。

**命令行直连**（自动化用）：`--addr <IP:端口> [--username <用户名>] [--password <密码>] [--bitrate 20000] [--display N] [--snapshot 文件 秒数] [--audio-dump 文件 秒数]`。

`--audio-dump` 把收到的音频写成 WAV 并打印客观指标，用于**没有耳朵也能判断音频链路**：

```bash
win-client.exe --addr 192.168.1.10 --username macuser --password <密码> \
  --audio-dump audio.wav 14
# 音频已写入 audio.wav：时长 13.84s，RMS -34.8 dBFS，峰值 -14.1 dBFS，欠载 0 次
# 判定：数据有声音且欠载正常，链路通畅。
```

判定依据：`RMS ≤ -60 dBFS` 视为静音（Mac 没在播或采集异常）；欠载次数远大于时长×10 说明缓冲不足、会断续。
该指标只能证明**音频已解码并持续送进输出设备**，无法证明扬声器没被静音或音量被调到 0。

**文件传输（会话中）**

顶栏点「📁 文件」打开右侧面板；再点「关闭文件」，或在面板里点「× 关闭」收起。

- 路径以 `/` 开头，相对 Mac 的 home：`/` 是 home 根，`/Downloads` 就是 `~/Downloads`。只允许在 home 内操作，`..` 和符号链接逃逸会被拒绝。
- 双击目录进入；双击文件下载（弹本机「另存为」）；单击选中后可用底部「↓ 下载选中」。
- **按路径下载**：面板里的输入框可直接填 Mac 路径（`/相对 home`、`~/…`、或 Mac 真实绝对路径），回车即下载。
- **文件夹**：「↑ 上传文件夹」递归上传并保留子目录；先单击选中一个目录再点「↓ 下载文件夹」可整目录下载。
- 「↑ 上传文件」支持多选，也可以把文件直接拖进面板。上传一律落到 Mac 的 `~/Downloads/wmr-incoming/`，同名不覆盖，自动加 `-1`、`-2` 等序号（扩展名保留）。
- **断点续传**：下载中断会保留 `.part` 与 `.part.size`，下次自动接着收；远端文件变了或服务端不支持时会自动重下。
- 面板底部列出传输进度与结果：完成是绿色 ✓，失败是该条红色 ✗（悬停看原因）。
- 列目录、建立下载/上传流、以及传输停滞都有超时（15 秒建流、30 秒停滞），对端没有文件服务时会直接报错，不会一直显示「读取中」。
- 文件操作各走一条独立 QUIC 双向流，不占用画面和输入通道；最多同时 4 条，超出的排队并在面板显示「排队中」。

> Mac 端与客户端要同时更新到包含文件服务的版本；旧版 agent 没有文件服务，面板会报超时。

窗口出现后**点一下窗口**让它获得焦点，键鼠才会转发。

**修饰键映射（Windows 风格）**：**Ctrl = Mac 的 Command**，**Win 键 = Control**，Alt = Option，Shift 不变。所以复制粘贴就是 `Ctrl+C` / `Ctrl+V`，`Ctrl+A` 全选、`Ctrl+Z` 撤销等也与 Windows 一致。

**快捷键**（均需先按住 Ctrl+Alt，本地处理，不会发给 Mac）

| 按键 | 作用 |
|---|---|
| `Ctrl+Alt+Q` | 退出会话，回到地址簿 |
| `Ctrl+Alt+S` | 显示/隐藏左上角统计浮层 |
| `Ctrl+Alt+1…9` | 切换被采集的显示器（主屏为 1） |

`Esc` 会正常发给 Mac，**不用来退出**。

**地址簿快捷键**（未连接、焦点在地址簿窗口时）

| 按键 | 作用 |
|---|---|
| `Ctrl+F` | 聚焦设备搜索框 |
| `↑` / `↓` | 在（过滤后的）设备列表里移动选中项 |
| `Enter` | 连接选中设备 |
| `Esc` | 清空搜索并退出输入 |

搜索框聚焦时 `Enter` 交给输入法确认候选词，不触发连接；先按 `↓` 进入列表再按 `Enter` 即可连接。

**统计浮层**显示连接状态、FPS、码率、解码/转换/上传耗时、错误数、远端分辨率、音频块与峰值。HUD 上的状态直接反映 Mac 端权限是否正常。画面流动时客户端每 10 秒还会往 `client.log` 写一条 `[perf]` 摘要（帧率、码率、各阶段耗时、解码失败累计），现场排查卡顿可直接看日志。

**断线与权限提示**

- 断线后自动重连，间隔 1、2、4、8 秒，最长 10 秒；断线期间的键鼠和剪贴板输入一律丢弃，不会在重连后重放。
- 失去焦点、断线、Mac 状态变为非正常、退出时，会先抬起所有已按下的键和鼠标键，避免 Mac 上出现卡住的修饰键。
- 允许多个客户端**同时连接并操作**同一台 Mac：每个会话各自记录按下的键，断开时只抬起自己的键。
  多人同时操作会互相干扰（鼠标跳动、按键穿插），协作时请口头协调。
- 光标形状与 Mac 同步：指针在画面上时隐藏系统光标，按热点位置绘制 Mac 当前光标（箭头 / I 形 / 手形等）；指针在顶栏、菜单或文件面板里时显示系统默认光标。
- 地址簿保存在 `%USERPROFILE%\.config\win-mac-remote\hosts.json`，与客户端身份文件同目录。勾选"记住密码"时，**密码存进 Windows 凭据管理器**（不在 `hosts.json` 里）；旧的明文密码会在启动时自动迁移。

**更新 Mac 端（会话中）**

连上以后顶栏点「更多 → 更新 Mac 端」，会用地址簿里的账号密码通过 SSH 上传本机找到的 `WinMacRemoteAgent.app`，验签后替换 `~/win-mac-remote/dist/` 下的旧包并重启服务。

- 安装包默认按 exe 位置自动查找（exe 同目录 / 同目录 `dist/` / 向上最多 4 层的 `dist/`）；也可以在对话框里点「选择安装包…」指定任意位置，选择会记住（写在地址簿的 `agent_app` 字段），点「恢复自动查找」清除。
- 选择时会校验目录里必须有 `Contents/MacOS/remote-agent` 和 `remote-agent-helper`。
- 不改认证配置、不改 LaunchAgent 的启动参数（端口、分辨率、虚拟屏设置都沿用）。
- 旧包保留为 `WinMacRemoteAgent.app.previous`，替换后验签失败会自动回滚。
- 需要地址簿里保存了该 Mac 的用户名和密码；没有时会提示，不会执行。
- 服务重启会让当前连接断开几秒，客户端自动重连。

**权限变动后自动重启服务**

macOS 把录屏授权缓存在进程内：在系统设置里授权后，不重启 agent 就一直读不到新授权（表现为 `MISSING SCREEN CAPTURE PERMISSION`，画面黑）。客户端连上后如果发现这个状态，会用地址簿里保存的账号密码通过 SSH 自动执行：

```bash
launchctl kickstart -k gui/$(id -u)/com.winmacremote.agent
```

重启后连接会自动恢复，顶栏会短暂显示“（正在重启 Mac 服务…）”。为避免反复踢掉会话，同一轮最多重试 6 次、间隔 2 分钟（约 12 分钟窗口），状态恢复为“正常”后计数清零；手动断开再连也会重置次数。授权后切回客户端窗口会立刻补一次重启（间隔 20 秒），不用干等。地址簿里没有密码时不会自动尝试，只在日志里提示一次——这时需要手动重启，或先勾选“记住密码”。

### 3. 故障处理

| 现象 | 原因与处理 |
|---|---|
| 一直 `CONNECTING` | 检查 Mac 服务（`start-agent.sh --status`）、IP 和端口、Mac 指纹是否填对、客户端指纹是否在 `authorized_clients` 里 |
| HUD 显示 `MISSING SCREEN CAPTURE PERMISSION` | 录屏权限未授或与当前签名不匹配，见下 |
| HUD 显示 `MISSING ACCESSIBILITY PERMISSION` | 辅助功能权限未授或与当前签名不匹配，画面正常但键鼠无效 |
| 画面黑或只有壁纸 | 屏幕被锁。锁屏界面属系统保护内容，采集不到；无头机必须关闭锁屏 |
| 系统设置里权限已开，却仍被拒绝 / 反复弹框 | 授权绑定的是**旧签名身份**，与当前 App 不符 |
| 文件面板一直「读取中」/ 上传没有结果 | Mac 端 agent 是旧版（不含文件服务），或改完权限后没重启 agent。重新构建并 `launchctl kickstart -k gui/$(id -u)/com.winmacremote.agent` |

**权限与签名不匹配**（开关是开的，但仍被拒绝）：授权按“bundle id + 签名证书”记录。测试机上存在多张同名自签名证书，一旦构建选错证书，旧授权就不再匹配。处理：

```bash
bash scripts/mac/start-agent.sh --stop
tccutil reset ScreenCapture com.winmacremote.probe     # 只重置本项目的录屏授权；务必带 bundle id
```

然后在系统设置里重新添加并开启 `~/win-mac-remote/dist/WinMacRemoteAgent.app`，再运行 `start-agent.sh`。辅助功能同理，用 `tccutil reset Accessibility com.winmacremote.probe`。**不要省略 bundle id**（省略会清掉所有应用的授权），也不要直接修改 TCC 数据库。助手在录屏被拒后会暂停采集请求，不会一直弹框。

## 认证方式

在 Mac 上运行 `scripts/mac/set-password.sh` 选择，切换后需重启 agent。

| 方式 | 命令 | 客户端登录 | 适用 |
|---|---|---|---|
| **macOS 账户密码** | `set-password.sh --use-account` | 填这台 Mac 的用户名 + **登录密码** | 不想另记密码；密码不落盘，经加密通道送到 agent，由系统认证栈（PAM）校验 |
| **独立远程账号** | `set-password.sh` | 填你设置的远程用户名 + 密码 | 希望与系统密码隔离；密码加盐 SHA-256 保存，文件权限 600 |
| **客户端证书白名单** | `set-password.sh --clear` | 无需账号 | 固定几台机器；只接受 `authorized_clients` 里列出的客户端指纹 |

`set-password.sh --show` 可查看当前方式。

使用**系统账户密码**时要知道：

- 它同时是解锁、sudo、钥匙串的凭据，泄露影响远大于独立密码；agent 只在本机校验、不保存，
  但客户端确实会把明文密码发过去（走 QUIC + TLS）。
- 输错会走系统自身的失败处理策略；不要拿它做暴力尝试。
- 它**不能**代替首次在 Mac 上批准录屏/辅助功能权限——那一步必须在 Mac 前端操作（或通过系统屏幕共享）。

## 已知限制

- **登录后自启，不是登录前可用**：必须已有图形会话。FileVault 解锁、系统锁屏界面处理不了；无头机需自动登录且不要求锁屏密码（测试机已满足）。登录自启本身未实测。
- **显示器休眠**：有客户端观看期间 Mac 端会唤醒显示器并保持常亮（防止 ScreenCaptureKit 停止出帧、采集卡在「等待录屏确认」），最后一个客户端断开约半分钟后释放、恢复系统节能。
- **虚拟屏使用私有 `CGVirtualDisplay` API**，macOS 升级后可能失效，升级前先验证。分辨率随客户端窗口自适应（改分辨率通过助手 exec 重建虚拟屏：旧屏随旧进程映像消失，画面会瞬断一下；只对正在采集的虚拟屏生效，看物理屏时不改）。
- **大写锁定键**：按 Windows CapsLock 会向 Mac 转一次 CapsLock 键（`IOHIDPostEvent`）。Mac 把 CapsLock 设为「切换输入法」（中文输入法默认）时，远程按 CapsLock 会切中/英输入法而不是大写锁定；需要大写锁定时在 Mac「系统设置 → 键盘 → 输入法」里关闭该映射。
- **键盘卡死兜底有限**：助手被 `kill -9` 或崩溃时，Mac 上已按下的键不会被撤销（agent 会退出并由 LaunchAgent 重启）。辅助功能权限中途丢失时，按键会在权限恢复后补发抬起。
- **卡住的修饰键只能靠真实按键清除**：若 Mac 上出现 Ctrl/Shift 卡住，用鼠标点按、或用 SSH 执行 `osascript` 都清不掉（`osascript` 没有辅助功能授权）。实测有效的办法是在客户端窗口里真实按一下再松开该键。**不要用 SSH 单独运行 `remote-agent-helper` 来测试注入**：TCC 只信任由 agent 拉起的实例，那个进程发出的按键会被系统丢弃，容易误判成链路故障。
- **未实测项**：登录自启、两块屏并存的切换与副屏鼠标偏移。中文输入、文本/图片剪贴板、光标形状与无损静帧已复测通过。
- **音频只验证到数据侧**：`--audio-dump` 能证明音频被解码并持续送进输出设备（欠载为 0），
  但无法证明 Windows 侧扬声器没有静音、系统音量为 0，或输出被切到了别的设备。
- 多客户端：每个连接各自占一路视频带宽，N 个客户端约 N 倍出口流量；输入不做仲裁，谁动谁生效。
  同一个人同时按住同一个键时，其中一方松开会让 Mac 上的该键直接抬起（HID 只有一份状态），
  所以多人协作时仍建议一次只有一人操作。
- 画面默认按窗口等比缩放，**缩小时用线性过滤，小字会略糊**；点顶栏「实际像素」可 1:1 不缩放显示（最近邻、可滚动），放大或 1:1 时也是最近邻。没有独立的全屏快捷键，仍是窗口模式。

## 参与贡献

- 缺陷与需求：用 Issue 模板提交。
- 安全问题：按 [SECURITY.md](SECURITY.md) 私密报告，不要开公开 Issue。
- 开发与提交规范：见 [CONTRIBUTING.md](CONTRIBUTING.md)；行为准则见 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。

## 许可

[MIT](LICENSE)
