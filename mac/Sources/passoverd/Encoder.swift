import CoreMedia
import VideoToolbox

/// Hardware H.264 encoder that emits Annex-B access units (start codes, SPS/PPS before every keyframe),
/// which is what ffplay/mpv and the Linux client consume straight off a TCP socket.
final class H264Encoder {
    private var session: VTCompressionSession?
    private var size = (w: 0, h: 0)
    private var forceKey = true
    /// Changing it applies to the running session immediately (VideoToolbox supports live rate changes).
    var bitrate: Int {
        didSet {
            if let session { VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bitrate as CFNumber) }
        }
    }
    private let onFrame: (Data) -> Void

    init(bitrate: Int, onFrame: @escaping (Data) -> Void) {
        self.bitrate = bitrate
        self.onFrame = onFrame
    }

    func requestKeyframe() { forceKey = true }

    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime) {
        let w = CVPixelBufferGetWidth(pixelBuffer), h = CVPixelBufferGetHeight(pixelBuffer)
        // VideoToolbox sessions are fixed-size: a window resize means a new session (and a keyframe).
        if session == nil || w != size.w || h != size.h {
            makeSession(w: w, h: h)
        }
        guard let session else { return }
        var opts: CFDictionary?
        if forceKey {
            opts = [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
            forceKey = false
        }
        VTCompressionSessionEncodeFrame(session, imageBuffer: pixelBuffer, presentationTimeStamp: pts,
                                        duration: .invalid, frameProperties: opts, infoFlagsOut: nil) {
            [weak self] status, _, sample in
            guard status == noErr, let sample, let self else { return }
            if let au = H264Encoder.annexB(sample) { self.onFrame(au) }
        }
    }

    private func makeSession(w: Int, h: Int) {
        if let session { VTCompressionSessionInvalidate(session) }
        session = nil
        size = (w, h)
        forceKey = true
        let spec = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true] as CFDictionary
        var s: VTCompressionSession?
        let err = VTCompressionSessionCreate(allocator: nil, width: Int32(w), height: Int32(h),
                                             codecType: kCMVideoCodecType_H264, encoderSpecification: spec,
                                             imageBufferAttributes: nil, compressedDataAllocator: nil,
                                             outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        guard err == noErr, let s else {
            plog("VTCompressionSessionCreate failed: \(err)")
            return
        }
        let props: [CFString: Any] = [
            kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_AllowFrameReordering: false,
            kVTCompressionPropertyKey_ProfileLevel: kVTProfileLevel_H264_High_AutoLevel,
            kVTCompressionPropertyKey_AverageBitRate: bitrate,
            // Keyframes are also forced on client connect and resize; 2 s is the recovery safety net.
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: 2,
            kVTCompressionPropertyKey_ExpectedFrameRate: 60,
            kVTCompressionPropertyKey_ColorPrimaries: kCVImageBufferColorPrimaries_ITU_R_709_2,
            kVTCompressionPropertyKey_TransferFunction: kCVImageBufferTransferFunction_ITU_R_709_2,
            kVTCompressionPropertyKey_YCbCrMatrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        ]
        for (k, v) in props {
            let st = VTSessionSetProperty(s, key: k, value: v as CFTypeRef)
            if st != noErr { plog("VTSessionSetProperty \(k) failed: \(st)") }
        }
        VTCompressionSessionPrepareToEncodeFrames(s)
        session = s
        plog("encoder \(w)x\(h) @ \(bitrate / 1_000_000) Mbps")
    }

    /// AVCC (length-prefixed) sample -> Annex-B bytes, with SPS/PPS prepended on keyframes.
    static func annexB(_ sample: CMSampleBuffer) -> Data? {
        guard let block = CMSampleBufferGetDataBuffer(sample) else { return nil }
        let startCode: [UInt8] = [0, 0, 0, 1]
        var out = Data()

        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
        let notSync = attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false
        if !notSync, let fmt = CMSampleBufferGetFormatDescription(sample) {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                               parameterSetSizeOut: nil, parameterSetCountOut: &count,
                                                               nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var ptr: UnsafePointer<UInt8>?
                var len = 0
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: i, parameterSetPointerOut: &ptr,
                                                                      parameterSetSizeOut: &len, parameterSetCountOut: nil,
                                                                      nalUnitHeaderLengthOut: nil) == noErr, let ptr {
                    out.append(contentsOf: startCode)
                    out.append(ptr, count: len)
                }
            }
        }

        var total = 0
        var raw: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &total,
                                          dataPointerOut: &raw) == noErr, let raw else { return nil }
        let bytes = UnsafeRawPointer(raw).assumingMemoryBound(to: UInt8.self)
        var off = 0
        while off + 4 <= total {
            let n = Int(bytes[off]) << 24 | Int(bytes[off + 1]) << 16 | Int(bytes[off + 2]) << 8 | Int(bytes[off + 3])
            off += 4
            guard n > 0, off + n <= total else { break }
            out.append(contentsOf: startCode)
            out.append(bytes + off, count: n)
            off += n
        }
        // Trailing access-unit delimiter: lets stream parsers (ffmpeg, mpv, the Linux client) end this
        // frame immediately instead of waiting for the next one, which may never come if the window goes idle.
        out.append(contentsOf: [0, 0, 0, 1, 0x09, 0xF0])
        return out
    }
}

func plog(_ s: String) {
    FileHandle.standardError.write(Data("passoverd: \(s)\n".utf8))
}
