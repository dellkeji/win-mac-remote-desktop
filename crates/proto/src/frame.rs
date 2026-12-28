//! 视频帧头。每帧是一条独立的 QUIC 单向流：先写这个头，再写编码后的数据，
//! 流的结束就是帧的结束，不需要额外长度字段。

use crate::wire::{DecodeError, Reader, Writer};

/// 单帧上限（含头）。4K 4:4:4 的一帧也远小于此值。
pub const MAX_FRAME_SIZE: usize = 64 * 1024 * 1024;

/// 帧类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// 屏幕画面，HEVC 或 H.264 码流。
    Video,
    /// 光标图像（仅在形状变化时发送）。
    Cursor,
    /// 剪贴板文本（Mac → Windows）。复用帧通道，避免额外的进程间管道。
    Clipboard,
    /// 音频：交错 s16le PCM。帧头 width = 采样率，height = 声道数。
    Audio,
    /// 助手私有 stdout 状态帧。body 为一个 StatusReport 数值，宽高为零。
    Status,
    /// 助手私有 stdout 显示器列表帧（Mac 端 → agent → 客户端 DisplayInfo 列表）。
    DisplayList,
    /// 无损 PNG 静帧（Mac 端 → agent → 客户端）：CPU 画面静止后补一帧逐像素无损画面，
    /// 帧头宽高为像素尺寸，body 为 PNG 文件（4:4:4 / 无损，用于文字清晰度）。
    Still,
}

impl FrameKind {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Video => 0,
            Self::Cursor => 1,
            Self::Clipboard => 2,
            Self::Audio => 3,
            Self::Status => 4,
            Self::DisplayList => 5,
            Self::Still => 6,
        }
    }

    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Video),
            1 => Some(Self::Cursor),
            2 => Some(Self::Clipboard),
            3 => Some(Self::Audio),
            4 => Some(Self::Status),
            5 => Some(Self::DisplayList),
            6 => Some(Self::Still),
            _ => None,
        }
    }
}

/// 帧头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub kind: FrameKind,
    /// 自增序号。客户端据此判断丢帧与乱序。
    pub frame_id: u64,
    /// 采集时刻的单调时钟（微秒），两端通过控制通道换算时钟偏移。
    pub capture_ts_us: u64,
    pub width: u16,
    pub height: u16,
    /// 是否关键帧。客户端在等待关键帧前不解码。
    pub keyframe: bool,
}

impl FrameHeader {
    /// 写出帧头，返回编码后的字节。调用方随后追加帧数据。
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(20);
        w.put_u8(self.kind.to_wire());
        w.put_varint(self.frame_id);
        w.put_varint(self.capture_ts_us);
        w.put_u16(self.width);
        w.put_u16(self.height);
        w.put_bool(self.keyframe);
        w.into_vec()
    }

    /// 从缓冲区开头解析帧头，返回帧头与数据部分。
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), DecodeError> {
        let mut r = Reader::new(buf);
        let header = Self {
            kind: FrameKind::from_wire(r.get_u8()?).ok_or(DecodeError::BadEnum("FrameKind", 0))?,
            frame_id: r.get_varint()?,
            capture_ts_us: r.get_varint()?,
            width: r.get_u16()?,
            height: r.get_u16()?,
            keyframe: r.get_bool()?,
        };
        // 头之后的全部内容都是帧数据，所以这里不调用 finish。
        let consumed = buf.len() - r.remaining();
        Ok((header, &buf[consumed..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_leaves_payload_untouched() {
        let header = FrameHeader {
            kind: FrameKind::Video,
            frame_id: 42,
            capture_ts_us: 12_345_678,
            width: 2560,
            height: 1440,
            keyframe: true,
        };
        let mut buf = header.encode();
        let payload_start = buf.len();
        buf.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let (decoded, payload) = FrameHeader::decode(&buf).expect("解析帧头失败");
        assert_eq!(decoded, header);
        assert_eq!(payload, &buf[payload_start..]);
        assert_eq!(payload, [0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn cursor_frame_kind_roundtrip() {
        let header = FrameHeader {
            kind: FrameKind::Cursor,
            frame_id: 1,
            capture_ts_us: 2,
            width: 32,
            height: 32,
            keyframe: false,
        };
        let buf = header.encode();
        let (decoded, payload) = FrameHeader::decode(&buf).expect("解析失败");
        assert_eq!(decoded, header);
        assert!(payload.is_empty());
    }

    #[test]
    fn status_frame_kind_roundtrip() {
        assert_eq!(FrameKind::Status.to_wire(), 4);
        assert_eq!(FrameKind::from_wire(4), Some(FrameKind::Status));
        assert_eq!(FrameKind::DisplayList.to_wire(), 5);
        assert_eq!(FrameKind::from_wire(5), Some(FrameKind::DisplayList));
        assert_eq!(FrameKind::Still.to_wire(), 6);
        assert_eq!(FrameKind::from_wire(6), Some(FrameKind::Still));
        assert_eq!(FrameKind::from_wire(7), None);
        let header = FrameHeader {
            kind: FrameKind::Status,
            frame_id: 0,
            capture_ts_us: 0,
            width: 0,
            height: 0,
            keyframe: false,
        };
        for status in [
            crate::StatusReport::Ok,
            crate::StatusReport::MissingScreenCapturePermission,
            crate::StatusReport::MissingAccessibilityPermission,
            crate::StatusReport::WaitingForScreenApproval,
        ] {
            let mut buf = header.encode();
            buf.push(status.to_wire());
            let (decoded, payload) = FrameHeader::decode(&buf).unwrap();
            assert_eq!(decoded, header);
            assert_eq!(payload, [status.to_wire()]);
            assert_eq!(crate::StatusReport::from_wire(payload[0]), Some(status));
        }
    }

    #[test]
    fn truncated_header_is_rejected() {
        let header = FrameHeader {
            kind: FrameKind::Video,
            frame_id: 1,
            capture_ts_us: 2,
            width: 640,
            height: 480,
            keyframe: false,
        };
        let buf = header.encode();
        for cut in 0..buf.len() {
            assert!(
                FrameHeader::decode(&buf[..cut]).is_err(),
                "截断到 {cut} 字节"
            );
        }
    }
}
