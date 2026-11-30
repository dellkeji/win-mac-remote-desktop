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
    FrameHeader, InputEvent, Message, MouseButton, StatusReport, Welcome, PROTOCOL_VERSION,
};
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc as std_mpsc, Arc};
use tokio::sync::watch;
use transport::{Identity, Session};

const DEFAULT_PORT: u16 = 40443;

struct Options {
    dir: PathBuf,
    helper: PathBuf,
    port: u16,
    width: u16,
    height: u16,
}

impl Options {
    fn parse() -> Result<Self> {
        let mut dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("读不到 HOME"))?
            .join(".config/win-mac-remote");
        let mut helper = PathBuf::new();
        let mut port = DEFAULT_PORT;
        let mut width = 1920u16;
        let mut height = 1080u16;

        let mut args = std::env::args().skip(1);
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--dir" => dir = PathBuf::from(args.next().context("--dir 缺少参数")?),
                "--helper" => helper = PathBuf::from(args.next().context("--helper 缺少参数")?),
                "--port" => port = args.next().context("--port 缺少参数")?.parse()?,
                "--width" => width = args.next().context("--width 缺少参数")?.parse()?,
                "--height" => height = args.next().context("--height 缺少参数")?.parse()?,
                other => bail!("未知参数 {other}"),
            }
        }
        if helper.as_os_str().is_empty() {
            bail!("必须用 --helper 指定采集编码助手路径");
        }
        Ok(Self {
            dir,
            helper,
            port,
            width,
            height,
        })
    }
}

/// 采集编码助手：子进程 + 两个方向的数据通道。
struct Helper {
    _child: Child,
    handle: HelperHandle,
}

/// 可以复制给每个会话的助手句柄。
#[derive(Clone)]
struct HelperHandle {
    commands: std_mpsc::Sender<String>,
    frames: watch::Receiver<Option<Arc<Vec<u8>>>>,
}

impl Helper {
    fn spawn(path: &PathBuf) -> Result<Self> {
        let mut child = Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("启动助手失败：{}", path.display()))?;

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

        // 帧通道：只保留最新一帧，慢消费时丢旧帧
        let (frame_tx, frame_rx) = watch::channel::<Option<Arc<Vec<u8>>>>(None);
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
                let _ = frame_tx.send(Some(Arc::new(buf)));
            }
        });

        Ok(Self {
            _child: child,
            handle: HelperHandle {
                commands: command_tx,
                frames: frame_rx,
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
    println!("agent 指纹：{}", identity.fingerprint());
    println!("配置目录：{}", options.dir.display());

    let allowed = read_authorized_clients(&options.dir)?;
    if allowed.is_empty() {
        println!(
            "注意：还没有授权任何客户端。把客户端指纹写入 {} 后重启。",
            options.dir.join("authorized_clients").display()
        );
    }

    let helper = Helper::spawn(&options.helper)?;
    println!("采集助手已启动：{}", options.helper.display());

    let bind: std::net::SocketAddr = format!("0.0.0.0:{}", options.port).parse()?;
    let endpoint = transport::server_endpoint(&identity, allowed, bind)?;
    println!("监听 {bind}");

    loop {
        let session = match transport::accept(&endpoint).await {
            Ok(session) => session,
            Err(error) => {
                eprintln!("接受连接失败：{error:#}");
                continue;
            }
        };
        println!("客户端已连接：{}", session.peer_addr());
        helper.request_keyframe();
        // 每个会话独立任务：旧连接异常断开时不会阻塞新连接
        let handle = helper.handle();
        let width = options.width;
        let height = options.height;
        tokio::spawn(async move {
            if let Err(error) = handle_session(session, handle, width, height).await {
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
) -> Result<()> {
    eprintln!("[session] 等待 Hello");
    let hello = match session.recv_control().await? {
        Message::Hello(hello) => hello,
        other => bail!("期望 Hello，收到 {other:?}"),
    };
    eprintln!("[session] 收到 Hello 版本 {}", hello.protocol_version);
    let preset = ModifierPreset::from_wire(hello.preset).unwrap_or_default();
    if !hello.is_compatible() {
        session
            .send_control(&Message::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                supports_444: false,
                status: StatusReport::Ok,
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
            status: StatusReport::Ok,
            screen_width: width,
            screen_height: height,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
        .await?;

    eprintln!("[session] 已发 Welcome");
    let (connection, mut control) = session.split();
    let mut frames = helper.frames.clone();

    // 屏幕静止时 ScreenCaptureKit 不出帧，新连接会一直黑屏；先补发缓存里的最后一帧
    let cached = frames.borrow().clone();
    if let Some(data) = cached {
        if let Ok((header, payload)) = FrameHeader::decode(&data) {
            let _ = transport::send_frame(&connection, &header, payload).await;
        }
    }

    loop {
        tokio::select! {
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
            message = control.recv_control() => {
                let message = message?;
                match message {
                    Message::Input(event) => apply_input(event, preset, &helper),
                    Message::RequestKeyframe => {
                        let _ = helper.commands.send("keyframe".to_owned());
                    }
                    Message::Goodbye => break,
                    Message::Stats(stats) => {
                        println!(
                            "客户端统计：{} fps，{} kbps，RTT {}ms",
                            stats.fps, stats.bitrate_kbps, stats.rtt_ms
                        );
                    }
                    other => println!("忽略消息 {other:?}"),
                }
            }
        }
    }

    connection.close(0u32.into(), b"bye");
    Ok(())
}

fn apply_input(event: InputEvent, preset: ModifierPreset, helper: &HelperHandle) {
    match event {
        InputEvent::Key {
            code,
            extended,
            pressed,
        } => {
            let scan = keymap::ScanCode { code, extended };
            match keymap::map_scan_code(scan, preset) {
                Some(mac_code) => {
                    let press = if pressed { 1 } else { 0 };
                    let _ = helper.commands.send(format!("vk {mac_code} {press}"));
                }
                None => println!("未映射的扫描码 0x{code:02X} extended={extended}"),
            }
        }
        InputEvent::MouseMove { x, y } => {
            let _ = helper.commands.send(format!("move {x} {y}"));
        }
        InputEvent::MouseButton { button, pressed } => {
            if button == MouseButton::Left {
                let press = if pressed { 1 } else { 0 };
                let _ = helper.commands.send(format!("click {press}"));
            }
        }
        InputEvent::Wheel { dx, dy } => {
            let _ = helper.commands.send(format!("wheel {dx} {dy}"));
        }
    }
}
