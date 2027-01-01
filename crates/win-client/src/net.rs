//! 网络线程：连接、重连、收发视频帧与输入。
//!
//! 与界面线程通过通道通信；连接代际（generation）用于丢弃上一代的迟到数据。

use anyhow::{bail, Context, Result};
use eframe::egui;
use proto::{FrameHeader, Hello, InputEvent, Message, MouseButton, StatusReport, PROTOCOL_VERSION};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use transport::{Fingerprint, Identity};

/// 文件操作请求。每条请求有一个调用方自分配的 id，结果会带同一个 id 返回。
/// 文件内容一律流式读写本地磁盘，不经过内存整体缓冲。
pub enum FileOp {
    /// 列出目录。path 以 `/` 开头，表示 Mac 上 home 下的相对路径。
    List { id: u64, path: String },
    /// 把 Mac 上的 path 下载到本机 dest。
    Download {
        id: u64,
        path: String,
        dest: PathBuf,
    },
    /// 递归下载整个目录到本机 dest 目录。
    DownloadTree {
        id: u64,
        path: String,
        dest: PathBuf,
    },
    /// 把本机文件 local 上传到 Mac 的收件目录；remote 给出子目录相对路径。
    Upload {
        id: u64,
        local: PathBuf,
        remote: Option<String>,
    },
    /// 递归上传整个目录。
    UploadTree { id: u64, dir: PathBuf },
}
impl FileOp {
    pub fn id(&self) -> u64 {
        match self {
            FileOp::List { id, .. }
            | FileOp::Download { id, .. }
            | FileOp::DownloadTree { id, .. }
            | FileOp::Upload { id, .. }
            | FileOp::UploadTree { id, .. } => *id,
        }
    }
}

/// 同时进行的文件操作上限：QUIC 双向流约 7 条可用，留出余量给画面与控制流。
const MAX_ACTIVE_FILE_OPS: usize = 4;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// 一次连接的参数。
#[derive(Clone)]
pub struct ConnectSpec {
    pub addr: SocketAddr,
    /// 已知的服务器指纹；为空表示首次连接（TOFU）。
    pub fingerprint: Option<Fingerprint>,
    pub username: String,
    pub password: String,
    pub bitrate_kbps: u32,
    /// 期望的远端画面（虚拟屏）分辨率；agent 会在虚拟屏生效时按此调整。
    pub request_width: u16,
    pub request_height: u16,
}

/// 客户端持有的连接状态，供界面快速判断是否可发送输入。
pub struct ConnectionState {
    pub generation: AtomicU64,
    pub status: AtomicU8,
    pub display: AtomicU8,
}

impl ConnectionState {
    pub fn new(display: u8) -> Self {
        Self {
            generation: AtomicU64::new(0),
            status: AtomicU8::new(255),
            display: AtomicU8::new(display),
        }
    }

    pub fn ready(&self, generation: u64) -> bool {
        same_session(generation, self.generation.load(Ordering::Acquire))
            && StatusReport::from_wire(self.status.load(Ordering::Acquire))
                .is_some_and(input_allowed)
    }
}

pub fn same_session(message_generation: u64, connection_generation: u64) -> bool {
    message_generation != 0 && message_generation == connection_generation
}

/// 界面 → 网络：一条要发送的消息，带代际。
pub struct Outgoing {
    pub generation: u64,
    pub message: Message,
}

/// 网络 → 界面：一帧视频。
pub struct ReceivedFrame {
    pub generation: u64,
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

/// 网络 → 界面：状态变化。
pub enum NetEvent {
    Connecting,
    Connected {
        generation: u64,
        /// Mac 端在 Welcome 里回报的 agent 版本（与客户端同为工作区版本号）。
        agent_version: String,
    },
    Status {
        generation: u64,
        status: StatusReport,
    },
    Disconnected(String),
    Clipboard {
        generation: u64,
        format: proto::ClipFormat,
        data: Vec<u8>,
    },
    /// Mac 端回报的显示器列表（主屏排第一）。
    Displays(Vec<proto::DisplayInfo>),
    /// Mac 端下发的光标形状。
    Cursor(proto::CursorShape),
    /// 这台 Mac 现在出示的证书指纹与地址簿里记的不一致（重装 / 换证书 / 可能被冒充）。
    /// 网络线程在发出它之后停止重连，等用户决定。
    FingerprintChanged {
        expected: String,
        actual: String,
    },
    /// 首次连接时学到并信任的服务器指纹。
    Fingerprint(String),
    /// 密码错误：不再自动重连，交回界面重新输入。
    AuthFailed(String),
    /// 文件操作真正开始执行（此前的排队状态由界面显示）。
    FileStarted {
        id: u64,
    },
    /// 文件操作结果：列目录成功。
    FileListing {
        id: u64,
        path: String,
        entries: Vec<transport::Entry>,
    },
    /// 文件操作结果：下载完成。
    FileDownloaded {
        id: u64,
        dest: PathBuf,
    },
    /// 文件操作进度（字节数）。
    FileProgress {
        id: u64,
        done: u64,
        total: u64,
    },
    /// 文件操作结果：上传成功。
    FileUploaded {
        id: u64,
    },
    /// 文件操作结果：操作失败。
    FileError {
        id: u64,
        reason: String,
    },
}

/// 已经发给远端的按下状态：断开时要全部抬起。
#[derive(Default)]
pub struct SentInputs {
    scans: BTreeSet<(u8, bool)>,
    buttons: [bool; 3],
}

const MOUSE_BUTTONS: [MouseButton; 3] =
    [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

/// 界面层也要用同样的顺序发按键事件。
pub fn mouse_button(index: usize) -> Option<MouseButton> {
    MOUSE_BUTTONS.get(index).copied()
}

impl SentInputs {
    pub fn record(&mut self, event: InputEvent) {
        match event {
            InputEvent::Key {
                code,
                extended,
                pressed,
            } => {
                if pressed {
                    self.scans.insert((code, extended));
                } else {
                    self.scans.remove(&(code, extended));
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if let Some(index) = MOUSE_BUTTONS.iter().position(|value| *value == button) {
                    self.buttons[index] = pressed;
                }
            }
            _ => {}
        }
    }

    pub fn holds_scan(&self, code: u8, extended: bool) -> bool {
        self.scans.contains(&(code, extended))
    }

    pub fn holds_button(&self, index: usize) -> bool {
        self.buttons.get(index).copied().unwrap_or(false)
    }

    /// 当前记着的按下键，用于断开前逐个抬起。
    pub fn pending_scans(&self) -> Vec<(u8, bool)> {
        self.scans.iter().copied().collect()
    }

    pub fn clear_button(&mut self, index: usize) {
        if let Some(slot) = self.buttons.get_mut(index) {
            *slot = false;
        }
    }

    fn releases(&mut self) -> Vec<InputEvent> {
        let mut releases: Vec<_> = std::mem::take(&mut self.scans)
            .into_iter()
            .map(|(code, extended)| InputEvent::Key {
                code,
                extended,
                pressed: false,
            })
            .collect();
        for (index, pressed) in self.buttons.iter_mut().enumerate() {
            if std::mem::take(pressed) {
                releases.push(InputEvent::MouseButton {
                    button: MOUSE_BUTTONS[index],
                    pressed: false,
                });
            }
        }
        releases
    }
}

fn is_release(message: &Message) -> bool {
    matches!(
        message,
        Message::Input(
            InputEvent::Key { pressed: false, .. } | InputEvent::MouseButton { pressed: false, .. }
        )
    )
}

/// 是否允许把输入发给 Mac：正常时允许；采集还没出帧（等待录屏确认/采集重启）也允许，
/// 因为输入注入与画面采集无关。只有权限/锁定等异常状态才拦截。
pub fn input_allowed(status: StatusReport) -> bool {
    matches!(
        status,
        StatusReport::Ok | StatusReport::WaitingForScreenApproval
    )
}

fn accepts_outgoing(outgoing: &Outgoing, generation: u64, status: StatusReport) -> bool {
    if !same_session(outgoing.generation, generation) {
        return false;
    }
    match &outgoing.message {
        Message::Input(_) => input_allowed(status) || is_release(&outgoing.message),
        Message::Clipboard(_) => status == StatusReport::Ok,
        _ => true,
    }
}

fn is_unknown_frame_kind(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<proto::DecodeError>(),
        Some(proto::DecodeError::BadEnum("FrameKind", _))
    )
}

/// 只读对端出示的证书指纹：TOFU 连接，握手完成即关闭，不发任何认证信息。
/// 超时或失败返回 None（按普通网络错误处理）。
async fn probe_fingerprint(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    identity: &Identity,
) -> Option<Fingerprint> {
    let probe = transport::connect_tofu(endpoint, addr, identity);
    match tokio::time::timeout(Duration::from_secs(4), probe).await {
        Ok(Ok((session, fingerprint))) => {
            session.close("fingerprint probe");
            Some(fingerprint)
        }
        _ => None,
    }
}

pub fn reconnect_backoff(failures: u32) -> Duration {
    Duration::from_secs((1u64 << failures.min(4)).min(10))
}

async fn send_control(
    sender: &mut transport::session::ControlSender,
    message: &Message,
) -> Result<()> {
    tokio::time::timeout(SEND_TIMEOUT, sender.send_control(message))
        .await
        .context("发送控制消息超时")?
}

/// 接收 future 拥有 receiver，跨 select! 的输入/帧分支保存它，不能取消半条 read_exact。
async fn read_control(
    mut receiver: transport::session::ControlReceiver,
) -> (transport::session::ControlReceiver, Result<Message>) {
    let result = receiver.recv_control().await;
    (receiver, result)
}

async fn release_remote(
    sender: &mut transport::session::ControlSender,
    sent: &mut SentInputs,
    goodbye: bool,
) -> Result<()> {
    let releases = sent.releases();
    tokio::time::timeout(Duration::from_millis(500), async {
        for event in releases {
            sender.send_control(&Message::Input(event)).await?;
        }
        if goodbye {
            sender.send_control(&Message::Goodbye).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("释放远端输入超时")?
}

/// 网络线程要用的通道与状态。
/// 网络线程 → 界面的事件通道：发出事件后主动唤醒界面重绘，界面无需空转轮询。
#[derive(Clone)]
pub struct EventSink {
    tx: mpsc::Sender<NetEvent>,
    repaint: Option<egui::Context>,
}

impl EventSink {
    pub fn new(tx: mpsc::Sender<NetEvent>, repaint: Option<egui::Context>) -> Self {
        Self { tx, repaint }
    }

    pub fn send(&self, event: NetEvent) -> Result<(), mpsc::SendError<NetEvent>> {
        let result = self.tx.send(event);
        self.wake();
        result
    }

    /// 唤醒界面重绘（例如收到一帧视频但没有控制事件时）。
    pub fn wake(&self) {
        if let Some(ctx) = &self.repaint {
            ctx.request_repaint();
        }
    }
}

pub struct NetworkIo {
    pub frames: mpsc::Sender<ReceivedFrame>,
    pub events: EventSink,
    pub input: tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
    pub file_ops: tokio::sync::mpsc::UnboundedReceiver<FileOp>,
    pub shutdown: tokio::sync::oneshot::Receiver<()>,
    pub state: Arc<ConnectionState>,
    pub audio: Option<crate::audio::AudioSink>,
}

/// 在后台线程里跑网络循环。
pub struct NetworkWorker {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    done: mpsc::Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NetworkWorker {
    pub fn spawn(spec: ConnectSpec, identity: Identity, io: NetworkIo) -> Self {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut io = io;
        io.shutdown = shutdown_rx;
        let events = io.events.clone();
        let thread = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("创建运行时失败")
                .and_then(|runtime| runtime.block_on(run_network(spec, identity, io)));
            if let Err(error) = result {
                let _ = events.send(NetEvent::Disconnected(format!("网络线程停止：{error:#}")));
            }
            let _ = done_tx.send(());
        });
        Self {
            shutdown: Some(shutdown_tx),
            done: done_rx,
            thread: Some(thread),
        }
    }
}

impl Drop for NetworkWorker {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if self.done.recv_timeout(Duration::from_secs(3)).is_ok()
            || self
                .thread
                .as_ref()
                .is_some_and(|thread| thread.is_finished())
        {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        } else {
            eprintln!("[net] 网络线程退出超时，已停止等待");
        }
    }
}

async fn run_network(mut spec: ConnectSpec, identity: Identity, mut io: NetworkIo) -> Result<()> {
    let endpoint = transport::client_endpoint()?;
    let mut next_generation = 0u64;
    let mut failures = 0u32;
    loop {
        // 断线期间的输入和剪贴板一律扔掉，不能在下次 Welcome 后重新发送。
        while io.input.try_recv().is_ok() {}
        // 文件操作同样清空：在旧连接上发出的请求不应在新连接上重试。
        while io.file_ops.try_recv().is_ok() {}
        let _ = io.events.send(NetEvent::Connecting);
        let handshake = async {
            let (mut session, learned) = match spec.fingerprint {
                Some(expected) => (
                    transport::connect(&endpoint, spec.addr, expected, &identity).await?,
                    None,
                ),
                None => {
                    let (session, fingerprint) =
                        transport::connect_tofu(&endpoint, spec.addr, &identity).await?;
                    (session, Some(fingerprint))
                }
            };
            session
                .send_control(&Message::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    // 客户端是 Windows：Ctrl 映射为 Command，复制粘贴沿用 Ctrl+C/V。
                    preset: keymap::ModifierPreset::WindowsStyle.to_wire(),
                    supports_444: false,
                    request_width: spec.request_width,
                    request_height: spec.request_height,
                    // 沿用既有字段带上客户端版本（不改协议线格式）：Mac 端日志能直接看出对端版本。
                    client_name: format!("win-client/{}", env!("CARGO_PKG_VERSION")),
                    username: spec.username.clone(),
                    password: spec.password.clone(),
                }))
                .await?;
            let welcome = match session.recv_control().await? {
                Message::Welcome(welcome) => welcome,
                other => {
                    session.close("invalid welcome");
                    bail!("Welcome 不兼容：{other:?}")
                }
            };
            Ok::<_, anyhow::Error>((session, welcome, learned))
        };
        let connected = tokio::select! {
            biased;
            _ = &mut io.shutdown => break,
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake) => {
                result.context("连接/Hello/Welcome 握手超时").and_then(|result| result)
            }
        };
        let failure = match connected {
            Err(error) => {
                if let Some(expected) = spec.fingerprint {
                    // 握手失败可能是网络问题，也可能是证书变了：只读一次对端指纹（不发密码）来区分。
                    if let Some(actual) = probe_fingerprint(&endpoint, spec.addr, &identity).await {
                        if actual != expected {
                            let _ = io.events.send(NetEvent::FingerprintChanged {
                                expected: expected.to_hex(),
                                actual: actual.to_hex(),
                            });
                            return Ok(());
                        }
                    }
                }
                format!("连接失败：{error:#}")
            }
            Ok((session, welcome, learned)) => {
                if welcome.status == StatusReport::WrongPassword {
                    session.close("wrong password");
                    let _ = io.events.send(NetEvent::AuthFailed("密码错误".to_owned()));
                    return Ok(());
                }
                if !welcome.is_compatible() {
                    session.close("incompatible");
                    let _ = io.events.send(NetEvent::AuthFailed(
                        "协议版本不兼容，请同时更新 Mac 端与客户端".to_owned(),
                    ));
                    return Ok(());
                }
                // 密码通过后才信任并记住服务器指纹，避免被错误的主机钉住。
                if let Some(fingerprint) = learned {
                    spec.fingerprint = Some(fingerprint);
                    let _ = io.events.send(NetEvent::Fingerprint(fingerprint.to_hex()));
                }
                next_generation += 1;
                let generation = next_generation;
                let mut status = welcome.status;
                while io.input.try_recv().is_ok() {}
                if let Some(sink) = &io.audio {
                    sink.reset();
                }
                let (connection, control) = session.split();
                let (mut sender, receiver) = control.split_channels();
                let setup = async {
                    send_control(
                        &mut sender,
                        &Message::SetQuality(proto::QualitySettings {
                            mode: proto::QualityMode::Text,
                            max_fps: 30,
                            max_bitrate_kbps: spec.bitrate_kbps,
                        }),
                    )
                    .await?;
                    // 只有显式指定（--display N / 用户在菜单里选过）才在握手后发选屏；
                    // 默认 0 不发：虚拟屏因分辨率自适应重建后，序号 0 可能指向残留的旧屏。
                    let display = io.state.display.load(Ordering::Acquire);
                    if display != 0 {
                        send_control(&mut sender, &Message::SelectDisplay(display)).await
                    } else {
                        Ok(())
                    }
                };
                let setup_result = tokio::select! {
                    biased;
                    _ = &mut io.shutdown => {
                        let _ = send_control(&mut sender, &Message::Goodbye).await;
                        connection.close(0u32.into(), b"client exit");
                        break;
                    }
                    result = setup => result,
                };
                if let Err(error) = setup_result {
                    connection.close(0u32.into(), b"setup failed");
                    format!("恢复会话设置失败：{error:#}")
                } else {
                    io.state.status.store(status.to_wire(), Ordering::Release);
                    io.state.generation.store(generation, Ordering::Release);
                    let _ = io.events.send(NetEvent::Connected {
                        generation,
                        agent_version: welcome.agent_version.clone(),
                    });
                    // 把 Welcome 里带的状态立即同步一次：客户端据此判断权限，
                    // 不能默认显示「正常」。
                    let _ = io.events.send(NetEvent::Status { generation, status });
                    let connected_at = Instant::now();
                    let mut sent = SentInputs::default();
                    let (file_done_tx, mut file_done_rx) =
                        tokio::sync::mpsc::unbounded_channel::<()>();
                    let mut file_queue: std::collections::VecDeque<FileOp> =
                        std::collections::VecDeque::new();
                    let mut file_active = 0usize;
                    let mut audio_decoder: Option<audiocodec::Decoder> = None;
                    let control_read = read_control(receiver);
                    let receive_frame = || async {
                        loop {
                            match transport::recv_frame(&connection).await {
                                Err(error) if is_unknown_frame_kind(&error) => continue,
                                result => return result,
                            }
                        }
                    };
                    let frame_read = receive_frame();
                    tokio::pin!(control_read, frame_read);
                    let error = loop {
                        tokio::select! {
                            _ = &mut io.shutdown => {
                                io.state.generation.store(0, Ordering::Release);
                                let _ = release_remote(&mut sender, &mut sent, true).await;
                                let _ = tokio::time::timeout(Duration::from_millis(200), connection.closed()).await;
                                connection.close(0u32.into(), b"client exit");
                                if let Some(sink) = &io.audio { sink.reset(); }
                                return Ok(());
                            }
                            incoming = io.input.recv() => {
                                let Some(outgoing) = incoming else {
                                    io.state.generation.store(0, Ordering::Release);
                                    let _ = release_remote(&mut sender, &mut sent, true).await;
                                    let _ = tokio::time::timeout(Duration::from_millis(200), connection.closed()).await;
                                    connection.close(0u32.into(), b"UI closed");
                                    if let Some(sink) = &io.audio { sink.reset(); }
                                    return Ok(());
                                };
                                if !accepts_outgoing(&outgoing, generation, status) { continue; }
                                if let Err(error) = send_control(&mut sender, &outgoing.message).await {
                                    break format!("发送失败：{error:#}");
                                }
                                if let Message::Input(event) = outgoing.message { sent.record(event); }
                            }
                            (receiver, result) = &mut control_read => {
                                match result {
                                    Ok(Message::Status(new_status)) => {
                                        status = new_status;
                                        io.state.status.store(status.to_wire(), Ordering::Release);
                                        let _ = io.events.send(NetEvent::Status { generation, status });
                                        if !input_allowed(status) {
                                            if let Err(error) = release_remote(&mut sender, &mut sent, false).await {
                                                break format!("释放输入失败：{error:#}");
                                            }
                                            if let Some(sink) = &io.audio { sink.reset(); }
                                        }
                                    }
                                    Ok(Message::Clipboard(clip))
                                        if matches!(
                                            clip.format,
                                            proto::ClipFormat::Utf8 | proto::ClipFormat::Png
                                        ) =>
                                    {
                                        let _ = io.events.send(NetEvent::Clipboard {
                                            generation,
                                            format: clip.format,
                                            data: clip.data,
                                        });
                                    }
                                    Ok(Message::Displays(list)) => {
                                        let _ = io.events.send(NetEvent::Displays(list));
                                    }
                                    Ok(Message::Cursor(shape)) => {
                                        let _ = io.events.send(NetEvent::Cursor(shape));
                                    }
                                    Ok(Message::Goodbye) => break "远端结束会话".to_owned(),
                                    Ok(_) => {}
                                    Err(error) => break format!("控制通道断开：{error:#}"),
                                }
                                control_read.set(read_control(receiver));
                            }
                            result = &mut frame_read => {
                                match result {
                                    Ok((header, payload)) => match header.kind {
                                        proto::FrameKind::Video | proto::FrameKind::Still => {
                                            if io.frames.send(ReceivedFrame { generation, header, payload }).is_err() {
                                                break "解码线程已退出".to_owned();
                                            }
                                        }
                                        proto::FrameKind::Audio => {
                                            if status == StatusReport::Ok {
                                                if let Some(sink) = &io.audio {
                                                    let channels = header.height as usize;
                                                    if (channels == 1 || channels == 2)
                                                        && header.width as u32
                                                            == audiocodec::SAMPLE_RATE
                                                    {
                                                        let need_new = audio_decoder
                                                            .as_ref()
                                                            .is_none_or(|decoder: &audiocodec::Decoder| {
                                                                decoder.channels() != channels
                                                            });
                                                        if need_new {
                                                            audio_decoder =
                                                                audiocodec::Decoder::new(channels)
                                                                    .ok();
                                                        }
                                                        if let Some(decoder) =
                                                            audio_decoder.as_mut()
                                                        {
                                                            match decoder.decode(&payload) {
                                                                Ok(pcm) => sink.push(
                                                                    header.width as u32,
                                                                    channels,
                                                                    pcm,
                                                                ),
                                                                Err(error) => eprintln!(
                                                                    "[audio] 解码失败：{error:#}"
                                                                ),
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        proto::FrameKind::Clipboard => {
                                            let _ = io.events.send(NetEvent::Clipboard {
                                                generation,
                                                format: proto::ClipFormat::Utf8,
                                                data: payload,
                                            });
                                        }
                                        _ => {}
                                    },
                                    Err(error) => break format!("接收帧失败：{error:#}"),
                                }
                                frame_read.set(receive_frame());
                            }
                            file_op = io.file_ops.recv() => {
                                match file_op {
                                    Some(op) => {
                                        crate::log_line(&format!(
                                            "文件操作入队：id={}（排队 {}，进行中 {}）",
                                            op.id(),
                                            file_queue.len() + 1,
                                            file_active
                                        ));
                                        file_queue.push_back(op);
                                    }
                                    None => {
                                        // 发送端关闭：界面已退出。
                                        io.state.generation.store(0, Ordering::Release);
                                        let _ = release_remote(&mut sender, &mut sent, true).await;
                                        connection.close(0u32.into(), b"UI closed");
                                        return Ok(());
                                    }
                                }
                            }
                            _ = file_done_rx.recv() => {
                                file_active = file_active.saturating_sub(1);
                            }
                        }
                        // 排队执行：超过上限的请求先等着，界面显示“排队中”。
                        while file_active < MAX_ACTIVE_FILE_OPS {
                            let Some(op) = file_queue.pop_front() else {
                                break;
                            };
                            file_active += 1;
                            let _ = io.events.send(NetEvent::FileStarted { id: op.id() });
                            crate::log_line(&format!(
                                "文件操作开始：id={}（进行中 {}，剩余排队 {}）",
                                op.id(),
                                file_active,
                                file_queue.len()
                            ));
                            crate::files::spawn(
                                connection.clone(),
                                io.events.clone(),
                                op,
                                file_done_tx.clone(),
                            );
                        }
                    };
                    io.state.generation.store(0, Ordering::Release);
                    let _ = io.events.send(NetEvent::Disconnected(error.clone()));
                    if let Some(sink) = &io.audio {
                        sink.reset();
                    }
                    let _ = release_remote(&mut sender, &mut sent, true).await;
                    connection.close(0u32.into(), b"reconnecting");
                    if connected_at.elapsed() >= Duration::from_secs(10) {
                        failures = 0;
                    }
                    error
                }
            }
        };
        io.state.generation.store(0, Ordering::Release);
        if let Some(sink) = &io.audio {
            sink.reset();
        }
        let delay = reconnect_backoff(failures);
        failures = failures.saturating_add(1);
        let _ = io.events.send(NetEvent::Disconnected(format!(
            "{failure}；{} 秒后重连",
            delay.as_secs()
        )));
        let retry = tokio::time::sleep(delay);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                biased;
                _ = &mut io.shutdown => return Ok(()),
                _ = &mut retry => break,
                input = io.input.recv() => if input.is_none() { return Ok(()); },
            }
        }
    }
    endpoint.close(0u32.into(), b"client exit");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(reconnect_backoff(0), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(4), Duration::from_secs(10));
        assert_eq!(reconnect_backoff(9), Duration::from_secs(10));
    }

    #[test]
    fn old_generation_input_is_dropped() {
        let outgoing = Outgoing {
            generation: 1,
            message: Message::Input(InputEvent::Key {
                code: 0x1E,
                extended: false,
                pressed: true,
            }),
        };
        assert!(!accepts_outgoing(&outgoing, 2, StatusReport::Ok));
        assert!(accepts_outgoing(&outgoing, 1, StatusReport::Ok));
    }

    #[test]
    fn input_blocked_unless_status_ok_but_release_allowed() {
        let press = Outgoing {
            generation: 3,
            message: Message::Input(InputEvent::Key {
                code: 0x1E,
                extended: false,
                pressed: true,
            }),
        };
        let release = Outgoing {
            generation: 3,
            message: Message::Input(InputEvent::Key {
                code: 0x1E,
                extended: false,
                pressed: false,
            }),
        };
        assert!(!accepts_outgoing(
            &press,
            3,
            StatusReport::MissingAccessibilityPermission
        ));
        assert!(accepts_outgoing(
            &release,
            3,
            StatusReport::MissingAccessibilityPermission
        ));
        // 采集还没出帧时输入照常放行，剪贴板仍拦。
        assert!(accepts_outgoing(
            &press,
            3,
            StatusReport::WaitingForScreenApproval
        ));
        let clip = Outgoing {
            generation: 3,
            message: Message::Clipboard(proto::ClipboardData {
                format: proto::ClipFormat::Utf8,
                data: b"hi".to_vec(),
            }),
        };
        assert!(!accepts_outgoing(
            &clip,
            3,
            StatusReport::WaitingForScreenApproval
        ));
    }

    #[test]
    fn sent_inputs_track_and_release() {
        let mut sent = SentInputs::default();
        sent.record(InputEvent::Key {
            code: 0x1E,
            extended: false,
            pressed: true,
        });
        sent.record(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(sent.holds_scan(0x1E, false));
        assert!(sent.holds_button(0));
        let releases = sent.releases();
        assert_eq!(releases.len(), 2);
        assert!(!sent.holds_scan(0x1E, false));
        assert!(!sent.holds_button(0));
    }
}
