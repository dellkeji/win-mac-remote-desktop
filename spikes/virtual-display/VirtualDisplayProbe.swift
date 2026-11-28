// P3 验证：私有 API 创建虚拟显示器，并确认系统与 ScreenCaptureKit 都能看到它。

import AppKit
import CoreGraphics
import ScreenCaptureKit

private func listDisplays(_ title: String) {
    var count: UInt32 = 0
    CGGetActiveDisplayList(0, nil, &count)
    var identifiers = [CGDirectDisplayID](repeating: 0, count: Int(max(count, 1)))
    CGGetActiveDisplayList(count, &identifiers, &count)
    print("\(title)：\(count) 块屏幕")
    for identifier in identifiers.prefix(Int(count)) {
        print(
            "  id=\(identifier) \(CGDisplayPixelsWide(identifier))x\(CGDisplayPixelsHigh(identifier)) "
                + "主屏=\(CGDisplayIsMain(identifier) != 0)")
    }
}

@main
struct VirtualDisplayProbe {
    static func main() async {
        let width = 2560
        let height = 1440

        listDisplays("创建前")

        print("创建虚拟显示器 \(width)x\(height) HiDPI")
        let identifier = VDCreateDisplay("WinMacRemote VD", Int32(width), Int32(height), true, 60)
        guard identifier != 0 else {
            print("失败：\(String(cString: VDLastError()))")
            return
        }
        print("已创建 displayID=\(identifier)")

        try? await Task.sleep(nanoseconds: 2_000_000_000)
        listDisplays("创建后")

        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                false, onScreenWindowsOnly: true)
            print("ScreenCaptureKit 可见显示器：\(content.displays.count)")
            for display in content.displays {
                print("  SCDisplay id=\(display.displayID) \(display.width)x\(display.height)")
            }
            if let target = content.displays.first(where: { $0.displayID == identifier }) {
                let configuration = SCStreamConfiguration()
                configuration.width = target.width
                configuration.height = target.height
                configuration.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                let filter = SCContentFilter(display: target, excludingWindows: [])
                let stream = SCStream(filter: filter, configuration: configuration, delegate: nil)
                print("虚拟显示器可被 SCK 选中：\(target.width)x\(target.height)")
                _ = stream
            } else {
                print("警告：SCK 列表里没有找到虚拟显示器")
            }
        } catch {
            print("SCK 列出失败：\(error)")
        }

        try? await Task.sleep(nanoseconds: 3_000_000_000)
        print("销毁")
        VDDestroyDisplay()
        try? await Task.sleep(nanoseconds: 2_000_000_000)
        listDisplays("销毁后")
    }
}
