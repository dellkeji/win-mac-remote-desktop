// P1/P2 验证探针：ScreenCaptureKit 采集 + VideoToolbox 硬件编码。
//
// 用途：
//   1. 确认 GUI 会话里能采集（SSH 会话里不行，必须由 LaunchAgent 启动）
//   2. 确认 TCC 授权状态
//   3. 测采集帧率、采集到交付延迟、编码延迟、码率与 CPU 占用
//   4. --444 时尝试 HEVC 4:4:4（未公开 profile，属于 P2）
//
// 构建与运行见 scripts/mac/build-probe.sh 与 scripts/mac/run-probe.sh。

import AppKit
import CoreImage
import CoreMedia
import CoreVideo
import Foundation
import QuartzCore
import ScreenCaptureKit
import VideoToolbox

// MARK: - 编码器

final class HEVCEncoder {
    private var session: VTCompressionSession?
    private let lock = NSLock()
    private var submitTimes: [Int64: Double] = [:]
    private(set) var encodedFrames = 0
    private(set) var totalBytes = 0
    private(set) var latenciesMS: [Double] = []
    private(set) var keyframes = 0
    private(set) var dropped = 0
    private(set) var usingHardware = false

    init?(width: Int, height: Int, bitrate: Int, force444: Bool) {
        let specification: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true
        ]
        var pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        if force444 {
            pixelFormat = kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
        }
        let attributes: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
            kCVPixelBufferPixelFormatTypeKey: pixelFormat,
        ]

        var created: VTCompressionSession?
        let context = Unmanaged.passUnretained(self).toOpaque()
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: Int32(width),
            height: Int32(height),
            codecType: kCMVideoCodecType_HEVC,
            encoderSpecification: specification as CFDictionary,
            imageBufferAttributes: attributes as CFDictionary,
            compressedDataAllocator: nil,
            outputCallback: hevcOutputCallback,
            refcon: context,
            compressionSessionOut: &created
        )
        guard status == noErr, let session = created else {
            print("结果：创建编码器失败，status=\(status)")
            return nil
        }
        self.session = session

        func setNumber(_ key: CFString, _ value: Int) {
            let result = VTSessionSetProperty(session, key: key, value: NSNumber(value: value))
            if result != noErr { print("设置 \(key) 失败：\(result)") }
        }
        func setBoolean(_ key: CFString, _ value: Bool) {
            let result = VTSessionSetProperty(
                session, key: key, value: value ? kCFBooleanTrue : kCFBooleanFalse)
            if result != noErr { print("设置 \(key) 失败：\(result)") }
        }

        setBoolean(kVTCompressionPropertyKey_RealTime, true)
        setBoolean(kVTCompressionPropertyKey_AllowFrameReordering, false)
        setNumber(kVTCompressionPropertyKey_MaxKeyFrameInterval, 600)
        setNumber(kVTCompressionPropertyKey_ExpectedFrameRate, 60)
        setNumber(kVTCompressionPropertyKey_AverageBitRate, bitrate)
        if force444 {
            // 未公开的 profile，Chromium 已在用；失败时说明硬件或系统不支持
            let result = VTSessionSetProperty(
                session,
                key: kVTCompressionPropertyKey_ProfileLevel,
                value: "HEVC_Main444_AutoLevel" as CFString)
            if result != noErr { print("4:4:4 profile 设置失败：\(result)") }
        }

        VTCompressionSessionPrepareToEncodeFrames(session)

        var property: CFTypeRef?
        let copied = VTSessionCopyProperty(
            session,
            key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
            allocator: kCFAllocatorDefault,
            valueOut: &property)
        if copied == noErr, let number = property as? NSNumber {
            usingHardware = number.boolValue
        }
    }

    func encode(_ buffer: CVPixelBuffer, pts: CMTime) {
        guard let session else { return }
        lock.lock()
        submitTimes[pts.value] = CACurrentMediaTime()
        lock.unlock()
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: buffer,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: nil,
            sourceFrameRefcon: nil,
            infoFlagsOut: nil
        )
        if status != noErr {
            print("提交编码失败：\(status)")
        }
    }

    fileprivate func handle(sampleBuffer: CMSampleBuffer, flags: VTEncodeInfoFlags) {
        if flags.contains(.frameDropped) {
            lock.lock(); dropped += 1; lock.unlock()
            return
        }
        var bytes = 0
        if let block = CMSampleBufferGetDataBuffer(sampleBuffer) {
            bytes = CMBlockBufferGetDataLength(block)
        }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer).value
        let now = CACurrentMediaTime()
        var sync = false
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(
            sampleBuffer, createIfNecessary: false) as? [[CFString: Any]],
            let first = attachments.first,
            let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool
        {
            sync = !notSync
        } else {
            sync = true
        }

        lock.lock()
        encodedFrames += 1
        totalBytes += bytes
        if sync { keyframes += 1 }
        if let submitted = submitTimes.removeValue(forKey: pts) {
            latenciesMS.append((now - submitted) * 1000)
        }
        lock.unlock()
    }

    func finish() {
        if let session {
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
        }
    }

    func report(captureSeconds: Double) {
        lock.lock()
        let frames = encodedFrames
        let bytes = totalBytes
        let latencies = latenciesMS.sorted()
        let keys = keyframes
        let drops = dropped
        lock.unlock()

        guard frames > 0 else {
            print("编码结果：没有输出任何帧")
            return
        }
        let p50 = latencies.isEmpty ? 0 : latencies[latencies.count / 2]
        let p95 = latencies.isEmpty ? 0 : latencies[min(latencies.count - 1, Int(Double(latencies.count) * 0.95))]
        let mbps = Double(bytes) * 8 / captureSeconds / 1_000_000
        print(
            String(
                format: "编码结果：%d 帧（关键帧 %d，丢弃 %d），平均 %.1f KB/帧，码率 %.1f Mbps，提交到输出延迟 p50=%.2fms p95=%.2fms，硬件编码=%@",
                frames, keys, drops,
                Double(bytes) / Double(frames) / 1024,
                mbps, p50, p95,
                usingHardware ? "是" : "否"
            )
        )
    }
}

private let hevcOutputCallback: VTCompressionOutputCallback = {
    refcon, _, status, flags, sampleBuffer in
    guard let refcon, status == noErr, let sampleBuffer else { return }
    let encoder = Unmanaged<HEVCEncoder>.fromOpaque(refcon).takeUnretainedValue()
    encoder.handle(sampleBuffer: sampleBuffer, flags: flags)
}

private func dumpPNG(_ buffer: CVPixelBuffer, to path: String) {
    let image = CIImage(cvPixelBuffer: buffer)
    let context = CIContext()
    guard let cgImage = context.createCGImage(image, from: image.extent) else { return }
    let rep = NSBitmapImageRep(cgImage: cgImage)
    guard let data = rep.representation(using: .png, properties: [:]) else { return }
    try? data.write(to: URL(fileURLWithPath: path))
    print("首帧已保存：\(path)")
}

// MARK: - 采集

final class FrameSink: NSObject, SCStreamOutput {
    private let encoder: HEVCEncoder
    private let dumpPath: String?
    private let lock = NSLock()
    private var completeFrames = 0
    private var firstPTS: Double?
    private var lastPTS: Double?
    private var captureLatenciesMS: [Double] = []
    private var dumped = false

    init(encoder: HEVCEncoder, dumpPath: String?) {
        self.encoder = encoder
        self.dumpPath = dumpPath
    }

    func stream(
        _ stream: SCStream,
        didOutputSampleBuffer sampleBuffer: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard type == .screen, sampleBuffer.isValid else { return }
        guard
            let attachments = CMSampleBufferGetSampleAttachmentsArray(
                sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
            let statusRaw = attachments.first?[.status] as? Int,
            statusRaw == SCFrameStatus.complete.rawValue
        else {
            return
        }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }

        lock.lock()
        let shouldDump = !dumped && dumpPath != nil
        if shouldDump { dumped = true }
        lock.unlock()
        if shouldDump, let path = dumpPath {
            dumpPNG(pixelBuffer, to: path)
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let now = CACurrentMediaTime()

        lock.lock()
        completeFrames += 1
        if firstPTS == nil { firstPTS = pts.seconds }
        lastPTS = pts.seconds
        captureLatenciesMS.append(max(0, (now - pts.seconds) * 1000))
        lock.unlock()

        encoder.encode(pixelBuffer, pts: pts)
    }

    func report() -> Double {
        lock.lock()
        defer { lock.unlock() }
        guard completeFrames > 0, let first = firstPTS, let last = lastPTS, last > first else {
            print("采集结果：未收到任何完整帧")
            return 0
        }
        let seconds = last - first
        let sorted = captureLatenciesMS.sorted()
        let p50 = sorted[sorted.count / 2]
        let p95 = sorted[min(sorted.count - 1, Int(Double(sorted.count) * 0.95))]
        print(
            String(
                format: "采集结果：%d 帧 / %.2f 秒 = %.1f fps；采集到交付延迟 p50=%.1fms p95=%.1fms",
                completeFrames, seconds, Double(completeFrames - 1) / seconds, p50, p95
            )
        )
        return seconds
    }
}

// MARK: - 进程自身 CPU 占用

func cpuSeconds() -> Double {
    var usage = rusage()
    getrusage(RUSAGE_SELF, &usage)
    let user = Double(usage.ru_utime.tv_sec) + Double(usage.ru_utime.tv_usec) / 1_000_000
    let system = Double(usage.ru_stime.tv_sec) + Double(usage.ru_stime.tv_usec) / 1_000_000
    return user + system
}

// MARK: - 入口

@main
struct CaptureProbe {
    static func main() async {
        let arguments = CommandLine.arguments
        let force444 = arguments.contains("--444")
        let dumpPath: String? = arguments.contains("--dump") ? "/tmp/capture-probe.png" : nil
        let seconds: UInt64 = 5

        do {
            let content = try await SCShareableContent.excludingDesktopWindows(
                false, onScreenWindowsOnly: true)
            guard let display = content.displays.first else {
                print("结果：没有可用显示器")
                return
            }
            print("显示器：id=\(display.displayID) \(display.width)x\(display.height)，4:4:4=\(force444)")

            let configuration = SCStreamConfiguration()
            configuration.width = display.width
            configuration.height = display.height
            configuration.minimumFrameInterval = CMTime(value: 1, timescale: 60)
            configuration.queueDepth = 3
            configuration.showsCursor = false
            configuration.pixelFormat =
                force444
                ? kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
                : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange

            guard
                let encoder = HEVCEncoder(
                    width: display.width,
                    height: display.height,
                    bitrate: 20_000_000,
                    force444: force444)
            else {
                return
            }

            let filter = SCContentFilter(display: display, excludingWindows: [])
            let sink = FrameSink(encoder: encoder, dumpPath: dumpPath)
            let stream = SCStream(filter: filter, configuration: configuration, delegate: nil)
            try stream.addStreamOutput(
                sink, type: .screen, sampleHandlerQueue: DispatchQueue(label: "capture"))

            let cpuBefore = cpuSeconds()
            let wallBefore = CACurrentMediaTime()

            try await stream.startCapture()
            try await Task.sleep(nanoseconds: seconds * 1_000_000_000)
            try await stream.stopCapture()

            let elapsed = sink.report()
            encoder.finish()
            encoder.report(captureSeconds: max(elapsed, 0.001))

            let cpu = cpuSeconds() - cpuBefore
            let wall = CACurrentMediaTime() - wallBefore
            print(String(format: "进程 CPU：%.1f%%（单核百分比，wall %.2fs）", cpu / wall * 100, wall))
        } catch {
            print("错误：\(error)")
            print("如果是权限问题，需要在 Mac 上给本程序授予\"屏幕与系统音频录制\"。")
        }
    }
}
