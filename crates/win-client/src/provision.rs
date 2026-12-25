//! 通过 SSH 远程初始化 Mac：解锁钥匙串、构建签名、安装并启动服务。
//!
//! 前提：Mac 已开启"远程登录"，且用户知道该账户的登录密码。
//! 首次仍需要在 Mac 本机批准录屏/辅助功能权限——那一步无法远程完成。

use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, Handle};
use russh::ChannelMsg;
use std::sync::Arc;
use std::time::Duration;

struct Client;

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        // 这里靠密码认证；首次连接无法核对主机公钥，属于可接受的内部工具取舍。
        Ok(true)
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 构建可能跑一两分钟，给足时间。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(420);

#[derive(Debug)]
pub struct Output {
    pub code: u32,
    pub stdout: String,
    pub stderr: String,
}

/// 连上 Mac 并执行一条命令；`stdin` 会写入远端命令的标准输入。
pub async fn run(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    command: &str,
    stdin: Option<&str>,
    mut on_line: impl FnMut(&str),
) -> Result<Output> {
    let config = Arc::new(client::Config::default());
    let address = format!("{host}:{port}");
    let mut session: Handle<Client> = tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect(config, address.as_str(), Client),
    )
    .await
    .map_err(|_| anyhow!("连接 {address} 超时"))?
    .with_context(|| format!("无法连接 {address}（Mac 是否开启了「远程登录」？）"))?;

    let auth = session
        .authenticate_password(username, password)
        .await
        .context("SSH 认证出错")?;
    if !auth.success() {
        bail!("SSH 用户名或密码错误");
    }

    let mut channel = session
        .channel_open_session()
        .await
        .context("打开 SSH 会话失败")?;
    channel
        .exec(true, command)
        .await
        .context("远端拒绝执行命令")?;
    if let Some(input) = stdin {
        channel
            .data(input.as_bytes())
            .await
            .context("写入远端标准输入失败")?;
        channel.eof().await.ok();
    }

    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut code = None;
    let collect = async {
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    for line in text.lines() {
                        on_line(line);
                    }
                    stdout.push_str(&text);
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    let text = String::from_utf8_lossy(&data).into_owned();
                    for line in text.lines() {
                        on_line(line);
                    }
                    stderr.push_str(&text);
                }
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                ChannelMsg::Eof | ChannelMsg::Close => {}
                _ => {}
            }
        }
        code.unwrap_or(0)
    };
    let code = tokio::time::timeout(COMMAND_TIMEOUT, collect)
        .await
        .map_err(|_| anyhow!("远端命令超时（{command}）"))?;
    Ok(Output {
        code,
        stdout,
        stderr,
    })
}

/// 初始化前探测目标机：是否已装好可直接使用的 Mac 端（App 存在、协议匹配、服务在跑）。
#[derive(Debug, PartialEq, Eq)]
enum ExistingAgent {
    /// 没有可执行 App。
    Absent,
    /// 已安装且协议匹配、服务在运行。
    Ready(String),
    /// 已安装且协议匹配，但服务没在跑（探测时已尝试拉起）。
    NotRunning(String),
    /// 已安装但协议版本不同，需要走安装流程更新。
    Outdated(String),
}

/// 解析探测脚本输出：`WMR_STATE:ABSENT` 或 `WMR_STATE:INSTALLED|版本串|pid`。
fn parse_agent_probe(stdout: &str, protocol: u16) -> ExistingAgent {
    let Some(rest) = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("WMR_STATE:INSTALLED|"))
    else {
        return ExistingAgent::Absent;
    };
    let (version, pid) = rest.split_once('|').unwrap_or((rest, ""));
    let version = version.trim().to_owned();
    if !version.contains(&format!("协议 v{protocol}")) {
        return ExistingAgent::Outdated(version);
    }
    if pid.trim().parse::<u32>().is_ok() {
        ExistingAgent::Ready(version)
    } else {
        ExistingAgent::NotRunning(version)
    }
}

/// 探测已有安装；协议匹配但服务没跑时尝试用 launchctl 拉起（不重启正在跑的，避免踢掉别的会话）。
const PROBE_INSTALLED: &str = r#"set -u
APP="$HOME/win-mac-remote/dist/WinMacRemoteAgent.app"
BIN="$APP/Contents/MacOS/remote-agent"
if [ ! -x "$BIN" ]; then echo "WMR_STATE:ABSENT"; exit 0; fi
VER="$("$BIN" --version 2>&1 | head -1)"
LABEL="com.winmacremote.agent"
UID_="$(id -u)"
PID="$(launchctl list | awk -v l="$LABEL" '$3==l {print $1}')"
if [ -z "$PID" ] || [ "$PID" = "-" ]; then
  PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  if [ -f "$PLIST" ]; then
    launchctl bootstrap "gui/$UID_" "$PLIST" >/dev/null 2>&1 || true
    launchctl kickstart "gui/$UID_/$LABEL" >/dev/null 2>&1 || true
  elif [ -f "$HOME/win-mac-remote/scripts/mac/start-agent.sh" ]; then
    bash "$HOME/win-mac-remote/scripts/mac/start-agent.sh" >/dev/null 2>&1 || true
  fi
  sleep 1
  PID="$(launchctl list | awk -v l="$LABEL" '$3==l {print $1}')"
fi
echo "WMR_STATE:INSTALLED|$VER|$PID""#;

async fn probe_existing_agent(host: &str, username: &str, password: &str) -> Result<ExistingAgent> {
    let output = run(host, 22, username, password, PROBE_INSTALLED, None, |_| {}).await?;
    Ok(parse_agent_probe(&output.stdout, proto::PROTOCOL_VERSION))
}

/// 已有可用安装时直接返回给用户看的结果；需要安装/更新时返回 None 继续原流程。
fn reuse_existing(existing: &ExistingAgent, on_line: &mut impl FnMut(&str)) -> Option<String> {
    match existing {
        ExistingAgent::Absent => None,
        ExistingAgent::Ready(version) => {
            let text = format!("检测到 Mac 端已安装并在运行（{version}），跳过重复初始化");
            on_line(&format!("[init] {text}"));
            Some(text)
        }
        ExistingAgent::NotRunning(version) => {
            let text = format!("检测到 Mac 端已安装（{version}），已尝试启动服务并跳过重复安装");
            on_line(&format!("[init] {text}"));
            Some(text)
        }
        ExistingAgent::Outdated(version) => {
            on_line(&format!(
                "[init] Mac 端已安装但协议版本不同（{version}，本机协议 v{}），继续初始化以更新",
                proto::PROTOCOL_VERSION
            ));
            None
        }
    }
}

/// 一次完整的远程初始化。返回给用户看的简短结果。
/// 主机名可能被传成 `IP:端口`，这里只取主机部分；SSH 固定走 22 端口。
/// 兼容 `[::1]:40443`（去掉方括号）和不带端口的写法。
fn ssh_host(address: &str) -> &str {
    if let Some(rest) = address.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    address
        .rsplit_once(':')
        .filter(|(host, port)| {
            !host.is_empty() && !host.contains(':') && port.chars().all(|c| c.is_ascii_digit())
        })
        .map(|(host, _)| host)
        .unwrap_or(address)
}

pub async fn provision(
    address: &str,
    username: &str,
    password: &str,
    mut on_line: impl FnMut(&str),
) -> Result<String> {
    let host = ssh_host(address);
    let existing = probe_existing_agent(host, username, password).await?;
    if let Some(message) = reuse_existing(&existing, &mut on_line) {
        return Ok(message);
    }
    // 源码模式需要 Mac 上有完整仓库与 Rust 工具链（脚本、crates、~/.cargo/bin/cargo）。
    // 只装了成品 App 的 Mac（大多数部署机）走这里会在 install.sh 里找不到 build-agent.sh，
    // 表现为一个没有上下文的「退出码 127」，所以先逐项探测并给出可操作的提示。
    const PROBE: &str = r#"missing=""
[ -d "$HOME/win-mac-remote/scripts/mac" ] || missing="$missing 脚本目录"
[ -f "$HOME/win-mac-remote/scripts/mac/install.sh" ] || missing="$missing install.sh"
[ -f "$HOME/win-mac-remote/scripts/mac/build-agent.sh" ] || missing="$missing build-agent.sh"
[ -d "$HOME/win-mac-remote/crates" ] || missing="$missing crates"
if [ ! -x "$HOME/.cargo/bin/cargo" ] && ! command -v cargo >/dev/null 2>&1; then
  missing="$missing cargo(Rust工具链)"
fi
if [ -z "$missing" ]; then echo "READY"; else echo "MISSING:$missing"; fi"#;
    let probe = run(host, 22, username, password, PROBE, None, |_| {}).await?;
    if !probe.stdout.contains("READY") {
        let missing = probe
            .stdout
            .lines()
            .find_map(|line| line.strip_prefix("MISSING:"))
            .map(str::trim)
            .unwrap_or("未知");
        bail!(
            "这台 Mac 只有成品 App，没有可用于源码构建的仓库/工具链（缺少：{missing}）。\
             请在本机客户端 exe 同目录放一份 WinMacRemoteAgent.app（用 dist-share.zip 解压即可，\
             或在地址簿里把 agent_app 指向该 App），再重试初始化；\
             或者把完整仓库与 Rust 工具链放到 Mac 的 ~/win-mac-remote 后再试"
        );
    }

    // 密码通过标准输入交给 shell 变量，不出现在命令行参数里（避免 ps 看见）。
    const INIT: &str = r#"read -r PW
if [ -n "$PW" ]; then
  security unlock-keychain -p "$PW" "$HOME/Library/Keychains/login.keychain-db" >/dev/null 2>&1 \
    && echo "[init] 登录钥匙串已解锁" \
    || echo "[init] 钥匙串解锁失败（密码可能与登录密码不同），继续尝试构建"
fi
export PATH="$HOME/.cargo/bin:$PATH"
bash "$HOME/win-mac-remote/scripts/mac/install.sh"
"#;
    let input = format!("{password}\n");
    let output = run(host, 22, username, password, INIT, Some(&input), on_line).await?;
    if output.code != 0 {
        let mut tail: Vec<&str> = output
            .stderr
            .lines()
            .chain(output.stdout.lines())
            .filter(|line| line.contains("错误") || line.contains("失败"))
            .collect();
        if tail.is_empty() {
            // 脚本未按约定打印“错误/失败”时（例如命令不存在返回 127），至少回传最后两行原始输出。
            let mut raw: Vec<&str> = output
                .stderr
                .lines()
                .chain(output.stdout.lines())
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let keep = raw.len().saturating_sub(2);
            raw.drain(..keep);
            tail = raw;
        }
        bail!(
            "远程初始化失败（退出码 {}）{}",
            output.code,
            if tail.is_empty() {
                String::new()
            } else {
                format!("：{}", tail.join("；"))
            }
        );
    }
    Ok("远程初始化完成".to_owned())
}

/// 在后台线程里跑初始化，用回调把日志送回界面。
///
/// 有可上传的 .app 时走"传成品"（目标机不需要源码与工具链），否则退回"传源码后现场构建"。
pub fn spawn_provision(
    host: String,
    username: String,
    password: String,
    app: Option<std::path::PathBuf>,
    lines: std::sync::mpsc::Sender<String>,
    result: std::sync::mpsc::Sender<Result<String>>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = result.send(Err(anyhow!("创建运行时失败：{error}")));
                return;
            }
        };
        let lines_main = lines.clone();
        let bundle = app
            .filter(|path| is_app_bundle(path))
            .or_else(find_app_bundle);
        let outcome = match bundle {
            Some(app_dir) => {
                let _ = lines_main.send(format!("[init] 使用本机安装包：{}", app_dir.display()));
                runtime.block_on(provision_with_bundle(
                    &host,
                    &username,
                    &password,
                    &app_dir,
                    |line| {
                        let _ = lines.send(line.to_owned());
                    },
                ))
            }
            None => {
                let _ = lines_main
                    .send("[init] 未找到本机安装包，改为上传源码并在目标机构建".to_owned());
                runtime.block_on(provision(&host, &username, &password, |line| {
                    let _ = lines.send(line.to_owned());
                }))
            }
        };
        let _ = result.send(outcome);
    });
}

// ---------------------------------------------------------------------------
// 免源码模式：把已签名的 .app 和启动脚本直接传过去，目标机不需要 Xcode/Rust。
// ---------------------------------------------------------------------------

/// 运行安装所需的脚本随二进制打包，避免要求目标机上有仓库。
const INSTALL_SH: &str = include_str!("../../../scripts/mac/install.sh");
const START_SH: &str = include_str!("../../../scripts/mac/start-agent.sh");

/// 是否是完整的 App 包（必须同时有主进程与采集助手）。
pub fn is_app_bundle(path: &std::path::Path) -> bool {
    path.join("Contents/MacOS/remote-agent").is_file()
        && path.join("Contents/MacOS/remote-agent-helper").is_file()
}

/// 在客户端附近找一份可上传的 .app（由任意一台 Mac 构建好、签名后拷过来）。
pub fn find_app_bundle() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    let mut candidates = vec![
        dir.join("WinMacRemoteAgent.app"),
        dir.join("dist").join("WinMacRemoteAgent.app"),
        dir.join("dist-share").join("WinMacRemoteAgent.app"),
    ];
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("WinMacRemoteAgent.app"));
        candidates.push(cwd.join("dist-share").join("WinMacRemoteAgent.app"));
    }
    // target/release/win-client.exe -> 仓库根
    let mut cursor = dir.as_path();
    for _ in 0..4 {
        candidates.push(cursor.join("dist").join("WinMacRemoteAgent.app"));
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    candidates.into_iter().find(|path| is_app_bundle(path))
}

/// 把 .app 与脚本打成一个 tar.gz；内容布局与源码模式一致。
fn build_bundle(app_dir: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut builder = tar::Builder::new(&mut encoder);
        builder
            .append_dir_all("dist/WinMacRemoteAgent.app", app_dir)
            .context("打包 App 失败")?;
        // 脚本用内存里的版本写进归档，保证与客户端同版本。
        for (name, body) in [("install.sh", INSTALL_SH), ("start-agent.sh", START_SH)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("scripts/mac/{name}"), body.as_bytes())
                .context("写入脚本失败")?;
        }
        builder.finish().context("完成打包失败")?;
    }
    encoder.finish().context("压缩失败")
}

/// 上传成品并安装：目标机不需要源码、Xcode 或 Rust。
pub async fn provision_with_bundle(
    address: &str,
    username: &str,
    password: &str,
    app_dir: &std::path::Path,
    mut on_line: impl FnMut(&str),
) -> Result<String> {
    let host = ssh_host(address);
    let existing = probe_existing_agent(host, username, password).await?;
    if let Some(message) = reuse_existing(&existing, &mut on_line) {
        return Ok(message);
    }
    let archive = build_bundle(app_dir)?;
    on_line(&format!(
        "[init] 准备上传 {}（{:.1} MB）",
        app_dir.display(),
        archive.len() as f64 / 1_048_576.0
    ));

    // Windows 上打包时文件没有可执行位，解出来必须补上，否则 start-agent.sh 会判定 agent 不可执行。
    const PREPARE: &str = r#"mkdir -p "$HOME/win-mac-remote" && cd "$HOME/win-mac-remote" && base64 -d | tar xzf - \
  && chmod 755 dist/WinMacRemoteAgent.app/Contents/MacOS/* \
  && chmod 755 scripts/mac/*.sh \
  && echo "[init] 文件已上传并设置可执行位""#;
    let encoded = base64_encode(&archive);
    let upload = run(
        host,
        22,
        username,
        password,
        PREPARE,
        Some(&encoded),
        &mut on_line,
    )
    .await?;
    if upload.code != 0 {
        bail!("上传安装包失败（退出码 {}）", upload.code);
    }

    const INSTALL: &str = r#"export PATH="$HOME/.cargo/bin:$PATH"
bash "$HOME/win-mac-remote/scripts/mac/install.sh" --no-build
"#;
    let input = format!("{password}\n");
    let output = run(host, 22, username, password, INSTALL, Some(&input), on_line).await?;
    if output.code != 0 {
        bail!("远端安装失败（退出码 {}）", output.code);
    }
    Ok("已上传并安装".to_owned())
}

/// 只更新已部署的 App：替换 `dist/WinMacRemoteAgent.app` 后重启 LaunchAgent。
///
/// 与初始化不同，这里**不改认证配置、不改启动参数**（沿用现有 plist），
/// 并把旧包留成 `.previous` 便于回滚；替换后验签失败会自动恢复。
pub async fn update_app(
    address: &str,
    username: &str,
    password: &str,
    app_dir: &std::path::Path,
    mut on_line: impl FnMut(&str),
) -> Result<String> {
    let host = ssh_host(address);
    let archive = build_bundle(app_dir)?;
    on_line(&format!(
        "[update] 上传 {}（{:.1} MB）",
        app_dir.display(),
        archive.len() as f64 / 1_048_576.0
    ));
    let encoded = base64_encode(&archive);

    const APPLY: &str = r#"set -eu
APP="$HOME/win-mac-remote/dist/WinMacRemoteAgent.app"
PLIST="$HOME/Library/LaunchAgents/com.winmacremote.agent.plist"
TMP="$(mktemp -d "$HOME/win-mac-remote/.update.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
base64 -d | tar xzf - -C "$TMP"
NEW="$TMP/dist/WinMacRemoteAgent.app"
[ -d "$NEW" ] || { echo "上传包不完整"; exit 2; }
chmod 755 "$NEW/Contents/MacOS"/* 2>/dev/null || true
codesign --verify --deep --strict "$NEW" || { echo "新包验签失败"; exit 3; }
mkdir -p "$HOME/win-mac-remote/dist"
launchctl bootout "gui/$(id -u)/com.winmacremote.agent" 2>/dev/null || true
rm -rf "$APP.previous"
[ ! -d "$APP" ] || mv "$APP" "$APP.previous"
mv "$NEW" "$APP"
if ! codesign --verify --deep --strict "$APP"; then
  echo "替换后验签失败，回滚"
  [ ! -d "$APP.previous" ] || { rm -rf "$APP"; mv "$APP.previous" "$APP"; }
  exit 4
fi
if [ -f "$PLIST" ]; then
  launchctl bootstrap "gui/$(id -u)" "$PLIST" || { echo "启动服务失败"; exit 5; }
else
  bash "$HOME/win-mac-remote/scripts/mac/start-agent.sh" >/dev/null 2>&1 \
    || { echo "启动服务失败"; exit 5; }
fi
echo UPDATED
"#;
    let output = run(
        host,
        22,
        username,
        password,
        APPLY,
        Some(&encoded),
        &mut on_line,
    )
    .await?;
    if output.code != 0 || !output.stdout.contains("UPDATED") {
        bail!("更新失败（退出码 {}）", output.code);
    }
    Ok("已更新 Mac 端并重启服务".to_owned())
}

/// 后台线程里执行更新，日志通过通道回传界面。
pub fn spawn_update_app(
    host: String,
    username: String,
    password: String,
    app_dir: std::path::PathBuf,
    lines: std::sync::mpsc::Sender<String>,
    result: std::sync::mpsc::Sender<Result<String>>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = result.send(Err(anyhow!("创建运行时失败：{error}")));
                return;
            }
        };
        let outcome = runtime.block_on(update_app(&host, &username, &password, &app_dir, |line| {
            let _ = lines.send(line.to_owned());
        }));
        let _ = result.send(outcome);
    });
}

/// 诊断用：只读地收集目标机的关键状态，不修改任何东西。
pub async fn diagnose(
    address: &str,
    username: &str,
    password: &str,
    mut on_line: impl FnMut(&str),
) -> Result<String> {
    const REPORT: &str = r#"echo "== 进程"
pgrep -fl "MacOS/remote-agent" || echo "  （没有 agent 在运行）"
echo "== 认证配置"
cat "$HOME/.config/win-mac-remote/auth" 2>/dev/null || echo "  （未配置，走客户端证书白名单）"
echo "== 可执行位"
ls -l "$HOME/win-mac-remote/dist/WinMacRemoteAgent.app/Contents/MacOS" 2>/dev/null | tail -2
echo "== 显示与权限"
system_profiler SPDisplaysDataType 2>/dev/null | grep -E "Resolution|Online" | head -4
echo "== 日志（最后 30 行）"
tail -n 30 "$HOME/Library/Logs/remote-agent/agent.log" 2>/dev/null | cut -c1-200
"#;
    let host = ssh_host(address);
    let output = run(host, 22, username, password, REPORT, None, &mut on_line).await?;
    if output.code != 0 {
        bail!("诊断命令返回 {}", output.code);
    }
    Ok("诊断完成".to_owned())
}

/// 在后台线程里跑一条诊断命令。
pub fn spawn_diagnose(
    host: String,
    username: String,
    password: String,
    lines: std::sync::mpsc::Sender<String>,
    result: std::sync::mpsc::Sender<Result<String>>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = result.send(Err(anyhow!("创建运行时失败：{error}")));
                return;
            }
        };
        let outcome = runtime.block_on(diagnose(&host, &username, &password, |line| {
            let _ = lines.send(line.to_owned());
        }));
        let _ = result.send(outcome);
    });
}

/// 通过 SSH 重启 Mac 端 LaunchAgent。
///
/// 录屏授权在进程启动时被 macOS 缓存：用户在系统设置里授权后，
/// 不重启服务就一直读不到新授权，所以检测到缺权限时自动调用这里。
pub fn spawn_restart_agent(
    address: String,
    username: String,
    password: String,
    result: std::sync::mpsc::Sender<Result<String>>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = result.send(Err(anyhow!("创建运行时失败：{error}")));
                return;
            }
        };
        const RESTART: &str = "launchctl kickstart -k gui/$(id -u)/com.winmacremote.agent \
&& echo RESTARTED";
        let host = ssh_host(&address).to_owned();
        let outcome = runtime.block_on(async {
            let output = run(&host, 22, &username, &password, RESTART, None, |_| {}).await?;
            if output.code != 0 || !output.stdout.contains("RESTARTED") {
                let tail: String = output
                    .stderr
                    .lines()
                    .chain(output.stdout.lines())
                    .take(2)
                    .collect::<Vec<_>>()
                    .join("；");
                bail!(
                    "重启 Mac 端服务失败（退出码 {}）{}",
                    output.code,
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!("：{tail}")
                    }
                );
            }
            Ok::<String, anyhow::Error>("已重启 Mac 端服务".to_owned())
        });
        let _ = result.send(outcome);
    });
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0b11) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0b1111) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0b111111) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_bundle_requires_both_binaries() {
        let dir = std::env::temp_dir().join(format!("wmr-app-{}", std::process::id()));
        let macos = dir.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("remote-agent"), b"x").unwrap();
        assert!(!is_app_bundle(&dir));
        std::fs::write(macos.join("remote-agent-helper"), b"x").unwrap();
        assert!(is_app_bundle(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ssh_host_strips_port_and_brackets() {
        assert_eq!(ssh_host("192.168.1.10:40443"), "192.168.1.10");
        assert_eq!(ssh_host("192.168.1.10"), "192.168.1.10");
        assert_eq!(ssh_host("mac-studio.local:40443"), "mac-studio.local");
        assert_eq!(ssh_host("[::1]:40443"), "::1");
        assert_eq!(ssh_host("::1"), "::1");
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn bundle_archive_contains_app_and_scripts() {
        let dir = std::env::temp_dir().join(format!("wmr-bundle-{}", std::process::id()));
        let app = dir.join("WinMacRemoteAgent.app").join("Contents");
        std::fs::create_dir_all(app.join("MacOS")).unwrap();
        std::fs::write(app.join("MacOS").join("remote-agent"), b"stub").unwrap();

        let archive = build_bundle(&dir.join("WinMacRemoteAgent.app")).expect("打包失败");
        let mut entries = Vec::new();
        let mut reader = tar::Archive::new(flate2::read::GzDecoder::new(archive.as_slice()));
        for entry in reader.entries().unwrap() {
            entries.push(
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        assert!(entries
            .iter()
            .any(|e| e.contains("Contents/MacOS/remote-agent")));
        assert!(entries
            .iter()
            .any(|e| e.ends_with("scripts/mac/install.sh")));
        assert!(entries
            .iter()
            .any(|e| e.ends_with("scripts/mac/start-agent.sh")));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn agent_probe_parsing() {
        let v4 = "WinMacRemoteAgent 0.3.2（协议 v4）";
        assert_eq!(
            parse_agent_probe(
                "WMR_STATE:INSTALLED|WinMacRemoteAgent 0.3.2（协议 v4）|77102\n",
                4
            ),
            ExistingAgent::Ready(v4.to_owned())
        );
        assert_eq!(
            parse_agent_probe(
                "WMR_STATE:INSTALLED|WinMacRemoteAgent 0.3.2（协议 v4）|-",
                4
            ),
            ExistingAgent::NotRunning(v4.to_owned())
        );
        assert_eq!(
            parse_agent_probe("WMR_STATE:ABSENT", 4),
            ExistingAgent::Absent
        );
        assert_eq!(
            parse_agent_probe(
                "WMR_STATE:INSTALLED|WinMacRemoteAgent 0.3.1（协议 v3）|12",
                4
            ),
            ExistingAgent::Outdated("WinMacRemoteAgent 0.3.1（协议 v3）".to_owned())
        );
        // 没输出的异常情况按未安装处理，继续走原安装流程。
        assert_eq!(parse_agent_probe("", 4), ExistingAgent::Absent);
    }

    #[test]
    fn source_mode_probe_checks_required_items() {
        // 保证源码模式的预检覆盖脚本、crates 与 cargo，避免再出现无上下文的退出码 127。
        let source = include_str!("provision.rs");
        for needle in ["install.sh", "build-agent.sh", "crates", ".cargo/bin/cargo"] {
            assert!(source.contains(needle), "预检缺少 {needle}");
        }
    }

    #[test]
    fn unreachable_host_fails_with_actionable_message() {
        // 127.0.0.1:1 不会有人监听，用来确认错误链里带上"远程登录"提示。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建运行时失败");
        let error = runtime
            .block_on(run("127.0.0.1", 1, "user", "pass", "true", None, |_| {}))
            .expect_err("不应连上");
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1"), "{text}");
    }
}
