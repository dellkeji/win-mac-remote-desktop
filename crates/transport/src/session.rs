//! 一条已建立的会话：控制通道 + 视频帧流。

use anyhow::{bail, Context, Result};
use proto::{FrameHeader, Message, MAX_FRAME_SIZE, MAX_MESSAGE_SIZE};
use std::time::Duration;

/// 已建立的连接。控制消息双向流动，视频帧由 Mac 端单向推送。
pub struct Session {
    conn: quinn::Connection,
    control_send: quinn::SendStream,
    control_recv: quinn::RecvStream,
}

impl Session {
    pub(crate) fn new(
        conn: quinn::Connection,
        control_send: quinn::SendStream,
        control_recv: quinn::RecvStream,
    ) -> Self {
        Self {
            conn,
            control_send,
            control_recv,
        }
    }

    /// 对端地址（用于日志）。
    pub fn peer_addr(&self) -> String {
        self.conn.remote_address().to_string()
    }

    /// 往返时延，用于统计浮层和码率控制。
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// 发送一条控制消息。长度前缀保证接收端可以按消息切分。
    pub async fn send_control(&mut self, message: &Message) -> Result<()> {
        let body = message.encode();
        let len = u32::try_from(body.len()).context("控制消息过长")?;
        self.control_send
            .write_all(&len.to_be_bytes())
            .await
            .context("写控制消息长度失败")?;
        self.control_send
            .write_all(&body)
            .await
            .context("写控制消息失败")?;
        Ok(())
    }

    /// 接收一条控制消息。
    pub async fn recv_control(&mut self) -> Result<Message> {
        let mut len_buf = [0u8; 4];
        self.control_recv
            .read_exact(&mut len_buf)
            .await
            .context("控制通道已关闭")?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            bail!("控制消息长度 {len} 超过上限 {MAX_MESSAGE_SIZE}");
        }
        let mut body = vec![0u8; len];
        self.control_recv
            .read_exact(&mut body)
            .await
            .context("控制消息不完整")?;
        Ok(Message::decode(&body)?)
    }

    /// 发送一帧：每帧一条单向流，写完即结束。超过截止时间的帧由发送端直接跳过。
    pub async fn send_frame(&self, header: &FrameHeader, payload: &[u8]) -> Result<()> {
        send_frame(&self.conn, header, payload).await
    }

    /// 接收一帧。返回帧头与编码数据。
    pub async fn recv_frame(&self) -> Result<(FrameHeader, Vec<u8>)> {
        recv_frame(&self.conn).await
    }

    /// 关闭连接。`reason` 会出现在对端日志里。
    pub fn close(&self, reason: &str) {
        self.conn.close(0u32.into(), reason.as_bytes());
    }

    /// 把连接拆成"帧通道 + 控制通道"，便于在 select! 里同时收发。
    pub fn split(self) -> (quinn::Connection, ControlChannel) {
        (
            self.conn,
            ControlChannel {
                send: self.control_send,
                recv: self.control_recv,
            },
        )
    }
}

/// 独立出来的控制通道，可以和 `quinn::Connection` 分开持有。
pub struct ControlChannel {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

/// 控制通道的发送半部。
pub struct ControlSender {
    send: quinn::SendStream,
}

/// 控制通道的接收半部。
pub struct ControlReceiver {
    recv: quinn::RecvStream,
}

impl ControlChannel {
    /// 拆成收发两半，便于在两个任务里各自独占。
    pub fn split_channels(self) -> (ControlSender, ControlReceiver) {
        (
            ControlSender { send: self.send },
            ControlReceiver { recv: self.recv },
        )
    }
}

impl ControlSender {
    pub async fn send_control(&mut self, message: &Message) -> Result<()> {
        let body = message.encode();
        let len = u32::try_from(body.len()).context("控制消息过长")?;
        self.send
            .write_all(&len.to_be_bytes())
            .await
            .context("写控制消息长度失败")?;
        self.send.write_all(&body).await.context("写控制消息失败")?;
        Ok(())
    }
}

impl ControlReceiver {
    pub async fn recv_control(&mut self) -> Result<Message> {
        let mut len_buf = [0u8; 4];
        self.recv
            .read_exact(&mut len_buf)
            .await
            .context("控制通道已关闭")?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            bail!("控制消息长度 {len} 超过上限 {MAX_MESSAGE_SIZE}");
        }
        let mut body = vec![0u8; len];
        self.recv
            .read_exact(&mut body)
            .await
            .context("控制消息不完整")?;
        Ok(Message::decode(&body)?)
    }
}

impl ControlChannel {
    pub async fn send_control(&mut self, message: &Message) -> Result<()> {
        let body = message.encode();
        let len = u32::try_from(body.len()).context("控制消息过长")?;
        self.send
            .write_all(&len.to_be_bytes())
            .await
            .context("写控制消息长度失败")?;
        self.send.write_all(&body).await.context("写控制消息失败")?;
        Ok(())
    }

    pub async fn recv_control(&mut self) -> Result<Message> {
        let mut len_buf = [0u8; 4];
        self.recv
            .read_exact(&mut len_buf)
            .await
            .context("控制通道已关闭")?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            bail!("控制消息长度 {len} 超过上限 {MAX_MESSAGE_SIZE}");
        }
        let mut body = vec![0u8; len];
        self.recv
            .read_exact(&mut body)
            .await
            .context("控制消息不完整")?;
        Ok(Message::decode(&body)?)
    }
}

/// 在连接上发一帧。
pub async fn send_frame(
    conn: &quinn::Connection,
    header: &FrameHeader,
    payload: &[u8],
) -> Result<()> {
    let mut send = conn.open_uni().await.context("打开帧流失败")?;
    send.write_all(&header.encode())
        .await
        .context("写帧头失败")?;
    send.write_all(payload).await.context("写帧数据失败")?;
    send.finish().context("结束帧流失败")?;
    Ok(())
}

/// 在连接上收一帧。
pub async fn recv_frame(conn: &quinn::Connection) -> Result<(FrameHeader, Vec<u8>)> {
    let mut recv = conn.accept_uni().await.context("等待帧流失败")?;
    let buf = recv.read_to_end(MAX_FRAME_SIZE).await.context("读帧失败")?;
    let (header, payload) = FrameHeader::decode(&buf)?;
    Ok((header, payload.to_vec()))
}
