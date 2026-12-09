# `@fourthplaces/surface-port`

Zero-dependency TypeScript implementation of the medium-agnostic 6-message `SurfacePort` v1 container protocol, shared multiplayer baton/ping/palette types, and a strict iframe `postMessage` adapter (`./browser`).

Pairs wire-for-wire with [`rust/collab-guard`](../../rust/collab-guard/README.md) and [`SurfacePort.swift`](../../swift/README.md).

## The problem

Embedding collaborative web apps (editors, design canvases, live previews) inside a host workspace canvas via `<iframe>` or Tauri WebViews usually devolves into ad-hoc `postMessage(msg, '*')` hacks:

- **Security holes:** Posting to wildcard `'*'` or forgetting to verify `ev.source` and `ev.origin` lets unrelated frames spoof focus/follow commands or leak activity state.
- **Double cursors & missing presence context:** Without an explicit engagement handshake, both the outer workspace canvas and the inner embedded app render cursors simultaneously.
- **Broken standalone development:** Embedded apps crash or need `if (isInIframe)` branches everywhere when opened directly in a normal browser tab.
- **Color & wire drift:** Participant palette colors and `BatonSnapshot` / `SurfacePing` JSON shapes drift between Rust daemons, Swift hosts, and TypeScript UIs.

`@fourthplaces/surface-port` solves these across two entrypoints:

- **Core protocol (`.` — zero DOM dependencies):**
  - Strictly 6 versioned messages (`v: 1`) on channel `'fourthplaces:surface-port'`:
    - **App → Host (4):** `capabilities`, `engagement`, `activity`, `following`.
    - **Host → App (2):** `follow`, `focus`.
  - Fail-closed runtime validators (`parseSurfaceAppMessage`, `parseSurfaceHostMessage`, `unwrapSurfacePortEnvelope`) that reject wrong versions, invalid discriminants, non-boolean `engaged`, or blank `focus.targetId`.
  - Canonical 8-color `DEFAULT_PARTICIPANT_PALETTE` and `paletteColorForSlot(slot)` matching Rust and Swift identically.
  - Wire-identical TypeScript interfaces for `PrincipalKind`, `SurfaceCoeditCapability`, `BatonHolder`, `NeedsHumanPrompt`, `BatonSnapshot`, and `SurfacePing`.
- **Browser / Tauri iframe adapter (`./browser`):**
  - `createWebSurfacePortHost`: strictly verifies `ev.source === iframe.contentWindow`, `ev.origin === targetOrigin`, channel/version, and `surfaceId`. Never posts to `'*'`.
  - `createWebSurfacePortClient`: resolves trusted parent origin (`options.parentOrigin` → `?parentOrigin=` query param → `document.referrer`, restricted to `http:`, `https:`, `tauri:` schemes), verifies `ev.source === window.parent` and `ev.origin`, and returns a clean **silent no-op** when running standalone (`win.parent === win`).

## How to use it

### Installation & entrypoints

```json
{
  "dependencies": {
    "@fourthplaces/surface-port": "^0.1.0"
  }
}
```

| Entrypoint | Exports |
|---|---|
| `@fourthplaces/surface-port` | `SURFACE_PORT_VERSION`, `SURFACE_PORT_CHANNEL`, `DEFAULT_PARTICIPANT_PALETTE`, `paletteColorForSlot`, `parseSurfaceAppMessage`, `parseSurfaceHostMessage`, `wrapSurfacePortEnvelope`, `unwrapSurfacePortEnvelope`, plus types `PrincipalKind`, `SurfaceCoeditCapability`, `BatonHolder`, `NeedsHumanPrompt`, `BatonSnapshot`, `SurfacePing`, `SurfaceAppMessage`, `SurfaceHostMessage`, `SurfacePortEnvelope`, `SurfacePortHost`, `SurfacePortClient` |
| `@fourthplaces/surface-port/browser` | `createWebSurfacePortHost`, `createWebSurfacePortClient`, `WebSurfacePortHostOptions`, `WebSurfacePortClientOptions` |

## Examples

### 1. Host workspace mounting an embedded collaborative iframe

```ts
import { SURFACE_PORT_VERSION } from "@fourthplaces/surface-port";
import { createWebSurfacePortHost } from "@fourthplaces/surface-port/browser";

const hostPort = createWebSurfacePortHost({
  iframe: iframeElement,
  surfaceId: "surf_design_1",
  targetOrigin: "http://127.0.0.1:4173",
  onMessage: (msg) => {
    switch (msg.type) {
      case "capabilities":
        registerSurfaceMode(msg.coedit, { follow: msg.supportsFollow, focus: msg.supportsFocus });
        break;
      case "engagement":
        setOuterCursorHidden(msg.engaged);
        break;
      case "activity":
        updateCardStatus(msg.summary, msg.selectionData);
        break;
      case "following":
        syncFollowBadge(msg.targetPrincipalId ?? null);
        break;
    }
  },
});

// Command the embedded surface to focus a specific node:
hostPort.send({
  type: "focus",
  v: SURFACE_PORT_VERSION,
  targetId: "HeroCard.pc#cta",
  forPrincipalId: "local",
});

// Clean up listener on unmount:
// hostPort.dispose();
```

### 2. Embedded web app announcing capabilities (with zero-cost standalone fallback)

When opened outside a host iframe, `createWebSurfacePortClient` returns a no-op handle automatically—no conditional host checks needed:

```ts
import { SURFACE_PORT_VERSION } from "@fourthplaces/surface-port";
import { createWebSurfacePortClient } from "@fourthplaces/surface-port/browser";

const port = createWebSurfacePortClient({
  surfaceId: "surf_design_1",
  onMessage: (msg) => {
    if (msg.type === "follow") {
      setFollowPrincipal(msg.targetPrincipalId ?? null);
    } else if (msg.type === "focus") {
      glideCameraTo(msg.targetId);
    }
  },
});

port.send({
  type: "capabilities",
  v: SURFACE_PORT_VERSION,
  coedit: "shared",
  supportsFollow: true,
  supportsFocus: true,
});

// Report active engagement (on click/focus, never passive hover):
port.send({ type: "engagement", v: SURFACE_PORT_VERSION, engaged: true, surfaceId: "surf_design_1" });
```

### 3. Transport-agnostic envelope framing and fail-closed validation

Use the core entrypoint in tests, Web Workers, or non-iframe bridges (such as Tauri IPC or `WKScriptMessageHandler`):

```ts
import {
  SURFACE_PORT_VERSION,
  parseSurfaceAppMessage,
  unwrapSurfacePortEnvelope,
  wrapSurfacePortEnvelope,
} from "@fourthplaces/surface-port";

const envelope = wrapSurfacePortEnvelope(
  {
    type: "activity",
    v: SURFACE_PORT_VERSION,
    summary: "Editing HeroCard padding",
    targetId: "HeroCard.pc#header",
    selectionData: { nodeIds: ["n1", "n2"] },
  },
  "surf_design_1",
);

const decoded = unwrapSurfacePortEnvelope(envelope, parseSurfaceAppMessage);
if (decoded) {
  console.log(decoded.surfaceId, decoded.message.type);
}
```

### 4. Shared editorial participant color lookup matching Rust & Swift

```ts
import { paletteColorForSlot, type BatonSnapshot, type SurfacePing } from "@fourthplaces/surface-port";

function renderBatonBadge(snapshot: BatonSnapshot): string | null {
  if (!snapshot.holder) return null;
  const color = paletteColorForSlot(snapshot.holder.paletteSlot ?? 0);
  return `${snapshot.holder.label} (${color})`;
}

function renderLaserPing(ping: SurfacePing) {
  const color = paletteColorForSlot(ping.paletteSlot);
  return { x: ping.normX, y: ping.normY, color, caption: ping.caption };
}
```

## What it does not do

- **No CRDT/OT document sync or cursor rendering:** Only carries the 6 container-level coordination messages and shared presence/baton types.
- **No cryptographic identity signing:** HMAC `ProxyPrincipal` signing/verification lives in [`rust/collab-guard`](../../rust/collab-guard/README.md).
- **No DOM dependencies in `.`:** Safe to import in Node, Workers, or SSR.
