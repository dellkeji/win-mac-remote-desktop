//! 物理键到 macOS 虚拟键码（`CGKeyCode`）的映射，以及修饰键预设。

use crate::scancode::PhysicalKey;

/// macOS 虚拟键码，取自 `HIToolbox/Events.h` 的 `kVK_*`。
pub mod macos {
    pub const ANSI_A: u16 = 0x00;
    pub const ANSI_S: u16 = 0x01;
    pub const ANSI_D: u16 = 0x02;
    pub const ANSI_F: u16 = 0x03;
    pub const ANSI_H: u16 = 0x04;
    pub const ANSI_G: u16 = 0x05;
    pub const ANSI_Z: u16 = 0x06;
    pub const ANSI_X: u16 = 0x07;
    pub const ANSI_C: u16 = 0x08;
    pub const ANSI_V: u16 = 0x09;
    pub const ISO_SECTION: u16 = 0x0A;
    pub const ANSI_B: u16 = 0x0B;
    pub const ANSI_Q: u16 = 0x0C;
    pub const ANSI_W: u16 = 0x0D;
    pub const ANSI_E: u16 = 0x0E;
    pub const ANSI_R: u16 = 0x0F;
    pub const ANSI_Y: u16 = 0x10;
    pub const ANSI_T: u16 = 0x11;
    pub const ANSI_1: u16 = 0x12;
    pub const ANSI_2: u16 = 0x13;
    pub const ANSI_3: u16 = 0x14;
    pub const ANSI_4: u16 = 0x15;
    pub const ANSI_6: u16 = 0x16;
    pub const ANSI_5: u16 = 0x17;
    pub const ANSI_EQUAL: u16 = 0x18;
    pub const ANSI_9: u16 = 0x19;
    pub const ANSI_7: u16 = 0x1A;
    pub const ANSI_MINUS: u16 = 0x1B;
    pub const ANSI_8: u16 = 0x1C;
    pub const ANSI_0: u16 = 0x1D;
    pub const ANSI_RIGHT_BRACKET: u16 = 0x1E;
    pub const ANSI_O: u16 = 0x1F;
    pub const ANSI_U: u16 = 0x20;
    pub const ANSI_LEFT_BRACKET: u16 = 0x21;
    pub const ANSI_I: u16 = 0x22;
    pub const ANSI_P: u16 = 0x23;
    pub const RETURN: u16 = 0x24;
    pub const ANSI_L: u16 = 0x25;
    pub const ANSI_J: u16 = 0x26;
    pub const ANSI_QUOTE: u16 = 0x27;
    pub const ANSI_K: u16 = 0x28;
    pub const ANSI_SEMICOLON: u16 = 0x29;
    pub const ANSI_BACKSLASH: u16 = 0x2A;
    pub const ANSI_COMMA: u16 = 0x2B;
    pub const ANSI_SLASH: u16 = 0x2C;
    pub const ANSI_N: u16 = 0x2D;
    pub const ANSI_M: u16 = 0x2E;
    pub const ANSI_PERIOD: u16 = 0x2F;
    pub const TAB: u16 = 0x30;
    pub const SPACE: u16 = 0x31;
    pub const ANSI_GRAVE: u16 = 0x32;
    pub const DELETE: u16 = 0x33;
    pub const ESCAPE: u16 = 0x35;
    pub const RIGHT_COMMAND: u16 = 0x36;
    pub const COMMAND: u16 = 0x37;
    pub const SHIFT: u16 = 0x38;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const OPTION: u16 = 0x3A;
    pub const CONTROL: u16 = 0x3B;
    pub const RIGHT_SHIFT: u16 = 0x3C;
    pub const RIGHT_OPTION: u16 = 0x3D;
    pub const RIGHT_CONTROL: u16 = 0x3E;
    pub const F17: u16 = 0x40;
    pub const KEYPAD_DECIMAL: u16 = 0x41;
    pub const KEYPAD_MULTIPLY: u16 = 0x43;
    pub const KEYPAD_PLUS: u16 = 0x45;
    pub const KEYPAD_CLEAR: u16 = 0x47;
    pub const KEYPAD_DIVIDE: u16 = 0x4B;
    pub const KEYPAD_ENTER: u16 = 0x4C;
    pub const KEYPAD_MINUS: u16 = 0x4E;
    pub const F18: u16 = 0x4F;
    pub const F19: u16 = 0x50;
    pub const KEYPAD_EQUALS: u16 = 0x51;
    pub const KEYPAD_0: u16 = 0x52;
    pub const KEYPAD_1: u16 = 0x53;
    pub const KEYPAD_2: u16 = 0x54;
    pub const KEYPAD_3: u16 = 0x55;
    pub const KEYPAD_4: u16 = 0x56;
    pub const KEYPAD_5: u16 = 0x57;
    pub const KEYPAD_6: u16 = 0x58;
    pub const KEYPAD_7: u16 = 0x59;
    pub const F20: u16 = 0x5A;
    pub const KEYPAD_8: u16 = 0x5B;
    pub const KEYPAD_9: u16 = 0x5C;
    pub const F5: u16 = 0x60;
    pub const F6: u16 = 0x61;
    pub const F7: u16 = 0x62;
    pub const F3: u16 = 0x63;
    pub const F8: u16 = 0x64;
    pub const F9: u16 = 0x65;
    pub const F11: u16 = 0x67;
    pub const F13: u16 = 0x69;
    pub const F16: u16 = 0x6A;
    pub const F14: u16 = 0x6B;
    pub const F10: u16 = 0x6D;
    pub const F12: u16 = 0x6F;
    pub const F15: u16 = 0x71;
    pub const HELP: u16 = 0x72;
    pub const HOME: u16 = 0x73;
    pub const PAGE_UP: u16 = 0x74;
    pub const FORWARD_DELETE: u16 = 0x75;
    pub const F4: u16 = 0x76;
    pub const END: u16 = 0x77;
    pub const F2: u16 = 0x78;
    pub const PAGE_DOWN: u16 = 0x79;
    pub const F1: u16 = 0x7A;
    pub const LEFT_ARROW: u16 = 0x7B;
    pub const RIGHT_ARROW: u16 = 0x7C;
    pub const DOWN_ARROW: u16 = 0x7D;
    pub const UP_ARROW: u16 = 0x7E;
}

/// 修饰键映射预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModifierPreset {
    /// Win→Cmd，Alt→Option，Ctrl→Ctrl。适合习惯 macOS 快捷键的人。
    #[default]
    MacNative,
    /// Ctrl→Cmd，Win→Ctrl，Alt→Option。把 Windows 肌肉记忆平移到 Mac。
    WindowsStyle,
}

impl ModifierPreset {
    pub const fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::MacNative),
            1 => Some(Self::WindowsStyle),
            _ => None,
        }
    }

    pub const fn to_wire(self) -> u8 {
        match self {
            Self::MacNative => 0,
            Self::WindowsStyle => 1,
        }
    }
}

/// 物理键对应的 macOS 虚拟键码。没有对应键（如 Pause）返回 `None`。
pub fn macos_keycode(key: PhysicalKey, preset: ModifierPreset) -> Option<u16> {
    use macos as k;
    use PhysicalKey::*;

    let code = match key {
        KeyA => k::ANSI_A,
        KeyS => k::ANSI_S,
        KeyD => k::ANSI_D,
        KeyF => k::ANSI_F,
        KeyH => k::ANSI_H,
        KeyG => k::ANSI_G,
        KeyZ => k::ANSI_Z,
        KeyX => k::ANSI_X,
        KeyC => k::ANSI_C,
        KeyV => k::ANSI_V,
        KeyB => k::ANSI_B,
        KeyQ => k::ANSI_Q,
        KeyW => k::ANSI_W,
        KeyE => k::ANSI_E,
        KeyR => k::ANSI_R,
        KeyY => k::ANSI_Y,
        KeyT => k::ANSI_T,
        KeyO => k::ANSI_O,
        KeyU => k::ANSI_U,
        KeyI => k::ANSI_I,
        KeyP => k::ANSI_P,
        KeyL => k::ANSI_L,
        KeyJ => k::ANSI_J,
        KeyK => k::ANSI_K,
        KeyN => k::ANSI_N,
        KeyM => k::ANSI_M,

        Digit1 => k::ANSI_1,
        Digit2 => k::ANSI_2,
        Digit3 => k::ANSI_3,
        Digit4 => k::ANSI_4,
        Digit5 => k::ANSI_5,
        Digit6 => k::ANSI_6,
        Digit7 => k::ANSI_7,
        Digit8 => k::ANSI_8,
        Digit9 => k::ANSI_9,
        Digit0 => k::ANSI_0,

        Minus => k::ANSI_MINUS,
        Equal => k::ANSI_EQUAL,
        LeftBracket => k::ANSI_LEFT_BRACKET,
        RightBracket => k::ANSI_RIGHT_BRACKET,
        Semicolon => k::ANSI_SEMICOLON,
        Quote => k::ANSI_QUOTE,
        Backquote => k::ANSI_GRAVE,
        Backslash => k::ANSI_BACKSLASH,
        Comma => k::ANSI_COMMA,
        Period => k::ANSI_PERIOD,
        Slash => k::ANSI_SLASH,
        IsoSection => k::ISO_SECTION,

        Escape => k::ESCAPE,
        Tab => k::TAB,
        CapsLock => k::CAPS_LOCK,
        Space => k::SPACE,
        Enter => k::RETURN,
        Backspace => k::DELETE,
        Delete => k::FORWARD_DELETE,
        Insert => k::HELP,
        Home => k::HOME,
        End => k::END,
        PageUp => k::PAGE_UP,
        PageDown => k::PAGE_DOWN,
        ArrowUp => k::UP_ARROW,
        ArrowDown => k::DOWN_ARROW,
        ArrowLeft => k::LEFT_ARROW,
        ArrowRight => k::RIGHT_ARROW,

        LeftShift => k::SHIFT,
        RightShift => k::RIGHT_SHIFT,
        LeftAlt => k::OPTION,
        RightAlt => k::RIGHT_OPTION,

        LeftCtrl => match preset {
            ModifierPreset::MacNative => k::CONTROL,
            ModifierPreset::WindowsStyle => k::COMMAND,
        },
        RightCtrl => match preset {
            ModifierPreset::MacNative => k::RIGHT_CONTROL,
            ModifierPreset::WindowsStyle => k::RIGHT_COMMAND,
        },
        LeftGui => match preset {
            ModifierPreset::MacNative => k::COMMAND,
            ModifierPreset::WindowsStyle => k::CONTROL,
        },
        RightGui => match preset {
            ModifierPreset::MacNative => k::RIGHT_COMMAND,
            ModifierPreset::WindowsStyle => k::RIGHT_CONTROL,
        },

        Numpad0 => k::KEYPAD_0,
        Numpad1 => k::KEYPAD_1,
        Numpad2 => k::KEYPAD_2,
        Numpad3 => k::KEYPAD_3,
        Numpad4 => k::KEYPAD_4,
        Numpad5 => k::KEYPAD_5,
        Numpad6 => k::KEYPAD_6,
        Numpad7 => k::KEYPAD_7,
        Numpad8 => k::KEYPAD_8,
        Numpad9 => k::KEYPAD_9,
        NumpadDecimal => k::KEYPAD_DECIMAL,
        NumpadPlus => k::KEYPAD_PLUS,
        NumpadMinus => k::KEYPAD_MINUS,
        NumpadMultiply => k::KEYPAD_MULTIPLY,
        NumpadDivide => k::KEYPAD_DIVIDE,
        NumpadEnter => k::KEYPAD_ENTER,
        NumpadEquals => k::KEYPAD_EQUALS,
        NumpadClear => k::KEYPAD_CLEAR,

        F1 => k::F1,
        F2 => k::F2,
        F3 => k::F3,
        F4 => k::F4,
        F5 => k::F5,
        F6 => k::F6,
        F7 => k::F7,
        F8 => k::F8,
        F9 => k::F9,
        F10 => k::F10,
        F11 => k::F11,
        F12 => k::F12,
        F13 => k::F13,
        F14 => k::F14,
        F15 => k::F15,
        F16 => k::F16,
        F17 => k::F17,
        F18 => k::F18,
        F19 => k::F19,
        F20 => k::F20,

        // macOS 没有对应键，或暂不支持
        F21 | F22 | F23 | F24 | PrintScreen | ScrollLock | Pause | Menu => return None,
    };

    Some(code)
}

/// 是否是修饰键。用于客户端在失焦时补发"抬起"，避免 Mac 端粘键。
pub const fn is_modifier(key: PhysicalKey) -> bool {
    matches!(
        key,
        PhysicalKey::LeftShift
            | PhysicalKey::RightShift
            | PhysicalKey::LeftCtrl
            | PhysicalKey::RightCtrl
            | PhysicalKey::LeftAlt
            | PhysicalKey::RightAlt
            | PhysicalKey::LeftGui
            | PhysicalKey::RightGui
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_map_to_ansi_codes() {
        assert_eq!(
            macos_keycode(PhysicalKey::KeyA, ModifierPreset::MacNative),
            Some(0x00)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::KeyS, ModifierPreset::MacNative),
            Some(0x01)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::KeyQ, ModifierPreset::MacNative),
            Some(0x0C)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::KeyM, ModifierPreset::MacNative),
            Some(0x2E)
        );
    }

    #[test]
    fn arrow_keys_use_76_to_7e() {
        assert_eq!(
            macos_keycode(PhysicalKey::ArrowLeft, ModifierPreset::MacNative),
            Some(0x7B)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::ArrowRight, ModifierPreset::MacNative),
            Some(0x7C)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::ArrowDown, ModifierPreset::MacNative),
            Some(0x7D)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::ArrowUp, ModifierPreset::MacNative),
            Some(0x7E)
        );
    }

    #[test]
    fn mac_native_preset_maps_win_to_command() {
        let p = ModifierPreset::MacNative;
        assert_eq!(macos_keycode(PhysicalKey::LeftGui, p), Some(macos::COMMAND));
        assert_eq!(
            macos_keycode(PhysicalKey::RightGui, p),
            Some(macos::RIGHT_COMMAND)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::LeftCtrl, p),
            Some(macos::CONTROL)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::RightCtrl, p),
            Some(macos::RIGHT_CONTROL)
        );
        assert_eq!(macos_keycode(PhysicalKey::LeftAlt, p), Some(macos::OPTION));
    }

    #[test]
    fn windows_style_preset_maps_ctrl_to_command() {
        let p = ModifierPreset::WindowsStyle;
        assert_eq!(
            macos_keycode(PhysicalKey::LeftCtrl, p),
            Some(macos::COMMAND)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::RightCtrl, p),
            Some(macos::RIGHT_COMMAND)
        );
        assert_eq!(macos_keycode(PhysicalKey::LeftGui, p), Some(macos::CONTROL));
        assert_eq!(
            macos_keycode(PhysicalKey::RightGui, p),
            Some(macos::RIGHT_CONTROL)
        );
        // Alt 与 Shift 两套预设一致
        assert_eq!(macos_keycode(PhysicalKey::LeftAlt, p), Some(macos::OPTION));
        assert_eq!(macos_keycode(PhysicalKey::LeftShift, p), Some(macos::SHIFT));
    }

    #[test]
    fn numpad_is_distinct_from_arrow_row() {
        assert_eq!(
            macos_keycode(PhysicalKey::Numpad4, ModifierPreset::MacNative),
            Some(0x56)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::NumpadEnter, ModifierPreset::MacNative),
            Some(0x4C)
        );
        assert_eq!(
            macos_keycode(PhysicalKey::NumpadClear, ModifierPreset::MacNative),
            Some(0x47)
        );
    }

    #[test]
    fn unsupported_keys_return_none() {
        for key in [
            PhysicalKey::Pause,
            PhysicalKey::PrintScreen,
            PhysicalKey::ScrollLock,
            PhysicalKey::Menu,
            PhysicalKey::F24,
        ] {
            assert_eq!(
                macos_keycode(key, ModifierPreset::MacNative),
                None,
                "{key:?}"
            );
        }
    }

    #[test]
    fn every_supported_key_has_a_distinct_code() {
        use crate::scancode::{physical_key, ScanCode};
        use std::collections::HashMap;

        let mut seen: HashMap<u16, u8> = HashMap::new();
        for code in 0u8..=0xFF {
            for extended in [false, true] {
                let sc = ScanCode { code, extended };
                let Some(key) = physical_key(sc) else {
                    continue;
                };
                let Some(mapped) = macos_keycode(key, ModifierPreset::MacNative) else {
                    continue;
                };
                // 左右修饰键与同一键的不同物理位置允许重复：这里只检查非修饰键
                if is_modifier(key) {
                    continue;
                }
                if let Some(previous) = seen.insert(mapped, code) {
                    panic!("macOS 键码 0x{mapped:02X} 被扫描码 0x{previous:02X} 与 0x{code:02X} 重复使用");
                }
            }
        }
    }
}
