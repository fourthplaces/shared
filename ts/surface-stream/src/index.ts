// Domain-free 12-byte binary WebSocket surface stream wire codec (Browser & Node).
//
// Wire format (v1):
//   0x01 VideoConfig (`avcC` box -> synchronous WebCodecs VideoDecoder.configure)
//   0x02 LosslessPng (instant first paint, idle-settle sharpness, or PNG-only runners)
//   0x03 H264Chunk   (AVCC length-prefixed NALUs)

export const SURFACE_STREAM_HEADER_BYTES = 12 as const;
export const FRAME_VIDEO_CONFIG = 0x01 as const;
export const FRAME_LOSSLESS_PNG = 0x02 as const;
export const FRAME_H264_CHUNK = 0x03 as const;
export const FLAG_KEYFRAME = 0x01 as const;

export interface VideoConfigFrame {
  readonly kind: "videoConfig";
  readonly codedWidth: number;
  readonly codedHeight: number;
  readonly profile: number;
  readonly compat: number;
  readonly level: number;
  readonly codec: string;
  readonly avcC: Uint8Array;
}

export interface LosslessPngFrame {
  readonly kind: "losslessPng";
  readonly pixelWidth: number;
  readonly pixelHeight: number;
  readonly seq: number;
  readonly png: Uint8Array;
}

export interface H264ChunkFrame {
  readonly kind: "h264Chunk";
  readonly isKey: boolean;
  readonly seq: number;
  readonly timestampUs: number;
  readonly avcc: Uint8Array;
}

export type SurfaceBinaryFrame =
  | VideoConfigFrame
  | LosslessPngFrame
  | H264ChunkFrame;

export type SurfacePointerAction = "down" | "drag" | "move" | "up" | "click";

export interface SurfacePointerMessage {
  readonly type: "pointer";
  readonly action: SurfacePointerAction;
  readonly x: number;
  readonly y: number;
}

export interface SurfaceWheelMessage {
  readonly type: "wheel";
  readonly x: number;
  readonly y: number;
  readonly deltaX: number;
  readonly deltaY: number;
}

export type SurfaceKeyAction =
  | "text"
  | "backspace"
  | "enter"
  | "escape"
  | "releaseModifiers";

export interface SurfaceKeyMessage {
  readonly type: "key";
  readonly action: SurfaceKeyAction;
  readonly text?: string;
}

export interface SurfaceRequestKeyframeMessage {
  readonly type: "requestKeyframe";
}

export type SurfaceControlMessage =
  | SurfacePointerMessage
  | SurfaceWheelMessage
  | SurfaceKeyMessage
  | SurfaceRequestKeyframeMessage;

function hex2(n: number): string {
  return (n & 0xff).toString(16).padStart(2, "0");
}

/** Format an H.264 `avc1.PPCCLL` WebCodecs codec string from SPS bytes. */
export function formatAvcCodec(profile: number, compat: number, level: number): string {
  return `avc1.${hex2(profile)}${hex2(compat)}${hex2(level)}`;
}

/** Clamp a pixel dimension to an even integer within `[minVal, maxVal]`. */
export function clampEven(value: number, minVal = 64, maxVal = 4096): number {
  const clamped = Math.max(minVal, Math.min(maxVal, Math.round(value)));
  return clamped - (clamped % 2);
}

/** Normalize an `ArrayBuffer` or `Uint8Array` view into a `DataView` + byte slice helper. */
function toBytes(input: ArrayBuffer | Uint8Array): Uint8Array {
  return input instanceof Uint8Array ? input : new Uint8Array(input);
}

/** Zero-copy parser for a 12-byte-prefixed binary surface stream frame. */
export function parseBinaryFrame(input: ArrayBuffer | Uint8Array): SurfaceBinaryFrame | null {
  const bytes = toBytes(input);
  if (bytes.byteLength < SURFACE_STREAM_HEADER_BYTES) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const msgType = view.getUint8(0);
  const payload = bytes.subarray(SURFACE_STREAM_HEADER_BYTES);

  if (msgType === FRAME_VIDEO_CONFIG) {
    const codedWidth = view.getUint16(4, true);
    const codedHeight = view.getUint16(6, true);
    const profile = view.getUint8(8);
    const compat = view.getUint8(9);
    const level = view.getUint8(10);
    return {
      kind: "videoConfig",
      codedWidth,
      codedHeight,
      profile,
      compat,
      level,
      codec: formatAvcCodec(profile, compat, level),
      avcC: payload,
    };
  }

  if (msgType === FRAME_LOSSLESS_PNG) {
    return {
      kind: "losslessPng",
      pixelWidth: view.getUint16(4, true),
      pixelHeight: view.getUint16(6, true),
      seq: view.getUint32(8, true),
      png: payload,
    };
  }

  if (msgType === FRAME_H264_CHUNK) {
    return {
      kind: "h264Chunk",
      isKey: (view.getUint8(1) & FLAG_KEYFRAME) !== 0,
      seq: view.getUint32(4, true),
      timestampUs: view.getUint32(8, true),
      avcc: payload,
    };
  }

  return null;
}

/** Pack a `0x01` `VideoConfig` binary frame. */
export function packVideoConfig(
  codedWidth: number,
  codedHeight: number,
  profile: number,
  compat: number,
  level: number,
  avcC: Uint8Array,
): Uint8Array {
  const out = new Uint8Array(SURFACE_STREAM_HEADER_BYTES + avcC.byteLength);
  const view = new DataView(out.buffer);
  view.setUint8(0, FRAME_VIDEO_CONFIG);
  view.setUint16(4, codedWidth, true);
  view.setUint16(6, codedHeight, true);
  view.setUint8(8, profile);
  view.setUint8(9, compat);
  view.setUint8(10, level);
  out.set(avcC, SURFACE_STREAM_HEADER_BYTES);
  return out;
}

/** Pack a `0x02` `LosslessPng` binary frame. */
export function packLosslessPng(
  pixelWidth: number,
  pixelHeight: number,
  seq: number,
  png: Uint8Array,
): Uint8Array {
  const out = new Uint8Array(SURFACE_STREAM_HEADER_BYTES + png.byteLength);
  const view = new DataView(out.buffer);
  view.setUint8(0, FRAME_LOSSLESS_PNG);
  view.setUint16(4, pixelWidth, true);
  view.setUint16(6, pixelHeight, true);
  view.setUint32(8, seq >>> 0, true);
  out.set(png, SURFACE_STREAM_HEADER_BYTES);
  return out;
}

/** Pack a `0x03` `H264Chunk` binary frame. */
export function packH264Chunk(
  isKey: boolean,
  seq: number,
  timestampUs: number,
  avcc: Uint8Array,
): Uint8Array {
  const out = new Uint8Array(SURFACE_STREAM_HEADER_BYTES + avcc.byteLength);
  const view = new DataView(out.buffer);
  view.setUint8(0, FRAME_H264_CHUNK);
  view.setUint8(1, isKey ? FLAG_KEYFRAME : 0);
  view.setUint32(4, seq >>> 0, true);
  view.setUint32(8, timestampUs >>> 0, true);
  out.set(avcc, SURFACE_STREAM_HEADER_BYTES);
  return out;
}
