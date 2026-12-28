//! 客户端与 Mac 端之间的控制消息。
//!
//! 手写二进制协议，不依赖 protoc：
//! - 每个字段用 varint / zigzag / 长度前缀字节串，和 protobuf 的编码风格一致
//! - 每条消息以 1 字节标签开头；未知标签、未知枚举值、尾部多余字节都报错
//! - 协议版本在 [`Hello`] / [`Welcome`] 里交换，不匹配由上层拒绝
//!
//! 视频帧不走这里：每帧是独立的 QUIC 单向流，头部的格式见 [`frame`]。

pub mod frame;
pub mod message;
pub mod wire;

pub use frame::{FrameHeader, FrameKind, MAX_FRAME_SIZE};
pub use message::{
    ClipFormat, ClipboardData, CursorShape, DisplayInfo, Hello, InputEvent, Message, MouseButton,
    QualityMode, QualitySettings, SessionStats, StatusReport, Welcome, MAX_MESSAGE_SIZE,
    PROTOCOL_VERSION,
};
pub use wire::DecodeError;
