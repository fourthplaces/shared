/**
 * Medium-agnostic 6-message container port (`SurfacePort` v1) between a host canvas
 * (Mothership desktop, Web, or native SwiftUI) and an embedded collaborative surface
 * (Dotwork, multiplayer code editors, research canvases, etc.).
 *
 * Pure data schema + strict runtime parsers with zero DOM or app-specific dependencies.
 */

export const SURFACE_PORT_VERSION = 1 as const;
export const SURFACE_PORT_CHANNEL = 'fourthplaces:surface-port' as const;

export type PrincipalKind = 'human' | 'personal_agent' | 'service_agent';

export type SurfaceCoeditCapability = 'independent' | 'single_driver' | 'shared';

export interface BatonHolder {
  sessionId: string;
  principalId: string;
  label: string;
  kind: PrincipalKind;
  onBehalfOf?: string;
  paletteSlot?: number;
  activityLabel?: string;
  claimedAtMs: number;
  lastInputAtMs: number;
}

export interface NeedsHumanPrompt {
  forPrincipalId?: string;
  reason: string;
  sinceMs: number;
}

export interface BatonSnapshot {
  holder?: BatonHolder | null;
  pausedAgent?: BatonHolder | null;
  needsHuman?: NeedsHumanPrompt | null;
  epoch: number;
}

export interface SurfacePing {
  pingId: number;
  surfaceId: string;
  sessionId: string;
  principalId: string;
  label: string;
  paletteSlot: number;
  normX: number;
  normY: number;
  caption?: string;
  atMs: number;
  expiresAtMs: number;
}

export type SurfaceAppMessage =
  | {
      type: 'capabilities';
      v: typeof SURFACE_PORT_VERSION;
      coedit: SurfaceCoeditCapability;
      supportsFollow: boolean;
      supportsFocus: boolean;
    }
  | {
      type: 'engagement';
      v: typeof SURFACE_PORT_VERSION;
      engaged: boolean;
      surfaceId?: string;
    }
  | {
      type: 'activity';
      v: typeof SURFACE_PORT_VERSION;
      summary?: string;
      targetId?: string;
      interactiveDriver?: string;
      selectionData?: Record<string, unknown>;
    }
  | {
      type: 'following';
      v: typeof SURFACE_PORT_VERSION;
      targetPrincipalId?: string | null;
    };

export type SurfaceHostMessage =
  | {
      type: 'follow';
      v: typeof SURFACE_PORT_VERSION;
      targetPrincipalId?: string | null;
    }
  | {
      type: 'focus';
      v: typeof SURFACE_PORT_VERSION;
      targetId: string;
      forPrincipalId?: string;
    };

export interface SurfacePortEnvelope<M> {
  channel: typeof SURFACE_PORT_CHANNEL;
  surfaceId?: string;
  message: M;
}

export interface SurfacePortHost {
  send(message: SurfaceHostMessage): void;
  dispose(): void;
}

export interface SurfacePortClient {
  send(message: SurfaceAppMessage): void;
  dispose(): void;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function optString(value: unknown): string | undefined {
  if (typeof value !== 'string') return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

export function parseSurfaceAppMessage(raw: unknown): SurfaceAppMessage | null {
  if (!isRecord(raw) || raw.v !== SURFACE_PORT_VERSION || typeof raw.type !== 'string') {
    return null;
  }
  switch (raw.type) {
    case 'capabilities': {
      const coedit =
        raw.coedit === 'shared'
          ? 'shared'
          : raw.coedit === 'single_driver'
            ? 'single_driver'
            : raw.coedit === 'independent'
              ? 'independent'
              : null;
      if (!coedit) return null;
      return {
        type: 'capabilities',
        v: SURFACE_PORT_VERSION,
        coedit,
        supportsFollow: Boolean(raw.supportsFollow),
        supportsFocus: Boolean(raw.supportsFocus),
      };
    }
    case 'engagement': {
      if (typeof raw.engaged !== 'boolean') return null;
      const surfaceId = optString(raw.surfaceId);
      return {
        type: 'engagement',
        v: SURFACE_PORT_VERSION,
        engaged: raw.engaged,
        ...(surfaceId ? { surfaceId } : {}),
      };
    }
    case 'activity': {
      const summary = optString(raw.summary);
      const targetId = optString(raw.targetId);
      const interactiveDriver = optString(raw.interactiveDriver);
      const selectionData = isRecord(raw.selectionData) ? raw.selectionData : undefined;
      return {
        type: 'activity',
        v: SURFACE_PORT_VERSION,
        ...(summary ? { summary } : {}),
        ...(targetId ? { targetId } : {}),
        ...(interactiveDriver ? { interactiveDriver } : {}),
        ...(selectionData ? { selectionData } : {}),
      };
    }
    case 'following': {
      const targetPrincipalId =
        raw.targetPrincipalId === null ? null : optString(raw.targetPrincipalId) ?? null;
      return {
        type: 'following',
        v: SURFACE_PORT_VERSION,
        targetPrincipalId,
      };
    }
    default:
      return null;
  }
}

export function parseSurfaceHostMessage(raw: unknown): SurfaceHostMessage | null {
  if (!isRecord(raw) || raw.v !== SURFACE_PORT_VERSION || typeof raw.type !== 'string') {
    return null;
  }
  switch (raw.type) {
    case 'follow': {
      const targetPrincipalId =
        raw.targetPrincipalId === null ? null : optString(raw.targetPrincipalId) ?? null;
      return {
        type: 'follow',
        v: SURFACE_PORT_VERSION,
        targetPrincipalId,
      };
    }
    case 'focus': {
      const targetId = optString(raw.targetId);
      if (!targetId) return null;
      const forPrincipalId = optString(raw.forPrincipalId);
      return {
        type: 'focus',
        v: SURFACE_PORT_VERSION,
        targetId,
        ...(forPrincipalId ? { forPrincipalId } : {}),
      };
    }
    default:
      return null;
  }
}

export function wrapSurfacePortEnvelope<M>(
  message: M,
  surfaceId?: string,
): SurfacePortEnvelope<M> {
  return {
    channel: SURFACE_PORT_CHANNEL,
    ...(surfaceId ? { surfaceId } : {}),
    message,
  };
}

export function unwrapSurfacePortEnvelope<M>(
  raw: unknown,
  parseMessage: (msg: unknown) => M | null,
): { surfaceId?: string; message: M } | null {
  if (!isRecord(raw) || raw.channel !== SURFACE_PORT_CHANNEL) {
    return null;
  }
  const message = parseMessage(raw.message);
  if (!message) return null;
  const surfaceId = optString(raw.surfaceId);
  return {
    ...(surfaceId ? { surfaceId } : {}),
    message,
  };
}

/** Deterministic shared palette slots (matches `collab_guard::DEFAULT_PALETTE_SIZE = 8`). */
export const DEFAULT_PARTICIPANT_PALETTE = [
  '#5B84A6', // muted slate blue
  '#C67D3B', // warm ochre
  '#3F8B6D', // calm sage
  '#7E6B9B', // muted plum
  '#B8863B', // soft amber
  '#4B8D8B', // muted teal
  '#B46552', // soft terracotta
  '#5E6E9E', // dusty indigo
] as const;

export function paletteColorForSlot(slot: number): string {
  const len = DEFAULT_PARTICIPANT_PALETTE.length;
  const idx = ((Math.trunc(slot) % len) + len) % len;
  return DEFAULT_PARTICIPANT_PALETTE[idx] ?? DEFAULT_PARTICIPANT_PALETTE[0];
}
