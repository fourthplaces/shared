import {
  LiveViewError,
  reduceFrame,
  type Codec,
  type Cursor,
  type Frame,
  type LiveView,
  type Snapshot,
} from "./index.ts"

export type QueryParam = string | number | boolean | undefined

export interface ServerEvent {
  name: string
  data: string
}

export interface ServerEventsOptions {
  fetch?: typeof globalThis.fetch
  credentials?: RequestCredentials
  headers?: HeadersInit
  signal?: AbortSignal
}

export interface HttpLiveViewOptions<S, P = never> {
  codec?: Codec<S, P>
  fetch?: typeof globalThis.fetch
  credentials?: RequestCredentials
  headers?: HeadersInit
}

export interface WatchLiveViewOptions<S> {
  onSnapshot: (snapshot: Snapshot<S>) => void
  onRevoked?: () => void
  onError?: (error: unknown) => void
  retryDelayMs?: number
  maxRetryDelayMs?: number
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

function isCodec<S, P>(value: Codec<S, P> | HttpLiveViewOptions<S, P>): value is Codec<S, P> {
  return typeof (value as Codec<S, P>).apply === "function" && typeof (value as Codec<S, P>).diff === "function"
}

function mergeHeaders(base: HeadersInit | undefined, accept: string): Headers {
  const headers = new Headers(base)
  headers.set("Accept", accept)
  return headers
}

async function get(
  url: string,
  accept: string,
  options: ServerEventsOptions,
): Promise<Response> {
  const fetchFn = options.fetch ?? ((...args: Parameters<typeof globalThis.fetch>) => globalThis.fetch(...args))
  let response: Response
  try {
    response = await fetchFn(url, {
      headers: mergeHeaders(options.headers, accept),
      signal: options.signal,
      ...(options.credentials !== undefined ? { credentials: options.credentials } : {}),
      cache: "no-store",
    })
  } catch {
    options.signal?.throwIfAborted()
    throw new LiveViewError("transport")
  }
  const contentType = response.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase()
  if (response.ok && contentType === accept) return response
  await response.body?.cancel()
  // A 2xx response with an unexpected content-type (e.g. a captive portal or proxy HTML page)
  // is a transient transport failure, not a terminal access refusal.
  if (response.ok) throw new LiveViewError("transport")
  const status = response.status
  if (status === 401) throw new LiveViewError("unauthenticated")
  if (status === 404) throw new LiveViewError("not_found")
  if (status >= 500 || status === 408 || status === 429) throw new LiveViewError("transport")
  throw new LiveViewError("refused")
}

function decodeTruncated(raw: unknown): boolean | undefined {
  if (raw === undefined) return undefined
  if (typeof raw === "boolean") return raw ? true : undefined
  throw new LiveViewError("transport")
}

/** Decode and strictly validate a JSON-encoded `Frame<S, P>` matching `rust/live-view`. */
function decodeFrame<S, P = never>(data: string): Frame<S, P> {
  let frame: unknown
  try {
    frame = JSON.parse(data)
  } catch {
    throw new LiveViewError("transport")
  }
  if (isRecord(frame)) {
    if (frame.type === "revoke") return { type: "revoke" }
    if (typeof frame.cursor === "string") {
      const cursor = frame.cursor
      if (frame.type === "unchanged") return { type: "unchanged", cursor }
      if (frame.type === "replace" && Object.hasOwn(frame, "value")) {
        const truncated = decodeTruncated(frame.truncated)
        return truncated
          ? { type: "replace", cursor, value: frame.value as S, truncated: true }
          : { type: "replace", cursor, value: frame.value as S }
      }
      if (frame.type === "patch" && typeof frame.base === "string" && Object.hasOwn(frame, "patch")) {
        const truncated = decodeTruncated(frame.truncated)
        return truncated
          ? { type: "patch", base: frame.base, cursor, patch: frame.patch as P, truncated: true }
          : { type: "patch", base: frame.base, cursor, patch: frame.patch as P }
      }
    }
  }
  throw new LiveViewError("transport")
}

async function* lines(body: ReadableStream<Uint8Array>, signal?: AbortSignal) {
  const reader = body.getReader()
  const decoder = new TextDecoder()
  let tail = ""
  let afterCR = false
  let closed = false
  try {
    while (true) {
      const { value, done } = await reader.read()
      if (done) {
        closed = true
        return
      }
      let text = decoder.decode(value, { stream: true })
      if (!text) continue
      if (afterCR && text.startsWith("\n")) text = text.slice(1)
      afterCR = text.endsWith("\r")
      const parts = text.split(/\r\n|\r|\n/)
      parts[0] = tail + parts[0]!
      tail = parts.pop()!
      for (const line of parts) yield line
    }
  } catch {
    closed = true
    signal?.throwIfAborted()
    throw new LiveViewError("transport")
  } finally {
    try {
      if (!closed) await reader.cancel()
    } finally {
      reader.releaseLock()
    }
  }
}

/**
 * Stream complete Server-Sent Events from `url`.
 * Incomplete records are discarded on disconnect and surface as `LiveViewError("transport")`.
 */
export async function* serverEvents(
  url: string,
  options: ServerEventsOptions = {},
): AsyncGenerator<ServerEvent> {
  const response = await get(url, "text/event-stream", options)
  if (!response.body) throw new LiveViewError("transport")
  let name = "message"
  let data: string[] = []
  for await (const line of lines(response.body, options.signal)) {
    options.signal?.throwIfAborted()
    if (!line) {
      if (data.length) yield { name, data: data.join("\n") }
      name = "message"
      data = []
    } else if (line === "data" || line.startsWith("data:")) {
      data.push(line.slice(5).replace(/^ /, ""))
    } else if (line === "event") {
      name = "message"
    } else if (line.startsWith("event:")) {
      name = line.slice(6).replace(/^ /, "") || "message"
    }
  }
  throw new LiveViewError("transport")
}

/**
 * Construct an HTTP/SSE `LiveView<Q, S, P>` using content negotiation:
 * - `read()` sends `Accept: application/json` and expects `{ cursor, value }`.
 * - `watch()` sends `Accept: text/event-stream` (plus `?since=<cursor>`) and yields validated `Frame<S, P>`s.
 */
export function httpLiveView<Q extends { [K in keyof Q]: QueryParam }, S, P = never>(
  url: string,
  codecOrOptions?: Codec<S, P> | HttpLiveViewOptions<S, P>,
): LiveView<Q, S, P> {
  const options: HttpLiveViewOptions<S, P> =
    codecOrOptions === undefined
      ? {}
      : isCodec(codecOrOptions)
        ? { codec: codecOrOptions }
        : codecOrOptions
  const { codec, fetch: fetchFn, credentials, headers } = options

  function address(query: Q, since?: Cursor): string {
    const params = new URLSearchParams()
    for (const [name, value] of Object.entries(query)) {
      if (value !== undefined) params.set(name, String(value))
    }
    if (since !== undefined) params.set("since", since)
    if (!params.size) return url
    const hashIdx = url.indexOf("#")
    const base = hashIdx === -1 ? url : url.slice(0, hashIdx)
    const fragment = hashIdx === -1 ? "" : url.slice(hashIdx)
    return base + (base.includes("?") ? "&" : "?") + params.toString() + fragment
  }

  return {
    ...(codec ? { apply: (s: S, p: P) => codec.apply(s, p) } : {}),
    async read(query, { signal } = {}) {
      const response = await get(address(query), "application/json", {
        fetch: fetchFn,
        credentials,
        headers,
        signal,
      })
      let text: string
      try {
        text = await response.text()
      } catch {
        signal?.throwIfAborted()
        throw new LiveViewError("transport")
      }
      let snapshot: unknown
      try {
        snapshot = JSON.parse(text)
      } catch {
        throw new LiveViewError("transport")
      }
      if (!isRecord(snapshot) || typeof snapshot.cursor !== "string" || !Object.hasOwn(snapshot, "value")) {
        throw new LiveViewError("transport")
      }
      const truncated = decodeTruncated(snapshot.truncated)
      return truncated
        ? { cursor: snapshot.cursor, value: snapshot.value as S, truncated: true }
        : { cursor: snapshot.cursor, value: snapshot.value as S }
    },
    async *watch(query, { since, signal } = {}) {
      for await (const event of serverEvents(address(query, since), {
        fetch: fetchFn,
        credentials,
        headers,
        signal,
      })) {
        const frame = decodeFrame<S, P>(event.data)
        yield frame
        if (frame.type === "revoke") return
      }
    },
  }
}

/**
 * Subscribe to any `LiveView` with automatic `?since=<cursor>` resume, `reduceFrame` patch folding,
 * cursor-mismatch reset, and retryable transport reconnection. Returns an unsubscribe function.
 */
export function watchLiveView<Q, S, P = never>(
  view: LiveView<Q, S, P>,
  query: Q,
  options: WatchLiveViewOptions<S>,
): () => void {
  const controller = new AbortController()
  const baseRetryDelayMs = Math.max(1, options.retryDelayMs ?? 1500)
  const maxRetryDelayMs = Math.max(baseRetryDelayMs, options.maxRetryDelayMs ?? 30_000)

  const apply = view.apply ? (state: S, patch: P) => view.apply!(state, patch) : undefined

  void (async () => {
    let current: Snapshot<S> | undefined
    let hadDeliveredSnapshot = false
    let consecutiveFailures = 0
    while (!controller.signal.aborted) {
      let immediateRecovery = false
      try {
        for await (const frame of view.watch(query, {
          since: current?.cursor,
          signal: controller.signal,
        })) {
          if (controller.signal.aborted) return
          const applied = reduceFrame(current, frame, apply)
          if (applied.kind === "ready") {
            consecutiveFailures = 0
            current = applied.snapshot
            hadDeliveredSnapshot = true
            try {
              options.onSnapshot(applied.snapshot)
            } catch (cbErr) {
              options.onError?.(cbErr)
              return
            }
          } else if (applied.kind === "revoked") {
            try {
              options.onRevoked?.()
            } catch (cbErr) {
              options.onError?.(cbErr)
            }
            return
          } else {
            // Only skip retry backoff when recovering from an active cursor baseline;
            // repeated resets with no baseline must back off to avoid a tight spin.
            immediateRecovery = current !== undefined
            current = undefined
            break
          }
        }
      } catch (err) {
        if (controller.signal.aborted) return
        if (err instanceof LiveViewError && !err.retryable) {
          if (
            (err.code === "not_found" || err.code === "refused" || err.code === "unauthenticated") &&
            (current !== undefined || hadDeliveredSnapshot)
          ) {
            try {
              options.onRevoked?.()
            } catch (cbErr) {
              options.onError?.(cbErr)
            }
          }
          options.onError?.(err)
          return
        }
        options.onError?.(err)
      }
      if (controller.signal.aborted) return
      if (!immediateRecovery) {
        const expDelay = Math.min(maxRetryDelayMs, baseRetryDelayMs * 2 ** Math.min(consecutiveFailures, 10))
        consecutiveFailures += 1
        // Full-range jitter in [0.5x, 1.0x] prevents synchronized reconnect thundering herds.
        const jitteredDelay = Math.max(1, Math.round(expDelay * (0.5 + Math.random() * 0.5)))
        await new Promise<void>((resolve) => {
          const onAbort = () => {
            clearTimeout(timer)
            resolve()
          }
          const timer = setTimeout(() => {
            controller.signal.removeEventListener("abort", onAbort)
            resolve()
          }, jitteredDelay)
          controller.signal.addEventListener("abort", onAbort, { once: true })
        })
      }
    }
  })()

  return () => controller.abort()
}
