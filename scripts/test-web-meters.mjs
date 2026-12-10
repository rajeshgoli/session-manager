// Left-rail usage meters unit tests (spec docs/specs/2743_agy_support.html G.3).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';

const vendor = new URL('../crates/sm-server/src/web/vendor/', import.meta.url);
const vendorMap = {
  preact: new URL('preact.module.js', vendor).href,
  'preact/hooks': new URL('hooks.module.js', vendor).href,
  htm: new URL('htm.module.js', vendor).href,
};

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (vendorMap[specifier]) return { url: vendorMap[specifier], shortCircuit: true };
    return nextResolve(specifier, context);
  },
});

const { usageRows } = await import('../crates/sm-server/src/web/meters.js');

const NOW = Date.parse('2026-12-06T19:25:00Z');

test('usageRows omits Agy row when no agy meters are present', () => {
  const rows = usageRows({
    meters: [
      {
        provider: 'claude',
        account_key: 'claude:a',
        label: null,
        window: 'week',
        scope: null,
        percent: 25,
        resets_at: '2026-12-13T19:00:00Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
    ],
  }, NOW);
  assert.deepEqual(rows.map((r) => r.provider), ['claude', 'codex']);
});

test('usageRows renders Agy below Claude and Codex with Gemini Week and untouched 0% Claude (3P) week', () => {
  const rows = usageRows({
    meters: [
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'week',
        scope: null,
        percent: 12.6,
        resets_at: '2026-12-13T19:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'five_hour',
        scope: null,
        percent: 11.5,
        resets_at: '2026-12-07T00:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'week',
        scope: '3P',
        percent: 0,
        resets_at: '2026-12-13T19:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
    ],
  }, NOW);

  assert.deepEqual(rows.map((r) => [r.provider, r.label]), [
    ['claude', 'Claude'],
    ['codex', 'Codex'],
    ['agy', 'Agy'],
  ]);
  const agy = rows[2];
  assert.deepEqual(
    agy.windows.map((w) => [w.short, w.text]),
    [
      ['Week', '13%'],
      ['Claude', '0%'],
    ],
  );
  assert.match(agy.windows[1].title, /resets 7d after first use/);
});

test('usageRows shows Agy 5 hours when >= 60% and scoped 3P once used', () => {
  const rows = usageRows({
    meters: [
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'week',
        scope: null,
        percent: 22.0,
        resets_at: '2026-12-13T19:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'five_hour',
        scope: null,
        percent: 64.0,
        resets_at: '2026-12-07T00:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'week',
        scope: '3P',
        percent: 15.0,
        resets_at: '2026-12-13T19:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
      {
        provider: 'agy',
        account_key: 'agy:inst-1',
        label: null,
        window: 'five_hour',
        scope: '3P',
        percent: 62.0,
        resets_at: '2026-12-07T00:18:12Z',
        observed_at: '2026-12-06T19:20:00Z',
        pace: null,
      },
    ],
  }, NOW);

  const agy = rows[2];
  assert.deepEqual(
    agy.windows.map((w) => [w.short, w.text]),
    [
      ['5 hours', '64%'],
      ['Week', '22%'],
      ['Claude 5h', '62%'],
      ['Claude', '15%'],
    ],
  );
});
