//! Mac 端 agent：QUIC 服务 + 拉起采集编码助手 + 把客户端输入注入系统。
//!
//! 运行前提：
//!   - 必须在 GUI 会话里运行（LaunchAgent），否则拿不到 WindowServer
//!   - 已授予录屏与辅助功能权限（`com.winmacremote.probe` 或正式 bundle id）
//!
//! 用法：
//!   remote-agent --helper <路径> [--port 40443] [--dir ~/.config/win-mac-remote]
//!
//! 两种认证模式（按 `<dir>/password` 是否存在自动选择）：
//!   - 未设置密码：TLS 客户端证书白名单。客户端指纹写进 `<dir>/authorized_clients`，每行一个。
//!   - 已设置密码：密码认证。TLS 接受任意客户端证书，握手后校验 `Hello.password`；
//!     `authorized_clients` 被忽略。密码文件由 `scripts/mac/set-password.sh` 生成，
//!     内容为 `salt_hex:hash_hex`，其中
//!     hash = SHA-256(salt_hex 的 ASCII 字节 || 密码的 UTF-8 字节)。
//!     脚本与这里必须使用同一算法：salt 以十六进制字符串（32 个 ASCII 字符）参与哈希，
//!     不是解码后的 16 字节。日志只记录模式与成功/失败，绝不打印密码或哈希。

use anyhow::{anyhow, bail, Context, Result};
use keymap::ModifierPreset;
use proto::{
    FrameHeader, FrameKind, InputEvent, Message, MouseButton, StatusReport, Welcome,
    PROTOCOL_VERSION,
};
use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};

/// 当前已通过握手的会话数：告诉助手是否有观众（无观众时不编 PNG 静帧、不发光标）。
static VIEWERS: AtomicUsize = AtomicUsize::new(0);

/// 会话存活期间占用一个“观众”名额，结束时自动归还并通知助手。
struct ViewerGuard {
    commands: std_mpsc::Sender<String>,
}

impl ViewerGuard {
    fn new(commands: std_mpsc::Sender<String>) -> Self {
        let count = VIEWERS.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = commands.send(format!("viewers {count}"));
        Self { commands }
    }
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        let count = VIEWERS.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
        let _ = self.commands.send(format!("viewers {count}"));
    }
}
use tokio::sync::watch;
use transport::{Identity, Session};

mod pam;

mod file_service;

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

/// 认证方式，由配置目录里的文件决定。
#[derive(Clone)]
enum AuthMode {
    /// 客户端证书白名单（默认）。
    AllowList,
    /// 远程账号密码（加盐 SHA-256）。
    Password(PasswordCheck),
    /// macOS 账户密码，经 PAM 本机校验。
    Account,
}

fn load_auth(dir: &Path) -> Result<AuthMode> {
    let mode = std::fs::read_to_string(dir.join("auth"))
        .ok()
        .map(|text| text.trim().to_owned());
    match mode.as_deref() {
        Some("account") => Ok(AuthMode::Account),
        Some("password") => read_password_file(dir)?.map_or_else(
            || {
                bail!(
                    "auth 指定了 password 模式，但没有 {}；请运行 scripts/mac/set-password.sh",
                    dir.join("password").display()
                )
            },
            |check| Ok(AuthMode::Password(check)),
        ),
        None => Ok(match read_password_file(dir)? {
            Some(check) => AuthMode::Password(check),
            None => AuthMode::AllowList,
        }),
        Some(other) => bail!("auth 文件内容无法识别：{other}（应为 account 或 password）"),
    }
}

/// 校验客户端提交的凭据。白名单模式在 TLS 层已经验过，这里直接放行。
async fn check_credentials(auth: &AuthMode, username: &str, password: &str) -> Result<bool> {
    match auth {
        AuthMode::AllowList => Ok(true),
        AuthMode::Password(check) => Ok(check.verify(username, password)),
        AuthMode::Account => {
            let user = username.to_owned();
            let pass = password.to_owned();
            // PAM 是阻塞调用，放到阻塞线程池，避免占住运行时线程。
            match tokio::task::spawn_blocking(move || pam::authenticate(&user, &pass)).await {
                Ok(Ok(granted)) => Ok(granted),
                Ok(Err(error)) => bail!("账户认证不可用：{error}"),
                Err(error) => bail!("账户认证任务失败：{error}"),
            }
        }
    }
}

/// 密码文件解析结果。只保存盐的 ASCII 形式与期望哈希，均不写日志。
#[derive(Clone)]
struct PasswordCheck {
    /// 允许的用户名；旧格式（只有 salt:hash）为 None，表示不校验用户名。
    username: Option<String>,
    /// salt 的十六进制文本本身（32 个 ASCII 字节），不是解码后的字节。
    salt_hex_ascii: [u8; 32],
    expected: [u8; 32],
}

impl PasswordCheck {
    /// hash = SHA-256(salt_hex 的 ASCII 字节 || password 的 UTF-8 字节)。
    fn verify(&self, username: &str, password: &str) -> bool {
        if let Some(expected) = &self.username {
            if !constant_time_eq(expected.as_bytes(), username.as_bytes()) {
                return false;
            }
        }
        let mut data = Vec::with_capacity(self.salt_hex_ascii.len() + password.len());
        data.extend_from_slice(&self.salt_hex_ascii);
        data.extend_from_slice(password.as_bytes());
        constant_time_eq(&sha256(&data), &self.expected)
    }
}

fn read_password_file(dir: &Path) -> Result<Option<PasswordCheck>> {
    let path = dir.join("password");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("读取 password 失败"),
    };
    let text = text.trim();
    // 新格式 username:salt:hash；兼容旧的 salt:hash（不校验用户名）。
    let fields: Vec<&str> = text.split(':').collect();
    let (username, salt_hex, hash_hex) = match fields.as_slice() {
        [salt, hash] => (None, *salt, *hash),
        [user, salt, hash] => (Some((*user).to_owned()), *salt, *hash),
        _ => bail!(
            "password 格式错误：应为 username:salt:hash，可用 scripts/mac/set-password.sh 重设"
        ),
    };
    if username.as_deref() == Some("") {
        bail!("password 格式错误：用户名不能为空");
    }
    // 只用解码验证格式，实际参与哈希的是原始 ASCII 文本。
    if decode_hex::<16>(salt_hex).is_none() {
        bail!("password 格式错误：salt 必须是 32 个十六进制字符");
    }
    let expected = decode_hex::<32>(hash_hex)
        .ok_or_else(|| anyhow!("password 格式错误：哈希必须是 64 个十六进制字符"))?;
    let mut salt_hex_ascii = [0u8; 32];
    salt_hex_ascii.copy_from_slice(salt_hex.as_bytes());
    Ok(Some(PasswordCheck {
        username,
        salt_hex_ascii,
        expected,
    }))
}

fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (index, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let part = std::str::from_utf8(chunk).ok()?;
        out[index] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(out)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 只依赖 std 的 SHA-256，避免为 mac-agent 新增依赖。
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(data.len() + 72);
    message.extend_from_slice(data);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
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
    clips: tokio::sync::broadcast::Sender<proto::ClipboardData>,
    audio: tokio::sync::broadcast::Sender<Arc<Vec<u8>>>,
    status: watch::Receiver<StatusReport>,
    displays: watch::Receiver<Vec<proto::DisplayInfo>>,
    cursor: watch::Receiver<Option<proto::CursorShape>>,
}

/// 解助手光标帧：body = hot_x u16 BE + hot_y u16 BE + PNG；宽高在帧头里（采集画面像素）。
fn decode_cursor_shape(header: &FrameHeader, payload: &[u8]) -> Result<proto::CursorShape> {
    if header.kind != FrameKind::Cursor || header.width == 0 || header.height == 0 {
        bail!("助手光标帧头异常");
    }
    if payload.len() < 4 {
        bail!("助手光标帧过短");
    }
    Ok(proto::CursorShape {
        width: header.width,
        height: header.height,
        hotspot_x: u16::from_be_bytes([payload[0], payload[1]]),
        hotspot_y: u16::from_be_bytes([payload[2], payload[3]]),
        png: payload[4..].to_vec(),
    })
}

/// 解助手显示器列表帧：count u8 后每块 index u8 + width u16 BE + height u16 BE + main u8。
fn decode_display_list(payload: &[u8]) -> Result<Vec<proto::DisplayInfo>> {
    let Some((&count, rest)) = payload.split_first() else {
        bail!("显示器列表为空");
    };
    let count = count as usize;
    if rest.len() != count * 6 {
        bail!(
            "显示器列表长度不符：count={count}，剩余 {} 字节",
            rest.len()
        );
    }
    let mut list = Vec::with_capacity(count);
    for chunk in rest.chunks_exact(6) {
        list.push(proto::DisplayInfo {
            index: chunk[0],
            width: u16::from_be_bytes([chunk[1], chunk[2]]),
            height: u16::from_be_bytes([chunk[3], chunk[4]]),
            main: chunk[5] != 0,
        });
    }
    Ok(list)
}

/// 音频（PCM → Opus）与剪贴板（可含图片）转换状态，给助手输出读取线程用。
struct AudioTranscoder {
    channels: usize,
    encoder: audiocodec::Encoder,
    frame_id: u64,
}

/// 记录本会话已发送的 Mac 键码和左/右/中键。
/// 允许多个客户端同时操作，所以每个会话只负责抬起自己按下的键，
/// Drop 时把抬起命令放进助手 FIFO，不会影响其他会话。
struct HeldState {
    commands: std_mpsc::Sender<String>,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
}

impl HeldState {
    fn new(commands: std_mpsc::Sender<String>) -> Self {
        Self {
            commands,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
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

/// 会话内的视频帧放行判断：保证发给客户端的 H.264 帧序号连续（参考链不断）。
struct VideoGate {
    /// 上一个已放行视频帧的 frame_id；None = 还没有放行过关键帧。
    last_id: Option<u64>,
    /// 是否已经为当前断链请求过关键帧（避免每个 P 帧都重复请求）。
    requested: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum GateDecision {
    Send,
    /// 断链后第一次跳过：需要请求关键帧。
    SkipRequestKeyframe,
    /// 已在等关键帧：直接跳过。
    Skip,
}

impl VideoGate {
    fn new() -> Self {
        Self {
            last_id: None,
            requested: false,
        }
    }

    /// 非视频帧（静帧等）不参与连续性判断，直接放行。
    fn check(&mut self, header: &FrameHeader) -> GateDecision {
        if header.kind != FrameKind::Video {
            return GateDecision::Send;
        }
        if header.keyframe {
            self.last_id = Some(header.frame_id);
            self.requested = false;
            return GateDecision::Send;
        }
        match self.last_id {
            Some(last) if header.frame_id == last.wrapping_add(1) => {
                self.last_id = Some(header.frame_id);
                GateDecision::Send
            }
            _ => {
                // 断链（或还没拿到过关键帧）：丢掉 P 帧，只在第一次请求关键帧。
                self.last_id = None;
                if self.requested {
                    GateDecision::Skip
                } else {
                    self.requested = true;
                    GateDecision::SkipRequestKeyframe
                }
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
    (matches!(header.kind, FrameKind::Video | FrameKind::Still)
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
        let (clip_tx, _) = tokio::sync::broadcast::channel::<proto::ClipboardData>(32);
        let clip_tx_thread = clip_tx.clone();
        let (displays_tx, displays_rx) = watch::channel::<Vec<proto::DisplayInfo>>(Vec::new());
        let (cursor_tx, cursor_rx) = watch::channel::<Option<proto::CursorShape>>(None);
        // 音频块每 20ms（Opus 包）一个，客户端慢时旧块直接被广播通道丢弃，不会无限堆积
        let (audio_tx, _) = tokio::sync::broadcast::channel::<Arc<Vec<u8>>>(64);
        let audio_tx_thread = audio_tx.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut transcode: Option<AudioTranscoder> = None;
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
                            if let Some((&raw_format, data)) = payload.split_first() {
                                if let Some(format) = proto::ClipFormat::from_wire(raw_format) {
                                    match format {
                                        proto::ClipFormat::Utf8 => eprintln!(
                                            "[clip] 收到助手剪贴板文本 {} 字节",
                                            data.len()
                                        ),
                                        proto::ClipFormat::Png => eprintln!(
                                            "[clip] 收到助手剪贴板图片 {} 字节",
                                            data.len()
                                        ),
                                        _ => {}
                                    }
                                    let _ = clip_tx_thread.send(proto::ClipboardData {
                                        format,
                                        data: data.to_vec(),
                                    });
                                }
                            }
                        }
                        FrameKind::Audio => {
                            // 助手的音频是 48 kHz s16le PCM；这里压成 Opus 20ms 包再转发，
                            // 码率从 1.5 Mbps 降到约 96 kbps。
                            let channels = header.height as usize;
                            if header.width as u32 != audiocodec::SAMPLE_RATE
                                || !(channels == 1 || channels == 2)
                            {
                                eprintln!(
                                    "忽略非 48k 或声道异常的音频帧：{} Hz，{} 声道",
                                    header.width, header.height
                                );
                            } else {
                                if transcode.as_ref().is_none_or(|state: &AudioTranscoder| {
                                    state.channels != channels
                                }) {
                                    match audiocodec::Encoder::new(channels) {
                                        Ok(encoder) => {
                                            transcode = Some(AudioTranscoder {
                                                channels,
                                                encoder,
                                                frame_id: 0,
                                            });
                                        }
                                        Err(error) => {
                                            eprintln!("创建 Opus 编码器失败：{error:#}");
                                            transcode = None;
                                        }
                                    }
                                }
                                if let Some(state) = transcode.as_mut() {
                                    let mut packets = Vec::new();
                                    if let Err(error) =
                                        state.encoder.push_pcm(payload, &mut packets)
                                    {
                                        eprintln!("音频压缩失败：{error:#}");
                                    }
                                    for packet in packets {
                                        state.frame_id += 1;
                                        let out_header = FrameHeader {
                                            kind: FrameKind::Audio,
                                            frame_id: state.frame_id,
                                            capture_ts_us: 0,
                                            width: audiocodec::SAMPLE_RATE as u16,
                                            height: channels as u16,
                                            keyframe: false,
                                        };
                                        let mut out = out_header.encode();
                                        out.extend_from_slice(&packet);
                                        let _ = audio_tx_thread.send(Arc::new(out));
                                    }
                                }
                            }
                        }
                        FrameKind::DisplayList => match decode_display_list(payload) {
                            Ok(list) => {
                                let _ = displays_tx.send(list);
                            }
                            Err(error) => eprintln!("助手显示器列表异常：{error:#}"),
                        },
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
                        FrameKind::Video | FrameKind::Still => {
                            if video_dimensions(&buf).is_some() {
                                let _ = frame_tx.send(Some(Arc::new(buf)));
                            } else {
                                eprintln!("助手视频帧无有效尺寸或数据");
                                break;
                            }
                        }
                        FrameKind::Cursor => match decode_cursor_shape(&header, payload) {
                            Ok(shape) => {
                                eprintln!(
                                    "[cursor] 收到助手光标 {}x{} 热点 {},{} 图像 {} 字节",
                                    shape.width,
                                    shape.height,
                                    shape.hotspot_x,
                                    shape.hotspot_y,
                                    shape.png.len()
                                );
                                let _ = cursor_tx.send(Some(shape));
                            }
                            Err(error) => eprintln!("助手光标帧异常：{error:#}"),
                        },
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
                displays: displays_rx,
                cursor: cursor_rx,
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
    if std::env::args()
        .skip(1)
        .any(|a| a == "--version" || a == "-V")
    {
        println!(
            "WinMacRemoteAgent {}（协议 v{}）",
            env!("CARGO_PKG_VERSION"),
            PROTOCOL_VERSION
        );
        return Ok(());
    }
    let options = Options::parse()?;
    std::fs::create_dir_all(&options.dir)?;

    let identity = Identity::load_or_create(&options.dir)?;
    eprintln!(
        "版本：v{}（协议 v{}）",
        env!("CARGO_PKG_VERSION"),
        PROTOCOL_VERSION
    );
    eprintln!("agent 指纹：{}", identity.fingerprint());
    eprintln!("配置目录：{}", options.dir.display());

    let auth = load_auth(&options.dir)?;
    let helper = Helper::spawn(&options)?;
    eprintln!("采集助手已拉起：{}", options.helper.display());

    let bind: std::net::SocketAddr = format!("0.0.0.0:{}", options.port).parse()?;
    let endpoint = match &auth {
        AuthMode::Password(_) | AuthMode::Account => {
            match &auth {
                AuthMode::Account => {
                    eprintln!("认证模式：macOS 账户密码（PAM，忽略 authorized_clients）")
                }
                _ => eprintln!("认证模式：远程账号密码（忽略 authorized_clients）"),
            }
            transport::server_endpoint_open(&identity, bind)?
        }
        AuthMode::AllowList => {
            let allowed = read_authorized_clients(&options.dir)?;
            if allowed.is_empty() {
                eprintln!(
                    "注意：还没有授权任何客户端，且未设置账号。把客户端指纹写入 {}，或运行 scripts/mac/set-password.sh 设置账号后重启。",
                    options.dir.join("authorized_clients").display()
                );
            }
            eprintln!("认证模式：客户端证书白名单");
            transport::server_endpoint(&identity, allowed, bind)?
        }
    };
    eprintln!("监听 {bind}");

    loop {
        let session = match transport::accept(&endpoint).await {
            Ok(session) => session,
            Err(error) => {
                eprintln!("接受连接失败：{error:#}");
                continue;
            }
        };
        // 允许多个客户端同时连接和操作；每个会话各自维护按下的键，断开时只抬起自己的。
        eprintln!("客户端已连接：{}（当前会话数 +1）", session.peer_addr());
        helper.request_keyframe();
        let handle = helper.handle();
        let held = HeldState::new(handle.commands.clone());
        let width = options.width;
        let height = options.height;
        let auth = auth.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_session(session, handle, width, height, auth, held).await {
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
    auth: AuthMode,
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
    eprintln!(
        "[session] 收到 Hello：协议 v{}，客户端 {}",
        hello.protocol_version, hello.client_name
    );
    let preset = ModifierPreset::from_wire(hello.preset).unwrap_or_default();
    let cached = helper.frames.borrow().clone();
    let (width, height) = cached
        .as_ref()
        .and_then(|data| video_dimensions(data))
        .unwrap_or((width, height));
    // 在发送 Welcome 前标记当前版本；期间状态变化仍会由 changed() 补发。
    let status = *statuses.borrow_and_update();

    if !check_credentials(&auth, &hello.username, &hello.password).await? {
        eprintln!("[session] 用户名或密码错误，拒绝 {}", session.peer_addr());
        // 先回 Welcome 让客户端明确显示"密码错误"，随后关闭连接。
        // 此时尚未进入主循环，held 里没有任何按键/鼠标状态，不会注入输入。
        session
            .send_control(&Message::Welcome(Welcome {
                protocol_version: PROTOCOL_VERSION,
                supports_444: false,
                status: StatusReport::WrongPassword,
                screen_width: width,
                screen_height: height,
                agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            }))
            .await?;
        // QUIC 的 close 不保证已排队数据送达，留出时间让客户端读完 Welcome。
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        session.close("wrong password");
        return Ok(());
    }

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

    // 认证与协议检查都通过后才算一个观众（此前不向助手发任何命令）；
    // 助手据此决定要不要编无损静帧、发光标形状。
    let _viewer = ViewerGuard::new(helper.commands.clone());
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
    // 按客户端请求的窗口尺寸调整虚拟屏分辨率（物理屏/未启用虚拟屏时助手会忽略），
    // 并让助手立即回报一次显示器列表（供客户端切换）。
    let req_w = hello.request_width;
    let req_h = hello.request_height;
    if (640..=8192).contains(&req_w)
        && (480..=8192).contains(&req_h)
        && req_w % 2 == 0
        && req_h % 2 == 0
    {
        let _ = helper.commands.send(format!("resize {req_w} {req_h}"));
    }
    let _ = helper.commands.send("list".to_owned());
    let (connection, mut control) = session.split();

    // 文件服务：在独立任务里接受客户端打开的双向流，每条流处理一次文件操作。
    // 收件目录在连接建立时确定，会话结束后任务自动因 connection 关闭而退出。
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let inbox = home.join("Downloads/wmr-incoming");
    let file_conn = connection.clone();
    tokio::spawn(async move {
        file_service::run(file_conn, inbox).await;
    });

    let mut frames = helper.frames.clone();
    let mut clips = helper.clips.subscribe();
    let mut audio = helper.audio.subscribe();
    let mut displays = helper.displays.clone();
    let initial_displays = displays.borrow_and_update().clone();
    if !initial_displays.is_empty() {
        let _ = control
            .send_control(&Message::Displays(initial_displays))
            .await;
    }
    let mut cursor = helper.cursor.clone();
    let initial_cursor = cursor.borrow_and_update().clone();
    if let Some(shape) = initial_cursor {
        let _ = control.send_control(&Message::Cursor(shape)).await;
    }

    // 屏幕静止时 ScreenCaptureKit 不出帧，新连接会一直黑屏；先补发缓存里的最后一帧
    let mut video_gate = VideoGate::new();
    let cached = frames.borrow().clone();
    if let Some(data) = cached {
        if let Ok((header, payload)) = FrameHeader::decode(&data) {
            // 缓存帧若是 P 帧：客户端会因等待关键帧而忽略它；这里只记下序号，
            // 后面第一个关键帧再放行。
            let _ = video_gate.check(&header);
            let _ = transport::send_frame(&connection, &header, payload).await;
        }
    }
    // 握手完成后再要一个关键帧：连接时那次请求可能早在客户端就绪前就被消耗了。
    let _ = helper.commands.send("keyframe".to_owned());

    // 助手因改分辨率 exec 重启后会丢观众数：每个会话每 2 秒重发一次，幂等。
    let mut viewer_tick = tokio::time::interval(std::time::Duration::from_secs(2));
    viewer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = viewer_tick.tick() => {
                let count = VIEWERS.load(Ordering::SeqCst);
                let _ = helper.commands.send(format!("viewers {count}"));
            }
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
                    // 帧通道只保留最新一帧：会话循环稍慢就会丢掉中间的 P 帧。
                    // 发出去一个断了参考链的 P 帧，客户端会解码失败并冻结到下个关键帧，
                    // 所以按 frame_id 检查连续性，断链时先跳过 P 帧并主动要一个关键帧。
                    match video_gate.check(&header) {
                        GateDecision::Send => {}
                        GateDecision::SkipRequestKeyframe => {
                            eprintln!("[session] 视频帧不连续（落后丢帧），跳到下一个关键帧");
                            let _ = helper.commands.send("keyframe".to_owned());
                            continue;
                        }
                        GateDecision::Skip => continue,
                    }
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
                match clip {
                    Ok(clip) => {
                        eprintln!(
                            "[clip] 转发剪贴板给客户端（{:?} {} 字节）",
                            clip.format,
                            clip.data.len()
                        );
                        let _ = control.send_control(&Message::Clipboard(clip)).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            changed = displays.changed() => {
                if changed.is_err() {
                    break;
                }
                let list = displays.borrow_and_update().clone();
                let _ = control.send_control(&Message::Displays(list)).await;
            }
            changed = cursor.changed() => {
                if changed.is_err() {
                    break;
                }
                let shape = cursor.borrow_and_update().clone();
                if let Some(shape) = shape {
                    let _ = control.send_control(&Message::Cursor(shape)).await;
                }
            }
            message = control.recv_control() => {
                let message = message?;
                match message {
                    Message::Input(event) => apply_input(event, preset, &mut held)?,
                    Message::Clipboard(clip) => {
                        eprintln!(
                            "收到剪贴板：{:?} {} 字节",
                            clip.format,
                            clip.data.len()
                        );
                        if matches!(
                            clip.format,
                            proto::ClipFormat::Utf8 | proto::ClipFormat::Png
                        ) {
                            use base64::Engine;
                            let encoded =
                                base64::engine::general_purpose::STANDARD.encode(&clip.data);
                            let _ = helper
                                .commands
                                .send(format!("clip {} {encoded}", clip.format.to_wire()));
                        }
                    }
                    Message::ResizeVirtualDisplay { width, height } => {
                        if (640..=8192).contains(&width)
                            && (480..=8192).contains(&height)
                            && width % 2 == 0
                            && height % 2 == 0
                        {
                            eprintln!("客户端请求虚拟屏分辨率：{width}x{height}");
                            let _ = helper.commands.send(format!("resize {width} {height}"));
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
        InputEvent::CapsLock { on } => {
            held.commands
                .send(format!("caps {}", if on { 1 } else { 0 }))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_header(frame_id: u64, keyframe: bool) -> FrameHeader {
        FrameHeader {
            kind: FrameKind::Video,
            frame_id,
            capture_ts_us: 0,
            width: 1280,
            height: 768,
            keyframe,
        }
    }

    #[test]
    fn video_gate_passes_contiguous_frames() {
        let mut gate = VideoGate::new();
        assert_eq!(gate.check(&video_header(1, true)), GateDecision::Send);
        assert_eq!(gate.check(&video_header(2, false)), GateDecision::Send);
        assert_eq!(gate.check(&video_header(3, false)), GateDecision::Send);
    }

    #[test]
    fn video_gate_skips_after_gap_until_keyframe() {
        let mut gate = VideoGate::new();
        assert_eq!(gate.check(&video_header(1, true)), GateDecision::Send);
        // 帧 2 被 watch 通道覆盖丢失：帧 3 的参考链已断。
        assert_eq!(
            gate.check(&video_header(3, false)),
            GateDecision::SkipRequestKeyframe
        );
        // 之后的 P 帧继续跳过，且不重复请求。
        assert_eq!(gate.check(&video_header(4, false)), GateDecision::Skip);
        assert_eq!(gate.check(&video_header(5, false)), GateDecision::Skip);
        // 关键帧恢复放行，随后又连续。
        assert_eq!(gate.check(&video_header(6, true)), GateDecision::Send);
        assert_eq!(gate.check(&video_header(7, false)), GateDecision::Send);
    }

    #[test]
    fn video_gate_waits_for_first_keyframe_and_ignores_non_video() {
        let mut gate = VideoGate::new();
        // 新会话拿到的缓存帧是 P 帧：不放行，请求关键帧。
        assert_eq!(
            gate.check(&video_header(10, false)),
            GateDecision::SkipRequestKeyframe
        );
        let still = FrameHeader {
            kind: FrameKind::Still,
            ..video_header(1, true)
        };
        assert_eq!(gate.check(&still), GateDecision::Send);
        assert_eq!(gate.check(&video_header(11, true)), GateDecision::Send);
        // 编码器重建后 frame_id 回到 1：关键帧直接放行并重置序号。
        assert_eq!(gate.check(&video_header(1, true)), GateDecision::Send);
        assert_eq!(gate.check(&video_header(2, false)), GateDecision::Send);
    }

    #[test]
    fn cursor_shape_payload_decodes() {
        let header = FrameHeader {
            kind: FrameKind::Cursor,
            frame_id: 0,
            capture_ts_us: 0,
            width: 28,
            height: 40,
            keyframe: false,
        };
        let mut body = vec![0, 5, 0, 5];
        body.extend_from_slice(&[0x89, b'P', b'N', b'G']);
        let shape = decode_cursor_shape(&header, &body).expect("解析光标");
        assert_eq!((shape.width, shape.height), (28, 40));
        assert_eq!((shape.hotspot_x, shape.hotspot_y), (5, 5));
        assert_eq!(shape.png, vec![0x89, b'P', b'N', b'G']);
        assert!(decode_cursor_shape(&header, &[0, 5]).is_err());
        let still = FrameHeader {
            kind: FrameKind::Video,
            ..header
        };
        assert!(decode_cursor_shape(&still, &body).is_err());
    }

    #[test]
    fn display_list_payload_decodes() {
        let payload = [
            2u8, 0, 0x07, 0x80, 0x04, 0x38, 1, 1, 0x0A, 0x00, 0x05, 0xA0, 0,
        ];
        let list = decode_display_list(&payload).expect("解析显示器列表");
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].index, list[0].width, list[0].height, list[0].main),
            (0, 1920, 1080, true)
        );
        assert_eq!(
            (list[1].index, list[1].width, list[1].height, list[1].main),
            (1, 2560, 1440, false)
        );
        assert!(decode_display_list(&[]).is_err());
        assert!(decode_display_list(&[1, 0, 1]).is_err());
    }

    fn parse(extra: &[&str]) -> Result<Options> {
        Options::parse_from(
            PathBuf::from("/Users/test"),
            ["--helper", "/helper"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(str::to_owned),
        )
    }

    fn held_state() -> (HeldState, std_mpsc::Receiver<String>) {
        let (commands, received) = std_mpsc::channel();
        (HeldState::new(commands), received)
    }

    /// 多客户端同时操作：两个会话各自记账，互不干扰。
    #[test]
    fn two_sessions_release_only_their_own_keys() {
        let (mut first, received_first) = held_state();
        let (mut second, received_second) = held_state();
        first.key(55, true).unwrap();
        second.key(8, true).unwrap();
        drop(first);
        // 第一个会话断开只抬起自己的键，不能碰第二个会话的键。
        assert_eq!(
            received_first.try_iter().collect::<Vec<_>>(),
            ["vk 55 1", "vk 55 0"]
        );
        assert_eq!(received_second.try_iter().collect::<Vec<_>>(), ["vk 8 1"]);
        second.key(8, false).unwrap();
        assert_eq!(received_second.try_iter().collect::<Vec<_>>(), ["vk 8 0"]);
    }

    #[test]
    fn held_drop_releases_only_remaining_keys_and_supported_buttons() {
        let (mut held, received) = held_state();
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
        let commands = held.commands.clone();
        drop(held);
        // 清理命令全部进入同一 FIFO，后续会话的按键只能排在其后。
        let mut next_held = HeldState::new(commands);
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
        let (mut held, received) = held_state();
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
        let (mut held, received) = held_state();
        let result: Result<()> = (move || {
            held.key(8, true)?;
            bail!("模拟会话错误")
        })();
        assert!(result.is_err());
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["vk 8 1", "vk 8 0"]
        );

        let (mut held, received) = held_state();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            held.button(MouseButton::Middle, true).unwrap();
            panic!("模拟会话 panic");
        }));
        assert!(result.is_err());
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["mclick 1", "mclick 0"]
        );
    }

    #[tokio::test]
    async fn held_state_cleans_up_when_task_is_cancelled() {
        let (mut held, received) = held_state();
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
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["vk 55 1", "click 1", "vk 55 0", "click 0"]
        );
    }

    #[test]
    fn held_state_cleans_up_when_unpolled_future_is_dropped() {
        let (held, received) = held_state();
        let future = async move { drop(held) };
        drop(future);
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
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256(b""),
            decode_hex::<32>("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
                .unwrap()
        );
        assert_eq!(
            sha256(b"abc"),
            decode_hex::<32>("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .unwrap()
        );
        // 跨块与多块填充
        assert_eq!(
            sha256(&[b'a'; 64]),
            decode_hex::<32>("ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb")
                .unwrap()
        );
        assert_eq!(
            sha256(&[b'a'; 100]),
            decode_hex::<32>("2816597888e4a0d3a36b82b83316ab32680eb8f00f8cd3b904d681246d285a0e")
                .unwrap()
        );
    }

    #[test]
    fn password_hash_uses_salt_hex_ascii_bytes() {
        // 与 scripts/mac/set-password.sh 完全一致：
        // printf '%s' "$salt$password" | shasum -a 256
        let expected =
            decode_hex::<32>("9f0232b35786d12e7b0eed22788c04ded3345531aacdc1a2bebf9437da71133a")
                .unwrap();
        assert_eq!(
            sha256(b"00112233445566778899aabbccddeeffpassword123"),
            expected
        );
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "win-mac-remote-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn password_file_roundtrip_and_mismatch() {
        let dir = temp_dir("password");
        std::fs::create_dir_all(&dir).unwrap();
        // 旧格式：只有 salt:hash，不校验用户名。
        std::fs::write(
            dir.join("password"),
            "00112233445566778899aabbccddeeff:9f0232b35786d12e7b0eed22788c04ded3345531aacdc1a2bebf9437da71133a\n",
        )
        .unwrap();
        let check = read_password_file(&dir).unwrap().expect("应读到密码");
        assert!(check.verify("anyone", "password123"));
        assert!(!check.verify("anyone", "password124"));
        assert!(!check.verify("anyone", ""));

        // 新格式：username:salt:hash，用户名也必须匹配。
        std::fs::write(
            dir.join("password"),
            "macuser:00112233445566778899aabbccddeeff:9f0232b35786d12e7b0eed22788c04ded3345531aacdc1a2bebf9437da71133a\n",
        )
        .unwrap();
        let check = read_password_file(&dir).unwrap().expect("应读到密码");
        assert!(check.verify("macuser", "password123"));
        assert!(!check.verify("other", "password123"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_or_malformed_password_file_is_reported_without_content() {
        let dir = temp_dir("password-bad");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_password_file(&dir).unwrap().is_none());

        for content in [
            "not-a-pair",
            "secret:zz",
            "zz:00",
            "a:b:c:d",
            ":00112233445566778899aabbccddeeff:00",
        ] {
            std::fs::write(dir.join("password"), content).unwrap();
            let error = match read_password_file(&dir) {
                Err(error) => error.to_string(),
                Ok(_) => panic!("格式错误必须报错"),
            };
            assert!(error.contains("格式错误"), "{error}");
            assert!(!error.contains("secret"), "错误信息不能带文件内容：{error}");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn wrong_password_closes_without_input() {
        let server_id = Identity::generate("mac-agent").unwrap();
        let client_id = Identity::generate("win-client").unwrap();
        let endpoint =
            transport::server_endpoint_open(&server_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();

        let (commands, received) = std_mpsc::channel();
        let (_frame_tx, frames) = watch::channel::<Option<Arc<Vec<u8>>>>(None);
        let (clips, _) = tokio::sync::broadcast::channel::<proto::ClipboardData>(8);
        let (audio, _) = tokio::sync::broadcast::channel::<Arc<Vec<u8>>>(8);
        let (_status_tx, status) = watch::channel(StatusReport::Ok);
        let (_displays_tx, displays) = watch::channel(Vec::new());
        let (_cursor_tx, cursor) = watch::channel(None);
        let handle = HelperHandle {
            commands: commands.clone(),
            frames,
            clips,
            audio,
            status,
            displays,
            cursor,
        };

        let held = HeldState::new(commands);
        let check = PasswordCheck {
            username: None,
            salt_hex_ascii: *b"00112233445566778899aabbccddeeff",
            expected: decode_hex::<32>(
                "9f0232b35786d12e7b0eed22788c04ded3345531aacdc1a2bebf9437da71133a",
            )
            .unwrap(),
        };

        let server = tokio::spawn(async move {
            let session = transport::accept(&endpoint).await.unwrap();
            handle_session(session, handle, 1920, 1080, AuthMode::Password(check), held)
                .await
                .unwrap();
        });

        let client_endpoint = transport::client_endpoint().unwrap();
        let (mut session, _) = transport::connect_tofu(&client_endpoint, addr, &client_id)
            .await
            .unwrap();
        session
            .send_control(&Message::Hello(proto::Hello {
                protocol_version: PROTOCOL_VERSION,
                preset: 0,
                supports_444: false,
                request_width: 1920,
                request_height: 1080,
                client_name: "win-client".to_owned(),
                username: "tester".to_owned(),
                password: "wrong-password".to_owned(),
            }))
            .await
            .unwrap();

        match session.recv_control().await.unwrap() {
            Message::Welcome(welcome) => {
                assert_eq!(welcome.status, StatusReport::WrongPassword);
                assert_eq!((welcome.screen_width, welcome.screen_height), (1920, 1080));
            }
            other => panic!("期望 WrongPassword 的 Welcome，实际 {other:?}"),
        }
        let closed =
            tokio::time::timeout(std::time::Duration::from_secs(5), session.recv_control())
                .await
                .expect("等待关闭不应超时");
        assert!(closed.is_err(), "密码错误后必须关闭连接");

        server.await.unwrap();
        assert!(
            received.try_iter().next().is_none(),
            "认证通过前不能注入任何输入"
        );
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
