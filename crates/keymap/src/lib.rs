//! Windows 扫描码到 macOS 虚拟键码的映射。
//!
//! 分两层：
//! 1. [`scancode`]：扫描码 → 物理键（与键盘布局无关）
//! 2. [`keycode`]：物理键 → macOS `CGKeyCode`，修饰键按预设决定去 Cmd 还是 Ctrl
//!
//! 这里只处理"按了哪个键"，不产生字符；字符由 Mac 端输入法决定，
//! 中文输入因此可以正常工作。

pub mod keycode;
pub mod scancode;

pub use keycode::{is_modifier, macos_keycode, ModifierPreset};
pub use scancode::{physical_key, PhysicalKey, ScanCode};

/// 一步完成：Windows 扫描码 → macOS 虚拟键码。
pub fn map_scan_code(sc: ScanCode, preset: ModifierPreset) -> Option<u16> {
    physical_key(sc).and_then(|key| macos_keycode(key, preset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_cmd_c_with_windows_style() {
        // Ctrl（0x1D）在 Windows 习惯下映射为 Cmd，C 是 0x2E
        let cmd = map_scan_code(ScanCode::plain(0x1D), ModifierPreset::WindowsStyle);
        let c = map_scan_code(ScanCode::plain(0x2E), ModifierPreset::WindowsStyle);
        assert_eq!(cmd, Some(keycode::macos::COMMAND));
        assert_eq!(c, Some(keycode::macos::ANSI_C));
    }

    #[test]
    fn maps_cmd_c_with_mac_native() {
        // Win（E0 5B）在 Mac 原生预设下映射为 Cmd
        let cmd = map_scan_code(ScanCode::extended(0x5B), ModifierPreset::MacNative);
        assert_eq!(cmd, Some(keycode::macos::COMMAND));
    }

    #[test]
    fn preset_wire_roundtrip() {
        for preset in [ModifierPreset::MacNative, ModifierPreset::WindowsStyle] {
            assert_eq!(ModifierPreset::from_wire(preset.to_wire()), Some(preset));
        }
        assert_eq!(ModifierPreset::from_wire(2), None);
    }
}
