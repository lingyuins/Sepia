// The Overview board's readings, ranking, quotas and saved arrangement, ported from the
// Oh-My-CPA dashboard (apps/web/src/features/dashboard).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import assert from 'node:assert/strict'
import test from 'node:test'

import {
  DEFAULT_OVERVIEW_LAYOUT,
  RECEIPT_KEY_LIMIT,
  changeOf,
  changeTrend,
  costCaption,
  formatChange,
  formatFull,
  formatPerRequest,
  formatPercent,
  formatRateCompact,
  failedRequests,
  formatRateExact,
  formatTokensCompact,
  moveOverviewWidget,
  parseOverviewLayout,
  previousWindow,
  providerActivity,
  providerGroupMetrics,
  quotaBoard,
  rankGroups,
  rankReceiptLines,
  readOverviewPrefs,
  seriesKey,
  setOverviewWidgetHidden,
  shareLabel,
  successRateTone,
  tokenDetail,
  trendColumns,
  trendPoints,
  windowMinutes,
  writeOverviewPrefs,
} from './overview-dashboard.ts'

const now = new Date('2026-12-05T10:30:00Z')
const at = (time, rest) => ({ time, requests: 0, input_tokens: 0, output_tokens: 0, cached_tokens: 0, reasoning_tokens: 0, cost_micros: 0, ...rest })

test('a window has a length in minutes and the one before it; all time spans from its first request', () => {
  const dayWindow = { from: '2026-12-04T10:30:00+00:00', to: '2026-12-05T10:30:00+00:00', bucket_seconds: 3600 }
  assert.equal(windowMinutes(dayWindow, now.getTime()), 1440)
  assert.equal(windowMinutes({ from: '2026-11-05T10:30:00+00:00', to: '2026-12-05T10:30:00+00:00', bucket_seconds: 86400 }, now.getTime()), 43_200)
  assert.equal(windowMinutes(null, now.getTime()), null)
  // All time: no fixed length, but coverage gives the rate a start.
  const all = { from: null, to: null, bucket_seconds: 86400 }
  assert.equal(windowMinutes(all, now.getTime()), null)
  assert.equal(windowMinutes(all, now.getTime(), '2026-12-05T09:30:00+00:00'), 60)
  assert.deepEqual(previousWindow('24 hours', now.getTime(), dayWindow), {
    from: Date.parse('2026-12-03T10:30:00Z'),
    to: Date.parse('2026-12-04T10:30:00Z'),
  })
  assert.equal(previousWindow('all', now.getTime(), all), null)
  // Calendar windows compare against the previous calendar segment.
  assert.deepEqual(previousWindow('today', now.getTime()), {
    from: Date.parse('2026-12-04T00:00:00Z'),
    to: Date.parse('2026-12-05T00:00:00Z'),
  })
  assert.deepEqual(previousWindow('yesterday', now.getTime()), {
    from: Date.parse('2026-12-03T00:00:00Z'),
    to: Date.parse('2026-12-04T00:00:00Z'),
  })
  // 2026-12-05 is a Saturday; this week opened Monday 11-30.
  assert.deepEqual(previousWindow('this week', now.getTime()), {
    from: Date.parse('2026-11-23T00:00:00Z'),
    to: Date.parse('2026-11-30T00:00:00Z'),
  })
  assert.deepEqual(previousWindow('this month', now.getTime()), {
    from: Date.parse('2026-11-01T00:00:00Z'),
    to: Date.parse('2026-12-01T00:00:00Z'),
  })
  assert.deepEqual(previousWindow('last month', now.getTime()), {
    from: Date.parse('2026-10-01T00:00:00Z'),
    to: Date.parse('2026-11-01T00:00:00Z'),
  })
})

test('the trend grid is zero-filled and sums every key into its bucket', () => {
  const analyticsSeries = [{ time: '2026-12-05T09:00:00Z', requests: 4 }, { time: '2026-12-05T10:00:00Z', requests: 1 }]
  const usageSeries = [
    at('2026-12-05T09:00:00Z', { client_key_id: 1, requests: 3, input_tokens: 100, output_tokens: 20, cached_tokens: 50, reasoning_tokens: 5, cost_micros: 300 }),
    at('2026-12-05T09:00:00Z', { client_key_id: 2, requests: 1, input_tokens: 40, output_tokens: 10, cost_micros: 100 }),
    at('2026-12-05T10:00:00Z', { client_key_id: 1, requests: 1, input_tokens: 10, output_tokens: 5, cost_micros: 50 }),
  ]
  const points = trendPoints({ period: '24 hours', now, analyticsSeries, usageSeries, keyId: null })
  assert.equal(points.length, 25)
  assert.deepEqual(points[0], { time: '2026-12-04T10:00:00Z', requests: 0, tokens: 0, input: 0, cacheRead: 0, costMicros: 0 })
  assert.deepEqual(points[23], { time: '2026-12-05T09:00:00Z', requests: 4, tokens: 170, input: 140, cacheRead: 50, costMicros: 400 })
  // Unfiltered request counts are the analytics counts (cancelled included), not the usage rows.
  assert.equal(points[23].requests, analyticsSeries[0].requests)
})

test('a key filter keeps cancelled and active analytics arrivals absent from billable usage', () => {
  const usageSeries = [
    at('2026-12-05T09:00:00Z', { client_key_id: 1, requests: 3, input_tokens: 100 }),
    at('2026-12-05T09:00:00Z', { client_key_id: 2, requests: 5, input_tokens: 40, cost_micros: 7 }),
  ]
  // Analytics is already scoped to key 2: five billable terminal arrivals,
  // one cancelled and one still routing. Usage excludes the last two.
  const analyticsSeries = [{ time: '2026-12-05T09:00:00Z', requests: 7 }]
  const points = trendPoints({ period: '24 hours', now, analyticsSeries, usageSeries, keyId: 2 })
  assert.deepEqual(points[23], { time: '2026-12-05T09:00:00Z', requests: 7, tokens: 40, input: 40, cacheRead: 0, costMicros: 7 })
  const none = trendPoints({ period: '24 hours', now, analyticsSeries: [], usageSeries, keyId: 9 })
  assert.deepEqual(none[23], { time: '2026-12-05T09:00:00Z', requests: 0, tokens: 0, input: 0, cacheRead: 0, costMicros: 0 })
})

test('token detail totals input and output', () => {
  assert.deepEqual(tokenDetail({ requests: 1, successful: 1, input_tokens: 100, output_tokens: 20, cached_tokens: 50, reasoning_tokens: 5, cost_micros: 1 }), {
    total: 120,
    input: 100,
    output: 20,
    cacheRead: 50,
    reasoning: 5,
  })
})

test('a change is new traffic, a ratio, or nothing to compare against', () => {
  assert.deepEqual(changeOf(5, 0), { kind: 'new' })
  assert.deepEqual(changeOf(0, 0), { kind: 'none' })
  assert.deepEqual(changeOf(5, null), { kind: 'none' })
  assert.deepEqual(changeOf(112, 100), { kind: 'change', change: 0.12 })
  assert.equal(changeTrend({ kind: 'change', change: 0.12 }), 'up')
  assert.equal(changeTrend({ kind: 'change', change: -0.055 }), 'down')
  assert.equal(changeTrend({ kind: 'change', change: 0.0001 }), undefined)
  assert.equal(changeTrend({ kind: 'new' }), undefined)
})

test('a change prints one decimal, none from a hundred percent, and nothing below 0.05%', () => {
  assert.equal(formatChange(0.1234), '+12.3%')
  assert.equal(formatChange(-0.055), '−5.5%')
  assert.equal(formatChange(4.69), '+469%')
  assert.equal(formatChange(-0.0001), '0%')
})

test('dashboard figures print in the dashboard styles', () => {
  assert.equal(formatTokensCompact(5_700_000), '5.7M')
  assert.equal(formatTokensCompact(652_900), '652.9K')
  assert.equal(formatTokensCompact(999), '999')
  assert.equal(formatFull(5_700_000), '5,700,000')
  assert.equal(formatRateCompact(3958), '3.96K')
  assert.equal(formatRateCompact(0.232), '0.23')
  assert.equal(formatRateExact(0.232), '0.232')
  assert.equal(formatRateExact(14.5), '14.5')
  assert.equal(formatRateExact(null), '—')
  assert.equal(formatPercent(0.599), '59.9%')
  assert.equal(formatPercent(1), '100%')
  assert.equal(formatPercent(null), '—')
  assert.equal(formatPerRequest(30_000), '$0.03')
  assert.equal(formatPerRequest(1_000_000), '$1.00')
  assert.equal(formatPerRequest(2), '<$0.01')
})

test('the cost caption depends on whether anything ran, what it cost and the pricing coverage', () => {
  assert.deepEqual(costCaption(8_380_000, 334), { kind: 'per_request', perRequestMicros: 25_089.82035928144, priced: null, total: 334 })
  assert.deepEqual(costCaption(0, 5), { kind: 'unpriced' })
  assert.deepEqual(costCaption(500, 0), { kind: 'empty' })
  // With coverage: the average spans the priced requests only.
  assert.deepEqual(costCaption(900, 3, 3), { kind: 'per_request', perRequestMicros: 300, priced: 3, total: 3 })
  assert.deepEqual(costCaption(900, 4, 3), { kind: 'partial', priced: 3, total: 4 })
  assert.deepEqual(costCaption(0, 4, 0), { kind: 'unpriced' })
  // A fully priced window that cost nothing still reports its coverage.
  assert.deepEqual(costCaption(0, 2, 2), { kind: 'per_request', perRequestMicros: 0, priced: 2, total: 2 })
})

test('groups rank by tokens, merge one client family, and fold the tail', () => {
  const model = (name, input, requests = 1, cost = 0) => ({ model: name, requests, successful: requests, input_tokens: input, output_tokens: 0, cached_tokens: 0, reasoning_tokens: 0, cost_micros: cost })
  const ranked = rankGroups(
    [model('a', 60, 1, 9), model('b', 20, 3, 5), model('c', 10), model('d', 5), model('e', 2), model('f', 1, 2), model('g', 0), model('', 0)],
    'model',
    { folded: 'OTHER', unnamed: 'NONAME' },
  )
  assert.deepEqual(ranked.map((group) => group.label), ['a', 'b', 'c', 'd', 'e', 'OTHER'])
  assert.deepEqual(ranked[5], { key: 'folded', label: 'OTHER', tokens: 1, requests: 4, costMicros: 0, folded: true })
  assert.deepEqual(ranked[0], { key: 'a', label: 'a', tokens: 60, requests: 1, costMicros: 9, folded: false })
  assert.equal(seriesKey(ranked[0]), 'named:a')
  assert.equal(seriesKey(ranked[5]), 'folded')

  const client = (client, input) => ({ client, requests: 1, successful: 1, input_tokens: input, output_tokens: 0, cached_tokens: 0, reasoning_tokens: 0, cost_micros: 0 })
  const clients = rankGroups(
    [client('curl/8.1.2', 30), client('curl/7.0', 12), client('opencode/1.0', 48), client('', 3)],
    'client',
    { folded: 'OTHER', unnamed: 'NONAME' },
  )
  assert.deepEqual(clients.map((group) => [group.label, group.tokens]), [['OpenCode', 48], ['curl', 42], ['NONAME', 3]])
  assert.deepEqual(rankGroups(undefined, 'model', { folded: 'x', unnamed: 'y' }), [])
})

test('trend columns put each bucket on the grid, in rank order, with unknown labels in the fold', () => {
  const analyticsSeries = [{ time: '2026-12-05T09:00:00Z', requests: 2 }]
  const points = trendPoints({ period: '24 hours', now, analyticsSeries, usageSeries: [], keyId: null })
  const token = (time, name, input) => at(time, { model: name, input_tokens: input, requests: 1 })
  const groups = [
    { key: 'a', label: 'a', tokens: 60, requests: 1, costMicros: 0, folded: false },
    { key: 'b', label: 'b', tokens: 20, requests: 1, costMicros: 0, folded: false },
    { key: 'folded', label: 'OTHER', tokens: 1, requests: 2, costMicros: 0, folded: true },
  ]
  const values = trendColumns(groups, [token('2026-12-05T09:00:00Z', 'b', 5), at('2026-12-05T09:00:00Z', { model: 'b', input_tokens: 5, output_tokens: 0 }), token('2026-12-05T09:00:00Z', 'zz', 100), token('2026-12-05T09:00:00Z', '', 100), token('2026-12-05T10:00:00Z', 'a', 3), token('1999-01-01T00:00:00Z', 'a', 1000)], points, 'model', 'NONAME')
  assert.equal(values.length, 25)
  assert.deepEqual(values[23], [0, 10, 200])
  assert.deepEqual(values[24], [3, 0, 0])
  assert.deepEqual(values[22], [0, 0, 0])
  assert.equal(shareLabel(25, 100), '25%')
  assert.equal(shareLabel(0, 0), '—')
})

test('receipt lines rank by spend, then volume, and fold past the limit', () => {
  const lines = [
    { label: 'cheap', requests: 9, tokens: 0, costMicros: 1 },
    { label: 'dear', requests: 1, tokens: 0, costMicros: 50 },
    { label: 'busy', requests: 20, tokens: 0, costMicros: 50 },
  ]
  const ranked = rankReceiptLines(lines, 2)
  assert.deepEqual(ranked.top.map((line) => line.label), ['busy', 'dear'])
  assert.deepEqual(ranked.rest.map((line) => line.label), ['cheap'])
  assert.equal(lines[0].label, 'cheap')
  assert.equal(RECEIPT_KEY_LIMIT, 8)
})

test('the quota board orders keys by urgency and counts the fleet', () => {
  const keys = [
    { id: 1, name: 'alpha', enabled: true, token_limit: 1000, max_amount_micros: 0, expires_at: null },
    { id: 2, name: 'beta', enabled: true, token_limit: 0, max_amount_micros: 500, expires_at: null },
    { id: 3, name: 'off', enabled: false, token_limit: 0, max_amount_micros: 0, expires_at: null },
    { id: 4, name: 'old', enabled: true, token_limit: 0, max_amount_micros: 0, expires_at: '2026-01-01T00:00:00Z' },
  ]
  const usage = {
    1: { token_limit_used: 1200, amount_used_today_micros: 0 },
    2: { token_limit_used: 0, amount_used_today_micros: 125 },
  }
  const board = quotaBoard(keys, usage, Date.parse('2026-06-01T00:00:00Z'))
  assert.deepEqual(board.rows.map((row) => [row.name, row.state]), [['old', 'expired'], ['alpha', 'blocked'], ['beta', 'serving']])
  assert.deepEqual(board.rows[2].slots, [{ kind: 'daily', remaining: 75, used: 125, limit: 500 }])
  assert.deepEqual(board.rows[0].slots, [{ kind: 'unlimited' }])
  assert.deepEqual({ serving: board.serving, blocked: board.blocked, disabled: board.disabled }, { serving: 1, blocked: 2, disabled: 1 })
})

test('a key whose usage read has not arrived is unread, never shown as full', () => {
  const board = quotaBoard([{ id: 1, name: 'alpha', enabled: true, token_limit: 1000, max_amount_micros: 0, expires_at: null }], {}, 0)
  assert.equal(board.rows[0].state, 'unread')
  assert.deepEqual(board.rows[0].slots, [{ kind: 'tokens', remaining: null, used: null, limit: 1000 }])
  assert.equal(board.serving, 0)
})

test('a nearly spent quota stays serving until the raw counter reaches the limit', () => {
  // 99.6% used rounds the displayed remaining to 0, but the gateway still
  // serves requests that fit: blocked must compare the raw counters.
  const keys = [{ id: 1, name: 'alpha', enabled: true, token_limit: 1000, max_amount_micros: 0, expires_at: null }]
  const near = quotaBoard(keys, { 1: { token_limit_used: 996, amount_used_today_micros: 0 } }, 0)
  assert.equal(near.rows[0].state, 'serving')
  assert.equal(near.rows[0].slots[0].remaining, 0)
  const spent = quotaBoard(keys, { 1: { token_limit_used: 1000, amount_used_today_micros: 0 } }, 0)
  assert.equal(spent.rows[0].state, 'blocked')
})

test('a provider strip scales each bucket against the row own peak and carries its own verdict', () => {
  const rows = [
    { time: '2026-12-05T09:00:00Z', provider_id: 1, attempts: 9, successful_attempts: 9 },
    { time: '2026-12-05T10:00:00Z', provider_id: 1, attempts: 1, successful_attempts: 0 },
    { time: '2026-12-05T09:00:00Z', provider_id: 2, attempts: 100 },
  ]
  const blocks = providerActivity('24 hours', rows, 1, now)
  assert.equal(blocks.length, 25)
  assert.deepEqual(blocks.slice(23), [
    { time: '2026-12-05T09:00:00Z', attempts: 9, successful: 9, fill: 1, tone: 'success', failedShare: 0 },
    { time: '2026-12-05T10:00:00Z', attempts: 1, successful: 0, fill: 1 / 3, tone: 'danger', failedShare: 1 },
  ])
  assert.deepEqual(providerActivity('24 hours', rows, 3, now)[23], { time: '2026-12-05T09:00:00Z', attempts: 0, successful: 0, fill: 0, tone: 'neutral', failedShare: 0 })
})

test('failed requests exclude cancelled and in-flight rows', () => {
  assert.equal(failedRequests({ requests: 10, successful: 6, failed: 2, cancelled: 1, in_flight: 1 }), 2)
  // A gateway without the explicit breakdown still removes reported categories.
  assert.equal(failedRequests({ requests: 10, successful: 6, cancelled: 2, in_flight: 1 }), 1)
  assert.equal(failedRequests({ requests: 3, successful: 3 }), 0)
})

test('a success rate reads on the one published band', () => {
  assert.equal(successRateTone(null), 'neutral')
  assert.equal(successRateTone(0.8), 'success')
  assert.equal(successRateTone(0.799), 'warn')
  assert.equal(successRateTone(0.5), 'warn')
  assert.equal(successRateTone(0.499), 'danger')
})

test('a stored arrangement is trusted only when every widget is listed once', () => {
  assert.deepEqual(parseOverviewLayout(JSON.parse(JSON.stringify(DEFAULT_OVERVIEW_LAYOUT))), DEFAULT_OVERVIEW_LAYOUT)
  assert.equal(parseOverviewLayout([...DEFAULT_OVERVIEW_LAYOUT].slice(1)), undefined)
  assert.equal(parseOverviewLayout(DEFAULT_OVERVIEW_LAYOUT.map((item, index) => (index === 1 ? { ...item, id: 'requests' } : item))), undefined)
  assert.equal(parseOverviewLayout(DEFAULT_OVERVIEW_LAYOUT.map((item, index) => (index === 1 ? { ...item, id: 'nope' } : item))), undefined)
  assert.equal(parseOverviewLayout('nope'), undefined)
  assert.deepEqual(parseOverviewLayout(DEFAULT_OVERVIEW_LAYOUT.map((item, index) => (index === 1 ? { id: item.id } : item)))?.[1], { id: 'tokens', hidden: false })
})

test('moving a widget steps past hidden ones and never leaves the edge', () => {
  const hidden = setOverviewWidgetHidden(DEFAULT_OVERVIEW_LAYOUT, 'rpm', true)
  assert.equal(hidden[2].hidden, true)
  const moved = moveOverviewWidget(hidden, 'cache_rate', -1)
  assert.deepEqual(moved.slice(2, 5).map((item) => item.id), ['rpm', 'cache_rate', 'tpm'])
  assert.equal(moved[2].hidden, true)
  // The arrangement editor also moves hidden widgets.
  assert.deepEqual(moveOverviewWidget(hidden, 'rpm', -1, true).slice(0, 3).map((item) => item.id), ['requests', 'rpm', 'tokens'])
  assert.equal(moveOverviewWidget(DEFAULT_OVERVIEW_LAYOUT, 'requests', -1), DEFAULT_OVERVIEW_LAYOUT)
  assert.equal(moveOverviewWidget(hidden, 'rpm', 1), hidden)
})

test('board preferences round-trip and fall back when the browser hands back junk', () => {
  const store = new Map()
  const storage = { getItem: (key) => store.get(key) ?? null, setItem: (key, value) => { store.set(key, String(value)) } }
  assert.deepEqual(readOverviewPrefs(storage), { period: '30 days', range: null, compare: true, layout: DEFAULT_OVERVIEW_LAYOUT })
  assert.equal(writeOverviewPrefs({ period: '7 days', range: null, compare: false, layout: setOverviewWidgetHidden(DEFAULT_OVERVIEW_LAYOUT, 'cost', true) }, storage), true)
  const read = readOverviewPrefs(storage)
  assert.equal(read.period, '7 days')
  assert.equal(read.compare, false)
  assert.equal(read.layout[5].hidden, true)
  store.set('sepia.overview.v1', '{not json')
  assert.equal(readOverviewPrefs(storage).period, '30 days')
  // Calendar periods are remembered; a custom period needs valid bounds.
  store.set('sepia.overview.v1', JSON.stringify({ period: 'today', compare: 'yes', layout: [] }))
  assert.deepEqual(readOverviewPrefs(storage), { period: 'today', range: null, compare: true, layout: DEFAULT_OVERVIEW_LAYOUT })
  const range = { from: '2026-11-01T00:00:00.000Z', to: '2026-11-08T00:00:00.000Z' }
  store.set('sepia.overview.v1', JSON.stringify({ period: 'custom', range }))
  assert.equal(readOverviewPrefs(storage).period, 'custom')
  assert.deepEqual(readOverviewPrefs(storage).range, range)
  store.set('sepia.overview.v1', JSON.stringify({ period: 'custom', range: { from: 'nope', to: 'later' } }))
  assert.equal(readOverviewPrefs(storage).period, '30 days')
  assert.equal(readOverviewPrefs(storage).range, null)
})

test('provider group health weights true attempt success and latency samples', () => {
  const rows = [
    { provider_id: 1, requests: 999, successful_requests: 999, attempts: 1998, successful_attempts: 1998, latency_ms: 100 },
    { provider_id: 2, requests: 1, successful_requests: 0, attempts: 1, successful_attempts: 0, latency_ms: 1000 },
    { provider_id: 3, requests: 1000, successful_requests: 0, attempts: 1000, successful_attempts: 0, latency_ms: 10000 },
  ]
  // Request-level success would be 999/1000; health reads the successful
  // attempts over all attempts instead.
  assert.deepEqual(providerGroupMetrics([1, 2], rows), { requests: 1000, success: 1998 / 1999, latency: 100.45022511255628 })
  assert.deepEqual(providerGroupMetrics([9], rows), { requests: 0, success: null, latency: null })
  assert.deepEqual(providerGroupMetrics([1], undefined), { requests: 0, success: null, latency: null })
})
