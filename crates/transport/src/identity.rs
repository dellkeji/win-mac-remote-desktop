//! 身份与指纹。
//!
//! 不用 CA：两端各自生成自签证书，靠 SHA-256 指纹互相固定，和 SSH 的 known_hosts
//! 是同一套思路。Mac 端把允许连接的客户端指纹写进 `authorized_clients`，
//! 客户端把每台 Mac 的指纹写进 `devices.toml`。

use std::fmt;

use anyhow::{anyhow, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

/// 证书 SHA-256 指纹。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn of_cert(cert: &CertificateDer<'_>) -> Self {
        let digest = Sha256::digest(cert.as_ref());
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Self(bytes)
    }

    /// 小写十六进制，不带分隔符，便于写进配置文件。
    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    /// 接受冒号分隔或连续的十六进制。
    pub fn parse_hex(text: &str) -> Result<Self> {
        let cleaned: String = text
            .chars()
            .filter(|c| !matches!(c, ':' | ' ' | '\n' | '\r' | '\t'))
            .collect();
        if cleaned.len() != 64 {
            return Err(anyhow!(
                "指纹应为 64 个十六进制字符，实际 {} 个",
                cleaned.len()
            ));
        }
        let mut bytes = [0u8; 32];
        for (index, chunk) in cleaned.as_bytes().chunks(2).enumerate() {
            let part = std::str::from_utf8(chunk).context("指纹包含非 ASCII 字符")?;
            bytes[index] = u8::from_str_radix(part, 16)
                .with_context(|| format!("指纹第 {index} 个字节不是合法十六进制"))?;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.to_hex())
    }
}

/// 本端身份：自签证书 + 私钥。
///
/// 私钥类型本身不实现 Clone，这里按 DER 重新构造一份，供多个连接线程各自持有。
pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    fingerprint: Fingerprint,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            cert: self.cert.clone(),
            key: PrivatePkcs8KeyDer::from(self.key.secret_pkcs8_der().to_vec()),
            fingerprint: self.fingerprint,
        }
    }
}

impl Identity {
    pub fn generate(common_name: &str) -> Result<Self> {
        let certified = rcgen::generate_simple_self_signed(vec![common_name.to_owned()])
            .context("生成自签证书失败")?;
        let cert = certified.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der());
        let fingerprint = Fingerprint::of_cert(&cert);
        Ok(Self {
            cert,
            key,
            fingerprint,
        })
    }

    pub fn cert(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    pub fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// 证书 DER，用于落盘。
    pub fn cert_der(&self) -> &[u8] {
        self.cert.as_ref()
    }

    /// PKCS#8 私钥 DER，用于落盘。注意不要提交到仓库。
    pub fn key_der(&self) -> &[u8] {
        self.key.secret_pkcs8_der()
    }

    /// 从落盘的 DER 恢复身份。
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> Result<Self> {
        let cert = CertificateDer::from(cert_der);
        let key = PrivatePkcs8KeyDer::from(key_der);
        let fingerprint = Fingerprint::of_cert(&cert);
        Ok(Self {
            cert,
            key,
            fingerprint,
        })
    }

    /// 从目录加载身份，不存在则生成并写入（权限 0600）。
    pub fn load_or_create(dir: &std::path::Path) -> Result<Self> {
        let cert_path = dir.join("identity.cert.der");
        let key_path = dir.join("identity.key.der");
        if cert_path.exists() && key_path.exists() {
            let cert = std::fs::read(&cert_path).context("读取证书失败")?;
            let key = std::fs::read(&key_path).context("读取私钥失败")?;
            return Self::from_der(cert, key);
        }

        let identity = Self::generate("win-mac-remote")?;
        std::fs::create_dir_all(dir).context("创建配置目录失败")?;
        std::fs::write(&cert_path, identity.cert_der()).context("写入证书失败")?;
        std::fs::write(&key_path, identity.key_der()).context("写入私钥失败")?;
        restrict_permissions(&key_path);
        Ok(identity)
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &std::path::Path) {}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity({})", self.fingerprint.to_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_hex_roundtrip() {
        let identity = Identity::generate("test").expect("生成身份失败");
        let hex = identity.fingerprint().to_hex();
        assert_eq!(hex.len(), 64);
        let parsed = Fingerprint::parse_hex(&hex).expect("解析指纹失败");
        assert_eq!(parsed, identity.fingerprint());
    }

    #[test]
    fn fingerprint_accepts_colon_separated_form() {
        let identity = Identity::generate("test").expect("生成身份失败");
        let hex = identity.fingerprint().to_hex();
        let colonized = hex
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap().to_owned())
            .collect::<Vec<_>>()
            .join(":");
        let parsed = Fingerprint::parse_hex(&colonized).expect("解析指纹失败");
        assert_eq!(parsed, identity.fingerprint());
    }

    #[test]
    fn different_identities_have_different_fingerprints() {
        let a = Identity::generate("a").expect("生成失败");
        let b = Identity::generate("b").expect("生成失败");
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn invalid_fingerprint_is_rejected() {
        assert!(Fingerprint::parse_hex("").is_err());
        assert!(Fingerprint::parse_hex("zz").is_err());
        assert!(Fingerprint::parse_hex(&"0".repeat(63)).is_err());
    }
}
