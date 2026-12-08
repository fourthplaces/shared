// Browser WebCodecs + lossless PNG `<canvas>` decoder and optional WebSocket helper.
//
// Sans-I/O by default: `SurfaceCanvasDecoder` has zero WebSocket ownership so hosts
// with custom auth, reconnect, or HTTP diagnostic preflight can feed binary frames
// directly via `.push(arrayBuffer)`.

import { parseBinaryFrame } from "./index.ts";

export interface SurfaceCanvasPaintEvent {
  readonly kind: "h264" | "png";
  readonly width: number;
  readonly height: number;
  readonly firstFrame: boolean;
  readonly decodeMs: number;
}

export interface SurfaceCanvasDecoderStats {
  readonly h264Frames: number;
  readonly pngFrames: number;
  readonly lastDecodeMs: number;
  readonly codec: string | null;
  readonly width: number;
  readonly height: number;
  readonly h264Supported: boolean;
}

export interface SurfaceCanvasDecoderOptions {
  /** Called when the WebCodecs decoder hits an error and needs a fresh IDR keyframe. */
  readonly onKeyframeRequest?: () => void;
  /** Called immediately after a frame is painted to the canvas. */
  readonly onPaint?: (event: SurfaceCanvasPaintEvent) => void;
  /** Called when a `0x01` VideoConfig header announces codec/dimensions. */
  readonly onVideoConfig?: (info: {
    readonly codec: string;
    readonly codedWidth: number;
    readonly codedHeight: number;
  }) => void;
}

interface PaintTargetCanvas {
  width: number;
  height: number;
  getContext(contextId: "2d"): CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D | null;
}

/**
 * Stateful WebCodecs + lossless PNG canvas painter.
 *
 * Key invariants preserved across all consumers:
 * 1. Configures `VideoDecoder` **synchronously** on `0x01` (never `await` before IDR).
 * 2. Drops `0x03` delta chunks until an IDR keyframe arrives after configure/error.
 * 3. Decodes `0x02` PNG frames via `createImageBitmap` (with `Image` fallback) and
 *    drops stale async decodes after `.reset()` or `.dispose()`.
 */
export class SurfaceCanvasDecoder {
  private readonly canvas: PaintTargetCanvas;
  private readonly ctx: CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D | null;
  private readonly options: SurfaceCanvasDecoderOptions;

  private decoder: VideoDecoder | null = null;
  private awaitingKey = true;
  private h264Supported = typeof VideoDecoder !== "undefined";
  private disposed = false;
  private generation = 0;
  private hasPainted = false;

  private h264Frames = 0;
  private pngFrames = 0;
  private lastDecodeMs = 0;
  private lastCodec: string | null = null;
  private lastWidth = 0;
  private lastHeight = 0;

  constructor(canvas: PaintTargetCanvas, options: SurfaceCanvasDecoderOptions = {}) {
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d");
    this.options = options;
  }

  /** Feed a raw binary WebSocket payload (`ArrayBuffer` or `Uint8Array`). */
  push(input: ArrayBuffer | Uint8Array): boolean {
    if (this.disposed || !this.ctx) return false;
    const frame = parseBinaryFrame(input);
    if (!frame) return false;

    if (frame.kind === "videoConfig") {
      this.lastCodec = frame.codec;
      this.lastWidth = frame.codedWidth;
      this.lastHeight = frame.codedHeight;
      this.options.onVideoConfig?.({
        codec: frame.codec,
        codedWidth: frame.codedWidth,
        codedHeight: frame.codedHeight,
      });
      if (!this.h264Supported) return true;

      this.closeDecoder();
      const gen = this.generation;
      try {
        const decoder = new VideoDecoder({
          output: (videoFrame) => {
            if (this.disposed || gen !== this.generation || !this.ctx) {
              videoFrame.close();
              return;
            }
            const t0 = performance.now();
            const w = videoFrame.displayWidth;
            const h = videoFrame.displayHeight;
            if (this.canvas.width !== w || this.canvas.height !== h) {
              this.canvas.width = w;
              this.canvas.height = h;
            }
            this.ctx.drawImage(videoFrame, 0, 0, this.canvas.width, this.canvas.height);
            videoFrame.close();
            this.lastDecodeMs = performance.now() - t0;
            this.h264Frames += 1;
            this.lastWidth = w;
            this.lastHeight = h;
            const firstFrame = !this.hasPainted;
            this.hasPainted = true;
            this.options.onPaint?.({
              kind: "h264",
              width: w,
              height: h,
              firstFrame,
              decodeMs: this.lastDecodeMs,
            });
          },
          error: () => {
            if (this.disposed || gen !== this.generation) return;
            this.awaitingKey = true;
            this.options.onKeyframeRequest?.();
          },
        });
        decoder.configure({
          codec: frame.codec,
          codedWidth: frame.codedWidth,
          codedHeight: frame.codedHeight,
          description: frame.avcC,
          optimizeForLatency: true,
          hardwareAcceleration: "prefer-hardware",
        });
        this.decoder = decoder;
        this.awaitingKey = true;
      } catch {
        this.h264Supported = false;
        this.decoder = null;
      }
      return true;
    }

    if (frame.kind === "h264Chunk") {
      if (!this.decoder || this.decoder.state !== "configured") return false;
      if (this.awaitingKey && !frame.isKey) return false;
      this.awaitingKey = false;
      try {
        this.decoder.decode(
          new EncodedVideoChunk({
            type: frame.isKey ? "key" : "delta",
            timestamp: frame.timestampUs,
            data: frame.avcc,
          }),
        );
        return true;
      } catch {
        this.awaitingKey = true;
        this.options.onKeyframeRequest?.();
        return false;
      }
    }

    // frame.kind === "losslessPng"
    const gen = this.generation;
    const pw = frame.pixelWidth;
    const ph = frame.pixelHeight;
    const pngBytes = new Uint8Array(frame.png.byteLength);
    pngBytes.set(frame.png);
    const blob = new Blob([pngBytes], { type: "image/png" });
    const paintBitmap = (source: ImageBitmap | HTMLImageElement, closeAfter: boolean) => {
      if (this.disposed || gen !== this.generation || !this.ctx) {
        if (closeAfter && "close" in source) source.close();
        return;
      }
      const t0 = performance.now();
      if (this.canvas.width !== pw || this.canvas.height !== ph) {
        this.canvas.width = pw;
        this.canvas.height = ph;
      }
      this.ctx.drawImage(source, 0, 0, this.canvas.width, this.canvas.height);
      if (closeAfter && "close" in source) source.close();
      this.lastDecodeMs = performance.now() - t0;
      this.pngFrames += 1;
      this.lastWidth = pw;
      this.lastHeight = ph;
      const firstFrame = !this.hasPainted;
      this.hasPainted = true;
      this.options.onPaint?.({
        kind: "png",
        width: pw,
        height: ph,
        firstFrame,
        decodeMs: this.lastDecodeMs,
      });
    };

    if (typeof createImageBitmap === "function") {
      void createImageBitmap(blob)
        .then((bmp) => paintBitmap(bmp, true))
        .catch(() => {
          /* ignore transient decode failure */
        });
    } else if (typeof Image !== "undefined" && typeof URL !== "undefined") {
      const url = URL.createObjectURL(blob);
      const img = new Image();
      img.onload = () => {
        paintBitmap(img, false);
        URL.revokeObjectURL(url);
      };
      img.onerror = () => URL.revokeObjectURL(url);
      img.src = url;
    }
    return true;
  }

  /** Reset decoder state for a stream reconnect without clearing the last painted canvas pixels. */
  reset(): void {
    this.generation += 1;
    this.awaitingKey = true;
    this.hasPainted = false;
    this.closeDecoder();
  }

  stats(): SurfaceCanvasDecoderStats {
    return {
      h264Frames: this.h264Frames,
      pngFrames: this.pngFrames,
      lastDecodeMs: this.lastDecodeMs,
      codec: this.lastCodec,
      width: this.lastWidth,
      height: this.lastHeight,
      h264Supported: this.h264Supported,
    };
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.generation += 1;
    this.closeDecoder();
  }

  private closeDecoder(): void {
    if (!this.decoder) return;
    try {
      this.decoder.close();
    } catch {
      /* ignore */
    }
    this.decoder = null;
  }
}

/** Resolve an HTTP(S) or relative path into an absolute `ws://` / `wss://` URL. */
export function toWebSocketUrl(raw: string, baseHref?: string): string {
  if (/^wss?:\/\//i.test(raw)) return raw;
  if (/^https?:\/\//i.test(raw)) return raw.replace(/^http/i, "ws");
  const base =
    baseHref ??
    (typeof window !== "undefined" && window.location ? window.location.href : undefined);
  if (base) {
    const resolved = new URL(raw, base);
    resolved.protocol = resolved.protocol === "https:" ? "wss:" : "ws:";
    return resolved.toString();
  }
  return raw;
}

export interface ConnectSurfaceStreamOptions extends SurfaceCanvasDecoderOptions {
  readonly onOpen?: () => void;
  readonly onClose?: () => void;
  readonly onJson?: (message: Record<string, unknown>) => void;
  readonly reconnectDelayMs?: number | null;
}

export interface SurfaceStreamConnection {
  readonly decoder: SurfaceCanvasDecoder;
  sendJson(message: Record<string, unknown>): boolean;
  close(): void;
}

/** Optional batteries-included WebSocket wrapper around `SurfaceCanvasDecoder`. */
export function connectSurfaceStream(
  url: string,
  canvas: PaintTargetCanvas,
  options: ConnectSurfaceStreamOptions = {},
): SurfaceStreamConnection {
  let ws: WebSocket | null = null;
  let closed = false;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  const sendJson = (message: Record<string, unknown>): boolean => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    try {
      ws.send(JSON.stringify(message));
      return true;
    } catch {
      return false;
    }
  };

  const decoder = new SurfaceCanvasDecoder(canvas, {
    ...options,
    onKeyframeRequest: () => {
      sendJson({ type: "requestKeyframe" });
      options.onKeyframeRequest?.();
    },
  });

  const open = () => {
    if (closed) return;
    const sock = new WebSocket(toWebSocketUrl(url));
    sock.binaryType = "arraybuffer";
    ws = sock;
    sock.onopen = () => {
      if (closed || ws !== sock) return;
      options.onOpen?.();
    };
    sock.onmessage = (ev) => {
      if (closed || ws !== sock) return;
      if (typeof ev.data === "string") {
        try {
          const parsed = JSON.parse(ev.data) as Record<string, unknown>;
          options.onJson?.(parsed);
        } catch {
          /* ignore malformed JSON */
        }
      } else if (ev.data instanceof ArrayBuffer) {
        decoder.push(ev.data);
      }
    };
    sock.onclose = () => {
      if (ws === sock) ws = null;
      if (closed) return;
      decoder.reset();
      options.onClose?.();
      if (typeof options.reconnectDelayMs === "number" && options.reconnectDelayMs > 0) {
        reconnectTimer = setTimeout(open, options.reconnectDelayMs);
      }
    };
  };

  open();

  return {
    decoder,
    sendJson,
    close: () => {
      closed = true;
      if (reconnectTimer !== null) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      if (ws) {
        try {
          ws.onopen = null;
          ws.onmessage = null;
          ws.onclose = null;
          ws.close();
        } catch {
          /* ignore */
        }
        ws = null;
      }
      decoder.dispose();
    },
  };
}
