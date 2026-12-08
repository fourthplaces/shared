import assert from "node:assert/strict";
import test from "node:test";
import {
  clampEven,
  formatAvcCodec,
  packH264Chunk,
  packLosslessPng,
  packVideoConfig,
  parseBinaryFrame,
} from "../src/index.ts";
import { SurfaceCanvasDecoder, toWebSocketUrl } from "../src/browser.ts";

test("golden VideoConfig vector matches Rust & Swift byte-for-byte", () => {
  const avcC = new Uint8Array([0x01, 0x42, 0x00, 0x2a, 0xff, 0xe1]);
  const packed = packVideoConfig(786, 1704, 0x42, 0x00, 0x2a, avcC);
  assert.deepEqual(
    Array.from(packed),
    [
      0x01, 0x00, 0x00, 0x00, 0x12, 0x03, 0xa8, 0x06, 0x42, 0x00, 0x2a, 0x00,
      0x01, 0x42, 0x00, 0x2a, 0xff, 0xe1,
    ],
  );
  assert.equal(formatAvcCodec(0x42, 0x00, 0x2a), "avc1.42002a");

  const parsed = parseBinaryFrame(packed);
  assert.ok(parsed && parsed.kind === "videoConfig");
  assert.equal(parsed.codedWidth, 786);
  assert.equal(parsed.codedHeight, 1704);
  assert.equal(parsed.codec, "avc1.42002a");
  assert.deepEqual(Array.from(parsed.avcC), Array.from(avcC));
});

test("golden LosslessPng vector matches Rust & Swift byte-for-byte", () => {
  const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);
  const packed = packLosslessPng(1680, 1050, 42, png);
  assert.deepEqual(
    Array.from(packed),
    [
      0x02, 0x00, 0x00, 0x00, 0x90, 0x06, 0x1a, 0x04, 0x2a, 0x00, 0x00, 0x00,
      0x89, 0x50, 0x4e, 0x47,
    ],
  );
  const parsed = parseBinaryFrame(packed);
  assert.ok(parsed && parsed.kind === "losslessPng");
  assert.equal(parsed.pixelWidth, 1680);
  assert.equal(parsed.pixelHeight, 1050);
  assert.equal(parsed.seq, 42);
  assert.deepEqual(Array.from(parsed.png), Array.from(png));
});

test("golden H264Chunk vector matches Rust & Swift byte-for-byte", () => {
  const avcc = new Uint8Array([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);
  const packed = packH264Chunk(true, 7, 16_666, avcc);
  assert.deepEqual(
    Array.from(packed),
    [
      0x03, 0x01, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x1a, 0x41, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x02, 0x65, 0x88,
    ],
  );
  const parsed = parseBinaryFrame(packed);
  assert.ok(parsed && parsed.kind === "h264Chunk");
  assert.equal(parsed.isKey, true);
  assert.equal(parsed.seq, 7);
  assert.equal(parsed.timestampUs, 16_666);
  assert.deepEqual(Array.from(parsed.avcc), Array.from(avcc));
});

test("rejects truncated and unknown binary frames + clamps even dimensions", () => {
  assert.equal(parseBinaryFrame(new Uint8Array([0x01, 0x00])), null);
  assert.equal(parseBinaryFrame(new Uint8Array(12).fill(0x7f)), null);
  assert.equal(clampEven(393), 392);
  assert.equal(clampEven(10, 64, 4096), 64);
  assert.equal(clampEven(5001, 64, 4096), 4096);
});

test("toWebSocketUrl resolves relative and http(s) URLs cleanly", () => {
  assert.equal(toWebSocketUrl("./ws/stream", "https://host.local/proxy/surfaces/abc/"), "wss://host.local/proxy/surfaces/abc/ws/stream");
  assert.equal(toWebSocketUrl("http://127.0.0.1:8659/api/stream"), "ws://127.0.0.1:8659/api/stream");
  assert.equal(toWebSocketUrl("wss://already.ws/live"), "wss://already.ws/live");
});

test("SurfaceCanvasDecoder configures synchronously, gates deltas until IDR, and paints frames", () => {
  const configured: VideoDecoderConfig[] = [];
  const decoded: Array<{ type: string; timestamp: number; byteLength: number }> = [];
  const draws: Array<{ w: number; h: number }> = [];
  const paints: Array<{ kind: string; firstFrame: boolean }> = [];
  let keyframeRequests = 0;

  class MockEncodedVideoChunk {
    readonly type: "key" | "delta";
    readonly timestamp: number;
    readonly byteLength: number;
    constructor(init: { type: "key" | "delta"; timestamp: number; data: Uint8Array }) {
      this.type = init.type;
      this.timestamp = init.timestamp;
      this.byteLength = init.data.byteLength;
    }
  }

  class MockVideoDecoder {
    state: "unconfigured" | "configured" | "closed" = "unconfigured";
    private readonly output: (frame: { displayWidth: number; displayHeight: number; close(): void }) => void;
    private readonly error: (err: Error) => void;
    constructor(init: {
      output: (frame: { displayWidth: number; displayHeight: number; close(): void }) => void;
      error: (err: Error) => void;
    }) {
      this.output = init.output;
      this.error = init.error;
    }
    configure(cfg: VideoDecoderConfig) {
      configured.push(cfg);
      this.state = "configured";
    }
    decode(chunk: MockEncodedVideoChunk) {
      decoded.push({ type: chunk.type, timestamp: chunk.timestamp, byteLength: chunk.byteLength });
      this.output({ displayWidth: 786, displayHeight: 1704, close() {} });
    }
    triggerError() {
      this.error(new Error("decode error"));
    }
    close() {
      this.state = "closed";
    }
  }

  const prevDecoder = globalThis.VideoDecoder;
  const prevChunk = globalThis.EncodedVideoChunk;
  (globalThis as unknown as Record<string, unknown>).VideoDecoder = MockVideoDecoder;
  (globalThis as unknown as Record<string, unknown>).EncodedVideoChunk = MockEncodedVideoChunk;

  try {
    const mockCanvas = {
      width: 0,
      height: 0,
      getContext: () =>
        ({
          drawImage: (_img: unknown, _x: number, _y: number, w: number, h: number) => {
            draws.push({ w, h });
          },
        }) as unknown as CanvasRenderingContext2D,
    };

    const decoder = new SurfaceCanvasDecoder(mockCanvas, {
      onKeyframeRequest: () => {
        keyframeRequests += 1;
      },
      onPaint: (ev) => {
        paints.push({ kind: ev.kind, firstFrame: ev.firstFrame });
      },
    });

    // 1. Config frame configures synchronously before next chunk
    assert.equal(decoder.push(packVideoConfig(786, 1704, 0x42, 0x00, 0x2a, new Uint8Array([1, 2, 3]))), true);
    assert.equal(configured.length, 1);
    assert.equal(configured[0]?.codec, "avc1.42002a");

    // 2. Delta before first IDR is dropped cleanly
    assert.equal(decoder.push(packH264Chunk(false, 1, 1000, new Uint8Array([9, 9]))), false);
    assert.equal(decoded.length, 0);

    // 3. IDR keyframe unlocks decode & paints first frame
    assert.equal(decoder.push(packH264Chunk(true, 2, 2000, new Uint8Array([0, 0, 0, 2, 0x65, 0x88]))), true);
    assert.equal(decoded.length, 1);
    assert.equal(decoded[0]?.type, "key");
    assert.deepEqual(draws, [{ w: 786, h: 1704 }]);
    assert.deepEqual(paints, [{ kind: "h264", firstFrame: true }]);

    // 4. Subsequent delta decodes immediately
    assert.equal(decoder.push(packH264Chunk(false, 3, 18666, new Uint8Array([0, 0, 0, 1, 0x41]))), true);
    assert.equal(decoded.length, 2);
    assert.equal(decoder.stats().h264Frames, 2);
    assert.equal(keyframeRequests, 0);

    decoder.dispose();
  } finally {
    (globalThis as unknown as Record<string, unknown>).VideoDecoder = prevDecoder;
    (globalThis as unknown as Record<string, unknown>).EncodedVideoChunk = prevChunk;
  }
});
