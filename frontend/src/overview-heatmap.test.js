import assert from 'node:assert/strict'
import test from 'node:test'

import {
  HEATMAP_WEEKS,
  bucketKey,
  heatmapBuckets,
  heatmapCalendarBuckets,
  heatmapColumns,
  heatmapLevel,
} from './overview-heatmap.ts'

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

test('the calendar window covers the last 26 ISO weeks and ends today', () => {
  assert.equal(HEATMAP_WEEKS, 26)
  const buckets = heatmapCalendarBuckets([{ time: '2026-12-04T00:00:00Z', requests: 7 }], now)
  // 26 weeks minus the Saturday and Sunday still ahead of the current Friday.
  assert.equal(buckets.length, 26 * 7 - 2)
  assert.equal(buckets[0].time, '2026-06-08T00:00:00Z')
  assert.equal(buckets.at(-1).time, '2026-12-04T00:00:00Z')
  assert.deepEqual(buckets.filter((bucket) => bucket.requests > 0), [
    { time: '2026-12-04T00:00:00Z', requests: 7 },
  ])
  // A day the series never reported is a zero bucket, not a hole in the grid.
  assert.equal(heatmapCalendarBuckets(undefined, now).length, buckets.length)
})

test('calendar columns are ISO weeks with the days still ahead left empty', () => {
  const buckets = heatmapCalendarBuckets(
    [
      { time: '2026-06-08T00:00:00Z', requests: 24 },
      { time: '2026-12-04T00:00:00Z', requests: 1 },
    ],
    now,
  )
  const columns = heatmapColumns(buckets)
  assert.equal(columns.length, HEATMAP_WEEKS)
  assert.equal(columns[0].filter(Boolean).length, 7)
  assert.equal(columns.at(-1).filter(Boolean).length, 5)
  assert.equal(columns.at(-1)[4]?.time, '2026-12-04T00:00:00Z')
  assert.equal(columns.at(-1)[5], null)
  assert.equal(columns.at(-1)[6], null)
  for (const column of columns) {
    column.forEach((cell, row) => {
      if (cell) assert.equal(cell.weekday, row)
    })
  }
  // The peak day carries the top level and the quiet one the lowest non-zero.
  assert.equal(columns[0][0]?.level, 4)
  assert.equal(columns.at(-1)[4]?.level, 1)
})
