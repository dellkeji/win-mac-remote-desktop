//! Windows 客户端：连接 Mac agent，解码 H.264 帧并显示，把键鼠事件发回去。
//!
//! 用法：
//!   win-client --addr 192.168.1.10:40443 --expect <Mac 端指纹> [--dir 配置目录]
//!
//! 首次运行会生成自己的身份文件并打印指纹，把它加进 Mac 端的 authorized_clients。

mod audio;

use anyhow::{anyhow, bail, Context, Result};
use keymap::ScanCode;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use proto::{Hello, InputEvent, Message, MouseButton, PROTOCOL_VERSION};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use transport::{Fingerprint, Identity};

const DEFAULT_WINDOW_WIDTH: usize = 1440;
const DEFAULT_WINDOW_HEIGHT: usize = 810;
/// 窗口左上角离工作区边缘的距离。
const WINDOW_MARGIN: isize = 8;
/// 标题栏与边框占用的像素（100% 缩放下的典型值）。
const FRAME_EXTRA_WIDTH: usize = 16;
const FRAME_EXTRA_HEIGHT: usize = 39;

struct Options {
    addr: SocketAddr,
    expect: Fingerprint,
    dir: PathBuf,
    test_input: bool,
    bitrate_kbps: u32,
    /// 启动时选哪块显示器（序号从 0 起）。
    display: u8,
    /// 调试：运行若干秒后把窗口缓冲区存成 PPM 并退出（锁屏、无法截屏时用来验证画面）。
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

/// AVCC（4 字节长度前缀）转 Annex-B（00 00 00 01 起始码），openH264 用后者。
fn avcc_to_annexb(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0;
    while offset + 4 <= data.len() {
        let length = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if length == 0 || offset + length > data.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[offset..offset + length]);
        offset += length;
    }
    if out.is_empty() {
        // 已经是 Annex-B 或数据异常，原样返回
        return data.to_vec();
    }
    out
}

/// 取消窗口的置顶标志。minifb 的 `topmost(false)` 用的是 HWND_TOP，清不掉 TOPMOST，
/// 所以直接调 SetWindowPos(HWND_NOTOPMOST)。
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
    const HWND_NOTOPMOST: isize = -2;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    unsafe {
        SetWindowPos(
            handle,
            HWND_NOTOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(not(windows))]
fn release_topmost(_handle: *mut std::ffi::c_void) {}

/// 把窗口的按键事件转成通道消息，避免依赖每帧轮询（解码慢时会漏键）。
struct KeySink(std::sync::mpsc::Sender<(minifb::Key, bool)>);

impl minifb::InputCallback for KeySink {
    fn add_char(&mut self, _character: u32) {}

    fn set_key_state(&mut self, key: minifb::Key, state: bool) {
        let _ = self.0.send((key, state));
    }
}

fn main() -> Result<()> {
    let options = Options::parse()?;
    std::fs::create_dir_all(&options.dir).ok();
    let identity = Identity::load_or_create(&options.dir)?;
    println!("本机客户端指纹：{}", identity.fingerprint());
    println!("如果 Mac 端还没授权，请把上面这行指纹写进 authorized_clients");

    let (frame_tx, frame_rx) = mpsc::channel::<(proto::FrameHeader, Vec<u8>)>();
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let (welcome_tx, welcome_rx) = mpsc::channel::<(u16, u16)>();
    let (clip_tx, clip_rx) = mpsc::channel::<String>();

    // 音频播放器必须留在主线程（cpal 的流不一定是 Send），写入端交给网络线程
    let (_audio_player, audio_sink) = match audio::AudioPlayer::start() {
        Some((player, sink)) => (Some(player), Some(sink)),
        None => {
            eprintln!("[audio] 没有可用的音频输出设备，本次不播放声音");
            (None, None)
        }
    };

    let audio_stats = audio_sink.clone();
    let addr = options.addr;
    let test_input = options.test_input;
    let bitrate_kbps = options.bitrate_kbps;
    let initial_display = options.display;
    let snapshot = options.snapshot.clone();
    let expect = options.expect;
    let dir = options.dir.clone();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("创建运行时失败：{error}");
                return;
            }
        };
        runtime.block_on(async move {
            let client_identity = Identity::load_or_create(&dir).expect("加载身份失败");
            let endpoint = transport::client_endpoint().expect("创建端点失败");
            eprintln!("[net] 正在连接 {addr}");
            let mut session =
                match transport::connect(&endpoint, addr, expect, &client_identity).await {
                    Ok(session) => session,
                    Err(error) => {
                        eprintln!("连接失败：{error:#}");
                        return;
                    }
                };
            eprintln!("[net] 已连接 {addr}");

            let hello = Message::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                preset: keymap::ModifierPreset::default().to_wire(),
                supports_444: false,
                request_width: 1920,
                request_height: 1080,
                client_name: "win-client".to_owned(),
            });
            eprintln!("[net] 发送 Hello");
            if let Err(error) = session.send_control(&hello).await {
                eprintln!("发送 Hello 失败：{error:#}");
                return;
            }
            eprintln!("[net] 等待 Welcome");
            let welcome = match session.recv_control().await {
                Ok(Message::Welcome(welcome)) => welcome,
                Ok(other) => {
                    eprintln!("期望 Welcome，收到 {other:?}");
                    return;
                }
                Err(error) => {
                    eprintln!("收 Welcome 失败：{error:#}");
                    return;
                }
            };
            let _ = welcome_tx.send((welcome.screen_width, welcome.screen_height));

            let (connection, mut control) = session.split();

            if test_input {
                // 自检：握手后发一串按键，用来验证 agent → 注入这一段
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                for code in [0x23u8, 0x12, 0x26] {
                    let _ = control
                        .send_control(&Message::Input(InputEvent::Key {
                            code,
                            extended: false,
                            pressed: true,
                        }))
                        .await;
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    let _ = control
                        .send_control(&Message::Input(InputEvent::Key {
                            code,
                            extended: false,
                            pressed: false,
                        }))
                        .await;
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                }
                eprintln!("[test] 已发送测试按键 h e l");
            }

            // 告诉 Mac 端使用多大码率
            let quality = Message::SetQuality(proto::QualitySettings {
                mode: proto::QualityMode::Text,
                max_fps: 30,
                max_bitrate_kbps: bitrate_kbps,
            });
            let _ = control.send_control(&quality).await;
            if initial_display != 0 {
                let _ = control
                    .send_control(&Message::SelectDisplay(initial_display))
                    .await;
            }

            let (mut control_sender, mut control_receiver) = control.split_channels();

            tokio::spawn(async move {
                while let Some(message) = input_rx.recv().await {
                    if control_sender.send_control(&message).await.is_err() {
                        break;
                    }
                }
            });

            // 控件的接收任务：目前只处理来自 Mac 的剪贴板
            let clip_tx_control = clip_tx.clone();
            tokio::spawn(async move {
                loop {
                    match control_receiver.recv_control().await {
                        Ok(Message::Clipboard(clip)) => {
                            if let Ok(text) = String::from_utf8(clip.data) {
                                let _ = clip_tx_control.send(text);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });

            loop {
                match transport::recv_frame(&connection).await {
                    Ok((header, payload)) => {
                        if header.kind == proto::FrameKind::Audio {
                            if let Some(sink) = &audio_sink {
                                sink.push(header.width as u32, header.height as usize, &payload);
                            }
                            continue;
                        }
                        if header.kind == proto::FrameKind::Clipboard {
                            if let Ok(text) = String::from_utf8(payload) {
                                let _ = clip_tx.send(text);
                            }
                            continue;
                        }
                        if frame_tx.send((header, payload)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        eprintln!("接收帧失败：{error:#}");
                        break;
                    }
                }
            }
        });
    });

    let (screen_width, screen_height) = welcome_rx
        .recv_timeout(Duration::from_secs(15))
        .context("等待握手超时")?;
    println!("远端画面：{screen_width}x{screen_height}");

    // 窗口尽量大：占满工作区（去掉任务栏、标题栏和边框），保持远端宽高比，缩放比越接近 1 文字越清晰
    let (window_width, window_height) = fit_window(screen_width as usize, screen_height as usize);

    let mut window = minifb::Window::new(
        "win-mac-remote",
        window_width,
        window_height,
        minifb::WindowOptions {
            resize: true,
            scale: minifb::Scale::X1,
            ..Default::default()
        },
    )
    .context("创建窗口失败")?;
    window.set_target_fps(60);
    // 远端光标已经画在视频里，隐藏本地光标避免双光标
    window.set_cursor_visibility(false);
    // 默认位置可能落到屏幕外，显式放到左上角
    window.set_position(WINDOW_MARGIN, WINDOW_MARGIN);
    let (key_tx, key_rx) = std::sync::mpsc::channel::<(minifb::Key, bool)>();
    window.set_input_callback(Box::new(KeySink(key_tx)));

    let mut decoder = Decoder::new().context("创建 H.264 解码器失败")?;
    let mut buffer = vec![0u32; window_width * window_height];
    let mut rgb = Vec::new();
    let mut previous_mouse = (0i32, 0i32);
    let mut previous_buttons = (false, false);
    let mut decoded_frames = 0u64;
    let mut received_frames = 0u64;
    let mut failed_frames = 0u64;
    let mut decode_us = 0u64;
    let mut received_bytes = 0u64;
    let mut last_keyframe_request = Instant::now() - Duration::from_secs(1);
    let mut clipboard = arboard::Clipboard::new().ok();
    let mut last_clipboard = String::new();
    let mut last_clipboard_poll = Instant::now();
    let started = Instant::now();
    let mut topmost_set = false;
    let mut topmost_released = false;
    let mut seen_keyframe = false;
    let mut last_stats = Instant::now();
    // 当前远端画面尺寸以帧头为准：切换显示器后分辨率可能不同
    let mut remote_width = screen_width as usize;
    let mut remote_height = screen_height as usize;
    let mut current_display = initial_display;
    let mut title_dirty = true;
    // Ctrl+Alt+数字被当作快捷键吞掉，对应的抬起事件也不转发
    let mut swallowed: Vec<minifb::Key> = Vec::new();

    while window.is_open() && !window.is_key_down(minifb::Key::Escape) {
        // 队列里的每一帧都要送进解码器（P 帧依赖前一帧），但只渲染最后一帧
        let mut pending = Vec::new();
        while let Ok(frame) = frame_rx.try_recv() {
            pending.push(frame);
        }
        let pending_count = pending.len();
        for (index, (header, payload)) in pending.into_iter().enumerate() {
            let frame_size = (header.width as usize, header.height as usize);
            if frame_size.0 > 0 && frame_size != (remote_width, remote_height) {
                // 换了显示器：SPS 变了，旧解码器的参考链作废，重建并等关键帧
                remote_width = frame_size.0;
                remote_height = frame_size.1;
                decoder = Decoder::new().context("重建 H.264 解码器失败")?;
                seen_keyframe = false;
                buffer.fill(0);
                title_dirty = true;
                eprintln!("[display] 远端画面变为 {remote_width}x{remote_height}");
            }
            // 关键帧之前的帧解码器起不来，先跳过
            if !seen_keyframe {
                if !header.keyframe {
                    continue;
                }
                seen_keyframe = true;
            }
            let annexb = avcc_to_annexb(&payload);
            received_frames += 1;
            received_bytes += annexb.len() as u64;
            let is_last = index + 1 == pending_count;
            let decode_start = Instant::now();
            let result = decoder.decode(&annexb);
            decode_us += decode_start.elapsed().as_micros() as u64;
            match result {
                Ok(Some(yuv)) => {
                    decoded_frames += 1;
                    if is_last {
                        let (width, height) = yuv.dimensions();
                        rgb.resize(width * height * 3, 0);
                        yuv.write_rgb8(&mut rgb);
                        blit(
                            &rgb,
                            width,
                            height,
                            &mut buffer,
                            window_width,
                            window_height,
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    failed_frames += 1;
                    if failed_frames < 5 {
                        eprintln!("解码失败：{error}");
                    }
                    // 丢帧后参考链断了，请求关键帧重新同步
                    if last_keyframe_request.elapsed() > Duration::from_millis(300) {
                        last_keyframe_request = Instant::now();
                        let _ = input_tx.send(Message::RequestKeyframe);
                    }
                }
            }
        }

        // 键盘：事件驱动，直接转发按下/抬起
        while let Ok((key, pressed)) = key_rx.try_recv() {
            if pressed {
                if let Some(index) = display_hotkey(key) {
                    let ctrl = window.is_key_down(minifb::Key::LeftCtrl)
                        || window.is_key_down(minifb::Key::RightCtrl);
                    let alt = window.is_key_down(minifb::Key::LeftAlt)
                        || window.is_key_down(minifb::Key::RightAlt);
                    if ctrl && alt {
                        eprintln!("[display] 切换到显示器 {}", index + 1);
                        current_display = index;
                        title_dirty = true;
                        let _ = input_tx.send(Message::SelectDisplay(index));
                        swallowed.push(key);
                        continue;
                    }
                }
            } else if let Some(position) = swallowed.iter().position(|k| *k == key) {
                swallowed.remove(position);
                continue;
            }
            if let Some(scan) = scan_code_for(key) {
                eprintln!("[input] {key:?} pressed={pressed}");
                let _ = input_tx.send(Message::Input(InputEvent::Key {
                    code: scan.code,
                    extended: scan.extended,
                    pressed,
                }));
            }
        }

        // 鼠标位置：窗口坐标映射回远端像素
        if let Some((x, y)) = window.get_mouse_pos(minifb::MouseMode::Discard) {
            // 画面可能带黑边（宽高比不同），先扣掉偏移再按显示区域缩放
            let (view_x, view_y, view_w, view_h) =
                viewport(window_width, window_height, remote_width, remote_height);
            let remote_x = (((x - view_x as f32) * remote_width as f32 / view_w.max(1) as f32)
                .clamp(0.0, remote_width.saturating_sub(1) as f32))
                as i32;
            let remote_y = (((y - view_y as f32) * remote_height as f32 / view_h.max(1) as f32)
                .clamp(0.0, remote_height.saturating_sub(1) as f32))
                as i32;
            if (remote_x, remote_y) != previous_mouse {
                previous_mouse = (remote_x, remote_y);
                let _ = input_tx.send(Message::Input(InputEvent::MouseMove {
                    x: remote_x,
                    y: remote_y,
                }));
            }
        }

        // 鼠标按键
        let buttons = (
            window.get_mouse_down(minifb::MouseButton::Left),
            window.get_mouse_down(minifb::MouseButton::Right),
        );
        if buttons.0 != previous_buttons.0 {
            let _ = input_tx.send(Message::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: buttons.0,
            }));
        }
        if buttons.1 != previous_buttons.1 {
            let _ = input_tx.send(Message::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: buttons.1,
            }));
        }
        previous_buttons = buttons;

        // 滚轮
        if let Some((scroll_x, scroll_y)) = window.get_scroll_wheel() {
            if scroll_y.abs() > 0.01 || scroll_x.abs() > 0.01 {
                let _ = input_tx.send(Message::Input(InputEvent::Wheel {
                    dx: (scroll_x * 40.0) as i32,
                    dy: (scroll_y * 40.0) as i32,
                }));
            }
        }

        // 剪贴板：Mac → Windows
        while let Ok(text) = clip_rx.try_recv() {
            if let Some(clipboard) = clipboard.as_mut() {
                if clipboard.set_text(text.clone()).is_ok() {
                    last_clipboard = text;
                }
            }
        }

        // 剪贴板：Windows → Mac（每 400ms 轮询一次）
        if last_clipboard_poll.elapsed() > Duration::from_millis(400) {
            last_clipboard_poll = Instant::now();
            if let Some(clipboard) = clipboard.as_mut() {
                if let Ok(text) = clipboard.get_text() {
                    if !text.is_empty() && text != last_clipboard && text.len() < 1_000_000 {
                        last_clipboard = text.clone();
                        let _ = input_tx.send(Message::Clipboard(proto::ClipboardData {
                            format: proto::ClipFormat::Utf8,
                            data: text.into_bytes(),
                        }));
                    }
                }
            }
        }

        if let Some((path, seconds)) = &snapshot {
            if started.elapsed() > Duration::from_secs(*seconds) {
                let mut data = format!("P6\n{window_width} {window_height}\n255\n").into_bytes();
                for pixel in &buffer {
                    data.extend_from_slice(&[
                        (pixel >> 16) as u8,
                        (pixel >> 8) as u8,
                        *pixel as u8,
                    ]);
                }
                std::fs::write(path, data).context("写快照失败")?;
                println!(
                    "快照已写入 {}，远端 {remote_width}x{remote_height}",
                    path.display()
                );
                return Ok(());
            }
        }

        if title_dirty {
            title_dirty = false;
            window.set_title(&format!(
                "win-mac-remote - 显示器 {}（{}x{}，Ctrl+Alt+数字切换）",
                current_display + 1,
                remote_width,
                remote_height
            ));
        }

        window.update_with_buffer(&buffer, window_width, window_height)?;
        // 有些系统会在首次显示后重新摆放窗口，这里再纠正一次
        // 启动后两秒内持续纠正位置：Windows 有时会在显示后重新摆放窗口
        // 同时短暂置顶，让窗口出现在其它应用前面；之后恢复普通层级，不会一直压着别的窗口
        if started.elapsed() < Duration::from_secs(2) {
            window.set_position(WINDOW_MARGIN, WINDOW_MARGIN);
            if !topmost_set {
                window.topmost(true);
                topmost_set = true;
            }
        } else if topmost_set && !topmost_released {
            release_topmost(window.get_window_handle());
            topmost_released = true;
        }

        if last_stats.elapsed() > Duration::from_secs(5) {
            let seconds = last_stats.elapsed().as_secs_f64();
            println!(
                "收到 {received_frames} 帧 / 解码 {} / 失败 {}，约 {:.1} fps，{:.1} Mbps，平均解码 {:.1} ms，窗口 {}x{}",
                decoded_frames,
                failed_frames,
                decoded_frames as f64 / seconds,
                received_bytes as f64 * 8.0 / seconds / 1_000_000.0,
                decode_us as f64 / 1000.0 / received_frames.max(1) as f64,
                window_width,
                window_height
            );
            if let Some(sink) = &audio_stats {
                let (chunks, peak) = sink.take_stats();
                println!("音频：{chunks} 块，峰值 {peak}/32768");
            }
            received_frames = 0;
            decoded_frames = 0;
            failed_frames = 0;
            decode_us = 0;
            received_bytes = 0;
            last_stats = Instant::now();
        }
    }
    Ok(())
}

/// 远端画面在窗口里的显示区域 (x, y, 宽, 高)：保持宽高比、居中，多出来的部分是黑边。
fn viewport(
    window_width: usize,
    window_height: usize,
    remote_width: usize,
    remote_height: usize,
) -> (usize, usize, usize, usize) {
    if remote_width == 0 || remote_height == 0 {
        return (0, 0, window_width, window_height);
    }
    let (width, height) = if remote_width * window_height <= remote_height * window_width {
        (remote_width * window_height / remote_height, window_height)
    } else {
        (window_width, remote_height * window_width / remote_width)
    };
    let width = width.clamp(1, window_width);
    let height = height.clamp(1, window_height);
    (
        (window_width - width) / 2,
        (window_height - height) / 2,
        width,
        height,
    )
}

/// Ctrl+Alt+数字 → 显示器序号（从 0 起）。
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

/// 把远端 RGB 画面缩放进窗口缓冲区的显示区域，其余填黑。
fn blit(
    rgb: &[u8],
    width: usize,
    height: usize,
    buffer: &mut [u32],
    window_width: usize,
    window_height: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let (view_x, view_y, view_w, view_h) = viewport(window_width, window_height, width, height);
    if view_w != window_width || view_h != window_height {
        buffer.fill(0);
    }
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
    // 面积平均：每个目标像素取它覆盖的所有源像素的平均值。
    // 比最近邻保留更多笔画，小字号文字明显更清楚。范围预先算好，避免逐像素除法。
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
                if count > 0 {
                    *slot = ((r / count) << 16) | ((g / count) << 8) | (b / count);
                }
            }
        }
    }
}

/// 取工作区（排除任务栏）大小，算出能放下的最大窗口客户区，保持远端宽高比。
fn fit_window(remote_width: usize, remote_height: usize) -> (usize, usize) {
    let (available_width, available_height) = work_area_size()
        .map(|(w, h)| {
            (
                w.saturating_sub(FRAME_EXTRA_WIDTH + 2 * WINDOW_MARGIN as usize),
                h.saturating_sub(FRAME_EXTRA_HEIGHT + 2 * WINDOW_MARGIN as usize),
            )
        })
        .unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT));
    // 不放大超过远端原始尺寸
    let limit_width = available_width.min(remote_width);
    let limit_height = available_height.min(remote_height);
    // 按宽高比取较小的那一边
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
    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect, 0) };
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
        // 5:4 的远端放进 16:9 的窗口：高度占满，左右留黑边并居中
        let (x, y, w, h) = viewport(1751, 985, 1280, 1024);
        assert_eq!((y, h), (0, 985));
        assert_eq!(w, 1280 * 985 / 1024);
        assert_eq!(x, (1751 - w) / 2);
    }

    #[test]
    fn viewport_wider_remote_gets_top_bars() {
        // 21:9 的远端放进 16:9 的窗口：宽度占满，上下留黑边
        let (x, y, w, h) = viewport(1600, 900, 2560, 1080);
        assert_eq!((x, w), (0, 1600));
        assert_eq!(h, 1080 * 1600 / 2560);
        assert_eq!(y, (900 - h) / 2);
    }

    #[test]
    fn viewport_handles_zero_remote_size() {
        assert_eq!(viewport(800, 600, 0, 0), (0, 0, 800, 600));
    }

    #[test]
    fn blit_fills_bars_with_black_and_keeps_picture() {
        // 2x2 全白远端放进 4x2 窗口：左右各 1 列黑边
        let rgb = vec![255u8; 2 * 2 * 3];
        let mut buffer = vec![0x00ABCDEFu32; 4 * 2];
        blit(&rgb, 2, 2, &mut buffer, 4, 2);
        assert_eq!(
            buffer,
            vec![0, 0xFFFFFF, 0xFFFFFF, 0, 0, 0xFFFFFF, 0xFFFFFF, 0]
        );
    }

    #[test]
    fn blit_downscale_averages_pixels() {
        // 2x1 的 黑 + 白 缩成 1x1，应得到中灰
        let rgb = vec![0, 0, 0, 255, 255, 255];
        let mut buffer = vec![0u32; 1];
        blit(&rgb, 2, 1, &mut buffer, 1, 1);
        let gray = buffer[0] & 0xFF;
        assert!((126..=128).contains(&gray), "灰度 {gray}");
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
        // 允许整数除法的 1 像素误差
        assert!((w * 1080).abs_diff(h * 1920) <= 1920, "{w}x{h}");
    }
}
