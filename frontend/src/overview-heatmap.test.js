import assert from 'node:assert/strict'
import test from 'node:test'

import { analyticsTrendBuckets, bucketKey, heatmapBuckets, heatmapCalendarBuckets } from './overview-heatmap.ts'

const now = new Date('2026-12-04T15:30:00Z')

test('rebuilds the bucket keys the analytics series uses', () => {
  assert.equal(bucketKey(Date.parse('2026-11-26T00:00:00Z')), '2026-11-26T00:00:00Z')
  assert.equal(bucketKey(Date.parse('2026-12-04T15:00:00Z')), '2026-12-04T15:00:00Z')
})

test('fills the days the gateway omits when no request landed in them', () => {
  const buckets = heatmapBuckets(
    '30 days',
    [
      { time: '2026-11-26T00:00:00Z', requests: 24 },
      { time: '2026-12-04T00:00:00Z', requests: 2 },
    ],
    now,
  )
  assert.equal(buckets.length, 31)
  assert.equal(buckets[0].time, '2026-11-04T00:00:00Z')
  assert.equal(buckets.at(-1).time, '2026-12-04T00:00:00Z')
  assert.deepEqual(buckets.filter((bucket) => bucket.requests > 0), [
    { time: '2026-11-26T00:00:00Z', requests: 24 },
    { time: '2026-12-04T00:00:00Z', requests: 2 },
  ])
  assert.equal(buckets.filter((bucket) => bucket.requests === 0).length, 29)
})

test('the hourly window keeps one column per hour', () => {
  const buckets = heatmapBuckets('24 hours', [{ time: '2026-12-04T15:00:00Z', requests: 3 }], now)
  assert.equal(buckets.length, 25)
  assert.equal(buckets.at(-1).time, '2026-12-04T15:00:00Z')
  assert.equal(buckets.at(-1).requests, 3)
  assert.equal(buckets[0].requests, 0)
})

test('the all-time window starts at the oldest bucket the gateway returned', () => {
  const buckets = heatmapBuckets('all', [{ time: '2026-11-26T00:00:00Z', requests: 24 }], now)
  assert.equal(buckets[0].time, '2026-11-26T00:00:00Z')
  assert.equal(buckets.at(-1).time, '2026-12-04T00:00:00Z')
  assert.equal(heatmapBuckets('all', [], now).length, 0)
  assert.equal(heatmapBuckets('all', undefined, now).length, 0)
})

test('the calendar opens on the Monday `weeks` weeks back and ends today', () => {
  const buckets = heatmapCalendarBuckets([{ time: '2026-12-04T00:00:00Z', requests: 7 }], now, 53)
  // 53 columns: 52 whole weeks plus the Monday-to-Friday days of the current one.
  assert.equal(buckets.length, 52 * 7 + 5)
  assert.equal(buckets[0].time, '2025-12-01T00:00:00Z')
  assert.equal(new Date(buckets[0].time).getUTCDay(), 1)
  assert.equal(buckets.at(-1).time, '2026-12-04T00:00:00Z')
  assert.deepEqual(buckets.filter((bucket) => bucket.requests > 0), [
    { time: '2026-12-04T00:00:00Z', requests: 7 },
  ])
  // A day the series never reported is a zero bucket, not a hole in the grid.
  assert.equal(heatmapCalendarBuckets(undefined, now, 53).length, buckets.length)
  assert.equal(heatmapCalendarBuckets(undefined, now, 2).length, 12)
})

test('the window echo drives the grid: a closed span ends BEFORE its exclusive bound', () => {
  const window = { from: '2026-11-26T00:00:00+00:00', to: '2026-12-03T00:00:00+00:00', bucket_seconds: 86400 }
  const buckets = heatmapBuckets('custom', [{ time: '2026-11-28T00:00:00Z', requests: 5 }], now, undefined, window)
  assert.equal(buckets[0].time, '2026-11-26T00:00:00Z')
  // `to` is exclusive: the bucket STARTING at it belongs to the next window.
  assert.equal(buckets.at(-1).time, '2026-12-02T00:00:00Z')
  assert.equal(buckets.length, 7)
  assert.deepEqual(buckets.filter((bucket) => bucket.requests > 0), [{ time: '2026-11-28T00:00:00Z', requests: 5 }])
  // Yesterday: exactly one day bucket, not a phantom zero for today.
  const yesterday = heatmapBuckets('yesterday', [], now, undefined, {
    from: '2026-12-03T00:00:00+00:00',
    to: '2026-12-04T00:00:00+00:00',
    bucket_seconds: 86400,
  })
  assert.deepEqual(yesterday, [{ time: '2026-12-03T00:00:00Z', requests: 0 }])
})

test('an open calendar window buckets hourly from its start to the clock', () => {
  const window = { from: '2026-12-04T00:00:00+00:00', to: '2026-12-04T15:30:00+00:00', bucket_seconds: 3600 }
  const buckets = heatmapBuckets('today', [{ time: '2026-12-04T09:00:00Z', requests: 2 }], now, undefined, window)
  assert.equal(buckets.length, 16)
  assert.equal(buckets[0].time, '2026-12-04T00:00:00Z')
  assert.equal(buckets.at(-1).time, '2026-12-04T15:00:00Z')
  assert.deepEqual(buckets.filter((bucket) => bucket.requests > 0), [{ time: '2026-12-04T09:00:00Z', requests: 2 }])
})

test('the main trend keeps quiet days as zero volume and absent latency', () => {
  const window = { from: '2026-11-26T00:00:00Z', to: '2026-12-03T00:00:00Z', bucket_seconds: 86400 }
  const first = { time: '2026-11-26T00:00:00Z', requests: 10, successful: 9, tokens: 30, cost_micros: 500, latency_ms: 120 }
  const last = { time: '2026-12-02T00:00:00Z', requests: 10, successful: 10, tokens: 70, cost_micros: 900, latency_ms: 0 }
  const buckets = analyticsTrendBuckets('7 days', [last, first], now, window)
  assert.equal(buckets.length, 7)
  assert.deepEqual(buckets[0], first)
  assert.deepEqual(buckets.at(-1), last)
  assert.deepEqual(buckets.slice(1, -1), ['27', '28', '29', '30'].map((day) => ({ time: `2026-11-${day}T00:00:00Z`, requests: 0, successful: 0, tokens: 0, cost_micros: 0 })).concat([{ time: '2026-12-01T00:00:00Z', requests: 0, successful: 0, tokens: 0, cost_micros: 0 }]))
})
