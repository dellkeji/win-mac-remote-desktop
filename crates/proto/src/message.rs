//! 控制通道消息。协议版本随字段变化递增，握手时双方比对。

use crate::wire::{DecodeError, Reader, Writer};
use std::fmt;

/// 当前协议版本。字段含义变化时必须递增。
pub const PROTOCOL_VERSION: u16 = 5;

/// 单条控制消息的硬上限，防止异常长度耗尽内存。
pub const MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;

/// 握手：客户端 → Mac 端。
#[derive(Clone, PartialEq, Eq)]
pub struct Hello {
    pub protocol_version: u16,
    pub preset: u8,
    pub supports_444: bool,
    pub request_width: u16,
    pub request_height: u16,
    pub client_name: String,
    /// 远程登录用户名。Mac 端开启密码认证时与密码一起校验；白名单模式忽略。
    pub username: String,
    /// 明文密码。Mac 端开启密码认证时校验；白名单模式忽略。
    pub password: String,
}

impl Hello {
    pub fn is_compatible(&self) -> bool {
        self.protocol_version == PROTOCOL_VERSION
    }
}

/// 手写 Debug，避免密码被日志或错误信息带出去。
impl fmt::Debug for Hello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hello")
            .field("protocol_version", &self.protocol_version)
            .field("preset", &self.preset)
            .field("supports_444", &self.supports_444)
            .field("request_width", &self.request_width)
            .field("request_height", &self.request_height)
            .field("client_name", &self.client_name)
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "<已隐藏>"
                },
            )
            .finish()
    }
}

/// 握手应答：Mac 端 → 客户端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub protocol_version: u16,
    pub supports_444: bool,
    pub status: StatusReport,
    pub screen_width: u16,
    pub screen_height: u16,
    pub agent_version: String,
}

impl Welcome {
    pub fn is_compatible(&self) -> bool {
        self.protocol_version == PROTOCOL_VERSION
    }
}

/// 画质模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityMode {
    /// 4:4:4（双端支持时）、静止精修。适合看代码。
    Text,
    /// 4:2:0、更高码率。适合模拟器/游戏画面。
    Smooth,
}

impl QualityMode {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::Smooth => 1,
        }
    }

    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Text),
            1 => Some(Self::Smooth),
            _ => None,
        }
    }
}

/// Mac 端状态，用于让客户端明确告诉用户"卡在哪一步"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusReport {
    /// 一切正常。
    Ok,
    /// 缺少"录屏与系统录音"权限。
    MissingScreenCapturePermission,
    /// 缺少"辅助功能"权限。
    MissingAccessibilityPermission,
    /// macOS 15+ 的月度录屏确认未处理，采集被阻断。
    WaitingForScreenApproval,
    /// 屏幕已锁定。
    ScreenLocked,
    /// 客户端根据探测推断：机器在线但远程服务未运行（例如停在登录窗口）。
    AgentNotRunning,
    /// 密码错误。
    WrongPassword,
}

impl StatusReport {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::MissingScreenCapturePermission => 1,
            Self::MissingAccessibilityPermission => 2,
            Self::WaitingForScreenApproval => 3,
            Self::ScreenLocked => 4,
            Self::AgentNotRunning => 5,
            Self::WrongPassword => 6,
        }
    }

    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Ok),
            1 => Some(Self::MissingScreenCapturePermission),
            2 => Some(Self::MissingAccessibilityPermission),
            3 => Some(Self::WaitingForScreenApproval),
            4 => Some(Self::ScreenLocked),
            5 => Some(Self::AgentNotRunning),
            6 => Some(Self::WrongPassword),
            _ => None,
        }
    }

    /// 给用户看的说明。
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Ok => "正常",
            Self::MissingScreenCapturePermission => "缺少录屏权限，需要在 Mac 上授权",
            Self::MissingAccessibilityPermission => "缺少辅助功能权限，需要在 Mac 上授权",
            Self::WaitingForScreenApproval => "等待 Mac 端确认录屏授权",
            Self::ScreenLocked => "Mac 屏幕已锁定",
            Self::AgentNotRunning => "机器在线，但远程服务未运行（可能停在登录窗口）",
            Self::WrongPassword => "密码错误",
        }
    }
}

/// 鼠标按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl MouseButton {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Middle => 2,
            Self::Back => 3,
            Self::Forward => 4,
        }
    }

    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::Back),
            4 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// 输入事件。键盘只走物理扫描码，不含字符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Key {
        code: u8,
        extended: bool,
        pressed: bool,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// 绝对设置 CapsLock 状态（Windows 大写锁开/关同步到 Mac）。
    CapsLock {
        on: bool,
    },
}

/// 画质设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualitySettings {
    pub mode: QualityMode,
    pub max_fps: u8,
    pub max_bitrate_kbps: u32,
}

/// 剪贴板数据类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipFormat {
    Utf8,
    Rtf,
    Png,
}

impl ClipFormat {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Utf8 => 0,
            Self::Rtf => 1,
            Self::Png => 2,
        }
    }

    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Utf8),
            1 => Some(Self::Rtf),
            2 => Some(Self::Png),
            _ => None,
        }
    }
}

/// 剪贴板内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardData {
    pub format: ClipFormat,
    pub data: Vec<u8>,
}

/// Mac 光标形状（形状变化时下发）。宽高与热点单位都是「采集画面像素」，
/// 客户端按当前画面缩放比例画在本地指针位置；`png` 为光标图像（带透明通道）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub png: Vec<u8>,
}

/// 一块可采集/可切换的显示器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    /// 0 起序号（主屏排最前）。
    pub index: u8,
    pub width: u16,
    pub height: u16,
    /// 系统主显示器。
    pub main: bool,
}

/// 会话统计，用于客户端浮层与弱网排查。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionStats {
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub rtt_ms: u16,
    pub loss_permille: u16,
    pub capture_ms: u16,
    pub encode_ms: u16,
    pub decode_ms: u16,
    pub present_ms: u16,
}

/// 控制通道消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    Welcome(Welcome),
    Input(InputEvent),
    SetQuality(QualitySettings),
    RequestKeyframe,
    /// 切换被采集的显示器（序号从 0 起，主屏为 0）。
    SelectDisplay(u8),
    Status(StatusReport),
    Clipboard(ClipboardData),
    Stats(SessionStats),
    Goodbye,
    /// 客户端请求把虚拟显示器改到指定分辨率（Mac 端只在虚拟屏生效时处理）。
    ResizeVirtualDisplay {
        width: u16,
        height: u16,
    },
    /// Mac 端回报可采集的显示器列表（主屏排第一）。
    Displays(Vec<DisplayInfo>),
    /// Mac 端下发当前光标形状（形状变化时发送一次）。
    Cursor(CursorShape),
}

const TAG_HELLO: u8 = 1;
const TAG_WELCOME: u8 = 2;
const TAG_INPUT: u8 = 3;
const TAG_SET_QUALITY: u8 = 4;
const TAG_REQUEST_KEYFRAME: u8 = 5;
const TAG_STATUS: u8 = 6;
const TAG_CLIPBOARD: u8 = 7;
const TAG_STATS: u8 = 8;
const TAG_GOODBYE: u8 = 9;
const TAG_SELECT_DISPLAY: u8 = 10;
const TAG_RESIZE_VIRTUAL_DISPLAY: u8 = 11;
const TAG_DISPLAYS: u8 = 12;
const TAG_CURSOR: u8 = 13;
/// 显示器列表上限，防止恶意长度造成大分配。
const MAX_DISPLAYS: usize = 32;
/// 光标 PNG 上限，防止异常数据占满内存。
const MAX_CURSOR_PNG: usize = 256 * 1024;

const INPUT_KEY: u8 = 1;
const INPUT_MOUSE_MOVE: u8 = 2;
const INPUT_MOUSE_BUTTON: u8 = 3;
const INPUT_WHEEL: u8 = 4;
const INPUT_CAPS_LOCK: u8 = 5;

impl Message {
    /// 编码成一条完整消息（含标签）。
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(32);
        match self {
            Self::Hello(hello) => {
                w.put_u8(TAG_HELLO);
                w.put_u16(hello.protocol_version);
                w.put_u8(hello.preset);
                w.put_bool(hello.supports_444);
                w.put_u16(hello.request_width);
                w.put_u16(hello.request_height);
                w.put_str(&hello.client_name);
                w.put_str(&hello.username);
                w.put_str(&hello.password);
            }
            Self::Welcome(welcome) => {
                w.put_u8(TAG_WELCOME);
                w.put_u16(welcome.protocol_version);
                w.put_bool(welcome.supports_444);
                w.put_u8(welcome.status.to_wire());
                w.put_u16(welcome.screen_width);
                w.put_u16(welcome.screen_height);
                w.put_str(&welcome.agent_version);
            }
            Self::Input(event) => {
                w.put_u8(TAG_INPUT);
                match *event {
                    InputEvent::Key {
                        code,
                        extended,
                        pressed,
                    } => {
                        w.put_u8(INPUT_KEY);
                        w.put_u8(code);
                        w.put_bool(extended);
                        w.put_bool(pressed);
                    }
                    InputEvent::MouseMove { x, y } => {
                        w.put_u8(INPUT_MOUSE_MOVE);
                        w.put_i32(x);
                        w.put_i32(y);
                    }
                    InputEvent::MouseButton { button, pressed } => {
                        w.put_u8(INPUT_MOUSE_BUTTON);
                        w.put_u8(button.to_wire());
                        w.put_bool(pressed);
                    }
                    InputEvent::Wheel { dx, dy } => {
                        w.put_u8(INPUT_WHEEL);
                        w.put_i32(dx);
                        w.put_i32(dy);
                    }
                    InputEvent::CapsLock { on } => {
                        w.put_u8(INPUT_CAPS_LOCK);
                        w.put_bool(on);
                    }
                }
            }
            Self::SetQuality(quality) => {
                w.put_u8(TAG_SET_QUALITY);
                w.put_u8(quality.mode.to_wire());
                w.put_u8(quality.max_fps);
                w.put_u32(quality.max_bitrate_kbps);
            }
            Self::RequestKeyframe => w.put_u8(TAG_REQUEST_KEYFRAME),
            Self::SelectDisplay(index) => {
                w.put_u8(TAG_SELECT_DISPLAY);
                w.put_u8(*index);
            }
            Self::Status(status) => {
                w.put_u8(TAG_STATUS);
                w.put_u8(status.to_wire());
            }
            Self::Clipboard(clip) => {
                w.put_u8(TAG_CLIPBOARD);
                w.put_u8(clip.format.to_wire());
                w.put_bytes(&clip.data);
            }
            Self::Stats(stats) => {
                w.put_u8(TAG_STATS);
                w.put_u16(stats.fps);
                w.put_u32(stats.bitrate_kbps);
                w.put_u16(stats.rtt_ms);
                w.put_u16(stats.loss_permille);
                w.put_u16(stats.capture_ms);
                w.put_u16(stats.encode_ms);
                w.put_u16(stats.decode_ms);
                w.put_u16(stats.present_ms);
            }
            Self::Goodbye => w.put_u8(TAG_GOODBYE),
            Self::ResizeVirtualDisplay { width, height } => {
                w.put_u8(TAG_RESIZE_VIRTUAL_DISPLAY);
                w.put_u16(*width);
                w.put_u16(*height);
            }
            Self::Displays(list) => {
                w.put_u8(TAG_DISPLAYS);
                let count = list.len().min(MAX_DISPLAYS);
                w.put_u8(count as u8);
                for display in list.iter().take(count) {
                    w.put_u8(display.index);
                    w.put_u16(display.width);
                    w.put_u16(display.height);
                    w.put_bool(display.main);
                }
            }
            Self::Cursor(shape) => {
                w.put_u8(TAG_CURSOR);
                w.put_u16(shape.width);
                w.put_u16(shape.height);
                w.put_u16(shape.hotspot_x);
                w.put_u16(shape.hotspot_y);
                w.put_bytes(&shape.png);
            }
        }
        w.into_vec()
    }

    /// 解码一条完整消息。尾部多余字节视为错误，便于尽早发现协议错位。
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        if buf.len() > MAX_MESSAGE_SIZE {
            return Err(DecodeError::Truncated);
        }
        let mut r = Reader::new(buf);
        let message = Self::decode_body(&mut r)?;
        r.finish()?;
        Ok(message)
    }

    fn decode_body(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let tag = r.get_u8().map_err(|_| DecodeError::Truncated)?;
        let message = match tag {
            TAG_HELLO => Self::Hello(Hello {
                protocol_version: r.get_u16()?,
                preset: r.get_u8()?,
                supports_444: r.get_bool()?,
                request_width: r.get_u16()?,
                request_height: r.get_u16()?,
                client_name: r.get_str()?.to_owned(),
                username: r.get_str()?.to_owned(),
                password: r.get_str()?.to_owned(),
            }),
            TAG_WELCOME => Self::Welcome(Welcome {
                protocol_version: r.get_u16()?,
                supports_444: r.get_bool()?,
                status: StatusReport::from_wire(r.get_u8()?)
                    .ok_or(DecodeError::BadEnum("StatusReport", 0))?,
                screen_width: r.get_u16()?,
                screen_height: r.get_u16()?,
                agent_version: r.get_str()?.to_owned(),
            }),
            TAG_INPUT => {
                let sub = r.get_u8()?;
                let event = match sub {
                    INPUT_KEY => InputEvent::Key {
                        code: r.get_u8()?,
                        extended: r.get_bool()?,
                        pressed: r.get_bool()?,
                    },
                    INPUT_MOUSE_MOVE => InputEvent::MouseMove {
                        x: r.get_i32()?,
                        y: r.get_i32()?,
                    },
                    INPUT_MOUSE_BUTTON => InputEvent::MouseButton {
                        button: MouseButton::from_wire(r.get_u8()?)
                            .ok_or(DecodeError::BadEnum("MouseButton", 0))?,
                        pressed: r.get_bool()?,
                    },
                    INPUT_WHEEL => InputEvent::Wheel {
                        dx: r.get_i32()?,
                        dy: r.get_i32()?,
                    },
                    INPUT_CAPS_LOCK => InputEvent::CapsLock { on: r.get_bool()? },
                    other => return Err(DecodeError::BadEnum("InputEvent", other)),
                };
                Self::Input(event)
            }
            TAG_SET_QUALITY => Self::SetQuality(QualitySettings {
                mode: QualityMode::from_wire(r.get_u8()?)
                    .ok_or(DecodeError::BadEnum("QualityMode", 0))?,
                max_fps: r.get_u8()?,
                max_bitrate_kbps: r.get_u32()?,
            }),
            TAG_REQUEST_KEYFRAME => Self::RequestKeyframe,
            TAG_SELECT_DISPLAY => Self::SelectDisplay(r.get_u8()?),
            TAG_STATUS => Self::Status(
                StatusReport::from_wire(r.get_u8()?)
                    .ok_or(DecodeError::BadEnum("StatusReport", 0))?,
            ),
            TAG_CLIPBOARD => Self::Clipboard(ClipboardData {
                format: ClipFormat::from_wire(r.get_u8()?)
                    .ok_or(DecodeError::BadEnum("ClipFormat", 0))?,
                data: r.get_bytes()?.to_vec(),
            }),
            TAG_STATS => Self::Stats(SessionStats {
                fps: r.get_u16()?,
                bitrate_kbps: r.get_u32()?,
                rtt_ms: r.get_u16()?,
                loss_permille: r.get_u16()?,
                capture_ms: r.get_u16()?,
                encode_ms: r.get_u16()?,
                decode_ms: r.get_u16()?,
                present_ms: r.get_u16()?,
            }),
            TAG_GOODBYE => Self::Goodbye,
            TAG_RESIZE_VIRTUAL_DISPLAY => Self::ResizeVirtualDisplay {
                width: r.get_u16()?,
                height: r.get_u16()?,
            },
            TAG_DISPLAYS => {
                let count = r.get_u8()? as usize;
                if count > MAX_DISPLAYS {
                    return Err(DecodeError::BadEnum("Displays", count as u8));
                }
                let mut list = Vec::with_capacity(count);
                for _ in 0..count {
                    list.push(DisplayInfo {
                        index: r.get_u8()?,
                        width: r.get_u16()?,
                        height: r.get_u16()?,
                        main: r.get_bool()?,
                    });
                }
                Self::Displays(list)
            }
            TAG_CURSOR => {
                let width = r.get_u16()?;
                let height = r.get_u16()?;
                let hotspot_x = r.get_u16()?;
                let hotspot_y = r.get_u16()?;
                if width == 0 || height == 0 || width > 1024 || height > 1024 {
                    return Err(DecodeError::BadEnum("CursorShape", 0));
                }
                let png = r.get_bytes()?;
                if png.len() > MAX_CURSOR_PNG {
                    return Err(DecodeError::BadEnum("CursorShapePng", 0));
                }
                let png = png.to_vec();
                Self::Cursor(CursorShape {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    png,
                })
            }
            other => return Err(DecodeError::BadTag(other)),
        };
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(message: Message) {
        let buf = message.encode();
        let decoded = Message::decode(&buf).expect("解码失败");
        assert_eq!(decoded, message);
    }

    #[test]
    fn hello_roundtrip() {
        roundtrip(Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            preset: 1,
            supports_444: true,
            request_width: 2560,
            request_height: 1440,
            client_name: "win-client".to_owned(),
            username: "tester".to_owned(),
            password: "correct horse battery staple".to_owned(),
        }));
    }

    #[test]
    fn hello_with_password_roundtrip() {
        roundtrip(Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            preset: 0,
            supports_444: false,
            request_width: 1920,
            request_height: 1080,
            client_name: "win-client".to_owned(),
            username: "tester".to_owned(),
            password: "密码 with spaces 🔑".to_owned(),
        }));
    }

    #[test]
    fn select_display_roundtrip() {
        for index in [0u8, 1, 7, 255] {
            roundtrip(Message::SelectDisplay(index));
        }
    }

    #[test]
    fn welcome_roundtrip() {
        roundtrip(Message::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            supports_444: true,
            status: StatusReport::Ok,
            screen_width: 3024,
            screen_height: 1964,
            agent_version: "0.1.0".to_owned(),
        }));
    }

    #[test]
    fn display_and_resize_roundtrip() {
        roundtrip(Message::ResizeVirtualDisplay {
            width: 1600,
            height: 944,
        });
        roundtrip(Message::Displays(vec![
            DisplayInfo {
                index: 0,
                width: 1920,
                height: 1080,
                main: true,
            },
            DisplayInfo {
                index: 1,
                width: 2560,
                height: 1440,
                main: false,
            },
        ]));
        roundtrip(Message::Displays(Vec::new()));
    }

    #[test]
    fn cursor_shape_roundtrip() {
        let shape = CursorShape {
            width: 28,
            height: 40,
            hotspot_x: 5,
            hotspot_y: 5,
            png: vec![0x89, b'P', b'N', b'G', 1, 2, 3],
        };
        roundtrip(Message::Cursor(shape));
        roundtrip(Message::Cursor(CursorShape {
            width: 23,
            height: 22,
            hotspot_x: 12,
            hotspot_y: 11,
            png: Vec::new(),
        }));
    }

    #[test]
    fn wrong_password_roundtrip() {
        roundtrip(Message::Status(StatusReport::WrongPassword));
        roundtrip(Message::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            supports_444: false,
            status: StatusReport::WrongPassword,
            screen_width: 2560,
            screen_height: 1440,
            agent_version: "0.1.0".to_owned(),
        }));
    }

    #[test]
    fn key_input_roundtrip_covers_extended_flag() {
        for extended in [false, true] {
            roundtrip(Message::Input(InputEvent::Key {
                code: 0x1D,
                extended,
                pressed: true,
            }));
        }
    }

    #[test]
    fn mouse_events_roundtrip_with_negative_coordinates() {
        roundtrip(Message::Input(InputEvent::MouseMove { x: -1, y: 1440 }));
        roundtrip(Message::Input(InputEvent::MouseButton {
            button: MouseButton::Back,
            pressed: false,
        }));
        roundtrip(Message::Input(InputEvent::Wheel { dx: 0, dy: -120 }));
        roundtrip(Message::Input(InputEvent::CapsLock { on: true }));
        roundtrip(Message::Input(InputEvent::CapsLock { on: false }));
    }

    #[test]
    fn quality_roundtrip() {
        roundtrip(Message::SetQuality(QualitySettings {
            mode: QualityMode::Smooth,
            max_fps: 60,
            max_bitrate_kbps: 40_000,
        }));
    }

    #[test]
    fn control_messages_roundtrip() {
        roundtrip(Message::RequestKeyframe);
        roundtrip(Message::Goodbye);
        for status in [
            StatusReport::Ok,
            StatusReport::MissingScreenCapturePermission,
            StatusReport::MissingAccessibilityPermission,
            StatusReport::WaitingForScreenApproval,
            StatusReport::ScreenLocked,
            StatusReport::AgentNotRunning,
            StatusReport::WrongPassword,
        ] {
            roundtrip(Message::Status(status));
        }
    }

    #[test]
    fn clipboard_roundtrip_with_binary_payload() {
        roundtrip(Message::Clipboard(ClipboardData {
            format: ClipFormat::Png,
            data: vec![0x89, b'P', b'N', b'G', 0x00, 0xFF],
        }));
    }

    #[test]
    fn stats_roundtrip() {
        roundtrip(Message::Stats(SessionStats {
            fps: 60,
            bitrate_kbps: 12_000,
            rtt_ms: 18,
            loss_permille: 3,
            capture_ms: 4,
            encode_ms: 6,
            decode_ms: 2,
            present_ms: 1,
        }));
    }

    #[test]
    fn unknown_tag_is_rejected() {
        assert_eq!(Message::decode(&[200]), Err(DecodeError::BadTag(200)));
    }

    #[test]
    fn empty_and_truncated_input_is_rejected() {
        assert!(Message::decode(&[]).is_err());
        let full = Message::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            supports_444: false,
            status: StatusReport::Ok,
            screen_width: 1920,
            screen_height: 1080,
            agent_version: "0.1.0".to_owned(),
        })
        .encode();
        for cut in 1..full.len() {
            assert!(
                Message::decode(&full[..cut]).is_err(),
                "截断到 {cut} 字节时不应解码成功"
            );
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut buf = Message::RequestKeyframe.encode();
        buf.push(0);
        assert_eq!(Message::decode(&buf), Err(DecodeError::TrailingBytes(1)));
    }

    #[test]
    fn version_mismatch_is_detected() {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION + 1,
            preset: 0,
            supports_444: false,
            request_width: 1920,
            request_height: 1080,
            client_name: "x".to_owned(),
            username: "x".to_owned(),
            password: String::new(),
        };
        assert!(!hello.is_compatible());
    }

    #[test]
    fn invalid_bool_is_rejected() {
        // Hello 标签 + 版本 + 非法布尔值
        let buf = [TAG_HELLO, 1, 0, 9];
        assert_eq!(Message::decode(&buf), Err(DecodeError::BadBool(9)));
    }

    #[test]
    fn status_descriptions_are_non_empty() {
        for status in [
            StatusReport::Ok,
            StatusReport::MissingScreenCapturePermission,
            StatusReport::MissingAccessibilityPermission,
            StatusReport::WaitingForScreenApproval,
            StatusReport::ScreenLocked,
            StatusReport::AgentNotRunning,
            StatusReport::WrongPassword,
        ] {
            assert!(!status.describe().is_empty());
        }
    }
}
