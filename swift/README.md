# Swift Shared Primitives (`swift/`)

Dependency-free Apple-platform Swift sources shared across Fourth Places native hosts and streaming helpers. Both files are drop-in single-file modules with zero third-party packages and wire-for-wire parity with their Rust and TypeScript counterparts:

- **`SurfacePort.swift`** — All Apple platforms (`Foundation` only). Medium-agnostic 6-message `SurfacePort` v1 protocol, multiplayer baton/ping/palette models, and zero-overhead `InProcessSurfacePort` SwiftUI bridge. Pairs with [`rust/collab-guard`](../rust/collab-guard/README.md) and [`@fourthplaces/surface-port`](../ts/surface-port/README.md).
- **`SurfaceStreamCore.swift`** — macOS (`AppKit`, `CoreGraphics`, `CoreMedia`, `CoreVideo`, `Foundation`, `Network`, `VideoToolbox`). Composable 12-byte binary wire framer (`SurfaceWire`), real-time hardware H.264 encoder (`SurfaceH264Encoder`), and low-latency loopback WebSocket hub (`SurfaceWebSocketHub`). Pairs with [`rust/surface-stream`](../rust/surface-stream/README.md) and [`@fourthplaces/surface-stream`](../ts/surface-stream/README.md).

---

## 1. `SurfacePort.swift`

### The problem

When embedding a collaborative app (a canvas, document editor, or inspector) inside a native SwiftUI host or `WKWebView`, host and child need to coordinate co-edit modes, cursor/engagement handoff (avoiding double cursors), activity headers, Follow Mode, and Focus navigation—without coupling the embedded app to the host when running standalone, and without diverging from the Rust/Web JSON wire format.

`SurfacePort.swift` provides:

- **Exact 6-message `SurfacePort` v1 wire types (`Codable`, `Equatable`, `Sendable`):**
  - App → Host (`SurfaceAppMessage`): `capabilities`, `engagement`, `activity`, `following`.
  - Host → App (`SurfaceHostMessage`): `follow`, `focus`.
  - Strict version validation (`v == 1`); unknown versions or message types throw `DecodingError.dataCorruptedError`.
- **Shared multiplayer models & 8-color editorial palette:** `PrincipalKind`, `SurfaceCoeditCapability`, `BatonHolder`, `NeedsHumanPrompt`, `BatonSnapshot`, `SurfacePing`, and `SurfacePortConstants.paletteColor(forSlot:)` matching Rust and TypeScript identically (including safe modulo wrap on negative slots).
- **Zero-overhead in-process bridge (`InProcessSurfacePort`):** Uses `weak` `hostDelegate` and `clientDelegate` references to avoid retain cycles; calling `sendToHost` / `sendToClient` with a `nil` delegate (standalone mode) is a safe no-op.

### How to use it

Drop `SurfacePort.swift` directly into your Xcode or SwiftPM app target (imports `Foundation` only).

> **Notes for multi-module SwiftPM setups & cross-language parity:**
> - `BatonHolder`, `NeedsHumanPrompt`, `BatonSnapshot`, and `SurfacePing` rely on Swift's synthesized `internal` memberwise initializers (fine when compiled directly into an app target; external modules decode them via `Codable`).
> - `InProcessSurfacePort` is `@unchecked Sendable`; synchronize delegate mutations and dispatch on a single executor (such as `@MainActor`).
> - `SurfaceAppMessage.activity` currently encodes `(summary, targetId, interactiveDriver)`. Inbound JSON containing Rust/TS `selectionData` decodes cleanly (unknown keys are ignored) without preserving `selectionData`.

### Examples (`SurfacePort.swift`)

#### 1. Native SwiftUI in-process host ↔ embedded surface bridge

```swift
import Foundation

@MainActor
final class HostCanvasController: SurfacePortHostDelegate {
    let port = InProcessSurfacePort(surfaceId: "surf_hero_1")

    init() {
        port.hostDelegate = self
    }

    func focusElement(_ targetId: String) {
        port.sendToClient(.focus(targetId: targetId, forPrincipalId: "local"))
    }

    func followCollaborator(_ principalId: String?) {
        port.sendToClient(.follow(targetPrincipalId: principalId))
    }

    nonisolated func surfacePort(surfaceId: String, didReceive message: SurfaceAppMessage) {
        switch message {
        case let .capabilities(coedit, supportsFollow, supportsFocus):
            print("Surface \(surfaceId) coedit=\(coedit.rawValue) follow=\(supportsFollow) focus=\(supportsFocus)")
        case let .engagement(engaged, _):
            print("Hide outer cursor? \(engaged)")
        case let .activity(summary, targetId, interactiveDriver):
            print("Activity: \(summary ?? "") target=\(targetId ?? "") driver=\(interactiveDriver ?? "")")
        case let .following(targetPrincipalId):
            print("Following target: \(targetPrincipalId ?? "none")")
        }
    }
}

@MainActor
final class EmbeddedEditorViewModel: SurfacePortClientDelegate {
    private let port: InProcessSurfacePort? // nil when running standalone

    init(port: InProcessSurfacePort? = nil) {
        self.port = port
        port?.clientDelegate = self
        port?.sendToHost(.capabilities(coedit: .shared, supportsFollow: true, supportsFocus: true))
    }

    func userClickedCanvas(editing summary: String, nodeId: String) {
        port?.sendToHost(.engagement(engaged: true, surfaceId: port?.surfaceId))
        port?.sendToHost(.activity(summary: summary, targetId: nodeId, interactiveDriver: nil))
    }

    nonisolated func surfacePortDidReceiveHostMessage(_ message: SurfaceHostMessage) {
        switch message {
        case let .follow(targetPrincipalId):
            print("Follow viewport of: \(targetPrincipalId ?? "free-roam")")
        case let .focus(targetId, _):
            print("Glide camera to \(targetId)")
        }
    }
}
```

#### 2. Decoding `WKWebView` messages and rendering `BatonSnapshot` / `SurfacePing` colors

```swift
import Foundation

func handleWebScriptMessage(jsonData: Data) throws -> SurfaceAppMessage {
    // Validates `v == 1` and `type` identically to @fourthplaces/surface-port & collab-guard:
    try JSONDecoder().decode(SurfaceAppMessage.self, from: jsonData)
}

func encodeHostMessage(_ message: SurfaceHostMessage) throws -> Data {
    try JSONEncoder().encode(message)
}

func badgeColor(for snapshot: BatonSnapshot) -> String {
    let slot = Int(snapshot.holder?.paletteSlot ?? 0)
    return SurfacePortConstants.paletteColor(forSlot: slot)
}
```

---

## 2. `SurfaceStreamCore.swift`

### The problem

Streaming live macOS windows, displays, or offscreen SwiftUI surfaces into a browser or Tauri WebView over WebSocket requires gluing together `VideoToolbox` low-latency H.264 settings, ISO 14496-15 `avcC` box generation, lossless BGRA→PNG snapshots for instant first paint and idle sharpening, and a TCP-nodelay `NWListener` WebSocket server—without pulling in WebRTC or third-party dependencies.

`SurfaceStreamCore.swift` packages those three macOS primitives cleanly:

- **`SurfaceWire`:** Exact 12-byte little-endian wire packers (`packVideoConfig`, `packLosslessPng`, `packH264Chunk`), `clampEven` for YUV420 safety, `buildAvcC(sps:pps:)`, and `encodePixelBufferPng(_:)` (expects `kCVPixelFormatType_32BGRA`).
- **`SurfaceH264Encoder`:** Real-time Apple `VideoToolbox` H.264 Baseline encoder (`RealTime = true`, `AllowFrameReordering = false`, `MaxFrameDelayCount = 1`, `MaxKeyFrameInterval = fps * 2`). Automatically extracts SPS/PPS on every IDR keyframe, emits `0x01 VideoConfig` whenever config changes (or after `resetConfig()`), and emits `0x03 H264Chunk` packets directly to `onPacket`.
- **`SurfaceWebSocketHub`:** Loopback `NWListener` WebSocket hub with `TCP noDelay = true`, `autoReplyPing = true`, ephemeral port `0` support, automatic `READY port=<N>` stdout handshake, and `sendBinary` / `broadcastBinary` / `sendText` / `broadcastText`.

### How to use it

Two supported ways to consume `SurfaceStreamCore.swift`:

1. **Direct multi-file `swiftc` build (macOS):**
   ```sh
   swiftc -O shared/swift/SurfaceStreamCore.swift your-producer.swift \
     -framework AppKit -framework CoreGraphics -framework CoreMedia \
     -framework CoreVideo -framework Network -framework VideoToolbox \
     -o your-producer
   ```
2. **Embedded via Rust (`surface-stream`):** Rust hosts can write `surface_stream::SWIFT_STREAM_CORE` to disk alongside an entry Swift file and compile it on demand.

> **Concurrency & platform notes:**
> - `SurfaceStreamCore.swift` is **macOS-only** (uses `AppKit`'s `NSBitmapImageRep` for PNG encoding).
> - Serialize calls to `SurfaceH264Encoder`'s `encode(...)`, `resetConfig()`, and `invalidate()` on a dedicated capture/encode queue.
> - `SurfaceWebSocketHub` runs plaintext loopback TCP (`tls: nil`) and forwards incoming `.text` WebSocket frames to `onClientMessage`.

### Examples (`SurfaceStreamCore.swift`)

#### 3. PNG-first + H.264-motion + keyframe-recovery streaming producer

```swift
import CoreMedia
import CoreVideo
import Foundation
import Network

final class WindowStreamProducer {
    private let encodeQueue = DispatchQueue(label: "example.surface.encode")
    private let hub = SurfaceWebSocketHub(queueLabel: "example.surface.ws")
    private var encoder: SurfaceH264Encoder?
    private var lastPixelBuffer: CVPixelBuffer?
    private var forceNextKey = true
    private var pngSeq: UInt32 = 0

    func start(width rawW: Int, height rawH: Int, port: UInt16 = 0) throws {
        let w = SurfaceWire.clampEven(rawW)
        let h = SurfaceWire.clampEven(rawH)

        let enc = try SurfaceH264Encoder(width: Int32(w), height: Int32(h), fps: 60, bitrate: 8_000_000)
        enc.onPacket = { [weak self] packet in
            self?.hub.broadcastBinary(packet)
        }
        encoder = enc

        // New client connected: send instant 1-frame PNG and force fresh VideoConfig + IDR:
        hub.onClientReady = { [weak self] conn in
            guard let self else { return }
            self.encodeQueue.async {
                self.encoder?.resetConfig()
                self.forceNextKey = true
                if let pb = self.lastPixelBuffer, let png = SurfaceWire.encodePixelBufferPng(pb) {
                    self.pngSeq &+= 1
                    let frame = SurfaceWire.packLosslessPng(
                        width: UInt16(CVPixelBufferGetWidth(pb)),
                        height: UInt16(CVPixelBufferGetHeight(pb)),
                        seq: self.pngSeq,
                        png: png
                    )
                    self.hub.sendBinary(frame, to: conn)
                }
            }
        }

        // Handle client recovery & app-defined JSON control messages:
        hub.onClientMessage = { [weak self] data, _ in
            guard
                let self,
                let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                let type = obj["type"] as? String
            else { return }

            if type == "requestKeyframe" {
                self.encodeQueue.async {
                    self.encoder?.resetConfig()
                    self.forceNextKey = true
                }
            }
        }

        // Ephemeral port 0 prints "READY port=<N>" to stdout for parent process discovery:
        try hub.start(port: port, printReadyLine: true)
    }

    func pushCapturedFrame(_ pb: CVPixelBuffer, pts: CMTime, duration: CMTime) {
        encodeQueue.async { [weak self] in
            guard let self, let enc = self.encoder else { return }
            self.lastPixelBuffer = pb
            let key = self.forceNextKey
            self.forceNextKey = false
            enc.encode(pixelBuffer: pb, pts: pts, duration: duration, forceKey: key)
        }
    }

    func emitIdleSettlePng() {
        encodeQueue.async { [weak self] in
            guard let self, let pb = self.lastPixelBuffer,
                  let png = SurfaceWire.encodePixelBufferPng(pb) else { return }
            self.pngSeq &+= 1
            let packet = SurfaceWire.packLosslessPng(
                width: UInt16(CVPixelBufferGetWidth(pb)),
                height: UInt16(CVPixelBufferGetHeight(pb)),
                seq: self.pngSeq,
                png: png
            )
            self.hub.broadcastBinary(packet)
        }
    }

    func stop() {
        encodeQueue.sync {
            encoder?.invalidate()
            encoder = nil
        }
        hub.stop()
    }
}
```

#### 4. Driving `SurfaceH264Encoder` from an offscreen render loop (microsecond timestamps)

When rendering synthetic frames without `CMSampleBuffer` timing metadata, use the microsecond convenience overload:

```swift
import CoreVideo

func encodeOffscreenFrame(encoder: SurfaceH264Encoder, pixelBuffer: CVPixelBuffer, frameIndex: UInt64) {
    let ptsUs = frameIndex * 16_666
    encoder.encode(
        pixelBuffer: pixelBuffer,
        ptsUs: ptsUs,
        forceKey: frameIndex == 0,
        frameDurationUs: 16_666
    )
}
```

## What these files do not do

- **`SurfacePort.swift`** does not depend on `SwiftUI`/`WebKit`, does not wrap messages in a `SurfacePortEnvelope`, and does not perform WebView origin checks.
- **`SurfaceStreamCore.swift`** does not run `ScreenCaptureKit`, inject OS keyboard/mouse events, terminate TLS, or authenticate WebSocket clients—it is designed for local loopback producers paired with a host proxy.
