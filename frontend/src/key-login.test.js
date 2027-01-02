import test from 'node:test'
import * as React from 'react'
import assert from 'node:assert/strict'
import * as icons from 'lucide-react'
import * as analytics from './analytics.ts'
import { ApiError } from './api.ts'
import { translations } from './i18n.ts'
import * as heatmap from './overview-heatmap.ts'
import * as keyLogin from './key-login.ts'
import { jsxRuntime, label, loadModule, mountProbe, nodes } from './react-probe.js'
import * as status from './status.ts'
import { resolveThemeMode } from './theme.ts'
import { translate } from './translation.ts'
import * as usage from './usage.ts'

const { keyExpiry, keyPanelRequest, keySeriesBuckets, limitProgress, readStoredKey, storeKey, clearStoredKey, handleKeyRestoreError, readKeyPanelExtras } = keyLogin

const DAY = 86_400_000

/** Mounts the key panel over one gateway answer; the panel's own extra reads resolve empty. */
async function panelView(t, details, apiOverride) {
  const keySession = {
    key: { id: 1, name: 'Sample', models: ['*'], expires_at: null, token_limit: 0, max_amount_micros: 0, rpm: 0, tpm: 0 },
    usage: { requests: 0, successful: 0, input_tokens: 0, output_tokens: 0, cost_micros: 0, avg_first_byte_ms: null, last_active: null, retention_days: 0 },
    quota: { token_limit_used: 0, amount_used_today_micros: 0, rpm_used: 0, tpm_used: 0 },
    ...details,
  }
  const workspace = {
    useWorkspace: () => ({ keySession, settings: { themeMode: 'dark' } }),
    useLocale: () => 'en-US',
    useTranslation: () => (key, args) => translate(translations, 'English', key, args),
  }
  const api = apiOverride ?? (async (path) => path.includes('/requests')
    ? { requests: [] }
    : { period: '24 hours', window: { from: '2027-01-01T00:00:00Z', to: '2027-01-02T00:00:00Z', bucket_seconds: 3600 }, series: [] })
  const { KeyPanel } = loadModule('./components/KeyPanel.tsx', {
    'react/jsx-runtime': jsxRuntime, 'lucide-react': icons, '../api': { ApiError, api }, '../analytics': analytics,
    '../key-login': keyLogin, '../overview-heatmap': heatmap, '../status': status, '../theme': { resolveThemeMode, systemPrefersLight: () => false },
    '../usage': usage, '../workspace': workspace, './GatewayGate': { LanguagePicker: () => null }, './Sparkline': { Sparkline: () => null },
    './UI': { StatusBadge: () => null },
  }, { setInterval, clearInterval })
  return mountProbe(t, KeyPanel)
}

test('key panel extras preserve the successful trend when recent requests fail', async () => {
  const result = await readKeyPanelExtras(async (path) => {
    if (path.includes('/requests')) throw new Error('recent failed')
    return { period: '7 days', window: { from: '2026-12-25T00:00:00Z', to: '2027-01-01T00:00:00Z', bucket_seconds: 21600 }, series: [{ time: '2026-12-28T00:00:00Z', requests: 1, input_tokens: 250, output_tokens: 50, cost_micros: 100 }] }
  }, 'test-key', '7 days')
  assert.equal(result.requests, undefined)
  assert.equal(result.usage.period, '7 days')
  assert.equal(result.usage.series[0].input_tokens + result.usage.series[0].output_tokens, 300)
  assert.equal(result.errors.length, 1)
})

test('the panel lists each per-model limit as used this minute / limit', async (t) => {
  const panel = await panelView(t, { model_quotas: [{ model: 'sample-a', rpm: 2, tpm: 0, rpm_used: 2, tpm_used: 1234 }] })
  const limitsTable = nodes(panel.current()).find((node) => node.type === 'table' && node.props['aria-labelledby'] === 'key-model-limits')
  assert.match(label(limitsTable), /Model RPM TPM sample-a 2 \/ 2 1,234 \/ Unlimited/)
})

test('the panel has no per-model limits section while the key policy sets none', async (t) => {
  const panel = await panelView(t, { model_quotas: [] })
  assert.equal(nodes(panel.current()).some((node) => node.props['aria-labelledby'] === 'key-model-limits'), false)
  assert.doesNotMatch(label(panel.current()), /Per-model limits/)
})

function fakeStorage() {
  const rows = new Map()
  return {
    getItem: (name) => rows.get(name) ?? null,
    setItem: (name, value) => { rows.set(name, String(value)) },
    removeItem: (name) => { rows.delete(name) },
  }
}

test('a tab keeps the key it signed in with until the tab closes', () => {
  assert.equal(readStoredKey(undefined), '')
  const storage = fakeStorage()
  assert.equal(readStoredKey(storage), '')
  storeKey('sk-tab-key', storage)
  assert.equal(readStoredKey(storage), 'sk-tab-key')
  clearStoredKey(storage)
  assert.equal(readStoredKey(storage), '')
  // Storage that cannot be read or written never breaks signing in.
  const broken = { getItem() { throw new Error('blocked') }, setItem() { throw new Error('blocked') }, removeItem() { throw new Error('blocked') } }
  assert.equal(readStoredKey(broken), '')
  assert.doesNotThrow(() => storeKey('sk-key', broken))
  assert.doesNotThrow(() => clearStoredKey(broken))
})

test('a rejected key is forgotten instead of offering to retry it', () => {
  for (const status of [401, 403]) {
    const storage = fakeStorage()
    storeKey('sk-tab-key', storage)
    assert.equal(handleKeyRestoreError(new ApiError('rejected', status), storage), null)
    assert.equal(readStoredKey(storage), '')
  }
})

test('a rate-limited restore keeps the key and names the limit even without a gateway code', () => {
  for (const code of ['key_login_blocked', undefined]) {
    const storage = fakeStorage()
    storeKey('sk-tab-key', storage)
    assert.equal(handleKeyRestoreError(new ApiError('blocked', 429, code), storage), 'keyLoginBlocked')
    assert.equal(readStoredKey(storage), 'sk-tab-key')
  }
})

test('a failed panel read keeps the key for retry and never displays the exception', () => {
  for (const cause of [new ApiError('private gateway detail', 500), new TypeError('network detail')]) {
    const storage = fakeStorage()
    storeKey('sk-tab-key', storage)
    assert.equal(handleKeyRestoreError(cause, storage), 'keyPanelRestoreFailed')
    assert.equal(readStoredKey(storage), 'sk-tab-key')
  }
})

test('the key panel request carries the key as its credential', () => {
  const request = keyPanelRequest('  sk-panel-key  ')
  assert.deepEqual(request.headers, { authorization: 'Bearer sk-panel-key' })
})

test('a key expiry counts whole days and knows when it has passed', () => {
  const now = Date.parse('2026-12-29T10:00:00Z')
  assert.deepEqual(keyExpiry(null, now), { at: null, daysLeft: null, expired: false })
  assert.deepEqual(keyExpiry('not a date', now), { at: null, daysLeft: null, expired: false })
  const soon = keyExpiry('2026-12-29T14:00:00Z', now)
  assert.equal(soon.expired, false)
  assert.equal(soon.daysLeft, 1)
  assert.equal(soon.at?.toISOString(), '2026-12-29T14:00:00.000Z')
  assert.equal(keyExpiry('2026-12-31T10:00:01Z', now).daysLeft, 3)
  const passed = keyExpiry('2026-12-28T10:00:00Z', now)
  assert.equal(passed.expired, true)
  assert.equal(passed.daysLeft, -1)
})

test('a limit shows how much of it is used and none of it while it is off', () => {
  assert.equal(limitProgress(50, 0), null)
  assert.equal(limitProgress(0, 200), 0)
  assert.equal(limitProgress(50, 200), 25)
  assert.equal(limitProgress(500, 200), 100)
  assert.equal(limitProgress(-5, 200), 0)
})

test('the key trend zero-fills the gateway\'s sparse buckets on its own window grid', () => {
  const now = new Date('2026-12-31T10:30:00Z')
  const response = {
    period: '24 hours',
    window: { from: '2026-12-30T10:00:00Z', to: '2026-12-31T10:00:00Z', bucket_seconds: 3600 },
    series: [
      { time: '2026-12-31T09:00:00Z', requests: 2, input_tokens: 100, output_tokens: 40, cost_micros: 250 },
      // Rows arrive in gateway order, not grid order; a row outside the
      // window is not drawn.
      { time: '2026-12-29T09:00:00Z', requests: 5, input_tokens: 500, output_tokens: 500, cost_micros: 500 },
      { time: '2026-12-30T10:00:00Z', requests: 1, input_tokens: 10, output_tokens: 5, cost_micros: 20 },
    ],
  }
  const buckets = keySeriesBuckets(response, now)
  assert.equal(buckets.length, 24)
  assert.deepEqual(buckets[0], { time: '2026-12-30T10:00:00Z', requests: 1, tokens: 15, cost_micros: 20 })
  assert.deepEqual(buckets[1], { time: '2026-12-30T11:00:00Z', requests: 0, tokens: 0, cost_micros: 0 })
  assert.deepEqual(buckets[23], { time: '2026-12-31T09:00:00Z', requests: 2, tokens: 140, cost_micros: 250 })
  const totals = buckets.reduce(
    (sum, bucket) => ({ requests: sum.requests + bucket.requests, tokens: sum.tokens + bucket.tokens, cost: sum.cost + bucket.cost_micros }),
    { requests: 0, tokens: 0, cost: 0 },
  )
  assert.deepEqual(totals, { requests: 3, tokens: 155, cost: 270 })
})

test('a daily window keeps one bucket per UTC day', () => {
  const now = new Date('2026-12-31T10:30:00Z')
  const response = {
    period: '7 days',
    window: { from: '2026-12-24T00:00:00Z', to: '2026-12-31T00:00:00Z', bucket_seconds: 86400 },
    series: [{ time: '2026-12-25T00:00:00Z', requests: 3, input_tokens: 30, output_tokens: 12, cost_micros: 90 }],
  }
  const buckets = keySeriesBuckets(response, now)
  assert.equal(buckets.length, 7)
  assert.deepEqual(buckets[0], { time: '2026-12-24T00:00:00Z', requests: 0, tokens: 0, cost_micros: 0 })
  assert.deepEqual(buckets[1], { time: '2026-12-25T00:00:00Z', requests: 3, tokens: 42, cost_micros: 90 })
  assert.equal(buckets[6].time, '2026-12-30T00:00:00Z')
})

test('a key without traffic reads an all-zero grid, never fabricated volume', () => {
  const now = new Date('2026-12-31T10:30:00Z')
  const empty = {
    period: '24 hours',
    window: { from: '2026-12-30T10:00:00Z', to: '2026-12-31T10:00:00Z', bucket_seconds: 3600 },
    series: [],
  }
  const quiet = (buckets) => buckets.every((bucket) => bucket.requests === 0 && bucket.tokens === 0 && bucket.cost_micros === 0)
  // The gateway's window echo bounds the grid exclusively: 24 hourly buckets.
  const bounded = keySeriesBuckets(empty, now)
  assert.equal(bounded.length, 24)
  assert.ok(quiet(bounded))
  // Without a response the legacy sliding grid keeps both ends: 25 buckets,
  // the last the hour the clock is in.
  for (const response of [null, undefined]) {
    const buckets = keySeriesBuckets(response, now)
    assert.equal(buckets.length, 25)
    assert.ok(quiet(buckets))
    assert.equal(buckets[24].time, '2026-12-31T10:00:00Z')
  }
})
