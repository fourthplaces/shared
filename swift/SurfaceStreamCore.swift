import AppKit
import CoreGraphics
import CoreMedia
import CoreVideo
import Foundation
import Network
import VideoToolbox

// MARK: - SurfaceWire (Universal 12-byte Binary Wire Framing + PNG/avcC Helpers)
//
// Wire format (v1):
//   0x01 VideoConfig (`avcC` box -> synchronous WebCodecs VideoDecoder.configure)
//   0x02 LosslessPng (instant first paint, idle-settle sharpness, or PNG-only streams)
//   0x03 H264Chunk   (AVCC length-prefixed NALUs)
public enum SurfaceWire {
    public static let headerBytes = 12
    public static let msgVideoConfig: UInt8 = 0x01
    public static let msgLosslessPng: UInt8 = 0x02
    public static let msgH264Chunk: UInt8 = 0x03
    public static let flagKeyframe: UInt8 = 0x01

    public static func clampEven(_ value: Int, minVal: Int = 64, maxVal: Int = 4096) -> Int {
        let clamped = max(minVal, min(maxVal, value))
        return clamped - (clamped % 2)
    }

    public static func packVideoConfig(
        width: UInt16,
        height: UInt16,
        profile: UInt8,
        compat: UInt8,
        level: UInt8,
        avcC: Data
    ) -> Data {
        var out = Data(capacity: headerBytes + avcC.count)
        out.append(msgVideoConfig)
        out.append(0x00)
        out.append(0x00)
        out.append(0x00)
        var wLE = width.littleEndian
        var hLE = height.littleEndian
        withUnsafeBytes(of: &wLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &hLE) { out.append(contentsOf: $0) }
        out.append(profile)
        out.append(compat)
        out.append(level)
        out.append(0x00)
        out.append(avcC)
        return out
    }

    public static func packLosslessPng(
        width: UInt16,
        height: UInt16,
        seq: UInt32,
        png: Data
    ) -> Data {
        var out = Data(capacity: headerBytes + png.count)
        out.append(msgLosslessPng)
        out.append(0x00)
        out.append(0x00)
        out.append(0x00)
        var wLE = width.littleEndian
        var hLE = height.littleEndian
        var seqLE = seq.littleEndian
        withUnsafeBytes(of: &wLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &hLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &seqLE) { out.append(contentsOf: $0) }
        out.append(png)
        return out
    }

    public static func packH264Chunk(
        isKey: Bool,
        seq: UInt32,
        tsUs: UInt32,
        avccBytes: Data
    ) -> Data {
        var out = Data(capacity: headerBytes + avccBytes.count)
        out.append(msgH264Chunk)
        out.append(isKey ? flagKeyframe : 0x00)
        out.append(0x00)
        out.append(0x00)
        var seqLE = seq.littleEndian
        var tsLE = tsUs.littleEndian
        withUnsafeBytes(of: &seqLE) { out.append(contentsOf: $0) }
        withUnsafeBytes(of: &tsLE) { out.append(contentsOf: $0) }
        out.append(avccBytes)
        return out
    }

    public static func buildAvcC(
        sps: Data,
        pps: Data
    ) -> (avcC: Data, profile: UInt8, compat: UInt8, level: UInt8) {
        let profile: UInt8 = sps.count > 1 ? sps[1] : 0x42
        let compat: UInt8 = sps.count > 2 ? sps[2] : 0x00
        let level: UInt8 = sps.count > 3 ? sps[3] : 0x2a
        var avcC = Data()
        avcC.append(1)
        avcC.append(profile)
        avcC.append(compat)
        avcC.append(level)
        avcC.append(0xFF)
        avcC.append(0xE1)
        var spsLenBE = UInt16(sps.count).bigEndian
        withUnsafeBytes(of: &spsLenBE) { avcC.append(contentsOf: $0) }
        avcC.append(sps)
        avcC.append(1)
        var ppsLenBE = UInt16(pps.count).bigEndian
        withUnsafeBytes(of: &ppsLenBE) { avcC.append(contentsOf: $0) }
        avcC.append(pps)
        return (avcC, profile, compat, level)
    }

    public static func encodePixelBufferPng(_ pb: CVPixelBuffer) -> Data? {
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        let w = CVPixelBufferGetWidth(pb)
        let h = CVPixelBufferGetHeight(pb)
        let bpr = CVPixelBufferGetBytesPerRow(pb)
        let cs = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue
        guard let base = CVPixelBufferGetBaseAddress(pb),
              let ctx = CGContext(
                  data: base,
                  width: w,
                  height: h,
                  bitsPerComponent: 8,
                  bytesPerRow: bpr,
                  space: cs,
                  bitmapInfo: bitmapInfo
              ),
              let cgImg = ctx.makeImage()
        else { return nil }
        let rep = NSBitmapImageRep(cgImage: cgImg)
        return rep.representation(using: .png, properties: [:])
    }
}

// MARK: - SurfaceH264Encoder (Apple VideoToolbox Real-Time H.264 Encoder)
public final class SurfaceH264Encoder {
    private var session: VTCompressionSession?
    public let width: Int32
    public let height: Int32
    private var seq: UInt32 = 0
    private var lastConfig: Data?
    public var onPacket: ((Data) -> Void)?
    public var totalEncoded: Int = 0
    public var totalBytes: Int = 0
    public var totalEncodeMs: Double = 0

    public init(width: Int32, height: Int32, fps: Int32 = 60, bitrate: Int = 8_000_000) throws {
        self.width = width
        self.height = height
        var s: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: nil,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: { refCon, _, status, _, sampleBuffer in
                guard let refCon else { return }
                let enc = Unmanaged<SurfaceH264Encoder>.fromOpaque(refCon).takeUnretainedValue()
                enc.handleEncoded(status: status, sampleBuffer: sampleBuffer)
            },
            refcon: Unmanaged.passUnretained(self).toOpaque(),
            compressionSessionOut: &s
        )
        guard status == noErr, let session = s else {
            throw NSError(domain: "SurfaceH264Encoder", code: Int(status))
        }
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxFrameDelayCount, value: 1 as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_Baseline_AutoLevel)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: fps as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bitrate as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: (fps * 2) as CFNumber)
        VTCompressionSessionPrepareToEncodeFrames(session)
        self.session = session
    }

    deinit { invalidate() }

    public func invalidate() {
        if let s = session {
            VTCompressionSessionInvalidate(s)
            session = nil
        }
    }

    public func resetConfig() {
        lastConfig = nil
    }

    public func encode(
        pixelBuffer: CVPixelBuffer,
        pts: CMTime,
        duration: CMTime,
        forceKey: Bool
    ) {
        guard let session else { return }
        let t0 = CFAbsoluteTimeGetCurrent()
        var props: CFDictionary? = nil
        if forceKey {
            props = [kVTEncodeFrameOptionKey_ForceKeyFrame: kCFBooleanTrue] as CFDictionary
        }
        VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: duration,
            frameProperties: props,
            sourceFrameRefcon: nil,
            infoFlagsOut: nil
        )
        totalEncodeMs += (CFAbsoluteTimeGetCurrent() - t0) * 1000.0
    }

    public func encode(pixelBuffer: CVPixelBuffer, ptsUs: UInt64, forceKey: Bool, frameDurationUs: Int64 = 16_666) {
        encode(
            pixelBuffer: pixelBuffer,
            pts: CMTime(value: Int64(ptsUs), timescale: 1_000_000),
            duration: CMTime(value: frameDurationUs, timescale: 1_000_000),
            forceKey: forceKey
        )
    }

    private func handleEncoded(status: OSStatus, sampleBuffer: CMSampleBuffer?) {
        guard status == noErr, let sampleBuffer else { return }
        var isKey = false
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[CFString: Any]],
           let first = attachments.first {
            isKey = !((first[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false)
        }
        if isKey, let fmt = CMSampleBufferGetFormatDescription(sampleBuffer) {
            var spsPtr: UnsafePointer<UInt8>?
            var ppsPtr: UnsafePointer<UInt8>?
            var spsSize = 0
            var ppsSize = 0
            let s1 = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt,
                parameterSetIndex: 0,
                parameterSetPointerOut: &spsPtr,
                parameterSetSizeOut: &spsSize,
                parameterSetCountOut: nil,
                nalUnitHeaderLengthOut: nil
            )
            let s2 = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt,
                parameterSetIndex: 1,
                parameterSetPointerOut: &ppsPtr,
                parameterSetSizeOut: &ppsSize,
                parameterSetCountOut: nil,
                nalUnitHeaderLengthOut: nil
            )
            if s1 == noErr, s2 == noErr, let spsPtr, let ppsPtr, spsSize > 0, ppsSize > 0 {
                let built = SurfaceWire.buildAvcC(
                    sps: Data(bytes: spsPtr, count: spsSize),
                    pps: Data(bytes: ppsPtr, count: ppsSize)
                )
                let cfg = SurfaceWire.packVideoConfig(
                    width: UInt16(width),
                    height: UInt16(height),
                    profile: built.profile,
                    compat: built.compat,
                    level: built.level,
                    avcC: built.avcC
                )
                if cfg != lastConfig {
                    lastConfig = cfg
                    onPacket?(cfg)
                }
            }
        }
        guard let block = CMSampleBufferGetDataBuffer(sampleBuffer) else { return }
        let len = CMBlockBufferGetDataLength(block)
        guard len > 0 else { return }
        var raw = Data(count: len)
        let copyStatus = raw.withUnsafeMutableBytes { ptr -> OSStatus in
            guard let base = ptr.baseAddress else { return -1 }
            return CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: len, destination: base)
        }
        guard copyStatus == noErr else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let tsUs: UInt32 = pts.isValid && pts.timescale > 0
            ? UInt32(truncatingIfNeeded: Int64(Double(pts.value) / Double(pts.timescale) * 1_000_000.0))
            : 0
        seq &+= 1
        totalEncoded += 1
        totalBytes += len
        onPacket?(SurfaceWire.packH264Chunk(isKey: isKey, seq: seq, tsUs: tsUs, avccBytes: raw))
    }
}

// MARK: - SurfaceWebSocketHub (Loopback NWListener Binary + JSON WebSocket Hub)
public final class SurfaceWebSocketHub {
    public let ioQueue: DispatchQueue
    private var listener: NWListener?
    private var connections: [ObjectIdentifier: NWConnection] = [:]

    public var onReady: ((UInt16) -> Void)?
    public var onClientReady: ((NWConnection) -> Void)?
    public var onClientMessage: ((Data, NWConnection) -> Void)?
    public var onClientClosed: ((ObjectIdentifier) -> Void)?

    public init(queueLabel: String = "fourthplaces.surface-stream.ws") {
        self.ioQueue = DispatchQueue(label: queueLabel)
    }

    public func start(port: UInt16, printReadyLine: Bool = true) throws {
        let tcp = NWProtocolTCP.Options()
        tcp.noDelay = true
        let params = NWParameters(tls: nil, tcp: tcp)
        let wsOpts = NWProtocolWebSocket.Options()
        wsOpts.autoReplyPing = true
        params.defaultProtocolStack.applicationProtocols.insert(wsOpts, at: 0)

        let listener: NWListener
        if port == 0 {
            listener = try NWListener(using: params)
        } else {
            guard let nwPort = NWEndpoint.Port(rawValue: port) else {
                throw NSError(domain: "SurfaceWebSocketHub", code: -1)
            }
            listener = try NWListener(using: params, on: nwPort)
        }
        listener.stateUpdateHandler = { [weak self] state in
            if case .ready = state, let actual = listener.port?.rawValue {
                if printReadyLine {
                    print("READY port=\(actual)")
                    fflush(stdout)
                }
                self?.onReady?(actual)
            }
        }
        listener.newConnectionHandler = { [weak self] conn in
            self?.accept(conn)
        }
        listener.start(queue: ioQueue)
        self.listener = listener
    }

    public func stop() {
        ioQueue.async {
            self.listener?.cancel()
            self.listener = nil
            for conn in self.connections.values {
                conn.cancel()
            }
            self.connections.removeAll()
        }
    }

    private func accept(_ conn: NWConnection) {
        let id = ObjectIdentifier(conn)
        connections[id] = conn
        conn.stateUpdateHandler = { [weak self] state in
            guard let self else { return }
            switch state {
            case .ready:
                self.onClientReady?(conn)
            case .failed, .cancelled:
                self.connections.removeValue(forKey: id)
                self.onClientClosed?(id)
            default:
                break
            }
        }
        receiveLoop(conn)
        conn.start(queue: ioQueue)
    }

    private func receiveLoop(_ conn: NWConnection) {
        conn.receiveMessage { [weak self] data, ctx, _, err in
            guard let self else { return }
            if err != nil {
                let id = ObjectIdentifier(conn)
                self.connections.removeValue(forKey: id)
                conn.cancel()
                self.onClientClosed?(id)
                return
            }
            if let data, !data.isEmpty,
               let wsMeta = ctx?.protocolMetadata(definition: NWProtocolWebSocket.definition) as? NWProtocolWebSocket.Metadata,
               wsMeta.opcode == .text {
                self.onClientMessage?(data, conn)
            }
            self.receiveLoop(conn)
        }
    }

    public func sendText(_ obj: [String: Any], to conn: NWConnection) {
        guard let data = try? JSONSerialization.data(withJSONObject: obj) else { return }
        let meta = NWProtocolWebSocket.Metadata(opcode: .text)
        let ctx = NWConnection.ContentContext(identifier: "txt", metadata: [meta])
        conn.send(content: data, contentContext: ctx, isComplete: true, completion: .idempotent)
    }

    public func sendBinary(_ data: Data, to conn: NWConnection) {
        let meta = NWProtocolWebSocket.Metadata(opcode: .binary)
        let ctx = NWConnection.ContentContext(identifier: "bin", metadata: [meta])
        conn.send(content: data, contentContext: ctx, isComplete: true, completion: .idempotent)
    }

    public func broadcastText(_ obj: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: obj) else { return }
        ioQueue.async {
            let meta = NWProtocolWebSocket.Metadata(opcode: .text)
            let ctx = NWConnection.ContentContext(identifier: "txt", metadata: [meta])
            for conn in self.connections.values {
                conn.send(content: data, contentContext: ctx, isComplete: true, completion: .idempotent)
            }
        }
    }

    public func broadcastBinary(_ data: Data) {
        ioQueue.async {
            let meta = NWProtocolWebSocket.Metadata(opcode: .binary)
            let ctx = NWConnection.ContentContext(identifier: "bin", metadata: [meta])
            for conn in self.connections.values {
                conn.send(content: data, contentContext: ctx, isComplete: true, completion: .idempotent)
            }
        }
    }
}
