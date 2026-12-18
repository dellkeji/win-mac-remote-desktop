//! 地址簿：保存机器名称、地址、指纹与（可选的）密码。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 服务默认端口：用户只需要输入机器地址，端口由程序补全。
pub const DEFAULT_PORT: u16 = 40443;

/// 把用户输入规范成 `主机:端口`。
///
/// 接受：`192.168.1.10`、`192.168.1.10:40443`、`mac-studio.local`、`[::1]`、`[::1]:40443`。
/// 没写端口就补默认端口；去掉两端空白和误输入的 `http://` 之类前缀。
/// 无法识别时返回错误说明，供界面直接显示。
pub fn normalize_address(input: &str) -> Result<String, String> {
    let mut text = input.trim();
    for prefix in [
        "tcp://", "udp://", "quic://", "http://", "https://", "ssh://",
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest;
        }
    }
    let text = text.trim_end_matches('/').trim();
    if text.is_empty() {
        return Err("请输入机器的 IP 地址".to_owned());
    }
    if text.chars().any(|c| c.is_whitespace()) {
        return Err("地址里不能有空格".to_owned());
    }

    // IPv6 带方括号：[::1] 或 [::1]:40443
    if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| "IPv6 地址缺少右方括号".to_owned())?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("不是有效的 IPv6 地址：{host}"));
        }
        return match tail.strip_prefix(':') {
            None if tail.is_empty() => Ok(format!("[{host}]:{DEFAULT_PORT}")),
            Some(port) => parse_port(port).map(|port| format!("[{host}]:{port}")),
            None => Err(format!("地址格式不对：{input}")),
        };
    }
    // 裸 IPv6（含多个冒号）：补方括号和默认端口
    if text.matches(':').count() > 1 {
        return match text.parse::<std::net::Ipv6Addr>() {
            Ok(_) => Ok(format!("[{text}]:{DEFAULT_PORT}")),
            Err(_) => Err("IPv6 地址请用方括号写成 [地址]:端口".to_owned()),
        };
    }

    let (host, port) = match text.split_once(':') {
        Some((host, port)) => (host, parse_port(port)?),
        None => (text, DEFAULT_PORT),
    };
    if host.is_empty() {
        return Err("缺少主机地址".to_owned());
    }
    let valid_host = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_');
    if !valid_host {
        return Err(format!("主机地址里有不能识别的字符：{host}"));
    }
    Ok(format!("{host}:{port}"))
}

fn parse_port(text: &str) -> Result<u16, String> {
    match text.parse::<u16>() {
        Ok(0) | Err(_) => Err(format!("端口应是 1–65535 的数字：{text}")),
        Ok(port) => Ok(port),
    }
}

/// 界面展示用的地址：默认端口不显示，用户只看到 IP/主机名。
pub fn display_address(addr: &str) -> String {
    // IPv6 形如 [::1]:40443
    if let Some(rest) = addr.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').unwrap_or("");
            if port.is_empty() || port == DEFAULT_PORT.to_string() {
                return format!("[{host}]");
            }
        }
        return addr.to_owned();
    }
    match addr.rsplit_once(':') {
        Some((host, port)) if port == DEFAULT_PORT.to_string() => host.to_owned(),
        _ => addr.to_owned(),
    }
}

/// 配置目录：与旧版客户端保持一致，避免换目录后本机身份变化、
/// 导致 Mac 端原有的客户端指纹授权失效。
pub fn config_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("win-mac-remote")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    /// `IP:端口` 形式。
    pub addr: String,
    /// 远程登录用户名；留空表示 Mac 端未启用账号认证。
    #[serde(default)]
    pub username: String,
    /// 首次连接后信任并记录的服务器证书指纹。
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// 记住的密码明文；仅在用户勾选"记住密码"时保存。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default)]
    pub remember_password: bool,
    /// 已成功执行过一次远程初始化（之后连接不再跑 SSH）。
    #[serde(default)]
    pub initialized: bool,
}

impl Host {
    pub fn new(name: String, addr: String) -> Self {
        Self {
            name,
            addr,
            username: String::new(),
            fingerprint: None,
            password: None,
            remember_password: false,
            initialized: false,
        }
    }

    /// 展示用地址（默认端口省略）。
    pub fn display_addr(&self) -> String {
        display_address(&self.addr)
    }

    /// 列表里显示的名称：没填名称时用地址。
    pub fn label(&self) -> String {
        if self.name.trim().is_empty() {
            self.display_addr()
        } else {
            self.name.clone()
        }
    }
}

/// 客户端本机偏好（与地址簿分开存，跨会话保留）。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Settings {
    /// 滚轮方向：false = Mac 风格（自然，默认）；true = Windows 风格（传统，方向相反）。
    #[serde(default)]
    pub wheel_windows: bool,
}

impl Settings {
    pub fn path() -> PathBuf {
        config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        match std::fs::read_to_string(Self::path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                eprintln!("本机设置格式错误，已忽略：{error}");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, &path)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct HostBook {
    #[serde(default)]
    pub hosts: Vec<Host>,
    /// 用户手动选择的 Mac 安装包路径；None = 按 exe 位置自动查找。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_app: Option<String>,
}

impl HostBook {
    pub fn path() -> PathBuf {
        config_dir().join("hosts.json")
    }

    pub fn load() -> Self {
        match std::fs::read_to_string(Self::path()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                eprintln!("地址簿格式错误，已忽略：{error}");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        // 先写临时文件再改名，避免中途失败留下半个地址簿。
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, &path)
    }

    /// 把地址簿里的明文密码迁到系统凭据管理器，返回迁移条数。
    ///
    /// 迁移失败时保留原明文，避免把用户的密码弄丢；调用方据此决定是否重写文件。
    pub fn migrate_plaintext_passwords(&mut self) -> usize {
        let mut moved = 0;
        for host in self.hosts.iter_mut() {
            let Some(password) = host.password.take() else {
                continue;
            };
            if password.is_empty() {
                continue;
            }
            match crate::secrets::store(&host.addr, &password) {
                Ok(()) => moved += 1,
                Err(error) => {
                    eprintln!("[secrets] 迁移 {} 的密码失败：{error}", host.addr);
                    host.password = Some(password);
                }
            }
        }
        moved
    }

    /// 按地址匹配更新已有条目，返回索引。
    pub fn upsert(&mut self, host: Host) -> usize {
        if let Some(index) = self.hosts.iter().position(|item| item.addr == host.addr) {
            self.hosts[index] = host;
            index
        } else {
            self.hosts.push(host);
            self.hosts.len() - 1
        }
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.hosts.len() {
            self.hosts.remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_hides_default_port_only() {
        assert_eq!(display_address("192.168.1.10:40443"), "192.168.1.10");
        assert_eq!(display_address("192.168.1.10:50000"), "192.168.1.10:50000");
        assert_eq!(display_address("mac.local:40443"), "mac.local");
        assert_eq!(display_address("[::1]:40443"), "[::1]");
        assert_eq!(display_address("[::1]:50000"), "[::1]:50000");
    }

    #[test]
    fn address_gets_default_port() {
        assert_eq!(
            normalize_address("192.168.1.10").unwrap(),
            "192.168.1.10:40443"
        );
        assert_eq!(
            normalize_address("  192.168.1.10  ").unwrap(),
            "192.168.1.10:40443"
        );
        assert_eq!(
            normalize_address("mac-studio.local").unwrap(),
            "mac-studio.local:40443"
        );
    }

    #[test]
    fn explicit_port_is_kept() {
        assert_eq!(
            normalize_address("192.168.1.10:40443").unwrap(),
            "192.168.1.10:40443"
        );
        assert_eq!(
            normalize_address("10.0.0.5:50000").unwrap(),
            "10.0.0.5:50000"
        );
    }

    #[test]
    fn scheme_prefix_and_trailing_slash_are_removed() {
        assert_eq!(
            normalize_address("quic://10.0.0.5/").unwrap(),
            "10.0.0.5:40443"
        );
        assert_eq!(
            normalize_address("http://10.0.0.5:50000").unwrap(),
            "10.0.0.5:50000"
        );
    }

    #[test]
    fn ipv6_is_supported_with_and_without_brackets() {
        assert_eq!(normalize_address("::1").unwrap(), "[::1]:40443");
        assert_eq!(normalize_address("[::1]").unwrap(), "[::1]:40443");
        assert_eq!(
            normalize_address("[fe80::1]:50000").unwrap(),
            "[fe80::1]:50000"
        );
    }

    #[test]
    fn bad_addresses_report_a_reason() {
        for bad in [
            "",
            "   ",
            "10.0.0.5:0",
            "10.0.0.5:99999",
            "10.0.0.5:abc",
            "a b",
            ":40443",
            "[::1",
            "ho$t",
        ] {
            assert!(normalize_address(bad).is_err(), "应拒绝：{bad:?}");
        }
    }

    #[test]
    fn upsert_replaces_same_address_and_keeps_order() {
        let mut book = HostBook::default();
        let first = book.upsert(Host::new("a".into(), "1.2.3.4:40443".into()));
        assert_eq!(first, 0);
        let mut updated = Host::new("b".into(), "1.2.3.4:40443".into());
        updated.fingerprint = Some("ff".into());
        let again = book.upsert(updated);
        assert_eq!(again, 0);
        assert_eq!(book.hosts.len(), 1);
        assert_eq!(book.hosts[0].name, "b");
        assert_eq!(book.hosts[0].fingerprint.as_deref(), Some("ff"));
    }

    #[test]
    fn label_falls_back_to_address() {
        let mut host = Host::new("   ".into(), "192.168.1.5:40443".into());
        assert_eq!(host.label(), "192.168.1.5");
        host.name = "工作室".into();
        assert_eq!(host.label(), "工作室");
    }

    #[test]
    fn round_trip_json() {
        let mut book = HostBook::default();
        let mut host = Host::new("m3".into(), "192.168.1.10:40443".into());
        host.remember_password = true;
        host.password = Some("secret".into());
        book.upsert(host);
        let text = serde_json::to_string(&book).expect("序列化失败");
        let back: HostBook = serde_json::from_str(&text).expect("反序列化失败");
        assert_eq!(back.hosts[0].password.as_deref(), Some("secret"));
        assert!(back.hosts[0].remember_password);
    }

    #[test]
    fn missing_optional_fields_are_accepted() {
        let book: HostBook = serde_json::from_str(r#"{"hosts":[{"name":"x","addr":"a:1"}]}"#)
            .expect("应能解析旧格式");
        assert!(book.hosts[0].fingerprint.is_none());
        assert!(!book.hosts[0].remember_password);
    }
}
