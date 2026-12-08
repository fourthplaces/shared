//! Domain-free 12-byte binary WebSocket framing for live interactive pixel
//! surfaces, plus the canonical embedded macOS `SurfaceStreamCore.swift`
//! (`SurfaceWire` + `SurfaceH264Encoder` + `SurfaceWebSocketHub`).
//!
//! Wire format (`v1`):
//! - `0x01` `VideoConfig` (`codedWidth`, `codedHeight`, `profile`, `compat`, `level`, `avcC`)
//! - `0x02` `LosslessPng` (`pixelWidth`, `pixelHeight`, `seq`, raw PNG bytes)
//! - `0x03` `H264Chunk`   (`isKeyframe` flag, `seq`, `timestampUs`, raw AVCC NALUs)

/// Fixed binary header size in bytes.
pub const HEADER_BYTES: usize = 12;

/// Binary frame message type: H.264 `avcC` decoder configuration.
pub const MSG_VIDEO_CONFIG: u8 = 0x01;

/// Binary frame message type: lossless PNG frame (first-paint / idle-settle / PNG-only).
pub const MSG_LOSSLESS_PNG: u8 = 0x02;

/// Binary frame message type: H.264 AVCC access unit (key or delta frame).
pub const MSG_H264_CHUNK: u8 = 0x03;

/// Flag bit in byte 1 of `MSG_H264_CHUNK` indicating an IDR keyframe.
pub const FLAG_KEYFRAME: u8 = 0x01;

/// Canonical single-file Swift core (`SurfaceWire`, `SurfaceH264Encoder`,
/// `SurfaceWebSocketHub`) for macOS producers compiled via `swiftc`.
pub const SWIFT_STREAM_CORE: &str = include_str!("../../../swift/SurfaceStreamCore.swift");

/// Decoded binary frame header + borrowed payload slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceBinaryFrame<'a> {
    VideoConfig {
        coded_width: u16,
        coded_height: u16,
        profile: u8,
        compat: u8,
        level: u8,
        avc_c: &'a [u8],
    },
    LosslessPng {
        pixel_width: u16,
        pixel_height: u16,
        seq: u32,
        png: &'a [u8],
    },
    H264Chunk {
        is_key: bool,
        seq: u32,
        timestamp_us: u32,
        avcc: &'a [u8],
    },
}

/// Wire framing decode errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDecodeError {
    /// Input buffer was shorter than [`HEADER_BYTES`] (`12`).
    TruncatedHeader { actual_len: usize },
    /// Byte 0 did not match a known frame type (`0x01`, `0x02`, `0x03`).
    UnknownMessageType { msg_type: u8 },
}

impl std::fmt::Display for FrameDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TruncatedHeader { actual_len } => {
                write!(f, "surface stream frame too short: {actual_len} < {HEADER_BYTES}")
            }
            Self::UnknownMessageType { msg_type } => {
                write!(f, "unknown surface stream message type: 0x{msg_type:02x}")
            }
        }
    }
}

impl std::error::Error for FrameDecodeError {}

/// Clamp a pixel dimension to an even integer within `[min_val, max_val]` for
/// YUV420 / hardware video encoder compatibility.
#[must_use]
pub fn clamp_even(value: u32, min_val: u32, max_val: u32) -> u32 {
    let clamped = value.clamp(min_val, max_val);
    clamped - (clamped % 2)
}

/// Format an H.264 `avc1.PPCCLL` WebCodecs codec string from SPS profile/compat/level bytes.
#[must_use]
pub fn format_avc_codec(profile: u8, compat: u8, level: u8) -> String {
    format!("avc1.{profile:02x}{compat:02x}{level:02x}")
}

/// Pack a `0x01` `VideoConfig` binary frame.
#[must_use]
pub fn pack_video_config(
    coded_width: u16,
    coded_height: u16,
    profile: u8,
    compat: u8,
    level: u8,
    avc_c: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + avc_c.len());
    out.push(MSG_VIDEO_CONFIG);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&coded_width.to_le_bytes());
    out.extend_from_slice(&coded_height.to_le_bytes());
    out.push(profile);
    out.push(compat);
    out.push(level);
    out.push(0);
    out.extend_from_slice(avc_c);
    out
}

/// Pack a `0x02` `LosslessPng` binary frame.
#[must_use]
pub fn pack_lossless_png(pixel_width: u16, pixel_height: u16, seq: u32, png: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + png.len());
    out.push(MSG_LOSSLESS_PNG);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&pixel_width.to_le_bytes());
    out.extend_from_slice(&pixel_height.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(png);
    out
}

/// Pack a `0x03` `H264Chunk` binary frame.
#[must_use]
pub fn pack_h264_chunk(is_key: bool, seq: u32, timestamp_us: u32, avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + avcc.len());
    out.push(MSG_H264_CHUNK);
    out.push(if is_key { FLAG_KEYFRAME } else { 0 });
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&timestamp_us.to_le_bytes());
    out.extend_from_slice(avcc);
    out
}

/// Decode a binary frame without copying its payload.
pub fn parse_binary_frame(bytes: &[u8]) -> Result<SurfaceBinaryFrame<'_>, FrameDecodeError> {
    let Some((header, payload)) = bytes.split_first_chunk::<HEADER_BYTES>() else {
        return Err(FrameDecodeError::TruncatedHeader {
            actual_len: bytes.len(),
        });
    };

    let msg_type = header[0];
    match msg_type {
        MSG_VIDEO_CONFIG => Ok(SurfaceBinaryFrame::VideoConfig {
            coded_width: u16::from_le_bytes([header[4], header[5]]),
            coded_height: u16::from_le_bytes([header[6], header[7]]),
            profile: header[8],
            compat: header[9],
            level: header[10],
            avc_c: payload,
        }),
        MSG_LOSSLESS_PNG => Ok(SurfaceBinaryFrame::LosslessPng {
            pixel_width: u16::from_le_bytes([header[4], header[5]]),
            pixel_height: u16::from_le_bytes([header[6], header[7]]),
            seq: u32::from_le_bytes([header[8], header[9], header[10], header[11]]),
            png: payload,
        }),
        MSG_H264_CHUNK => Ok(SurfaceBinaryFrame::H264Chunk {
            is_key: (header[1] & FLAG_KEYFRAME) != 0,
            seq: u32::from_le_bytes([header[4], header[5], header[6], header[7]]),
            timestamp_us: u32::from_le_bytes([header[8], header[9], header[10], header[11]]),
            avcc: payload,
        }),
        other => Err(FrameDecodeError::UnknownMessageType { msg_type: other }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_video_config_roundtrip() {
        let avc_c = [0x01, 0x42, 0x00, 0x2a, 0xff, 0xe1];
        let packed = pack_video_config(786, 1704, 0x42, 0x00, 0x2a, &avc_c);
        assert_eq!(
            packed,
            vec![
                0x01, 0x00, 0x00, 0x00, 0x12, 0x03, 0xa8, 0x06, 0x42, 0x00, 0x2a, 0x00,
                0x01, 0x42, 0x00, 0x2a, 0xff, 0xe1,
            ]
        );
        assert_eq!(format_avc_codec(0x42, 0x00, 0x2a), "avc1.42002a");
        assert_eq!(
            parse_binary_frame(&packed),
            Ok(SurfaceBinaryFrame::VideoConfig {
                coded_width: 786,
                coded_height: 1704,
                profile: 0x42,
                compat: 0x00,
                level: 0x2a,
                avc_c: &avc_c,
            })
        );
    }

    #[test]
    fn golden_lossless_png_roundtrip() {
        let png = [0x89, 0x50, 0x4e, 0x47];
        let packed = pack_lossless_png(1680, 1050, 42, &png);
        assert_eq!(
            packed,
            vec![
                0x02, 0x00, 0x00, 0x00, 0x90, 0x06, 0x1a, 0x04, 0x2a, 0x00, 0x00, 0x00,
                0x89, 0x50, 0x4e, 0x47,
            ]
        );
        assert_eq!(
            parse_binary_frame(&packed),
            Ok(SurfaceBinaryFrame::LosslessPng {
                pixel_width: 1680,
                pixel_height: 1050,
                seq: 42,
                png: &png,
            })
        );
    }

    #[test]
    fn golden_h264_chunk_roundtrip() {
        let avcc = [0x00, 0x00, 0x00, 0x02, 0x65, 0x88];
        let packed = pack_h264_chunk(true, 7, 16_666, &avcc);
        assert_eq!(
            packed,
            vec![
                0x03, 0x01, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x1a, 0x41, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x02, 0x65, 0x88,
            ]
        );
        assert_eq!(
            parse_binary_frame(&packed),
            Ok(SurfaceBinaryFrame::H264Chunk {
                is_key: true,
                seq: 7,
                timestamp_us: 16_666,
                avcc: &avcc,
            })
        );
    }

    #[test]
    fn rejects_short_and_unknown_frames() {
        assert_eq!(
            parse_binary_frame(&[0x01, 0x00]),
            Err(FrameDecodeError::TruncatedHeader { actual_len: 2 })
        );
        assert_eq!(
            parse_binary_frame(&[0x7f; 12]),
            Err(FrameDecodeError::UnknownMessageType { msg_type: 0x7f })
        );
    }

    #[test]
    fn clamps_even_dimensions_and_embeds_swift_core() {
        assert_eq!(clamp_even(393, 64, 4096), 392);
        assert_eq!(clamp_even(10, 64, 4096), 64);
        assert_eq!(clamp_even(5001, 64, 4096), 4096);
        assert!(SWIFT_STREAM_CORE.contains("public enum SurfaceWire"));
        assert!(SWIFT_STREAM_CORE.contains("public final class SurfaceH264Encoder"));
        assert!(SWIFT_STREAM_CORE.contains("public final class SurfaceWebSocketHub"));
    }
}
