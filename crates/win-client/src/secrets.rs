//! 密码存进系统凭据管理器（Windows Credential Manager），地址簿里不再落明文。
//!
//! 凭据以“服务名 + 设备地址”为键；地址簿只保留用户名与 `remember_password` 标记。
//! 读写失败时返回错误，由调用方决定是否退回内存中的明文。

use keyring::Entry;

const SERVICE: &str = "win-mac-remote";

fn entry(addr: &str) -> Result<Entry, String> {
    Entry::new(SERVICE, addr).map_err(|error| format!("无法访问系统凭据：{error}"))
}

/// 保存（或覆盖）某台设备的密码；空密码视为删除。
pub fn store(addr: &str, password: &str) -> Result<(), String> {
    if password.is_empty() {
        return delete(addr);
    }
    entry(addr)?
        .set_password(password)
        .map_err(|error| format!("保存密码失败：{error}"))
}

/// 读取密码；没有保存过或读取失败时返回 None。
pub fn load(addr: &str) -> Option<String> {
    entry(addr)
        .ok()?
        .get_password()
        .ok()
        .filter(|password| !password.is_empty())
}

/// 删除已保存的密码；本来就没有时也算成功。
pub fn delete(addr: &str) -> Result<(), String> {
    match entry(addr)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!("删除密码失败：{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机验证：写入、读回、删除都走系统凭据管理器。
    #[test]
    fn store_load_delete_roundtrip() {
        let addr = "keyring-roundtrip-test";
        let _ = delete(addr);
        if let Err(error) = store(addr, "pw-123") {
            eprintln!("系统凭据不可用，跳过：{error}");
            return;
        }
        assert_eq!(load(addr).as_deref(), Some("pw-123"));
        delete(addr).expect("删除应成功");
        assert!(load(addr).is_none());
    }
}
