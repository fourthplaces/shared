# surface-stream

Zero-dependency Rust implementation of the `v1` 12-byte little-endian binary WebSocket framing protocol for streaming live interactive pixel surfaces (H.264 AVCC + lossless PNG), plus compile-time embedding of the macOS Swift producer core (`SWIFT_STREAM_CORE`).

Pairs byte-for-byte with [`@fourthplaces/surface-stream`](../../ts/surface-stream/README.md) (TypeScript) and [`SurfaceStreamCore.swift`](../../swift/README.md) (Swift). See [`docs/SURFACE_STREAM_PROTOCOL.md`](../../docs/SURFACE_STREAM_PROTOCOL.md) for the full wire spec.

## The problem

Streaming interactive UI toolkits, offscreen SwiftUI views, or macOS `ScreenCaptureKit` windows into a browser or Tauri WebView typically forces you to pull in WebRTC (ICE, TURN, SDP, STUN) or encode every frame as base64 JSON—adding hundreds of milliseconds of cold-start latency, CPU bloat, or complex NAT negotiation for what is fundamentally a single WebSocket stream.

`surface-stream` gives you a tiny, zero-dependency binary wire framing layer with `#![forbid(unsafe_code)]`:

- **Fixed 12-byte little-endian header (`HEADER_BYTES = 12`):**
  - `0x01` (`MSG_VIDEO_CONFIG`): `coded_width`, `coded_height`, H.264 `profile`, `compat`, `level` + raw ISO 14496-15 `avcC` box bytes.
  - `0x02` (`MSG_LOSSLESS_PNG`): `pixel_width`, `pixel_height`, `seq` + raw PNG bytes (instant 1-frame first paint and crisp idle-settle sharpening).
  - `0x03` (`MSG_H264_CHUNK`): `flags` (`FLAG_KEYFRAME = 0x01`), `seq`, `timestamp_us` + raw 4-byte-BE length-prefixed AVCC NALUs (native Apple VideoToolbox output).
- **Zero-copy parsing:** `parse_binary_frame(&[u8])` returns `SurfaceBinaryFrame<'_>` borrowing the payload slice directly with zero allocations.
- **YUV420 / encoder safety:** `clamp_even(value, min_val, max_val)` clamps dimensions to even integers before creating hardware encoders; `format_avc_codec(profile, compat, level)` formats standard WebCodecs codec strings (`avc1.PPCCLL`).
- **Single-source Swift embedding:** `SWIFT_STREAM_CORE` embeds `shared/swift/SurfaceStreamCore.swift` via `include_str!` so Rust host daemons can materialize and compile macOS streaming helpers without duplicating Swift code.

## How to use it

### Installation

```toml
[dependencies]
surface-stream = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }
```

Zero external crate dependencies (`std` only) and no feature flags.

### API overview

| Item | Description |
|---|---|
| `HEADER_BYTES` (`12`) | Fixed binary header length in bytes. |
| `MSG_VIDEO_CONFIG` (`0x01`), `MSG_LOSSLESS_PNG` (`0x02`), `MSG_H264_CHUNK` (`0x03`), `FLAG_KEYFRAME` (`0x01`) | Wire message type and flag constants. |
| `pack_video_config(w, h, profile, compat, level, avc_c) -> Vec<u8>` | Packs a `0x01` `VideoConfig` binary frame. |
| `pack_lossless_png(w, h, seq, png) -> Vec<u8>` | Packs a `0x02` `LosslessPng` binary frame. |
| `pack_h264_chunk(is_key, seq, timestamp_us, avcc) -> Vec<u8>` | Packs a `0x03` `H264Chunk` binary frame. |
| `parse_binary_frame(&[u8]) -> Result<SurfaceBinaryFrame<'_>, FrameDecodeError>` | Zero-copy parser; returns `TruncatedHeader` or `UnknownMessageType` on invalid input. |
| `clamp_even(value, min_val, max_val) -> u32` | Clamps to `[min_val, max_val]` and rounds down to an even integer. |
| `format_avc_codec(profile, compat, level) -> String` | Formats `"avc1.PPCCLL"` (e.g., `"avc1.42002a"`). |
| `SWIFT_STREAM_CORE: &str` | Embedded source of `shared/swift/SurfaceStreamCore.swift`. |

## Examples

### 1. Packing PNG-first + H.264 stream frames from a Rust producer

```rust
use surface_stream::{
    clamp_even, pack_h264_chunk, pack_lossless_png, pack_video_config,
};

let width = clamp_even(1281, 64, 4096) as u16; // 1280
let height = clamp_even(721, 64, 4096) as u16; // 720

// 1. Instant 1-frame first paint on client connect:
let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G']; // real PNG payload
let first_paint = pack_lossless_png(width, height, 1, png_bytes);

// 2. Emit H.264 VideoConfig (avcC) immediately before the first IDR keyframe:
let avc_c: &[u8] = &[0x01, 0x42, 0x00, 0x2a, 0xff];
let config_frame = pack_video_config(width, height, 0x42, 0x00, 0x2a, avc_c);

// 3. Emit AVCC H.264 keyframe + subsequent deltas:
let idr_frame = pack_h264_chunk(true, 2, 0, &[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);
let delta_frame = pack_h264_chunk(false, 3, 16_666, &[0x00, 0x00, 0x00, 0x02, 0x41, 0x9a]);

assert!(first_paint.len() > 12 && config_frame.len() > 12 && idr_frame.len() > 12 && delta_frame.len() > 12);
```

### 2. Zero-copy Rust WebSocket relay caching `VideoConfig` and latest `LosslessPng`

A proxy/relay can inspect incoming binary frames without copying payloads, caching `VideoConfig` or `LosslessPng` so late-joining viewers paint immediately:

```rust
use surface_stream::{format_avc_codec, parse_binary_frame, SurfaceBinaryFrame};

#[derive(Default)]
struct RelayCache {
    last_config: Option<Vec<u8>>,
    last_png: Option<Vec<u8>>,
    codec_string: Option<String>,
}

impl RelayCache {
    fn observe_binary(&mut self, raw: &[u8]) -> Result<(), surface_stream::FrameDecodeError> {
        match parse_binary_frame(raw)? {
            SurfaceBinaryFrame::VideoConfig { profile, compat, level, .. } => {
                self.codec_string = Some(format_avc_codec(profile, compat, level));
                self.last_config = Some(raw.to_vec());
            }
            SurfaceBinaryFrame::LosslessPng { .. } => {
                self.last_png = Some(raw.to_vec());
            }
            SurfaceBinaryFrame::H264Chunk { is_key, seq, .. } => {
                let _ = (is_key, seq); // forward directly without allocating
            }
        }
        Ok(())
    }
}
```

### 3. Handling decode errors cleanly

```rust
use surface_stream::{parse_binary_frame, FrameDecodeError};

assert_eq!(
    parse_binary_frame(&[0x01, 0x00]),
    Err(FrameDecodeError::TruncatedHeader { actual_len: 2 })
);

let mut bad = [0u8; 12];
bad[0] = 0x99;
assert_eq!(
    parse_binary_frame(&bad),
    Err(FrameDecodeError::UnknownMessageType { msg_type: 0x99 })
);
```

### 4. Materializing and compiling a macOS Swift producer from Rust

```rust,no_run
use std::path::Path;
use std::process::Command;

fn compile_macos_producer(dir: &Path, entry_swift: &Path, out_bin: &Path) -> std::io::Result<()> {
    let core_path = dir.join("SurfaceStreamCore.swift");
    std::fs::write(&core_path, surface_stream::SWIFT_STREAM_CORE)?;

    let status = Command::new("swiftc")
        .args(["-O", "-o"])
        .arg(out_bin)
        .arg(&core_path)
        .arg(entry_swift)
        .status()?;
    assert!(status.success());
    Ok(())
}
```

## What it does not do

- **No WebSocket server/client I/O:** Bring your own `tokio-tungstenite`, `axum::extract::ws`, or proxy.
- **No H.264/PNG encoding or decoding in Rust:** Hardware encoding lives in [`SurfaceStreamCore.swift`](../../swift/README.md); browser decoding lives in [`@fourthplaces/surface-stream/browser`](../../ts/surface-stream/README.md).
- **No JSON control-channel parser:** Text frames (such as `{"type":"requestKeyframe"}` or app-defined pointer/key events) are handled above this codec.
