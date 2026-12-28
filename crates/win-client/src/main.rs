//! Windows 客户端：地址簿 + 密码登录 + 远程画面。
//!
//! 发布版不显示控制台窗口（双击只出界面）；从命令行带参数启动时会挂到父控制台，
//! 保留 --print / --init-mac 等命令的输出。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//!
//! 用法：
//!   win-client                                   # 打开地址簿窗口
//!   win-client --addr <IP:端口> --password <密码>  # 直接连接
//!   win-client --print                           # 打印本机客户端指纹

mod audio;
mod files;
mod hosts;
mod keys;
mod net;
mod png;
mod provision;
mod secrets;
mod video;

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui;
use net::{
    ConnectSpec, ConnectionState, NetEvent, NetworkIo, NetworkWorker, Outgoing, ReceivedFrame,
    SentInputs,
};
use proto::{InputEvent, Message, StatusReport};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use transport::{Fingerprint, Identity};

/// 密码与地址在地址簿里是明文保存的（仅本机当前用户可读），
/// 与 RealVNC 的"记住密码"同级别；不要把地址簿文件放到共享目录。
const DEFAULT_BITRATE_KBPS: u32 = 12_000;

/// 画质档位：名称 + 码率（kbps）。点击顶栏「画质」循环切换，立即生效。
const QUALITY_TIERS: [(&str, u32); 3] = [("标准", 12_000), ("高清", 20_000), ("超清", 32_000)];

#[derive(Default)]
struct Cli {
    addr: Option<String>,
    expect: Option<String>,
    password: Option<String>,
    username: Option<String>,
    snapshot: Option<(PathBuf, u64)>,
    audio_dump: Option<(PathBuf, u64)>,
    bitrate: Option<u32>,
    display: u8,
    print: bool,
    init: bool,
    version: bool,
}

impl Cli {
    fn parse() -> Result<Self> {
        let mut cli = Cli::default();
        let mut args = std::env::args().skip(1);
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--print" => cli.print = true,
                "--init-mac" => cli.init = true,
                "--version" | "-V" => cli.version = true,
                "--addr" => cli.addr = Some(args.next().context("--addr 缺少参数")?),
                "--expect" => cli.expect = Some(args.next().context("--expect 缺少参数")?),
                "--password" => cli.password = Some(args.next().context("--password 缺少参数")?),
                "--username" => cli.username = Some(args.next().context("--username 缺少参数")?),
                "--display" => cli.display = args.next().context("--display 缺少参数")?.parse()?,
                "--bitrate" => {
                    cli.bitrate = Some(args.next().context("--bitrate 缺少参数")?.parse()?)
                }
                "--snapshot" => {
                    let path = PathBuf::from(args.next().context("--snapshot 缺少路径")?);
                    let seconds = args.next().context("--snapshot 缺少秒数")?.parse()?;
                    cli.snapshot = Some((path, seconds));
                }
                "--audio-dump" => {
                    let path = PathBuf::from(args.next().context("--audio-dump 缺少路径")?);
                    let seconds = args.next().context("--audio-dump 缺少秒数")?.parse()?;
                    cli.audio_dump = Some((path, seconds));
                }
                other => bail!("未知参数 {other}"),
            }
        }
        Ok(cli)
    }
}

/// 弹窗状态。
enum Dialog {
    /// 新建或编辑一台机器。
    Edit {
        index: Option<usize>,
        name: String,
        addr: String,
        username: String,
        password: String,
        remember: bool,
    },
    /// 登录：当 Mac 端启用了账号认证时出现。
    Login {
        host: usize,
        addr: String,
        username: String,
        password: String,
        remember: bool,
        auto_init: bool,
        error: Option<String>,
    },
}

/// 一次文件传输（上传或下载）的界面状态。
struct Transfer {
    id: u64,
    label: String,
    upload: bool,
    done: u64,
    total: u64,
    /// None = 进行中；Some(Ok) = 完成（附说明）；Some(Err) = 失败原因。
    result: Option<Result<String, String>>,
    /// 还没轮到执行（超过并发上限时排队）。
    queued: bool,
}

/// Mac 文件浏览器：目录列表 + 传输任务。路径以 `/` 开头，相对 Mac 的 home。
struct FileBrowser {
    path: String,
    entries: Vec<transport::Entry>,
    /// 正在等待哪个 id 的目录响应；None = 没有在加载。
    loading: Option<u64>,
    selected: Option<usize>,
    transfers: Vec<Transfer>,
    next_id: u64,
    error: Option<String>,
    /// 「按路径下载」输入框的内容。
    path_input: String,
    /// 输入框是否有焦点；有焦点时键盘不转发给 Mac。
    path_input_focused: bool,
}

impl FileBrowser {
    fn new() -> Self {
        Self {
            path: "/".to_owned(),
            entries: Vec::new(),
            loading: None,
            selected: None,
            transfers: Vec::new(),
            next_id: 1,
            error: None,
            path_input: String::new(),
            path_input_focused: false,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// 上一级路径；已在根时仍返回根。
    fn parent_of(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(0) | None => "/".to_owned(),
            Some(at) => trimmed[..at].to_owned(),
        }
    }

    fn join(path: &str, name: &str) -> String {
        if path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", path.trim_end_matches('/'))
        }
    }

    fn human_size(bytes: u64) -> String {
        const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
        let mut value = bytes as f64;
        let mut unit = 0;
        while value >= 1024.0 && unit + 1 < UNITS.len() {
            value /= 1024.0;
            unit += 1;
        }
        if unit == 0 {
            format!("{bytes} B")
        } else {
            format!("{value:.1} {}", UNITS[unit])
        }
    }
}

struct SessionView {
    decoder: video::VideoDecoder,
    texture: Option<egui::TextureHandle>,
    rgba: Vec<u8>,
    modifiers: keys::ModifierTracker,
    sent: SentInputs,
    last_mouse: Option<(i32, i32)>,
    physical_buttons: [bool; 3],
    blocked_buttons: [bool; 3],
    errors: u64,
    request_keyframe_at: Option<Instant>,
    stats: Stats,
    /// 纹理用最近邻（放大或 1:1 时更锐利）；缩小时用线性。
    use_nearest: bool,
    /// 同位置点击的延迟按下（先补发移动，等一会儿再发按下）。
    pending_press: Option<(Instant, usize)>,
    /// 每个按键最后一次发出“按下”的时刻：保证按下和松开之间至少隔一小会儿。
    press_sent_at: [Option<Instant>; 3],
    /// 上次同步给 Mac 的 CapsLock 状态；None = 本代连接还没同步过。
    caps_on: Option<bool>,
    /// 已应用画面的最新采集时间戳（微秒）；跨流乱序到达的旧帧直接丢弃。
    last_capture_ts: u64,
    /// 上次打印「无损静帧」日志的时刻（避免每次静帧都刷日志）。
    last_still_log: Option<Instant>,
}

struct Stats {
    frames: u64,
    bytes: u64,
    decode_us: u64,
    fps: f32,
    mbps: f32,
    decode_ms: f32,
    window: Instant,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            frames: 0,
            bytes: 0,
            decode_us: 0,
            fps: 0.0,
            mbps: 0.0,
            decode_ms: 0.0,
            window: Instant::now(),
        }
    }
}

impl Default for SessionView {
    fn default() -> Self {
        Self {
            decoder: video::VideoDecoder::new().expect("创建解码器失败"),
            texture: None,
            rgba: Vec::new(),
            modifiers: keys::ModifierTracker::default(),
            sent: SentInputs::default(),
            last_mouse: None,
            physical_buttons: [false; 3],
            blocked_buttons: [false; 3],
            errors: 0,
            request_keyframe_at: None,
            use_nearest: false,
            pending_press: None,
            press_sent_at: [None; 3],
            caps_on: None,
            last_capture_ts: 0,
            last_still_log: None,
            stats: Stats::default(),
        }
    }
}

/// 正在进行的远程初始化：SSH 跑脚本，日志实时显示。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProvisionKind {
    Init,
    Diagnose,
    Update,
}

struct Provision {
    kind: ProvisionKind,
    lines: mpsc::Receiver<String>,
    result: mpsc::Receiver<Result<String>>,
    log: Vec<String>,
    host_index: usize,
    addr: String,
    username: String,
    password: String,
    fingerprint: Option<Fingerprint>,
    /// 结果里的错误已转成字符串：anyhow::Error 不能 Clone，而这里需要按帧读取。
    finished: Option<Result<String, String>>,
    /// 结果是否已经处理过（日志/报错只做一次）。
    announced: bool,
}

impl Provision {
    fn pump(&mut self) {
        while let Ok(line) = self.lines.try_recv() {
            self.log.push(line);
            if self.log.len() > 400 {
                self.log.remove(0);
            }
        }
        if self.finished.is_none() {
            if let Ok(result) = self.result.try_recv() {
                self.finished = Some(result.map_err(|error| format!("{error:#}")));
            }
        }
    }

    fn running(&self) -> bool {
        self.finished.is_none()
    }
}

struct NetHandles {
    /// 持有网络线程；丢弃时发 Goodbye 并回收线程。
    _worker: NetworkWorker,
    frames: mpsc::Receiver<ReceivedFrame>,
    events: mpsc::Receiver<NetEvent>,
    input: tokio::sync::mpsc::UnboundedSender<Outgoing>,
    /// 文件操作请求通道；通过网络线程内的 QUIC 连接执行。
    file_ops: tokio::sync::mpsc::UnboundedSender<net::FileOp>,
    state: Arc<ConnectionState>,
    generation: u64,
    status: Option<StatusReport>,
    detail: String,
    host_addr: String,
    /// Welcome 里回报的 Mac 端版本（未连接时为 None）。
    agent_version: Option<String>,
    /// 最近一次 Mac 端回报的可采集显示器列表。
    displays: Vec<proto::DisplayInfo>,
}

impl NetHandles {
    fn send_input(&self, sent: &mut SentInputs, event: InputEvent) {
        if self.state.ready(self.generation)
            && self
                .input
                .send(Outgoing {
                    generation: self.generation,
                    message: Message::Input(event),
                })
                .is_ok()
        {
            sent.record(event);
        }
    }

    fn send_message(&self, message: Message) {
        let _ = self.input.send(Outgoing {
            generation: self.generation,
            message,
        });
    }
}

struct App {
    book: hosts::HostBook,
    selected: Option<usize>,
    addr_input: String,
    /// 打开地址簿时让地址输入框直接获得焦点。
    focus_addr: bool,
    /// 地址输入框是否有焦点（含回车失焦的那一帧）；用于避免和列表的 Enter 冲突。
    addr_focused: bool,
    /// 文件面板当前占用的屏幕矩形：面板是盖在画面上的，指针在面板里时不该把键鼠转发给 Mac。
    file_panel_rect: Option<egui::Rect>,
    /// 设备列表搜索词。
    search: String,
    /// 下一帧把焦点交给搜索框（Ctrl+F 触发）。
    focus_search: bool,
    dialog: Option<Dialog>,
    error: Option<String>,
    identity: Identity,
    net: Option<NetHandles>,
    session: Option<SessionView>,
    /// 必须持有：流在 Drop 时停止。
    _audio_player: Option<audio::AudioPlayer>,
    audio_sink: Option<audio::AudioSink>,
    clipboard: Option<arboard::Clipboard>,
    last_clipboard: String,
    last_clipboard_poll: Instant,
    show_stats: bool,
    snapshot: Option<(PathBuf, u64)>,
    audio_dump: Option<(PathBuf, u64)>,
    snapshot_start: Instant,
    bitrate: u32,
    /// 当前画质档位（QUALITY_TIERS 下标）。
    quality: usize,
    /// 实际像素：1:1 显示、不缩放（最清晰，可滚动）。
    actual_pixels: bool,
    pending_display: u8,
    audio_chunks: u64,
    audio_peak: u32,
    /// 本机指纹，显示给用户授权用。
    my_fingerprint: String,
    show_fingerprint: bool,
    provision: Option<Provision>,
    /// 文件浏览器（None = 未打开）。
    file_browser: Option<FileBrowser>,
    /// 收到「缺少录屏权限」后，等待界面线程尝试自动重启 Mac 服务。
    restart_due: bool,
    /// 自动重启任务的回执；None = 没有在重启。
    restart_rx: Option<mpsc::Receiver<Result<String>>>,
    /// 本次连接已自动重启的次数，成功后清零。
    restart_tries: u32,
    restart_last: Option<Instant>,
    /// 「地址簿里没有密码」只提示一次。
    restart_warned: bool,
    /// 正在等用户确认是否更新 Mac 端。
    confirm_update: bool,
    /// 手动选择安装包时的校验错误，只在更新对话框里显示。
    agent_app_error: Option<String>,
    /// 这次重启是切回窗口时补的，可以跳过 2 分钟冷却。
    restart_force: bool,
    /// 上一帧窗口是否聚焦，用于识别“切回来”这个动作。
    was_focused: bool,
    /// 滚轮方向：false = Mac 风格（自然，默认）；true = Windows 风格（反向）。
    wheel_windows: bool,
    /// 界面上下文：网络线程用它按需唤醒重绘。
    egui_ctx: egui::Context,
    /// 当前选中的显示器序号（主屏为 0）。
    selected_display: u8,
    /// 上次发给 Mac 的期望分辨率；None 表示连接（重连）后还要再发一次。
    remote_size_sent: Option<(u16, u16)>,
    /// 窗口尺寸变化去抖：待发送的目标与首次变化的时刻。
    remote_size_pending: Option<((u16, u16), Instant)>,
    /// 上次与本机交换过的图片剪贴板指纹（FNV-1a），避免重复发送与回环。
    last_clipboard_image: Option<u64>,
    /// 是否按窗口尺寸自适应远端分辨率；snapshot / audio-dump 自动化模式不参与。
    resize_by_window: bool,
    /// Mac 端下发的最新光标形状（未收到时为 None，显示系统默认光标）。
    cursor_shape: Option<CursorShapeView>,
    /// 无损静帧交给后台线程解码（整屏 PNG 解码放到界面线程会卡顿）；容量 1，只留最新。
    still_tx: mpsc::SyncSender<(u64, u64, Vec<u8>)>,
    still_rx: mpsc::Receiver<(u64, u64, usize, usize, Vec<u8>, usize)>,
    still_queued: bool,
    still_latest: Option<(u64, u64, Vec<u8>)>,
}

/// 本地绘制的远端光标：PNG 纹理 + 采集画面像素尺寸与热点。
struct CursorShapeView {
    texture: egui::TextureHandle,
    width: f32,
    height: f32,
    hotspot_x: f32,
    hotspot_y: f32,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, cli: Cli) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx);
        let identity = Identity::load_or_create(&hosts::config_dir()).expect("加载客户端身份失败");
        let (audio_player, audio_sink) = match audio::AudioPlayer::start() {
            Some((player, sink)) => (Some(player), Some(sink)),
            None => {
                eprintln!("[audio] 没有可用的音频输出设备，本次不播放声音");
                (None, None)
            }
        };
        // 无损静帧（整屏 PNG）解码放后台：界面线程只负责把结果贴成纹理。
        let (still_tx, still_payload_rx) = mpsc::sync_channel::<(u64, u64, Vec<u8>)>(1);
        let (still_result_tx, still_rx) =
            mpsc::channel::<(u64, u64, usize, usize, Vec<u8>, usize)>();
        std::thread::spawn(move || {
            while let Ok((generation, capture_ts_us, payload)) = still_payload_rx.recv() {
                let png_bytes = payload.len();
                match png::decode(&payload) {
                    Ok((width, height, rgba)) => {
                        let _ = still_result_tx.send((
                            generation,
                            capture_ts_us,
                            width,
                            height,
                            rgba,
                            png_bytes,
                        ));
                    }
                    Err(error) => {
                        log_line(&format!("无损静帧解码失败：{error:#}"));
                        let _ = still_result_tx.send((
                            generation,
                            capture_ts_us,
                            0,
                            0,
                            Vec::new(),
                            png_bytes,
                        ));
                    }
                }
            }
        });
        let clipboard = arboard::Clipboard::new().ok();
        let my_fingerprint = identity.fingerprint().to_hex();
        let mut book = hosts::HostBook::load();
        let migrated = book.migrate_plaintext_passwords();
        if migrated > 0 {
            let _ = book.save();
            eprintln!("[secrets] 已把 {migrated} 条明文密码迁入系统凭据");
        }
        let mut app = Self {
            book,
            selected: None,
            addr_input: String::new(),
            focus_addr: true,
            addr_focused: false,
            file_panel_rect: None,
            search: String::new(),
            focus_search: false,
            dialog: None,
            error: None,
            identity,
            net: None,
            session: None,
            _audio_player: audio_player,
            audio_sink,
            clipboard,
            last_clipboard: String::new(),
            last_clipboard_poll: Instant::now(),
            show_stats: false,
            snapshot: cli.snapshot.clone(),
            audio_dump: cli.audio_dump.clone(),
            snapshot_start: Instant::now(),
            bitrate: cli.bitrate.unwrap_or(DEFAULT_BITRATE_KBPS),
            quality: 0,
            actual_pixels: false,
            pending_display: cli.display,
            audio_chunks: 0,
            audio_peak: 0,
            my_fingerprint,
            show_fingerprint: false,
            provision: None,
            file_browser: None,
            restart_due: false,
            restart_rx: None,
            restart_tries: 0,
            restart_last: None,
            restart_warned: false,
            confirm_update: false,
            agent_app_error: None,
            restart_force: false,
            was_focused: true,
            wheel_windows: hosts::Settings::load().wheel_windows,
            egui_ctx: cc.egui_ctx.clone(),
            selected_display: 0,
            remote_size_sent: None,
            remote_size_pending: None,
            last_clipboard_image: None,
            resize_by_window: cli.snapshot.is_none() && cli.audio_dump.is_none(),
            cursor_shape: None,
            still_tx,
            still_rx,
            still_queued: false,
            still_latest: None,
        };
        // --audio-dump：开启录制。没有输出设备时 AudioSink 不存在，收不到音频。
        if app.audio_dump.is_some() {
            match app.audio_sink.as_mut() {
                Some(sink) => sink.enable_recording(),
                None => {
                    // 自动化参数，直接失败比等几十秒再报"没收到音频"更有用。
                    eprintln!(
                        "错误：没有可用的音频输出设备，无法录制；请确认本机有播放设备且未被独占"
                    );
                    std::process::exit(1);
                }
            }
        }
        // 命令行直连
        if let Some(addr) = cli.addr {
            let password = cli.password.unwrap_or_default();
            let username = cli.username.unwrap_or_default();
            let fingerprint = cli.expect.and_then(|hex| Fingerprint::parse_hex(&hex).ok());
            app.connect(addr, username, password, fingerprint, false);
        }
        app
    }

    /// 需要时先 SSH 初始化，再建立连接。
    fn begin(
        &mut self,
        addr: String,
        username: String,
        password: String,
        fingerprint: Option<Fingerprint>,
        host_index: usize,
        auto_init: bool,
    ) {
        if !auto_init {
            self.connect(addr, username, password, fingerprint, false);
            return;
        }
        let (line_tx, line_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        provision::spawn_provision(
            addr.clone(),
            username.clone(),
            password.clone(),
            self.agent_bundle(),
            line_tx,
            result_tx,
        );
        self.provision = Some(Provision {
            kind: ProvisionKind::Init,
            lines: line_rx,
            result: result_rx,
            log: vec!["[init] 通过 SSH 连接 Mac…".to_owned()],
            host_index,
            addr,
            username,
            password,
            fingerprint,
            finished: None,
            announced: false,
        });
    }

    fn poll_provision(&mut self) {
        let Some(provision) = self.provision.as_mut() else {
            return;
        };
        provision.pump();
        let kind = provision.kind;
        let Some(finished) = provision.finished.clone() else {
            return;
        };
        match (kind, finished) {
            // 诊断只展示结果，绝不发起连接。
            (ProvisionKind::Diagnose, _) => {}
            (ProvisionKind::Init, Ok(message)) => {
                log_line(&message);
                let Some(done) = self.provision.take() else {
                    return;
                };
                if let Some(host) = self.book.hosts.get_mut(done.host_index) {
                    host.initialized = true;
                    let _ = self.book.save();
                }
                self.connect(
                    done.addr,
                    done.username,
                    done.password,
                    done.fingerprint,
                    false,
                );
            }
            (ProvisionKind::Init, Err(error)) => {
                let error = error.as_str();
                let Some(done) = self.provision.take() else {
                    return;
                };
                let already_usable = self
                    .book
                    .hosts
                    .get(done.host_index)
                    .map(|host| host.initialized)
                    .unwrap_or(false);
                if already_usable {
                    // 以前连通过：初始化失败多半只是构建问题，服务可能仍在跑。
                    self.error = Some(format!("自动初始化未完成，已直接连接：{error}"));
                    self.connect(
                        done.addr,
                        done.username,
                        done.password,
                        done.fingerprint,
                        false,
                    );
                } else {
                    // 已经说清缺什么（如缺 App/仓库）的错误不再叠加“远程登录”这类泛化提示。
                    let hint = if error.contains("远程登录") || error.contains("WinMacRemoteAgent")
                    {
                        ""
                    } else {
                        "。请确认已开启「远程登录」，且目标机可写入 ~/win-mac-remote"
                    };
                    self.error = Some(format!("初始化这台 Mac 失败：{error}{hint}"));
                }
            }
            (ProvisionKind::Update, Ok(message)) => {
                if !provision.announced {
                    provision.announced = true;
                    log_line(&message);
                }
            }
            (ProvisionKind::Update, Err(error)) => {
                if !provision.announced {
                    provision.announced = true;
                    log_line(&format!("更新 Mac 端失败：{error}"));
                    self.error = Some(format!("更新 Mac 端失败：{error}"));
                }
            }
        }
    }

    fn provision_window(&mut self, ctx: &egui::Context) {
        let Some(provision) = self.provision.as_mut() else {
            return;
        };
        let running = provision.running();
        let diagnostic = provision.kind == ProvisionKind::Diagnose;
        let title = match provision.kind {
            ProvisionKind::Diagnose => "诊断信息",
            ProvisionKind::Update => "更新 Mac 端",
            ProvisionKind::Init => "正在初始化 Mac",
        };
        let mut connect_anyway = false;
        let mut dismiss = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(true)
            .default_width(720.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(match provision.kind {
                            ProvisionKind::Diagnose => "正在收集 Mac 端状态…",
                            ProvisionKind::Update => "正在上传并替换 Mac 端安装包…",
                            ProvisionKind::Init => {
                                "正在通过 SSH 构建并启动服务，可能需要 1–2 分钟…"
                            }
                        });
                    });
                } else if diagnostic {
                    ui.label(
                        egui::RichText::new("诊断只读，不会影响当前连接")
                            .size(12.5)
                            .color(TEXT_WEAK),
                    );
                }
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &provision.log {
                            ui.monospace(line);
                        }
                    });
                if let Some(finished) = &provision.finished {
                    ui.add_space(4.0);
                    match finished {
                        Ok(message) => ui.colored_label(
                            egui::Color32::from_rgb(32, 150, 86),
                            format!("完成：{message}"),
                        ),
                        Err(error) => ui.colored_label(
                            egui::Color32::from_rgb(198, 62, 62),
                            format!("失败：{error}"),
                        ),
                    };
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if !running {
                        // 只有初始化需要"仍然连接"；诊断只读，更新会自动重连。
                        if provision.kind == ProvisionKind::Init
                            && ui.add(secondary_button("仍然连接")).clicked()
                        {
                            connect_anyway = true;
                        }
                        if ui.add(ghost_button("关闭")).clicked() {
                            dismiss = true;
                        }
                    }
                });
            });
        if connect_anyway {
            if let Some(done) = self.provision.take() {
                self.connect(
                    done.addr,
                    done.username,
                    done.password,
                    done.fingerprint,
                    false,
                );
            }
        } else if dismiss {
            self.provision = None;
        }
    }

    /// 发起一次连接；已有连接先断开。
    fn connect(
        &mut self,
        addr: String,
        username: String,
        password: String,
        fingerprint: Option<Fingerprint>,
        remember_password: bool,
    ) {
        log_line(&format!(
            "connect: {addr}（用户 {username:?}，密码{}）",
            if password.is_empty() {
                "为空"
            } else {
                "已填"
            }
        ));
        let addr = match hosts::normalize_address(&addr) {
            Ok(addr) => addr,
            Err(reason) => {
                self.error = Some(reason);
                return;
            }
        };
        let parsed: SocketAddr = match resolve_address(&addr) {
            Ok(parsed) => parsed,
            Err(reason) => {
                self.error = Some(reason);
                return;
            }
        };
        self.teardown("开始新连接");
        self.error = None;
        let state = Arc::new(ConnectionState::new(self.pending_display));
        let (frame_tx, frame_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (file_ops_tx, file_ops_rx) = tokio::sync::mpsc::unbounded_channel();
        let (request_width, request_height) = if self.resize_by_window {
            desired_remote_size(&self.egui_ctx)
        } else {
            // 自动化模式（--snapshot / --audio-dump）不请求改虚拟屏分辨率。
            (0, 0)
        };
        let spec = ConnectSpec {
            addr: parsed,
            fingerprint,
            username: username.clone(),
            password: password.clone(),
            bitrate_kbps: self.bitrate,
            request_width,
            request_height,
        };
        self.remote_size_sent = Some((request_width, request_height));
        self.remote_size_pending = None;
        self.selected_display = self.pending_display;
        self.last_clipboard_image = None;
        let io = NetworkIo {
            frames: frame_tx,
            events: net::EventSink::new(event_tx, Some(self.egui_ctx.clone())),
            input: input_rx,
            file_ops: file_ops_rx,
            shutdown: {
                // 占位，spawn 内部会替换
                let (_tx, rx) = tokio::sync::oneshot::channel();
                rx
            },
            state: Arc::clone(&state),
            audio: self.audio_sink.clone(),
        };
        // 记住密码：存进系统凭据（仅当用户勾选）。
        // 没勾选时保持现状——取消勾选由编辑对话框负责清理，
        // 这里不能删，否则从地址簿直接连接会把已保存的密码删掉。
        if remember_password {
            let host_index = self.book.hosts.iter().position(|host| host.addr == addr);
            if let Some(index) = host_index {
                self.store_password(index, &password);
            }
        }
        let worker = NetworkWorker::spawn(spec, self.identity.clone(), io);
        self.net = Some(NetHandles {
            _worker: worker,
            frames: frame_rx,
            events: event_rx,
            input: input_tx,
            file_ops: file_ops_tx,
            state,
            generation: 0,
            status: None,
            detail: "正在连接".to_owned(),
            host_addr: addr,
            agent_version: None,
            displays: Vec::new(),
        });
        self.session = Some(SessionView::default());
    }

    fn teardown(&mut self, reason: &str) {
        log_line(&format!("teardown: {reason}"));
        if let Some(session) = self.session.as_mut() {
            release_all(session, self.net.as_ref());
        }
        self.session = None;
        self.file_browser = None;
        self.cursor_shape = None;
        self.restart_due = false;
        self.restart_rx = None;
        self.restart_tries = 0;
        self.restart_last = None;
        self.restart_warned = false;
        self.restart_force = false;
        // worker 在这里 Drop：发 Goodbye、释放远端按键、有界等待退出。
        self.net = None;
    }

    /// 检测到缺少录屏权限时，用地址簿里的账号密码通过 SSH 重启 Mac 端服务。
    ///
    /// 录屏授权按进程缓存，改完系统设置必须重启服务才生效。限制：
    /// 同一轮问题最多重试 3 次、间隔 90 秒，避免反复踢掉会话；
    /// 状态恢复为「正常」后计数清零。
    fn auto_restart_agent(&mut self) {
        if !std::mem::take(&mut self.restart_due) {
            return;
        }
        let forced = std::mem::take(&mut self.restart_force);
        if !restart_allowed(
            self.restart_tries,
            self.restart_last,
            self.restart_rx.is_some(),
            Instant::now(),
            forced,
        ) {
            return;
        }
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let addr = net.host_addr.clone();
        let Some(host) = self.book.hosts.iter().find(|host| host.addr == addr) else {
            return;
        };
        let username = host.username.clone();
        let password = host_password(host);
        if username.is_empty() || password.is_empty() {
            if !self.restart_warned {
                self.restart_warned = true;
                log_line("缺少录屏权限：地址簿里没有密码，无法自动重启 Mac 端服务");
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        provision::spawn_restart_agent(addr, username, password, tx);
        self.restart_rx = Some(rx);
        self.restart_tries += 1;
        self.restart_last = Some(Instant::now());
        if let Some(net) = self.net.as_mut() {
            net.detail = "正在重启 Mac 端服务…".to_owned();
        }
        log_line("缺少录屏权限：已自动重启 Mac 端服务（授权后需要重启才生效）");
    }

    fn poll_restart_agent(&mut self) {
        let result = match self.restart_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Empty)) => return,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.restart_rx = None;
                return;
            }
            None => return,
        };
        self.restart_rx = None;
        match result {
            Ok(message) => log_line(&message),
            Err(error) => log_line(&format!("自动重启失败：{error:#}")),
        }
    }

    /// 当前使用的 Mac 安装包：优先手动选择，其次按 exe 位置自动查找。
    fn agent_bundle(&self) -> Option<PathBuf> {
        self.book
            .agent_app
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| provision::is_app_bundle(path))
            .or_else(provision::find_app_bundle)
    }

    /// 把密码存进系统凭据，并清掉地址簿里的明文。
    fn store_password(&mut self, index: usize, password: &str) {
        let Some(host) = self.book.hosts.get_mut(index) else {
            return;
        };
        host.remember_password = true;
        host.password = None;
        let addr = host.addr.clone();
        let _ = self.book.save();
        if let Err(error) = secrets::store(&addr, password) {
            log_line(&format!("{error}；密码未保存，下次需要重新输入"));
        }
    }

    /// 删除已保存的密码（取消勾选“记住密码”或删除设备时）。
    fn forget_password(&mut self, index: usize) {
        let Some(host) = self.book.hosts.get_mut(index) else {
            return;
        };
        host.password = None;
        let addr = host.addr.clone();
        let _ = self.book.save();
        let _ = secrets::delete(&addr);
    }

    /// 上传本机安装包并重启 Mac 端服务（不改认证配置、不改启动参数）。
    fn start_update(&mut self) {
        let Some(net) = self.net.as_ref() else {
            self.error = Some("更新 Mac 端需要先连接".to_owned());
            return;
        };
        let addr = net.host_addr.clone();
        let (username, password, fingerprint) =
            match self.book.hosts.iter().find(|host| host.addr == addr) {
                Some(host) => (
                    host.username.clone(),
                    host_password(host),
                    host.fingerprint
                        .as_deref()
                        .and_then(|hex| Fingerprint::parse_hex(hex).ok()),
                ),
                None => {
                    self.error = Some("地址簿里没有这台设备".to_owned());
                    return;
                }
            };
        let host_index = self
            .book
            .hosts
            .iter()
            .position(|host| host.addr == addr)
            .unwrap_or(usize::MAX);
        if username.is_empty() || password.is_empty() {
            self.error =
                Some("更新需要该设备的用户名和密码，请先在登录时勾选「记住密码」".to_owned());
            return;
        }
        let Some(app) = self.agent_bundle() else {
            self.error =
                Some("没有找到 WinMacRemoteAgent.app，请在更新对话框里选择安装包".to_owned());
            return;
        };
        let (line_tx, line_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        log_line(&format!("更新 Mac 端：上传 {}", app.display()));
        provision::spawn_update_app(
            addr.clone(),
            username.clone(),
            password.clone(),
            app,
            line_tx,
            result_tx,
        );
        self.provision = Some(Provision {
            kind: ProvisionKind::Update,
            lines: line_rx,
            result: result_rx,
            log: vec!["[update] 通过 SSH 上传安装包…".to_owned()],
            host_index,
            addr,
            username,
            password,
            fingerprint,
            finished: None,
            announced: false,
        });
    }

    fn poll_network(&mut self, ctx: &egui::Context) {
        if let Some(sink) = &self.audio_sink {
            let (chunks, peak) = sink.take_stats();
            self.audio_chunks = chunks;
            self.audio_peak = peak;
        }
        let Some(net) = self.net.as_mut() else {
            return;
        };
        let mut drop_net = false;
        while let Ok(event) = net.events.try_recv() {
            match event {
                NetEvent::Connecting => net.detail = "正在连接".to_owned(),
                NetEvent::Connected {
                    generation,
                    agent_version,
                } => {
                    net.generation = generation;
                    net.agent_version = Some(agent_version);
                    // 重连后 Hello 里的尺寸可能已经过时：让 maybe_resize_remote 重新同步一次。
                    self.remote_size_sent = None;
                    self.remote_size_pending = None;
                    net.detail = "已连接".to_owned();
                    net.status = Some(StatusReport::Ok);
                    if let Some(session) = self.session.as_mut() {
                        session.sent = SentInputs::default();
                        session.last_mouse = None;
                        let _ = session.decoder.reset();
                    }
                }
                NetEvent::Status { generation, status } => {
                    if net::same_session(generation, net.generation) && net.status != Some(status) {
                        // 采集还没出帧（等待录屏确认/采集重启）不打断输入；只有权限/状态异常才释放按键。
                        if !net::input_allowed(status) {
                            if let Some(session) = self.session.as_mut() {
                                release_all(session, Some(net));
                            }
                        }
                        net.status = Some(status);
                        match status {
                            StatusReport::Ok => {
                                self.restart_tries = 0;
                                self.restart_warned = false;
                            }
                            StatusReport::MissingScreenCapturePermission => {
                                // 录屏授权按进程缓存，改完系统设置必须重启 Mac 服务。
                                // 这里只打标记：此刻 net 还借着 self，交给 update 里处理。
                                self.restart_due = true;
                            }
                            _ => {}
                        }
                    }
                }
                NetEvent::Disconnected(reason) => {
                    if let Some(session) = self.session.as_mut() {
                        release_all(session, Some(net));
                    }
                    net.generation = 0;
                    net.status = None;
                    net.agent_version = None;
                    net.displays.clear();
                    self.cursor_shape = None;
                    net.detail = reason;
                }
                NetEvent::Clipboard {
                    generation,
                    format,
                    data,
                } => {
                    if net::same_session(generation, net.generation) {
                        match format {
                            proto::ClipFormat::Utf8 => {
                                if let Ok(text) = String::from_utf8(data) {
                                    if let Some(clipboard) = self.clipboard.as_mut() {
                                        if clipboard.set_text(text.clone()).is_ok() {
                                            self.last_clipboard = text;
                                            self.last_clipboard_image = None;
                                        }
                                    }
                                }
                            }
                            proto::ClipFormat::Png => match png::decode(&data) {
                                Ok((width, height, rgba)) => {
                                    let hash = fnv1a_image(width, height, &rgba);
                                    if let Some(clipboard) = self.clipboard.as_mut() {
                                        let image = arboard::ImageData {
                                            width,
                                            height,
                                            bytes: std::borrow::Cow::Borrowed(&rgba),
                                        };
                                        if clipboard.set_image(image).is_ok() {
                                            self.last_clipboard.clear();
                                            self.last_clipboard_image = Some(hash);
                                        }
                                    }
                                }
                                Err(error) => {
                                    log_line(&format!("收到图片剪贴板但解码失败：{error:#}"));
                                }
                            },
                            _ => {}
                        }
                    }
                }
                NetEvent::Displays(list) => {
                    net.displays = list;
                }
                NetEvent::Cursor(shape) => match png::decode(&shape.png) {
                    Ok((width, height, rgba)) => {
                        let image =
                            egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                        let texture = ctx.load_texture(
                            format!("cursor-{width}x{height}"),
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.cursor_shape = Some(CursorShapeView {
                            texture,
                            width: shape.width as f32,
                            height: shape.height as f32,
                            hotspot_x: shape.hotspot_x as f32,
                            hotspot_y: shape.hotspot_y as f32,
                        });
                    }
                    Err(error) => log_line(&format!("光标形状解码失败：{error:#}")),
                },
                NetEvent::Fingerprint(value) => {
                    let addr = net.host_addr.clone();
                    if let Some(host) = self.book.hosts.iter_mut().find(|host| host.addr == addr) {
                        host.fingerprint = Some(value);
                        let _ = self.book.save();
                    }
                }
                NetEvent::AuthFailed(reason) => {
                    // Mac 端设了密码才会走到这里：弹密码框重新输入。
                    let addr = net.host_addr.clone();
                    let restarted_with_password = matches!(&reason[..], r if r.contains("密码"));
                    if restarted_with_password {
                        let host_index = self
                            .book
                            .hosts
                            .iter()
                            .position(|host| host.addr == addr)
                            .unwrap_or(usize::MAX);
                        let username = self
                            .book
                            .hosts
                            .get(host_index)
                            .map(|host| host.username.clone())
                            .unwrap_or_default();
                        self.dialog = Some(Dialog::Login {
                            host: host_index,
                            addr,
                            username,
                            // 回填刚才用的密码，方便只改一个字符重试；不因为一次失败就抹掉。
                            password: self
                                .book
                                .hosts
                                .get(host_index)
                                .map(host_password)
                                .unwrap_or_default(),
                            remember: true,
                            auto_init: self
                                .book
                                .hosts
                                .get(host_index)
                                .map(|h| !h.initialized)
                                .unwrap_or(true),
                            error: Some(reason),
                        });
                    } else {
                        self.error = Some(reason);
                    }
                    drop_net = true;
                }
                NetEvent::FileListing { id, path, entries } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        // 只接受最近一次请求的响应，丢弃被新导航取代的迟到结果。
                        if browser.loading == Some(id) {
                            browser.loading = None;
                            browser.path = path;
                            browser.entries = entries;
                            browser.selected = None;
                            browser.error = None;
                        }
                    }
                }
                NetEvent::FileStarted { id } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        if let Some(transfer) = browser.transfers.iter_mut().find(|t| t.id == id) {
                            transfer.queued = false;
                        }
                    }
                }
                NetEvent::FileProgress { id, done, total } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        if let Some(transfer) = browser.transfers.iter_mut().find(|t| t.id == id) {
                            transfer.done = done;
                            transfer.total = total;
                            transfer.queued = false;
                        }
                    }
                }
                NetEvent::FileDownloaded { id, dest } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        if let Some(transfer) = browser.transfers.iter_mut().find(|t| t.id == id) {
                            transfer.done = transfer.total;
                            transfer.result = Some(Ok(format!("已保存到 {}", dest.display())));
                        }
                    }
                }
                NetEvent::FileUploaded { id } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        if let Some(transfer) = browser.transfers.iter_mut().find(|t| t.id == id) {
                            transfer.done = transfer.total;
                            transfer.result =
                                Some(Ok("已上传到 Mac 的 ~/Downloads/wmr-incoming".to_owned()));
                        }
                    }
                }
                NetEvent::FileError { id, reason } => {
                    if let Some(browser) = self.file_browser.as_mut() {
                        if browser.loading == Some(id) {
                            browser.loading = None;
                            browser.error = Some(reason);
                        } else if let Some(transfer) =
                            browser.transfers.iter_mut().find(|t| t.id == id)
                        {
                            transfer.result = Some(Err(reason));
                        }
                    }
                }
            }
        }
        if drop_net {
            self.teardown("认证失败或协议不兼容");
            return;
        }
        // 解码视频
        let mut frames = Vec::new();
        while let Ok(frame) = net.frames.try_recv() {
            frames.push(frame);
        }
        let generation = net.generation;
        if let Some(session) = self.session.as_mut() {
            let mut decoded_any = false;
            for frame in frames {
                if !net::same_session(frame.generation, generation) {
                    continue;
                }
                let capture_ts = frame.header.capture_ts_us;
                if frame.header.kind == proto::FrameKind::Still {
                    // 静帧解码放后台；队列里已有任务时只保留最新一帧。
                    let item = (frame.generation, capture_ts, frame.payload);
                    if self.still_queued {
                        self.still_latest = Some(item);
                    } else {
                        match self.still_tx.try_send(item) {
                            Ok(()) => self.still_queued = true,
                            Err(mpsc::TrySendError::Full(item)) => self.still_latest = Some(item),
                            Err(mpsc::TrySendError::Disconnected(_)) => {}
                        }
                    }
                    continue;
                }
                if capture_ts != 0 {
                    // 每帧是独立流，跨流可能乱序：比已应用画面更旧的帧直接丢弃。
                    if capture_ts < session.last_capture_ts {
                        continue;
                    }
                    session.last_capture_ts = capture_ts;
                }
                let size = (frame.header.width as usize, frame.header.height as usize);
                if size.0 == 0 || size.1 == 0 {
                    continue;
                }
                if session.decoder.size() != (0, 0) && session.decoder.size() != size {
                    let _ = session.decoder.reset();
                }
                session.stats.frames += 1;
                session.stats.bytes += frame.payload.len() as u64;
                let start = Instant::now();
                match session
                    .decoder
                    .decode(&frame.payload, frame.header.keyframe)
                {
                    Ok(true) => {
                        session.stats.decode_us += start.elapsed().as_micros() as u64;
                        decoded_any = true;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        session.errors += 1;
                        session.request_keyframe_at = Some(Instant::now());
                    }
                }
            }
            // 应用后台解码完的无损静帧（期间若有更新的实时帧到达则丢弃）。
            while let Ok((frame_generation, capture_ts, width, height, rgba, png_bytes)) =
                self.still_rx.try_recv()
            {
                self.still_queued = false;
                if let Some(latest) = self.still_latest.take() {
                    match self.still_tx.try_send(latest) {
                        Ok(()) => self.still_queued = true,
                        Err(mpsc::TrySendError::Full(latest)) => self.still_latest = Some(latest),
                        Err(mpsc::TrySendError::Disconnected(_)) => {}
                    }
                }
                if !net::same_session(frame_generation, generation) || width == 0 || height == 0 {
                    continue;
                }
                if capture_ts != 0 && capture_ts < session.last_capture_ts {
                    continue;
                }
                if capture_ts != 0 {
                    session.last_capture_ts = capture_ts;
                }
                session.decoder.set_still_rgba(width, height, &rgba);
                decoded_any = true;
                if session
                    .last_still_log
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
                {
                    session.last_still_log = Some(Instant::now());
                    log_line(&format!(
                        "无损静帧：{width}x{height}（{} KB）",
                        png_bytes / 1024
                    ));
                }
            }
            if decoded_any {
                upload_texture(ctx, session);
            }
            if session.stats.window.elapsed() >= Duration::from_secs(1) {
                let seconds = session.stats.window.elapsed().as_secs_f32();
                session.stats.fps = session.stats.frames as f32 / seconds;
                session.stats.mbps = session.stats.bytes as f32 * 8.0 / seconds / 1_000_000.0;
                session.stats.decode_ms =
                    session.stats.decode_us as f32 / 1000.0 / session.stats.frames.max(1) as f32;
                session.stats.frames = 0;
                session.stats.bytes = 0;
                session.stats.decode_us = 0;
                session.stats.window = Instant::now();
            }
        }
    }

    fn sync_clipboard(&mut self) {
        if self.last_clipboard_poll.elapsed() < Duration::from_millis(400) {
            return;
        }
        self.last_clipboard_poll = Instant::now();
        let Some(net) = self.net.as_ref() else {
            return;
        };
        if !net.state.ready(net.generation) {
            return;
        }
        let Some(clipboard) = self.clipboard.as_mut() else {
            return;
        };
        // 文本优先；没有文本时再看图片（Windows 剪贴板同一时刻通常只有一种）。
        if let Ok(text) = clipboard.get_text() {
            if !text.is_empty() && text != self.last_clipboard && text.len() < 1_000_000 {
                self.last_clipboard = text.clone();
                self.last_clipboard_image = None;
                net.send_message(Message::Clipboard(proto::ClipboardData {
                    format: proto::ClipFormat::Utf8,
                    data: text.into_bytes(),
                }));
            }
            return;
        }
        if let Ok(image) = clipboard.get_image() {
            let hash = fnv1a_image(image.width, image.height, &image.bytes);
            if self.last_clipboard_image != Some(hash) {
                match png::encode_rgba(image.width, image.height, &image.bytes) {
                    Ok(data) if data.len() < 8_000_000 => {
                        self.last_clipboard_image = Some(hash);
                        self.last_clipboard.clear();
                        net.send_message(Message::Clipboard(proto::ClipboardData {
                            format: proto::ClipFormat::Png,
                            data,
                        }));
                    }
                    Ok(_) => {}
                    Err(error) => log_line(&format!("图片剪贴板编码失败：{error:#}")),
                }
            }
        }
    }

    /// 窗口尺寸变化去抖 600ms 后，把期望分辨率发给 Mac 端（只对虚拟屏生效）。
    fn maybe_resize_remote(&mut self, ctx: &egui::Context) {
        if !self.resize_by_window {
            return;
        }
        let Some(net) = self.net.as_ref() else {
            return;
        };
        if net.generation == 0 {
            return;
        }
        let desired = desired_remote_size(ctx);
        if self.remote_size_sent == Some(desired) {
            self.remote_size_pending = None;
            return;
        }
        match self.remote_size_pending {
            Some((size, at)) if size == desired => {
                if at.elapsed() >= Duration::from_millis(600) {
                    net.send_message(Message::ResizeVirtualDisplay {
                        width: desired.0,
                        height: desired.1,
                    });
                    self.remote_size_sent = Some(desired);
                    self.remote_size_pending = None;
                    log_line(&format!("请求虚拟屏分辨率：{}x{}", desired.0, desired.1));
                }
            }
            _ => self.remote_size_pending = Some((desired, Instant::now())),
        }
    }

    fn start_host(&mut self, index: usize) {
        let Some(host) = self.book.hosts.get(index).cloned() else {
            return;
        };
        let fingerprint = host
            .fingerprint
            .as_deref()
            .and_then(|hex| Fingerprint::parse_hex(hex).ok());
        if fingerprint.is_none() && host.fingerprint.is_some() {
            self.error = Some("保存的服务器指纹格式无效，请编辑该机器后重试".to_owned());
            return;
        }
        self.pending_display = 0;
        let password = host_password(&host);
        let has_password = !password.is_empty();
        if has_password && !host.username.is_empty() {
            // 记住了凭据就不再问，但"从没成功连上过"的新机器要先初始化：
            // 否则会直接握手超时（那台 Mac 上根本没有 agent 在监听）。
            let first_time = !host.initialized;
            if first_time {
                self.begin(
                    host.addr.clone(),
                    host.username.clone(),
                    password.clone(),
                    fingerprint,
                    index,
                    true,
                );
                return;
            }
            self.connect(
                host.addr.clone(),
                host.username.clone(),
                password.clone(),
                fingerprint,
                false,
            );
        } else {
            self.dialog = Some(Dialog::Login {
                host: index,
                addr: host.addr.clone(),
                username: host.username.clone(),
                password: String::new(),
                remember: true,
                auto_init: !host.initialized,
                error: None,
            });
        }
    }

    fn book_ui(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let _ = frame;
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::NONE
                    .fill(CARD_BG)
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    // 窗口标题已经是 WinMacRemote，这里不再重复品牌名，改成说明这块是做什么的。
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("快速连接")
                                .size(15.0)
                                .strong()
                                .color(TEXT_MAIN),
                        );
                        ui.label(
                            egui::RichText::new("端口默认 40443，回车连接")
                                .size(11.5)
                                .color(TEXT_WEAK),
                        );
                    });
                    ui.add_space(16.0);
                    // 输入框与主按钮成组：宽度固定，不再随窗口拉伸。
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.addr_input)
                            .hint_text("Mac 机器 IP，如 192.168.1.10")
                            .background_color(FIELD_BG)
                            .text_color(TEXT_MAIN)
                            .desired_width(320.0)
                            .margin(egui::Margin::symmetric(10, 8)),
                    );
                    if self.focus_addr {
                        response.request_focus();
                        self.focus_addr = false;
                    }
                    // 回车：聚焦时或刚失焦的那一帧都算（不同 egui 版本失焦的时机不一致）。
                    self.addr_focused = response.has_focus() || response.lost_focus();
                    let enter = self.addr_focused && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.add_space(8.0);
                    let has_addr = !self.addr_input.trim().is_empty();
                    // 没填地址时按钮是灰的，点了也不会报错刷屏。
                    let connect_button = egui::Button::new(
                        egui::RichText::new("连接").size(14.0).color(if has_addr {
                            egui::Color32::WHITE
                        } else {
                            TEXT_WEAK
                        }),
                    )
                    .fill(if has_addr { ACCENT } else { FIELD_BG })
                    .corner_radius(8)
                    .min_size(egui::vec2(76.0, 34.0));
                    let clicked = ui.add(connect_button).clicked();
                    if (has_addr && clicked) || (enter && has_addr) {
                        // 先规范化再匹配地址簿：省略端口也能直接命中已保存的设备。
                        match hosts::normalize_address(&self.addr_input) {
                            Err(reason) => self.error = Some(reason),
                            Ok(addr) => {
                                self.error = None;
                                if let Some(index) =
                                    self.book.hosts.iter().position(|h| h.addr == addr)
                                {
                                    self.start_host(index);
                                } else {
                                    self.dialog = Some(Dialog::Login {
                                        host: usize::MAX,
                                        addr,
                                        username: String::new(),
                                        password: String::new(),
                                        remember: true,
                                        auto_init: true,
                                        error: None,
                                    });
                                }
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(toolbar_button("本机指纹")).clicked() {
                            self.show_fingerprint = true;
                        }
                        ui.add_space(8.0);
                        if ui.add(toolbar_button("+ 添加")).clicked() {
                            self.dialog = Some(Dialog::Edit {
                                index: None,
                                name: String::new(),
                                addr: self.addr_input.trim().to_owned(),
                                username: String::new(),
                                password: String::new(),
                                remember: true,
                            });
                        }
                    });
                });
                if let Some(error) = &self.error {
                    ui.colored_label(egui::Color32::from_rgb(200, 60, 60), error);
                    if error.contains("握手") || error.contains("连接失败") {
                        ui.horizontal(|ui| {
                            ui.weak("如果是新电脑第一次连这台 Mac，需要在 Mac 上授权本机指纹：");
                            if ui.add(secondary_button("查看本机指纹")).clicked() {
                                self.show_fingerprint = true;
                            }
                        });
                    }
                }
            });

        egui::SidePanel::left("hosts")
            .resizable(true)
            .default_width(268.0)
            .frame(
                egui::Frame::NONE
                    .fill(CARD_BG)
                    .inner_margin(egui::Margin::symmetric(12, 12)),
            )
            .show(ctx, |ui| {
                // 底部常显客户端版本：不发连接也能核对；其余内容在它上方。
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "客户端 v{} · 协议 v{}",
                            env!("CARGO_PKG_VERSION"),
                            proto::PROTOCOL_VERSION
                        ))
                        .size(11.5)
                        .color(TEXT_WEAK),
                    );
                    ui.add_space(2.0);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("设备").size(12.5).color(TEXT_WEAK));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(self.book.hosts.len().to_string())
                                            .size(12.0)
                                            .color(TEXT_WEAK),
                                    );
                                },
                            );
                        });
                        ui.add_space(6.0);
                        // 设备多了以后靠搜索定位；输入即过滤，不需要按钮。
                        let search_response = ui.add(
                            egui::TextEdit::singleline(&mut self.search)
                                .hint_text("搜索名称或地址")
                                .background_color(FIELD_BG)
                                .text_color(TEXT_MAIN)
                                .desired_width(f32::INFINITY)
                                .margin(egui::Margin::symmetric(9, 7)),
                        );
                        // Ctrl+F 聚焦搜索框；Esc 清空并退出输入。
                        if self.focus_search {
                            search_response.request_focus();
                            self.focus_search = false;
                        }
                        let search_focused = search_response.has_focus();
                        if search_focused && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.search.clear();
                            search_response.surrender_focus();
                        }

                        // 先算出可见项，键盘上下键只在可见项之间移动。
                        let keyword = self.search.trim().to_lowercase();
                        let visible: Vec<usize> = self
                            .book
                            .hosts
                            .iter()
                            .enumerate()
                            .filter(|(_, host)| {
                                keyword.is_empty()
                                    || format!(
                                        "{} {} {}",
                                        host.name.to_lowercase(),
                                        host.addr.to_lowercase(),
                                        host.username.to_lowercase()
                                    )
                                    .contains(&keyword)
                            })
                            .map(|(index, _)| index)
                            .collect();

                        // 选中项被过滤掉时必须清掉，否则回车会连到看不见的设备。
                        if self
                            .selected
                            .is_some_and(|current| !visible.contains(&current))
                        {
                            self.selected = None;
                        }

                        let mut keyboard_connect = None;
                        let (down, up, enter) = ui.input(|i| {
                            (
                                i.key_pressed(egui::Key::ArrowDown),
                                i.key_pressed(egui::Key::ArrowUp),
                                i.key_pressed(egui::Key::Enter),
                            )
                        });
                        // 搜索框里按上下键：把焦点交给列表，后续按键才由列表处理。
                        if search_focused && (down || up) {
                            search_response.surrender_focus();
                        }
                        if down || up {
                            let position = self.selected.and_then(|current| {
                                visible.iter().position(|&index| index == current)
                            });
                            let next = match (position, down) {
                                (Some(at), true) => {
                                    Some((at + 1).min(visible.len().saturating_sub(1)))
                                }
                                (Some(at), false) => Some(at.saturating_sub(1)),
                                (None, true) => Some(0),
                                (None, false) => visible.len().checked_sub(1),
                            };
                            if let Some(at) = next {
                                self.selected = visible.get(at).copied();
                            }
                        } else if enter && !search_focused && !self.addr_focused {
                            // 搜索框聚焦时不接管 Enter：中文输入法用它确认候选词；
                            // 地址框聚焦时同理——那次回车属于“连接输入的地址”。
                            if let Some(index) = self.selected {
                                keyboard_connect = Some(index);
                            }
                        }

                        ui.add_space(8.0);
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            let mut connect = keyboard_connect;
                            let mut edit = None;
                            let mut remove = None;
                            let mut matched = 0usize;
                            for index in visible.iter().copied() {
                                let Some(host) = self.book.hosts.get(index) else {
                                    continue;
                                };
                                matched += 1;
                                let selected = self.selected == Some(index);
                                let response = host_row(ui, host, selected);
                                ui.add_space(2.0);
                                if response.clicked() {
                                    self.selected = Some(index);
                                }
                                if response.double_clicked() {
                                    connect = Some(index);
                                }
                                response.context_menu(|ui| {
                                    style_menu(ui);
                                    if menu_item(ui, "连接", false).clicked() {
                                        connect = Some(index);
                                        ui.close_menu();
                                    }
                                    if menu_item(ui, "编辑", false).clicked() {
                                        edit = Some(index);
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    if menu_item(ui, "删除", true).clicked() {
                                        remove = Some(index);
                                        ui.close_menu();
                                    }
                                });
                            }
                            if let Some(index) = connect {
                                self.start_host(index);
                            }
                            if let Some(index) = edit {
                                if let Some(host) = self.book.hosts.get(index) {
                                    self.dialog = Some(Dialog::Edit {
                                        index: Some(index),
                                        name: host.name.clone(),
                                        addr: host.display_addr(),
                                        username: host.username.clone(),
                                        password: host_password(host),
                                        remember: host.remember_password,
                                    });
                                }
                            }
                            if let Some(index) = remove {
                                if let Some(host) = self.book.hosts.get(index) {
                                    let _ = secrets::delete(&host.addr);
                                }
                                self.book.remove(index);
                                let _ = self.book.save();
                                self.selected = None;
                            }
                            if self.book.hosts.is_empty() {
                                ui.add_space(12.0);
                                ui.weak("还没有设备。点上方「+ 添加」，或直接输入地址连接。");
                            } else if matched == 0 {
                                ui.add_space(12.0);
                                ui.weak("没有匹配的设备。");
                            }
                        });
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(PAGE_BG))
            .show(ctx, |ui| {
                paint_dot_grid(ui);
                let mut connect_selected = false;
                let avail_h = ui.available_height();
                if let Some(host) = self.selected.and_then(|index| self.book.hosts.get(index)) {
                    // 详情卡 + 小贴士整体垂直居中，不留大片空白在下面。
                    let top = ((avail_h - 370.0) * 0.5).max(28.0);
                    ui.vertical_centered(|ui| {
                        ui.add_space(top);
                        egui::Frame::NONE
                            .fill(CARD_BG)
                            .corner_radius(12)
                            .stroke(egui::Stroke::new(1.0_f32, BORDER))
                            .inner_margin(egui::Margin::same(22))
                            .show(ui, |ui| {
                                ui.set_width(380.0);
                                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                    ui.label(
                                        egui::RichText::new(host.label())
                                            .size(17.0)
                                            .strong()
                                            .color(TEXT_MAIN),
                                    );
                                    ui.add_space(12.0);
                                    detail_line(ui, "地址", &host.display_addr());
                                    detail_line(
                                        ui,
                                        "用户名",
                                        if host.username.trim().is_empty() {
                                            "—"
                                        } else {
                                            host.username.trim()
                                        },
                                    );
                                    detail_line(
                                        ui,
                                        "状态",
                                        if host.initialized {
                                            "已初始化"
                                        } else {
                                            "首次连接前会用 SSH 初始化"
                                        },
                                    );
                                    ui.add_space(16.0);
                                    let row_w = ui.available_width();
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(row_w, 32.0),
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.add(primary_button("连接")).clicked() {
                                                connect_selected = true;
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(18.0);
                        egui::Frame::NONE
                            .fill(CARD_BG)
                            .corner_radius(12)
                            .stroke(egui::Stroke::new(1.0_f32, BORDER))
                            .inner_margin(egui::Margin::same(22))
                            .show(ui, |ui| {
                                ui.set_width(380.0);
                                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                    ui.label(
                                        egui::RichText::new("小贴士").size(12.0).color(TEXT_WEAK),
                                    );
                                    ui.add_space(10.0);
                                    tip_row(ui, "Ctrl+Alt+Q", "退出远程会话");
                                    tip_row(ui, "Ctrl+Alt+S", "显示 / 隐藏统计");
                                    tip_row(
                                        ui,
                                        "",
                                        "顶栏「文件」可传文件，也可以把文件直接拖进远程画面。",
                                    );
                                });
                            });
                    });
                    if connect_selected {
                        if let Some(index) = self.selected {
                            self.start_host(index);
                        }
                    }
                } else {
                    ui.vertical_centered(|ui| {
                        ui.add_space(((avail_h - 190.0) * 0.5).max(40.0));
                        ui.label(
                            egui::RichText::new("选择一台 Mac")
                                .size(17.0)
                                .strong()
                                .color(TEXT_MAIN),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("从左侧选一台设备，或在上方输入地址后回车连接。")
                                .size(13.0)
                                .color(TEXT_WEAK),
                        );
                        ui.add_space(30.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(430.0, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.label(
                                    egui::RichText::new("连接前确认")
                                        .size(12.0)
                                        .color(TEXT_WEAK),
                                );
                                ui.add_space(8.0);
                                note_line(ui, "Mac 已开机，和这台电脑在同一网络");
                                note_line(ui, "Mac 已开启「系统设置 → 通用 → 共享 → 远程登录」");
                                note_line(
                                    ui,
                                    "首次连接时，在 Mac 上允许「屏幕录制」与「辅助功能」",
                                );
                            },
                        );
                    });
                }
            });
    }

    fn session_ui(&mut self, ctx: &egui::Context) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let connected = net.generation != 0;
        let status = net.status;
        let detail = net.detail.clone();
        let addr = net.host_addr.clone();
        let agent_version = net.agent_version.clone();
        let displays = net.displays.clone();
        let restarting = self.restart_rx.is_some();
        let has_bundle = self.agent_bundle().is_some();
        let mut reinit = false;
        let mut diagnose = false;
        let mut quality_changed = false;
        let mut choose_display: Option<u8> = None;

        egui::TopBottomPanel::top("session_top")
            .frame(
                egui::Frame::NONE
                    .fill(CARD_BG)
                    .inner_margin(egui::Margin::symmetric(14, 7)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.horizontal(|ui| {
                    if ui.add(toolbar_button("断开")).clicked() {
                        log_line("点击：断开");
                        self.teardown("用户点击断开");
                        return;
                    }
                    ui.label(
                        egui::RichText::new(hosts::display_address(&addr))
                            .size(13.5)
                            .strong()
                            .color(TEXT_MAIN),
                    );
                    let text = if connected {
                        status.map(StatusReport::describe).unwrap_or("已连接")
                    } else {
                        &detail
                    };
                    status_pill(ui, text, connected && status == Some(StatusReport::Ok));
                    if connected {
                        let client = env!("CARGO_PKG_VERSION");
                        if let Some(agent) = agent_version.as_deref() {
                            if agent_version_mismatch(client, Some(agent)) {
                                let response = version_notice(ui, &format!("Mac 端 v{agent}"))
                                    .on_hover_text(format!(
                                        "Mac 端 v{agent} 与本机客户端 v{client} 不一致，建议在「更多 → 更新 Mac 端」更新"
                                    ));
                                if response.clicked() && has_bundle {
                                    self.confirm_update = true;
                                }
                            }
                        }
                    }
                    if restarting {
                        ui.label(
                            egui::RichText::new("正在重启 Mac 服务…")
                                .size(12.0)
                                .color(TEXT_WEAK),
                        );
                    }
                    if let Some(session) = self.session.as_ref() {
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "{:.0} fps · {:.1} Mbps · {:.1} ms",
                                session.stats.fps, session.stats.mbps, session.stats.decode_ms
                            ))
                            .size(12.0)
                            .color(TEXT_WEAK),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if connected {
                            let file_btn_label = if self.file_browser.is_some() {
                                "关闭文件"
                            } else {
                                "文件"
                            };
                            if ui.add(toolbar_button(file_btn_label)).clicked() {
                                if self.file_browser.is_some() {
                                    self.file_browser = None;
                                } else {
                                    let mut browser = FileBrowser::new();
                                    // 打开时立即列出 home 根目录
                                    if let Some(net) = &self.net {
                                        let id = browser.alloc_id();
                                        browser.loading = Some(id);
                                        let _ = net.file_ops.send(net::FileOp::List {
                                            id,
                                            path: "/".to_owned(),
                                        });
                                    }
                                    self.file_browser = Some(browser);
                                }
                            }

                            // 显示设置收进一个菜单：以后加画质档位/显示模式只加菜单项，顶栏不再变长。
                            let mode = if self.actual_pixels {
                                "实际像素"
                            } else {
                                "适应窗口"
                            };
                            egui::menu::menu_custom_button(
                                ui,
                                dropdown_button(&format!("显示：{mode}")),
                                |ui| {
                                    style_wide_menu(ui, DISPLAY_MENU_WIDTH);
                                    let w = DISPLAY_MENU_WIDTH;
                                    if displays.len() > 1 {
                                        menu_caption(ui, "显示器");
                                        for display in &displays {
                                            let label = if display.main {
                                                format!("主屏 {}×{}", display.width, display.height)
                                            } else {
                                                format!(
                                                    "显示器 {} · {}×{}",
                                                    display.index + 1,
                                                    display.width,
                                                    display.height
                                                )
                                            };
                                            let checked = display.index == self.selected_display;
                                            if menu_check_item(ui, w, &label, "", checked).clicked()
                                            {
                                                choose_display = Some(display.index);
                                                ui.close_menu();
                                            }
                                        }
                                        ui.add_space(2.0);
                                        ui.separator();
                                    }
                                    menu_caption(ui, "显示模式");
                                    if menu_check_item(
                                        ui,
                                        w,
                                        "适应窗口",
                                        "等比缩放",
                                        !self.actual_pixels,
                                    )
                                    .clicked()
                                    {
                                        self.actual_pixels = false;
                                        ui.close_menu();
                                    }
                                    if menu_check_item(
                                        ui,
                                        w,
                                        "实际像素",
                                        "1:1 · 可滚动",
                                        self.actual_pixels,
                                    )
                                    .clicked()
                                    {
                                        self.actual_pixels = true;
                                        ui.close_menu();
                                    }
                                    ui.add_space(2.0);
                                    ui.separator();
                                    menu_caption(ui, "画质");
                                    for (i, (name, kbps)) in QUALITY_TIERS.iter().enumerate() {
                                        let hint = format!("{} Mbps", kbps / 1000);
                                        let current = self.quality % QUALITY_TIERS.len() == i;
                                        if menu_check_item(ui, w, name, &hint, current).clicked() {
                                            if !current {
                                                self.quality = i;
                                                self.bitrate = *kbps;
                                                quality_changed = true;
                                            }
                                            ui.close_menu();
                                        }
                                    }
                                    ui.add_space(2.0);
                                },
                            );
                        }

                        // 「更多」：低频操作（诊断、更新 Mac 端、初始化这台 Mac）+ 本机选项（滚轮方向）。
                        egui::menu::menu_custom_button(ui, dropdown_button("更多"), |ui| {
                            style_wide_menu(ui, COMMAND_MENU_WIDTH);
                            let w = COMMAND_MENU_WIDTH;
                            let client = env!("CARGO_PKG_VERSION");
                            let info = match (connected, agent_version.as_deref()) {
                                (true, Some(agent)) => {
                                    format!("客户端 v{client} · Mac 端 v{agent}")
                                }
                                _ => format!("客户端 v{client}"),
                            };
                            menu_caption(ui, &info);
                            if menu_check_item(ui, w, "诊断", "", false).clicked() {
                                log_line("点击：诊断");
                                diagnose = true;
                                ui.close_menu();
                            }
                            if connected
                                && has_bundle
                                && menu_check_item(ui, w, "更新 Mac 端", "", false).clicked()
                            {
                                self.confirm_update = true;
                                ui.close_menu();
                            }
                            if !connected
                                && menu_check_item(ui, w, "初始化这台 Mac", "", false).clicked()
                            {
                                log_line("点击：初始化");
                                reinit = true;
                                ui.close_menu();
                            }
                            ui.add_space(2.0);
                            ui.separator();
                            menu_caption(ui, "滚轮方向");
                            if menu_check_item(ui, w, "Mac 风格（自然）", "", !self.wheel_windows)
                                .clicked()
                            {
                                if self.wheel_windows {
                                    self.wheel_windows = false;
                                    if let Err(error) = (hosts::Settings {
                                        wheel_windows: false,
                                    })
                                    .save()
                                    {
                                        log_line(&format!("保存滚轮设置失败：{error}"));
                                    }
                                }
                                ui.close_menu();
                            }
                            if menu_check_item(
                                ui,
                                w,
                                "Windows 风格（传统）",
                                "",
                                self.wheel_windows,
                            )
                            .clicked()
                            {
                                if !self.wheel_windows {
                                    self.wheel_windows = true;
                                    if let Err(error) = (hosts::Settings {
                                        wheel_windows: true,
                                    })
                                    .save()
                                    {
                                        log_line(&format!("保存滚轮设置失败：{error}"));
                                    }
                                }
                                ui.close_menu();
                            }
                            ui.add_space(2.0);
                        });

                        let details = if self.show_stats {
                            "隐藏详情"
                        } else {
                            "详细信息"
                        };
                        if ui.add(toolbar_button(details)).clicked() {
                            self.show_stats = !self.show_stats;
                        }
                    });
                });
            });

        if let Some(index) = choose_display {
            self.selected_display = index;
            if let Some(net) = self.net.as_ref() {
                net.state
                    .display
                    .store(index, std::sync::atomic::Ordering::Release);
                net.send_message(Message::SelectDisplay(index));
            }
            log_line(&format!("切换显示器：{index}"));
        }

        if quality_changed {
            if let Some(net) = self.net.as_ref() {
                net.send_message(Message::SetQuality(proto::QualitySettings {
                    mode: proto::QualityMode::Text,
                    max_fps: 30,
                    max_bitrate_kbps: self.bitrate,
                }));
                let tier = QUALITY_TIERS[self.quality % QUALITY_TIERS.len()];
                log_line(&format!("画质切换：{}（{} kbps）", tier.0, self.bitrate));
            }
        }

        // 面板先占右侧：中央面板随后只会拿到剩余区域，画面矩形与面板不再重叠。
        self.file_browser_window(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                let panel_rect = ui.max_rect();
                let mut image_rect = panel_rect;
                let mut video_size = (0usize, 0usize);
                if let Some(session) = self.session.as_mut() {
                    let (w, h) = session.decoder.size();
                    video_size = (w, h);
                    if w > 0 && h > 0 {
                        if self.actual_pixels {
                            // 1:1 实际像素：最近邻、不缩放，放进可滚动区域。
                            session.use_nearest = true;
                            let avail = ui.available_size();
                            // 实际像素下滚轮发给 Mac（滚应用内容），不能再让 ScrollArea 跟着滚视图，
                            // 否则滚应用时整个画面/后面的桌面也在动。视图用滚动条拖动来滚。
                            ui.ctx().input_mut(|i| {
                                i.smooth_scroll_delta = egui::Vec2::ZERO;
                            });
                            egui::ScrollArea::both()
                                .id_salt("actual_pixels")
                                // 拖动画面（拖 Mac 窗口标题栏等）时不能把视图一起拖走。
                                .drag_to_scroll(false)
                                .auto_shrink([false, false])
                                .max_width(avail.x)
                                .max_height(avail.y)
                                .show(ui, |ui| {
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(w as f32, h as f32),
                                        egui::Sense::hover(),
                                    );
                                    image_rect = rect;
                                    if let Some(texture) = &session.texture {
                                        ui.painter().image(
                                            texture.id(),
                                            rect,
                                            uv,
                                            egui::Color32::WHITE,
                                        );
                                    }
                                });
                        } else {
                            let size = ui.available_size();
                            let (rect, _) =
                                ui.allocate_exact_size(size, egui::Sense::click_and_drag());
                            let scale = (rect.width() / w as f32).min(rect.height() / h as f32);
                            // 放大或 1:1 用最近邻（像素锐利），缩小用线性（不闪烁）。
                            session.use_nearest = scale >= 0.999;
                            let image_size = egui::vec2(w as f32 * scale, h as f32 * scale);
                            image_rect = egui::Rect::from_center_size(rect.center(), image_size);
                            if let Some(texture) = &session.texture {
                                ui.painter().image(
                                    texture.id(),
                                    image_rect,
                                    uv,
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                    }
                    if let Some(stats) = self.show_stats.then(|| {
                        stats_lines(
                            session,
                            &detail,
                            status,
                            (self.audio_chunks, self.audio_peak),
                            agent_version.as_deref(),
                        )
                    }) {
                        // 放在左下角：右上角是 Mac 菜单栏图标区，不能遮挡。
                        let position = egui::pos2(
                            image_rect.left() + 10.0,
                            image_rect.bottom() - 10.0 - 128.0,
                        );
                        let mut close = false;
                        egui::Area::new(egui::Id::new("stats"))
                            .fixed_pos(position)
                            .order(egui::Order::Foreground)
                            .show(ui.ctx(), |ui| {
                                egui::Frame::popup(ui.style())
                                    .fill(egui::Color32::from_rgba_unmultiplied(18, 20, 26, 225))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new("连接详情")
                                                    .size(12.0)
                                                    .color(egui::Color32::from_rgb(170, 178, 190)),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if close_cross(ui, 18.0) {
                                                        close = true;
                                                    }
                                                },
                                            );
                                        });
                                        for line in stats {
                                            ui.monospace(line);
                                        }
                                    });
                            });
                        if close {
                            self.show_stats = false;
                        }
                    }
                }
                // 远端光标形状：指针在画面内（且不在文件面板上）时隐藏系统光标，按本地指针位置画 Mac 的光标。
                if let (Some(shape), Some(pos)) = (self.cursor_shape.as_ref(), ui.ctx().pointer_hover_pos())
                {
                    let visible = image_rect.intersect(panel_rect);
                    let over_panel = self.file_panel_rect.is_some_and(|panel| panel.contains(pos));
                    if video_size.0 > 0 && visible.contains(pos) && !over_panel {
                        let scale = image_rect.width() / video_size.0 as f32;
                        let size = egui::vec2(shape.width * scale, shape.height * scale);
                        let origin =
                            pos - egui::vec2(shape.hotspot_x * scale, shape.hotspot_y * scale);
                        let cursor_rect = egui::Rect::from_min_size(origin, size);
                        // 画在最高层：菜单/弹窗盖住画面时指针也不会消失。
                        ui.ctx()
                            .layer_painter(egui::LayerId::new(
                                egui::Order::Debug,
                                egui::Id::new("remote-cursor"),
                            ))
                            .with_clip_rect(visible)
                            .image(
                                shape.texture.id(),
                                cursor_rect,
                                uv,
                                egui::Color32::WHITE,
                            );
                        ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                    }
                }
                if !connected {
                    // 连接建立前：画一张居中的状态卡片，而不是整屏黑底上的一行字。
                    let card =
                        egui::Rect::from_center_size(panel_rect.center(), egui::vec2(380.0, 150.0));
                    let painter = ui.painter();
                    painter.rect_filled(
                        card,
                        egui::CornerRadius::same(16),
                        egui::Color32::from_rgb(28, 32, 40),
                    );
                    painter.text(
                        card.center() + egui::vec2(0.0, -26.0),
                        egui::Align2::CENTER_CENTER,
                        &detail,
                        egui::FontId::proportional(17.0),
                        egui::Color32::from_rgb(235, 238, 244),
                    );
                    let hint = if detail.contains("握手超时") {
                        "这台 Mac 上可能还没运行 Mac 端服务。可在顶栏「更多 → 初始化这台 Mac」用 SSH 部署。"
                    } else {
                        "失败后会自动重试；也可以点左上角「断开」返回"
                    };
                    painter.text(
                        card.center() + egui::vec2(0.0, 6.0),
                        egui::Align2::CENTER_CENTER,
                        hint,
                        egui::FontId::proportional(12.5),
                        egui::Color32::from_rgb(140, 148, 162),
                    );
                    // 简单的转圈提示：用时间驱动一段弧线，表示仍在工作。
                    let t = ui.input(|i| i.time) as f32;
                    let center = card.center() + egui::vec2(0.0, 44.0);
                    for k in 0..8 {
                        let a = t * 5.0 + k as f32 * std::f32::consts::TAU / 8.0;
                        let alpha = 40 + (k * 26) as u8;
                        painter.circle_filled(
                            center + egui::vec2(a.cos(), a.sin()) * 10.0,
                            2.2,
                            egui::Color32::from_rgba_unmultiplied(120, 160, 255, alpha),
                        );
                    }
                }
                if connected {
                    self.handle_remote_input(ctx, image_rect);
                }
            });

        // 未连接时也允许用快捷键退出
        if !connected {
            let quit =
                ctx.input(|i| i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::Q));
            if quit {
                self.teardown("Ctrl+Alt+Q");
            }
        }
        if diagnose {
            let host = self
                .book
                .hosts
                .iter()
                .position(|host| host.addr == addr)
                .unwrap_or(usize::MAX);
            let (username, password) = match self.book.hosts.get(host) {
                Some(host) => (
                    host.username.clone(),
                    host.password.clone().unwrap_or_default(),
                ),
                None => (String::new(), String::new()),
            };
            if username.is_empty() || password.is_empty() {
                log_line("诊断：缺少凭据，未执行");
                self.error = Some("诊断需要该设备的用户名和密码，请先在登录框里填写".to_owned());
            } else {
                let (line_tx, line_rx) = mpsc::channel();
                let (result_tx, result_rx) = mpsc::channel();
                log_line("诊断：已启动 SSH 采集");
                provision::spawn_diagnose(addr.clone(), username, password, line_tx, result_tx);
                self.provision = Some(Provision {
                    kind: ProvisionKind::Diagnose,
                    lines: line_rx,
                    result: result_rx,
                    log: vec!["[diag] 通过 SSH 收集状态…".to_owned()],
                    host_index: host,
                    addr: addr.clone(),
                    username: String::new(),
                    password: String::new(),
                    fingerprint: None,
                    finished: None,
                    announced: false,
                });
            }
        }
        if reinit {
            let host = self
                .book
                .hosts
                .iter()
                .position(|host| host.addr == addr)
                .unwrap_or(usize::MAX);
            let (username, password, fingerprint) = match self.book.hosts.get(host) {
                Some(host) => (
                    host.username.clone(),
                    host.password.clone().unwrap_or_default(),
                    host.fingerprint
                        .as_deref()
                        .and_then(|hex| Fingerprint::parse_hex(hex).ok()),
                ),
                None => (String::new(), String::new(), None),
            };
            if username.is_empty() || password.is_empty() {
                self.error = Some("这台设备还没有保存用户名和密码，先在登录框里填写".to_owned());
                if host != usize::MAX {
                    self.dialog = Some(Dialog::Login {
                        host,
                        addr: addr.clone(),
                        username,
                        password: String::new(),
                        remember: true,
                        auto_init: true,
                        error: None,
                    });
                }
            } else {
                self.teardown("重新初始化");
                self.begin(addr.clone(), username, password, fingerprint, host, true);
            }
        }
    }

    /// 文件浏览器面板：右侧浮动，连接建立后可见。
    ///
    /// 路径以 `/` 开头，表示 Mac home 下的相对位置（`/` = home 根，`/Documents` = ~/Documents）。
    fn file_browser_window(&mut self, ctx: &egui::Context) {
        let open = self.file_browser.is_some();
        let mut close = false;
        let response = egui::SidePanel::right("file_browser")
            .resizable(true)
            .min_width(300.0)
            .default_width(360.0)
            .frame(
                egui::Frame::NONE
                    .fill(IOS_BG)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show_animated(ctx, open, |ui| {
                close = self.file_browser_ui(ui);
            });
        // 面板在中央面板之后绘制，是盖在画面上的；记下它的矩形供输入映射排除。
        self.file_panel_rect = if open {
            response.map(|inner| inner.response.rect)
        } else {
            None
        };
        if close {
            self.file_browser = None;
        }
    }

    fn file_browser_ui(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(browser) = self.file_browser.as_mut() else {
            return false;
        };
        let mut close_panel = false;
        let mut upload_files = false;
        let mut upload_folder = false;
        let mut download_file = false;
        let mut download_folder = false;
        let current_path = browser.path.clone();
        let is_root = current_path == "/";
        let loading = browser.loading.is_some();

        // ── 导航栏：返回 ‹ ｜ 标题 + 路径 ｜ 刷新、关闭 ────────────────────
        let title = if is_root {
            "个人主目录".to_owned()
        } else {
            current_path
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned()
        };
        let caption = if loading {
            format!("~{current_path} · 读取中…")
        } else {
            format!("~{current_path} · {} 项", browser.entries.len())
        };
        let mut go_parent = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            let back = ui
                .add_enabled(
                    !is_root && !loading,
                    egui::Button::new(egui::RichText::new("‹").size(26.0).color(IOS_BLUE))
                        .frame(false)
                        .min_size(egui::vec2(22.0, 34.0)),
                )
                .on_hover_text("上一级");
            go_parent = back.clicked();
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(&title)
                        .size(17.0)
                        .strong()
                        .color(IOS_LABEL),
                );
                ui.label(
                    egui::RichText::new(&caption)
                        .size(11.5)
                        .color(IOS_SECONDARY),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = ui
                    .add(
                        egui::Button::new(egui::RichText::new("×").size(15.0).color(IOS_SECONDARY))
                            .fill(IOS_FILL)
                            .corner_radius(13)
                            .min_size(egui::vec2(26.0, 26.0)),
                    )
                    .on_hover_text("关闭文件面板");
                if close.clicked() {
                    close_panel = true;
                }
                let reload = ui
                    .add_enabled(
                        !loading,
                        egui::Button::new(egui::RichText::new("⟳").size(16.0).color(IOS_BLUE))
                            .frame(false)
                            .min_size(egui::vec2(28.0, 28.0)),
                    )
                    .on_hover_text("刷新");
                refresh = reload.clicked();
            });
        });
        if go_parent || refresh {
            let path = if go_parent {
                FileBrowser::parent_of(&current_path)
            } else {
                current_path.clone()
            };
            let id = browser.alloc_id();
            browser.loading = Some(id);
            browser.error = None;
            if let Some(net) = &self.net {
                let _ = net.file_ops.send(net::FileOp::List { id, path });
            }
        }
        ui.add_space(8.0);

        // ── 按路径下载：搜索框样式的输入 ───────────────────────────────────
        let mut manual_download: Option<String> = None;
        egui::Frame::NONE
            .fill(IOS_FILL)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 52.0).max(60.0);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut browser.path_input)
                            .desired_width(width)
                            .frame(false)
                            .hint_text("Mac 路径，如 ~/Documents/a.pdf"),
                    );
                    browser.path_input_focused = response.has_focus();
                    let enter = (response.has_focus() || response.lost_focus())
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let has_text = !browser.path_input.trim().is_empty();
                    let go = ui
                        .add_enabled(
                            has_text,
                            egui::Button::new(
                                egui::RichText::new("下载").size(14.5).color(IOS_BLUE),
                            )
                            .frame(false),
                        )
                        .on_hover_text("按输入的路径下载");
                    if (go.clicked() || enter) && has_text {
                        manual_download = Some(browser.path_input.trim().to_owned());
                    }
                });
            });
        if let Some(error) = &browser.error.clone() {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(error).size(12.5).color(IOS_RED));
        }
        ui.add_space(8.0);

        // ── 文件列表：白色圆角卡片 ─────────────────────────────────────────
        let entries = browser.entries.clone();
        let mut nav_into: Option<String> = None;
        let mut download_path: Option<String> = None;
        egui::Frame::NONE
            .fill(IOS_CARD)
            .corner_radius(12)
            .inner_margin(egui::Margin::same(0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt("file_list")
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - 190.0).max(120.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (index, entry) in entries.iter().enumerate() {
                            let selected = browser.selected == Some(index);
                            let first = index == 0;
                            let last = index + 1 == entries.len();
                            let resp = file_row(
                                ui,
                                &entry.name,
                                entry.is_dir,
                                entry.size,
                                selected,
                                first,
                                last,
                            );
                            if resp.clicked() {
                                browser.selected = Some(index);
                            }
                            if resp.double_clicked() {
                                if entry.is_dir {
                                    nav_into = Some(FileBrowser::join(&current_path, &entry.name));
                                } else {
                                    download_path =
                                        Some(FileBrowser::join(&current_path, &entry.name));
                                }
                                browser.selected = None;
                            }
                        }
                        if entries.is_empty()
                            && browser.loading.is_none()
                            && browser.error.is_none()
                        {
                            ui.add_space(18.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("空文件夹")
                                        .size(13.0)
                                        .color(IOS_SECONDARY),
                                );
                            });
                            ui.add_space(18.0);
                        }
                    });
            });

        // 目录导航
        if let Some(path) = nav_into {
            let Some(browser) = self.file_browser.as_mut() else {
                return close_panel;
            };
            let id = browser.alloc_id();
            browser.loading = Some(id);
            browser.error = None;
            browser.selected = None;
            if let Some(net) = &self.net {
                let _ = net.file_ops.send(net::FileOp::List { id, path });
            }
        }

        // 下载触发
        if let Some(mac_path) = download_path {
            self.trigger_download(mac_path);
        }
        if let Some(mac_path) = manual_download {
            self.trigger_download(mac_path);
        }
        ui.add_space(8.0);

        // ── 操作栏：白色卡片里的蓝色文字按钮 ───────────────────────────────
        let (selected_dir, selected_file): (Option<String>, Option<String>) = {
            let browser = self.file_browser.as_ref();
            let picked = browser.and_then(|b| b.selected.and_then(|i| b.entries.get(i)));
            let dir = picked
                .filter(|entry| entry.is_dir)
                .and_then(|entry| browser.map(|b| FileBrowser::join(&b.path, &entry.name)));
            let file = picked
                .filter(|entry| !entry.is_dir)
                .and_then(|entry| browser.map(|b| FileBrowser::join(&b.path, &entry.name)));
            (dir, file)
        };
        egui::Frame::NONE
            .fill(IOS_CARD)
            .corner_radius(12)
            .inner_margin(egui::Margin::symmetric(6, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.columns(4, |columns| {
                    let actions: [(&str, bool, &str); 4] = [
                        ("上传文件", true, "选择文件上传到 Mac"),
                        ("上传文件夹", true, "递归上传整个文件夹"),
                        (
                            "下载选中",
                            selected_file.is_some(),
                            "先在列表里选中一个文件",
                        ),
                        (
                            "下载文件夹",
                            selected_dir.is_some(),
                            "先在列表里选中一个文件夹",
                        ),
                    ];
                    for (column, (label, enabled, tip)) in columns.iter_mut().zip(actions.iter()) {
                        column.vertical_centered(|ui| {
                            let color = if *enabled { IOS_BLUE } else { IOS_SECONDARY };
                            let button = ui
                                .add_enabled(
                                    *enabled,
                                    egui::Button::new(
                                        egui::RichText::new(*label).size(14.0).color(color),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text(*tip);
                            if button.clicked() {
                                match *label {
                                    "上传文件" => upload_files = true,
                                    "上传文件夹" => upload_folder = true,
                                    "下载选中" => download_file = true,
                                    _ => download_folder = true,
                                }
                            }
                        });
                    }
                });
            });
        ui.add_space(6.0);
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new("把文件拖到这里也能上传")
                    .size(11.5)
                    .color(IOS_SECONDARY),
            );
        });

        if upload_files {
            self.trigger_upload();
        }
        if upload_folder {
            self.trigger_upload_folder();
        }
        if download_file {
            if let Some(path) = selected_file {
                self.trigger_download(path);
            }
        }
        if download_folder {
            if let Some(path) = selected_dir {
                self.trigger_download_folder(path);
            }
        }

        // 拖拽上传
        let dropped: Vec<egui::DroppedFile> = ui.input(|i| i.raw.dropped_files.clone());
        for file in dropped {
            if let Some(path) = file.path {
                self.upload_file(path);
            }
        }

        // ── 传输列表 ───────────────────────────────────────────────────────
        let Some(browser) = self.file_browser.as_mut() else {
            return close_panel;
        };
        if !browser.transfers.is_empty() {
            ui.add_space(8.0);
            // 只保留最近 20 条，太多了卷走
            if browser.transfers.len() > 20 {
                let excess = browser.transfers.len() - 20;
                let mut removed = 0;
                browser.transfers.retain(|t| {
                    if removed < excess && t.result.is_some() {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                });
            }

            let mut clear_done = false;
            egui::Frame::NONE
                .fill(IOS_CARD)
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new("传输").size(12.0).color(IOS_SECONDARY));
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("transfers")
                        .max_height(150.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for t in &browser.transfers {
                                let name = t.label.rsplit(['/', '\\']).next().unwrap_or(&t.label);
                                let pct = if t.total > 0 {
                                    (t.done as f32 / t.total as f32).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let arrow = if t.upload { "↑" } else { "↓" };
                                let (icon, color, status) = match &t.result {
                                    None if t.queued => ("…", IOS_SECONDARY, "排队中".to_owned()),
                                    None => (arrow, IOS_SECONDARY, format!("{:.0}%", pct * 100.0)),
                                    Some(Ok(_)) => (arrow, IOS_GREEN, "完成".to_owned()),
                                    Some(Err(_)) => (arrow, IOS_RED, "失败".to_owned()),
                                };
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(icon).size(13.0).color(color));
                                    ui.label(egui::RichText::new(name).size(13.5).color(IOS_LABEL));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let text =
                                                egui::RichText::new(status).size(12.0).color(color);
                                            let label = ui.label(text);
                                            match &t.result {
                                                Some(Ok(message)) => {
                                                    label.on_hover_text(message);
                                                }
                                                Some(Err(reason)) => {
                                                    label.on_hover_text(reason);
                                                }
                                                None => {}
                                            }
                                        },
                                    );
                                });
                                // 进行中：名字下面一条细进度条
                                if t.result.is_none() && !t.queued {
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width(), 3.0),
                                        egui::Sense::hover(),
                                    );
                                    let painter = ui.painter();
                                    painter.rect_filled(
                                        rect,
                                        egui::CornerRadius::same(2),
                                        IOS_FILL,
                                    );
                                    let mut filled = rect;
                                    filled.set_width(rect.width() * pct);
                                    painter.rect_filled(
                                        filled,
                                        egui::CornerRadius::same(2),
                                        IOS_BLUE,
                                    );
                                    ui.add_space(3.0);
                                }
                            }
                            if browser.transfers.iter().any(|t| t.result.is_some()) {
                                ui.add_space(4.0);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("清除已完成")
                                                .size(13.0)
                                                .color(IOS_BLUE),
                                        )
                                        .frame(false),
                                    )
                                    .clicked()
                                {
                                    clear_done = true;
                                }
                            }
                        });
                });
            if clear_done {
                browser.transfers.retain(|t| t.result.is_none());
            }
        }
        close_panel
    }

    /// 用 rfd 文件选择框让用户选文件，然后上传（可多选）。
    fn trigger_upload(&mut self) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let file_ops = net.file_ops.clone();
        let paths = rfd::FileDialog::new()
            .set_title("选择要上传到 Mac 的文件")
            .pick_files();
        let Some(paths) = paths else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let Some(browser) = self.file_browser.as_mut() else {
            return;
        };
        for path in paths {
            let id = browser.alloc_id();
            let label = path.to_string_lossy().to_string();
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            browser.transfers.push(Transfer {
                id,
                label,
                upload: true,
                done: 0,
                total: size,
                result: None,
                queued: true,
            });
            let _ = file_ops.send(net::FileOp::Upload {
                id,
                local: path,
                remote: None,
            });
        }
    }

    /// 选择一个本地文件夹，递归上传（保留子目录结构）。
    fn trigger_upload_folder(&mut self) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let file_ops = net.file_ops.clone();
        let Some(dir) = rfd::FileDialog::new()
            .set_title("选择要上传到 Mac 的文件夹")
            .pick_folder()
        else {
            return;
        };
        let Some(browser) = self.file_browser.as_mut() else {
            return;
        };
        let id = browser.alloc_id();
        let label = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string());
        browser.transfers.push(Transfer {
            id,
            label,
            upload: true,
            done: 0,
            total: 0,
            result: None,
            queued: true,
        });
        let _ = file_ops.send(net::FileOp::UploadTree { id, dir });
    }

    /// 递归下载 Mac 上的一个目录到本机。
    fn trigger_download_folder(&mut self, mac_path: String) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let file_ops = net.file_ops.clone();
        let name = mac_path.rsplit('/').next().unwrap_or("download").to_owned();
        let Some(chosen) = rfd::FileDialog::new()
            .set_title("选择保存位置（会在其下创建同名目录）")
            .pick_folder()
        else {
            return;
        };
        // 目标已存在就加序号，不覆盖用户已有目录。
        let mut dest = chosen.join(&name);
        let mut serial = 1u32;
        while dest.exists() {
            dest = chosen.join(format!("{name}-{serial}"));
            serial += 1;
        }
        let Some(browser) = self.file_browser.as_mut() else {
            return;
        };
        let id = browser.alloc_id();
        browser.transfers.push(Transfer {
            id,
            label: mac_path.clone(),
            upload: false,
            done: 0,
            total: 0,
            result: None,
            queued: true,
        });
        let _ = file_ops.send(net::FileOp::DownloadTree {
            id,
            path: mac_path,
            dest,
        });
    }

    /// 把本地文件路径直接送上传（拖拽入口）。
    fn upload_file(&mut self, path: PathBuf) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let Some(browser) = self.file_browser.as_mut() else {
            return;
        };
        let id = browser.alloc_id();
        let label = path.to_string_lossy().to_string();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        browser.transfers.push(Transfer {
            id,
            label,
            upload: true,
            done: 0,
            total: size,
            result: None,
            queued: true,
        });
        let _ = net.file_ops.send(net::FileOp::Upload {
            id,
            local: path,
            remote: None,
        });
    }

    /// 用 rfd 保存对话框让用户选目标路径，然后触发下载。
    fn trigger_download(&mut self, mac_path: String) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let file_name = mac_path.rsplit('/').next().unwrap_or("download").to_owned();
        let dest: Option<PathBuf> = rfd::FileDialog::new()
            .set_title("保存下载文件到本机")
            .set_file_name(&file_name)
            .save_file();
        if let Some(dest) = dest {
            let Some(browser) = self.file_browser.as_mut() else {
                return;
            };
            let id = browser.alloc_id();
            browser.transfers.push(Transfer {
                id,
                label: mac_path.clone(),
                upload: false,
                done: 0,
                total: 0,
                result: None,
                queued: true,
            });
            let _ = net.file_ops.send(net::FileOp::Download {
                id,
                path: mac_path,
                dest,
            });
        }
    }

    fn handle_remote_input(&mut self, ctx: &egui::Context, rect: egui::Rect) {
        let Some(net) = self.net.as_ref() else {
            return;
        };
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let focused = ctx.input(|i| i.focused);
        if !focused {
            release_all(session, Some(net));
            session.last_mouse = None;
            return;
        }
        let (modifiers, events) = ctx.input(|i| (i.modifiers, i.events.clone()));

        // 本地快捷键：Ctrl+Alt+Q 退出、S 统计、数字选屏
        let ctrl_alt = modifiers.ctrl && modifiers.alt;
        let mut local_keys: Vec<egui::Key> = Vec::new();
        for event in &events {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                ..
            } = event
            {
                if ctrl_alt {
                    match key {
                        egui::Key::Q => {
                            self.teardown("远程会话内 Ctrl+Alt+Q");
                            return;
                        }
                        egui::Key::S => {
                            self.show_stats = !self.show_stats;
                            local_keys.push(*key);
                        }
                        _ => {}
                    }
                }
            }
        }
        let _ = local_keys;

        // 文件面板的路径输入框有焦点时，按键归输入框；只停发“按下”，
        // 抬起照常发送，避免 Mac 上卡键。（按钮也会获得焦点，不能用
        // wants_keyboard_input 判断，否则点过按钮键盘就全废了。）
        let typing = self
            .file_browser
            .as_ref()
            .is_some_and(|browser| browser.path_input_focused);

        for event in session.modifiers.update(modifiers) {
            if typing && event.pressed {
                continue;
            }
            send_key(net, session, event.code, event.extended, event.pressed);
        }

        for event in &events {
            if let egui::Event::Key {
                key,
                pressed,
                repeat: false,
                ..
            } = event
            {
                if ctrl_alt && matches!(key, egui::Key::Q | egui::Key::S) {
                    continue;
                }
                if typing && *pressed {
                    continue;
                }
                if let Some(scan) = keys::scan_code_for(*key) {
                    // 只发送本代按下过的键的抬起，避免把别的会话的按键带进来。
                    if *pressed || session.sent.holds_scan(scan.code, scan.extended) {
                        send_key(net, session, scan.code, scan.extended, *pressed);
                    }
                }
            }
        }

        // CapsLock：egui 不派发该键事件；直接读 Windows 大写锁状态，首次/变化时按绝对状态同步给 Mac。
        let caps = caps_lock_on();
        if session.caps_on != Some(caps) {
            session.caps_on = Some(caps);
            net.send_input(&mut session.sent, InputEvent::CapsLock { on: caps });
        }

        // 鼠标位置：指针在文件面板里时不算——面板盖在画面上，否则滚轮/点击会漏给 Mac。
        let hover = ctx.input(|i| i.pointer.hover_pos()).filter(|pos| {
            !self
                .file_panel_rect
                .is_some_and(|panel| panel.contains(*pos))
        });
        let (w, h) = session.decoder.size();
        let mapped = hover.and_then(|pos| map_mouse(pos, rect, w, h));
        let mut moved_now = false;
        if let Some(mapped) = mapped {
            if session.last_mouse != Some(mapped) {
                session.last_mouse = Some(mapped);
                moved_now = true;
                net.send_input(
                    &mut session.sent,
                    InputEvent::MouseMove {
                        x: mapped.0,
                        y: mapped.1,
                    },
                );
            }
        } else {
            session.last_mouse = None;
        }

        // 点击：先确保有一次移动，隔约 30ms 再按下。
        // Mac 侧“点按墙纸以显示桌面”的点击只在“移动→按下”有间隔时才认（实测 10ms 即可，0ms 不认）。
        if let Some((at, index)) = session.pending_press {
            // 到点就按；期间若指针动了（说明是拖窗口/滚动条），立刻按，避免按在错位的位置。
            if moved_now || Instant::now() >= at {
                session.pending_press = None;
                if let Some(button) = net::mouse_button(index) {
                    net.send_input(
                        &mut session.sent,
                        InputEvent::MouseButton {
                            button,
                            pressed: true,
                        },
                    );
                    session.press_sent_at[index] = Some(Instant::now());
                }
            }
        }

        // 鼠标按键
        let buttons = ctx.input(|i| {
            [
                i.pointer.button_down(egui::PointerButton::Primary),
                i.pointer.button_down(egui::PointerButton::Secondary),
                i.pointer.button_down(egui::PointerButton::Middle),
            ]
        });
        for index in 0..3 {
            if !buttons[index] {
                session.blocked_buttons[index] = false;
            }
            if buttons[index] && !session.physical_buttons[index] && mapped.is_none() {
                session.blocked_buttons[index] = true;
            }
            let pressed_before = session.sent.holds_button(index);
            if pressed_before && !buttons[index] {
                // 按下刚发出去不足 60ms 时先不发松开：延迟按下后用户可能已经松手，
                // 同一帧里连发按下+松开，Mac 会当成没点。
                let too_soon = session.press_sent_at[index]
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(60));
                if !too_soon {
                    if let Some(button) = net::mouse_button(index) {
                        let event = InputEvent::MouseButton {
                            button,
                            pressed: false,
                        };
                        net.send_input(&mut session.sent, event);
                    }
                    session.sent.clear_button(index);
                    session.press_sent_at[index] = None;
                }
            } else if !pressed_before
                && buttons[index]
                && mapped.is_some()
                && !session.physical_buttons[index]
                && !session.blocked_buttons[index]
                && session.pending_press.is_none()
            {
                if let (Some(_button), Some(pos)) = (net::mouse_button(index), mapped) {
                    // 先确保有一次移动，再隔 30ms 按下：Mac 对“移动和按下同一时刻”的点击不认
                    // （表现为点桌面藏起窗口后，再点同位置窗口收不回来）。
                    if !moved_now {
                        net.send_input(
                            &mut session.sent,
                            InputEvent::MouseMove { x: pos.0, y: pos.1 },
                        );
                    }
                    session.pending_press =
                        Some((Instant::now() + Duration::from_millis(30), index));
                }
            }
        }
        session.physical_buttons = buttons;

        // 滚轮：默认 Mac 风格（与当前一致）；选 Windows 风格时两轴反向。
        let scroll = ctx.input(|i| i.raw_scroll_delta);
        if mapped.is_some() && (scroll.x.abs() > 0.01 || scroll.y.abs() > 0.01) {
            let (dx, dy) = wheel_delta(scroll, self.wheel_windows);
            net.send_input(&mut session.sent, InputEvent::Wheel { dx, dy });
        }

        // 解码失败后请求关键帧
        if let Some(at) = session.request_keyframe_at {
            if at.elapsed() >= Duration::from_millis(300) {
                session.request_keyframe_at = None;
                net.send_message(Message::RequestKeyframe);
            }
        }
    }
}

/// 自动重启 Mac 服务的冷却与重试上限：避免权限始终未授时反复踢掉会话。
/// 6 次 × 2 分钟 ≈ 12 分钟，足够覆盖“看完提示再去系统设置授权”的时间。
const RESTART_COOLDOWN: Duration = Duration::from_secs(120);
const RESTART_MAX_TRIES: u32 = 6;
/// 用户切回窗口时的补偿重启间隔（通常刚在系统设置里授权完）。
const RESTART_FOCUS_GAP: Duration = Duration::from_secs(20);

/// 是否允许再自动重启一次 Mac 端服务。
fn restart_allowed(
    tries: u32,
    last: Option<Instant>,
    busy: bool,
    now: Instant,
    forced: bool,
) -> bool {
    let gap = if forced {
        RESTART_FOCUS_GAP
    } else {
        RESTART_COOLDOWN
    };
    !busy
        && tries < RESTART_MAX_TRIES
        && last.is_none_or(|at| now.saturating_duration_since(at) >= gap)
}

/// 取某台设备的密码：优先系统凭据，其次地址簿里的遗留明文。
fn host_password(host: &hosts::Host) -> String {
    secrets::load(&host.addr)
        .or_else(|| host.password.clone())
        .unwrap_or_default()
}

fn send_key(net: &NetHandles, session: &mut SessionView, code: u8, extended: bool, pressed: bool) {
    net.send_input(
        &mut session.sent,
        InputEvent::Key {
            code,
            extended,
            pressed,
        },
    );
}

fn release_all(session: &mut SessionView, net: Option<&NetHandles>) {
    let releases: Vec<InputEvent> = {
        let scans: Vec<(u8, bool)> = session.sent.pending_scans();
        let mut events: Vec<InputEvent> = scans
            .into_iter()
            .map(|(code, extended)| InputEvent::Key {
                code,
                extended,
                pressed: false,
            })
            .collect();
        for index in 0..3 {
            if session.sent.holds_button(index) {
                if let Some(button) = net::mouse_button(index) {
                    events.push(InputEvent::MouseButton {
                        button,
                        pressed: false,
                    });
                }
            }
        }
        events
    };
    if let Some(net) = net {
        for event in releases {
            net.send_input(&mut session.sent, event);
        }
    } else {
        session.sent = SentInputs::default();
    }
    for event in session.modifiers.release_all() {
        if let Some(net) = net {
            net.send_input(
                &mut session.sent,
                InputEvent::Key {
                    code: event.code,
                    extended: event.extended,
                    pressed: false,
                },
            );
        }
    }
    session.last_mouse = None;
}

/// 文件列表的一行（iOS 风格）：44pt 行高、左侧图标、右侧大小或箭头、行间细分隔线。
fn file_row(
    ui: &mut egui::Ui,
    name: &str,
    is_dir: bool,
    size: u64,
    selected: bool,
    first: bool,
    last: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter();
    // 首尾行用卡片圆角，中间行直角；选中是浅蓝底，悬停是极浅灰。
    let radius = egui::CornerRadius {
        nw: if first { 12 } else { 0 },
        ne: if first { 12 } else { 0 },
        sw: if last { 12 } else { 0 },
        se: if last { 12 } else { 0 },
    };
    if selected {
        painter.rect_filled(rect, radius, IOS_SELECTED);
    } else if response.hovered() {
        painter.rect_filled(rect, radius, IOS_HOVER);
    }

    // 图标：文件夹是实心蓝色，文件是灰色描边纸片。
    let icon_center = egui::pos2(rect.left() + 26.0, rect.center().y);
    if is_dir {
        let body = egui::Rect::from_center_size(
            icon_center + egui::vec2(0.0, 1.5),
            egui::vec2(18.0, 13.0),
        );
        painter.rect_filled(body, egui::CornerRadius::same(3), IOS_BLUE);
        let tab = egui::Rect::from_min_size(
            egui::pos2(body.left(), body.top() - 3.5),
            egui::vec2(8.0, 5.0),
        );
        painter.rect_filled(tab, egui::CornerRadius::same(2), IOS_BLUE);
    } else {
        let sheet = egui::Rect::from_center_size(icon_center, egui::vec2(13.0, 17.0));
        painter.rect_stroke(
            sheet,
            egui::CornerRadius::same(3),
            egui::Stroke::new(1.4_f32, IOS_SECONDARY),
            egui::StrokeKind::Inside,
        );
    }

    // 名称：超出可用宽度按字符截断加省略号。
    let name_left = rect.left() + 48.0;
    let right_reserved = if is_dir { 28.0 } else { 76.0 };
    let available = (rect.right() - right_reserved - name_left).max(48.0);
    let font = egui::FontId::proportional(15.0);
    let mut galley = painter.layout_no_wrap(name.to_owned(), font.clone(), IOS_LABEL);
    if galley.size().x > available {
        let chars: Vec<char> = name.chars().collect();
        let mut take = chars.len();
        while take > 1 {
            take -= 1;
            let candidate: String = chars[..take].iter().collect::<String>() + "…";
            galley = painter.layout_no_wrap(candidate, font.clone(), IOS_LABEL);
            if galley.size().x <= available {
                break;
            }
        }
    }
    let clip = painter.with_clip_rect(rect);
    clip.galley(
        egui::pos2(name_left, rect.center().y - galley.size().y / 2.0),
        galley,
        IOS_LABEL,
    );

    // 右侧：文件夹是箭头，文件是大小。
    if is_dir {
        let chevron = painter.layout_no_wrap(
            "›".to_owned(),
            egui::FontId::proportional(20.0),
            IOS_SECONDARY,
        );
        clip.galley(
            egui::pos2(
                rect.right() - 18.0 - chevron.size().x,
                rect.center().y - chevron.size().y / 2.0,
            ),
            chevron,
            IOS_SECONDARY,
        );
    } else {
        let size_galley = painter.layout_no_wrap(
            FileBrowser::human_size(size),
            egui::FontId::proportional(13.0),
            IOS_SECONDARY,
        );
        clip.galley(
            egui::pos2(
                rect.right() - 14.0 - size_galley.size().x,
                rect.center().y - size_galley.size().y / 2.0,
            ),
            size_galley,
            IOS_SECONDARY,
        );
    }

    // 行间细分隔线（左侧与文字对齐）
    if !last {
        painter.line_segment(
            [
                egui::pos2(rect.left() + 48.0, rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, IOS_SEPARATOR),
        );
    }
    response
}

/// 设备列表条目：名称 + 副行（用户/地址），选中时浅蓝底与强调色文字。
fn host_row(ui: &mut egui::Ui, host: &hosts::Host, selected: bool) -> egui::Response {
    let width = ui.available_width();
    let addr = host.display_addr();
    let title = host.label();
    let sub = if title == addr {
        String::new()
    } else if host.username.trim().is_empty() {
        addr
    } else {
        format!("{addr} · 用户 {}", host.username.trim())
    };
    let height = if sub.is_empty() { 44.0 } else { 52.0 };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            SELECTED_BG
        } else if response.hovered() {
            HOVER_BG
        } else {
            egui::Color32::TRANSPARENT
        };
        let painter = ui.painter();
        if fill != egui::Color32::TRANSPARENT {
            painter.rect_filled(rect, egui::CornerRadius::same(8), fill);
        }

        // IP 命名的设备只有一行标题；有自定义名称时副行显示地址与用户。
        let text_x = rect.left() + 14.0;
        let title_color = if selected { ACCENT } else { TEXT_MAIN };
        let title_y = if sub.is_empty() {
            rect.center().y
        } else {
            rect.center().y - 9.0
        };
        painter.text(
            egui::pos2(text_x, title_y),
            egui::Align2::LEFT_CENTER,
            title,
            egui::FontId::proportional(14.0),
            title_color,
        );
        if !sub.is_empty() {
            painter.text(
                egui::pos2(text_x, rect.center().y + 9.0),
                egui::Align2::LEFT_CENTER,
                sub,
                egui::FontId::proportional(12.0),
                TEXT_WEAK,
            );
        }
    }
    response
}

/// 中央区底纹：很淡的点阵，让留白看着是有意设计的而不是没内容。
fn paint_dot_grid(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let painter = ui.painter();
    let dot = egui::Color32::from_rgba_unmultiplied(124, 136, 156, 28);
    let step = 26.0;
    let mut y = rect.top() + 13.0;
    while y < rect.bottom() {
        let mut x = rect.left() + 13.0;
        while x < rect.right() {
            painter.circle_filled(egui::pos2(x, y), 1.1, dot);
            x += step;
        }
        y += step;
    }
}

/// 小贴士行：左边可选键帽（浅底圆角），右边说明文字。
fn tip_row(ui: &mut egui::Ui, keys: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if !keys.is_empty() {
            egui::Frame::NONE
                .fill(egui::Color32::from_rgb(238, 241, 246))
                .corner_radius(egui::CornerRadius::same(5))
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(keys)
                            .monospace()
                            .size(11.5)
                            .color(TEXT_MAIN),
                    );
                });
        }
        ui.label(egui::RichText::new(text).size(12.5).color(TEXT_WEAK));
    });
    ui.add_space(7.0);
}

/// 空态里的提示行：小圆点 + 文字。
fn note_line(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
        ui.painter()
            .circle_filled(rect.center(), 2.0, egui::Color32::from_rgb(150, 160, 176));
        ui.label(egui::RichText::new(text).size(12.5).color(TEXT_WEAK));
    });
    ui.add_space(6.0);
}

/// 详情卡里的一行：左侧弱色标签固定宽，右侧值左对齐。
fn detail_line(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(52.0, 20.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(egui::RichText::new(label).size(12.5).color(TEXT_WEAK));
            },
        );
        ui.label(egui::RichText::new(value).size(13.5).color(TEXT_MAIN));
    });
    ui.add_space(4.0);
}

/// 把 `主机:端口` 解析成套接字地址；主机可以是 IP，也可以是 `.local` 之类的名称。
fn resolve_address(addr: &str) -> Result<SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let mut candidates = addr
        .to_socket_addrs()
        .map_err(|error| format!("无法解析地址 {addr}：{error}"))?;
    // 优先 IPv4：局域网里通常只有 IPv4 可达。
    let all: Vec<SocketAddr> = candidates.by_ref().collect();
    all.iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| all.first().copied())
        .ok_or_else(|| format!("无法解析地址：{addr}"))
}

/// 密码输入框：与普通输入框同样外观，但内容遮蔽。
const FIELD_BG: egui::Color32 = egui::Color32::from_rgb(242, 244, 248);

fn password_input(ui: &mut egui::Ui, value: &mut String, hint: &str) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(value)
            .password(true)
            .hint_text(hint)
            .background_color(FIELD_BG)
            .text_color(TEXT_MAIN)
            .desired_width(f32::INFINITY)
            .margin(egui::Margin::symmetric(10, 9)),
    )
}

/// 带内边距的输入框，视觉上更接近现代表单。
fn input(ui: &mut egui::Ui, value: &mut String, hint: &str) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .background_color(FIELD_BG)
            .text_color(TEXT_MAIN)
            .desired_width(f32::INFINITY)
            .margin(egui::Margin::symmetric(10, 9)),
    )
}

fn map_mouse(pos: egui::Pos2, rect: egui::Rect, width: usize, height: usize) -> Option<(i32, i32)> {
    if width == 0 || height == 0 || !rect.contains(pos) {
        return None;
    }
    let x = ((pos.x - rect.left()) / rect.width() * width as f32) as i32;
    let y = ((pos.y - rect.top()) / rect.height() * height as f32) as i32;
    Some((
        x.clamp(0, width.saturating_sub(1) as i32),
        y.clamp(0, height.saturating_sub(1) as i32),
    ))
}

fn stats_lines(
    session: &SessionView,
    detail: &str,
    status: Option<StatusReport>,
    audio: (u64, u32),
    agent_version: Option<&str>,
) -> Vec<String> {
    vec![
        format!("连接：{detail}"),
        format!(
            "状态：{}",
            status.map(StatusReport::describe).unwrap_or("未知")
        ),
        format!(
            "FPS {:.1}  码率 {:.2} Mbps  解码 {:.2} ms",
            session.stats.fps, session.stats.mbps, session.stats.decode_ms
        ),
        format!(
            "远端 {}x{}  错误 {}",
            session.decoder.size().0,
            session.decoder.size().1,
            session.errors
        ),
        format!("音频 {} 块  峰值 {}/32768", audio.0, audio.1),
        format!(
            "客户端 v{}  Mac 端 v{}  协议 v{}",
            env!("CARGO_PKG_VERSION"),
            agent_version.unwrap_or("—"),
            proto::PROTOCOL_VERSION
        ),
        "Ctrl+Alt+Q 退出 / S 统计".to_owned(),
    ]
}

fn upload_texture(ctx: &egui::Context, session: &mut SessionView) {
    let (width, height) = session.decoder.size();
    if width == 0 || height == 0 {
        return;
    }
    let rgb = session.decoder.rgb();
    if rgb.len() < width * height * 3 {
        return;
    }
    session.rgba.clear();
    session.rgba.reserve(width * height * 4);
    for pixel in rgb.chunks_exact(3) {
        session
            .rgba
            .extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &session.rgba);
    let options = if session.use_nearest {
        egui::TextureOptions::NEAREST
    } else {
        egui::TextureOptions::LINEAR
    };
    match session.texture.as_mut() {
        Some(texture) => texture.set(image, options),
        None => session.texture = Some(ctx.load_texture("remote-video", image, options)),
    }
}

/// 扁平配色：浅灰底、白色卡片、单一强调色。
const ACCENT: egui::Color32 = egui::Color32::from_rgb(47, 111, 237);
const PAGE_BG: egui::Color32 = egui::Color32::from_rgb(245, 246, 249);

// ── 文件面板：iOS 扁平风格配色 ─────────────────────────────────────────────
const IOS_BG: egui::Color32 = egui::Color32::from_rgb(242, 242, 247);
const IOS_CARD: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
const IOS_BLUE: egui::Color32 = egui::Color32::from_rgb(0, 122, 255);
const IOS_LABEL: egui::Color32 = egui::Color32::from_rgb(28, 28, 30);
const IOS_SECONDARY: egui::Color32 = egui::Color32::from_rgb(142, 142, 147);
const IOS_SEPARATOR: egui::Color32 = egui::Color32::from_rgb(222, 222, 226);
const IOS_FILL: egui::Color32 = egui::Color32::from_rgb(229, 229, 234);
const IOS_SELECTED: egui::Color32 = egui::Color32::from_rgb(229, 241, 255);
const IOS_HOVER: egui::Color32 = egui::Color32::from_rgb(247, 247, 249);
const IOS_GREEN: egui::Color32 = egui::Color32::from_rgb(52, 199, 89);
const IOS_RED: egui::Color32 = egui::Color32::from_rgb(255, 59, 48);
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(252, 252, 254);
const BORDER: egui::Color32 = egui::Color32::from_rgb(224, 227, 234);
const TEXT_MAIN: egui::Color32 = egui::Color32::from_rgb(28, 32, 38);
const TEXT_WEAK: egui::Color32 = egui::Color32::from_rgb(100, 108, 120);
const HOVER_BG: egui::Color32 = egui::Color32::from_rgb(244, 246, 249);
const SELECTED_BG: egui::Color32 = egui::Color32::from_rgb(236, 242, 255);

fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    let mut visuals = egui::Visuals::light();

    visuals.panel_fill = PAGE_BG;
    visuals.window_fill = CARD_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(240, 242, 246);
    visuals.faint_bg_color = egui::Color32::from_rgb(240, 242, 246);
    visuals.window_corner_radius = egui::CornerRadius::same(14);
    visuals.menu_corner_radius = egui::CornerRadius::same(10);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, BORDER);
    // 表面越大，阴影越深：弹窗明显、菜单轻一些。
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 12],
        blur: 32,
        spread: 0,
        color: egui::Color32::from_black_alpha(38),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: egui::Color32::from_black_alpha(30),
    };
    visuals.selection.bg_fill = ACCENT;
    // 输入框聚焦时画的就是这条 stroke：用品牌色细环，替代系统默认蓝。
    visuals.selection.stroke = egui::Stroke::new(1.2_f32, ACCENT);
    visuals.override_text_color = Some(TEXT_MAIN);
    visuals.hyperlink_color = ACCENT;

    // 控件：无描边、圆角、悬停只加深底色，保持扁平。
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(8);
        widget.bg_stroke = egui::Stroke::NONE;
    }
    visuals.widgets.noninteractive.bg_fill = CARD_BG;
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(238, 241, 246);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(238, 241, 246);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(228, 233, 242);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(228, 233, 242);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(214, 222, 236);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(214, 222, 236);
    style.visuals = visuals;

    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 7.0);
    style.spacing.interact_size.y = 30.0;
    style.spacing.window_margin = egui::Margin::same(16);
    style.spacing.menu_margin = egui::Margin::same(6);

    use egui::{FontFamily, FontId, TextStyle};
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(19.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(13.5, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(13.5, FontFamily::Monospace),
        ),
    ]
    .into();
    ctx.set_style(style);
}

fn install_fonts(ctx: &egui::Context) {
    // egui 自带字体没有中文，界面会显示成方框；从系统字体里挑一个可用的补充进去。
    let candidates = [
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simkai.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    ];
    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "cjk".to_owned(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("cjk".to_owned());
        }
        ctx.set_fonts(fonts);
        return;
    }
    eprintln!("[ui] 没找到可用的中文字体，界面中文可能显示为方框");
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.poll_provision();
        self.poll_network(ctx);
        self.poll_restart_agent();
        // 用户刚切回窗口：很可能刚在系统设置里授权完，立刻补一次重启。
        let focused = ctx.input(|i| i.focused);
        let focus_gained = focused && !self.was_focused;
        self.was_focused = focused;
        if focus_gained
            && self
                .net
                .as_ref()
                .is_some_and(|net| net.status == Some(StatusReport::MissingScreenCapturePermission))
        {
            self.restart_due = true;
            self.restart_force = true;
        }
        self.auto_restart_agent();
        // Ctrl+F：聚焦设备搜索框（会话中不抢占远程键盘）。
        if self.net.is_none() && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::F)) {
            self.focus_search = true;
        }
        if self.net.is_some() {
            // 文件面板在 session_ui 内部、中央面板之前绘制，保证画面让出面板占用的空间。
            self.session_ui(ctx);
            self.sync_clipboard();
            self.maybe_resize_remote(ctx);
            // 新帧/事件由网络线程 request_repaint 唤醒；这里只保留低频定时刷新
            //（统计数字与剪贴板 400ms 轮询），空闲时不再空转烧 CPU。
            ctx.request_repaint_after(Duration::from_millis(250));
        } else {
            self.session = None;
            self.book_ui(ctx, frame);
        }
        self.dialogs(ctx);
        self.provision_window(ctx);

        // 自动化：到时间把收到的音频写成 WAV 并退出，便于脱离听觉验证。
        if let Some((path, seconds)) = self.audio_dump.clone() {
            if self.snapshot_start.elapsed() >= Duration::from_secs(seconds) {
                let underruns = self
                    .audio_sink
                    .as_ref()
                    .map(|sink| sink.underruns())
                    .unwrap_or(0);
                let summary = self
                    .audio_sink
                    .as_ref()
                    .and_then(|sink| sink.write_recording(&path));
                match summary {
                    Some(summary) => {
                        println!(
                            "音频已写入 {}：时长 {:.2}s，RMS {:.1} dBFS，峰值 {:.1} dBFS，欠载 {} 次{}",
                            path.display(),
                            summary.seconds,
                            summary.rms_dbfs,
                            summary.peak_dbfs,
                            underruns,
                            if summary.truncated { "（超过 60 秒已截断）" } else { "" }
                        );
                        if summary.rms_dbfs <= -60.0 {
                            println!("判定：基本是静音。Mac 端可能没有正在播放的声音，或采集侧未取到音频。");
                        } else if underruns > summary.seconds as u64 * 10 {
                            println!("判定：有声但欠载偏多，播放可能断续（缓冲不足或网络抖动）。");
                        } else {
                            println!("判定：数据有声音且欠载正常，链路通畅。");
                        }
                    }
                    None => println!("没有收到任何音频：检查 Mac 端是否在播放、以及权限是否正常。"),
                }
                std::process::exit(0);
            }
        }
        // 自动化：到时间写一帧画面并退出
        if let Some((path, seconds)) = self.snapshot.clone() {
            if self.snapshot_start.elapsed() >= Duration::from_secs(seconds) {
                if let Some(session) = self.session.as_ref() {
                    let (w, h) = session.decoder.size();
                    if w > 0 && h > 0 {
                        let mut data = format!("P6\n{w} {h}\n255\n").into_bytes();
                        data.extend_from_slice(session.decoder.rgb());
                        let _ = std::fs::write(&path, data);
                        println!("快照已写入 {}，远端 {w}x{h}", path.display());
                        std::process::exit(0);
                    }
                }
            }
        }
    }
}

impl App {
    fn dialogs(&mut self, ctx: &egui::Context) {
        if self.confirm_update {
            let mut start = false;
            let mut cancel = false;
            let close = modal(ctx, "更新 Mac 端", 520.0, |ui| {
                ui.label(
                    egui::RichText::new(
                        "将把本机的 WinMacRemoteAgent.app 上传到 Mac，替换后重启服务。",
                    )
                    .color(TEXT_MAIN),
                );
                ui.label(
                    egui::RichText::new("认证配置和启动参数保持不变；连接会中断几秒后自动重连。")
                        .size(12.5)
                        .color(TEXT_WEAK),
                );
                let bundle = self.agent_bundle();
                ui.add_space(6.0);
                match &bundle {
                    Some(app) => ui.label(
                        egui::RichText::new(app.display().to_string())
                            .monospace()
                            .size(12.0)
                            .color(TEXT_MAIN),
                    ),
                    None => ui.colored_label(
                        egui::Color32::from_rgb(198, 62, 62),
                        "没有找到安装包，请选择一个 WinMacRemoteAgent.app",
                    ),
                };
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(secondary_button("选择安装包…")).clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_title("选择 WinMacRemoteAgent.app")
                            .pick_folder()
                        {
                            if provision::is_app_bundle(&dir) {
                                self.book.agent_app = Some(dir.display().to_string());
                                let _ = self.book.save();
                                self.agent_app_error = None;
                            } else {
                                self.agent_app_error = Some(
                                    "这个文件夹不是有效的 WinMacRemoteAgent.app\
（缺少 Contents/MacOS/remote-agent）"
                                        .to_owned(),
                                );
                            }
                        }
                    }
                    if self.book.agent_app.is_some()
                        && ui.add(secondary_button("恢复自动查找")).clicked()
                    {
                        self.book.agent_app = None;
                        let _ = self.book.save();
                        self.agent_app_error = None;
                    }
                });
                if let Some(error) = &self.agent_app_error {
                    ui.colored_label(egui::Color32::from_rgb(198, 62, 62), error);
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(bundle.is_some(), primary_button("更新"))
                        .clicked()
                    {
                        start = true;
                    }
                    if ui.add(secondary_button("取消")).clicked() {
                        cancel = true;
                    }
                });
            });
            if close || cancel {
                self.confirm_update = false;
            }
            if start {
                self.confirm_update = false;
                self.start_update();
            }
        }

        if self.show_fingerprint {
            let fingerprint = self.my_fingerprint.clone();
            let command =
                format!("echo {fingerprint} >> ~/.config/win-mac-remote/authorized_clients");
            let close = modal(ctx, "本机指纹", 620.0, |ui| {
                ui.label(
                    egui::RichText::new("新电脑第一次连接这台 Mac 时，需要在 Mac 上授权本机指纹。")
                        .color(TEXT_WEAK),
                );
                ui.add_space(10.0);
                field_label(ui, "本机指纹");
                ui.add(
                    egui::TextEdit::multiline(&mut fingerprint.clone())
                        .desired_width(f32::INFINITY)
                        .desired_rows(2)
                        .font(egui::TextStyle::Monospace),
                );
                ui.add_space(10.0);
                field_label(ui, "在 Mac 终端执行");
                ui.add(
                    egui::TextEdit::multiline(&mut command.as_str())
                        .desired_width(f32::INFINITY)
                        .desired_rows(2)
                        .font(egui::TextStyle::Monospace),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("已经授权过这台电脑时不需要这一步，直接连接即可。")
                        .size(12.5)
                        .color(TEXT_WEAK),
                );
            });
            if close {
                self.show_fingerprint = false;
            }
        }

        let Some(dialog) = self.dialog.take() else {
            return;
        };
        match dialog {
            Dialog::Edit {
                index,
                mut name,
                mut addr,
                mut username,
                mut password,
                mut remember,
            } => {
                let mut close = false;
                let title = if index.is_some() {
                    "编辑设备"
                } else {
                    "添加设备"
                };
                if modal(ctx, title, 460.0, |ui| {
                    field_label(ui, "名称");
                    input(ui, &mut name, "例如：办公室 Mac");
                    ui.add_space(10.0);
                    field_label(ui, "地址");
                    input(ui, &mut addr, "例如：192.168.1.10");
                    ui.add_space(10.0);
                    field_label(ui, "用户名");
                    input(ui, &mut username, "例如：macuser");
                    ui.add_space(10.0);
                    field_label(ui, "密码");
                    password_input(ui, &mut password, "Mac 登录密码");
                    ui.add_space(12.0);
                    ui.checkbox(&mut remember, "记住用户名和密码");
                    ui.add_space(16.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(primary_button("保存")).clicked() {
                            let normalized = hosts::normalize_address(&addr);
                            if let Ok(trimmed) = normalized.clone() {
                                let mut host =
                                    hosts::Host::new(name.trim().to_owned(), trimmed.clone());
                                if let Some(existing) = index.and_then(|i| self.book.hosts.get(i)) {
                                    host.fingerprint = existing.fingerprint.clone();
                                    host.initialized = existing.initialized;
                                }
                                host.username = username.trim().to_owned();
                                host.remember_password = remember && !password.is_empty();
                                let saved = self.book.upsert(host);
                                let _ = self.book.save();
                                if remember && !password.is_empty() {
                                    self.store_password(saved, &password);
                                } else {
                                    self.forget_password(saved);
                                }
                                self.selected = Some(saved);
                                close = true;
                            } else if let Err(reason) = normalized {
                                self.error = Some(reason);
                                close = true;
                            }
                        }
                        if ui.add(ghost_button("取消")).clicked() {
                            close = true;
                        }
                    });
                }) {
                    close = true;
                }
                if !close {
                    self.dialog = Some(Dialog::Edit {
                        index,
                        name,
                        addr,
                        username,
                        password,
                        remember,
                    });
                }
            }
            Dialog::Login {
                host,
                addr,
                mut username,
                mut password,
                mut remember,
                mut auto_init,
                error,
            } => {
                let mut close = false;
                let mut connect = false;
                if modal(ctx, "登录", 430.0, |ui| {
                    ui.label(
                        egui::RichText::new(format!("连接到 {}", hosts::display_address(&addr)))
                            .size(13.0)
                            .color(TEXT_WEAK),
                    );
                    if let Some(error) = &error {
                        ui.add_space(8.0);
                        ui.colored_label(egui::Color32::from_rgb(200, 60, 60), error);
                    }
                    ui.add_space(14.0);
                    field_label(ui, "用户名");
                    input(ui, &mut username, "Mac 账户名");
                    ui.add_space(10.0);
                    field_label(ui, "密码");
                    let response = password_input(ui, &mut password, "Mac 登录密码");
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        connect = true;
                    }
                    ui.add_space(12.0);
                    if host != usize::MAX {
                        ui.checkbox(&mut remember, "记住用户名和密码");
                        ui.checkbox(
                            &mut auto_init,
                            "连接前自动初始化 Mac（通过 SSH 构建并启动服务）",
                        );
                    }
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        if ui.add(primary_button("登录")).clicked() {
                            connect = true;
                        }
                        if ui.add(ghost_button("取消")).clicked() {
                            close = true;
                        }
                    });
                }) {
                    close = true;
                }
                if connect {
                    if username.trim().is_empty() || password.is_empty() {
                        self.dialog = Some(Dialog::Login {
                            host,
                            addr,
                            username,
                            password,
                            remember,
                            auto_init,
                            error: Some("请输入用户名和密码".to_owned()),
                        });
                        return;
                    }
                    let fingerprint = self
                        .book
                        .hosts
                        .get(host)
                        .and_then(|h| h.fingerprint.as_deref())
                        .and_then(|hex| Fingerprint::parse_hex(hex).ok());
                    // 勾选"记住"就立即写入地址簿：用户预期是"填一次以后不用再填"。
                    // 若随后被 Mac 拒绝，会把错误回填到登录框里方便修改，而不是悄悄丢掉。
                    if host != usize::MAX && remember {
                        if let Some(existing) = self.book.hosts.get_mut(host) {
                            existing.username = username.clone();
                            existing.password = None;
                            existing.remember_password = true;
                            let _ = self.book.save();
                        }
                        if !password.is_empty() {
                            self.store_password(host, &password);
                        }
                    }
                    self.begin(addr, username, password, fingerprint, host, auto_init);
                } else if !close {
                    self.dialog = Some(Dialog::Login {
                        host,
                        addr,
                        username,
                        password,
                        remember,
                        auto_init,
                        error,
                    });
                }
            }
        }
    }
}

/// 统一的弹窗外观：无系统标题栏，自绘圆角卡片与关闭按钮。返回是否请求关闭。
fn modal(ctx: &egui::Context, title: &str, width: f32, add: impl FnOnce(&mut egui::Ui)) -> bool {
    // 模态：先铺一层遮罩，并吃掉点击，避免误触背后的列表。
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new(("scrim", title)))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            // 只压暗不拦截：弹窗本身的点击优先级更高，避免遮罩吃掉对话框的点击。
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(52));
        });

    let mut close = false;
    egui::Window::new(title)
        .id(egui::Id::new(("modal", title)))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .frame(
            egui::Frame::NONE
                .fill(CARD_BG)
                .corner_radius(16)
                .inner_margin(22)
                .stroke(egui::Stroke::new(1.0_f32, BORDER)),
        )
        .show(ctx, |ui| {
            ui.set_width(width);
            // Esc 关闭弹窗：不用去够右上角的叉。
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(title)
                        .size(17.0)
                        .strong()
                        .color(TEXT_MAIN),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if close_cross(ui, 22.0) {
                        close = true;
                    }
                });
            });
            ui.add_space(14.0);
            add(ui);
        });
    close
}

/// 右键菜单的统一版式：更宽的行、统一内边距。
/// 菜单固定宽度：浮动层里 `available_width()` 近似无限，用它会撑满屏幕。
const MENU_WIDTH: f32 = 150.0;
/// 顶栏「显示」菜单：左边勾选列 + 标签 + 右侧弱色提示。
const DISPLAY_MENU_WIDTH: f32 = 236.0;
/// 顶栏「更多」菜单：命令列表。
const COMMAND_MENU_WIDTH: f32 = 200.0;
/// 菜单悬停/选中底色与圆角（现代样式：低饱和浅灰底、大圆角）。
const MENU_HOVER_BG: egui::Color32 = egui::Color32::from_rgb(241, 243, 247);

fn style_menu(ui: &mut egui::Ui) {
    style_wide_menu(ui, MENU_WIDTH);
}

fn style_wide_menu(ui: &mut egui::Ui, width: f32) {
    ui.set_width(width);
    ui.spacing_mut().button_padding = egui::vec2(10.0, 8.0);
    ui.spacing_mut().item_spacing.y = 2.0;
}

/// 菜单分组标题：小号弱色字。
fn menu_caption(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(egui::RichText::new(text).size(11.5).color(TEXT_WEAK));
    ui.add_space(2.0);
}

/// 顶栏下拉按钮：标签 13.5px，尾部小三角 8.5px 弱色，避免 14px 的 ▼ 显得笨重。
fn dropdown_button(label: &str) -> egui::Button<'static> {
    use egui::text::LayoutJob;
    let mut job = LayoutJob::default();
    job.append(
        label,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(13.5),
            color: TEXT_MAIN,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job.append(
        "  ▼",
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(8.5),
            color: TEXT_WEAK,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    egui::Button::new(egui::WidgetText::LayoutJob(job))
        .corner_radius(8)
        .min_size(egui::vec2(0.0, 30.0))
}

/// 菜单项：整行可点，悬停有底色，危险操作显示为红色。
fn menu_item(ui: &mut egui::Ui, text: &str, danger: bool) -> egui::Response {
    menu_item_width(ui, MENU_WIDTH, text, danger)
}

/// 指定宽度的菜单项（顶栏菜单用）。
fn menu_item_width(ui: &mut egui::Ui, width: f32, text: &str, danger: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(rect, egui::CornerRadius::same(8), MENU_HOVER_BG);
        }
        let color = if danger {
            egui::Color32::from_rgb(198, 62, 62)
        } else {
            TEXT_MAIN
        };
        painter.text(
            rect.left_center() + egui::vec2(12.0, 0.0),
            egui::Align2::LEFT_CENTER,
            text,
            egui::FontId::proportional(13.5),
            color,
        );
    }
    response
}

/// 带勾选的菜单项：左侧固定勾选列（自绘对勾，中文字体没有 ✓ 字形），
/// 右侧可放弱色提示（如码率、缩放说明），标签始终对齐。
fn menu_check_item(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    hint: &str,
    checked: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(rect, egui::CornerRadius::same(8), MENU_HOVER_BG);
        }
        if checked {
            let c = rect.left_center() + egui::vec2(16.0, 0.0);
            let stroke = egui::Stroke::new(1.8_f32, ACCENT);
            painter.line_segment(
                [c + egui::vec2(-4.0, 0.0), c + egui::vec2(-1.0, 3.5)],
                stroke,
            );
            painter.line_segment(
                [c + egui::vec2(-1.0, 3.5), c + egui::vec2(5.0, -4.0)],
                stroke,
            );
        }
        painter.text(
            rect.left_center() + egui::vec2(34.0, 0.0),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(13.5),
            if checked { ACCENT } else { TEXT_MAIN },
        );
        if !hint.is_empty() {
            painter.text(
                rect.right_center() - egui::vec2(12.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                hint,
                egui::FontId::proportional(11.5),
                TEXT_WEAK,
            );
        }
    }
    response
}

/// 顶栏（含面板内边距与下方分隔线）在界面上占用的高度（逻辑点）。
const TOP_BAR_HEIGHT: f32 = 46.0;

/// 期望的远端（虚拟屏）分辨率：按窗口视频区的物理像素取整到 16，并夹在合理范围内。
fn desired_remote_size(ctx: &egui::Context) -> (u16, u16) {
    let rect = ctx.screen_rect();
    // 第一帧之前拿不到真实窗口大小（egui 默认矩形约 10000×10000）：
    // 先按默认 1920×1080 请求，连上后再按真实窗口改。
    if !(100.0..6000.0).contains(&rect.width()) || !(200.0..4000.0).contains(&rect.height()) {
        return (1920, 1080);
    }
    let scale = ctx.pixels_per_point().max(1.0);
    let quantize = |points: f32, min: f32, max: f32| -> u16 {
        let pixels = points * scale;
        let rounded = (pixels / 16.0).round() * 16.0;
        rounded.clamp(min, max) as u16
    };
    let width = quantize(rect.width(), 640.0, 3840.0);
    let height = quantize((rect.height() - TOP_BAR_HEIGHT).max(240.0), 480.0, 2160.0);
    (width, height)
}

/// 图片内容指纹：FNV-1a 64（比默认哈希快，避免每 400ms 对大图做 SipHash）。
fn fnv1a_image(width: usize, height: usize, rgba: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for value in [width as u64, height as u64] {
        hash ^= value;
        hash = hash.wrapping_mul(PRIME);
    }
    for &byte in rgba {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Windows 的大写锁定是否开启（GetKeyState 低 bit 为切换状态）。
#[cfg(windows)]
fn caps_lock_on() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetKeyState(vkey: i32) -> i16;
    }
    // VK_CAPITAL = 0x14
    unsafe { (GetKeyState(0x14) & 0x0001) != 0 }
}

#[cfg(not(windows))]
fn caps_lock_on() -> bool {
    false
}

/// 把 egui 的滚轮增量换算成发给 Mac 的 Wheel 事件。
/// windows_style=false（默认）：Mac 风格 dy 取反；true：Windows 风格两轴反向。
fn wheel_delta(scroll: egui::Vec2, windows_style: bool) -> (i32, i32) {
    if windows_style {
        (scroll.x as i32, scroll.y as i32)
    } else {
        (scroll.x as i32, -scroll.y as i32)
    }
}

/// 顶栏按钮：无描边的浅底胶囊，悬停底色自动加深；比一圈描边干净。
fn toolbar_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(13.5)
            .color(TEXT_MAIN),
    )
    .corner_radius(8)
    .min_size(egui::vec2(0.0, 30.0))
}

/// 状态胶囊：圆点 + 文字 + 浅色底，状态不只靠颜色表达。
fn status_pill(ui: &mut egui::Ui, text: &str, ok: bool) {
    let (bg, fg, dot) = if ok {
        (
            egui::Color32::from_rgb(232, 245, 236),
            egui::Color32::from_rgb(26, 120, 66),
            egui::Color32::from_rgb(52, 168, 106),
        )
    } else {
        (
            egui::Color32::from_rgb(255, 242, 224),
            egui::Color32::from_rgb(146, 90, 16),
            egui::Color32::from_rgb(226, 152, 46),
        )
    };
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(11))
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (rect, _) = ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.0, dot);
                ui.label(egui::RichText::new(text).size(12.0).color(fg));
            });
        });
}

/// Mac 端版本是否与客户端不一致（未连上 / 未知时不算不一致）。
fn agent_version_mismatch(client: &str, agent: Option<&str>) -> bool {
    agent.is_some_and(|version| version != client)
}

/// 版本不一致提示胶囊：琥珀色文字 + 浅底，可点击（去更新 Mac 端）。
fn version_notice(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let fg = egui::Color32::from_rgb(146, 90, 16);
    let bg = egui::Color32::from_rgb(255, 242, 224);
    let bg_hover = egui::Color32::from_rgb(252, 232, 204);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), egui::FontId::proportional(12.0), fg);
    let size = egui::vec2(galley.size().x + 16.0, 22.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if response.hovered() { bg_hover } else { bg };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(11), fill);
        let pos = egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0);
        painter.galley(pos, galley, fg);
    }
    response
}

/// 自绘的关闭叉号。用线条画而不是字符，避免字体缺字形显示成方框。
fn close_cross(ui: &mut egui::Ui, size: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let color = if response.hovered() {
            TEXT_MAIN
        } else {
            TEXT_WEAK
        };
        let stroke = egui::Stroke::new(1.4_f32, color);
        let inset = size * 0.28;
        let painter = ui.painter();
        painter.line_segment(
            [
                rect.left_top() + egui::vec2(inset, inset),
                rect.right_bottom() - egui::vec2(inset, inset),
            ],
            stroke,
        );
        painter.line_segment(
            [
                rect.right_top() + egui::vec2(-inset, inset),
                rect.left_bottom() + egui::vec2(inset, -inset),
            ],
            stroke,
        );
    }
    response.clicked()
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(12.5).color(TEXT_WEAK));
    ui.add_space(2.0);
}

/// 次要按钮：描边、透明底，视觉层级低于主按钮。
fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(13.5)
            .color(TEXT_MAIN),
    )
    .fill(egui::Color32::TRANSPARENT)
    .stroke(egui::Stroke::new(1.0_f32, BORDER))
    .corner_radius(8)
    .min_size(egui::vec2(0.0, 32.0))
}

fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(13.5)
            .color(egui::Color32::WHITE),
    )
    .fill(ACCENT)
    .corner_radius(8)
    .min_size(egui::vec2(64.0, 32.0))
}

fn ghost_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(13.5)
            .color(TEXT_WEAK),
    )
    .fill(egui::Color32::TRANSPARENT)
    .corner_radius(8)
    .min_size(egui::vec2(0.0, 32.0))
}

/// 发布版是 windows 子系统，不带控制台；带参数运行时挂到调用方的控制台，
/// 这样 `--print`、`--init-mac` 的输出仍然可见。
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    if std::env::args_os().len() > 1 {
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console() {}

/// 追加一行客户端日志。发布版没有控制台，出问题时靠这个文件定位。
pub fn log_line(message: &str) {
    use std::io::Write;
    let path = hosts::config_dir().join("client.log");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[{now}] {message}");
    }
}

fn main() -> Result<()> {
    attach_parent_console();
    let cli = Cli::parse()?;
    if cli.version {
        println!(
            "WinMacRemote 客户端 v{}（协议 v{}）",
            env!("CARGO_PKG_VERSION"),
            proto::PROTOCOL_VERSION
        );
        return Ok(());
    }
    let identity = Identity::load_or_create(&hosts::config_dir())?;
    if cli.print {
        println!("{}", identity.fingerprint());
        return Ok(());
    }
    if cli.init {
        let addr = cli.addr.clone().context("--init-mac 需要配合 --addr")?;
        let username = cli.username.clone().context("--init-mac 需要 --username")?;
        let password = cli.password.clone().context("--init-mac 需要 --password")?;
        let host = addr.split(':').next().unwrap_or(&addr).to_owned();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("创建运行时失败")?;
        let result = runtime.block_on(provision::provision(&host, &username, &password, |line| {
            println!("{line}");
        }));
        match result {
            Ok(message) => {
                println!("{message}");
                return Ok(());
            }
            Err(error) => bail!("{error:#}"),
        }
    }
    let snapshot = cli.snapshot.is_some();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([900.0, 600.0])
        .with_title(format!("WinMacRemote v{}", env!("CARGO_PKG_VERSION")));
    // 窗口/任务栏图标与 exe 图标一致；PNG 解析失败时退回系统默认图标。
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/app.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "WinMacRemote",
        options,
        Box::new(move |cc| {
            let app = App::new(cc, cli);
            let _ = snapshot;
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow!("启动界面失败：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_direction_follows_style() {
        // 当前 Mac 风格：纵向取反，横向保持。
        assert_eq!(wheel_delta(egui::vec2(3.0, 5.0), false), (3, -5));
        // Windows 风格：两轴反向。
        assert_eq!(wheel_delta(egui::vec2(3.0, 5.0), true), (3, 5));
        assert_eq!(wheel_delta(egui::vec2(0.0, -2.0), true), (0, -2));
        assert_eq!(wheel_delta(egui::vec2(0.0, -2.0), false), (0, 2));
    }

    #[test]
    fn version_mismatch_detected() {
        assert!(!agent_version_mismatch("0.3.1", None));
        assert!(!agent_version_mismatch("0.3.1", Some("0.3.1")));
        assert!(agent_version_mismatch("0.3.1", Some("0.3.0")));
        assert!(agent_version_mismatch("0.3.1", Some("0.1.0")));
    }

    #[test]
    fn restart_is_rate_limited_and_bounded() {
        let now = Instant::now();
        // 首次允许
        assert!(restart_allowed(0, None, false, now, false));
        // 正在重启时不叠加
        assert!(!restart_allowed(0, None, true, now, false));
        // 冷却期内不允许
        let recent = now - Duration::from_secs(10);
        assert!(!restart_allowed(1, Some(recent), false, now, false));
        // 冷却结束后允许
        let older = now - Duration::from_secs(121);
        assert!(restart_allowed(1, Some(older), false, now, false));
        // 切回窗口的补偿重启只要 20 秒间隔
        let soon = now - Duration::from_secs(21);
        assert!(restart_allowed(1, Some(soon), false, now, true));
        assert!(!restart_allowed(1, Some(recent), false, now, true));
        // 达到上限后不再尝试（补偿重启也不行）
        assert!(!restart_allowed(6, Some(older), false, now, false));
        assert!(!restart_allowed(6, None, false, now, true));
    }
}
