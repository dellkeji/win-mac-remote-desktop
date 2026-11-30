// P6 验证：向系统注入键盘与鼠标事件（CGEventPost）。
//
// 需要"辅助功能"权限。首次运行会调用 AXIsProcessTrustedWithOptions 让系统把本程序
// 加入授权列表，然后在"系统设置 → 隐私与安全性 → 辅助功能"里打开开关。
//
// 用法：
//   inject-probe --ax-check                只检查/触发授权
//   inject-probe --text "Hello"            输入 ASCII 文本
//   inject-probe --combo cmd+a             组合键（cmd/ctrl/alt/shift + 字母、数字或按键名）
//   inject-probe --click 600 400           左键单击
//   inject-probe --scroll -120             滚轮（正数向上）
//
// 只做验证用，不是最终实现：最终实现会接 keymap crate 的扫描码映射。

import AppKit
import CoreGraphics
import Foundation

// MARK: - 按键表（US 布局，与 keymap crate 保持一致）

private let charToKey: [Character: (CGKeyCode, Bool)] = {
    var map: [Character: (CGKeyCode, Bool)] = [:]
    let letters: [(Character, CGKeyCode)] = [
        ("a", 0x00), ("s", 0x01), ("d", 0x02), ("f", 0x03), ("h", 0x04), ("g", 0x05),
        ("z", 0x06), ("x", 0x07), ("c", 0x08), ("v", 0x09), ("b", 0x0B), ("q", 0x0C),
        ("w", 0x0D), ("e", 0x0E), ("r", 0x0F), ("y", 0x10), ("t", 0x11), ("o", 0x1F),
        ("u", 0x20), ("i", 0x22), ("p", 0x23), ("l", 0x25), ("j", 0x26), ("k", 0x28),
        ("n", 0x2D), ("m", 0x2E),
    ]
    for (character, code) in letters {
        map[character] = (code, false)
        map[Character(character.uppercased())] = (code, true)
    }
    let digits: [(Character, CGKeyCode)] = [
        ("1", 0x12), ("2", 0x13), ("3", 0x14), ("4", 0x15), ("5", 0x17),
        ("6", 0x16), ("7", 0x1A), ("8", 0x1C), ("9", 0x19), ("0", 0x1D),
    ]
    for (character, code) in digits {
        map[character] = (code, false)
    }
    let symbols: [(Character, CGKeyCode, Bool)] = [
        (" ", 0x31, false), ("-", 0x1B, false), ("=", 0x18, false), ("[", 0x21, false),
        ("]", 0x1E, false), (";", 0x29, false), ("'", 0x27, false), ("`", 0x32, false),
        ("\\", 0x2A, false), (",", 0x2B, false), (".", 0x2F, false), ("/", 0x2C, false),
        ("_", 0x1B, true), ("+", 0x18, true), ("{", 0x21, true), ("}", 0x1E, true),
        (":", 0x29, true), ("\"", 0x27, true), ("~", 0x32, true), ("|", 0x2A, true),
        ("<", 0x2B, true), (">", 0x2F, true), ("?", 0x2C, true),
        ("!", 0x12, true), ("@", 0x13, true), ("#", 0x14, true), ("$", 0x15, true),
        ("%", 0x17, true), ("^", 0x16, true), ("&", 0x1A, true), ("*", 0x1C, true),
        ("(", 0x19, true), (")", 0x1D, true),
    ]
    for (character, code, shift) in symbols {
        map[character] = (code, shift)
    }
    return map
}()

private let namedKeys: [String: CGKeyCode] = [
    "return": 0x24, "enter": 0x24, "tab": 0x30, "space": 0x31, "escape": 0x35,
    "backspace": 0x33, "delete": 0x75, "left": 0x7B, "right": 0x7C, "down": 0x7D, "up": 0x7E,
    "home": 0x73, "end": 0x77, "pageup": 0x74, "pagedown": 0x79,
]

private let modifierFlags: [String: CGEventFlags] = [
    "cmd": .maskCommand, "command": .maskCommand,
    "ctrl": .maskControl, "control": .maskControl,
    "alt": .maskAlternate, "option": .maskAlternate,
    "shift": .maskShift,
]

private let modifierKeyCodes: [String: CGKeyCode] = [
    "cmd": 0x37, "command": 0x37, "ctrl": 0x3B, "control": 0x3B,
    "alt": 0x3A, "option": 0x3A, "shift": 0x38,
]

private func post(_ event: CGEvent?) {
    event?.post(tap: .cghidEventTap)
}

private func typeCharacter(_ character: Character) {
    guard let (code, shift) = charToKey[character] else {
        print("跳过不支持的字符：\(character)")
        return
    }
    let source = CGEventSource(stateID: .hidSystemState)
    if shift {
        post(CGEvent(keyboardEventSource: source, virtualKey: 0x38, keyDown: true))
        usleep(6000)
    }
    post(CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true))
    usleep(8000)
    post(CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false))
    usleep(12000)
    if shift {
        post(CGEvent(keyboardEventSource: source, virtualKey: 0x38, keyDown: false))
        usleep(6000)
    }
}

private func type(_ text: String) {
    for character in text {
        typeCharacter(character)
        usleep(15000)
    }
}

private func combo(_ spec: String) {
    let parts = spec.lowercased().split(separator: "+").map(String.init)
    guard let last = parts.last else { return }
    let modifiers = parts.dropLast().compactMap { modifierFlags[$0] }

    let code: CGKeyCode
    if let named = namedKeys[last] {
        code = named
    } else if let character = last.first, let entry = charToKey[character] {
        code = entry.0
    } else {
        print("不认识的按键：\(last)")
        return
    }

    var flags: CGEventFlags = []
    for modifier in modifiers { flags.insert(modifier) }

    let source = CGEventSource(stateID: .hidSystemState)
    // 显式按下修饰键，避免只设 flags 在部分应用里不生效
    for part in parts.dropLast() {
        if let modifierCode = modifierKeyCodes[part] {
            post(CGEvent(keyboardEventSource: source, virtualKey: modifierCode, keyDown: true))
            usleep(6000)
        }
    }
    let down = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true)
    down?.flags = flags
    post(down)
    usleep(12000)
    let up = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false)
    up?.flags = flags
    post(up)
    usleep(8000)
    for part in parts.dropLast().reversed() {
        if let modifierCode = modifierKeyCodes[part] {
            post(CGEvent(keyboardEventSource: source, virtualKey: modifierCode, keyDown: false))
            usleep(6000)
        }
    }
}

private func click(x: Double, y: Double) {
    let point = CGPoint(x: x, y: y)
    let source = CGEventSource(stateID: .hidSystemState)
    post(CGEvent(mouseEventSource: source, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left))
    usleep(12000)
    post(CGEvent(mouseEventSource: source, mouseType: .leftMouseDown, mouseCursorPosition: point, mouseButton: .left))
    usleep(15000)
    post(CGEvent(mouseEventSource: source, mouseType: .leftMouseUp, mouseCursorPosition: point, mouseButton: .left))
}

private func scroll(_ amount: Int32) {
    let source = CGEventSource(stateID: .hidSystemState)
    post(CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 1, wheel1: amount, wheel2: 0, wheel3: 0))
}

// MARK: - 入口

private func accessibilityTrusted(prompt: Bool) -> Bool {
    let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
    let options = [key: prompt] as CFDictionary
    return AXIsProcessTrustedWithOptions(options)
}

@main
struct InjectProbe {
    static func main() {
        let arguments = CommandLine.arguments
        let trusted = accessibilityTrusted(prompt: arguments.contains("--ax-check"))
        print("辅助功能权限：\(trusted ? "已授予" : "未授予")")

        guard arguments.count > 1 else { return }
        switch arguments[1] {
        case "--ax-check":
            break
        case "--text":
            guard arguments.count > 2 else { return }
            type(arguments[2])
            print("已输入文本，长度 \(arguments[2].count)")
        case "--combo":
            guard arguments.count > 2 else { return }
            combo(arguments[2])
            print("已发送组合键 \(arguments[2])")
        case "--click":
            guard arguments.count > 3, let x = Double(arguments[2]), let y = Double(arguments[3]) else { return }
            click(x: x, y: y)
            print("已点击 (\(x), \(y))")
        case "--scroll":
            guard arguments.count > 2, let delta = Int32(arguments[2]) else { return }
            scroll(delta)
            print("已滚动 \(delta)")
        default:
            print("未知参数 \(arguments[1])")
        }
    }
}
