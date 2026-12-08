# Surface Stream Wire Protocol (`v1`)

A minimal, domain-free binary + JSON WebSocket protocol for streaming live interactive pixel surfaces (offscreen UI toolkits, macOS `ScreenCaptureKit` windows/displays, Linux/Android runners) into browsers and WebViews with **zero WebRTC / ICE / TURN / SDP** overhead.

---

## 1. Binary Wire Framing (Producer → Consumer)

Every binary WebSocket message carries a **12-byte little-endian header** followed by raw payload bytes:

| `msgType` (byte `0`) | Name | Header bytes `1..11` | Payload |
|---|---|---|---|
| `0x01` | `VideoConfig` | `1..3`: reserved (`0`) · `4..5`: `codedWidth` (`u16 LE`) · `6..7`: `codedHeight` (`u16 LE`) · `8..10`: H.264 `profile`, `compat`, `level` (`u8 × 3`) · `11`: reserved (`0`) | Raw ISO 14496-15 **`avcC`** box bytes (`VideoDecoderConfig.description`, codec string `avc1.PPCCLL`). |
| `0x02` | `LosslessPng` | `1..3`: reserved (`0`) · `4..5`: `pixelWidth` (`u16 LE`) · `6..7`: `pixelHeight` (`u16 LE`) · `8..11`: `seq` (`u32 LE`) | Raw PNG bytes for instant 1-frame first paint, idle-settle sharpness, or PNG-only producers. |
| `0x03` | `H264Chunk` | `1`: flags (`bit 0 = isKeyframe`) · `2..3`: reserved (`0`) · `4..7`: `seq` (`u32 LE`) · `8..11`: `timestampUs` (`u32 LE`) | Raw **AVCC** length-prefixed NALUs (4-byte big-endian length prefix per NALU — native Apple `VideoToolbox` `CMBlockBuffer` output). |

### Production Codec Rules
1. **Even-dimension clamping (`clampEven`):** Clamp pixel dimensions to even integers before creating YUV420 / `VTCompressionSession` encoders.
2. **PNG-first + H.264-motion + PNG-settle:** Emit `0x02` PNG on initial connect/resize (eliminating hardware cold-start lag), stream `0x03` H.264 Baseline (`avc1.42002a`, `RealTime = true`, `AllowFrameReordering = false`) during motion, and emit one `0x02` lossless PNG when idle.
3. **Synchronous `VideoDecoder.configure()`:** Configure `VideoDecoder` synchronously on `0x01` inside `onmessage` — never `await` before the immediately following `0x03` IDR keyframe.
4. **Keyframe gating:** Drop delta (`isKeyframe == false`) chunks until the first IDR keyframe after configure or decoder error (`{ "type": "requestKeyframe" }`).

---

## 2. Text Control Channel (Bidirectional JSON)

Text WebSocket frames carry domain-defined JSON control envelopes (`{ "type": "<kind>", ... }`).

The only protocol-reserved client → producer recovery message is:

```json
{ "type": "requestKeyframe" }
```

All other control messages (e.g. pointer/wheel/key input, target selection, quality tiers, layout rects, viewport resize) are defined by the consuming application above this transport.

---

## 3. Loopback Readiness Handshake

Standalone producer processes bound to an ephemeral loopback port (`127.0.0.1:<port>`) emit a single flushed stdout line once their WebSocket listener is ready:

```text
READY port=<N>
```

---

## 4. Packages in `fourthplaces/shared`

- `rust/surface-stream` (`surface-stream`) — zero-dependency Rust wire packer/parser + embedded `SWIFT_STREAM_CORE`.
- `swift/SurfaceStreamCore.swift` — composable macOS primitives: `SurfaceWire`, `SurfaceH264Encoder`, and `SurfaceWebSocketHub`.
- `ts/surface-stream` (`@fourthplaces/surface-stream`) — zero-dependency TypeScript wire codec (`.`) and WebCodecs + PNG `<canvas>` decoder (`./browser`).
