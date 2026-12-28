# 更新日志

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 格式，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

## [0.4.1] - 2026-12-28

### 优化

- **没有客户端时不编无损静帧/不发光标形状**：agent 握手通过后计入会话数并向助手发 `viewers <n>`，
  会话结束自动归还；助手在 0 个观众时不做光标指纹比较、不编 PNG 静帧，第一个客户端连上时重发当前光标并补一帧静帧。
  无连接时 Mac 端不再周期性编码 1–3 MB 的整屏 PNG。
- **静帧解码移到后台线程**：整屏 PNG 解码不再占用界面线程（原来每帧静帧都会卡一下），
  队列容量 1、只保留最新一帧；应用时若已有更新的实时帧（按采集时间戳比较）则丢弃，避免跨流乱序把旧画面盖回去。
- **静帧帧头带采集时间戳**：助手写入源帧的 host clock 时间，客户端据此做乱序保护（每帧是独立流）。
- **助手改分辨率 exec 后保留观众数**：exec 前把观众数写进环境变量 `WMR_VIEWERS`，新进程启动时读回；
  agent 每个会话还会每 2 秒重发一次 `viewers <n>`（值不变时助手不记日志），避免助手重启后不再发静帧/光标。
- **光标画在最上层**：菜单/弹窗盖住画面时远端光标不会被遮住。
- 「无损静帧」客户端日志每 5 秒最多一条，避免频繁刷日志。

## [0.4.0] - 2026-12-28

### 新增

- **光标形状同步**（协议 v5，`Message::Cursor`，tag 13）：
  - 助手每 60ms 读取 `NSCursor.currentSystem`，用最小位图的像素 FNV-1a + 热点 + 尺寸做指纹，
    形状变化时把光标编码成 PNG（约 0.8–1.5 KB）连同热点、采集画面像素尺寸经 `FrameKind::Cursor`（1）
    发帧给 agent；agent 维护 watch 缓存，连上/变化时下发。
  - 客户端收到后建立光标纹理：指针在画面内且不在文件面板上时隐藏系统光标，按本地指针位置
    （热点对齐）绘制 Mac 的光标形状；断线/切换设备恢复系统默认光标。
  - 实测（116）：鼠标移入 TextEdit 文本区 → 助手输出 `23x22 热点 12,11` → 客户端在指针处画出 I 形光标；
    移出恢复箭头。
- **无损静帧（4:4:4 全色度清晰度）**：
  - 屏幕采集从 `420v` 改为 **BGRA**（VideoToolbox 编码时内部转 4:2:0，实时画面行为不变），
    画面静止约 0.6s 后把最后一帧 BGRA 编码成 **PNG 静帧**（`FrameKind::Still` = 6，帧头宽高 + PNG），
    客户端用内置 PNG 解码直接替换当前画面缓冲（下一帧 H.264 到达时照常覆盖）。
    静态文字/代码是逐像素无损（4:4:4 全色度），不再受 4:2:0 与码率限制。
  - 与上次静帧相比只有细微变化（如光标闪烁，差异字节 < max(256, 总字节/20000)）时不重复发 PNG；
    编码失败或 PNG > 8MB 时退回高码率 H.264 关键帧（24 Mbps），保证兼容。
  - 实测（116）：1280×768 PNG ≈ 1.05 MB、1920×1080 ≈ 2.8 MB；`client.log` 记录「无损静帧：WxH（KB）」，
    静止期间不再重复编码，画面变化后会重新补一帧无损静帧；实时帧在 BGRA 采集下颜色正常。
  - **4:4:4 面向的说明**：实测 VideoToolbox 在 macOS 26 只接受 10-bit 4:4:4 输入编码 HEVC 4:4:4
    （SPS `chroma_format_idc=3`），8-bit 444/BGRA 会被转成 4:2:0；而 Windows 端现有纯 Rust 解码
    （openH264）不支持 HEVC/4:4:4，Media Foundation HEVC 也只解 Main/Main10 4:2:0。
    因此实时视频仍是 H.264 4:2:0，静止画面改用无损 PNG 静帧达到 4:4:4/无损清晰度。
- **协议 v5**：`PROTOCOL_VERSION` 4→5，新增 `Message::Cursor(CursorShape)` 与 `FrameKind::Still`。
  旧 0.3.x 客户端与 0.4.0 Mac 端互不兼容，需两端一起更新（14 台 Mac 已部署 0.4.0）。

## [0.3.4] - 2026-12-23

### 修复

- **初始化已有 Mac 端时仍重复安装/报错**：`初始化这台 Mac` 与「连接前自动初始化」之前不检查目标机状态，
  即使 Mac 上已装着能用的 agent 也会重走安装；只装过成品的 Mac 会在源码模式报「只有成品 App…」。
  现在初始化前先 SSH 探测 `~/win-mac-remote/dist/WinMacRemoteAgent.app` 与 LaunchAgent：
  - 已安装且协议匹配（`--version` 含 `协议 v4`）、服务在运行：**跳过初始化直接连接**（不会重启服务，不踢掉其他会话）；
  - 协议匹配但服务没跑：用 `launchctl bootstrap/kickstart`（或 `start-agent.sh`）拉起后跳过安装；
  - 协议不匹配（旧版本）：才继续走“上传成品/源码构建”流程更新；
  - 未安装：按原流程安装。
  初始化成功/跳过的结果会写入客户端日志；错误本身已说明缺什么时，不再叠加「请确认已开启远程登录」的泛化提示。

## [0.3.3] - 2026-12-23

### 修复

- **远程初始化报「退出码 127」无上下文**：另一台 Windows 的客户端 exe 旁没有 `WinMacRemoteAgent.app` 时会回退到
  「上传源码现场构建」，而只装了成品 App 的 Mac（`~/win-mac-remote` 下只有 `dist/` 与残留的 `install.sh`，
  没有 `build-agent.sh`、`crates/`、`~/.cargo/bin/cargo`）在执行 `bash install.sh` 时找不到脚本，shell 返回 127，
  stderr 不含“错误/失败”字样被过滤掉，只剩「远程初始化失败（退出码 127）」。
  - 源码模式改为先 SSH 逐项预检（`install.sh` / `build-agent.sh` / `crates` / `cargo`），缺项直接报
    「只有成品 App，没有可用于源码构建的仓库/工具链（缺少：…）」并提示把 `WinMacRemoteAgent.app`
    放到客户端同目录（或设置 `agent_app`）后重试。
  - 初始化失败且没有中文错误行时，兜底附带最后两行原始输出（例如 `bash: ...: No such file or directory`）。
  - `find_app_bundle` 额外查找 exe 同目录的 `dist-share/` 以及当前工作目录的 `WinMacRemoteAgent.app`。

## [0.3.2] - 2026-12-23

### 新增（功能补齐）

- **虚拟屏分辨率自适应**：客户端按窗口视频区的物理像素（16 对齐、640..3840 × 480..2160）在连接 Hello 与窗口尺寸稳定 600ms 后请求分辨率；agent 校验后转给助手；助手用 `execv` 把自身换成带新 `--width/--height` 的同进程（旧虚拟屏随旧进程映像清理，管道保持、QUIC 会话不断）。只在正在采集自有虚拟屏时生效；`--snapshot`/`--audio-dump` 自动化模式不参与。实测 1280×800 窗口 → 1280×768，拉到 1700×1000 → 1680×912。
- **显示器列表与切换**：助手发 DisplayList 帧 → agent 维护并下发 `Message::Displays`（新 tag 12）；客户端「显示」菜单在 >1 块屏时出现「显示器」分组，点击发 `SelectDisplay`；连接时不再无条件发 `SelectDisplay(0)`（避免虚拟屏重建后选到旧屏）。新增协议消息 `ResizeVirtualDisplay`（tag 11）。
- **静帧精修**：画面静止约 0.6s 后复用最后一帧 live 像素缓冲强编一帧关键帧，码率临时提到 max(2×, 24 Mbps) 并在回调里恢复；静止期间只补一次，画面变化后重置（用最后一帧缓冲而非 SCScreenshotManager：后者会让 SCStream 再吐一帧导致循环触发）。
- **图片剪贴板（PNG 双向）**：助手剪贴板帧/命令带格式字节（0=UTF-8，2=PNG），图片读 PNG（或 TIFF/NSImage 转 PNG），写入用 `NSPasteboard.setData(.png)`；agent 按 `ClipFormat` 转发 `Message::Clipboard`；客户端内置极简 PNG 编解码（flate2，解 filter 0..4、RGB/RGBA）并用 `arboard` 读写图片，FNV-1a 指纹防回环，上限 8 MB。实测 Mac→Win 96×48 PNG ↔ Windows DIB 96×48 32bpp；Win 80×40 位图 → Mac PNGf 303 字节。
- **音频压缩（Opus）**：新增 crate `audiocodec`（纯 Rust `opus-pure`：48 kHz s16le ↔ 20ms Opus 包，96 kbps ≈ PCM 的 1/16，带能量比单测）。agent 在读取助手 PCM 的线程里按声道缓冲 20ms 编码，客户端网络线程按 `FrameKind::Audio` 解码后送 `AudioSink`。实测 `--audio-dump`：6.86s、RMS −38.3 dBFS、峰值 −10.5 dBFS、欠载 0。

### 修复

- **会话空闲 CPU 占满一个核心**：客户端在连接状态下每帧无条件 `request_repaint()` 空转（实测空闲 102%）。
  改为事件驱动：网络线程发出视频帧/状态/文件进度事件时 `request_repaint()`，界面只保留 250ms 低频定时刷新
  （统计数字与 400ms 剪贴板轮询）；空闲 CPU 实测 102% → 1.8%。
- **Mac 端旧系统兼容**：arm64 助手编译补 `-target arm64-apple-macos14.0`（此前未指定，按构建机 macOS 26 默认值编译，新 Foundation API 链接了 `libswift_DarwinFoundation1`，在 macOS 15.x 上起不来；修复后 14 台全部恢复正常，macOS 15.7 与 Intel 机器抽测快照通过）。
- **稳定性验证与修复记录**（`docs/plans/2026-12-23-stability-verification.md`）：
  - `kill -9` agent+helper：<1s 由 launchd 拉起（新 pid），客户端自动重连并恢复画面
  - LaunchAgent `bootout`/`bootstrap`（模拟登录加载，RunAtLoad/KeepAlive）：正常起服务并拉起助手
  - 双客户端并发（2 路 1920×1080）：均正常出图，agent 6% CPU / RSS 30MB，helper 41MB
  - 10 分钟连接浸泡采样：RSS 稳定（agent 30MB / helper 41MB），无断线/错误
  - 其余 13 台 Mac 已升级到 0.3.1（127 为旧进程残留，已重启；现全部 14 台统一版本）

### 新增

- **大写锁定（CapsLock）同步**（协议 v4）：egui 不派发 CapsLock 事件，客户端改用 `GetKeyState(VK_CAPITAL)`
  轮询 Windows 大写锁状态，连接首帧与每次变化按**绝对开关**发送 `InputEvent::CapsLock{on}` → agent → 助手。
  助手实测发现 CGEvent 合成 CapsLock 在 macOS 26 无效（多种 flags/source/flagsChanged 均无效）、`IOHIDSetModifierLockState` 也无效，
  改用 `IOHIDPostEvent(NX_SYSDEFINED, NX_KEYTYPE_CAPS_LOCK)`（C 层 `VDPostCapsLock`）作为真实 CapsLock 按键；
  按 `combinedSessionState` 的 `maskAlphaShift` 决定是否发送并读回结果写日志。
  若系统把 CapsLock 绑定为“切换输入法”（macOS 中文输入法默认），按键会切换中/英输入法而不是大写锁：
  助手记住这次切了输入法，Windows 侧再按一次（目标关）时补发一次按键切回原输入法；需要大写锁定时请在 Mac 输入法设置里关闭该映射。
  `PROTOCOL_VERSION` 3→4（旧 0.3.1 客户端与 0.3.2 Mac 端互不兼容，需同时更新；14 台 Mac 已全部部署 0.3.2 并验签）。

## [0.3.1] - 2026-12-18

### 新增

- **版本号对齐与不一致提示**：工作区版本统一为 `0.3.1`（此前一直是 `0.1.0`，与发版号脱节，Mac 端 Welcome 里回报的 `agent_version` 也不对）。
  - 客户端读取 `Welcome.agent_version`；与本机版本不一致时顶栏显示琥珀色胶囊「Mac 端 vX.Y.Z」（悬停说明，点击可走「更新 Mac 端」）
  - 「更多」菜单顶部常显「客户端 vX · Mac 端 vY」；「详细信息」浮层显示「客户端 / Mac 端 / 协议」版本行
  - 客户端 Hello 的 `client_name` 带上版本（`win-client/0.3.1`，不改协议格式）；Mac 端日志打印自身版本与对端 Hello
  - 不连接也能看客户端版本：地址簿左栏底部常显「客户端 v0.3.1 · 协议 v3」，窗口标题为「WinMacRemote v0.3.1」
  - 客户端 `--version`、Mac 端 `remote-agent --version` 可查版本与协议号
  - `scripts/build.sh` 构建前校验 `Cargo.toml` 版本 = CHANGELOG 最新版本，防止再脱节

### 变更

- 地址簿右侧中央区不再空荡荡：
  - 铺一层很淡的点阵底纹（14px 网格、低透明度），留白看起来是有意设计
  - 选中设备时：详情卡下方加「小贴士」卡（`Ctrl+Alt+Q` 退出、`Ctrl+Alt+S` 统计、顶栏「文件」传文件/拖拽上传），两张卡等宽 380、整体垂直居中
  - 未选中时：标题下加「连接前确认」三条（同网、开启远程登录、首次授权屏幕录制与辅助功能），整体垂直居中
  - 左侧列表 IP 命名的设备不再重复显示「用户 h3d」，单行 44px；有自定义名称才显示「地址 · 用户」副行

- 会话页顶栏重做（进入会话后的上方条）：
  - 顶栏高度收紧为 44px 左右（内边距 7），面板改为纯白底；去掉「断开 / 详细信息 / 更多 / 显示 / 文件」一圈描边按钮，统一为**浅底无描边胶囊**（悬停加深），分组间去掉竖线改为 10px 间距
  - 状态改为**胶囊**：绿色圆点 + 文字 + 浅绿底（异常为橙点橙字浅橙底），不再只靠彩色文字；重启提示去掉括号
  - 统计（fps / Mbps / ms）降为 12px 弱色，不抢注意力
  - 地址簿顶栏的「+ 添加」「本机指纹」同步换成同一套胶囊，两页顶栏一致

- 地址簿 UI 梳理（去掉模板化的“AI 味”）：
  - 设备行去掉无意义的“首字圆点头像”和只靠颜色区分的绿点；“地址/名称”不再重复两遍（IP 命名的设备第二行显示“用户 xxx”），行高 62→52
  - 首页去掉讲师式大白卡和证书说明长句，空态只留一句“从左侧选一台设备，或在上方输入地址后回车连接”；选中设备改为详情卡（名称、地址、用户名、初始化状态 + 右下主按钮「连接」）
  - 统一按钮：全部 32px 高、文字 13.5、宽度随内容（不再固定 84px 导致“+ 添加”等过宽）；顺手替换掉初始化弹窗、指纹提示里混用的默认 egui 按钮
  - 字体缺字形修正：`✓`/`✗` 在界面字体里没有字形（会显示成方框），初始化结果改为“完成：/失败：”，文件传输改用 `↑`/`↓` + 状态文字
  - 去掉按钮里的 emoji/箭头（「📁 文件」→「文件」，「← 断开」→「断开」）
  - 全局正文字号 15→13.5、标题 21→19，更接近桌面应用；「弱文字」对比度加深（约 5.2:1）
  - 添加/编辑设备：占位符统一为“例如：…”；按钮改到右下（取消在左、保存在右）；弹窗支持 Esc 关闭
- 文案：快速连接提示改为“端口默认 40443，回车连接”；握手超时提示改为指向顶栏「更多 → 初始化这台 Mac」

## [0.3.0] - 2026-12-18

### 新增

- 顶栏「更多 → 滚轮方向」可选 **Mac 风格（自然，默认，与之前一致）** 或 **Windows 风格（传统，两轴反向）**；
  选择保存到 `~/.config/win-mac-remote/settings.json`，重启客户端后保留。当前选中项打勾。

## [0.2.12] - 2026-12-18

### 变更

- 顶栏按钮精简（原本 6 个按钮随功能增加越来越挤）：
  - **「显示：适应窗口 / 实际像素 ▼」** 下拉菜单：显示模式（适应窗口 / 实际像素 1:1）与画质档位（标准 / 高清 / 超清），当前项自绘对勾
  - **「更多 ▼」** 菜单：诊断、更新 Mac 端、初始化这台 Mac（未连接时）
  - 常驻按钮只留「详细信息」与「📁 文件」；以后新增档位/操作只加菜单项，顶栏不再变长
- 顶栏视觉精修（参考 Modern Web Guidance 的菜单/工具栏建议）：下拉触发器文字 13.5px、
  尾部小三角缩为 8.5px 弱色（不再用 14px 的 ▼）；菜单项统一 32px 高、圆角 8、浅灰悬停底；
  分组标题小号弱色；显示项改为「左侧固定勾选列 + 标签 + 右侧弱色提示（等比缩放 / 1:1 · 可滚动 / 12 Mbps）」，
  去掉「（等比缩放）」「标准 · 12 Mbps」这类挤在标签里的说明。
- 下拉箭头改用字体里有的 ▼（▾ 会显示成方框）；对勾用线条自绘（✓ 在界面字体里缺字形）
- 13 台 Mac 重新统一关闭「点按墙纸以显示桌面」：实测 127（macOS 26.6.1）上该功能坏的——点壁纸既不隐藏也不恢复，
  应用藏起来后点壁纸带不回来；116（26.6.2）正常。为避免再出现“点桌面应用消失、回不来”，全部设
  `EnableStandardClickToShowDesktop=false` 并以 `killall WindowManager` 立即生效；127 上测试改动的 `HideDesktop` 已恢复。

## [0.2.11] - 2026-12-18

### 修复

- Intel Mac 上初始化/更新 Mac 端「不生效」：`WinMacRemoteAgent.app` 以前只有 arm64 切片，x86_64 的 Mac 上
  `remote-agent` 直接 `bad CPU type` 退出（LaunchAgent 反复拉起失败）。构建脚本现在同时编译 arm64 与 x86_64
  并 `lipo` 成 universal 包；已重新构建并部署到 192.168.12.171（Intel i7，macOS 15.7.9），状态 ok、画面正常。

## [0.2.10] - 2026-12-18

### 修复

- 连接后有时约 10 秒内无法操作：Mac 端采集刚启动/重启或还没出帧时状态为「等待 Mac 端确认录屏授权」，
  客户端把该状态下所有输入都丢弃了。现在这个状态下输入照常发送（输入注入与画面采集无关）；
  只有权限缺失、锁屏等真正异常的状态才拦输入并释放按键。

## [0.2.9] - 2026-12-17

### 修复

- 「实际像素」模式下在 Mac 应用里滚动时，客户端视图（画面/后面的桌面）也跟着滚：
  滚轮同时被界面滚动区域和发给 Mac 的通道消费。现在实际像素模式下滚轮只发给 Mac，
  客户端视图用拖动滚动条移动。

## [0.2.8] - 2026-12-17

### 修复

- 「实际像素」模式下拖动 Mac 窗口时，整个视图会跟着滚（界面里的滚动区域默认启用“拖动滚动”）：
  现在拖动画面不会再滚动视图，只有滚动条本身能滚。

### 变更

- 顶栏按钮改为显示当前状态：**「模式：适应窗口」/「模式：实际像素」**，点击切换，不再让人误读为“点击后会变成什么”。

## [0.2.7] - 2026-12-17

### 修复

- 拖动窗口/滚动条时按下的位置可能错位（甚至误点到桌面）：v0.2.6 把按下延迟了 120ms，
  期间鼠标移动会让按下落在移动之后的位置。现在每次点击先确保一次移动、隔 30ms 再按下；
  延迟期间指针一动（说明在拖）就立刻按下，按下与松开之间至少隔 60ms。

## [0.2.6] - 2026-12-17

### 修复

- 同位置连续点击（例如点一下远程桌面藏起窗口、再点一下想收回来）在客户端发不出有效点击：
  Mac 端需要「移动」和「按下」之间隔一小会儿。客户端现在在同位置点击时先补发一次移动、
  约 120ms 后再按下，并保证按下与松开之间至少隔 60ms。实测：点桌面藏窗口，再点同位置可收回。

### 变更

- v0.2.5 曾在 13 台 Mac 上关闭「点按墙纸以显示桌面」，现恢复为 macOS 默认（开启）：配合上面的修复，
  点桌面会收起窗口、再点一次恢复。不想要这个行为仍可按手册里的命令关闭。

## [0.2.5] - 2026-12-17

### 变更

- 13 台 Mac 关闭系统的「点按墙纸以显示桌面」（`EnableStandardClickToShowDesktop = false`）：
  之前点一下远程桌面，所有打开的窗口会被系统藏起来，看起来像“应用不见了”。

## [0.2.4] - 2026-12-15

### 修复

- **彻底修复**文件面板打开时键鼠漏给 Mac：面板改为先占右侧空间，画面只使用剩余区域，
  两者不再重叠；上一版的“指针在面板内不转发”作为第二道保险保留。
  实测：点选文件后在面板内上下滚动，Mac 侧不再收到滚轮与指针移动。

## [0.2.3] - 2026-12-14

### 修复

- 文件面板打开时，在面板里滚动/点击/移动鼠标会漏给 Mac（面板是盖在画面上的，指针仍算在画面矩形内）。
  这一版先加了“指针位于面板范围时不转发”的过滤，但画面与面板仍重叠，动画与光标位置滞后的情况下仍可能漏。

## [0.2.2] - 2026-12-14

### 新增

- 地址簿顶栏改为「快速连接」：标题不再与窗口标题重复，输入框占位符改为 `Mac 机器 IP，如 192.168.1.10`
  （端口默认 40443，可省略），地址框内按 `Enter` 直接连接，打开地址簿时输入框自动获得焦点。

### 变更

- 未填地址时「连接」按钮显示为灰色；地址先规范化再匹配地址簿，省略端口也能命中已保存的设备。
- 地址框有焦点时，列表的 `Enter` 不再同时触发，避免误连选中的设备。

## [0.2.1] - 2026-12-14

### 新增

- 顶栏「实际像素」：1:1 原始像素显示、不缩放，小字最清晰，窗口放不下时可滚动。
- 顶栏「画质」档位：标准 12 Mbps / 高清 20 Mbps / 超清 32 Mbps，运行时切换并立即生效。

### 变更

- 画面放大或 1:1 时改用最近邻过滤（像素更锐利），缩小时仍用线性过滤。

## [0.2.0] - 2026-12-14

### 新增

- 文件传输：按路径下载（支持 `/相对 home`、`~/`、Mac 真实绝对路径）。
- 文件传输：文件夹上传与下载（保留子目录结构，进度按总字节聚合）。
- 文件传输：下载断点续传（保留 `.part` 与 `.part.size`，远端变化或服务端不支持时自动重下）。
- 文件传输：并发上限 4 条，超出的排队并在面板显示「排队中」。
- 地址簿密码改存 Windows 凭据管理器，`hosts.json` 不再落明文；旧明文密码启动时自动迁移。

### 变更

- 文件面板改为 iOS 扁平风格：分组浅灰背景、白色圆角卡片、蓝色强调、44pt 行高、细分隔线。
- 文件操作排队与开始会写入 `client.log`，便于确认并发上限。

### 修复

- 上传任务在传输列表里显示完整 Windows 路径（现只显示文件名）。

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

[0.4.1]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.4.1
[0.4.0]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.4.0
[0.3.4]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.3.4
[0.3.3]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.3.3
[0.3.2]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.3.2
[0.3.1]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.3.1
[0.3.0]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.3.0
[0.2.12]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.12
[0.2.11]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.11
[0.2.10]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.10
[0.2.9]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.9
[0.2.8]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.8
[0.2.7]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.7
[0.2.6]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.6
[0.2.5]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.5
[0.2.4]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.4
[0.2.3]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.3
[0.2.2]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.2
[0.2.1]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.1
[0.2.0]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.2.0
[0.1.0]: https://github.com/dellkeji/win-mac-remote-desktop/releases/tag/v0.1.0
