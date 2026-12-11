//! egui 的按键状态 → Windows 扫描码。
//!
//! egui 不提供独立的修饰键事件，只在事件里附带当前修饰键状态，
//! 所以这里同时负责"修饰键变化检测"：调用方每帧把当前修饰键状态传进来，
//! 由本模块差分出 Ctrl/Shift/Alt/Win 的按下与抬起。

use eframe::egui;
use keymap::ScanCode;
use std::collections::BTreeSet;

/// 一个待发送的按键事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u8,
    pub extended: bool,
    pub pressed: bool,
}

impl KeyEvent {
    fn plain(code: u8, pressed: bool) -> Self {
        Self {
            code,
            extended: false,
            pressed,
        }
    }

    fn extended(code: u8, pressed: bool) -> Self {
        Self {
            code,
            extended: true,
            pressed,
        }
    }
}

/// egui 按键 → 扫描码。只覆盖常用键，未覆盖的返回 None。
pub fn scan_code_for(key: egui::Key) -> Option<ScanCode> {
    use egui::Key;
    let plain = |code: u8| Some(ScanCode::plain(code));
    let extended = |code: u8| Some(ScanCode::extended(code));
    match key {
        Key::A => plain(0x1E),
        Key::B => plain(0x30),
        Key::C => plain(0x2E),
        Key::D => plain(0x20),
        Key::E => plain(0x12),
        Key::F => plain(0x21),
        Key::G => plain(0x22),
        Key::H => plain(0x23),
        Key::I => plain(0x17),
        Key::J => plain(0x24),
        Key::K => plain(0x25),
        Key::L => plain(0x26),
        Key::M => plain(0x32),
        Key::N => plain(0x31),
        Key::O => plain(0x18),
        Key::P => plain(0x19),
        Key::Q => plain(0x10),
        Key::R => plain(0x13),
        Key::S => plain(0x1F),
        Key::T => plain(0x14),
        Key::U => plain(0x16),
        Key::V => plain(0x2F),
        Key::W => plain(0x11),
        Key::X => plain(0x2D),
        Key::Y => plain(0x15),
        Key::Z => plain(0x2C),
        Key::Num1 => plain(0x02),
        Key::Num2 => plain(0x03),
        Key::Num3 => plain(0x04),
        Key::Num4 => plain(0x05),
        Key::Num5 => plain(0x06),
        Key::Num6 => plain(0x07),
        Key::Num7 => plain(0x08),
        Key::Num8 => plain(0x09),
        Key::Num9 => plain(0x0A),
        Key::Num0 => plain(0x0B),
        Key::Minus => plain(0x0C),
        Key::Equals => plain(0x0D),
        Key::OpenBracket => plain(0x1A),
        Key::CloseBracket => plain(0x1B),
        Key::Backslash => plain(0x2B),
        Key::Semicolon => plain(0x27),
        Key::Quote => plain(0x28),
        Key::Backtick => plain(0x29),
        Key::Comma => plain(0x33),
        Key::Period => plain(0x34),
        Key::Slash => plain(0x35),
        // egui 用“逻辑键”优先：Shift+; 等组合会给出 Colon / Plus 这类单独变体。
        // 这里映射回物理键；Shift 由 ModifierTracker 负责按下。
        Key::Colon => plain(0x27),
        Key::Plus => plain(0x0D),
        Key::Questionmark => plain(0x35),
        Key::Pipe => plain(0x2B),
        Key::Exclamationmark => plain(0x02),
        Key::OpenCurlyBracket => plain(0x1A),
        Key::CloseCurlyBracket => plain(0x1B),
        Key::Space => plain(0x39),
        Key::Enter => plain(0x1C),
        Key::Escape => plain(0x01),
        Key::Backspace => plain(0x0E),
        Key::Tab => plain(0x0F),
        Key::Delete => extended(0x53),
        Key::Insert => extended(0x52),
        Key::Home => extended(0x47),
        Key::End => extended(0x4F),
        Key::PageUp => extended(0x49),
        Key::PageDown => extended(0x51),
        Key::ArrowLeft => extended(0x4B),
        Key::ArrowRight => extended(0x4D),
        Key::ArrowUp => extended(0x48),
        Key::ArrowDown => extended(0x50),
        Key::F1 => plain(0x3B),
        Key::F2 => plain(0x3C),
        Key::F3 => plain(0x3D),
        Key::F4 => plain(0x3E),
        Key::F5 => plain(0x3F),
        Key::F6 => plain(0x40),
        Key::F7 => plain(0x41),
        Key::F8 => plain(0x42),
        Key::F9 => plain(0x43),
        Key::F10 => plain(0x44),
        Key::F11 => plain(0x57),
        Key::F12 => plain(0x58),
        _ => None,
    }
}

/// 修饰键的扫描码（统一用左侧键：egui 不区分左右）。
const CTRL: u8 = 0x1D;
const SHIFT: u8 = 0x2A;
const ALT: u8 = 0x38;
const SUPER: u8 = 0x5B;

/// 把 egui 的修饰键状态差分成按下/抬起事件。
///
/// egui 只给当前状态，所以用上一帧的状态做差分；顺序上先补齐修饰键，
/// 再交给按键事件，保证 Ctrl+C 这类组合键在远端按正确顺序到达。
#[derive(Default)]
pub struct ModifierTracker {
    down: BTreeSet<u8>,
}

impl ModifierTracker {
    /// 返回本帧需要发送的修饰键事件（按下在前，抬起在后）。
    pub fn update(&mut self, modifiers: egui::Modifiers) -> Vec<KeyEvent> {
        let wanted: [(bool, u8, bool); 4] = [
            (modifiers.ctrl, CTRL, false),
            (modifiers.shift, SHIFT, false),
            (modifiers.alt, ALT, false),
            // 只用物理 Win 键映射到 Command。egui 在 Windows 上把 command 设成 ctrl，
            // 用 `mac_cmd || command` 会让按 Ctrl 时同时发出 Ctrl 和 Cmd。
            (modifiers.mac_cmd, SUPER, true),
        ];
        let mut events = Vec::new();
        for (active, code, extended) in wanted {
            if active && !self.down.contains(&code) {
                self.down.insert(code);
                events.push(if extended {
                    KeyEvent::extended(code, true)
                } else {
                    KeyEvent::plain(code, true)
                });
            }
        }
        for (active, code, extended) in wanted {
            if !active && self.down.contains(&code) {
                self.down.remove(&code);
                events.push(if extended {
                    KeyEvent::extended(code, false)
                } else {
                    KeyEvent::plain(code, false)
                });
            }
        }
        events
    }

    /// 释放全部按下的修饰键（失焦、断开时用）。
    pub fn release_all(&mut self) -> Vec<KeyEvent> {
        let mut events = Vec::new();
        for code in std::mem::take(&mut self.down) {
            events.push(if code == SUPER {
                KeyEvent::extended(SUPER, false)
            } else {
                KeyEvent::plain(code, false)
            });
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letters_and_navigation() {
        assert_eq!(scan_code_for(egui::Key::H).map(|s| s.code), Some(0x23));
        assert_eq!(scan_code_for(egui::Key::Escape).map(|s| s.code), Some(0x01));
        let left = scan_code_for(egui::Key::ArrowLeft).expect("方向键应映射");
        assert_eq!((left.code, left.extended), (0x4B, true));
        assert!(scan_code_for(egui::Key::F13).is_none());
    }

    #[test]
    fn modifiers_are_pressed_before_release() {
        let mut tracker = ModifierTracker::default();
        let down = tracker.update(egui::Modifiers {
            ctrl: true,
            ..Default::default()
        });
        assert_eq!(
            down,
            vec![KeyEvent {
                code: CTRL,
                extended: false,
                pressed: true
            }]
        );
        let none = tracker.update(egui::Modifiers::default());
        assert_eq!(
            none,
            vec![KeyEvent {
                code: CTRL,
                extended: false,
                pressed: false
            }]
        );
    }

    #[test]
    fn win_key_maps_to_mac_command_with_extended_flag() {
        let mut tracker = ModifierTracker::default();
        let events = tracker.update(egui::Modifiers {
            mac_cmd: true,
            ..Default::default()
        });
        assert_eq!(
            events,
            vec![KeyEvent {
                code: SUPER,
                extended: true,
                pressed: true
            }]
        );
        assert_eq!(tracker.release_all().len(), 1);
        assert!(tracker.release_all().is_empty());
    }

    #[test]
    fn shifted_symbols_map_to_physical_keys() {
        // egui 对 Shift+; 给出 Colon 等逻辑键，必须仍能映射到物理键。
        let code = |key: egui::Key| scan_code_for(key).map(|scan| scan.code);
        assert_eq!(code(egui::Key::Colon), Some(0x27));
        assert_eq!(code(egui::Key::Plus), Some(0x0D));
        assert_eq!(code(egui::Key::Questionmark), Some(0x35));
        assert_eq!(code(egui::Key::Pipe), Some(0x2B));
        assert_eq!(code(egui::Key::Exclamationmark), Some(0x02));
        assert_eq!(code(egui::Key::OpenCurlyBracket), Some(0x1A));
        assert_eq!(code(egui::Key::CloseCurlyBracket), Some(0x1B));
    }

    #[test]
    fn ctrl_does_not_send_command() {
        let mut tracker = ModifierTracker::default();
        // Windows 上 egui 的 command 等于 ctrl；不能因此额外发出 Win/Cmd。
        let events = tracker.update(egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        });
        assert_eq!(
            events,
            vec![KeyEvent {
                code: CTRL,
                extended: false,
                pressed: true
            }]
        );
    }

    #[test]
    fn releasing_everything_clears_state() {
        let mut tracker = ModifierTracker::default();
        tracker.update(egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        });
        let mut released: Vec<u8> = tracker.release_all().iter().map(|e| e.code).collect();
        released.sort_unstable();
        assert_eq!(released, vec![CTRL, SHIFT]);
        assert!(tracker.update(egui::Modifiers::default()).is_empty());
    }
}
