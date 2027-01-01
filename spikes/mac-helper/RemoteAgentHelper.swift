// Mac 端采集编码助手。
//
// 由 Rust 主进程拉起，负责：
//   - ScreenCaptureKit 采集屏幕
//   - VideoToolbox H.264 硬编（实时模式、无 B 帧）
//   - 把编码帧按"长度前缀 + proto 帧头 + 数据"写到 stdout
//   - 从 stdin 读取文本命令并注入键鼠事件
//
// 之所以分成独立进程：Swift 处理 ScreenCaptureKit/VideoToolbox/CGEvent 比 Rust 直接
// 调 objc2 更省事，而且主进程（Rust）只管网络与协议，职责清晰。
//
// stdin 命令（每行一条）：
//   vk <macOS 虚拟键码> <0|1>   按下/抬起一个键
//   move <x> <y>                移动鼠标（屏幕像素坐标）
//   click/rclick/mclick <0|1>    左/右/中键按下/抬起
//   wheel <dx> <dy>             滚轮（像素单位）
//   caps <0|1>                  绝对设置 CapsLock 开关（与当前不同才注入一次）
//   keyframe                    下一帧强制关键帧
//   quit                        退出

import AppKit
import CoreGraphics
import CoreMedia
import CoreVideo
import Foundation
import ImageIO
import ScreenCaptureKit
import UniformTypeIdentifiers
import VideoToolbox

// MARK: - 帧输出

private let output = FileHandle.standardOutput
private let errorOutput = FileHandle.standardError

private func log(_ message: String) {
    errorOutput.write(Data((message + "\n").utf8))
}

private func putVarint(_ value: UInt64, into bytes: inout [UInt8]) {
    var remaining = value
    repeat {
        var byte = UInt8(remaining & 0x7F)
        remaining >>= 7
        if remaining != 0 { byte |= 0x80 }
        bytes.append(byte)
    } while remaining != 0
}

private enum FrameKind: UInt8 {
    case video = 0
    /// 光标形状：帧头宽高 = 采集画面像素尺寸，body = hot_x u16 BE + hot_y u16 BE + PNG。
    case cursor = 1
    case clipboard = 2
    /// 音频：交错 s16le PCM，帧头 width = 采样率，height = 声道数。
    case audio = 3
    /// 助手私有状态：body 为一个 StatusReport 数值，帧头宽高为零。
    case status = 4
    /// 助手私有显示器列表：body = [count u8][index u8, width u16 BE, height u16 BE, main u8]...
    case displayList = 5
    /// 无损 PNG 静帧：画面静止后用 BGRA 抓图编码成 PNG，4:4:4 逐像素无损。
    case still = 6
}

/// 剪贴板帧 body 的首字节格式，与 proto::ClipFormat 保持一致。
private enum ClipFormat: UInt8 {
    case utf8 = 0
    case png = 2
}

/// 与 proto::StatusReport 的 wire 数值保持一致。
private enum StatusReport: UInt8 {
    case ok = 0
    case missingScreenCapturePermission = 1
    case missingAccessibilityPermission = 2
    case waitingForScreenApproval = 3
}

/// 多个线程（编码回调、剪贴板轮询、音频回调）都要写 stdout，
/// 必须整帧一次写出，否则帧边界会被交错写入破坏。
private let outputLock = NSLock()

private func emitFrame(header: [UInt8], body: Data) {
    var packet = Data(capacity: 4 + header.count + body.count)
    var total = UInt32(header.count + body.count).bigEndian
    packet.append(Data(bytes: &total, count: 4))
    packet.append(contentsOf: header)
    packet.append(body)
    outputLock.lock()
    output.write(packet)
    outputLock.unlock()
}

/// 把 ScreenCaptureKit 给的音频（通常是 Float32 非交错）转成交错 s16le。
private func interleavedPCM16(from sampleBuffer: CMSampleBuffer) -> (data: Data, channels: Int)? {
    guard
        let format = CMSampleBufferGetFormatDescription(sampleBuffer),
        let asbdPointer = CMAudioFormatDescriptionGetStreamBasicDescription(format)
    else { return nil }
    let asbd = asbdPointer.pointee
    guard asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0, asbd.mBitsPerChannel == 32 else {
        return nil
    }
    let channels = Int(asbd.mChannelsPerFrame)
    let frames = CMSampleBufferGetNumSamples(sampleBuffer)
    guard channels > 0, frames > 0 else { return nil }

    var sizeNeeded = 0
    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, bufferListSizeNeededOut: &sizeNeeded, bufferListOut: nil,
        bufferListSize: 0, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
        flags: 0, blockBufferOut: nil)
    guard sizeNeeded > 0 else { return nil }

    let raw = UnsafeMutableRawPointer.allocate(byteCount: sizeNeeded, alignment: 16)
    defer { raw.deallocate() }
    let list = raw.bindMemory(to: AudioBufferList.self, capacity: 1)
    var block: CMBlockBuffer?
    let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, bufferListSizeNeededOut: nil, bufferListOut: list,
        bufferListSize: sizeNeeded, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
        flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, blockBufferOut: &block)
    guard status == noErr else { return nil }

    let buffers = UnsafeMutableAudioBufferListPointer(list)
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0
    var samples = [Int16](repeating: 0, count: frames * channels)
    for channel in 0..<channels {
        let source: UnsafeMutablePointer<Float>?
        if planar {
            guard channel < buffers.count else { continue }
            source = buffers[channel].mData?.assumingMemoryBound(to: Float.self)
        } else {
            source = buffers[0].mData?.assumingMemoryBound(to: Float.self)
        }
        guard let source else { continue }
        for index in 0..<frames {
            let value = planar ? source[index] : source[index * channels + channel]
            let clamped = max(-1.0, min(1.0, value))
            samples[index * channels + channel] = Int16(clamped * 32767.0)
        }
    }
    let data = samples.withUnsafeBufferPointer { Data(buffer: $0) }
    _ = block
    return (data, channels)
}

private func writeFrameHeader(
    frameId: UInt64, ptsUS: UInt64, width: Int, height: Int, keyframe: Bool,
    kind: FrameKind = .video
) -> [UInt8] {
    var header: [UInt8] = [kind.rawValue]
    putVarint(frameId, into: &header)
    putVarint(ptsUS, into: &header)
    putVarint(UInt64(width), into: &header)
    putVarint(UInt64(height), into: &header)
    header.append(keyframe ? 1 : 0)
    return header
}

// MARK: - 编码器

final class Encoder {
    private var session: VTCompressionSession?
    private let width: Int
    private let height: Int
    private let baseBitrate: Int
    private var frameId: UInt64 = 0
    private var forceKeyframe = false
    private var restoreAfterFrame = false
    private let lock = NSLock()
    var isReady: Bool { session != nil }

    init(width: Int, height: Int, bitrate: Int, fps: Int) {
        self.width = width
        self.height = height
        self.baseBitrate = bitrate

        let specification: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true
        ]
        let attributes: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
        ]
        var created: VTCompressionSession?
        let context = Unmanaged.passUnretained(self).toOpaque()
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: Int32(width),
            height: Int32(height),
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: specification as CFDictionary,
            imageBufferAttributes: attributes as CFDictionary,
            compressedDataAllocator: nil,
            outputCallback: encodeCallback,
            refcon: context,
            compressionSessionOut: &created
        )
        guard status == noErr, let session = created else {
            log("创建 H.264 编码器失败：\(status)")
            return
        }
        self.session = session

        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        // 显式标注 BT.709 矩阵 + 限幅（16–235）：Windows 客户端按这个标准做 YUV→RGB。
        // 不写的话由 VideoToolbox 按分辨率/来源自己挑，不同系统版本可能不一致，客户端就无法还原正确的颜色。
        // 传递函数必须标成 sRGB（与采集源一致）：标成 BT.709 会让 VT 把 sRGB 曲线转换成 709 OETF，
        // 客户端并不会反转，结果中灰 128 变成 116（实测）；sRGB 与 709 的原色相同，所以原色照旧用 709。
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_ColorPrimaries,
            value: kCVImageBufferColorPrimaries_ITU_R_709_2)
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_TransferFunction,
            value: kCVImageBufferTransferFunction_sRGB)
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_YCbCrMatrix,
            value: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        // 关键帧间隔 1 秒：静止屏幕下补帧频繁，短 GOP 恢复更快
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_MaxKeyFrameInterval,
            value: NSNumber(value: fps))
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: fps))
        VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_AverageBitRate,
            value: NSNumber(value: bitrate))
        VTCompressionSessionPrepareToEncodeFrames(session)
    }

    /// 切换显示器（分辨率可能不同）前释放旧会话。
    func shutdown() {
        guard let session else { return }
        VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
        VTCompressionSessionInvalidate(session)
        self.session = nil
    }

    func setBitrate(kbps: Int) {
        guard let session else { return }
        let result = VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_AverageBitRate,
            value: NSNumber(value: kbps * 1000))
        log("码率调整为 \(kbps) kbps，结果 \(result)")
    }

    func requestKeyframe() {
        lock.lock()
        forceKeyframe = true
        lock.unlock()
    }

    /// 静止画面精修：临时抬高码率 + 强制关键帧编一帧，编完在回调里恢复码率。
    func requestStill() {
        guard let session else { return }
        let boost = max(baseBitrate * 2, 24_000_000)
        let result = VTSessionSetProperty(
            session, key: kVTCompressionPropertyKey_AverageBitRate,
            value: NSNumber(value: boost))
        log("静帧精修：码率临时提升到 \(boost / 1000) kbps，结果 \(result)")
        lock.lock()
        forceKeyframe = true
        restoreAfterFrame = true
        lock.unlock()
    }

    func encode(_ buffer: CVPixelBuffer, pts: CMTime) {
        guard let session else { return }
        lock.lock()
        let force = forceKeyframe
        forceKeyframe = false
        lock.unlock()
        let properties: CFDictionary? =
            force ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: buffer,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: properties,
            sourceFrameRefcon: nil,
            infoFlagsOut: nil
        )
    }

    fileprivate func handle(sampleBuffer: CMSampleBuffer, flags: VTEncodeInfoFlags) {
        guard !flags.contains(.frameDropped) else { return }
        guard let block = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        var length = 0
        var pointer: UnsafeMutablePointer<Int8>?
        let status = CMBlockBufferGetDataPointer(
            block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &length,
            dataPointerOut: &pointer)
        guard status == kCMBlockBufferNoErr, let pointer, length > 0 else { return }

        var keyframe = true
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(
            sampleBuffer, createIfNecessary: false) as? [[CFString: Any]],
            let first = attachments.first,
            let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool
        {
            keyframe = !notSync
        }

        // SPS/PPS 在格式描述里，不在码流里。每帧都补一遍：
        // openh264 在只有关键帧带参数集时会在后续 P 帧报 dsNoParamSets。
        var parameterSets = Data()
        if let format = CMSampleBufferGetFormatDescription(sampleBuffer) {
            for set in h264ParameterSets(from: format) {
                var setLength = UInt32(set.count).bigEndian
                parameterSets.append(Data(bytes: &setLength, count: 4))
                parameterSets.append(set)
            }
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsUS = UInt64(max(0, pts.seconds) * 1_000_000)

        if frameId % 60 == 0 {
            log("已编码 \(frameId) 帧，keyframe=\(keyframe)")
        }
        frameId += 1
        let header = writeFrameHeader(
            frameId: frameId, ptsUS: ptsUS, width: width, height: height, keyframe: keyframe)
        var body = parameterSets
        body.append(Data(bytes: pointer, count: length))
        emitFrame(header: header, body: body)
        lock.lock()
        let restore = restoreAfterFrame
        restoreAfterFrame = false
        lock.unlock()
        if restore, let session {
            let result = VTSessionSetProperty(
                session, key: kVTCompressionPropertyKey_AverageBitRate,
                value: NSNumber(value: baseBitrate))
            log("静帧精修完成，码率恢复 \(baseBitrate / 1000) kbps，结果 \(result)")
        }
    }

    private func h264ParameterSets(from format: CMFormatDescription) -> [Data] {
        var count = 0
        guard
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format, parameterSetIndex: 0, parameterSetPointerOut: nil,
                parameterSetSizeOut: nil, parameterSetCountOut: &count,
                nalUnitHeaderLengthOut: nil) == noErr
        else { return [] }

        var sets: [Data] = []
        for index in 0..<count {
            var pointer: UnsafePointer<UInt8>?
            var size = 0
            guard
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format, parameterSetIndex: index, parameterSetPointerOut: &pointer,
                    parameterSetSizeOut: &size, parameterSetCountOut: nil,
                    nalUnitHeaderLengthOut: nil) == noErr,
                let pointer, size > 0
            else { continue }
            sets.append(Data(bytes: pointer, count: size))
        }
        return sets
    }
}

private let encodeCallback: VTCompressionOutputCallback = {
    refcon, _, status, flags, sampleBuffer in
    guard let refcon, status == noErr, let sampleBuffer else { return }
    let encoder = Unmanaged<Encoder>.fromOpaque(refcon).takeUnretainedValue()
    encoder.handle(sampleBuffer: sampleBuffer, flags: flags)
}

// MARK: - 输入注入

// 所有注入和清理均由主队列执行，只记录本助手实际注入的键/按钮。
private var heldKeys = Set<UInt16>()
private var heldButtons = Set<UInt32>()

/// 当前注入中按住的修饰键 → CGEventFlags。
///
/// 只发按键事件、不设 flags 的话，应用收到的就是"无修饰的 C"，Cmd+C / Ctrl+C
/// 这类快捷键不会成立。修饰键虚拟键码见 HIToolbox/Events.h 的 kVK_*。
private func injectedModifierFlags() -> CGEventFlags {
    var flags: CGEventFlags = []
    if heldKeys.contains(0x37) || heldKeys.contains(0x36) { flags.insert(.maskCommand) }
    if heldKeys.contains(0x38) || heldKeys.contains(0x3C) { flags.insert(.maskShift) }
    if heldKeys.contains(0x3A) || heldKeys.contains(0x3D) { flags.insert(.maskAlternate) }
    if heldKeys.contains(0x3B) || heldKeys.contains(0x3E) { flags.insert(.maskControl) }
    return flags
}

private func postKey(code: UInt16, pressed: Bool) {
    guard pressed || heldKeys.contains(code) else { return }
    let source = CGEventSource(stateID: .hidSystemState)
    guard let event = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: pressed)
    else { return }
    if pressed { heldKeys.insert(code) }
    event.flags = injectedModifierFlags()
    event.post(tap: .cghidEventTap)
    if !pressed { heldKeys.remove(code) }
}

/// 当前被采集显示器在全局坐标（点）里的左上角。客户端发来的坐标相对于被采集的那块屏，
/// 注入时要加上它，副屏才会落到正确位置。
private var displayOrigin = CGPoint.zero

/// 最近一次 `move` 命令的目标位置（全局坐标）。点击一律用它，而不是去读系统当前光标：
/// CGEventPost 的移动是异步投递的，紧接着读 `CGEvent(source: nil).location` 常常还是旧位置，
/// 按下与松开落在不同点就成了“拖动”（框选出多个图标），双击也会因为位置漂移被判成两次单击。
private var lastPointer: CGPoint?

private func postMouseMove(x: Double, y: Double) {
    let source = CGEventSource(stateID: .hidSystemState)
    let type: CGEventType
    let button: CGMouseButton
    if heldButtons.contains(CGMouseButton.left.rawValue) {
        type = .leftMouseDragged
        button = .left
    } else if heldButtons.contains(CGMouseButton.right.rawValue) {
        type = .rightMouseDragged
        button = .right
    } else if heldButtons.contains(CGMouseButton.center.rawValue) {
        type = .otherMouseDragged
        button = .center
    } else {
        type = .mouseMoved
        button = .left
    }
    let target = CGPoint(x: x + displayOrigin.x, y: y + displayOrigin.y)
    lastPointer = target
    CGEvent(
        mouseEventSource: source, mouseType: type,
        mouseCursorPosition: target,
        mouseButton: button
    )?.post(tap: .cghidEventTap)
}

/// 双击需要显式告诉系统"这是第几次点击"。CGEventPost 不会自己累加，
/// Finder 因此把连续两次点击当成两次单击，表现为双击无效。
/// 诊断开关：agent 收到 `diag 1` 命令后打开（避免每次都要改环境变量重启）。
private var diagInput = false
private var lastClickTime: [UInt32: CFAbsoluteTime] = [:]
private var lastClickPoint: [UInt32: CGPoint] = [:]
private var clickCounts: [UInt32: Int] = [:]

private func postClick(pressed: Bool, button: CGMouseButton = .left) {
    guard pressed || heldButtons.contains(button.rawValue) else { return }
    let source = CGEventSource(stateID: .hidSystemState)
    // 没收到过 move（极少）才退回读系统光标。
    let location = lastPointer ?? CGEvent(source: nil)?.location ?? .zero
    let type: CGEventType
    switch button {
    case .left: type = pressed ? .leftMouseDown : .leftMouseUp
    case .right: type = pressed ? .rightMouseDown : .rightMouseUp
    case .center: type = pressed ? .otherMouseDown : .otherMouseUp
    default: return // 不做 Back/Forward。
    }

    let key = button.rawValue
    if pressed {
        let now = CFAbsoluteTimeGetCurrent()
        let previous = lastClickTime[key] ?? 0
        let previousPoint = lastClickPoint[key] ?? CGPoint(x: -1e6, y: -1e6)
        let withinTime = now - previous <= 0.5
        let withinDistance = hypot(location.x - previousPoint.x, location.y - previousPoint.y) <= 4
        let count = withinTime && withinDistance ? min((clickCounts[key] ?? 1) + 1, 3) : 1
        clickCounts[key] = count
        lastClickTime[key] = now
        lastClickPoint[key] = location
    }

    guard let event = CGEvent(
        mouseEventSource: source, mouseType: type, mouseCursorPosition: location, mouseButton: button)
    else { return }
    // 按下与抬起都要带同一个计数，系统才认这是一次双击的第二下。
    event.setIntegerValueField(.mouseEventClickState, value: Int64(clickCounts[key] ?? 1))
    if diagInput || FileManager.default.fileExists(atPath: "/tmp/wmr-diag") {
        let stamp = String(format: "%.3f", CFAbsoluteTimeGetCurrent().truncatingRemainder(dividingBy: 1000))
        log("[diag] \(stamp) \(pressed ? "按下" : "松开") \(button.rawValue) 位置 \(location.x),\(location.y) clickState=\(clickCounts[key] ?? 1) 已按住=\(heldButtons.sorted())")
    }
    event.post(tap: .cghidEventTap)
    if pressed { heldButtons.insert(button.rawValue) } else { heldButtons.remove(button.rawValue) }
}

private func releaseHeldInput() {
    // 失去辅助功能权限后 CGEventPost 会被系统丢弃；此时清空记录会让键永久卡住。
    // 保留记录，等权限恢复（reportStatus 检测到信任跳变）再补发抬起。
    guard AXIsProcessTrusted() else { return }
    for code in heldKeys.sorted() { postKey(code: code, pressed: false) }
    for code in heldButtons.sorted() {
        if let button = CGMouseButton(rawValue: code) { postClick(pressed: false, button: button) }
    }
}

private func postWheel(dx: Int32, dy: Int32) {
    let source = CGEventSource(stateID: .hidSystemState)
    CGEvent(
        scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2,
        wheel1: dy, wheel2: dx, wheel3: 0
    )?.post(tap: .cghidEventTap)
}

/// CapsLock 键被系统绑定为“切换输入法”时：alphaShift 不变但输入法会切换。
/// 记下有一次按键没体现在大写状态上，下次把目标设为关时补发一次按键切回原输入法。
private var capsSwitchedInputSource = false

/// 绝对设置 CapsLock：当前大写状态与目标不同才按一次 CapsLock 键（IOHIDPostEvent）。
/// CGEvent 合成 CapsLock 实测无效（macOS 26），统一走 VDPostCapsLock。
private func setCapsLock(_ on: Bool) {
    func state() -> Bool {
        CGEventSource.flagsState(.combinedSessionState).contains(.maskAlphaShift)
    }
    let before = state()
    if on {
        guard !before else {
            capsSwitchedInputSource = false
            return
        }
        let posted = VDPostCapsLock()
        usleep(80_000)
        if state() {
            capsSwitchedInputSource = false
            log("CapsLock 已打开（大写锁定生效）")
        } else {
            capsSwitchedInputSource = true
            log("CapsLock 设为开但大写状态未变（投递\(posted ? "成功" : "失败")）：这台 Mac 的 CapsLock 可能是切换输入法；如需大写锁定请在键盘设置里关闭该映射")
        }
    } else if before {
        let posted = VDPostCapsLock()
        usleep(80_000)
        capsSwitchedInputSource = false
        log("CapsLock 关闭\(state() ? "失败" : "成功")（投递\(posted ? "成功" : "失败")）")
    } else if capsSwitchedInputSource {
        // 上次“开”被系统当成输入法切换，这次“关”补一次按键切回原输入法。
        let posted = VDPostCapsLock()
        usleep(80_000)
        capsSwitchedInputSource = false
        log("CapsLock 目标关：切回原输入法（投递\(posted ? "成功" : "失败")）")
    }
}

// MARK: - 主流程

private struct DisplayOptions {
    var mode = "auto"
    var width = 1920
    var height = 1080

    static func parse() -> DisplayOptions {
        var options = DisplayOptions()
        var arguments = CommandLine.arguments.dropFirst().makeIterator()
        while let argument = arguments.next() {
            guard let value = arguments.next() else {
                log("\(argument) 缺少参数")
                exit(1)
            }
            switch argument {
            case "--virtual-display": options.mode = value
            case "--width": options.width = Int(value) ?? 0
            case "--height": options.height = Int(value) ?? 0
            default:
                log("未知参数：\(argument)")
                exit(1)
            }
        }
        guard ["auto", "always", "off"].contains(options.mode),
            (320...8192).contains(options.width), (320...8192).contains(options.height),
            options.width % 2 == 0, options.height % 2 == 0
        else {
            log("虚拟屏模式必须是 auto/always/off，宽高必须是 320...8192 的偶数")
            exit(1)
        }
        return options
    }
}

/// 权限拒绝不是显示器热插拔：仅轮询非交互预检，不反复向 SCK 申请。
private struct CapturePermissionGate {
    private(set) var waitingForGrant = false
    private(set) var rejectedByCapture = false

    mutating func canAttempt(preflightGranted: Bool) -> Bool {
        if !preflightGranted {
            waitingForGrant = true
            rejectedByCapture = false
            return false
        }
        waitingForGrant = false
        return !rejectedByCapture
    }

    mutating func recordDenial() {
        rejectedByCapture = true
    }
}

final class App: NSObject, SCStreamOutput, SCStreamDelegate {
    // 采集回调、命令、编码器生命周期统一在主队列；异步重建另用 task 链串行化。
    private var stream: SCStream?
    private var encoder: Encoder?
    private var currentDisplayID: CGDirectDisplayID = 0
    private var currentSize = CGSize.zero
    private var displayScale = CGPoint(x: 1, y: 1)
    private var ownedDisplayID: CGDirectDisplayID = 0
    private var missingVirtualChecks = 0
    private let displayOptions: DisplayOptions
    private var virtualWidth = 0
    private var virtualHeight = 0
    private var displayDescription = ""
    private var lastLiveFrameAt = Date.distantPast
    private var stillSent = false
    private var lastLivePixelBuffer: CVPixelBuffer?
    private var stillTimer: DispatchSourceTimer?
    /// 每次画面更新自增：异步 PNG 静帧编码完成后若已过期就丢弃，不覆盖新画面。
    private var stillGeneration = 0
    /// 最近一帧的采集时间戳（微秒，host clock）：静帧帧头带上它，客户端据此丢弃过期静帧。
    private var lastLivePTS: UInt64 = 0
    /// 当前连接数：没有客户端时不编 PNG 静帧、不发光标形状，省 CPU 与管道带宽。
    private var viewerCount = 0
    /// 上一次真正发出的无损静帧原始像素（BGRA）与尺寸：光标闪烁这类细微变化不重复发 PNG。
    private var lastStillPixels: Data?
    private var lastStillWidth = 0
    private var lastStillHeight = 0
    private var cursorTimer: DispatchSourceTimer?
    private var lastCursorFingerprint = ""
    /// 正在异步重建虚拟屏：期间不跑常规 reconcile，避免与重建抢 create。
    private var resizing = false
    private var resizeTask: Task<Void, Never>?
    private var bitrate: Int
    private let fps: Int
    private var switchTask: Task<Void, Never>?
    private var displayTimer: DispatchSourceTimer?
    private var reconcileQueued = false
    private var captureFailed = false
    private var hasCapturedFrame = false
    private var lastStatus: StatusReport?
    private var permissionGate = CapturePermissionGate()
    private var lastAccessibilityGranted: Bool?
    var lastPasteboardChangeCount = 0
    var lastSentClipboard = Data()
    var lastSentClipboardFormat: UInt8 = ClipFormat.utf8.rawValue

    fileprivate init(bitrate: Int, fps: Int, displayOptions: DisplayOptions) {
        self.bitrate = bitrate
        self.fps = fps
        self.displayOptions = displayOptions
        self.virtualWidth = displayOptions.width
        self.virtualHeight = displayOptions.height
        // 改分辨率时助手会 exec 自身；观众数通过环境变量带过来，避免重启后丢状态。
        self.viewerCount = Int(ProcessInfo.processInfo.environment["WMR_VIEWERS"] ?? "0") ?? 0
    }

    private func createVirtualDisplay() throws {
        guard ownedDisplayID == 0 else { return }
        let id = VDCreateDisplay(
            "WinMacRemote", Int32(virtualWidth), Int32(virtualHeight), false,
            Int32(fps))
        guard id != 0 else {
            throw NSError(domain: "VirtualDisplay", code: 1,
                userInfo: [NSLocalizedDescriptionKey: String(cString: VDLastError())])
        }
        ownedDisplayID = id
        log("[virtual] 已创建并持有 id=\(id) \(virtualWidth)x\(virtualHeight)")
    }

    /// 客户端请求虚拟屏分辨率自适应：直接 exec 自身为新的 --width/--height。
    /// 不能原地销毁重建：CGVirtualDisplay 释放不保证移除，旧屏会残留在显示器列表里（甚至占着主屏）。
    /// exec 后旧进程映像连同虚拟屏一起消失，stdin/stdout 管道保持不变，agent 与连接都不受影响。
    private func resizeVirtualDisplay(_ width: Int, _ height: Int) {
        // 只有正在采集自己创建的虚拟屏时才自适应；看物理屏时忽略。
        guard ownedDisplayID != 0, currentDisplayID == ownedDisplayID else { return }
        guard (640...8192).contains(width), (480...8192).contains(height),
            width % 2 == 0, height % 2 == 0
        else {
            log("[virtual] 忽略非法分辨率 \(width)x\(height)")
            return
        }
        guard width != virtualWidth || height != virtualHeight else { return }
        log("[virtual] 改分辨率：\(virtualWidth)x\(virtualHeight) → \(width)x\(height)，exec 重建助手")
        resizing = true
        virtualWidth = width
        virtualHeight = height
        resizeTask?.cancel()
        resizeTask = Task { @MainActor in
            // 让已按住的键先抬起再重来，避免切换后卡键。
            releaseHeldInput()
            let path = Bundle.main.executablePath ?? CommandLine.arguments[0]
            var args = ProcessInfo.processInfo.arguments
            func setArg(_ flag: String, _ value: String) {
                if let index = args.firstIndex(of: flag), index + 1 < args.count {
                    args[index + 1] = value
                } else {
                    args.append(flag)
                    args.append(value)
                }
            }
            setArg("--width", "\(width)")
            setArg("--height", "\(height)")
            setArg("--virtual-display", "always")
            // exec 会保留同一 PID 的电源断言：不先释放就会残留一堆 PreventUserIdleDisplaySleep，
            // 而且断开后也无法清干净。新进程启动时会按 WMR_VIEWERS 重新申请。
            _ = VDDisplayKeepAwake(false)
            setenv("WMR_VIEWERS", "\(viewerCount)", 1)
            var cargs: [UnsafeMutablePointer<CChar>?] = args.map { strdup($0) }
            cargs.append(nil)
            execv(path, cargs)
            log("[virtual] exec 重建助手失败：errno=\(errno)")
            exit(1)
        }
    }

    private func emitDisplayList(_ displays: [SCDisplay]) {
        let main = CGMainDisplayID()
        var body = Data([UInt8(min(displays.count, 32))])
        for (index, display) in displays.prefix(32).enumerated() {
            body.append(UInt8(index))
            let width = UInt16(clamping: display.width)
            let height = UInt16(clamping: display.height)
            body.append(UInt8(width >> 8))
            body.append(UInt8(width & 0xff))
            body.append(UInt8(height >> 8))
            body.append(UInt8(height & 0xff))
            body.append(display.displayID == main ? 1 : 0)
        }
        let header = writeFrameHeader(
            frameId: 0, ptsUS: 0, width: 0, height: 0, keyframe: false, kind: .displayList)
        emitFrame(header: header, body: body)
    }

    /// 主屏排第一，其余按 displayID 升序。列表变化（或 announce）时记日志并回报客户端。
    @MainActor
    private func sortedDisplays(announce: Bool = false) async throws -> [SCDisplay] {
        let content = try await SCShareableContent.excludingDesktopWindows(
            false, onScreenWindowsOnly: true)
        let main = CGMainDisplayID()
        let sorted = content.displays.sorted { a, b in
            if (a.displayID == main) != (b.displayID == main) { return a.displayID == main }
            return a.displayID < b.displayID
        }
        let description = sorted.enumerated().map { index, display in
            "#\(index) id=\(display.displayID) \(display.width)x\(display.height)"
                + (display.displayID == main ? "(主)" : "")
        }.joined(separator: "，")
        if description != displayDescription || announce {
            displayDescription = description
            log("[display] SCK 显示器列表：\(description)")
            emitDisplayList(sorted)
        }
        return sorted
    }

    /// 仅使用非交互预检，不请求授权、不修改 TCC。采集不可用优先于辅助功能缺失。
    private func reportStatus() {
        let screenGranted = CGPreflightScreenCaptureAccess()
        let accessibilityGranted = AXIsProcessTrusted()
        if accessibilityGranted && lastAccessibilityGranted == false {
            log("[input] 辅助功能权限恢复，补发权限丢失期间未能抬起的按键")
            releaseHeldInput()
        }
        lastAccessibilityGranted = accessibilityGranted
        let status: StatusReport
        if !screenGranted || permissionGate.rejectedByCapture {
            status = .missingScreenCapturePermission
        } else if stream == nil || captureFailed || !hasCapturedFrame || encoder?.isReady != true {
            status = .waitingForScreenApproval
        } else if !accessibilityGranted {
            status = .missingAccessibilityPermission
        } else {
            status = .ok
        }
        guard status != lastStatus else { return }
        lastStatus = status
        log("[status] 状态变更：\(status)")
        let header = writeFrameHeader(
            frameId: 0, ptsUS: 0, width: 0, height: 0, keyframe: false, kind: .status)
        emitFrame(header: header, body: Data([status.rawValue]))
    }

    func begin() {
        reportStatus()
        enqueueCapture()
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + 2, repeating: 2)
        timer.setEventHandler { [weak self] in
            self?.reportStatus()
            self?.enqueueCapture()
        }
        displayTimer = timer
        timer.resume()
        startCursorPolling()
        // 改分辨率 exec 重启后观众数还在：立刻恢复“观看期间显示器常亮”。
        if viewerCount > 0 {
            _ = VDDisplayKeepAwake(true)
        }
        // 静止画面无损精修：live 画面停下约 0.6s 后，把最后一帧编码成 PNG 静帧发送。
        // 不用 SCScreenshotManager 重新抓图：抓图会让 SCStream 再吐一帧，导致 0.6s 后又触发。
        let still = DispatchSource.makeTimerSource(queue: .main)
        still.schedule(deadline: .now() + 0.5, repeating: 0.25)
        still.setEventHandler { [weak self] in
            guard let self, self.viewerCount > 0, self.hasCapturedFrame, !self.stillSent,
                let encoder = self.encoder, encoder.isReady,
                let buffer = self.lastLivePixelBuffer,
                Date().timeIntervalSince(self.lastLiveFrameAt) > 0.6
            else { return }
            self.stillSent = true
            self.sendLosslessStill(from: buffer, encoder: encoder)
        }
        stillTimer = still
        still.resume()
    }

    func shutdown(code: Int32 = 0) {
        // quit/EOF（包括父进程退出）必须先处理主队列上已排队的命令，再抬起本助手输入。
        releaseHeldInput()
        exit(code)
    }

    @MainActor
    private func stopCapture() async {
        let oldStream = stream
        stream = nil  // 拒绝旧流在停止期间排队到达的帧和 delegate 回调。
        hasCapturedFrame = false
        reportStatus()
        if let oldStream { try? await oldStream.stopCapture() }
        encoder?.shutdown()
        encoder = nil
        captureFailed = false
    }

    @MainActor
    private func startCapture(_ display: SCDisplay) async throws {
        log("采集显示器 id=\(display.displayID) \(display.width)x\(display.height)")
        encoder = Encoder(width: display.width, height: display.height, bitrate: bitrate, fps: fps)
        guard encoder?.isReady == true else {
            throw NSError(domain: "Encoder", code: 1,
                userInfo: [NSLocalizedDescriptionKey: "H.264 编码器未就绪"])
        }
        currentDisplayID = display.displayID
        currentSize = CGSize(width: display.width, height: display.height)
        updateMouseMapping(display)

        let configuration = SCStreamConfiguration()
        configuration.width = display.width
        configuration.height = display.height
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        configuration.queueDepth = 3
        configuration.showsCursor = false
        // 用 BGRA 采集：VideoToolbox 自己转 4:2:0 编码；静帧则可直接 PNG 无损输出（全色度）。
        configuration.pixelFormat = kCVPixelFormatType_32BGRA
        // 固定输出 sRGB：广色域屏（Display P3）上不指定的话，像素值按 P3 解释，Windows 端会偏艳。
        configuration.colorSpaceName = CGColorSpace.sRGB
        configuration.capturesAudio = true
        configuration.sampleRate = 48_000
        configuration.channelCount = 2
        configuration.excludesCurrentProcessAudio = true

        let filter = SCContentFilter(display: display, excludingWindows: [])
        let newStream = SCStream(filter: filter, configuration: configuration, delegate: self)
        try newStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: .main)
        try newStream.addStreamOutput(self, type: .audio, sampleHandlerQueue: .main)
        stream = newStream
        try await newStream.startCapture()
        log("采集已启动")
    }

    private func updateMouseMapping(_ display: SCDisplay) {
        let bounds = CGDisplayBounds(display.displayID)
        displayOrigin = bounds.origin
        displayScale = CGPoint(
            x: bounds.width / CGFloat(display.width), y: bounds.height / CGFloat(display.height))
    }

    /// 即使预检为 true，SCK 也可能因签名记录不匹配而拒绝；此时锁住重试。
    private func recordPermissionError(_ error: Error) -> Bool {
        let error = error as NSError
        guard error.domain == "com.apple.ScreenCaptureKit.SCStreamErrorDomain", error.code == -3801
        else { return false }
        if !permissionGate.rejectedByCapture {
            log("[permission] SCK 拒绝录屏授权；已暂停采集请求。请重新授权当前签名的 App 并重启服务")
        }
        permissionGate.recordDenial()
        return true
    }

    /// 启动、手动切换、热插拔恢复共用串行任务；轮询任务最多排一个。
    private func enqueueCapture(index: Int? = nil) {
        if index == nil {
            guard !reconcileQueued else { return }
            reconcileQueued = true
        }
        let previous = switchTask
        switchTask = Task { @MainActor in
            await previous?.value
            // 正在重建虚拟屏：等 resizeTask 完成后自己会调用 enqueueCapture。
            guard !self.resizing else { return }
            defer {
                if index == nil { reconcileQueued = false }
                reportStatus()
            }
            let wasWaiting = permissionGate.waitingForGrant
            guard permissionGate.canAttempt(preflightGranted: CGPreflightScreenCaptureAccess()) else {
                if !wasWaiting && permissionGate.waitingForGrant {
                    log("[permission] 当前签名未获录屏授权；等待授权，不重复弹框。请在系统设置中重新添加当前 App 后重启服务")
                }
                if stream != nil { await stopCapture() }
                return
            }
            if wasWaiting { log("[permission] 录屏预检已通过，恢复采集") }
            do {
                if displayOptions.mode == "always" && !resizing { try createVirtualDisplay() }
                var displays = try await sortedDisplays()
                if displays.isEmpty && displayOptions.mode == "auto" && !resizing {
                    try createVirtualDisplay()
                    displays = try await sortedDisplays()
                }
                if ownedDisplayID != 0 {
                    if displays.contains(where: { $0.displayID == ownedDisplayID }) {
                        missingVirtualChecks = 0
                    } else {
                        missingVirtualChecks += 1
                        if missingVirtualChecks >= 5 {
                            // CGVirtualDisplay 释放不保证立即移除；重启助手让系统清理后重建。
                            log("[virtual] 托管屏持续不可见，退出等待守护重建")
                            self.shutdown(code: 1)
                        }
                    }
                }
                guard !displays.isEmpty else {
                    throw NSError(domain: "Capture", code: 1,
                        userInfo: [NSLocalizedDescriptionKey: "没有可用显示器，等待恢复"])
                }
                let display: SCDisplay
                if let index {
                    guard displays.indices.contains(index) else {
                        log("显示器序号 \(index) 超出范围（共 \(displays.count) 块）")
                        return
                    }
                    display = displays[index]
                } else if let current = displays.first(where: { $0.displayID == currentDisplayID }) {
                    display = current
                } else if let owned = displays.first(where: { $0.displayID == ownedDisplayID }) {
                    display = owned
                } else {
                    // always 不能悄悄退回系统兜底屏；新建屏尚未出现时下轮重试。
                    if displayOptions.mode == "always" {
                        throw NSError(domain: "Capture", code: 2,
                            userInfo: [NSLocalizedDescriptionKey: "等待虚拟显示器可被采集"])
                    }
                    display = displays[0]
                }
                let size = CGSize(width: display.width, height: display.height)
                if stream != nil && !captureFailed && currentDisplayID == display.displayID
                    && currentSize == size {
                    updateMouseMapping(display)
                    if index != nil { captureOnce() }
                    return
                }
                await stopCapture()
                try await startCapture(display)
                captureOnce()
            } catch {
                if !recordPermissionError(error) {
                    log("[capture] 启动/恢复失败，将重试：\(error)")
                }
                await stopCapture()
            }
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.stream === stream else { return }
            if !self.recordPermissionError(error) {
                log("[capture] 采集意外停止：\(error)")
            }
            self.captureFailed = true
            self.reportStatus()
            self.enqueueCapture()
        }
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard self.stream === stream, sampleBuffer.isValid else { return }
        if type == .audio {
            sendAudio(sampleBuffer)
            return
        }
        guard type == .screen else { return }
        guard
            let attachments = CMSampleBufferGetSampleAttachmentsArray(
                sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
            let status = attachments.first?[.status] as? Int,
            status == SCFrameStatus.complete.rawValue
        else { return }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        stillGeneration &+= 1
        let livePts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        lastLivePTS = UInt64(max(0, livePts.seconds) * 1_000_000)
        lastLivePixelBuffer = pixelBuffer
        lastLiveFrameAt = Date()
        stillSent = false
        if !hasCapturedFrame {
            hasCapturedFrame = true
            reportStatus()
        }
        encoder?.encode(pixelBuffer, pts: CMSampleBufferGetPresentationTimeStamp(sampleBuffer))
    }

    func switchDisplay(_ index: Int) {
        enqueueCapture(index: index)
    }

    private var audioFrameId: UInt64 = 0

    private func sendAudio(_ sampleBuffer: CMSampleBuffer) {
        guard let (data, channels) = interleavedPCM16(from: sampleBuffer) else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        audioFrameId += 1
        let header = writeFrameHeader(
            frameId: audioFrameId, ptsUS: UInt64(max(0, pts.seconds) * 1_000_000),
            width: 48_000, height: channels, keyframe: false, kind: .audio)
        emitFrame(header: header, body: data)
    }

    /// 静止屏幕时 ScreenCaptureKit 不出帧，这里用 SCScreenshotManager 抓一帧补上
    func captureOnce() {
        Task { @MainActor in
            guard !permissionGate.rejectedByCapture, CGPreflightScreenCaptureAccess(),
                let expectedStream = stream, let expectedEncoder = encoder else { return }
            let displayID = currentDisplayID
            do {
                let displays = try await sortedDisplays()
                guard let display = displays.first(where: { $0.displayID == displayID })
                else { return }
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let config = SCStreamConfiguration()
                config.width = display.width
                config.height = display.height
                config.showsCursor = false
                config.pixelFormat = kCVPixelFormatType_32BGRA
                config.colorSpaceName = CGColorSpace.sRGB
                let sample = try await SCScreenshotManager.captureSampleBuffer(
                    contentFilter: filter, configuration: config)
                guard stream === expectedStream, encoder === expectedEncoder,
                    currentSize == CGSize(width: display.width, height: display.height)
                else { return }
                if let pixelBuffer = CMSampleBufferGetImageBuffer(sample) {
                    hasCapturedFrame = true
                    stillGeneration &+= 1
                    lastLivePTS = UInt64(max(0, CMClockGetTime(CMClockGetHostTimeClock()).seconds) * 1_000_000)
                    lastLivePixelBuffer = pixelBuffer
                    lastLiveFrameAt = Date()
                    stillSent = false
                    reportStatus()
                    log("单帧抓取完成，提交编码")
                    expectedEncoder.requestKeyframe()
                    expectedEncoder.encode(
                        pixelBuffer, pts: CMClockGetTime(CMClockGetHostTimeClock()))
                }
            } catch {
                if recordPermissionError(error) {
                    await stopCapture()
                } else {
                    log("单帧抓取失败：\(error)")
                }
            }
        }
    }

    // MARK: - 光标形状同步

    private func startCursorPolling() {
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + 0.2, repeating: 0.06)
        timer.setEventHandler { [weak self] in self?.pollCursor() }
        cursorTimer = timer
        timer.resume()
    }

    /// 指纹：最小位图代表的像素 FNV-1a + 逻辑像素 + 热点，避免每帧都做 PNG 编码。
    private static func cursorFingerprint(_ cursor: NSCursor) -> String? {
        let reps = cursor.image.representations.compactMap { $0 as? NSBitmapImageRep }
            .sorted { $0.pixelsWide < $1.pixelsWide }
        guard let rep = reps.first, let data = rep.bitmapData else { return nil }
        let length = rep.bytesPerRow * rep.pixelsHigh
        var hash: UInt64 = 0xcbf29ce484222325
        for index in 0..<length {
            hash = (hash ^ UInt64(data[index])) &* 0x100000001b3
        }
        let hot = cursor.hotSpot
        return "\(rep.pixelsWide)x\(rep.pixelsHigh)@\(Int(hot.x)),\(Int(hot.y))#\(String(hash, radix: 16))"
    }

    /// 取目标 2x 或最大的位图代表编码成 PNG（光标很小，1-2KB）。
    private static func cursorPNG(_ cursor: NSCursor) -> Data? {
        let reps = cursor.image.representations.compactMap { $0 as? NSBitmapImageRep }
            .sorted { $0.pixelsWide < $1.pixelsWide }
        guard !reps.isEmpty else { return nil }
        let target = Int(cursor.image.size.width * 2)
        let chosen = reps.first { $0.pixelsWide >= target } ?? reps[reps.count - 1]
        guard let png = chosen.representation(using: .png, properties: [:]), png.count <= 256 * 1024
        else { return nil }
        return png
    }

    /// NSCursor.currentSystem 返回系统当前光标（无论哪个 App 设置），10.6 起可用。
    private func pollCursor() {
        guard viewerCount > 0 else {
            lastCursorFingerprint = ""
            return
        }
        guard currentDisplayID != 0, currentSize.width > 0,
            let cursor = NSCursor.currentSystem,
            let fingerprint = Self.cursorFingerprint(cursor),
            fingerprint != lastCursorFingerprint
        else { return }
        guard let png = Self.cursorPNG(cursor) else { return }
        let bounds = CGDisplayBounds(currentDisplayID)
        let scale = bounds.width > 0 ? currentSize.width / bounds.width : 1
        let width = max(1, min(1024, Int((cursor.image.size.width * scale).rounded())))
        let height = max(1, min(1024, Int((cursor.image.size.height * scale).rounded())))
        let hot = cursor.hotSpot
        let hotX = max(0, min(width - 1, Int((hot.x * scale).rounded())))
        let hotY = max(0, min(height - 1, Int((hot.y * scale).rounded())))
        lastCursorFingerprint = fingerprint
        var body = Data()
        var hx = UInt16(hotX).bigEndian
        var hy = UInt16(hotY).bigEndian
        body.append(Data(bytes: &hx, count: 2))
        body.append(Data(bytes: &hy, count: 2))
        body.append(png)
        let header = writeFrameHeader(
            frameId: 0, ptsUS: 0, width: width, height: height, keyframe: false, kind: .cursor)
        emitFrame(header: header, body: body)
        log("[cursor] 形状变化 \(width)x\(height) 热点 \(hotX),\(hotY) 图像 \(png.count) 字节")
    }

    // MARK: - 无损静帧

    /// 把当前 BGRA 采集帧编码成 PNG 发一帧静帧（4:4:4 逐像素无损，静止时文字最锐利）。
    private func sendLosslessStill(from buffer: CVPixelBuffer, encoder: Encoder) {
        guard CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA else {
            log("静帧精修：像素格式不是 BGRA，退回高码率关键帧")
            encoder.requestStill()
            encoder.encode(buffer, pts: CMClockGetTime(CMClockGetHostTimeClock()))
            return
        }
        let width = CVPixelBufferGetWidth(buffer)
        let height = CVPixelBufferGetHeight(buffer)
        guard width > 0, height > 0, width <= 8192, height <= 8192 else { return }
        CVPixelBufferLockBaseAddress(buffer, .readOnly)
        guard let base = CVPixelBufferGetBaseAddress(buffer) else {
            CVPixelBufferUnlockBaseAddress(buffer, .readOnly)
            return
        }
        let bytesPerRow = CVPixelBufferGetBytesPerRow(buffer)
        let total = bytesPerRow * height
        if let last = lastStillPixels, lastStillWidth == width, lastStillHeight == height,
            last.count == total
        {
            let current = base.assumingMemoryBound(to: UInt8.self)
            let significant: Bool = last.withUnsafeBytes { raw in
                guard let previous = raw.bindMemory(to: UInt8.self).baseAddress else { return true }
                let threshold = max(256, total / 20_000)
                var changed = 0
                var index = 0
                while index < total {
                    if previous[index] != current[index] {
                        changed += 1
                        if changed > threshold { return true }
                    }
                    index += 1
                }
                return false
            }
            if !significant {
                // 光标闪烁之类变化：实时帧已够清晰，不重复发整屏 PNG。
                CVPixelBufferUnlockBaseAddress(buffer, .readOnly)
                return
            }
        }
        let pixels = Data(bytes: base, count: total)
        CVPixelBufferUnlockBaseAddress(buffer, .readOnly)
        let generation = stillGeneration
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let png = Self.encodePNG(
                bgra: pixels, width: width, height: height, bytesPerRow: bytesPerRow)
            DispatchQueue.main.async {
                guard let self else { return }
                guard self.stillGeneration == generation else { return }  // 期间画面又变了
                if let png, png.count <= 8 * 1024 * 1024 {
                    let header = writeFrameHeader(
                        frameId: 1, ptsUS: self.lastLivePTS, width: width, height: height,
                        keyframe: true, kind: .still)
                    emitFrame(header: header, body: png)
                    self.lastStillPixels = pixels
                    self.lastStillWidth = width
                    self.lastStillHeight = height
                    log("无损静帧：\(width)x\(height) PNG \(png.count) 字节")
                } else {
                    let size = png?.count ?? 0
                    log("静帧精修：PNG 失败或过大（\(size) 字节），退回高码率关键帧")
                    if let buffer = self.lastLivePixelBuffer, self.encoder != nil {
                        encoder.requestStill()
                        encoder.encode(buffer, pts: CMClockGetTime(CMClockGetHostTimeClock()))
                    }
                }
            }
        }
    }

    private static func encodePNG(bgra: Data, width: Int, height: Int, bytesPerRow: Int) -> Data? {
        // 直接用 BGRA 像素编 PNG：实测先转 RGB 体积几乎不变（约 1.35 MB 对 1.35 MB），
        // 多一次整屏拷贝不划算，所以保留 BGRA。
        guard let provider = CGDataProvider(data: bgra as CFData) else { return nil }
        let bitmapInfo = CGBitmapInfo(
            rawValue: CGBitmapInfo.byteOrder32Little.rawValue
                | CGImageAlphaInfo.noneSkipFirst.rawValue)
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
            let image = CGImage(
                width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32,
                bytesPerRow: bytesPerRow, space: space, bitmapInfo: bitmapInfo, provider: provider,
                decode: nil, shouldInterpolate: false, intent: .defaultIntent)
        else { return nil }
        let mutable = CFDataCreateMutable(nil, 0)
        guard let mutable,
            let destination = CGImageDestinationCreateWithData(
                mutable, UTType.png.identifier as CFString, 1, nil)
        else { return nil }
        CGImageDestinationAddImage(destination, image, nil)
        guard CGImageDestinationFinalize(destination) else { return nil }
        return mutable as Data
    }

    private var clipboardTimer: DispatchSourceTimer?

    /// 与命令处理共用主队列，避免剪贴板回传和写入互相竞争。
    func startClipboardPolling() {
        lastPasteboardChangeCount = NSPasteboard.general.changeCount
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + 0.5, repeating: 0.5)
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let current = NSPasteboard.general
            let count = current.changeCount
            guard count != self.lastPasteboardChangeCount else { return }
            self.lastPasteboardChangeCount = count
            if let text = current.string(forType: .string), !text.isEmpty,
                text.utf8.count < 1_000_000
            {
                let payload = Data(text.utf8)
                if payload == self.lastSentClipboard
                    && self.lastSentClipboardFormat == ClipFormat.utf8.rawValue
                {
                    return
                }
                self.lastSentClipboard = payload
                self.lastSentClipboardFormat = ClipFormat.utf8.rawValue
                log("[clip] 发出剪贴板文本 \(text.count) 字符")
                self.emitClipboard(format: .utf8, payload: payload)
                return
            }
            if let png = Self.pasteboardPNG(current), png.count < 8_000_000 {
                if png == self.lastSentClipboard
                    && self.lastSentClipboardFormat == ClipFormat.png.rawValue
                {
                    return
                }
                self.lastSentClipboard = png
                self.lastSentClipboardFormat = ClipFormat.png.rawValue
                log("[clip] 发出剪贴板图片 \(png.count) 字节")
                self.emitClipboard(format: .png, payload: png)
            }
        }
        clipboardTimer = timer
        timer.resume()
    }

    private func emitClipboard(format: ClipFormat, payload: Data) {
        var body = Data([format.rawValue])
        body.append(payload)
        let header = writeFrameHeader(
            frameId: 0, ptsUS: 0, width: 0, height: 0, keyframe: false, kind: .clipboard)
        emitFrame(header: header, body: body)
    }

    /// 从剪贴板取图片并统一转成 PNG：优先现成 PNG，其次 TIFF/NSImage 转换。
    private static func pasteboardPNG(_ pasteboard: NSPasteboard) -> Data? {
        if let png = pasteboard.data(forType: .png) {
            return png
        }
        if let tiff = pasteboard.data(forType: .tiff),
            let rep = NSBitmapImageRep(data: tiff),
            let png = rep.representation(using: .png, properties: [:])
        {
            return png
        }
        if let image = NSImage(pasteboard: pasteboard),
            let tiff = image.tiffRepresentation,
            let rep = NSBitmapImageRep(data: tiff),
            let png = rep.representation(using: .png, properties: [:])
        {
            return png
        }
        return nil
    }

    func handleCommand(_ line: String) {
        let parts = line.split(separator: " ").map(String.init)
        guard let command = parts.first else { return }
        if ["vk", "move", "click", "rclick", "mclick", "wheel"].contains(command)
            && !AXIsProcessTrusted() {
            reportStatus()
            return // 辅助功能不可用时不注入，也不弹出授权对话框。
        }
        switch command {
        case "vk":
            guard parts.count >= 3, let code = UInt16(parts[1]) else { return }
            postKey(code: code, pressed: parts[2] == "1")
        case "move":
            guard parts.count >= 3, let x = Double(parts[1]), let y = Double(parts[2]) else { return }
            postMouseMove(x: x * displayScale.x, y: y * displayScale.y)
        case "click":
            guard parts.count >= 2 else { return }
            postClick(pressed: parts[1] == "1")
        case "rclick":
            guard parts.count >= 2 else { return }
            postClick(pressed: parts[1] == "1", button: .right)
        case "mclick":
            guard parts.count >= 2 else { return }
            postClick(pressed: parts[1] == "1", button: .center)
        case "wheel":
            guard parts.count >= 3, let dx = Int32(parts[1]), let dy = Int32(parts[2]) else { return }
            postWheel(dx: dx, dy: dy)
        case "caps":
            guard parts.count >= 2, let on = Int(parts[1]) else { return }
            setCapsLock(on != 0)
        case "clip":
            guard parts.count >= 3, let format = UInt8(parts[1]),
                let payload = Data(base64Encoded: parts[2])
            else { return }
            let pasteboard = NSPasteboard.general
            pasteboard.clearContents()
            if format == ClipFormat.png.rawValue {
                pasteboard.setData(payload, forType: .png)
                log("[clip] 写入剪贴板图片 \(payload.count) 字节")
            } else if let text = String(data: payload, encoding: .utf8) {
                pasteboard.setString(text, forType: .string)
            } else {
                return
            }
            // 记下变更计数，避免把自己刚写入的内容再发回去
            lastPasteboardChangeCount = pasteboard.changeCount
            lastSentClipboard = payload
            lastSentClipboardFormat = format
        case "bitrate":
            guard parts.count >= 2, let kbps = Int(parts[1]) else { return }
            bitrate = kbps * 1000
            encoder?.setBitrate(kbps: kbps)
        case "display":
            guard parts.count >= 2, let index = Int(parts[1]) else { return }
            switchDisplay(index)
        case "list":
            Task { @MainActor [weak self] in _ = try? await self?.sortedDisplays(announce: true) }
        case "resize":
            guard parts.count >= 3, let width = Int(parts[1]), let height = Int(parts[2]) else {
                return
            }
            resizeVirtualDisplay(width, height)
        case "diag":
            diagInput = parts.count >= 2 && parts[1] == "1"
            log("[diag] 输入诊断 \(diagInput ? "开" : "关")")
        case "viewers":
            guard parts.count >= 2, let count = Int(parts[1]) else { return }
            let previous = viewerCount
            viewerCount = max(0, count)
            guard previous != viewerCount else { return }  // agent 每 2 秒重发一次，值没变就不记日志
            if previous == 0 && viewerCount > 0 {
                // 第一个客户端连上：重发当前光标形状并补一帧无损静帧。
                lastCursorFingerprint = ""
                stillSent = false
                lastStillPixels = nil
                // 观看期间保持显示器常亮；休眠的显示器此时会被唤醒，否则采集会卡在“等待录屏确认”。
                _ = VDDisplayKeepAwake(true)
            } else if previous > 0 && viewerCount == 0 {
                _ = VDDisplayKeepAwake(false)
            }
            log("客户端数：\(previous) → \(viewerCount)")
        case "keyframe":
            encoder?.requestKeyframe()
            captureOnce()
        case "quit":
            shutdown()
        default:
            log("未知命令：\(line)")
        }
    }
}

@main
struct Helper {
    static func main() {
        let fps = 30
        let bitrate = 12_000_000
        let app = App(bitrate: bitrate, fps: fps, displayOptions: DisplayOptions.parse())
        app.begin()

        // stdin 只在后台读取，状态修改和输入注入交回主队列。
        // stdin 读命令
        DispatchQueue.global(qos: .userInitiated).async {
            while let line = readLine(strippingNewline: true) {
                DispatchQueue.main.async { app.handleCommand(line) }
            }
            DispatchQueue.main.async { app.shutdown() }
        }

        app.startClipboardPolling()
        RunLoop.main.run()
    }
}
