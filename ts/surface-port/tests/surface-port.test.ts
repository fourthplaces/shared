import test from 'node:test';
import assert from 'node:assert/strict';

import {
  SURFACE_PORT_VERSION,
  paletteColorForSlot,
  parseSurfaceAppMessage,
  parseSurfaceHostMessage,
  unwrapSurfacePortEnvelope,
  wrapSurfacePortEnvelope,
  type SurfaceAppMessage,
  type SurfaceHostMessage,
} from '../src/index.ts';

test('parseSurfaceAppMessage validates all 4 App -> Host messages and rejects invalid inputs', () => {
  const valid: SurfaceAppMessage[] = [
    {
      type: 'capabilities',
      v: SURFACE_PORT_VERSION,
      coedit: 'shared',
      supportsFollow: true,
      supportsFocus: true,
    },
    {
      type: 'capabilities',
      v: SURFACE_PORT_VERSION,
      coedit: 'independent',
      supportsFollow: false,
      supportsFocus: false,
    },
    {
      type: 'engagement',
      v: SURFACE_PORT_VERSION,
      engaged: true,
      surfaceId: 'surf_1',
    },
    {
      type: 'activity',
      v: SURFACE_PORT_VERSION,
      summary: 'HeroCard.pc',
      targetId: 'node-hero',
      selectionData: { nodeId: 'node-hero', file: 'HeroCard.pc' },
    },
    {
      type: 'following',
      v: SURFACE_PORT_VERSION,
      targetPrincipalId: 'grant:g_alex',
    },
  ];

  for (const msg of valid) {
    const env = wrapSurfacePortEnvelope(msg, 'surf_1');
    const parsed = unwrapSurfacePortEnvelope(env, parseSurfaceAppMessage);
    assert.deepEqual(parsed, { surfaceId: 'surf_1', message: msg });
  }

  assert.equal(parseSurfaceAppMessage({ type: 'capabilities', v: 2, coedit: 'shared' }), null);
  assert.equal(parseSurfaceAppMessage({ type: 'capabilities', v: 1, coedit: 'unknown' }), null);
  assert.equal(parseSurfaceAppMessage({ type: 'engagement', v: 1, engaged: 'yes' }), null);
  assert.equal(parseSurfaceAppMessage({ type: 'unknown', v: 1 }), null);
});

test('parseSurfaceHostMessage validates both Host -> App messages and rejects empty focus target', () => {
  const valid: SurfaceHostMessage[] = [
    {
      type: 'follow',
      v: SURFACE_PORT_VERSION,
      targetPrincipalId: 'grant:g_alex',
    },
    {
      type: 'follow',
      v: SURFACE_PORT_VERSION,
      targetPrincipalId: null,
    },
    {
      type: 'focus',
      v: SURFACE_PORT_VERSION,
      targetId: 'HeroCard.pc#cta',
      forPrincipalId: 'local',
    },
  ];

  for (const msg of valid) {
    const env = wrapSurfacePortEnvelope(msg, 'surf_1');
    const parsed = unwrapSurfacePortEnvelope(env, parseSurfaceHostMessage);
    assert.deepEqual(parsed, { surfaceId: 'surf_1', message: msg });
  }

  assert.equal(parseSurfaceHostMessage({ type: 'focus', v: 1, targetId: '   ' }), null);
  assert.equal(parseSurfaceHostMessage({ type: 'follow', v: 99, targetPrincipalId: null }), null);
});

test('paletteColorForSlot wraps deterministically across positive and negative slots', () => {
  assert.equal(paletteColorForSlot(0), paletteColorForSlot(8));
  assert.notEqual(paletteColorForSlot(0), paletteColorForSlot(1));
  assert.equal(paletteColorForSlot(-1), paletteColorForSlot(7));
});
