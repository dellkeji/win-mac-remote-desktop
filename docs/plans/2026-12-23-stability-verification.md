# 稳定性验证记录（0.3.2）

- 日期：2026-12-23
- 目的：补齐 README「已知限制/未实测」与验收指标的欠账，优先排除影响稳定性的问题。
- 测试机：192.168.15.116（Apple M3 Ultra，macOS 26.6.2，Virtual Display 1920×1080）、192.168.15.127（构建机，macOS 26.6.1）、192.168.12.171（Intel，macOS 15.7.9）。

## 结果汇总

| 项 | 结果 | 备注 |
|---|---|---|
| 会话空闲 CPU | 修复前 **102%**（约 1 个核心）→ 修复后 **1.8%** | 根因：连接态每帧无条件 `request_repaint()` 空转。改为网络线程事件唤醒 + 250ms 低频定时（统计/剪贴板轮询）。实测 11.6 分钟累计 CPU 23.9s（≈3.4% 平均，含交互/截屏） |
| 客户端内存 | 空闲 WS 约 146–152 MB（11.6 分钟无增长） | `win-client.exe` 单进程 |
| `kill -9` agent + helper | <1s launchd 拉起新 pid（agent+helper）；客户端自动重连并恢复画面 | 日志：`waitingForScreenApproval → ok`、`收到 Hello：协议 v4，客户端 win-client/0.3.2` |
| LaunchAgent `bootout` / `bootstrap` | 正常起服务并拉起助手（RunAtLoad / KeepAlive 生效） | **真实重启/登录后自启仍未实测**（需要重启 Mac，本轮未做） |
| 双客户端并发 | 2 路 `--snapshot` 同时连 116，均输出 1920×1080 快照 | agent 6.1% CPU / RSS 29.6MB，helper 41.2MB |
| 连接浸泡 10 分钟（30 次采样，每 20s） | agent RSS 恒定 30MB（ps 累计平均 CPU 3.5%）；helper RSS 恒定 41MB（1.2%）；`launchctl` status 始终 0 | 无断线、无错误、无内存增长 |
| Windows CapsLock 同步 | 见下节 | 协议 v4 |
| 双屏并存 | **仍未验证** | 测试机只有单块显示器（物理或虚拟），无双显示器硬件 |
| 音频真实出声 | 仍未用耳朵确认 | 仅数据侧验证（`--audio-dump` 欠载 0） |

## 大写锁定（CapsLock）同步

- egui 不派发 CapsLock 键事件。客户端改为轮询 `GetKeyState(VK_CAPITAL)`：连接首帧与每次变化时发 `InputEvent::CapsLock{on}`（协议 v3→v4，绝对开关）。
- Mac 端实测：
  - CGEvent 合成 CapsLock（`keyboardEventSource` + `virtualKey 0x39`，多种 flags / `flagsChanged` / 不同 source 共 5 种）在 macOS 26.6.2 上均无效；`IOHIDSetModifierLockState` 也不生效（含 root）。
  - `IOHIDPostEvent(NX_SYSDEFINED, NX_KEYTYPE_CAPS_LOCK)`（C 层 `VDPostCapsLock`，助手的 GUI 会话内）能作为一次真实的 CapsLock 按键生效。
  - 助手按 `combinedSessionState` 的 `maskAlphaShift` 判断是否需要发送；发送后读回实际状态并写日志。
  - **系统把 CapsLock 绑定为“切换输入法”时**（macOS 中文输入法默认：使用大写锁定键切换“ABC”输入模式），按键会切换输入法而不是大写锁定。助手记录一次“已切输入法”标记，Windows 侧再按一次（目标关）时补发一次按键切回原输入法，避免单向切换。若需要大写锁定，请在 Mac「系统设置 → 键盘 → 输入法」里关闭该选项，让 CapsLock 作为普通大写锁定。
- 验证（116，默认中文输入法）：Win CapsLock 关→开：Mac 输入源 `SCIM.ITABC → ABC`；开→关：`ABC → SCIM.ITABC`；再开/再关同样对称。日志：`CapsLock 设为开但大写状态未变（投递成功）…` / `CapsLock 目标关：切回原输入法（投递成功）`。
- 117/其余机器为同版本系统，未逐台手工按 CapsLock；`remote-agent-helper --version` 与胶囊显示确认 14 台均为 0.3.2。

## 本轮顺带完成的部署项

- 14 台 Mac 统一升级到 **0.3.2（协议 v4）**。其中 0.3.1 阶段：12 台批量部署 + 127 旧进程重启（磁盘已是 0.3.1 但运行中仍是 12 月 13 日的旧进程）；0.3.2 阶段全部 14 台重新部署并验签。
- 171（Intel，macOS 15.7.9）部署后显示器处于睡眠（`caffeinate -u -t 3` 唤醒后 `status → ok`）；后续维护注意重启/部署后唤醒显示器或先 `caffeinate -u`。

## 待补（有意留在后续功能项）

- 双屏并存切换/副屏坐标（需要双显示器测试条件，见任务「双屏/虚拟屏分辨率自适应」）。
- 真实重启后的登录自启。
- 4:4:4 / 静帧清晰度与光标形状、图片剪贴板与音频压缩（功能项 #48 / #50）。
