import assert from 'node:assert/strict'
import test from 'node:test'
import { analyticsPeriodLabelKey, analyticsPeriods } from './analytics.ts'
import { translations } from './i18n.ts'
import {
  formatBytes,
  formatRate,
  rankingTotal,
  trafficDirectionMeta,
  trafficDirections,
  trafficPeriods,
  trafficSeriesGrid,
} from './traffic.ts'

test('formatBytes scales binary units and keeps quiet values exact', () => {
  assert.equal(formatBytes(0, 'en-US'), '0 B')
  assert.equal(formatBytes(512, 'en-US'), '512 B')
  assert.equal(formatBytes(1023, 'en-US'), '1023 B')
  assert.equal(formatBytes(1024, 'en-US'), '1 KB')
  assert.equal(formatBytes(1536, 'en-US'), '1.5 KB')
  assert.equal(formatBytes(1024 * 1024, 'en-US'), '1 MB')
  assert.equal(formatBytes(1024 ** 3, 'en-US'), '1 GB')
  assert.equal(formatBytes(1024 ** 4, 'en-US'), '1 TB')
  // The largest unit absorbs everything above it instead of growing a new one.
  assert.equal(formatBytes(1024 ** 5, 'en-US'), '1,024 TB')
})

test('formatBytes precision follows the magnitude and the locale groups numbers', () => {
  assert.equal(formatBytes(6.7 * 1024 * 1024, 'en-US'), '6.7 MB')
  assert.equal(formatBytes(10.5 * 1024, 'en-US'), '10.5 KB')
  assert.equal(formatBytes(100.4 * 1024, 'en-US'), '100 KB')
  assert.equal(formatBytes(1.234 * 1024, 'en-US'), '1.23 KB')
  assert.equal(formatBytes(1536, 'de-DE'), '1,5 KB')
  assert.equal(formatBytes(1234 * 1024 * 1024, 'en-US'), '1.21 GB')
})

test('formatRate appends the language\'s per-second suffix', () => {
  assert.equal(formatRate(0, 'en-US'), '0 B/s')
  assert.equal(formatRate(6.7 * 1024 * 1024, 'zh-CN'), '6.7 MB/秒')
  assert.equal(formatRate(6.7 * 1024 * 1024, 'ja-JP'), '6.7 MB/秒')
  assert.equal(formatRate(6.7 * 1024 * 1024, 'en-US'), '6.7 MB/s')
})

test('the traffic picker reuses the analytics sliding windows and their labels', () => {
  assert.deepEqual(trafficPeriods, ['24 hours', '7 days', '30 days'])
  for (const period of trafficPeriods) assert.ok(analyticsPeriods.includes(period))
  assert.deepEqual(trafficPeriods.map(analyticsPeriodLabelKey), ['24h', '7d', '30d'])
})

test('direction metadata covers the wire keys in card order with real translations', () => {
  assert.deepEqual([...trafficDirections], ['from_client', 'to_client', 'from_upstream', 'to_upstream'])
  for (const direction of trafficDirections) {
    const meta = trafficDirectionMeta[direction]
    assert.ok(meta.color.startsWith('var(--ov-series-'), direction)
    assert.ok(['accent', 'success', 'warn', 'neutral'].includes(meta.tone), direction)
    assert.equal(translations[meta.labelKey].length, 3, meta.labelKey)
  }
})

const point = (time, from_client, to_client, from_upstream, to_upstream) => ({
  time, from_client, to_client, from_upstream, to_upstream,
})

test('the series grid zero-fills sparse hourly buckets inside the echoed window', () => {
  const window = { from: '2027-01-01T00:00:00Z', to: '2027-01-01T03:00:00Z', bucket_seconds: 3600 }
  const grid = trafficSeriesGrid(
    '24 hours',
    [point('2027-01-01T01:00:00Z', 10, 20, 30, 40)],
    new Date('2027-01-01T02:30:00Z'),
    window,
  )
  assert.deepEqual(grid, [
    point('2027-01-01T00:00:00Z', 0, 0, 0, 0),
    point('2027-01-01T01:00:00Z', 10, 20, 30, 40),
    // `to` is exclusive: no phantom bucket at 03:00.
    point('2027-01-01T02:00:00Z', 0, 0, 0, 0),
  ])
})

test('daily windows rebuild UTC day buckets and an open-ended window follows the clock', () => {
  const daily = trafficSeriesGrid(
    '7 days',
    [point('2026-12-31T00:00:00Z', 1, 2, 3, 4)],
    new Date('2027-01-01T12:00:00Z'),
    { from: '2026-12-30T00:00:00Z', to: '2027-01-02T00:00:00Z', bucket_seconds: 86400 },
  )
  assert.deepEqual(daily.map((bucket) => bucket.time), [
    '2026-12-30T00:00:00Z', '2026-12-31T00:00:00Z', '2027-01-01T00:00:00Z',
  ])
  assert.deepEqual(daily[1], point('2026-12-31T00:00:00Z', 1, 2, 3, 4))

  const open = trafficSeriesGrid(
    '24 hours',
    undefined,
    new Date('2027-01-01T02:30:00Z'),
    { from: '2027-01-01T00:00:00Z', to: null, bucket_seconds: 3600 },
  )
  assert.deepEqual(open.map((bucket) => bucket.time), [
    '2027-01-01T00:00:00Z', '2027-01-01T01:00:00Z', '2027-01-01T02:00:00Z',
  ])
})

test('an unbounded window grids from its oldest row, and stays empty without one', () => {
  const window = { from: null, to: null, bucket_seconds: 86400 }
  const now = new Date('2027-01-01T12:00:00Z')
  assert.deepEqual(trafficSeriesGrid('all', [], now, window), [])
  const grid = trafficSeriesGrid('all', [point('2026-12-31T00:00:00Z', 5, 0, 0, 0)], now, window)
  assert.deepEqual(grid.map((bucket) => bucket.time), ['2026-12-31T00:00:00Z', '2027-01-01T00:00:00Z'])
  assert.equal(grid[0].from_client, 5)
  assert.equal(grid[1].from_client, 0)
})

test('ranking totals sum every row of the period', () => {
  assert.equal(rankingTotal([]), 0)
  assert.equal(rankingTotal([{ bytes: 10 }, { bytes: 32 }, { bytes: 0 }]), 42)
})