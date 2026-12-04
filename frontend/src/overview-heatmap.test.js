import assert from 'node:assert/strict'
import test from 'node:test'

import { bucketKey, heatmapBuckets, heatmapColumns, heatmapLevel } from './overview-heatmap.ts'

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

test('levels compress a heavy-tailed request count with a square root', () => {
  assert.equal(heatmapLevel(0, 24), 0)
  assert.equal(heatmapLevel(24, 24), 4)
  assert.equal(heatmapLevel(1, 24), 1)
  assert.equal(heatmapLevel(6, 24), 2)
  assert.equal(heatmapLevel(7, 24), 3)
  assert.equal(heatmapLevel(5, 0), 0)
})

test('each column places its bucket in the Monday-first weekday row', () => {
  const columns = heatmapColumns([
    { time: '2026-11-26T00:00:00Z', requests: 24 },
    { time: '2026-11-29T00:00:00Z', requests: 1 },
  ])
  assert.equal(columns.length, 2)
  assert.equal(columns[0][3]?.weekday, 3)
  assert.equal(columns[1][6]?.weekday, 6)
  assert.equal(columns[0][3]?.level, 4)
  assert.equal(columns[1][6]?.level, 1)
  for (const column of columns) assert.equal(column.filter(Boolean).length, 1)
})
