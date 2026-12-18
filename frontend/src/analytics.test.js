import assert from 'node:assert/strict'
import test from 'node:test'

import {
  analyticsPeriodLabelKey,
  chartTimeLabel,
  customRangeError,
  formatRequestDateTime,
  modelPerformanceRows,
  overviewPeriods,
  periodQuery,
  providerSeriesBuckets,
  rankProviderTraffic,
  rankRoutePerformance,
  routeAggregate,
} from './analytics.ts'

test('request timestamps can use an explicit display timezone', () => {
  assert.equal(
    formatRequestDateTime('2026-12-13T14:25:36Z', 'zh-CN', 'Asia/Shanghai'),
    '12/13 22:25:36',
  )
})

test('formats hourly analytics buckets as local clock time', () => {
  assert.equal(chartTimeLabel('2026-11-13T01:00:00Z', '24 hours', 'en-US', 'UTC'), '01:00')
})

test('formats daily analytics buckets as their UTC month and day', () => {
  assert.equal(chartTimeLabel('2026-11-13T00:00:00Z', '30 days', 'zh-CN', 'UTC'), '11/13')
})

test('daily buckets keep their UTC calendar day in negative-offset timezones', () => {
  // 2026-12-04T00:00:00Z is still December 3rd in Los Angeles; the bucket label
  // must match the overview's UTC date instead of shifting back a day.
  assert.equal(chartTimeLabel('2026-12-04T00:00:00Z', '7 days', 'en-US', 'America/Los_Angeles'), '12/4')
  assert.equal(chartTimeLabel('2026-12-04T00:00:00Z', 'custom', 'en-US', 'America/Los_Angeles', 86400), '12/4')
  assert.equal(chartTimeLabel('2026-12-04T00:00:00Z', 'all', 'en-US', 'America/Los_Angeles', 86400), '12/4')
  // Hourly buckets still show the viewer's local clock.
  assert.equal(chartTimeLabel('2026-12-04T01:00:00Z', 'today', 'en-US', 'America/Los_Angeles', 3600), '17:00')
})

test('keeps an invalid timestamp readable instead of throwing', () => {
  assert.equal(chartTimeLabel('not-a-date', '7 days', 'en-US', 'UTC'), 'not-a-date')
})

test('route health comes from the server-side window aggregate', () => {
  const rows = [
    { route: 'busy', requests: 12, successful: 9, tokens: 480, latency_ms: 120.4 },
    { route: 'steady', requests: 3, successful: 3, tokens: 45, latency_ms: 24.6 },
  ]
  assert.deepEqual(routeAggregate(rows, 'steady'), { requests: 3, latency: 25, tokens: 45, success: '100.00%' })
  assert.deepEqual(routeAggregate(rows, 'busy'), { requests: 12, latency: 120, tokens: 480, success: '75.00%' })
})

test('route health is empty when the aggregate has no row for the route', () => {
  assert.deepEqual(routeAggregate(undefined, 'steady'), { requests: 0, latency: 0, tokens: 0, success: '—' })
  assert.deepEqual(routeAggregate([{ route: 'empty', requests: 0, successful: 0, tokens: 0, latency_ms: 0 }], 'empty'), {
    requests: 0,
    latency: 0,
    tokens: 0,
    success: '—',
  })
})

test('model performance ranks the server aggregate and keeps the top six', () => {
  const rows = [4, 9, 1, 7, 2, 11, 5].map((requests, index) => ({
    model: index === 5 ? 'claude-sonnet' : `model-${index}`,
    requests,
  }))
  const top = modelPerformanceRows(rows)
  assert.deepEqual(top.map((row) => row.requests), [11, 9, 7, 5, 4, 2])
  assert.equal(top.length, 6)
  assert.equal(top[0].model, 'sonnet')
  assert.deepEqual(modelPerformanceRows(undefined), [])
})

test('labels every analytics period, including 90 days and all time', () => {
  assert.equal(analyticsPeriodLabelKey('90 days'), '90d')
  assert.equal(analyticsPeriodLabelKey('all'), 'allTime')
  assert.equal(analyticsPeriodLabelKey('24 hours'), '24h')
  assert.equal(analyticsPeriodLabelKey('unknown'), '30d')
})

test('provider traffic ranks by numeric volume and keeps the full distribution past the preview', () => {
  const providers = ['0', '1,200', '300', '1.5k', '0', '900', '200', '400', '100', '300', '100']
    .map((requests, id) => ({ id, requests }))
  const ranked = rankProviderTraffic(providers)
  assert.deepEqual(ranked.map(({ provider }) => provider.id), [3, 1, 5, 7, 2, 9, 6, 8, 10, 0, 4])
  assert.equal(ranked[0].share, 0.3)
  assert.equal(ranked[8].share, 0.02)
  assert.equal(ranked[10].share, 0)
  assert.equal(providers[0].id, 0)
})

test('provider traffic distinguishes an idle period from an empty catalog', () => {
  assert.deepEqual(rankProviderTraffic([]), [])
  const idle = { id: 1, requests: '0' }
  assert.deepEqual(rankProviderTraffic([idle]), [{ provider: idle, share: null }])
})

test('route performance drops idle routes and ranks the rest by requests', () => {
  const ranked = rankRoutePerformance([
    { id: 1, requests: 3 },
    { id: 2, requests: 0 },
    { id: 3, requests: 12 },
    { id: 4, requests: 1 },
  ])
  assert.deepEqual(ranked.ranked.map((row) => row.id), [3, 1, 4])
  assert.equal(ranked.hasMore, false)
})

test('route performance charts only the top five routes', () => {
  const rows = [6, 1, 9, 4, 2, 7].map((requests, index) => ({ id: index, requests }))
  const ranked = rankRoutePerformance(rows)
  assert.deepEqual(ranked.top.map((row) => row.requests), [9, 7, 6, 4, 2])
  assert.equal(ranked.ranked.length, 6)
  assert.equal(ranked.hasMore, true)
})

test('route performance offers no toggle with exactly five active routes', () => {
  const ranked = rankRoutePerformance([5, 4, 3, 2, 1, 0].map((requests, index) => ({ id: index, requests })))
  assert.equal(ranked.ranked.length, 5)
  assert.equal(ranked.top.length, 5)
  assert.equal(ranked.hasMore, false)
})

test('route performance is empty when every route is idle', () => {
  const ranked = rankRoutePerformance([{ id: 1, requests: 0 }, { id: 2, requests: 0 }])
  assert.deepEqual(ranked.ranked, [])
  assert.deepEqual(ranked.top, [])
  assert.equal(ranked.hasMore, false)
})

test('provider series is zero-filled on the heatmap bucket grid', () => {
  const now = new Date('2026-12-04T12:30:00Z')
  const rows = [
    { time: '2026-12-03T00:00:00Z', provider_id: 1, attempts: 4, successful_attempts: 3 },
    { time: '2026-12-04T00:00:00Z', provider_id: 2, attempts: 9 },
  ]
  const first = providerSeriesBuckets('7 days', rows, 1, now)
  assert.equal(first.length, 8)
  assert.deepEqual(
    first.filter((point) => point.attempts > 0),
    [{ time: '2026-12-03T00:00:00Z', attempts: 4, successful: 3 }],
  )
  // Another provider's rows never leak into this provider's series.
  const second = providerSeriesBuckets('7 days', rows, 2, now)
  assert.deepEqual(
    second.filter((point) => point.attempts > 0),
    [{ time: '2026-12-04T00:00:00Z', attempts: 9, successful: 0 }],
  )
  // An all-time window without rows has no grid to draw.
  assert.deepEqual(providerSeriesBuckets('all', [], 1, now), [])
})

test('the all-time provider grid starts at the oldest bucket of any provider', () => {
  const now = new Date('2026-12-04T12:30:00Z')
  const rows = [
    { time: '2026-12-03T00:00:00Z', provider_id: 1, attempts: 4 },
    { time: '2026-11-30T00:00:00Z', provider_id: 2, attempts: 9 },
  ]
  // Provider 1 has no row before 12-03, yet its grid must still start at the
  // oldest bucket in the window so both sparklines share one x axis.
  const first = providerSeriesBuckets('all', rows, 1, now)
  const second = providerSeriesBuckets('all', rows, 2, now)
  assert.equal(first[0].time, '2026-11-30T00:00:00Z')
  assert.equal(second[0].time, '2026-11-30T00:00:00Z')
  assert.equal(first.length, second.length)
  assert.equal(first.length, 5)
  // A provider with no rows at all still gets the same grid, all zeros.
  const third = providerSeriesBuckets('all', rows, 3, now)
  assert.equal(third.length, first.length)
  assert.deepEqual(third.filter((point) => point.attempts > 0), [])
})

test('the overview range list covers calendar segments and a custom span', () => {
  for (const period of ['today', 'yesterday', 'this week', 'last week', 'this month', 'last month', 'custom']) {
    assert.ok(overviewPeriods.includes(period), period)
    assert.notEqual(analyticsPeriodLabelKey(period), '30d', period)
  }
  assert.equal(analyticsPeriodLabelKey('today'), 'dashPeriodToday')
  assert.equal(analyticsPeriodLabelKey('custom'), 'dashPeriodCustom')
})

test('the period query encodes custom bounds and never sends an invalid custom range', () => {
  assert.equal(periodQuery('7 days'), 'period=7%20days')
  const range = { from: '2026-11-01T00:00:00+00:00', to: '2026-11-08T00:00:00+00:00' }
  assert.equal(periodQuery('custom', range), 'period=custom&from=2026-11-01T00%3A00%3A00%2B00%3A00&to=2026-11-08T00%3A00%3A00%2B00%3A00')
  // A custom period without usable bounds falls back rather than sending a 400.
  assert.equal(periodQuery('custom'), 'period=30%20days')
  assert.equal(periodQuery('custom', { from: 'nope', to: 'later' }), 'period=30%20days')
})

test('the custom-range contract mirrors the gateway: order, span and parseability', () => {
  assert.equal(customRangeError({ from: '2026-11-01T00:00:00Z', to: '2026-11-08T00:00:00Z' }), null)
  assert.equal(customRangeError({ from: '', to: '2026-11-08T00:00:00Z' }), 'bounds')
  assert.equal(customRangeError({ from: '2026-11-08T00:00:00Z', to: '2026-11-01T00:00:00Z' }), 'order')
  assert.equal(customRangeError({ from: '2026-11-08T00:00:00Z', to: '2026-11-08T00:00:00Z' }), 'order')
  assert.equal(customRangeError({ from: '2025-01-01T00:00:00Z', to: '2026-01-03T00:00:00Z' }), 'span')
  assert.equal(customRangeError({ from: '2025-01-01T00:00:00Z', to: '2026-01-02T00:00:00Z' }), null)
  // The gateway parses RFC 3339 (offset required); Date.parse alone is laxer.
  assert.equal(customRangeError({ from: '2026-11-01', to: '2026-11-08' }), 'bounds')
  assert.equal(customRangeError({ from: '2026-11-01T00:00:00', to: '2026-11-08T00:00:00' }), 'bounds')
  // Invalid calendar dates: Date.parse rolls 02-30 over to March, the gateway rejects.
  assert.equal(customRangeError({ from: '2026-02-30T00:00:00Z', to: '2026-03-05T00:00:00Z' }), 'bounds')
  assert.equal(customRangeError({ from: '2026-11-31T00:00:00Z', to: '2026-12-05T00:00:00Z' }), 'bounds')
  assert.equal(customRangeError({ from: '2026-13-01T00:00:00Z', to: '2026-12-05T00:00:00Z' }), 'bounds')
  // RFC 3339 requires the colon in the offset; +0530 parses in V8 but the gateway rejects it.
  assert.equal(customRangeError({ from: '2026-11-01T00:00:00+0530', to: '2026-11-08T00:00:00Z' }), 'bounds')
  // The round-trip compares UTC fields: an offset shifts the calendar day, so
  // 03-01T01:00+02:00 is 02-28T23:00 UTC — the written day need not be the UTC day.
  assert.equal(customRangeError({ from: '2026-03-01T01:00:00+02:00', to: '2026-03-05T00:00:00Z' }), null)
  assert.equal(periodQuery('custom', { from: '2026-11-01', to: '2026-11-08' }), 'period=30%20days')
})

test('the bucket width drives the axis label style when the window echo is known', () => {
  // A calendar `today` window buckets hourly even though its name is not '24 hours'.
  assert.equal(chartTimeLabel('2026-12-05T09:00:00Z', 'today', 'en-US', 'UTC', 3600), '09:00')
  assert.equal(chartTimeLabel('2026-12-05T00:00:00Z', 'custom', 'en-US', 'UTC', 86400), '12/5')
})
