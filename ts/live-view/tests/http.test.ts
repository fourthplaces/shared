import test from "node:test"
import assert from "node:assert/strict"
import { LiveViewError, orderedList, type Frame, type Snapshot, type Splice } from "../src/index.ts"
import { httpLiveView, serverEvents, watchLiveView } from "../src/http.ts"

function sseStream(chunks: string[]): Response {
  const encoder = new TextEncoder()
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(encoder.encode(chunk))
      controller.close()
    },
  })
  return new Response(body, {
    status: 200,
    headers: { "content-type": "text/event-stream; charset=utf-8" },
  })
}

test("httpLiveView validates all four wire frame variants and rejects malformed frames", async () => {
  const validFrames = [
    '{"type":"replace","cursor":"c1","value":[1]}',
    '{"type":"patch","base":"c1","cursor":"c2","patch":[]}',
    '{"type":"unchanged","cursor":"c2"}',
    '{"type":"revoke"}',
  ]
  const validView = httpLiveView<Record<string, never>, number[], unknown[]>("http://local/v", {
    fetch: async () => sseStream(validFrames.map((f) => `data: ${f}\n\n`)),
  })
  const received: Frame<number[], unknown[]>[] = []
  for await (const frame of validView.watch({})) {
    received.push(frame)
  }
  assert.deepEqual(received, [
    { type: "replace", cursor: "c1", value: [1] },
    { type: "patch", base: "c1", cursor: "c2", patch: [] },
    { type: "unchanged", cursor: "c2" },
    { type: "revoke" },
  ])

  for (const bad of ["not-json", "{}", '{"type":"replace","cursor":"c1"}', '{"type":"patch","cursor":"c2","patch":[]}']) {
    const badView = httpLiveView<Record<string, never>, number[], unknown[]>("http://local/v", {
      fetch: async () => sseStream([`data: ${bad}\n\n`]),
    })
    await assert.rejects(
      async () => {
        for await (const _ of badView.watch({})) {
          // expect retryable transport error before yielding
        }
      },
      (err: unknown) => err instanceof LiveViewError && err.code === "transport" && err.retryable,
    )
  }
})

test("serverEvents parses chunked CRLF and multi-line data events and discards trailing incomplete records", async () => {
  const fetchFn: typeof globalThis.fetch = async () =>
    sseStream([
      "event: update\r\ndata: line-1\r",
      "\ndata: line-2\r\n\r\n",
      "data: incomplete-without-blank-line",
    ])

  const events: Array<{ name: string; data: string }> = []
  await assert.rejects(
    async () => {
      for await (const ev of serverEvents("http://local/events", { fetch: fetchFn })) {
        events.push(ev)
      }
    },
    (err: unknown) => err instanceof LiveViewError && err.code === "transport",
  )
  assert.deepEqual(events, [{ name: "update", data: "line-1\nline-2" }])
})

test("httpLiveView negotiates Accept headers, maps HTTP errors, and watchLiveView folds orderedList patches with cursor reset", async () => {
  type Item = { id: string; text: string }
  const seenUrls: string[] = []
  const seenAccepts: string[] = []
  let streamAttempt = 0

  const fakeFetch: typeof globalThis.fetch = async (input, init) => {
    const url = String(input)
    const accept = new Headers(init?.headers).get("accept") ?? ""
    seenUrls.push(url)
    seenAccepts.push(accept)

    if (url.includes("missing=1")) {
      return new Response("not found", { status: 404, headers: { "content-type": "application/json" } })
    }
    if (accept === "application/json") {
      const snap: Snapshot<Item[]> = { cursor: "c1", value: [{ id: "a", text: "one" }] }
      return new Response(JSON.stringify(snap), {
        status: 200,
        headers: { "content-type": "application/json" },
      })
    }

    streamAttempt += 1
    if (streamAttempt === 1) {
      // Emit Replace -> orderedList Patch -> mismatched Patch (triggers cursor reset + immediate re-watch!)
      const frames: Frame<Item[], Splice<Item>[]>[] = [
        { type: "replace", cursor: "c1", value: [{ id: "a", text: "one" }] },
        {
          type: "patch",
          base: "c1",
          cursor: "c2",
          patch: [{ index: 1, deleteCount: 0, insert: [{ id: "b", text: "two" }] }],
        },
        {
          type: "patch",
          base: "stale-cursor",
          cursor: "c3",
          patch: [],
        },
      ]
      return sseStream(frames.map((f) => `data: ${JSON.stringify(f)}\n\n`))
    }

    // Second attempt after reset arrives with no `since` and delivers fresh Replace -> Unchanged -> Revoke
    const frames: Frame<Item[], Splice<Item>[]>[] = [
      {
        type: "replace",
        cursor: "c3",
        value: [
          { id: "a", text: "one" },
          { id: "b", text: "two" },
          { id: "c", text: "three" },
        ],
      },
      { type: "unchanged", cursor: "c3" },
      { type: "revoke" },
    ]
    return sseStream(frames.map((f) => `data: ${JSON.stringify(f)}\n\n`))
  }

  const view = httpLiveView<{ room: string; missing?: number }, Item[], Splice<Item>[]>(
    "http://127.0.0.1:41234/live/items",
    {
      codec: orderedList((item) => item.id),
      fetch: fakeFetch,
      headers: { "X-Client": "shared-test" },
    },
  )

  const snap = await view.read({ room: "alpha" })
  assert.equal(snap.cursor, "c1")
  assert.equal(snap.value.length, 1)
  assert.equal(seenAccepts[0], "application/json")
  assert.equal(seenUrls[0], "http://127.0.0.1:41234/live/items?room=alpha")

  await assert.rejects(
    () => view.read({ room: "alpha", missing: 1 }),
    (err: unknown) => err instanceof LiveViewError && err.code === "not_found" && !err.retryable,
  )

  const snapshots: Snapshot<Item[]>[] = []
  let revoked = false
  await new Promise<void>((resolve) => {
    watchLiveView(view, { room: "alpha" }, {
      retryDelayMs: 5,
      onSnapshot: (s) => snapshots.push(s),
      onRevoked: () => {
        revoked = true
        resolve()
      },
    })
  })

  assert.equal(revoked, true)
  assert.equal(streamAttempt, 2)
  assert.deepEqual(
    snapshots.map((s) => [s.cursor, s.value.map((x) => x.id)]),
    [
      ["c1", ["a"]],
      ["c2", ["a", "b"]],
      ["c3", ["a", "b", "c"]],
      ["c3", ["a", "b", "c"]],
    ],
  )
  // After cursor mismatch reset, the reconnect URL must not carry the stale `since` cursor
  assert.equal(seenUrls[seenUrls.length - 1], "http://127.0.0.1:41234/live/items?room=alpha")
})

test("watchLiveView stops immediately on non-retryable 404/401 SSE errors without looping", async () => {
  let calls = 0
  const fakeFetch: typeof fetch = async () => {
    calls += 1
    return new Response("not found", { status: 404 })
  }

  const view = httpLiveView<{ id: string }, { ok: boolean }>(
    "http://127.0.0.1:41234/live/revoked",
    { fetch: fakeFetch },
  )

  const seenErrors: unknown[] = []
  await new Promise<void>((resolve) => {
    watchLiveView(
      view,
      { id: "gone" },
      {
        retryDelayMs: 5,
        onSnapshot: () => {
          throw new Error("should not deliver snapshot on 404")
        },
        onError: (err) => {
          seenErrors.push(err)
          resolve()
        },
      },
    )
  })

  // Wait briefly to prove no second retry fires
  await new Promise((r) => setTimeout(r, 25))
  assert.equal(calls, 1)
  assert.equal(seenErrors.length, 1)
  assert.ok(seenErrors[0] instanceof LiveViewError && seenErrors[0].code === "not_found")
})

test("httpLiveView preserves URL fragments, handles bare SSE event reset, captive-portal 200 HTML as transport, bound class apply, and 401 revoke", async () => {
  // 1. Bare `event` resets event name back to "message" per WHATWG SSE spec.
  const events: Array<{ name: string; data: string }> = []
  await assert.rejects(
    async () => {
      for await (const ev of serverEvents("http://local/ev", {
        fetch: async () => sseStream(["event: notice\nevent\ndata: OK\n\n"]),
      })) {
        events.push(ev)
      }
    },
    (err: unknown) => err instanceof LiveViewError && err.code === "transport",
  )
  assert.deepEqual(events, [{ name: "message", data: "OK" }])

  // 2. Fragment preserved + 200 text/html captive portal maps to retryable transport, not refused.
  const seenUrls: string[] = []
  const fragView = httpLiveView<{ room: string }, number>("http://local/live#details", {
    fetch: async (input) => {
      seenUrls.push(String(input))
      return new Response("<html>login</html>", {
        status: 200,
        headers: { "content-type": "text/html" },
      })
    },
  })
  await assert.rejects(
    () => fragView.read({ room: "alpha" }),
    (err: unknown) => err instanceof LiveViewError && err.code === "transport" && err.retryable,
  )
  assert.equal(seenUrls[0], "http://local/live?room=alpha#details")

  // 3. Class-based LiveView with `this` in apply + 401 after delivery triggers onRevoked (and catches throwing onRevoked).
  class StatefulView {
    private delta = 10
    async read(): Promise<Snapshot<number>> {
      return { cursor: "c1", value: 1 }
    }
    apply(state: number, patch: number): number {
      return state + patch + this.delta
    }
    private attempt = 0
    async *watch(_q: Record<string, never>, opts?: { since?: string }): AsyncIterable<Frame<number, number>> {
      this.attempt += 1
      if (this.attempt === 1) {
        yield { type: "replace", cursor: "c1", value: 1 }
        yield { type: "patch", base: "c1", cursor: "c2", patch: 5 }
        throw new LiveViewError("transport")
      }
      assert.equal(opts?.since, "c2")
      throw new LiveViewError("unauthenticated")
    }
  }

  const values: number[] = []
  let revokedCalls = 0
  const errors: unknown[] = []
  await new Promise<void>((resolve) => {
    watchLiveView(new StatefulView(), {}, {
      retryDelayMs: 5,
      onSnapshot: (s) => values.push(s.value),
      onRevoked: () => {
        revokedCalls += 1
        throw new Error("callback boom")
      },
      onError: (err) => {
        errors.push(err)
        if (err instanceof LiveViewError && err.code === "unauthenticated") resolve()
      },
    })
  })
  assert.deepEqual(values, [1, 16])
  assert.equal(revokedCalls, 1)
  assert.ok(errors.some((e) => e instanceof Error && e.message === "callback boom"))
})

test("httpLiveView preserves boolean truncated on snapshots and frames and refuses non-boolean truncated", async () => {
  const view = httpLiveView<Record<string, never>, number[], unknown[]>("http://local/v", {
    fetch: async (_input, init) => {
      const accept = new Headers(init?.headers).get("accept")
      if (accept === "application/json") {
        return new Response(JSON.stringify({ cursor: "c1", value: [1, 2], truncated: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        })
      }
      return sseStream([
        'data: {"type":"replace","cursor":"c1","value":[1,2],"truncated":true}\n\n',
        'data: {"type":"patch","base":"c1","cursor":"c2","patch":[],"truncated":true}\n\n',
        'data: {"type":"patch","base":"c2","cursor":"c3","patch":[],"truncated":false}\n\n',
        'data: {"type":"revoke"}\n\n',
      ])
    },
  })

  const snap = await view.read({})
  assert.deepEqual(snap, { cursor: "c1", value: [1, 2], truncated: true })

  const frames: Frame<number[], unknown[]>[] = []
  for await (const frame of view.watch({})) frames.push(frame)
  assert.deepEqual(frames, [
    { type: "replace", cursor: "c1", value: [1, 2], truncated: true },
    { type: "patch", base: "c1", cursor: "c2", patch: [], truncated: true },
    { type: "patch", base: "c2", cursor: "c3", patch: [] },
    { type: "revoke" },
  ])

  for (const bad of ['"yes"', "1", "null"]) {
    const badSnapView = httpLiveView<Record<string, never>, number[]>("http://local/v", {
      fetch: async () =>
        new Response(`{"cursor":"c1","value":[1],"truncated":${bad}}`, {
          status: 200,
          headers: { "content-type": "application/json" },
        }),
    })
    await assert.rejects(
      () => badSnapView.read({}),
      (err: unknown) => err instanceof LiveViewError && err.code === "transport" && err.retryable,
    )

    const badFrameView = httpLiveView<Record<string, never>, number[], unknown[]>("http://local/v", {
      fetch: async () =>
        sseStream([`data: {"type":"replace","cursor":"c1","value":[1],"truncated":${bad}}\n\n`]),
    })
    await assert.rejects(
      async () => {
        for await (const _ of badFrameView.watch({})) {
          // expect retryable transport error before yielding
        }
      },
      (err: unknown) => err instanceof LiveViewError && err.code === "transport" && err.retryable,
    )
  }
})
