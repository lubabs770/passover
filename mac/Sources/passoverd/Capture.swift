import CoreMedia
import ScreenCaptureKit

/// Captures one macOS window with ScreenCaptureKit and feeds NV12 frames to an H264Encoder.
/// Follows live resizes: when the window's content size changes the stream is reconfigured
/// and the encoder rebuilds itself at the new size.
final class WindowCapture: NSObject, SCStreamOutput, SCStreamDelegate {
    let window: SCWindow
    let encoder: H264Encoder
    let scale: CGFloat
    var onStop: (() -> Void)?
    private var stream: SCStream?
    private var lastBuffer: CVPixelBuffer?
    private var lastPTS = CMTime.zero
    private var configured = CGSize.zero
    /// Exact output size in pixels requested by the PC (its tile's physical size), so it can draw 1:1.
    private var target: CGSize?
    private var refineGen = 0  // bumped by every real frame; cancels refinement in flight
    private let queue = DispatchQueue(label: "passover.capture")

    init(window: SCWindow, scale: CGFloat, encoder: H264Encoder) {
        self.window = window
        self.scale = scale
        self.encoder = encoder
    }

    func start() async throws {
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let config = makeConfig(for: window.frame.size)
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        try await stream.startCapture()
        await MainActor.run {
            self.stream = stream  // stop() runs on main
            // The PC may have sent its tile size while capture was still starting.
            if target != nil { stream.updateConfiguration(makeConfig(for: configured)) { _ in } }
        }
    }

    func stop() {
        stream?.stopCapture { _ in }
        stream = nil
    }

    /// New viewer: re-encode the last frame as a keyframe so it sees a picture immediately,
    /// even if the window is idle and ScreenCaptureKit is sending no new frames.
    func keyframeNow() {
        queue.async { [self] in
            encoder.requestKeyframe()
            if let lastBuffer { encoder.encode(lastBuffer, pts: now()) }
            refine()
        }
    }

    /// Low-latency rate control gives each frame a small fixed budget, and an idle window sends no
    /// more frames, so text would stay at its rough first-pass quality. Re-encoding the unchanged
    /// frame a few times lets the encoder spend those budgets sharpening it (~130 ms at 60 fps).
    private func refine(_ left: Int = 8) {
        refineGen += 1
        let gen = refineGen
        func step(_ n: Int) {
            queue.asyncAfter(deadline: .now() + .milliseconds(16)) { [self] in
                guard gen == refineGen, n > 0, let lastBuffer else { return }
                encoder.encode(lastBuffer, pts: now())
                step(n - 1)
            }
        }
        step(left)
    }

    private func now() -> CMTime { CMClockGetTime(CMClockGetHostTimeClock()) }

    /// The PC's tile changed size: capture at exactly that many pixels from now on.
    func setTarget(_ px: CGSize) {
        DispatchQueue.main.async { [self] in
            target = px
            stream?.updateConfiguration(makeConfig(for: configured)) { err in
                if let err { plog("updateConfiguration: \(err)") }
            }
        }
    }

    private func makeConfig(for points: CGSize) -> SCStreamConfiguration {
        let c = SCStreamConfiguration()
        let px = target ?? CGSize(width: points.width * scale, height: points.height * scale)
        // H.264 wants even dimensions.
        c.width = max(2, Int(px.width.rounded()) & ~1)
        c.height = max(2, Int(px.height.rounded()) & ~1)
        c.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        c.colorMatrix = CGDisplayStream.yCbCrMatrix_ITU_R_709_2
        c.minimumFrameInterval = CMTime(value: 1, timescale: 60)
        c.queueDepth = 3
        c.showsCursor = false  // the PC draws its own pointer
        c.scalesToFit = true
        configured = points
        return c
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        if ProcessInfo.processInfo.environment["PASSOVER_DEBUG"] != nil {
            let i = (CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first
            plog("frame status=\(String(describing: i?[.status])) rect=\(String(describing: i?[.contentRect])) cs=\(String(describing: i?[.contentScale])) sf=\(String(describing: i?[.scaleFactor])) img=\(CMSampleBufferGetImageBuffer(sample).map { "\(CVPixelBufferGetWidth($0))x\(CVPixelBufferGetHeight($0))" } ?? "nil")")
        }
        guard type == .screen, sample.isValid,
              let info = (CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first,
              let raw = info[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete,
              let pb = CMSampleBufferGetImageBuffer(sample) else { return }

        // contentRect is in points relative to the configured output; if the window grew or shrank, follow it.
        // contentScale = output size / window size, so contentRect / contentScale is the window's real size.
        if let rectDict = info[.contentRect], let rect = CGRect(dictionaryRepresentation: rectDict as! CFDictionary),
           let contentScale = info[.contentScale] as? CGFloat, contentScale > 0 {
            let points = CGSize(width: rect.width / contentScale, height: rect.height / contentScale)
            // With a target from the PC the output size is fixed; the window is scaled to fit it.
            if target == nil, abs(points.width - configured.width) > 1 || abs(points.height - configured.height) > 1 {
                stream.updateConfiguration(makeConfig(for: points)) { err in
                    if let err { plog("updateConfiguration: \(err)") }
                }
            }
        }

        lastBuffer = pb
        lastPTS = sample.presentationTimeStamp
        encoder.encode(pb, pts: lastPTS)
        refine()
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        plog("capture of window \(window.windowID) stopped: \(error.localizedDescription)")
        onStop?()
    }
}

/// On-screen-or-not, normal-layer windows that belong to a real app.
func shareableWindows() async throws -> [SCWindow] {
    let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
    return content.windows.filter {
        $0.windowLayer == 0 && $0.owningApplication != nil && $0.frame.width > 40 && $0.frame.height > 40
    }
}
