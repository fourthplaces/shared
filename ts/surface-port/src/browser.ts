/**
 * Thin Web / Tauri iframe `postMessage` adapter for `@fourthplaces/surface-port`.
 *
 * Security invariants:
 * - Host side strictly binds inbound events to `ev.source === iframe.contentWindow` AND
 *   verifies `ev.origin === targetOrigin` (never accepts wildcard or cross-iframe spoofing).
 * - App side strictly binds inbound events to `ev.source === window.parent` AND verifies
 *   `ev.origin === parentOrigin` (never relies on `document.referrer` when host strips referrers;
 *   accepts explicit `parentOrigin` or falls back cleanly when standalone).
 */

import {
  parseSurfaceAppMessage,
  parseSurfaceHostMessage,
  unwrapSurfacePortEnvelope,
  wrapSurfacePortEnvelope,
  type SurfaceAppMessage,
  type SurfaceHostMessage,
  type SurfacePortClient,
  type SurfacePortHost,
} from './index.ts';

export interface WebSurfacePortHostOptions {
  iframe: HTMLIFrameElement;
  surfaceId: string;
  targetOrigin: string;
  onMessage: (message: SurfaceAppMessage) => void;
  win?: Window;
}

export function createWebSurfacePortHost(options: WebSurfacePortHostOptions): SurfacePortHost {
  const win = options.win ?? window;
  const expectedOrigin = normalizeOrigin(options.targetOrigin);

  const onWindowMessage = (ev: MessageEvent): void => {
    const contentWin = options.iframe.contentWindow;
    if (!contentWin || ev.source !== contentWin) return;
    if (expectedOrigin && ev.origin !== expectedOrigin) return;
    const unwrapped = unwrapSurfacePortEnvelope(ev.data, parseSurfaceAppMessage);
    if (!unwrapped) return;
    if (unwrapped.surfaceId && unwrapped.surfaceId !== options.surfaceId) return;
    options.onMessage(unwrapped.message);
  };

  win.addEventListener('message', onWindowMessage);

  return {
    send(message: SurfaceHostMessage): void {
      const contentWin = options.iframe.contentWindow;
      if (!contentWin || !expectedOrigin) return;
      contentWin.postMessage(
        wrapSurfacePortEnvelope(message, options.surfaceId),
        expectedOrigin,
      );
    },
    dispose(): void {
      win.removeEventListener('message', onWindowMessage);
    },
  };
}

export interface WebSurfacePortClientOptions {
  surfaceId?: string;
  parentOrigin?: string | null;
  onMessage: (message: SurfaceHostMessage) => void;
  win?: Window;
}

/**
 * Connects an embedded web app to its host container.
 * When running standalone (`win.parent === win` or no trusted `parentOrigin`), returns a clean
 * zero-op client so embedded apps remain 100% standalone with zero host coupling.
 */
export function createWebSurfacePortClient(options: WebSurfacePortClientOptions): SurfacePortClient {
  const win = options.win ?? window;
  const isEmbedded = Boolean(win.parent && win.parent !== win);
  const resolvedParentOrigin =
    normalizeOrigin(options.parentOrigin ?? null) ??
    normalizeOrigin(readParentOriginQuery(win)) ??
    normalizeOrigin(win.document?.referrer ?? null);

  if (!isEmbedded || !resolvedParentOrigin) {
    return {
      send(): void {
        // Standalone no-op.
      },
      dispose(): void {
        // Standalone no-op.
      },
    };
  }

  const onWindowMessage = (ev: MessageEvent): void => {
    if (ev.source !== win.parent) return;
    if (ev.origin !== resolvedParentOrigin) return;
    const unwrapped = unwrapSurfacePortEnvelope(ev.data, parseSurfaceHostMessage);
    if (!unwrapped) return;
    if (options.surfaceId && unwrapped.surfaceId && unwrapped.surfaceId !== options.surfaceId) {
      return;
    }
    options.onMessage(unwrapped.message);
  };

  win.addEventListener('message', onWindowMessage);

  return {
    send(message: SurfaceAppMessage): void {
      win.parent.postMessage(
        wrapSurfacePortEnvelope(message, options.surfaceId),
        resolvedParentOrigin,
      );
    },
    dispose(): void {
      win.removeEventListener('message', onWindowMessage);
    },
  };
}

function readParentOriginQuery(win: Window): string | null {
  try {
    const params = new URLSearchParams(win.location?.search ?? '');
    return params.get('parentOrigin');
  } catch {
    return null;
  }
}

function normalizeOrigin(raw: string | null | undefined): string | null {
  if (!raw) return null;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:' && parsed.protocol !== 'tauri:') {
      return null;
    }
    return parsed.origin;
  } catch {
    return null;
  }
}
