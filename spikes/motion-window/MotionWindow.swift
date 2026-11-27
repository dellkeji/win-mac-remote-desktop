// 60fps 动态测试画面：全屏黑底 + 用 CADisplayLink 移动的方块。
// 用于给采集/编码探针提供稳定的高频画面变化，避免"静止画面只有十几帧"的误判。

import AppKit

final class MotionView: NSView {
    private let box = CALayer()
    private var link: CADisplayLink?
    private var tick: Double = 0

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        box.backgroundColor = NSColor.systemTeal.cgColor
        box.frame = CGRect(x: 0, y: 0, width: 240, height: 240)
        layer?.addSublayer(box)

        link = displayLink(target: self, selector: #selector(step))
        link?.add(to: .main, forMode: .common)
    }

    required init?(coder: NSCoder) {
        fatalError("不支持从 nib 加载")
    }

    @objc private func step() {
        tick += 1.0 / 60.0
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        let width = Double(bounds.width)
        let height = Double(bounds.height)
        let x = (sin(tick * 1.7) * 0.5 + 0.5) * max(1, width - 240)
        let y = (cos(tick * 2.3) * 0.5 + 0.5) * max(1, height - 240)
        box.frame = CGRect(x: x, y: y, width: 240, height: 240)
        CATransaction.commit()
    }
}

@main
struct MotionApp {
    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)
        guard let screen = NSScreen.main else { return }
        let window = NSWindow(
            contentRect: screen.frame,
            styleMask: [.borderless],
            backing: .buffered,
            defer: false)
        window.contentView = MotionView(frame: screen.frame)
        window.makeKeyAndOrderFront(nil)
        app.activate(ignoringOtherApps: true)
        app.run()
    }
}
