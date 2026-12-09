# `@fourthplaces/surface-stream`

Zero-dependency TypeScript 12-byte little-endian binary WebSocket wire codec (`.`) and WebCodecs H.264 + lossless PNG `<canvas>` decoder with optional WebSocket connection wrapper (`./browser`).

Pairs byte-for-byte with [`rust/surface-stream`](../../rust/surface-stream/README.md) and [`SurfaceStreamCore.swift`](../../swift/README.md). See [`docs/SURFACE_STREAM_PROTOCOL.md`](../../docs/SURFACE_STREAM_PROTOCOL.md) for the full wire specification.

## The problem

Rendering live remote or native UI surfaces (macOS `ScreenCaptureKit` windows, offscreen SwiftUI views, headless browsers) onto a `<canvas>` in a browser or WebView is notoriously tricky to get right without WebRTC:

- **Hardware cold-start & async configure races:** Calling `await VideoDecoder.isConfigSupported(...)` on `0x01 VideoConfig` before configuring causes the immediately following `0x03` IDR keyframe to arrive before the decoder is configured, dropping the whole GOP.
- **Corrupted delta frames on reconnect/error:** Feeding non-keyframe H.264 chunks into a freshly configured or errored `VideoDecoder` throws and freezes video.
- **Stale async PNG overwrites:** Slow `createImageBitmap` calls from before a `.reset()` or `.dispose()` can paint stale pixels over a newly connected stream.
- **Black-frame flicker on reconnect:** Clearing the `<canvas>` on WebSocket drop causes jarring flashes instead of holding the last valid frame until new pixels arrive.

`@fourthplaces/surface-stream` handles all of these cleanly with zero external dependencies:

- **Zero-copy 12-byte wire codec (`.`):** `parseBinaryFrame` returns `Uint8Array.subarray(12)` views directly over `ArrayBuffer`/`Uint8Array` for `0x01 VideoConfig`, `0x02 LosslessPng`, and `0x03 H264Chunk`, plus `packVideoConfig`, `packLosslessPng`, `packH264Chunk`, `formatAvcCodec`, and `clampEven`.
- **Synchronous `VideoDecoder.configure()` (`./browser`):** `SurfaceCanvasDecoder.push()` configures WebCodecs synchronously inside `onmessage` (`optimizeForLatency: true`, `hardwareAcceleration: "prefer-hardware"`), so an immediately following IDR keyframe decodes on the very first frame.
- **IDR keyframe gating & automatic recovery:** Drops delta chunks until the first IDR keyframe after configure, reset, or decoder error, and triggers `onKeyframeRequest()` (which `connectSurfaceStream` maps to `{ type: "requestKeyframe" }`).
- **Generation-fenced PNG decoding:** Decodes `0x02 LosslessPng` via `createImageBitmap` (with `Image` fallback) and checks generation counters so stale paints after `.reset()` or `.dispose()` are cleanly discarded and closed.
- **Sans-I/O by default:** `SurfaceCanvasDecoder` owns no WebSocket (works with both `HTMLCanvasElement` and `OffscreenCanvas`), and `.reset()` preserves the last painted canvas pixels to eliminate reconnect flicker.

## How to use it

### Installation & entrypoints

```json
{
  "dependencies": {
    "@fourthplaces/surface-stream": "^0.1.0"
  }
}
```

| Entrypoint | Exports |
|---|---|
| `@fourthplaces/surface-stream` | `SURFACE_STREAM_HEADER_BYTES`, `FRAME_VIDEO_CONFIG`, `FRAME_LOSSLESS_PNG`, `FRAME_H264_CHUNK`, `FLAG_KEYFRAME`, `formatAvcCodec`, `clampEven`, `parseBinaryFrame`, `packVideoConfig`, `packLosslessPng`, `packH264Chunk`, plus types `VideoConfigFrame`, `LosslessPngFrame`, `H264ChunkFrame`, `SurfaceBinaryFrame`, `SurfacePointerAction`, `SurfacePointerMessage`, `SurfaceWheelMessage`, `SurfaceKeyAction`, `SurfaceKeyMessage`, `SurfaceRequestKeyframeMessage`, `SurfaceControlMessage` |
| `@fourthplaces/surface-stream/browser` | `SurfaceCanvasDecoder`, `connectSurfaceStream`, `toWebSocketUrl`, plus types `SurfaceCanvasPaintEvent`, `SurfaceCanvasDecoderStats`, `SurfaceCanvasDecoderOptions`, `ConnectSurfaceStreamOptions`, `SurfaceStreamConnection` |

## Examples

### 1. Batteries-included WebSocket streaming with auto-reconnect and input forwarding

```ts
import { connectSurfaceStream } from "@fourthplaces/surface-stream/browser";

const conn = connectSurfaceStream("./ws/stream", canvasElement, {
  reconnectDelayMs: 1_000,
  onOpen: () => console.log("Connected to surface producer"),
  onClose: () => console.log("Disconnected; holding last frame"),
  onPaint: ({ kind, width, height, firstFrame, decodeMs }) => {
    if (firstFrame) hideLoadingOverlay();
    updateHud({ kind, width, height, decodeMs, stats: conn.decoder.stats() });
  },
  onJson: (msg) => {
    // Handle app-defined producer control messages (layout, target list, status):
    handleProducerControl(msg);
  },
});

// Forward pointer, wheel, or key input over the companion JSON text channel:
canvasElement.addEventListener("pointerdown", (ev) => {
  conn.sendJson({ type: "pointer", action: "down", x: ev.offsetX, y: ev.offsetY });
});

// On unmount:
// conn.close();
```

### 2. Sans-I/O `SurfaceCanvasDecoder` fed by a custom authenticated WebSocket

Use `SurfaceCanvasDecoder` directly when your app manages its own WebSocket lifecycle, bearer tokens, or proxy routing (also works on `OffscreenCanvas` in a Worker):

```ts
import { SurfaceCanvasDecoder, toWebSocketUrl } from "@fourthplaces/surface-stream/browser";

const decoder = new SurfaceCanvasDecoder(canvasElement, {
  onVideoConfig: ({ codec, codedWidth, codedHeight }) => {
    console.log(`Configured ${codec} (${codedWidth}x${codedHeight})`);
  },
  onKeyframeRequest: () => {
    if (ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "requestKeyframe" }));
    }
  },
});

const ws = new WebSocket(toWebSocketUrl("/proxy/surfaces/surf_1/ws", window.location.href));
ws.binaryType = "arraybuffer";
ws.onmessage = (ev) => {
  if (ev.data instanceof ArrayBuffer) {
    decoder.push(ev.data);
  }
};
ws.onclose = () => {
  // Resets VideoDecoder & bumps PNG generation without clearing the last painted canvas frame:
  decoder.reset();
};

// When tearing down permanently:
// decoder.dispose();
```

### 3. Packing and zero-copy parsing binary frames in Node, Workers, or tests

```ts
import {
  clampEven,
  packH264Chunk,
  packLosslessPng,
  packVideoConfig,
  parseBinaryFrame,
} from "@fourthplaces/surface-stream";

const w = clampEven(1281); // 1280
const h = clampEven(721);  // 720

const cfgPacket = packVideoConfig(w, h, 0x42, 0x00, 0x2a, new Uint8Array([0x01, 0x42, 0x00, 0x2a, 0xff]));
const parsedCfg = parseBinaryFrame(cfgPacket);
if (parsedCfg?.kind === "videoConfig") {
  console.log(parsedCfg.codec); // "avc1.42002a"
  // parsedCfg.avcC is a zero-copy subarray view into cfgPacket
}

const pngPacket = packLosslessPng(w, h, 1, pngBytes);
const idrPacket = packH264Chunk(true, 2, 0, avccNalus);
```

### 4. Converting HTTP(S) or relative proxy paths to WebSocket URLs

```ts
import { toWebSocketUrl } from "@fourthplaces/surface-stream/browser";

toWebSocketUrl("./ws/stream", "https://studio.tailnet.ts.net/proxy/surfaces/abc/");
// => "wss://studio.tailnet.ts.net/proxy/surfaces/abc/ws/stream"

toWebSocketUrl("http://127.0.0.1:4789/ws/surface");
// => "ws://127.0.0.1:4789/ws/surface"
```

## What it does not do

- **No WebRTC, SDP, ICE, TURN, or audio tracks:** Strictly low-latency video/PNG pixel surfaces over WebSocket.
- **No built-in authentication or input semantics:** Only `{ type: "requestKeyframe" }` is protocol-reserved on the JSON text channel; pointer/wheel/key TypeScript interfaces are provided as lightweight helpers for consumers.
