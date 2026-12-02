//! 地址簿：保存机器名称、地址、指纹与（可选的）密码。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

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

    /// 列表里显示的名称：没填名称时用地址。
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.addr
        } else {
            &self.name
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct HostBook {
    #[serde(default)]
    pub hosts: Vec<Host>,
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
        assert_eq!(host.label(), "192.168.1.5:40443");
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
