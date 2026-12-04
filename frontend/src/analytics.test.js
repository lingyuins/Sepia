import assert from 'node:assert/strict'
import test from 'node:test'

import {
  analyticsPeriodLabelKey,
  chartTimeLabel,
  modelPerformanceRows,
  periodDelta,
  providerSeriesBuckets,
  rankRoutePerformance,
  routeAggregate,
  sparklinePoints,
} from './analytics.ts'

test('formats hourly analytics buckets as local clock time', () => {
  assert.equal(chartTimeLabel('2026-11-13T01:00:00Z', '24 hours', 'en-US', 'UTC'), '01:00')
})

test('formats daily analytics buckets as local month and day', () => {
  assert.equal(chartTimeLabel('2026-11-13T00:00:00Z', '30 days', 'zh-CN', 'UTC'), '11/13')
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

test('period delta reports the change against the previous window', () => {
  assert.equal(periodDelta(120, 100), '+20.0%')
  assert.equal(periodDelta(80, 100), '−20.0%')
  assert.equal(periodDelta(100, 100), '0%')
  assert.equal(periodDelta(0, 0), '—')
  // An all-time window has no previous window at all.
  assert.equal(periodDelta(10, null), '—')
  assert.equal(periodDelta(10, undefined), '—')
  // A previous window without traffic has no ratio; never invent +100%.
  assert.equal(periodDelta(5, 0), '—')
  assert.equal(periodDelta(Number.NaN, 10), '—')
})

test('provider series is zero-filled on the heatmap bucket grid', () => {
  const now = new Date('2026-12-04T12:30:00Z')
  const rows = [
    { time: '2026-12-03T00:00:00Z', provider_id: 1, attempts: 4 },
    { time: '2026-12-04T00:00:00Z', provider_id: 2, attempts: 9 },
  ]
  const first = providerSeriesBuckets('7 days', rows, 1, now)
  assert.equal(first.length, 8)
  assert.deepEqual(
    first.filter((point) => point.attempts > 0),
    [{ time: '2026-12-03T00:00:00Z', attempts: 4 }],
  )
  // Another provider's rows never leak into this provider's series.
  const second = providerSeriesBuckets('7 days', rows, 2, now)
  assert.deepEqual(
    second.filter((point) => point.attempts > 0),
    [{ time: '2026-12-04T00:00:00Z', attempts: 9 }],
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

test('sparkline points span the width and flatten an all-zero series', () => {
  assert.equal(sparklinePoints([], 100, 20), '')
  assert.equal(sparklinePoints([0, 0, 0], 100, 20), '0.0,10.0 50.0,10.0 100.0,10.0')
  assert.equal(sparklinePoints([1, 2], 100, 20), '0.0,10.0 100.0,0.0')
  assert.equal(sparklinePoints([5], 100, 20), '50.0,0.0')
  // A shared peak keeps a quiet series low instead of filling its own box.
  assert.equal(sparklinePoints([1, 2], 100, 20, 8), '0.0,17.5 100.0,15.0')
  // A zero peak still sits on the midline.
  assert.equal(sparklinePoints([0, 0], 100, 20, 0), '0.0,10.0 100.0,10.0')
})
