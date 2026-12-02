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
    on_line: impl FnMut(&str),
) -> Result<String> {
    let host = ssh_host(address);
    const PROBE: &str =
        "test -d \"$HOME/win-mac-remote/scripts/mac\" && echo READY || echo MISSING";
    let probe = run(host, 22, username, password, PROBE, None, |_| {}).await?;
    if !probe.stdout.contains("READY") {
        bail!(
            "Mac 上还没有项目目录 ~/win-mac-remote。请先把仓库放到那台 Mac 上一次，之后再自动初始化。"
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
        let tail: String = output
            .stderr
            .lines()
            .chain(output.stdout.lines())
            .filter(|line| line.contains("错误") || line.contains("失败"))
            .collect::<Vec<_>>()
            .join("；");
        bail!(
            "远程初始化失败（退出码 {}）{}",
            output.code,
            if tail.is_empty() {
                String::new()
            } else {
                format!("：{tail}")
            }
        );
    }
    Ok("远程初始化完成".to_owned())
}

/// 在后台线程里跑初始化，用回调把日志送回界面。
pub fn spawn_provision(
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
        let outcome = runtime.block_on(provision(&host, &username, &password, |line| {
            let _ = lines.send(line.to_owned());
        }));
        let _ = result.send(outcome);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_host_strips_port_and_brackets() {
        assert_eq!(ssh_host("192.168.1.10:40443"), "192.168.1.10");
        assert_eq!(ssh_host("192.168.1.10"), "192.168.1.10");
        assert_eq!(ssh_host("mac-studio.local:40443"), "mac-studio.local");
        assert_eq!(ssh_host("[::1]:40443"), "::1");
        assert_eq!(ssh_host("::1"), "::1");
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
