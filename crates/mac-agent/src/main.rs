//! Mac 端 agent：QUIC 服务 + 拉起采集编码助手 + 把客户端输入注入系统。
//!
//! 运行前提：
//!   - 必须在 GUI 会话里运行（LaunchAgent），否则拿不到 WindowServer
//!   - 已授予录屏与辅助功能权限（`com.winmacremote.probe` 或正式 bundle id）
//!
//! 用法：
//!   remote-agent --helper <路径> [--port 40443] [--dir ~/.config/win-mac-remote]
//!
//! 授权客户端：把客户端指纹写进 `<dir>/authorized_clients`，每行一个。

use anyhow::{anyhow, bail, Context, Result};
use keymap::ModifierPreset;
use proto::{
    FrameHeader, FrameKind, InputEvent, Message, MouseButton, StatusReport, Welcome,
    PROTOCOL_VERSION,
};
use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use tokio::sync::watch;
use transport::{Identity, Session};

const DEFAULT_PORT: u16 = 40443;
/// 客户端连上后必须在此时间内发出 Hello，否则释放控制租约。
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

struct Options {
    dir: PathBuf,
    helper: PathBuf,
    port: u16,
    width: u16,
    height: u16,
    virtual_display: String,
}

impl Options {
    fn parse() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("读不到 HOME"))?;
        Self::parse_from(home, std::env::args().skip(1))
    }

    fn parse_from(home: PathBuf, mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut dir = home.join(".config/win-mac-remote");
        let mut helper = PathBuf::new();
        let mut port = DEFAULT_PORT;
        let mut width = 1920u16;
        let mut height = 1080u16;
        let mut virtual_display = "auto".to_owned();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--dir" => dir = PathBuf::from(args.next().context("--dir 缺少参数")?),
                "--helper" => helper = PathBuf::from(args.next().context("--helper 缺少参数")?),
                "--port" => port = args.next().context("--port 缺少参数")?.parse()?,
                "--width" => width = args.next().context("--width 缺少参数")?.parse()?,
                "--height" => height = args.next().context("--height 缺少参数")?.parse()?,
                "--virtual-display" => {
                    virtual_display = args.next().context("--virtual-display 缺少参数")?;
                }
                other => bail!("未知参数 {other}"),
            }
        }
        if helper.as_os_str().is_empty() {
            bail!("必须用 --helper 指定采集编码助手路径");
        }
        if port == 0 {
            bail!("端口必须在 1..=65535 范围内");
        }
        if !matches!(virtual_display.as_str(), "auto" | "always" | "off") {
            bail!("--virtual-display 必须是 auto、always 或 off");
        }
        for (name, value) in [("width", width), ("height", height)] {
            if !(320..=8192).contains(&value) || value % 2 != 0 {
                bail!("--{name} 必须是 320..=8192 的偶数");
            }
        }
        Ok(Self {
            dir,
            helper,
            port,
            width,
            height,
            virtual_display,
        })
    }
}

/// 采集编码助手：子进程 + 两个方向的数据通道。
struct Helper {
    handle: HelperHandle,
}

/// 可以复制给每个会话的助手句柄。
#[derive(Clone)]
struct HelperHandle {
    commands: std_mpsc::Sender<String>,
    frames: watch::Receiver<Option<Arc<Vec<u8>>>>,
    clips: tokio::sync::broadcast::Sender<String>,
    audio: tokio::sync::broadcast::Sender<Arc<Vec<u8>>>,
    status: watch::Receiver<StatusReport>,
}

/// 忙时拒绝新控制会话；持有者退出/取消/展开 panic 时自动释放。
struct ControlLease(Arc<AtomicBool>);

impl ControlLease {
    fn try_acquire(busy: &Arc<AtomicBool>) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(busy.clone()))
    }
}

impl Drop for ControlLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 只记录本控制会话已发送的 Mac 键码和左/右/中键。
/// Drop 先将全部抬起命令放进助手 FIFO，最后才由字段 Drop 交还控制权。
struct HeldState {
    commands: std_mpsc::Sender<String>,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    _lease: ControlLease,
}

impl HeldState {
    fn new(commands: std_mpsc::Sender<String>, lease: ControlLease) -> Self {
        Self {
            commands,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            _lease: lease,
        }
    }

    fn key(&mut self, code: u16, pressed: bool) -> Result<()> {
        if !pressed && !self.keys.contains(&code) {
            return Ok(());
        }
        self.commands
            .send(format!("vk {code} {}", u8::from(pressed)))?;
        if pressed {
            self.keys.insert(code);
        } else {
            self.keys.remove(&code);
        }
        Ok(())
    }

    fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let command = match button_command(button.to_wire()) {
            Some(command) => command,
            None => return Ok(()), // 不支持 Back/Forward。
        };
        let code = button.to_wire();
        if !pressed && !self.buttons.contains(&code) {
            return Ok(());
        }
        self.commands
            .send(format!("{command} {}", u8::from(pressed)))?;
        if pressed {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
        Ok(())
    }
}

fn button_command(code: u8) -> Option<&'static str> {
    match code {
        0 => Some("click"),
        1 => Some("rclick"),
        2 => Some("mclick"),
        _ => None,
    }
}

impl Drop for HeldState {
    fn drop(&mut self) {
        for code in &self.keys {
            let _ = self.commands.send(format!("vk {code} 0"));
        }
        for code in &self.buttons {
            if let Some(command) = button_command(*code) {
                let _ = self.commands.send(format!("{command} 0"));
            }
        }
    }
}

fn decode_helper_status(header: &FrameHeader, payload: &[u8]) -> Result<StatusReport> {
    if header.kind != FrameKind::Status || header.width != 0 || header.height != 0 {
        bail!("助手状态帧头异常");
    }
    match payload {
        [value] => StatusReport::from_wire(*value).context("助手状态数值异常"),
        _ => bail!("助手状态帧 body 必须恰好一个字节"),
    }
}

fn video_dimensions(data: &[u8]) -> Option<(u16, u16)> {
    let (header, payload) = FrameHeader::decode(data).ok()?;
    (header.kind == FrameKind::Video
        && header.width > 0
        && header.height > 0
        && !payload.is_empty())
    .then_some((header.width, header.height))
}

impl Helper {
    fn spawn(options: &Options) -> Result<Self> {
        let mut child = Command::new(&options.helper)
            .args([
                "--virtual-display",
                &options.virtual_display,
                "--width",
                &options.width.to_string(),
                "--height",
                &options.height.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("启动助手失败：{}", options.helper.display()))?;

        let mut stdin = child.stdin.take().context("拿不到助手 stdin")?;
        let stdout = child.stdout.take().context("拿不到助手 stdout")?;

        // 命令通道：异步侧丢字符串进来，这里写进子进程 stdin
        let (command_tx, command_rx) = std_mpsc::channel::<String>();
        std::thread::spawn(move || {
            while let Ok(line) = command_rx.recv() {
                if writeln!(stdin, "{line}").is_err() {
                    break;
                }
                let _ = stdin.flush();
            }
        });

        // 视频帧只保留最新一帧；剪贴板帧走独立广播通道，避免被视频帧覆盖
        let (frame_tx, frame_rx) = watch::channel::<Option<Arc<Vec<u8>>>>(None);
        let (status_tx, status_rx) = watch::channel(StatusReport::WaitingForScreenApproval);
        let (clip_tx, _) = tokio::sync::broadcast::channel::<String>(32);
        let clip_tx_thread = clip_tx.clone();
        // 音频块每 10ms 左右一个，客户端慢时旧块直接被广播通道丢弃，不会无限堆积
        let (audio_tx, _) = tokio::sync::broadcast::channel::<Arc<Vec<u8>>>(64);
        let audio_tx_thread = audio_tx.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut len_buf = [0u8; 4];
                if reader.read_exact(&mut len_buf).is_err() {
                    eprintln!("助手输出结束");
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len == 0 || len > 32 * 1024 * 1024 {
                    eprintln!("帧长度异常：{len}");
                    break;
                }
                let mut buf = vec![0u8; len];
                if reader.read_exact(&mut buf).is_err() {
                    eprintln!("帧数据不完整");
                    break;
                }
                match FrameHeader::decode(&buf) {
                    Ok((header, payload)) => match header.kind {
                        FrameKind::Clipboard => {
                            if let Ok(text) = String::from_utf8(payload.to_vec()) {
                                eprintln!("[clip] 收到助手剪贴板 {} 字符", text.chars().count());
                                let _ = clip_tx_thread.send(text);
                            }
                        }
                        FrameKind::Audio => {
                            let _ = audio_tx_thread.send(Arc::new(buf));
                        }
                        FrameKind::Status => match decode_helper_status(&header, payload) {
                            Ok(status) => {
                                status_tx.send_if_modified(|current| {
                                    if *current == status {
                                        false
                                    } else {
                                        *current = status;
                                        true
                                    }
                                });
                            }
                            Err(error) => {
                                eprintln!("助手状态帧异常：{error:#}");
                                break;
                            }
                        },
                        FrameKind::Video => {
                            if video_dimensions(&buf).is_some() {
                                let _ = frame_tx.send(Some(Arc::new(buf)));
                            } else {
                                eprintln!("助手视频帧无有效尺寸或数据");
                                break;
                            }
                        }
                        FrameKind::Cursor => {} // MVP 使用客户端本地箭头。
                    },
                    Err(error) => {
                        eprintln!("助手帧头异常：{error}");
                        break;
                    }
                }
            }
            // EOF 或损坏帧都是助手通道失效，不能继续接受黑屏连接。
            std::process::exit(1);
        });

        // 助手退出时不能留下“能连接却没有画面”的服务；由 launchd 重建整条链。
        std::thread::spawn(move || {
            match child.wait() {
                Ok(status) => eprintln!("采集助手已退出（{status}），agent 退出等待守护恢复"),
                Err(error) => eprintln!("等待采集助手失败：{error}"),
            }
            std::process::exit(1);
        });

        Ok(Self {
            handle: HelperHandle {
                commands: command_tx,
                frames: frame_rx,
                clips: clip_tx,
                audio: audio_tx,
                status: status_rx,
            },
        })
    }

    fn handle(&self) -> HelperHandle {
        self.handle.clone()
    }

    fn request_keyframe(&self) {
        let _ = self.handle.commands.send("keyframe".to_owned());
    }
}

fn read_authorized_clients(dir: &PathBuf) -> Result<Vec<transport::Fingerprint>> {
    let path = dir.join("authorized_clients");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).ok();
            std::fs::write(&path, "").ok();
            String::new()
        }
        Err(error) => return Err(error).context("读取 authorized_clients 失败"),
    };
    let mut fingerprints = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        fingerprints.push(transport::Fingerprint::parse_hex(line)?);
    }
    Ok(fingerprints)
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse()?;
    std::fs::create_dir_all(&options.dir)?;

    let identity = Identity::load_or_create(&options.dir)?;
    eprintln!("agent 指纹：{}", identity.fingerprint());
    eprintln!("配置目录：{}", options.dir.display());

    let allowed = read_authorized_clients(&options.dir)?;
    if allowed.is_empty() {
        eprintln!(
            "注意：还没有授权任何客户端。把客户端指纹写入 {} 后重启。",
            options.dir.join("authorized_clients").display()
        );
    }

    let helper = Helper::spawn(&options)?;
    eprintln!("采集助手已拉起：{}", options.helper.display());

    let bind: std::net::SocketAddr = format!("0.0.0.0:{}", options.port).parse()?;
    let endpoint = transport::server_endpoint(&identity, allowed, bind)?;
    eprintln!("监听 {bind}");
    let busy = Arc::new(AtomicBool::new(false));

    loop {
        let session = match transport::accept(&endpoint).await {
            Ok(session) => session,
            Err(error) => {
                eprintln!("接受连接失败：{error:#}");
                continue;
            }
        };
        let Some(lease) = ControlLease::try_acquire(&busy) else {
            eprintln!("拒绝新控制连接（已有会话）：{}", session.peer_addr());
            session.close("busy: another control session is active");
            continue;
        };
        eprintln!("客户端已连接：{}", session.peer_addr());
        helper.request_keyframe();
        let handle = helper.handle();
        // 在 spawn 前创建，任务尚未轮询就取消也能释放控制权。
        let held = HeldState::new(handle.commands.clone(), lease);
        let width = options.width;
        let height = options.height;
        tokio::spawn(async move {
            if let Err(error) = handle_session(session, handle, width, height, held).await {
                eprintln!("会话结束：{error:#}");
            }
        });
    }
}

async fn handle_session(
    mut session: Session,
    helper: HelperHandle,
    width: u16,
    height: u16,
    mut held: HeldState,
) -> Result<()> {
    let mut statuses = helper.status.clone();
    eprintln!("[session] 等待 Hello");
    // 租约在 accept 后就已持有；不发 Hello 的连接不能无限占住唯一的控制会话。
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, session.recv_control())
        .await
        .context("等待 Hello 超时")??
    {
        Message::Hello(hello) => hello,
        other => bail!("期望 Hello，收到 {other:?}"),
    };
    eprintln!("[session] 收到 Hello 版本 {}", hello.protocol_version);
    let preset = ModifierPreset::from_wire(hello.preset).unwrap_or_default();
    let cached = helper.frames.borrow().clone();
    let (width, height) = cached
        .as_ref()
        .and_then(|data| video_dimensions(data))
        .unwrap_or((width, height));
    // 在发送 Welcome 前标记当前版本；期间状态变化仍会由 changed() 补发。
    let status = *statuses.borrow_and_update();
    if !hello.is_compatible() {
        session
            .send_control(&Message::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                supports_444: false,
                status,
                screen_width: width,
                screen_height: height,
                agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            }))
            .await?;
        bail!(
            "协议版本不匹配：客户端 {}，agent {}",
            hello.protocol_version,
            PROTOCOL_VERSION
        );
    }

    session
        .send_control(&Message::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            supports_444: false,
            status,
            screen_width: width,
            screen_height: height,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
        .await?;

    eprintln!("[session] 已发 Welcome");
    let (connection, mut control) = session.split();
    let mut frames = helper.frames.clone();
    let mut clips = helper.clips.subscribe();
    let mut audio = helper.audio.subscribe();

    // 屏幕静止时 ScreenCaptureKit 不出帧，新连接会一直黑屏；先补发缓存里的最后一帧
    let cached = frames.borrow().clone();
    if let Some(data) = cached {
        if let Ok((header, payload)) = FrameHeader::decode(&data) {
            let _ = transport::send_frame(&connection, &header, payload).await;
        }
    }

    loop {
        tokio::select! {
            changed = statuses.changed() => {
                changed.context("助手状态通道已关闭")?;
                let status = *statuses.borrow_and_update();
                control.send_control(&Message::Status(status)).await?;
            }
            changed = frames.changed() => {
                if changed.is_err() {
                    break;
                }
                let frame = frames.borrow_and_update().clone();
                if let Some(data) = frame {
                    let (header, payload) = FrameHeader::decode(&data)?;
                    if let Err(error) = transport::send_frame(&connection, &header, payload).await {
                        return Err(error).context("发送帧失败");
                    }
                }
            }
            chunk = audio.recv() => {
                match chunk {
                    Ok(data) => {
                        let (header, payload) = FrameHeader::decode(&data)?;
                        if let Err(error) = transport::send_frame(&connection, &header, payload).await {
                            return Err(error).context("发送音频失败");
                        }
                    }
                    // 落后太多时跳过旧块，保持低延迟
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            clip = clips.recv() => {
                if let Ok(text) = clip {
                    eprintln!("[clip] 转发剪贴板给客户端");
                    let _ = control
                        .send_control(&Message::Clipboard(proto::ClipboardData {
                            format: proto::ClipFormat::Utf8,
                            data: text.into_bytes(),
                        }))
                        .await;
                }
            }
            message = control.recv_control() => {
                let message = message?;
                match message {
                    Message::Input(event) => apply_input(event, preset, &mut held)?,
                    Message::Clipboard(clip) => {
                        eprintln!("收到剪贴板：{} 字节", clip.data.len());
                        if matches!(clip.format, proto::ClipFormat::Utf8) {
                            use base64::Engine;
                            let encoded = base64::engine::general_purpose::STANDARD.encode(&clip.data);
                            let _ = helper.commands.send(format!("clip {encoded}"));
                        }
                    }
                    Message::SelectDisplay(index) => {
                        eprintln!("切换显示器：{index}");
                        let _ = helper.commands.send(format!("display {index}"));
                    }
                    Message::SetQuality(quality) => {
                        eprintln!("码率设置：{} kbps", quality.max_bitrate_kbps);
                        let _ = helper
                            .commands
                            .send(format!("bitrate {}", quality.max_bitrate_kbps));
                    }
                    Message::RequestKeyframe => {
                        let _ = helper.commands.send("keyframe".to_owned());
                    }
                    Message::Goodbye => break,
                    Message::Stats(stats) => {
                        eprintln!(
                            "客户端统计：{} fps，{} kbps，RTT {}ms",
                            stats.fps, stats.bitrate_kbps, stats.rtt_ms
                        );
                    }
                    other => eprintln!("忽略消息 {other:?}"),
                }
            }
        }
    }

    connection.close(0u32.into(), b"bye");
    Ok(())
}

fn apply_input(event: InputEvent, preset: ModifierPreset, held: &mut HeldState) -> Result<()> {
    match event {
        InputEvent::Key {
            code,
            extended,
            pressed,
        } => {
            let scan = keymap::ScanCode { code, extended };
            match keymap::map_scan_code(scan, preset) {
                Some(mac_code) => held.key(mac_code, pressed)?,
                None => eprintln!("未映射的扫描码 0x{code:02X} extended={extended}"),
            }
        }
        InputEvent::MouseMove { x, y } => {
            held.commands.send(format!("move {x} {y}"))?;
        }
        InputEvent::MouseButton { button, pressed } => held.button(button, pressed)?,
        InputEvent::Wheel { dx, dy } => {
            held.commands.send(format!("wheel {dx} {dy}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: &[&str]) -> Result<Options> {
        Options::parse_from(
            PathBuf::from("/Users/test"),
            ["--helper", "/helper"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(str::to_owned),
        )
    }

    fn held_state() -> (HeldState, std_mpsc::Receiver<String>, Arc<AtomicBool>) {
        let (commands, received) = std_mpsc::channel();
        let busy = Arc::new(AtomicBool::new(false));
        let lease = ControlLease::try_acquire(&busy).unwrap();
        (HeldState::new(commands, lease), received, busy)
    }

    #[test]
    fn busy_lease_rejects_second_controller_and_recovers() {
        let busy = Arc::new(AtomicBool::new(false));
        let first = ControlLease::try_acquire(&busy).unwrap();
        assert!(ControlLease::try_acquire(&busy).is_none());
        drop(first);
        let second = ControlLease::try_acquire(&busy).unwrap();
        assert!(busy.load(Ordering::Acquire));
        drop(second);
        assert!(!busy.load(Ordering::Acquire));
    }

    #[test]
    fn held_drop_releases_only_remaining_keys_and_supported_buttons() {
        let (mut held, received, busy) = held_state();
        held.key(55, true).unwrap();
        held.key(55, true).unwrap(); // 重复按下只需清理一次。
        held.key(8, true).unwrap();
        held.key(8, false).unwrap();
        held.key(9, false).unwrap(); // 未由本会话按下，不注入抬起。
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            held.button(button, true).unwrap();
        }
        held.button(MouseButton::Back, true).unwrap();
        held.button(MouseButton::Forward, true).unwrap();
        held.button(MouseButton::Right, false).unwrap();
        assert!(ControlLease::try_acquire(&busy).is_none());
        let commands = held.commands.clone();
        drop(held);
        // 交还控制权时，旧会话清理已全部进入同一 FIFO，新按下只能排在其后。
        let next = ControlLease::try_acquire(&busy).unwrap();
        let mut next_held = HeldState::new(commands, next);
        next_held.key(8, true).unwrap();
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [
                "vk 55 1", "vk 55 1", "vk 8 1", "vk 8 0", "click 1", "rclick 1", "mclick 1",
                "rclick 0", "vk 55 0", "click 0", "mclick 0", "vk 8 1",
            ]
        );
        drop(next_held);
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["vk 8 0"]);
    }

    #[test]
    fn mapped_input_tracks_mac_keycode() {
        let (mut held, received, _) = held_state();
        apply_input(
            InputEvent::Key {
                code: 0x1D,
                extended: false,
                pressed: true,
            },
            ModifierPreset::WindowsStyle,
            &mut held,
        )
        .unwrap();
        assert_eq!(held.keys, BTreeSet::from([55])); // Windows Ctrl -> Mac Cmd。
        drop(held);
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["vk 55 1", "vk 55 0"]
        );
    }

    #[test]
    fn held_state_cleans_up_on_error_and_panic() {
        let (mut held, received, busy) = held_state();
        let result: Result<()> = (move || {
            held.key(8, true)?;
            bail!("模拟会话错误")
        })();
        assert!(result.is_err());
        assert!(!busy.load(Ordering::Acquire));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["vk 8 1", "vk 8 0"]
        );

        let (mut held, received, busy) = held_state();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            held.button(MouseButton::Middle, true).unwrap();
            panic!("模拟会话 panic");
        }));
        assert!(result.is_err());
        assert!(!busy.load(Ordering::Acquire));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["mclick 1", "mclick 0"]
        );
    }

    #[tokio::test]
    async fn held_state_cleans_up_when_task_is_cancelled() {
        let (mut held, received, busy) = held_state();
        let ready = Arc::new(tokio::sync::Notify::new());
        let notify = ready.clone();
        let task = tokio::spawn(async move {
            held.key(55, true).unwrap();
            held.button(MouseButton::Left, true).unwrap();
            notify.notify_one();
            std::future::pending::<()>().await;
            drop(held);
        });
        ready.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!busy.load(Ordering::Acquire));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["vk 55 1", "click 1", "vk 55 0", "click 0"]
        );
    }

    #[test]
    fn held_state_cleans_up_when_unpolled_future_is_dropped() {
        let (held, received, busy) = held_state();
        let future = async move { drop(held) };
        assert!(busy.load(Ordering::Acquire));
        drop(future);
        assert!(!busy.load(Ordering::Acquire));
        assert!(received.try_iter().next().is_none());
    }

    #[test]
    fn helper_status_requires_one_known_value_and_zero_dimensions() {
        let mut header = FrameHeader {
            kind: FrameKind::Status,
            frame_id: 0,
            capture_ts_us: 0,
            width: 0,
            height: 0,
            keyframe: false,
        };
        for status in [
            StatusReport::Ok,
            StatusReport::MissingScreenCapturePermission,
            StatusReport::MissingAccessibilityPermission,
            StatusReport::WaitingForScreenApproval,
        ] {
            assert_eq!(
                decode_helper_status(&header, &[status.to_wire()]).unwrap(),
                status
            );
        }
        for payload in [vec![], vec![0, 1], vec![255]] {
            assert!(decode_helper_status(&header, &payload).is_err());
        }
        header.width = 1;
        assert!(decode_helper_status(&header, &[0]).is_err());
        header.width = 0;
        header.height = 1;
        assert!(decode_helper_status(&header, &[0]).is_err());
        header.height = 0;
        header.kind = FrameKind::Video;
        assert!(decode_helper_status(&header, &[0]).is_err());
    }

    #[test]
    fn welcome_dimensions_accept_only_valid_video() {
        let mut header = FrameHeader {
            kind: FrameKind::Video,
            frame_id: 1,
            capture_ts_us: 0,
            width: 2560,
            height: 1440,
            keyframe: true,
        };
        let packet = |header: &FrameHeader| {
            let mut data = header.encode();
            data.push(0);
            data
        };
        assert_eq!(video_dimensions(&packet(&header)), Some((2560, 1440)));
        assert_eq!(video_dimensions(&header.encode()), None);
        header.kind = FrameKind::Audio;
        assert_eq!(video_dimensions(&packet(&header)), None);
        header.kind = FrameKind::Status;
        assert_eq!(video_dimensions(&packet(&header)), None);
        header.kind = FrameKind::Video;
        header.width = 0;
        assert_eq!(video_dimensions(&packet(&header)), None);
        assert_eq!(video_dimensions(&[]), None);
    }

    #[test]
    fn default_display_options() {
        let options = parse(&[]).unwrap();
        assert_eq!(options.virtual_display, "auto");
        assert_eq!((options.width, options.height), (1920, 1080));
    }

    #[test]
    fn explicit_virtual_display_modes() {
        for mode in ["auto", "always", "off"] {
            let options = parse(&[
                "--virtual-display",
                mode,
                "--width",
                "2560",
                "--height",
                "1440",
            ])
            .unwrap();
            assert_eq!(options.virtual_display, mode);
            assert_eq!((options.width, options.height), (2560, 1440));
        }
    }

    #[test]
    fn rejects_invalid_display_options() {
        for arguments in [
            vec!["--virtual-display", "unknown"],
            vec!["--virtual-display"],
            vec!["--width", "0"],
            vec!["--width", "1919"],
            vec!["--height", "8194"],
            vec!["--height", "text"],
            vec!["--port", "0"],
            vec!["--unknown"],
        ] {
            assert!(parse(&arguments).is_err(), "{arguments:?}");
        }
    }
}
