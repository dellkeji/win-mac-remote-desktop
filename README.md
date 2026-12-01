# Win → Mac 远程桌面（内部自研）

Windows 控制 Mac 的低延迟远程桌面。组内几个人使用，局域网 / 公司 VPN 内直连，无服务端。
目标机器是**没有显示器的 Mac Studio**：Mac 端自己创建并常驻一块虚拟显示器。

设计文档：

- [自研设计方案](docs/plans/2026-11-27-win-mac-remote-desktop-design.md)
- [方案对比与决策记录](docs/plans/2026-11-27-mac-remote-access-options.md)
- [M0 验证结果](docs/plans/2026-11-27-m0-results.md)

## 当前状态

**局域网 MVP：核心链路已在真机实测通过。**

| 能力 | 状态 |
|---|---|
| 无头虚拟屏 → 采集 → H.264 硬编 → QUIC → Windows 解码显示 | **已实测**（真实桌面画面，解码失败 0） |
| 证书互相固定、客户端授权名单 | **已实测** |
| 键盘、鼠标注入（Windows → Mac） | **已实测**：客户端点击使 Mac 应用获得焦点，输入后 Mac 文档正文确认为 `hello world` |
| 断线/崩溃恢复 | **已实测**：强杀助手后 launchd 拉起整条链（runs=2）、重建虚拟屏、客户端自动重连、无残留修饰键 |
| 权限状态回传到客户端 | **已实测**：辅助功能未授权时 Windows 浮层显示 `MISSING ACCESSIBILITY PERMISSION`，授权后自动变 `STATUS OK`（无需重启） |
| 中文输入（Mac 端输入法组字）、文本剪贴板（双向）、滚轮、右键 | 此前版本已实测；本次改版未复测 |
| 系统声音回传 | 已实现，收到音频块；**有声播放未验证** |
| 输入释放（失焦/断线/退出）、统计浮层、Ctrl+Alt 热键、中键、本地光标 | 已实现，单元与集成测试通过；Mac 端未逐个项目手工验证 |
| 单控制会话 | 已实现，单元测试通过 |
| 登录自启 | 已配置；**未实测**（需重启 Mac，见“已知限制”） |
| 多显示器切换 | 单块虚拟屏下的重建已实测；**两块屏并存时的切换与副屏鼠标偏移未验证** |

暂不做：文件传输、光标形状同步、HEVC 4:4:4（Windows 缺 HEVC 解码器，需装商店“HEVC 视频扩展”或改用 FFmpeg/NVDEC）、Opus 音频。

## 工程结构

```text
crates/
  proto/        控制消息编解码（手写二进制，无 protoc 依赖）
  keymap/       Windows 扫描码 → macOS 虚拟键码
  transport/    QUIC 传输：证书固定、可靠通道、视频单向流
  mac-agent/    Mac 端进程（仅 macOS 编译，Windows 上为空 crate）
  win-client/   Windows 客户端
spikes/         Mac 采集编码助手（Swift）、虚拟显示器封装（Objective-C）、验证探针
scripts/mac/    构建、签名、安装与启动脚本
docs/plans/     设计与决策文档
```

构建与测试：

```bash
cargo build --workspace
cargo test --workspace
```

`mac-agent` 的全部代码在 `#[cfg(target_os = "macos")]` 下，非 macOS 上编译为空 crate。

## 使用

### 1. Mac 端部署

前提：Xcode 命令行工具；Mac 已自动登录到图形桌面（无头机必须关闭锁屏，见“已知限制”）。

**首次**

```bash
# 1) 创建固定签名证书（只需一次；需要登录钥匙串密码）
KEYCHAIN_PASSWORD=<登录密码> bash scripts/mac/create-signing-identity.sh

# 2) 在 Mac 本机终端构建（必须是本机终端，SSH 下钥匙串无法授权 codesign）
security find-identity -v -p codesigning        # 记下 WinMacRemote Self-Signed 的 40 位 SHA1
CODESIGN_IDENTITY=<SHA1> bash scripts/mac/build-agent.sh

# 3) 授权 Windows 客户端（指纹见下文第 2 节）
mkdir -p ~/.config/win-mac-remote
echo <客户端指纹> >> ~/.config/win-mac-remote/authorized_clients

# 4) 无头 Mac：创建固定 1920×1080 虚拟屏，登录后自启、崩溃后自动恢复
bash scripts/mac/start-agent.sh --port 40443 --virtual-display always --width 1920 --height 1080
```

随后在“系统设置 → 隐私与安全性”里为 **WinMacRemoteAgent** 授予**屏幕与系统音频录制**和**辅助功能**。
辅助功能没授权时，画面能看但键鼠不会生效，客户端 HUD 会显示 `MISSING ACCESSIBILITY PERMISSION`。

**升级**

```bash
bash scripts/mac/build-agent.sh                  # 自动沿用当前已安装 App 的签名身份
bash scripts/mac/start-agent.sh --virtual-display always   # 显式重启，切换到新版本
```

`build-agent.sh` 的行为：
- 在临时目录完整构建并签名、验签，通过后才用原子交换替换 `dist/WinMacRemoteAgent.app`；**构建或签名失败不会破坏当前可用的 App**。
- **固定签名身份**：未指定 `CODESIGN_IDENTITY` 时沿用已安装 App 的证书；指定名称而该名称对应多张证书时直接报错，要求改用 SHA1。录屏/辅助功能授权绑定签名身份，身份变了授权就会失效。
- 不停止也不重启正在运行的进程。旧进程继续使用旧代码，直到你运行 `start-agent.sh`。
- 需要在 Mac 本机终端运行，并先解锁登录钥匙串；脚本不会索要或保存密码。

`start-agent.sh` 选项：`--port`、`--width`、`--height`、`--virtual-display auto|always|off`、`--status`（只读检查）、`--stop`（停止并移除自启）。也可用 `PORT`、`WIDTH`、`HEIGHT`、`VIRTUAL_DISPLAY` 环境变量，命令行优先。启动前会校验 App 签名，坏包不会导致正在运行的服务被停掉。

虚拟屏模式：`always` 常驻虚拟屏（无头机推荐）；`auto`（默认）仅在系统没有可采集屏时创建；`off` 不创建，适合有真实屏的机器。尺寸需为 320–8192 的偶数，改分辨率要重新运行启动脚本。

日志：`~/Library/Logs/remote-agent/agent.log`。

### 2. Windows 端

```bash
cargo build --release -p win-client
./target/release/win-client.exe --print      # 打印本机客户端指纹，填到 Mac 的 authorized_clients
./target/release/win-client.exe --addr <Mac IP>:40443 --expect <Mac 端指纹> [--bitrate 20000] [--display N]
```

Mac 端指纹在 agent 日志开头（`agent 指纹：…`）。`--bitrate` 单位 kbps，默认 12000；`--display` 选启动时的显示器（从 0 起）。

窗口会立即出现并显示连接状态，不再等握手完成。**点一下窗口**让它获得焦点后才会转发键鼠。

**快捷键**（均需先按住 Ctrl+Alt，本地处理，不会发给 Mac）

| 按键 | 作用 |
|---|---|
| `Ctrl+Alt+Q` | 退出客户端 |
| `Ctrl+Alt+S` | 显示/隐藏左上角统计浮层 |
| `Ctrl+Alt+1…9` | 切换被采集的显示器（主屏为 1） |

`Esc` 会正常发给 Mac，**不再用来退出**。

**统计浮层**显示连接状态、FPS、码率、解码耗时、错误数、远端分辨率。断线或 Mac 端权限异常时即使关闭了统计浮层也会显示原因。

**断线与权限提示**

- 断线后客户端自动重连，间隔 1、2、4、8 秒，最长 10 秒；断线期间的键鼠和剪贴板输入一律丢弃，不会在重连后重放。
- 失去焦点、断线、Mac 状态变为非正常、退出时，客户端会先抬起所有已按下的键和鼠标键，避免 Mac 上出现卡住的修饰键。
- Mac 端同一时间只接受**一个**控制连接；第二个连接会被拒绝，客户端会不断重试直到前一个断开。
- 画面里本地鼠标指针是普通箭头，**不随 Mac 上的光标形状变化**（例如文本框里不会变成 I 形）。

### 3. 故障处理

| 现象 | 原因与处理 |
|---|---|
| 一直 `CONNECTING` | 检查 Mac 服务（`start-agent.sh --status`）、IP 和端口、Mac 指纹是否填对、客户端指纹是否在 `authorized_clients` 里 |
| HUD 显示 `MISSING SCREEN CAPTURE PERMISSION` | 录屏权限未授或与当前签名不匹配，见下 |
| HUD 显示 `MISSING ACCESSIBILITY PERMISSION` | 辅助功能权限未授或与当前签名不匹配，画面正常但键鼠无效 |
| 画面黑或只有壁纸 | 屏幕被锁。锁屏界面属系统保护内容，采集不到；无头机必须关闭锁屏 |
| 系统设置里权限已开，却仍被拒绝 / 反复弹框 | 授权绑定的是**旧签名身份**，与当前 App 不符 |

**权限与签名不匹配**（开关是开的，但仍被拒绝）：授权按“bundle id + 签名证书”记录。测试机上存在多张同名自签名证书，一旦构建选错证书，旧授权就不再匹配。处理：

```bash
bash scripts/mac/start-agent.sh --stop
tccutil reset ScreenCapture com.winmacremote.probe     # 只重置本项目的录屏授权；务必带 bundle id
```

然后在系统设置里重新添加并开启 `~/win-mac-remote/dist/WinMacRemoteAgent.app`，再运行 `start-agent.sh`。辅助功能同理，用 `tccutil reset Accessibility com.winmacremote.probe`。**不要省略 bundle id**（省略会清掉所有应用的授权），也不要直接修改 TCC 数据库。助手在录屏被拒后会暂停采集请求，不会一直弹框。

## 已知限制

- **登录后自启，不是登录前可用**：必须已有图形会话。FileVault 解锁、系统锁屏界面处理不了；无头机需自动登录且不要求锁屏密码（测试机已满足）。登录自启本身未实测。
- **虚拟屏使用私有 `CGVirtualDisplay` API**，macOS 升级后可能失效，升级前先验证。分辨率固定，不随客户端窗口变化。
- **键盘卡死兜底有限**：助手被 `kill -9` 或崩溃时，Mac 上已按下的键不会被撤销（agent 会退出并由 LaunchAgent 重启）。辅助功能权限中途丢失时，按键会在权限恢复后补发抬起。
- **卡住的修饰键只能靠真实按键清除**：若 Mac 上出现 Ctrl/Shift 卡住，用鼠标点按、或用 SSH 执行 `osascript` 都清不掉（`osascript` 没有辅助功能授权）。实测有效的办法是在客户端窗口里真实按一下再松开该键。**不要用 SSH 单独运行 `remote-agent-helper` 来测试注入**：TCC 只信任由 agent 拉起的实例，那个进程发出的按键会被系统丢弃，容易误判成链路故障。
- **未实测项**：登录自启、两块屏并存、有声播放、中文输入与剪贴板在本次改版后的复测。
- 单人使用：同一时间只允许一个控制连接。
- 全屏 1:1 模式未做，目前是自适应工作区的窗口模式；画面按窗口缩放，非整数缩放时小字会略糊。
