//! QUIC 传输层。
//!
//! - 两端各自生成自签证书，按 SHA-256 指纹互相固定（见 [`identity`]）
//! - 控制消息走一条可靠双向流，长度前缀分帧
//! - 视频帧每帧一条单向流，超过截止时间由调用方丢弃
//!
//! 不做中继与打洞：所有连接都是内网直连（局域网、跨网段、公司 VPN）。

pub mod files;
pub mod identity;
pub mod session;
pub mod verify;

pub use files::{Entry, CHUNK};
pub use identity::{Fingerprint, Identity};
pub use session::{recv_frame, send_frame, ControlChannel, Session};
pub use verify::{AllowListClientVerifier, PinnedServerVerifier};

use anyhow::{anyhow, Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::CertificateDer;
use std::net::SocketAddr;
use std::sync::{Arc, Once};
use std::time::Duration;

/// 协议标识，防止误连到同端口的其他服务。
const ALPN: &[u8] = b"win-mac-remote/1";

/// 空闲超时：断网后 20 秒内判定对端失联；5 秒心跳保活。
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEP_ALIVE: Duration = Duration::from_secs(5);

/// 同时存在的单向流上限（视频帧流短命，但要允许在途帧）。
const MAX_UNI_STREAMS: u32 = 256;

/// 只需在进程启动时调用一次；重复调用无副作用。
pub fn init_crypto() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_idle_timeout(Some(
            quinn::IdleTimeout::try_from(IDLE_TIMEOUT).expect("空闲超时取值非法"),
        ))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_concurrent_bidi_streams(8u32.into())
        .max_concurrent_uni_streams(MAX_UNI_STREAMS.into());
    Arc::new(config)
}

/// Mac 端：监听端口，只接受白名单里的客户端。
pub fn server_endpoint(
    identity: &Identity,
    allowed_clients: Vec<Fingerprint>,
    bind: SocketAddr,
) -> Result<quinn::Endpoint> {
    server_endpoint_with(
        identity,
        Arc::new(AllowListClientVerifier::new(allowed_clients)),
        bind,
    )
}

/// Mac 端：监听端口，TLS 不要求客户端证书。认证改由 `Hello.password` 承担。
pub fn server_endpoint_open(identity: &Identity, bind: SocketAddr) -> Result<quinn::Endpoint> {
    server_endpoint_with(identity, Arc::new(verify::OpenClientVerifier), bind)
}

fn server_endpoint_with(
    identity: &Identity,
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
    bind: SocketAddr,
) -> Result<quinn::Endpoint> {
    init_crypto();
    let mut tls = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert().clone()], identity.key())
        .context("构造服务端 TLS 配置失败")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let crypto = QuicServerConfig::try_from(tls).context("QUIC 服务端配置失败")?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport_config());
    quinn::Endpoint::server(config, bind)
        .with_context(|| format!("监听 {bind} 失败（端口是否被占用？）"))
}

/// Windows 客户端：绑定任意本地端口。
pub fn client_endpoint() -> Result<quinn::Endpoint> {
    init_crypto();
    quinn::Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0))).context("创建本地 UDP 端点失败")
}

/// 客户端连接 Mac。指纹不匹配会在握手中失败。
pub async fn connect(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    expected: Fingerprint,
    identity: &Identity,
) -> Result<Session> {
    init_crypto();
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier::new(expected)))
        .with_client_auth_cert(vec![identity.cert().clone()], identity.key())
        .context("构造客户端 TLS 配置失败")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let crypto = QuicClientConfig::try_from(tls).context("QUIC 客户端配置失败")?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport_config());

    let conn = endpoint
        .connect_with(config, addr, "remote-agent")
        .with_context(|| format!("连接 {addr} 失败"))?
        .await
        .map_err(|error| anyhow!("与 {addr} 握手失败：{error}"))?;
    let (send, recv) = conn.open_bi().await.context("打开控制通道失败")?;
    Ok(Session::new(conn, send, recv))
}

/// 客户端首次连接/密码认证：接受任意服务器证书，握手后返回对端指纹。
///
/// 调用方负责把返回的指纹与已记录的指纹比对（TOFU），或交给用户确认。
pub async fn connect_tofu(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    identity: &Identity,
) -> Result<(Session, Fingerprint)> {
    init_crypto();
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verify::AcceptAnyServerVerifier))
        .with_client_auth_cert(vec![identity.cert().clone()], identity.key())
        .context("构造 TOFU 客户端 TLS 配置失败")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let crypto = QuicClientConfig::try_from(tls).context("QUIC 客户端配置失败")?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport_config());

    let conn = endpoint
        .connect_with(config, addr, "remote-agent")
        .with_context(|| format!("连接 {addr} 失败"))?
        .await
        .map_err(|error| anyhow!("与 {addr} 握手失败：{error}"))?;

    let peer = conn
        .peer_identity()
        .ok_or_else(|| anyhow!("服务器未出示证书，无法记录指纹"))?;
    let certs = peer
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow!("服务器证书类型异常"))?;
    let leaf = certs
        .first()
        .ok_or_else(|| anyhow!("服务器证书链为空，无法记录指纹"))?;
    let fingerprint = Fingerprint::of_cert(leaf);

    let (send, recv) = conn.open_bi().await.context("打开控制通道失败")?;
    Ok((Session::new(conn, send, recv), fingerprint))
}

/// Mac 端接受一个连接，并等客户端打开控制通道。
pub async fn accept(endpoint: &quinn::Endpoint) -> Result<Session> {
    let incoming = endpoint.accept().await.context("端点已关闭")?;
    let conn = incoming
        .await
        .map_err(|error| anyhow!("握手失败：{error}"))?;
    let (send, recv) = conn.accept_bi().await.context("等待控制通道失败")?;
    Ok(Session::new(conn, send, recv))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{FrameHeader, FrameKind, Hello, Message, StatusReport, Welcome, PROTOCOL_VERSION};

    fn header(frame_id: u64) -> FrameHeader {
        FrameHeader {
            kind: FrameKind::Video,
            frame_id,
            capture_ts_us: 1_000,
            width: 2560,
            height: 1440,
            keyframe: frame_id == 1,
        }
    }

    #[tokio::test]
    async fn control_and_frame_roundtrip_over_loopback() {
        let server_id = Identity::generate("mac-agent").expect("生成服务端身份失败");
        let client_id = Identity::generate("win-client").expect("生成客户端身份失败");
        let endpoint = server_endpoint(
            &server_id,
            vec![client_id.fingerprint()],
            "127.0.0.1:0".parse().expect("地址非法"),
        )
        .expect("启动服务端失败");
        let addr = endpoint.local_addr().expect("取本地地址失败");

        let server = tokio::spawn(async move {
            let mut session = accept(&endpoint).await.expect("服务端接受连接失败");
            let hello = session.recv_control().await.expect("服务端收 Hello 失败");
            assert!(matches!(hello, Message::Hello(_)));

            session
                .send_control(&Message::Welcome(Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    supports_444: true,
                    status: StatusReport::Ok,
                    screen_width: 3024,
                    screen_height: 1964,
                    agent_version: "0.1.0".to_owned(),
                }))
                .await
                .expect("服务端发 Welcome 失败");

            let (frame, payload) = session.recv_frame().await.expect("服务端收帧失败");
            assert_eq!(frame.frame_id, 1);
            assert_eq!(payload, vec![0xAA, 0xBB, 0xCC]);

            session
                .send_frame(&header(2), &[0x11, 0x22])
                .await
                .expect("服务端发帧失败");
            // 等客户端确认收到，避免提前关闭连接把最后一帧截断
            let goodbye = session.recv_control().await.expect("服务端收 Goodbye 失败");
            assert!(matches!(goodbye, Message::Goodbye));
            frame
        });

        let client_endpoint = client_endpoint().expect("创建客户端端点失败");
        let mut session = connect(&client_endpoint, addr, server_id.fingerprint(), &client_id)
            .await
            .expect("客户端连接失败");

        session
            .send_control(&Message::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                preset: 1,
                supports_444: true,
                request_width: 2560,
                request_height: 1440,
                client_name: "win-client".to_owned(),
                username: "tester".to_owned(),
                password: String::new(),
            }))
            .await
            .expect("发送 Hello 失败");

        match session.recv_control().await.expect("收 Welcome 失败") {
            Message::Welcome(welcome) => {
                assert!(welcome.is_compatible());
                assert_eq!(welcome.status, StatusReport::Ok);
            }
            other => panic!("期望 Welcome，实际 {other:?}"),
        }

        session
            .send_frame(&header(1), &[0xAA, 0xBB, 0xCC])
            .await
            .expect("发送帧失败");
        let (frame, payload) = session.recv_frame().await.expect("收帧失败");
        assert_eq!(frame.frame_id, 2);
        assert_eq!(payload, vec![0x11, 0x22]);

        session
            .send_control(&Message::Goodbye)
            .await
            .expect("发送 Goodbye 失败");

        let first = server.await.expect("服务端任务失败");
        assert_eq!(first.frame_id, 1);
    }

    #[tokio::test]
    async fn tofu_connects_to_open_endpoint_and_reports_fingerprint() {
        let server_id = Identity::generate("mac-agent").expect("生成服务端身份失败");
        let client_id = Identity::generate("win-client").expect("生成客户端身份失败");

        // 不提供任何白名单：open 端点仍应接受连接。
        let endpoint = server_endpoint_open(&server_id, "127.0.0.1:0".parse().expect("地址非法"))
            .expect("启动服务端失败");
        let addr = endpoint.local_addr().expect("取本地地址失败");

        let server = tokio::spawn(async move {
            let mut session = accept(&endpoint).await.expect("服务端接受连接失败");
            match session.recv_control().await.expect("服务端收 Hello 失败") {
                Message::Hello(hello) => assert_eq!(hello.password, "secret"),
                other => panic!("期望 Hello，实际 {other:?}"),
            }
            session
                .send_control(&Message::Welcome(Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    supports_444: false,
                    status: StatusReport::Ok,
                    screen_width: 1920,
                    screen_height: 1080,
                    agent_version: "0.1.0".to_owned(),
                }))
                .await
                .expect("服务端发 Welcome 失败");
            let goodbye = session.recv_control().await.expect("服务端收 Goodbye 失败");
            assert!(matches!(goodbye, Message::Goodbye));
        });

        let client_endpoint = client_endpoint().expect("创建客户端端点失败");
        let (mut session, fingerprint) = connect_tofu(&client_endpoint, addr, &client_id)
            .await
            .expect("TOFU 连接失败");
        assert_eq!(fingerprint, server_id.fingerprint(), "应返回服务器证书指纹");

        session
            .send_control(&Message::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                preset: 0,
                supports_444: false,
                request_width: 1920,
                request_height: 1080,
                client_name: "win-client".to_owned(),
                username: "tester".to_owned(),
                password: "secret".to_owned(),
            }))
            .await
            .expect("发送 Hello 失败");
        match session.recv_control().await.expect("收 Welcome 失败") {
            Message::Welcome(welcome) => assert_eq!(welcome.status, StatusReport::Ok),
            other => panic!("期望 Welcome，实际 {other:?}"),
        }
        session
            .send_control(&Message::Goodbye)
            .await
            .expect("发送 Goodbye 失败");

        server.await.expect("服务端任务失败");
    }

    #[tokio::test]
    async fn wrong_server_fingerprint_is_rejected() {
        let server_id = Identity::generate("mac-agent").expect("生成服务端身份失败");
        let client_id = Identity::generate("win-client").expect("生成客户端身份失败");
        let stranger = Identity::generate("stranger").expect("生成第三个身份失败");

        let endpoint = server_endpoint(
            &server_id,
            vec![client_id.fingerprint()],
            "127.0.0.1:0".parse().expect("地址非法"),
        )
        .expect("启动服务端失败");
        let addr = endpoint.local_addr().expect("取本地地址失败");

        let server = tokio::spawn(async move {
            // 握手会失败，这里只等一个结果，不关心具体错误
            let _ = accept(&endpoint).await;
        });

        let client_endpoint = client_endpoint().expect("创建客户端端点失败");
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            connect(&client_endpoint, addr, stranger.fingerprint(), &client_id),
        )
        .await
        .expect("连接不应超时");

        assert!(result.is_err(), "指纹不匹配时必须拒绝连接");
        let _ = server.await;
    }

    #[tokio::test]
    async fn unlisted_client_is_rejected() {
        let server_id = Identity::generate("mac-agent").expect("生成服务端身份失败");
        let client_id = Identity::generate("win-client").expect("生成客户端身份失败");
        let intruder = Identity::generate("intruder").expect("生成第三个身份失败");

        let endpoint = server_endpoint(
            &server_id,
            vec![client_id.fingerprint()],
            "127.0.0.1:0".parse().expect("地址非法"),
        )
        .expect("启动服务端失败");
        let addr = endpoint.local_addr().expect("取本地地址失败");

        let server = tokio::spawn(async move {
            let _ = accept(&endpoint).await;
        });

        let client_endpoint = client_endpoint().expect("创建客户端端点失败");
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            connect(&client_endpoint, addr, server_id.fingerprint(), &intruder),
        )
        .await
        .expect("连接不应超时");

        match result {
            Err(_) => {}
            Ok(mut session) => {
                // 握手可能先完成，随后被服务端关闭；两种情况都算拒绝
                let closed = tokio::time::timeout(Duration::from_secs(5), session.recv_control())
                    .await
                    .expect("等待服务端关闭不应超时");
                assert!(closed.is_err(), "未授权客户端不应能收发消息");
            }
        }
        let _ = server.await;
    }
}
