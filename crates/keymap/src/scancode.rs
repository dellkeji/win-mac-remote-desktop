//! Windows 扫描码（set 1）到物理键的映射。
//!
//! 只做"物理键"这一层，不涉及字符：字符由 Mac 端输入法决定。
//! 扩展键（E0 前缀）单独标记，例如方向键与小键盘区分开。

/// Windows 扫描码。`extended` 对应 E0 前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanCode {
    pub code: u8,
    pub extended: bool,
}

impl ScanCode {
    pub const fn plain(code: u8) -> Self {
        Self {
            code,
            extended: false,
        }
    }

    pub const fn extended(code: u8) -> Self {
        Self {
            code,
            extended: true,
        }
    }
}

/// 与键盘布局无关的物理键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum PhysicalKey {
    // 字母与数字行
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Minus,
    Equal,
    LeftBracket,
    RightBracket,
    Semicolon,
    Quote,
    Backquote,
    Backslash,
    Comma,
    Period,
    Slash,
    IsoSection,

    // 编辑键
    Escape,
    Tab,
    CapsLock,
    Space,
    Enter,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,

    // 修饰键
    LeftShift,
    RightShift,
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftGui,
    RightGui,

    // 小键盘
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadDecimal,
    NumpadPlus,
    NumpadMinus,
    NumpadMultiply,
    NumpadDivide,
    NumpadEnter,
    NumpadEquals,
    NumpadClear,

    // 功能键
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,

    // 其它
    PrintScreen,
    ScrollLock,
    Pause,
    Menu,
}

/// 把扫描码翻译成物理键。没有对应 macOS 键的（如暂停）返回 `None`。
pub fn physical_key(sc: ScanCode) -> Option<PhysicalKey> {
    use PhysicalKey::*;

    let key = match (sc.extended, sc.code) {
        (false, 0x01) => Escape,
        (false, 0x02) => Digit1,
        (false, 0x03) => Digit2,
        (false, 0x04) => Digit3,
        (false, 0x05) => Digit4,
        (false, 0x06) => Digit5,
        (false, 0x07) => Digit6,
        (false, 0x08) => Digit7,
        (false, 0x09) => Digit8,
        (false, 0x0A) => Digit9,
        (false, 0x0B) => Digit0,
        (false, 0x0C) => Minus,
        (false, 0x0D) => Equal,
        (false, 0x0E) => Backspace,
        (false, 0x0F) => Tab,
        (false, 0x10) => KeyQ,
        (false, 0x11) => KeyW,
        (false, 0x12) => KeyE,
        (false, 0x13) => KeyR,
        (false, 0x14) => KeyT,
        (false, 0x15) => KeyY,
        (false, 0x16) => KeyU,
        (false, 0x17) => KeyI,
        (false, 0x18) => KeyO,
        (false, 0x19) => KeyP,
        (false, 0x1A) => LeftBracket,
        (false, 0x1B) => RightBracket,
        (false, 0x1C) => Enter,
        (false, 0x1D) => LeftCtrl,
        (false, 0x1E) => KeyA,
        (false, 0x1F) => KeyS,
        (false, 0x20) => KeyD,
        (false, 0x21) => KeyF,
        (false, 0x22) => KeyG,
        (false, 0x23) => KeyH,
        (false, 0x24) => KeyJ,
        (false, 0x25) => KeyK,
        (false, 0x26) => KeyL,
        (false, 0x27) => Semicolon,
        (false, 0x28) => Quote,
        (false, 0x29) => Backquote,
        (false, 0x2A) => LeftShift,
        (false, 0x2B) => Backslash,
        (false, 0x2C) => KeyZ,
        (false, 0x2D) => KeyX,
        (false, 0x2E) => KeyC,
        (false, 0x2F) => KeyV,
        (false, 0x30) => KeyB,
        (false, 0x31) => KeyN,
        (false, 0x32) => KeyM,
        (false, 0x33) => Comma,
        (false, 0x34) => Period,
        (false, 0x35) => Slash,
        (false, 0x36) => RightShift,
        (false, 0x37) => NumpadMultiply,
        (false, 0x38) => LeftAlt,
        (false, 0x39) => Space,
        (false, 0x3A) => CapsLock,
        (false, 0x3B) => F1,
        (false, 0x3C) => F2,
        (false, 0x3D) => F3,
        (false, 0x3E) => F4,
        (false, 0x3F) => F5,
        (false, 0x40) => F6,
        (false, 0x41) => F7,
        (false, 0x42) => F8,
        (false, 0x43) => F9,
        (false, 0x44) => F10,
        (false, 0x45) => NumpadClear,
        (false, 0x46) => ScrollLock,
        (false, 0x47) => Numpad7,
        (false, 0x48) => Numpad8,
        (false, 0x49) => Numpad9,
        (false, 0x4A) => NumpadMinus,
        (false, 0x4B) => Numpad4,
        (false, 0x4C) => Numpad5,
        (false, 0x4D) => Numpad6,
        (false, 0x4E) => NumpadPlus,
        (false, 0x4F) => Numpad1,
        (false, 0x50) => Numpad2,
        (false, 0x51) => Numpad3,
        (false, 0x52) => Numpad0,
        (false, 0x53) => NumpadDecimal,
        (false, 0x56) => IsoSection,
        (false, 0x57) => F11,
        (false, 0x58) => F12,
        (false, 0x64) => F13,
        (false, 0x65) => F14,
        (false, 0x66) => F15,
        (false, 0x67) => F16,
        (false, 0x68) => F17,
        (false, 0x69) => F18,
        (false, 0x6A) => F19,
        (false, 0x6B) => F20,
        (false, 0x6C) => F21,
        (false, 0x6D) => F22,
        (false, 0x6E) => F23,
        (false, 0x6F) => F24,

        (true, 0x1C) => NumpadEnter,
        (true, 0x1D) => RightCtrl,
        (true, 0x35) => NumpadDivide,
        (true, 0x37) => PrintScreen,
        (true, 0x38) => RightAlt,
        (true, 0x47) => Home,
        (true, 0x48) => ArrowUp,
        (true, 0x49) => PageUp,
        (true, 0x4B) => ArrowLeft,
        (true, 0x4D) => ArrowRight,
        (true, 0x4F) => End,
        (true, 0x50) => ArrowDown,
        (true, 0x51) => PageDown,
        (true, 0x52) => Insert,
        (true, 0x53) => Delete,
        (true, 0x5B) => LeftGui,
        (true, 0x5C) => RightGui,
        (true, 0x5D) => Menu,

        _ => return None,
    };

    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letter_and_digit_rows() {
        assert_eq!(physical_key(ScanCode::plain(0x1E)), Some(PhysicalKey::KeyA));
        assert_eq!(physical_key(ScanCode::plain(0x2C)), Some(PhysicalKey::KeyZ));
        assert_eq!(
            physical_key(ScanCode::plain(0x02)),
            Some(PhysicalKey::Digit1)
        );
        assert_eq!(
            physical_key(ScanCode::plain(0x0B)),
            Some(PhysicalKey::Digit0)
        );
    }

    #[test]
    fn distinguishes_extended_keys_from_numpad() {
        assert_eq!(
            physical_key(ScanCode::plain(0x4B)),
            Some(PhysicalKey::Numpad4)
        );
        assert_eq!(
            physical_key(ScanCode::extended(0x4B)),
            Some(PhysicalKey::ArrowLeft)
        );
        assert_eq!(
            physical_key(ScanCode::plain(0x1C)),
            Some(PhysicalKey::Enter)
        );
        assert_eq!(
            physical_key(ScanCode::extended(0x1C)),
            Some(PhysicalKey::NumpadEnter)
        );
    }

    #[test]
    fn maps_modifiers_on_both_sides() {
        let pairs = [
            (0x1D, false, PhysicalKey::LeftCtrl),
            (0x1D, true, PhysicalKey::RightCtrl),
            (0x2A, false, PhysicalKey::LeftShift),
            (0x36, false, PhysicalKey::RightShift),
            (0x38, false, PhysicalKey::LeftAlt),
            (0x38, true, PhysicalKey::RightAlt),
            (0x5B, true, PhysicalKey::LeftGui),
            (0x5C, true, PhysicalKey::RightGui),
        ];
        for (code, extended, expected) in pairs {
            let sc = ScanCode { code, extended };
            assert_eq!(physical_key(sc), Some(expected), "扫描码 0x{code:02X}");
        }
    }

    #[test]
    fn every_f_key_maps() {
        let function_keys = [
            PhysicalKey::F1,
            PhysicalKey::F2,
            PhysicalKey::F3,
            PhysicalKey::F4,
            PhysicalKey::F5,
            PhysicalKey::F6,
            PhysicalKey::F7,
            PhysicalKey::F8,
            PhysicalKey::F9,
            PhysicalKey::F10,
            PhysicalKey::F11,
            PhysicalKey::F12,
        ];
        let codes = [
            0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58,
        ];
        for (code, expected) in codes.into_iter().zip(function_keys) {
            assert_eq!(physical_key(ScanCode::plain(code)), Some(expected));
        }
    }

    #[test]
    fn unmapped_scancode_returns_none() {
        assert_eq!(physical_key(ScanCode::plain(0x00)), None);
        assert_eq!(physical_key(ScanCode::extended(0x7F)), None);
    }
}
