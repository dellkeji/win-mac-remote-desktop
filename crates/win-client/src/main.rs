//! Windows 客户端：连接 Mac agent，解码 H.264 帧并显示，把键鼠事件发回去。
//!
//! 用法：win-client --addr <地址:端口> --expect <Mac 端指纹> [--dir 配置目录]
//! 首次运行会生成自己的身份文件并打印指纹，把它加进 Mac 端的 authorized_clients。

mod audio;

use anyhow::{anyhow, bail, Context, Result};
use keymap::ScanCode;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use proto::{Hello, InputEvent, Message, MouseButton, StatusReport, PROTOCOL_VERSION};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use transport::{Fingerprint, Identity};

const DEFAULT_WINDOW_WIDTH: usize = 1920;
const DEFAULT_WINDOW_HEIGHT: usize = 1080;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const SEND_TIMEOUT: Duration = Duration::from_secs(1);
const WINDOW_MARGIN: isize = 8;
const FRAME_EXTRA_WIDTH: usize = 16;
const FRAME_EXTRA_HEIGHT: usize = 39;

struct Options {
    addr: SocketAddr,
    expect: Fingerprint,
    dir: PathBuf,
    test_input: bool,
    bitrate_kbps: u32,
    display: u8,
    snapshot: Option<(PathBuf, u64)>,
}

impl Options {
    fn parse() -> Result<Self> {
        let mut addr = None;
        let mut expect = None;
        let mut dir = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("读不到用户目录"))?
            .join(".config/win-mac-remote");
        let mut args = std::env::args().skip(1);
        let mut print_only = false;
        let mut test_input = false;
        let mut bitrate_kbps = 12_000u32;
        let mut display = 0u8;
        let mut snapshot = None;
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--print" => print_only = true,
                "--test-input" => test_input = true,
                "--snapshot" => {
                    let path = PathBuf::from(args.next().context("--snapshot 缺少路径")?);
                    let seconds = args.next().context("--snapshot 缺少秒数")?.parse()?;
                    snapshot = Some((path, seconds));
                }
                "--display" => display = args.next().context("--display 缺少参数")?.parse()?,
                "--bitrate" => bitrate_kbps = args.next().context("--bitrate 缺少参数")?.parse()?,
                "--addr" => {
                    addr = Some(
                        args.next()
                            .context("--addr 缺少参数")?
                            .parse::<SocketAddr>()?,
                    )
                }
                "--expect" => {
                    expect = Some(Fingerprint::parse_hex(
                        &args.next().context("--expect 缺少参数")?,
                    )?)
                }
                "--dir" => dir = PathBuf::from(args.next().context("--dir 缺少参数")?),
                other => bail!("未知参数 {other}"),
            }
        }
        if print_only {
            let identity = Identity::load_or_create(&dir)?;
            println!("{}", identity.fingerprint());
            std::process::exit(0);
        }
        Ok(Self {
            addr: addr.context("必须指定 --addr")?,
            expect: expect.context("必须指定 --expect（Mac 端指纹）")?,
            dir,
            test_input,
            bitrate_kbps,
            display,
            snapshot,
        })
    }
}

/// 0 表示断线；代际只在 Welcome 验证后发布，所有 UI 消息都携带它。
struct ConnectionState {
    generation: AtomicU64,
    status: AtomicU8,
    display: AtomicU8,
}

impl ConnectionState {
    fn ready(&self, generation: u64) -> bool {
        same_session(generation, self.generation.load(Ordering::Acquire))
            && self.status.load(Ordering::Acquire) == StatusReport::Ok.to_wire()
    }
}

fn same_session(message_generation: u64, connection_generation: u64) -> bool {
    message_generation != 0 && message_generation == connection_generation
}

struct Outgoing {
    generation: u64,
    message: Message,
}

struct ReceivedFrame {
    generation: u64,
    header: proto::FrameHeader,
    payload: Vec<u8>,
}

enum NetEvent {
    Connecting,
    Connected {
        generation: u64,
        welcome: proto::Welcome,
    },
    Status {
        generation: u64,
        status: StatusReport,
    },
    Disconnected(String),
    Clipboard {
        generation: u64,
        text: String,
    },
}

struct NetworkIo {
    frames: mpsc::Sender<ReceivedFrame>,
    events: mpsc::Sender<NetEvent>,
    input: tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
    shutdown: tokio::sync::oneshot::Receiver<()>,
    state: Arc<ConnectionState>,
    audio: Option<audio::AudioSink>,
}

/// 同时用于 UI 排队的输入和网络实际发送的输入；抬起必须与按下属于同一代。
#[derive(Default)]
struct SentInputs {
    scans: BTreeSet<(u8, bool)>,
    buttons: [bool; 3],
}

const MOUSE_BUTTONS: [MouseButton; 3] =
    [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

impl SentInputs {
    fn record(&mut self, event: InputEvent) {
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

fn accepts_outgoing(outgoing: &Outgoing, generation: u64, status: StatusReport) -> bool {
    same_session(outgoing.generation, generation)
        && (!matches!(outgoing.message, Message::Input(_) | Message::Clipboard(_))
            || status == StatusReport::Ok
            || is_release(&outgoing.message))
}

fn is_unknown_frame_kind(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<proto::DecodeError>(),
        Some(proto::DecodeError::BadEnum("FrameKind", _))
    )
}

fn reconnect_backoff(failures: u32) -> Duration {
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
    // 整批释放最多 500ms，网络断开时不能让退出卡在可靠流写入上。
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

async fn run_network(options: Options, identity: Identity, mut io: NetworkIo) -> Result<()> {
    let endpoint = transport::client_endpoint()?;
    let mut next_generation = 0u64;
    let mut failures = 0u32;
    let mut test_pending = options.test_input;
    loop {
        // 断线期间的输入和剪贴板一律扔掉，不能在下次 Welcome 后重新发送。
        while io.input.try_recv().is_ok() {}
        let _ = io.events.send(NetEvent::Connecting);
        let handshake = async {
            let mut session =
                transport::connect(&endpoint, options.addr, options.expect, &identity).await?;
            session
                .send_control(&Message::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    preset: keymap::ModifierPreset::default().to_wire(),
                    supports_444: false,
                    request_width: DEFAULT_WINDOW_WIDTH as u16,
                    request_height: DEFAULT_WINDOW_HEIGHT as u16,
                    client_name: "win-client".to_owned(),
                }))
                .await?;
            let welcome = match session.recv_control().await? {
                Message::Welcome(welcome) if welcome.is_compatible() => welcome,
                other => {
                    session.close("invalid welcome");
                    bail!("Welcome 不兼容：{other:?}")
                }
            };
            Ok::<_, anyhow::Error>((session, welcome))
        };
        let connected = tokio::select! {
            biased;
            _ = &mut io.shutdown => break,
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake) => {
                result.context("连接/Hello/Welcome 握手超时").and_then(|result| result)
            }
        };
        let failure = match connected {
            Err(error) => format!("连接失败：{error:#}"),
            Ok((session, welcome)) => {
                next_generation += 1;
                let generation = next_generation;
                let mut status = welcome.status;
                while io.input.try_recv().is_ok() {}
                if let Some(sink) = &io.audio {
                    sink.reset();
                }
                let (connection, control) = session.split();
                let (mut sender, receiver) = control.split_channels();
                // 先恢复会话设置，再开放输入。选屏的运行时值在 AtomicU8 中持久保留。
                let setup = async {
                    send_control(
                        &mut sender,
                        &Message::SetQuality(proto::QualitySettings {
                            mode: proto::QualityMode::Text,
                            max_fps: 30,
                            max_bitrate_kbps: options.bitrate_kbps,
                        }),
                    )
                    .await?;
                    send_control(
                        &mut sender,
                        &Message::SelectDisplay(io.state.display.load(Ordering::Acquire)),
                    )
                    .await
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
                        welcome,
                    });
                    let connected_at = Instant::now();
                    let mut sent = SentInputs::default();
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
                    // 测试输入仍由同一个循环发送，只有显式开 flag 且状态正常时执行一次。
                    let mut test_step = 0usize;
                    let mut test_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    let error = loop {
                        // 公平轮询，不能让高频输入饿死 Status/视频接收。
                        tokio::select! {
                            _ = &mut io.shutdown => {
                                io.state.generation.store(0, Ordering::Release);
                                let _ = release_remote(&mut sender, &mut sent, true).await;
                                // 允许远端读到 Goodbye 并主动关闭，超过 200ms 则本地主动结束。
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
                                        if status != StatusReport::Ok {
                                            if let Err(error) = release_remote(&mut sender, &mut sent, false).await {
                                                break format!("释放输入失败：{error:#}");
                                            }
                                            if let Some(sink) = &io.audio { sink.reset(); }
                                            if test_step != 0 { test_pending = false; }
                                        }
                                    }
                                    Ok(Message::Clipboard(clip)) if clip.format == proto::ClipFormat::Utf8 => {
                                        if let Ok(text) = String::from_utf8(clip.data) {
                                            let _ = io.events.send(NetEvent::Clipboard { generation, text });
                                        }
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
                                        proto::FrameKind::Video => {
                                            if io.frames.send(ReceivedFrame { generation, header, payload }).is_err() {
                                                break "窗口已关闭".to_owned();
                                            }
                                        }
                                        proto::FrameKind::Audio => {
                                            if status == StatusReport::Ok {
                                                if let Some(sink) = &io.audio {
                                                    sink.push(header.width as u32, header.height as usize, &payload);
                                                }
                                            }
                                        }
                                        proto::FrameKind::Clipboard => {
                                            if let Ok(text) = String::from_utf8(payload) {
                                                let _ = io.events.send(NetEvent::Clipboard { generation, text });
                                            }
                                        }
                                        // Cursor 和助手私有 Status 绝不进入视频解码器。
                                        _ => {}
                                    },
                                    Err(error) => break format!("接收帧失败：{error:#}"),
                                }
                                frame_read.set(receive_frame());
                            }
                            _ = tokio::time::sleep_until(test_deadline), if test_pending && status == StatusReport::Ok => {
                                let event = InputEvent::Key {
                                    code: [0x23, 0x12, 0x26][test_step / 2],
                                    extended: false,
                                    pressed: test_step % 2 == 0,
                                };
                                // 一旦开始，断线也不能再次执行整串测试输入。
                                if let Err(error) = send_control(&mut sender, &Message::Input(event)).await {
                                    test_pending = false;
                                    break format!("测试输入失败：{error:#}");
                                }
                                sent.record(event);
                                test_step += 1;
                                if test_step == 6 {
                                    test_pending = false;
                                } else {
                                    test_deadline = tokio::time::Instant::now() + Duration::from_millis(if test_step % 2 == 1 { 30 } else { 120 });
                                }
                            }
                        }
                    };
                    if test_step != 0 {
                        test_pending = false;
                    }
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

/// RAII：包括 UI 错误/快照退出在内都能通知网络；join 有上界，不等待 QUIC idle timeout。
struct NetworkWorker {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    done: mpsc::Receiver<()>,
    thread: Option<std::thread::JoinHandle<()>>,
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

/// AVCC（4 字节长度前缀）转 Annex-B（00 00 00 01 起始码）。
fn avcc_to_annexb(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0;
    while offset + 4 <= data.len() {
        let length =
            u32::from_be_bytes(data[offset..offset + 4].try_into().expect("4 bytes")) as usize;
        offset += 4;
        if length == 0 || length > data.len() - offset {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[offset..offset + length]);
        offset += length;
    }
    if out.is_empty() {
        return data.to_vec();
    }
    out
}

#[cfg(windows)]
fn release_topmost(handle: *mut std::ffi::c_void) {
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut std::ffi::c_void,
            insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }
    // HWND_NOTOPMOST；SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE。
    unsafe {
        SetWindowPos(handle, -2, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010);
    }
}

#[cfg(not(windows))]
fn release_topmost(_handle: *mut std::ffi::c_void) {}

struct KeyEvent {
    key: minifb::Key,
    pressed: bool,
    generation: u64,
}

struct KeySink {
    sender: mpsc::Sender<KeyEvent>,
    connection: Arc<ConnectionState>,
}
impl minifb::InputCallback for KeySink {
    fn add_char(&mut self, _character: u32) {}
    fn set_key_state(&mut self, key: minifb::Key, pressed: bool) {
        let _ = self.sender.send(KeyEvent {
            key,
            pressed,
            generation: self.connection.generation.load(Ordering::Acquire),
        });
    }
}

struct Client {
    input: tokio::sync::mpsc::UnboundedSender<Outgoing>,
    state: Arc<ConnectionState>,
    generation: u64,
    sent: SentInputs,
}

impl Client {
    fn send(&self, message: Message) -> bool {
        same_session(
            self.generation,
            self.state.generation.load(Ordering::Acquire),
        ) && self
            .input
            .send(Outgoing {
                generation: self.generation,
                message,
            })
            .is_ok()
    }
    fn input(&mut self, event: InputEvent) {
        if self.state.ready(self.generation) && self.send(Message::Input(event)) {
            self.sent.record(event);
        }
    }
    fn release(&mut self) {
        for event in self.sent.releases() {
            self.send(Message::Input(event));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.release();
    }
}

fn main() -> Result<()> {
    let options = Options::parse()?;
    let identity = Identity::load_or_create(&options.dir)?;
    println!("本机客户端指纹：{}", identity.fingerprint());
    println!("如果 Mac 端还没授权，请把上面这行指纹写进 authorized_clients");
    // 不等握手：按默认远端 1920x1080 创建并立即显示连接状态。
    let (width, height) = fit_window(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    let mut window = minifb::Window::new(
        "win-mac-remote - 正在连接",
        width,
        height,
        minifb::WindowOptions {
            resize: true,
            scale: minifb::Scale::X1,
            ..Default::default()
        },
    )
    .context("创建窗口失败")?;
    window.set_target_fps(60);
    window.set_cursor_visibility(true);
    window.set_cursor_style(minifb::CursorStyle::Arrow);
    window.set_position(WINDOW_MARGIN, WINDOW_MARGIN);
    let state = Arc::new(ConnectionState {
        generation: AtomicU64::new(0),
        status: AtomicU8::new(255),
        display: AtomicU8::new(options.display),
    });
    let (key_tx, key_rx) = mpsc::channel();
    window.set_input_callback(Box::new(KeySink {
        sender: key_tx,
        connection: Arc::clone(&state),
    }));
    let mut initial = vec![0; width * height];
    draw_hud(
        &mut initial,
        width,
        height,
        &["CONNECTING", "CTRL+ALT+Q: QUIT  CTRL+ALT+S: STATS"],
    );
    window.update_with_buffer(&initial, width, height)?;

    let (audio_player, audio_sink) = match audio::AudioPlayer::start() {
        Some((player, sink)) => (Some(player), Some(sink)),
        None => {
            eprintln!("[audio] 没有可用的音频输出设备");
            (None, None)
        }
    };
    let (frame_tx, frame_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let snapshot = options.snapshot.clone();
    let io = NetworkIo {
        frames: frame_tx,
        events: event_tx.clone(),
        input: input_rx,
        shutdown: shutdown_rx,
        state: Arc::clone(&state),
        audio: audio_sink.clone(),
    };
    let thread = std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("创建运行时失败")
            .and_then(|runtime| runtime.block_on(run_network(options, identity, io)));
        if let Err(error) = result {
            let _ = event_tx.send(NetEvent::Disconnected(format!("网络线程停止：{error:#}")));
        }
        let _ = done_tx.send(());
    });
    let worker = NetworkWorker {
        shutdown: Some(shutdown_tx),
        done: done_rx,
        thread: Some(thread),
    };
    let client = Client {
        input: input_tx,
        state,
        generation: 0,
        sent: SentInputs::default(),
    };
    let result = run_ui(
        &mut window,
        client,
        frame_rx,
        event_rx,
        key_rx,
        snapshot,
        audio_sink,
    );
    // run_ui 的 Client 先释放输入，随后网络线程释放实际发送的扫描码并发 Goodbye。
    drop(worker);
    drop(audio_player);
    result
}

fn run_ui(
    window: &mut minifb::Window,
    mut client: Client,
    frame_rx: mpsc::Receiver<ReceivedFrame>,
    event_rx: mpsc::Receiver<NetEvent>,
    key_rx: mpsc::Receiver<KeyEvent>,
    snapshot: Option<(PathBuf, u64)>,
    audio_sink: Option<audio::AudioSink>,
) -> Result<()> {
    let mut decoder = Decoder::new().context("创建 H.264 解码器失败")?;
    let (mut window_width, mut window_height) = window.get_size();
    let mut buffer = vec![0u32; window_width * window_height];
    let mut display_buffer = buffer.clone();
    let mut rgb = Vec::new();
    let mut rgb_size = (0, 0);
    let mut remote_size = (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    let mut previous_mouse = None;
    let mut physical_buttons = [false; 3];
    let mut blocked_buttons = [false; 3];
    let mut decoded_frames = 0u64;
    let mut received_frames = 0u64;
    let mut errors = 0u64;
    let mut decode_us = 0u64;
    let mut received_bytes = 0u64;
    let mut fps = 0.0;
    let mut mbps = 0.0;
    let mut decode_ms = 0.0;
    let mut last_stats = Instant::now();
    let mut last_keyframe_request = Instant::now() - Duration::from_secs(1);
    let mut clipboard = arboard::Clipboard::new().ok();
    let mut last_clipboard = clipboard
        .as_mut()
        .and_then(|c| c.get_text().ok())
        .unwrap_or_default();
    let mut last_clipboard_poll = Instant::now();
    let started = Instant::now();
    let mut topmost_released = false;
    let mut seen_keyframe = false;
    let mut status = None;
    let mut connection_detail = "正在连接".to_owned();
    let mut hud = true;
    let mut last_hud_lines: Vec<String> = Vec::new();
    let mut title_dirty = true;
    let mut active_before = false;
    let mut input_allowed_before = false;
    let mut swallowed = BTreeSet::new();
    let mut local_keys = BTreeSet::new();
    let mut quit = false;
    while window.is_open() && !quit {
        let mut reset = false;
        // 只有显示缓冲相对上次提交变化时才整屏拷贝并上传；其余循环只处理窗口消息。
        let mut buffer_dirty = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                NetEvent::Connecting => {
                    connection_detail = "正在连接".to_owned();
                    title_dirty = true;
                }
                NetEvent::Connected {
                    generation,
                    welcome,
                } => {
                    client.release();
                    client.generation = generation;
                    remote_size = (
                        welcome.screen_width as usize,
                        welcome.screen_height as usize,
                    );
                    status = Some(welcome.status);
                    connection_detail = "已连接".to_owned();
                    reset = true;
                    title_dirty = true;
                }
                NetEvent::Status {
                    generation,
                    status: new_status,
                } if same_session(generation, client.generation) => {
                    if status != Some(new_status) {
                        client.release();
                        reset = true;
                    }
                    status = Some(new_status);
                    title_dirty = true;
                }
                NetEvent::Disconnected(reason) => {
                    // 断线通常连发两条（原因 + 退避倒计时）；已断开时只更新文案，不重复复位解码器。
                    let was_connected = client.generation != 0 || status.is_some();
                    client.release();
                    client.generation = 0;
                    status = None;
                    connection_detail = reason;
                    reset = reset || was_connected;
                    title_dirty = true;
                }
                NetEvent::Clipboard { generation, text }
                    if client.state.ready(generation) && generation == client.generation =>
                {
                    if let Some(clipboard) = clipboard.as_mut() {
                        if clipboard.set_text(text.clone()).is_ok() {
                            last_clipboard = text;
                        }
                    }
                }
                _ => {}
            }
        }
        // 原子断线标志先于 UI 事件可见，不能在解码大帧时还接受下一代输入。
        if client.generation != 0
            && !same_session(
                client.generation,
                client.state.generation.load(Ordering::Acquire),
            )
        {
            client.release();
            client.generation = 0;
            status = None;
            connection_detail = "连接已断开".to_owned();
            reset = true;
            title_dirty = true;
        }
        let active = window.is_active();
        if !active_before && active {
            // 失焦期间的键抬起事件收不到，状态会残留：重新聚焦时按系统真实修饰键状态校正，
            // 否则首次 Ctrl/Alt 会被当成"仍被吞掉的旧键"，或与旧修饰键拼出误触发的退出热键。
            local_keys.retain(|key| modifier_is_physically_down(*key));
            swallowed.retain(|key| modifier_is_physically_down(*key));
        }
        let input_allowed =
            active && client.state.ready(client.generation) && status == Some(StatusReport::Ok);
        if (active_before && !active) || (input_allowed_before && !input_allowed) || reset {
            client.release();
            previous_mouse = None;
            // 仍按住的键要等物理抬起，不能恢复焦点/重连时自动按下。
            swallowed.extend(local_keys.iter().copied());
            blocked_buttons = mouse_buttons(window);
        }
        if reset {
            decoder = Decoder::new().context("重置 H.264 解码器失败")?;
            seen_keyframe = false;
            rgb.clear();
            rgb_size = (0, 0);
            buffer.fill(0);
            buffer_dirty = true;
            received_frames = 0;
            decoded_frames = 0;
            decode_us = 0;
            received_bytes = 0;
            fps = 0.0;
            mbps = 0.0;
            decode_ms = 0.0;
            last_stats = Instant::now();
            // 新会话以本地当前剪贴板为基线，不重放上个会话/断线期间内容。
            last_clipboard = clipboard
                .as_mut()
                .and_then(|c| c.get_text().ok())
                .unwrap_or_default();
            last_clipboard_poll = Instant::now();
            // 音频只由网络线程 reset，避免 UI 延迟事件清掉新代音频。
        }
        active_before = active;
        input_allowed_before = input_allowed;
        let size = window.get_size();
        if size.0 > 0 && size.1 > 0 && size != (window_width, window_height) {
            (window_width, window_height) = size;
            buffer.resize(window_width * window_height, 0);
            buffer.fill(0);
            buffer_dirty = true;
            display_buffer.resize(buffer.len(), 0);
            if !rgb.is_empty() {
                blit(
                    &rgb,
                    rgb_size.0,
                    rgb_size.1,
                    &mut buffer,
                    window_width,
                    window_height,
                );
            }
            previous_mouse = None;
        }
        // 不丢当前会话 P 帧，只渲染最后一个成功解码的画面；旧代永远不进 decoder。
        let mut picture_changed = false;
        // 分批解码，旧队列积压也不能无限占住 UI；RGB 转换只做批次最后一帧。
        let pending: Vec<_> = frame_rx.try_iter().take(32).collect();
        let pending_count = pending.len();
        for (index, frame) in pending.into_iter().enumerate() {
            if !same_session(frame.generation, client.generation)
                || !same_session(
                    frame.generation,
                    client.state.generation.load(Ordering::Acquire),
                )
                || frame.header.kind != proto::FrameKind::Video
            {
                continue;
            }
            let header = frame.header;
            let frame_size = (header.width as usize, header.height as usize);
            if frame_size.0 == 0 || frame_size.1 == 0 {
                continue;
            }
            received_frames += 1;
            received_bytes += frame.payload.len() as u64;
            if frame_size != remote_size {
                remote_size = frame_size;
                decoder = Decoder::new().context("重建 H.264 解码器失败")?;
                seen_keyframe = false;
                rgb.clear();
                buffer.fill(0);
                buffer_dirty = true;
                title_dirty = true;
            }
            if !seen_keyframe && !header.keyframe {
                continue;
            }
            seen_keyframe = true;
            let annexb = avcc_to_annexb(&frame.payload);
            let decode_start = Instant::now();
            let result = decoder.decode(&annexb);
            decode_us += decode_start.elapsed().as_micros() as u64;
            match result {
                Ok(Some(yuv)) => {
                    decoded_frames += 1;
                    if index + 1 == pending_count {
                        rgb_size = yuv.dimensions();
                        rgb.resize(rgb_size.0 * rgb_size.1 * 3, 0);
                        yuv.write_rgb8(&mut rgb);
                        picture_changed = true;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    errors += 1;
                    if errors < 5 {
                        eprintln!("解码失败：{error}");
                    }
                    seen_keyframe = false;
                    if last_keyframe_request.elapsed() > Duration::from_millis(300) {
                        last_keyframe_request = Instant::now();
                        client.send(Message::RequestKeyframe);
                    }
                }
            }
        }
        if picture_changed {
            buffer_dirty = true;
            blit(
                &rgb,
                rgb_size.0,
                rgb_size.1,
                &mut buffer,
                window_width,
                window_height,
            );
        }

        // 先收整批键事件再识别热键，避免同一 update 内 Ctrl/Alt/Q 顺序引起远端误触。
        let key_events: Vec<_> = key_rx.try_iter().collect();
        let mut modifiers = local_keys.clone();
        let mut hotkeys = BTreeSet::new();
        for &KeyEvent { key, pressed, .. } in &key_events {
            if pressed {
                let newly_pressed = modifiers.insert(key);
                let ctrl = modifiers.contains(&minifb::Key::LeftCtrl)
                    || modifiers.contains(&minifb::Key::RightCtrl);
                let alt = modifiers.contains(&minifb::Key::LeftAlt)
                    || modifiers.contains(&minifb::Key::RightAlt);
                if newly_pressed
                    && !swallowed.contains(&key)
                    && active
                    && ctrl
                    && alt
                    && local_hotkey(key).is_some()
                {
                    hotkeys.insert(key);
                }
            } else {
                modifiers.remove(&key);
            }
        }
        if !hotkeys.is_empty() {
            client.release();
            swallowed.extend(local_keys.iter().copied());
            swallowed.extend(
                key_events
                    .iter()
                    .filter(|event| event.pressed)
                    .map(|event| event.key),
            );
            blocked_buttons = mouse_buttons(window);
            for key in &hotkeys {
                match local_hotkey(*key) {
                    Some(Hotkey::Quit) => quit = true,
                    Some(Hotkey::Stats) => hud = !hud,
                    Some(Hotkey::Display(index)) => {
                        client.state.display.store(index, Ordering::Release);
                        client.send(Message::SelectDisplay(index));
                        client.send(Message::RequestKeyframe);
                        title_dirty = true;
                    }
                    None => {}
                }
            }
        }
        for KeyEvent {
            key,
            pressed,
            generation,
        } in key_events
        {
            if pressed {
                local_keys.insert(key);
            } else {
                local_keys.remove(&key);
            }
            if swallowed.contains(&key) {
                if !pressed {
                    swallowed.remove(&key);
                }
                continue;
            }
            if !input_allowed || quit || !same_session(generation, client.generation) {
                if pressed {
                    swallowed.insert(key);
                }
                continue;
            }
            if let Some(scan) = scan_code_for(key) {
                // 无本代按下的抬起无须发，避免重连把另一代按键带进会话。
                if pressed || client.sent.scans.contains(&(scan.code, scan.extended)) {
                    client.input(InputEvent::Key {
                        code: scan.code,
                        extended: scan.extended,
                        pressed,
                    });
                }
            }
        }
        let mouse = window
            .get_mouse_pos(minifb::MouseMode::Discard)
            .and_then(|(x, y)| {
                remote_mouse(
                    x,
                    y,
                    window_width,
                    window_height,
                    remote_size.0,
                    remote_size.1,
                )
            });
        let buttons = mouse_buttons(window);
        if input_allowed && !quit {
            if let Some(position) = mouse {
                if previous_mouse != Some(position) {
                    previous_mouse = Some(position);
                    client.input(InputEvent::MouseMove {
                        x: position.0,
                        y: position.1,
                    });
                }
            } else {
                previous_mouse = None;
            }
        }
        for index in 0..3 {
            if !buttons[index] {
                blocked_buttons[index] = false;
            }
            if buttons[index] && !physical_buttons[index] && (!input_allowed || mouse.is_none()) {
                blocked_buttons[index] = true;
            }
            // 黑边/窗口外不允许新按下，但已发送的拖动必须能释放。
            if client.sent.buttons[index] && !buttons[index] {
                client.send(Message::Input(InputEvent::MouseButton {
                    button: MOUSE_BUTTONS[index],
                    pressed: false,
                }));
                client.sent.buttons[index] = false;
            } else if input_allowed
                && !quit
                && mouse.is_some()
                && buttons[index]
                && !physical_buttons[index]
                && !blocked_buttons[index]
            {
                client.input(InputEvent::MouseButton {
                    button: MOUSE_BUTTONS[index],
                    pressed: true,
                });
            }
        }
        physical_buttons = buttons;
        if let Some((x, y)) = window.get_scroll_wheel() {
            if input_allowed && !quit && mouse.is_some() && (x.abs() > 0.01 || y.abs() > 0.01) {
                client.input(InputEvent::Wheel {
                    dx: (x * 40.0) as i32,
                    dy: (y * 40.0) as i32,
                });
            }
        }
        if last_clipboard_poll.elapsed() > Duration::from_millis(400) {
            last_clipboard_poll = Instant::now();
            if let Some(clipboard) = clipboard.as_mut() {
                if let Ok(text) = clipboard.get_text() {
                    if text != last_clipboard {
                        last_clipboard = text.clone();
                        if client.state.ready(client.generation)
                            && !text.is_empty()
                            && text.len() < 1_000_000
                        {
                            client.send(Message::Clipboard(proto::ClipboardData {
                                format: proto::ClipFormat::Utf8,
                                data: text.into_bytes(),
                            }));
                        }
                    }
                }
            }
        }
        if last_stats.elapsed() >= Duration::from_secs(1) {
            let seconds = last_stats.elapsed().as_secs_f64();
            fps = decoded_frames as f64 / seconds;
            mbps = received_bytes as f64 * 8.0 / seconds / 1_000_000.0;
            decode_ms = decode_us as f64 / 1000.0 / received_frames.max(1) as f64;
            if let Some(sink) = &audio_sink {
                let _ = sink.take_stats();
            }
            decoded_frames = 0;
            received_frames = 0;
            decode_us = 0;
            received_bytes = 0;
            last_stats = Instant::now();
        }
        if title_dirty {
            title_dirty = false;
            window.set_title(&format!(
                "win-mac-remote - {} / {} - 显示器 {} {}x{}（Ctrl+Alt+Q退出 / S统计 / 数字选屏）",
                connection_detail,
                status.map(StatusReport::describe).unwrap_or("未连接"),
                u16::from(client.state.display.load(Ordering::Acquire)) + 1,
                remote_size.0,
                remote_size.1
            ));
        }
        // HUD 文字（每秒统计、状态、连接）变化也要重新提交，所以先算文字再决定是否上传。
        let show_hud = hud || client.generation == 0 || status != Some(StatusReport::Ok);
        let hud_lines = if show_hud {
            let connection = if client.generation == 0 {
                "DISCONNECTED / CONNECTING"
            } else {
                "CONNECTED"
            };
            vec![
                connection.to_owned(),
                hud_status(status).to_owned(),
                format!("FPS {fps:.1}  MBPS {mbps:.2}  DECODE {decode_ms:.2} MS"),
                format!(
                    "ERRORS {errors}  REMOTE {}X{}  DISPLAY {}",
                    remote_size.0,
                    remote_size.1,
                    u16::from(client.state.display.load(Ordering::Acquire)) + 1
                ),
                "CTRL+ALT+Q QUIT / S STATS / 1-9 DISPLAY".to_owned(),
            ]
        } else {
            Vec::new()
        };
        let snapshot_due = snapshot
            .as_ref()
            .is_some_and(|(_, seconds)| started.elapsed() > Duration::from_secs(*seconds));
        let startup = started.elapsed() < Duration::from_secs(2);
        if buffer_dirty || hud_lines != last_hud_lines || snapshot_due || startup {
            // 只污染 display_buffer；关 HUD/resize 时不会留下旧字或旧尺寸。
            display_buffer.copy_from_slice(&buffer);
            if show_hud {
                let lines: Vec<&str> = hud_lines.iter().map(String::as_str).collect();
                draw_hud(&mut display_buffer, window_width, window_height, &lines);
            }
            last_hud_lines = hud_lines;
            if snapshot_due {
                if let Some((path, _)) = &snapshot {
                    let mut data =
                        format!("P6\n{window_width} {window_height}\n255\n").into_bytes();
                    for pixel in &display_buffer {
                        data.extend_from_slice(&[
                            (pixel >> 16) as u8,
                            (pixel >> 8) as u8,
                            *pixel as u8,
                        ]);
                    }
                    std::fs::write(path, data).context("写快照失败")?;
                }
                break;
            }
            window.update_with_buffer(&display_buffer, window_width, window_height)?;
        } else {
            // 画面和 HUD 都没变：只处理窗口消息；WM_PAINT 会用上次提交的 display_buffer 重绘。
            window.update();
        }
        if startup {
            window.set_position(WINDOW_MARGIN, WINDOW_MARGIN);
        } else if !topmost_released {
            release_topmost(window.get_window_handle());
            topmost_released = true;
        }
    }
    client.release();
    Ok(())
}

/// 重新聚焦时用于校正：只有修饰键需要查系统真实状态（热键和 Ctrl/Alt 组合依赖它们）。
fn modifier_vk(key: minifb::Key) -> Option<i32> {
    use minifb::Key;
    match key {
        Key::LeftShift => Some(0xA0),
        Key::RightShift => Some(0xA1),
        Key::LeftCtrl => Some(0xA2),
        Key::RightCtrl => Some(0xA3),
        Key::LeftAlt => Some(0xA4),
        Key::RightAlt => Some(0xA5),
        Key::LeftSuper => Some(0x5B),
        Key::RightSuper => Some(0x5C),
        _ => None,
    }
}

/// 非修饰键一律视为已抬起（重新聚焦后仍按住的普通键极少，且不会造成残留）。
fn modifier_is_physically_down(key: minifb::Key) -> bool {
    modifier_vk(key).is_some_and(async_key_down)
}

#[cfg(windows)]
fn async_key_down(vk: i32) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(vk: i32) -> i16;
    }
    // 最高位表示当前按下。
    unsafe { GetAsyncKeyState(vk) < 0 }
}

#[cfg(not(windows))]
fn async_key_down(_vk: i32) -> bool {
    false
}

fn mouse_buttons(window: &minifb::Window) -> [bool; 3] {
    [
        window.get_mouse_down(minifb::MouseButton::Left),
        window.get_mouse_down(minifb::MouseButton::Right),
        window.get_mouse_down(minifb::MouseButton::Middle),
    ]
}

fn remote_mouse(x: f32, y: f32, ww: usize, wh: usize, rw: usize, rh: usize) -> Option<(i32, i32)> {
    if ww == 0 || wh == 0 || rw == 0 || rh == 0 || !x.is_finite() || !y.is_finite() {
        return None;
    }
    let (vx, vy, vw, vh) = viewport(ww, wh, rw, rh);
    if x < vx as f32 || y < vy as f32 || x >= (vx + vw) as f32 || y >= (vy + vh) as f32 {
        return None;
    }
    Some((
        (((x - vx as f32) * rw as f32 / vw as f32) as i32).min(rw.saturating_sub(1) as i32),
        (((y - vy as f32) * rh as f32 / vh as f32) as i32).min(rh.saturating_sub(1) as i32),
    ))
}

fn hud_status(status: Option<StatusReport>) -> &'static str {
    match status {
        None => "NO SESSION - RETRYING (SEE WINDOW TITLE)",
        Some(StatusReport::Ok) => "STATUS OK",
        Some(StatusReport::MissingScreenCapturePermission) => "MISSING SCREEN CAPTURE PERMISSION",
        Some(StatusReport::MissingAccessibilityPermission) => "MISSING ACCESSIBILITY PERMISSION",
        Some(StatusReport::WaitingForScreenApproval) => "WAITING FOR SCREEN APPROVAL ON MAC",
        Some(StatusReport::ScreenLocked) => "MAC SCREEN LOCKED",
        Some(StatusReport::AgentNotRunning) => "REMOTE AGENT NOT RUNNING",
    }
}

/// 5x7 ASCII 字体，只对最终显示缓冲绘制，所有访问都有边界检查。
fn draw_hud(buffer: &mut [u32], width: usize, height: usize, lines: &[&str]) {
    let panel_width = lines
        .iter()
        .map(|line| line.len().saturating_mul(6).saturating_add(12))
        .max()
        .unwrap_or(0)
        .min(width);
    let panel_height = lines.len().saturating_mul(10).saturating_add(8).min(height);
    for y in 0..panel_height {
        for x in 0..panel_width {
            if let Some(pixel) = y
                .checked_mul(width)
                .and_then(|row| row.checked_add(x))
                .and_then(|index| buffer.get_mut(index))
            {
                *pixel = 0x00101820;
            }
        }
    }
    for (line_index, line) in lines.iter().enumerate() {
        let y = 4 + line_index * 10;
        if y >= height {
            break;
        }
        for (column, byte) in line.bytes().enumerate() {
            let x = 6 + column * 6;
            if x >= width {
                break;
            }
            for (row, bits) in glyph(byte.to_ascii_uppercase()).iter().enumerate() {
                if y + row >= height {
                    break;
                }
                for bit in 0..5 {
                    if x + bit < width && bits & (1 << (4 - bit)) != 0 {
                        if let Some(pixel) = (y + row)
                            .checked_mul(width)
                            .and_then(|base| base.checked_add(x + bit))
                            .and_then(|index| buffer.get_mut(index))
                        {
                            *pixel = 0x00E8F0FF;
                        }
                    }
                }
            }
        }
    }
}

fn glyph(byte: u8) -> [u8; 7] {
    match byte {
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 15],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [14, 4, 4, 4, 4, 4, 14],
        b'J' => [7, 2, 2, 2, 2, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 21, 19, 17, 17, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 21, 10],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [14, 16, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 1, 14],
        b'.' => [0, 0, 0, 0, 0, 12, 12],
        b':' => [0, 12, 12, 0, 12, 12, 0],
        b'-' => [0, 0, 0, 31, 0, 0, 0],
        b'+' => [0, 4, 4, 31, 4, 4, 0],
        b'/' => [1, 2, 2, 4, 8, 8, 16],
        b'(' => [2, 4, 8, 8, 8, 4, 2],
        b')' => [8, 4, 2, 2, 2, 4, 8],
        _ => [0; 7],
    }
}

fn viewport(ww: usize, wh: usize, rw: usize, rh: usize) -> (usize, usize, usize, usize) {
    if rw == 0 || rh == 0 || ww == 0 || wh == 0 {
        return (0, 0, ww, wh);
    }
    let (width, height) = if rw * wh <= rh * ww {
        (rw * wh / rh, wh)
    } else {
        (ww, rh * ww / rw)
    };
    let width = width.clamp(1, ww);
    let height = height.clamp(1, wh);
    ((ww - width) / 2, (wh - height) / 2, width, height)
}

fn display_hotkey(key: minifb::Key) -> Option<u8> {
    use minifb::Key;
    match key {
        Key::Key1 => Some(0),
        Key::Key2 => Some(1),
        Key::Key3 => Some(2),
        Key::Key4 => Some(3),
        Key::Key5 => Some(4),
        Key::Key6 => Some(5),
        Key::Key7 => Some(6),
        Key::Key8 => Some(7),
        Key::Key9 => Some(8),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Hotkey {
    Quit,
    Stats,
    Display(u8),
}
fn local_hotkey(key: minifb::Key) -> Option<Hotkey> {
    match key {
        minifb::Key::Q => Some(Hotkey::Quit),
        minifb::Key::S => Some(Hotkey::Stats),
        _ => display_hotkey(key).map(Hotkey::Display),
    }
}

/// 面积平均缩放，保留小字号笔画；重绘时黑边始终清空。
fn blit(
    rgb: &[u8],
    width: usize,
    height: usize,
    buffer: &mut [u32],
    window_width: usize,
    window_height: usize,
) {
    if width == 0 || height == 0 || window_width == 0 || window_height == 0 {
        return;
    }
    let (view_x, view_y, view_w, view_h) = viewport(window_width, window_height, width, height);
    buffer.fill(0);
    if view_w == width && view_h == height {
        for y in 0..height {
            let target = (view_y + y) * window_width + view_x;
            let source = y * width * 3;
            for x in 0..width {
                let index = source + x * 3;
                if index + 2 < rgb.len() && target + x < buffer.len() {
                    buffer[target + x] = ((rgb[index] as u32) << 16)
                        | ((rgb[index + 1] as u32) << 8)
                        | rgb[index + 2] as u32;
                }
            }
        }
        return;
    }
    let ranges = |count: usize, source: usize| -> Vec<(usize, usize)> {
        (0..count)
            .map(|index| {
                let start = index * source / count;
                let end = (((index + 1) * source).div_ceil(count)).clamp(start + 1, source);
                (start, end)
            })
            .collect()
    };
    let columns = ranges(view_w, width);
    let rows = ranges(view_h, height);
    for (y, (row_start, row_end)) in rows.iter().enumerate() {
        let target_row = (view_y + y) * window_width + view_x;
        for (x, (col_start, col_end)) in columns.iter().enumerate() {
            let (mut r, mut g, mut b, mut count) = (0u32, 0u32, 0u32, 0u32);
            for source_y in *row_start..*row_end {
                let base = source_y * width;
                for source_x in *col_start..*col_end {
                    let index = (base + source_x) * 3;
                    if index + 2 < rgb.len() {
                        r += rgb[index] as u32;
                        g += rgb[index + 1] as u32;
                        b += rgb[index + 2] as u32;
                        count += 1;
                    }
                }
            }
            if let Some(slot) = buffer.get_mut(target_row + x) {
                *slot = (r.checked_div(count).unwrap_or(0) << 16)
                    | (g.checked_div(count).unwrap_or(0) << 8)
                    | b.checked_div(count).unwrap_or(0);
            }
        }
    }
}

fn fit_window(remote_width: usize, remote_height: usize) -> (usize, usize) {
    let (available_width, available_height) = work_area_size()
        .map(|(w, h)| {
            (
                w.saturating_sub(FRAME_EXTRA_WIDTH + 2 * WINDOW_MARGIN as usize),
                h.saturating_sub(FRAME_EXTRA_HEIGHT + 2 * WINDOW_MARGIN as usize),
            )
        })
        .unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT));
    let limit_width = available_width.min(remote_width);
    let limit_height = available_height.min(remote_height);
    let by_width = (
        limit_width,
        limit_width * remote_height / remote_width.max(1),
    );
    let by_height = (
        limit_height * remote_width / remote_height.max(1),
        limit_height,
    );
    let (w, h) = if by_width.1 <= limit_height {
        by_width
    } else {
        by_height
    };
    (w.max(320), h.max(240))
}

#[cfg(windows)]
fn work_area_size() -> Option<(usize, usize)> {
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, data: *mut Rect, winini: u32) -> i32;
    }
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { SystemParametersInfoW(0x0030, 0, &mut rect, 0) };
    if ok == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some((
        (rect.right - rect.left) as usize,
        (rect.bottom - rect.top) as usize,
    ))
}
#[cfg(not(windows))]
fn work_area_size() -> Option<(usize, usize)> {
    None
}

/// minifb 按键 → Windows 扫描码。只覆盖常用键，其余忽略。
fn scan_code_for(key: minifb::Key) -> Option<ScanCode> {
    use minifb::Key;
    let plain = |code: u8| Some(ScanCode::plain(code));
    let extended = |code: u8| Some(ScanCode::extended(code));
    match key {
        Key::A => plain(0x1E),
        Key::B => plain(0x30),
        Key::C => plain(0x2E),
        Key::D => plain(0x20),
        Key::E => plain(0x12),
        Key::F => plain(0x21),
        Key::G => plain(0x22),
        Key::H => plain(0x23),
        Key::I => plain(0x17),
        Key::J => plain(0x24),
        Key::K => plain(0x25),
        Key::L => plain(0x26),
        Key::M => plain(0x32),
        Key::N => plain(0x31),
        Key::O => plain(0x18),
        Key::P => plain(0x19),
        Key::Q => plain(0x10),
        Key::R => plain(0x13),
        Key::S => plain(0x1F),
        Key::T => plain(0x14),
        Key::U => plain(0x16),
        Key::V => plain(0x2F),
        Key::W => plain(0x11),
        Key::X => plain(0x2D),
        Key::Y => plain(0x15),
        Key::Z => plain(0x2C),
        Key::Key1 => plain(0x02),
        Key::Key2 => plain(0x03),
        Key::Key3 => plain(0x04),
        Key::Key4 => plain(0x05),
        Key::Key5 => plain(0x06),
        Key::Key6 => plain(0x07),
        Key::Key7 => plain(0x08),
        Key::Key8 => plain(0x09),
        Key::Key9 => plain(0x0A),
        Key::Key0 => plain(0x0B),
        Key::Minus => plain(0x0C),
        Key::Equal => plain(0x0D),
        Key::LeftBracket => plain(0x1A),
        Key::RightBracket => plain(0x1B),
        Key::Backslash => plain(0x2B),
        Key::Semicolon => plain(0x27),
        Key::Apostrophe => plain(0x28),
        Key::Backquote => plain(0x29),
        Key::Comma => plain(0x33),
        Key::Period => plain(0x34),
        Key::Slash => plain(0x35),
        Key::Space => plain(0x39),
        Key::Enter => plain(0x1C),
        Key::Escape => plain(0x01),
        Key::Backspace => plain(0x0E),
        Key::Tab => plain(0x0F),
        Key::Delete => extended(0x53),
        Key::Insert => extended(0x52),
        Key::Home => extended(0x47),
        Key::End => extended(0x4F),
        Key::PageUp => extended(0x49),
        Key::PageDown => extended(0x51),
        Key::Left => extended(0x4B),
        Key::Right => extended(0x4D),
        Key::Up => extended(0x48),
        Key::Down => extended(0x50),
        Key::LeftShift => plain(0x2A),
        Key::RightShift => plain(0x36),
        Key::LeftCtrl => plain(0x1D),
        Key::RightCtrl => extended(0x1D),
        Key::LeftAlt => plain(0x38),
        Key::RightAlt => extended(0x38),
        Key::LeftSuper => extended(0x5B),
        Key::RightSuper => extended(0x5C),
        Key::F1 => plain(0x3B),
        Key::F2 => plain(0x3C),
        Key::F3 => plain(0x3D),
        Key::F4 => plain(0x3E),
        Key::F5 => plain(0x3F),
        Key::F6 => plain(0x40),
        Key::F7 => plain(0x41),
        Key::F8 => plain(0x42),
        Key::F9 => plain(0x43),
        Key::F10 => plain(0x44),
        Key::F11 => plain(0x57),
        Key::F12 => plain(0x58),
        Key::NumPad0 => plain(0x52),
        Key::NumPad1 => plain(0x4F),
        Key::NumPad2 => plain(0x50),
        Key::NumPad3 => plain(0x51),
        Key::NumPad4 => plain(0x4B),
        Key::NumPad5 => plain(0x4C),
        Key::NumPad6 => plain(0x4D),
        Key::NumPad7 => plain(0x47),
        Key::NumPad8 => plain(0x48),
        Key::NumPad9 => plain(0x49),
        Key::NumPadDot => plain(0x53),
        Key::NumPadSlash => extended(0x35),
        Key::NumPadAsterisk => plain(0x37),
        Key::NumPadMinus => plain(0x4A),
        Key::NumPadPlus => plain(0x4E),
        Key::NumPadEnter => extended(0x1C),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewport_same_aspect_fills_window() {
        assert_eq!(viewport(1600, 900, 1920, 1080), (0, 0, 1600, 900));
    }
    #[test]
    fn viewport_narrower_remote_gets_side_bars() {
        let (x, y, w, h) = viewport(1751, 985, 1280, 1024);
        assert_eq!((y, h), (0, 985));
        assert_eq!(w, 1280 * 985 / 1024);
        assert_eq!(x, (1751 - w) / 2);
    }
    #[test]
    fn viewport_wider_remote_gets_top_bars() {
        let (x, y, w, h) = viewport(1600, 900, 2560, 1080);
        assert_eq!((x, w), (0, 1600));
        assert_eq!(h, 1080 * 1600 / 2560);
        assert_eq!(y, (900 - h) / 2);
    }
    #[test]
    fn viewport_handles_zero_remote_size() {
        assert_eq!(viewport(800, 600, 0, 0), (0, 0, 800, 600));
        assert_eq!(viewport(0, 0, 1, 1), (0, 0, 0, 0));
    }
    #[test]
    fn blit_fills_bars_with_black_and_keeps_picture() {
        let mut buffer = vec![0xABCDEF; 8];
        blit(&[255; 12], 2, 2, &mut buffer, 4, 2);
        assert_eq!(
            buffer,
            vec![0, 0xFFFFFF, 0xFFFFFF, 0, 0, 0xFFFFFF, 0xFFFFFF, 0]
        );
    }
    #[test]
    fn blit_downscale_averages_pixels() {
        let mut buffer = [0];
        blit(&[0, 0, 0, 255, 255, 255], 2, 1, &mut buffer, 1, 1);
        assert!((126..=128).contains(&(buffer[0] & 255)));
    }
    #[test]
    fn display_hotkeys_map_digits_to_indices() {
        assert_eq!(display_hotkey(minifb::Key::Key1), Some(0));
        assert_eq!(display_hotkey(minifb::Key::Key9), Some(8));
        assert_eq!(display_hotkey(minifb::Key::A), None);
    }
    #[test]
    fn fit_window_keeps_aspect_ratio() {
        let (w, h) = fit_window(1920, 1080);
        assert!((w * 1080).abs_diff(h * 1920) <= 1920, "{w}x{h}");
    }
    #[test]
    fn backoff_is_capped_and_overflow_safe() {
        assert_eq!(
            (0..7)
                .map(|n| reconnect_backoff(n).as_secs())
                .collect::<Vec<_>>(),
            vec![1, 2, 4, 8, 10, 10, 10]
        );
        assert_eq!(reconnect_backoff(u32::MAX), Duration::from_secs(10));
    }
    #[test]
    fn old_generation_input_and_clipboard_are_never_replayed() {
        for message in [
            Message::Input(InputEvent::Key {
                code: 1,
                extended: false,
                pressed: true,
            }),
            Message::Clipboard(proto::ClipboardData {
                format: proto::ClipFormat::Utf8,
                data: vec![1],
            }),
            Message::SelectDisplay(1),
        ] {
            assert!(!accepts_outgoing(
                &Outgoing {
                    generation: 1,
                    message: message.clone()
                },
                2,
                StatusReport::Ok
            ));
            assert!(!accepts_outgoing(
                &Outgoing {
                    generation: 0,
                    message: message.clone()
                },
                0,
                StatusReport::Ok
            ));
            assert!(accepts_outgoing(
                &Outgoing {
                    generation: 2,
                    message
                },
                2,
                StatusReport::Ok
            ));
        }
    }
    #[test]
    fn permission_error_blocks_press_but_allows_release() {
        let press = Outgoing {
            generation: 3,
            message: Message::Input(InputEvent::Key {
                code: 0x1d,
                extended: true,
                pressed: true,
            }),
        };
        assert!(!accepts_outgoing(&press, 3, StatusReport::ScreenLocked));
        let release = Outgoing {
            generation: 3,
            message: Message::Input(InputEvent::Key {
                code: 0x1d,
                extended: true,
                pressed: false,
            }),
        };
        assert!(accepts_outgoing(&release, 3, StatusReport::ScreenLocked));
    }
    #[test]
    fn focus_loss_releases_every_sent_key_and_button_once() {
        let mut sent = SentInputs::default();
        for extended in [false, true] {
            sent.record(InputEvent::Key {
                code: 0x1d,
                extended,
                pressed: true,
            });
        }
        for button in MOUSE_BUTTONS {
            sent.record(InputEvent::MouseButton {
                button,
                pressed: true,
            });
        }
        let releases = sent.releases();
        assert_eq!(releases.len(), 5);
        assert!(releases
            .iter()
            .all(|event| is_release(&Message::Input(*event))));
        assert!(sent.releases().is_empty());
        assert!(sent.buttons.iter().all(|pressed| !pressed));
    }
    #[test]
    fn black_bars_and_nonfinite_mouse_positions_are_rejected() {
        assert_eq!(remote_mouse(0.0, 0.0, 4, 2, 2, 2), None);
        assert_eq!(remote_mouse(1.0, 0.0, 4, 2, 2, 2), Some((0, 0)));
        assert_eq!(remote_mouse(2.9, 1.9, 4, 2, 2, 2), Some((1, 1)));
        assert_eq!(remote_mouse(3.0, 0.0, 4, 2, 2, 2), None);
        assert_eq!(remote_mouse(0.0, 0.0, 2, 4, 2, 2), None);
        assert_eq!(remote_mouse(f32::NAN, 0.0, 4, 2, 2, 2), None);
        assert_eq!(remote_mouse(0.0, 0.0, 0, 0, 0, 0), None);
    }
    #[test]
    fn hud_bounds_and_original_video_are_preserved() {
        for (w, h) in [(0, 0), (1, 1), (7, 5), (100, 50)] {
            let video = vec![0xABCDEF; w * h];
            let mut display = video.clone();
            draw_hud(&mut display, w, h, &["FPS 30.0 MBPS 12.0", "STATUS OK"]);
            assert!(video.iter().all(|pixel| *pixel == 0xABCDEF));
            assert_eq!(display.len(), video.len());
            if w * h > 0 {
                assert_ne!(display, video);
            }
        }
        draw_hud(&mut [], 100, 50, &["TRUNCATED BUFFER"]);
    }
    #[test]
    fn resize_reblits_cached_rgb_without_old_hud() {
        let rgb = [255; 12];
        let mut buffer = vec![0; 8];
        blit(&rgb, 2, 2, &mut buffer, 4, 2);
        let mut display = buffer.clone();
        draw_hud(&mut display, 4, 2, &["STATUS"]);
        buffer.resize(8, 0);
        blit(&rgb, 2, 2, &mut buffer, 2, 4);
        assert_eq!(
            buffer,
            vec![0, 0, 0xFFFFFF, 0xFFFFFF, 0xFFFFFF, 0xFFFFFF, 0, 0]
        );
    }
    #[test]
    fn unknown_frame_kinds_are_skippable_but_other_protocol_errors_are_not() {
        assert!(is_unknown_frame_kind(
            &proto::DecodeError::BadEnum("FrameKind", 99).into()
        ));
        assert!(!is_unknown_frame_kind(&anyhow!("connection lost")));
        assert!(!is_unknown_frame_kind(
            &proto::DecodeError::BadEnum("StatusReport", 99).into()
        ));
    }

    #[tokio::test]
    async fn shutdown_during_welcome_wait_is_prompt() {
        assert!((5..=10).contains(&HANDSHAKE_TIMEOUT.as_secs()));
        tokio::time::timeout(Duration::from_secs(2), async {
            let server_id = Identity::generate("test-server").unwrap();
            let client_id = Identity::generate("test-client").unwrap();
            let endpoint = transport::server_endpoint(
                &server_id,
                vec![client_id.fingerprint()],
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let options = Options {
                addr: endpoint.local_addr().unwrap(),
                expect: server_id.fingerprint(),
                dir: PathBuf::new(),
                test_input: false,
                bitrate_kbps: 12_000,
                display: 0,
                snapshot: None,
            };
            let state = Arc::new(ConnectionState {
                generation: AtomicU64::new(0),
                status: AtomicU8::new(255),
                display: AtomicU8::new(0),
            });
            let (_input, input_rx) = tokio::sync::mpsc::unbounded_channel();
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let (frames, _frame_rx) = mpsc::channel();
            let (events, _event_rx) = mpsc::channel();
            let (hello_sent, hello_received) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let mut session = transport::accept(&endpoint).await.unwrap();
                assert!(matches!(
                    session.recv_control().await.unwrap(),
                    Message::Hello(_)
                ));
                hello_sent.send(()).unwrap();
                // 不发送 Welcome，验证退出不需要等 8 秒握手超时。
                let _ = session.recv_control().await;
            });
            let network = tokio::spawn(run_network(
                options,
                client_id,
                NetworkIo {
                    frames,
                    events,
                    input: input_rx,
                    shutdown: shutdown_rx,
                    state: Arc::clone(&state),
                    audio: None,
                },
            ));
            hello_received.await.unwrap();
            let exiting = Instant::now();
            shutdown.send(()).unwrap();
            network.await.unwrap().unwrap();
            assert!(exiting.elapsed() < Duration::from_secs(1));
            assert_eq!(state.generation.load(Ordering::Acquire), 0);
            server.await.unwrap();
        })
        .await
        .expect("handshake shutdown timed out");
    }

    #[test]
    fn key_callback_tags_original_session_and_client_releases_on_focus_loss() {
        use minifb::InputCallback;
        let state = Arc::new(ConnectionState {
            generation: AtomicU64::new(1),
            status: AtomicU8::new(0),
            display: AtomicU8::new(0),
        });
        let (keys_tx, keys_rx) = mpsc::channel();
        let mut sink = KeySink {
            sender: keys_tx,
            connection: Arc::clone(&state),
        };
        sink.set_key_state(minifb::Key::A, true);
        state.generation.store(2, Ordering::Release);
        let old = keys_rx.try_recv().unwrap();
        assert!(!same_session(old.generation, 2));
        let (input, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut client = Client {
            input,
            state: Arc::clone(&state),
            generation: 2,
            sent: SentInputs::default(),
        };
        client.input(InputEvent::Key {
            code: 0x1D,
            extended: true,
            pressed: true,
        });
        client.input(InputEvent::MouseButton {
            button: MouseButton::Middle,
            pressed: true,
        });
        client.release();
        let queued: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();
        assert_eq!(queued.len(), 4);
        assert!(queued.iter().all(|event| event.generation == 2));
        assert!(queued[2..].iter().all(|event| is_release(&event.message)));
        state.generation.store(0, Ordering::Release);
        client.input(InputEvent::Key {
            code: 1,
            extended: false,
            pressed: true,
        });
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn network_reconnect_isolates_inputs_filters_frames_and_sends_goodbye() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let server_id = Identity::generate("test-server").unwrap();
            let client_id = Identity::generate("test-client").unwrap();
            let endpoint = transport::server_endpoint(
                &server_id,
                vec![client_id.fingerprint()],
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let options = Options {
                addr: endpoint.local_addr().unwrap(),
                expect: server_id.fingerprint(),
                dir: PathBuf::new(),
                test_input: false,
                bitrate_kbps: 12_345,
                display: 2,
                snapshot: None,
            };
            let state = Arc::new(ConnectionState {
                generation: AtomicU64::new(0),
                status: AtomicU8::new(255),
                display: AtomicU8::new(2),
            });
            let (input, input_rx) = tokio::sync::mpsc::unbounded_channel();
            let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
            let (frames, frame_rx) = mpsc::channel();
            let (events, _event_rx) = mpsc::channel();
            let network = tokio::spawn(run_network(
                options,
                client_id,
                NetworkIo {
                    frames,
                    events,
                    input: input_rx,
                    shutdown: shutdown_rx,
                    state: Arc::clone(&state),
                    audio: None,
                },
            ));
            let server = tokio::spawn(async move {
                for attempt in 0..2 {
                    let mut session = transport::accept(&endpoint).await.unwrap();
                    assert!(matches!(
                        session.recv_control().await.unwrap(),
                        Message::Hello(_)
                    ));
                    session
                        .send_control(&Message::Welcome(proto::Welcome {
                            protocol_version: PROTOCOL_VERSION,
                            supports_444: false,
                            status: if attempt == 0 {
                                StatusReport::Ok
                            } else {
                                StatusReport::MissingAccessibilityPermission
                            },
                            screen_width: 1920,
                            screen_height: 1080,
                            agent_version: "test".to_owned(),
                        }))
                        .await
                        .unwrap();
                    match session.recv_control().await.unwrap() {
                        Message::SetQuality(quality) => {
                            assert_eq!(quality.max_bitrate_kbps, 12_345)
                        }
                        other => panic!("unexpected setup: {other:?}"),
                    }
                    assert_eq!(
                        session.recv_control().await.unwrap(),
                        Message::SelectDisplay(if attempt == 0 { 2 } else { 4 })
                    );
                    if attempt == 1 {
                        session
                            .send_control(&Message::Status(StatusReport::Ok))
                            .await
                            .unwrap();
                    }
                    let key = session.recv_control().await.unwrap();
                    assert_eq!(
                        key,
                        Message::Input(InputEvent::Key {
                            code: if attempt == 0 { 0x23 } else { 0x12 },
                            extended: false,
                            pressed: true
                        })
                    );
                    if attempt == 0 {
                        session.close("test reconnect");
                        continue;
                    }
                    for kind in [
                        proto::FrameKind::Cursor,
                        proto::FrameKind::Status,
                        proto::FrameKind::Video,
                    ] {
                        session
                            .send_frame(
                                &proto::FrameHeader {
                                    kind,
                                    frame_id: 1,
                                    capture_ts_us: 0,
                                    width: 2,
                                    height: 2,
                                    keyframe: true,
                                },
                                &[1, 2, 3],
                            )
                            .await
                            .unwrap();
                    }
                    assert_eq!(
                        session.recv_control().await.unwrap(),
                        Message::Input(InputEvent::Key {
                            code: 0x12,
                            extended: false,
                            pressed: false
                        })
                    );
                    assert_eq!(session.recv_control().await.unwrap(), Message::Goodbye);
                    session.close("goodbye received");
                }
            });
            while !state.ready(1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            input
                .send(Outgoing {
                    generation: 1,
                    message: Message::Input(InputEvent::Key {
                        code: 0x23,
                        extended: false,
                        pressed: true,
                    }),
                })
                .unwrap();
            while state.generation.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            state.display.store(4, Ordering::Release);
            input
                .send(Outgoing {
                    generation: 1,
                    message: Message::Clipboard(proto::ClipboardData {
                        format: proto::ClipFormat::Utf8,
                        data: b"stale".to_vec(),
                    }),
                })
                .unwrap();
            while !state.ready(2) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            input
                .send(Outgoing {
                    generation: 1,
                    message: Message::Input(InputEvent::Key {
                        code: 0x24,
                        extended: false,
                        pressed: true,
                    }),
                })
                .unwrap();
            input
                .send(Outgoing {
                    generation: 2,
                    message: Message::Input(InputEvent::Key {
                        code: 0x12,
                        extended: false,
                        pressed: true,
                    }),
                })
                .unwrap();
            let frame = loop {
                if let Ok(frame) = frame_rx.try_recv() {
                    break frame;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(frame.generation, 2);
            assert_eq!(frame.header.kind, proto::FrameKind::Video);
            assert_eq!(frame.payload, vec![1, 2, 3]);
            assert!(frame_rx.try_recv().is_err());
            shutdown.send(()).unwrap();
            network.await.unwrap().unwrap();
            server.await.unwrap();
            assert_eq!(state.generation.load(Ordering::Acquire), 0);
        })
        .await
        .expect("network integration test timed out");
    }

    #[test]
    fn escape_is_remote_and_quit_is_explicit_hotkey() {
        let escape = scan_code_for(minifb::Key::Escape).unwrap();
        assert_eq!(escape.code, 1);
        assert!(!escape.extended);
        assert_eq!(local_hotkey(minifb::Key::Escape), None);
        assert_eq!(local_hotkey(minifb::Key::Q), Some(Hotkey::Quit));
        assert_eq!(local_hotkey(minifb::Key::S), Some(Hotkey::Stats));
    }

    #[test]
    fn only_modifiers_are_resynced_on_refocus() {
        use minifb::Key;
        // 每个修饰键都有独立的 VK，且互不相同；普通键不查系统状态。
        let modifiers = [
            Key::LeftShift,
            Key::RightShift,
            Key::LeftCtrl,
            Key::RightCtrl,
            Key::LeftAlt,
            Key::RightAlt,
            Key::LeftSuper,
            Key::RightSuper,
        ];
        let vks: BTreeSet<i32> = modifiers.iter().filter_map(|k| modifier_vk(*k)).collect();
        assert_eq!(vks.len(), modifiers.len());
        assert_eq!(modifier_vk(Key::LeftCtrl), Some(0xA2));
        assert_eq!(modifier_vk(Key::RightAlt), Some(0xA5));
        for plain in [Key::Q, Key::S, Key::Tab, Key::Escape, Key::Key1] {
            assert_eq!(modifier_vk(plain), None);
            assert!(!modifier_is_physically_down(plain));
        }
    }
}
