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
//   click <0|1> <0|1>           左键按下/抬起
//   wheel <dx> <dy>             滚轮（像素单位）
//   keyframe                    下一帧强制关键帧
//   quit                        退出

import AppKit
import CoreMedia
import CoreVideo
import Foundation
import ScreenCaptureKit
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
    case clipboard = 2
    /// 音频：交错 s16le PCM，帧头 width = 采样率，height = 声道数。
    case audio = 3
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
    private var frameId: UInt64 = 0
    private var forceKeyframe = false
    private let lock = NSLock()

    init(width: Int, height: Int, bitrate: Int, fps: Int) {
        self.width = width
        self.height = height

        let specification: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true
        ]
        let attributes: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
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

private func postKey(code: UInt16, pressed: Bool) {
    let source = CGEventSource(stateID: .hidSystemState)
    CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: pressed)?
        .post(tap: .cghidEventTap)
}

/// 当前被采集显示器在全局坐标（点）里的左上角。客户端发来的坐标相对于被采集的那块屏，
/// 注入时要加上它，副屏才会落到正确位置。
private var displayOrigin = CGPoint.zero

private func postMouseMove(x: Double, y: Double) {
    let source = CGEventSource(stateID: .hidSystemState)
    CGEvent(
        mouseEventSource: source, mouseType: .mouseMoved,
        mouseCursorPosition: CGPoint(x: x + displayOrigin.x, y: y + displayOrigin.y),
        mouseButton: .left
    )?.post(tap: .cghidEventTap)
}

private func postClick(pressed: Bool, right: Bool = false) {
    let source = CGEventSource(stateID: .hidSystemState)
    let location = CGEvent(source: nil)?.location ?? .zero
    let button: CGMouseButton = right ? .right : .left
    let type: CGEventType =
        right ? (pressed ? .rightMouseDown : .rightMouseUp) : (pressed ? .leftMouseDown : .leftMouseUp)
    CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: location, mouseButton: button)?
        .post(tap: .cghidEventTap)
}

private func postWheel(dx: Int32, dy: Int32) {
    let source = CGEventSource(stateID: .hidSystemState)
    CGEvent(
        scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2,
        wheel1: dy, wheel2: dx, wheel3: 0
    )?.post(tap: .cghidEventTap)
}

// MARK: - 主流程

final class App: NSObject, SCStreamOutput {
    private var stream: SCStream?
    private var encoder: Encoder?
    private var currentDisplayID: CGDirectDisplayID = 0
    private var bitrate: Int
    private let fps: Int
    private var running = true
    /// 显示器切换串行执行，避免两次切换交叠。
    private var switchTask: Task<Void, Never>?
    var lastPasteboardChangeCount = 0
    var lastSentClipboard = ""

    init(bitrate: Int, fps: Int) {
        self.bitrate = bitrate
        self.fps = fps
    }

    /// 主屏排第一，其余按 displayID 升序，保证序号稳定。
    private func sortedDisplays() async throws -> [SCDisplay] {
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
        log("[display] SCK 显示器列表：\(description)")
        return sorted
    }

    func start(displayIndex: Int = 0) async throws {
        let displays = try await sortedDisplays()
        guard !displays.isEmpty else {
            log("没有可用显示器")
            return
        }
        guard displayIndex >= 0, displayIndex < displays.count else {
            log("显示器序号 \(displayIndex) 超出范围（共 \(displays.count) 块）")
            return
        }
        let display = displays[displayIndex]
        log(
            "采集显示器 #\(displayIndex)/\(displays.count) id=\(display.displayID) "
                + "\(display.width)x\(display.height)")
        // 编码器尺寸跟着显示器走，不同显示器分辨率可以不同
        encoder = Encoder(width: display.width, height: display.height, bitrate: bitrate, fps: fps)
        currentDisplayID = display.displayID
        displayOrigin = CGDisplayBounds(display.displayID).origin

        let configuration = SCStreamConfiguration()
        configuration.width = display.width
        configuration.height = display.height
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: 30)
        configuration.queueDepth = 3
        configuration.showsCursor = true
        configuration.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        configuration.capturesAudio = true
        configuration.sampleRate = 48_000
        configuration.channelCount = 2
        configuration.excludesCurrentProcessAudio = true

        let filter = SCContentFilter(display: display, excludingWindows: [])
        let stream = SCStream(filter: filter, configuration: configuration, delegate: nil)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: DispatchQueue(label: "capture"))
        try stream.addStreamOutput(
            self, type: .audio, sampleHandlerQueue: DispatchQueue(label: "capture-audio"))
        self.stream = stream
        try await stream.startCapture()
        log("采集已启动")
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard sampleBuffer.isValid else { return }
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
        encoder?.encode(pixelBuffer, pts: CMSampleBufferGetPresentationTimeStamp(sampleBuffer))
    }

    /// 切换到第 index 块显示器：停掉旧采集、重建编码器、再启动新采集。
    func switchDisplay(_ index: Int) {
        let previous = switchTask
        switchTask = Task {
            await previous?.value
            do {
                let displays = try await sortedDisplays()
                guard index >= 0, index < displays.count else {
                    log("显示器序号 \(index) 超出范围（共 \(displays.count) 块）")
                    return
                }
                if displays[index].displayID == currentDisplayID {
                    encoder?.requestKeyframe()
                    captureOnce()
                    return
                }
                if let stream {
                    try? await stream.stopCapture()
                }
                stream = nil
                encoder?.shutdown()
                try await start(displayIndex: index)
                encoder?.requestKeyframe()
                captureOnce()
            } catch {
                log("切换显示器失败：\(error)")
            }
        }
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
        Task {
            do {
                let displays = try await sortedDisplays()
                guard let display = displays.first(where: { $0.displayID == currentDisplayID })
                else { return }
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let config = SCStreamConfiguration()
                config.width = display.width
                config.height = display.height
                config.showsCursor = true
                config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                let sample = try await SCScreenshotManager.captureSampleBuffer(
                    contentFilter: filter, configuration: config)
                if let pixelBuffer = CMSampleBufferGetImageBuffer(sample) {
                    log("单帧抓取完成，提交编码")
                    encoder?.requestKeyframe()  // 补的这帧必须是关键帧，否则解码端接不上
                    encoder?.encode(
                        pixelBuffer, pts: CMClockGetTime(CMClockGetHostTimeClock()))
                } else {
                    log("单帧抓取没有拿到像素缓冲")
                }
            } catch {
                log("单帧抓取失败：\(error)")
            }
        }
    }

    /// 轮询系统剪贴板，内容变化时通过帧通道发给客户端
    func startClipboardPolling() {
        let pasteboard = NSPasteboard.general
        lastPasteboardChangeCount = pasteboard.changeCount
        DispatchQueue.global(qos: .utility).async { [weak self] in
            while true {
                Thread.sleep(forTimeInterval: 0.5)
                guard let self else { return }
                let current = NSPasteboard.general
                let count = current.changeCount
                if count == self.lastPasteboardChangeCount { continue }
                self.lastPasteboardChangeCount = count
                guard let text = current.string(forType: .string),
                    !text.isEmpty,
                    text != self.lastSentClipboard,
                    text.utf8.count < 1_000_000
                else { continue }
                self.lastSentClipboard = text
                log("[clip] 发出剪贴板 \(text.count) 字符")
                let payload = Data(text.utf8)
                let header = writeFrameHeader(
                    frameId: 0, ptsUS: 0, width: 0, height: 0, keyframe: false,
                    kind: FrameKind.clipboard)
                emitFrame(header: header, body: payload)
            }
        }
    }

    func handleCommand(_ line: String) {
        let parts = line.split(separator: " ").map(String.init)
        guard let command = parts.first else { return }
        switch command {
        case "vk":
            guard parts.count >= 3, let code = UInt16(parts[1]) else { return }
            postKey(code: code, pressed: parts[2] == "1")
        case "move":
            guard parts.count >= 3, let x = Double(parts[1]), let y = Double(parts[2]) else { return }
            postMouseMove(x: x, y: y)
        case "click":
            guard parts.count >= 2 else { return }
            postClick(pressed: parts[1] == "1")
        case "rclick":
            guard parts.count >= 2 else { return }
            postClick(pressed: parts[1] == "1", right: true)
        case "wheel":
            guard parts.count >= 3, let dx = Int32(parts[1]), let dy = Int32(parts[2]) else { return }
            postWheel(dx: dx, dy: dy)
        case "clip":
            guard parts.count >= 2, let data = Data(base64Encoded: parts[1]),
                let text = String(data: data, encoding: .utf8)
            else { return }
            let pasteboard = NSPasteboard.general
            pasteboard.clearContents()
            pasteboard.setString(text, forType: .string)
            // 记下变更计数，避免把自己刚写入的内容再发回去
            lastPasteboardChangeCount = pasteboard.changeCount
            lastSentClipboard = text
        case "bitrate":
            guard parts.count >= 2, let kbps = Int(parts[1]) else { return }
            bitrate = kbps * 1000
            encoder?.setBitrate(kbps: kbps)
        case "display":
            guard parts.count >= 2, let index = Int(parts[1]) else { return }
            switchDisplay(index)
        case "keyframe":
            encoder?.requestKeyframe()
            captureOnce()
        case "quit":
            running = false
            exit(0)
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
        let app = App(bitrate: bitrate, fps: fps)

        // stdin 读命令
        DispatchQueue.global(qos: .userInitiated).async {
            while let line = readLine(strippingNewline: true) {
                app.handleCommand(line)
            }
            exit(0)
        }

        app.startClipboardPolling()

        Task {
            do {
                try await app.start()
            } catch {
                log("启动失败：\(error)")
                exit(1)
            }
        }

        RunLoop.main.run()
    }
}
