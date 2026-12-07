import type { WindowEcho } from './analytics'

export type HeatmapBucket = { time: string; requests: number }

const HOUR = 3_600_000
const DAY = 86_400_000

// `analytics_for` buckets `series` with strftime('%Y-%m-%dT%H:00:00Z') for the
// hourly window and strftime('%Y-%m-%dT00:00:00Z') otherwise, and it groups by
// that string, so a day without traffic is missing from the response. A
// period-bound chart needs contiguous buckets, so the keys are rebuilt in
// exactly the gateway's format (always UTC) and missing buckets are filled
// with 0.
export function bucketKey(ms: number) {
  return `${new Date(ms).toISOString().slice(0, 13)}:00:00Z`
}

/**
 * The grid's span. With the response's `window` echo the boundaries are the
 * gateway's own (`from` inclusive, `to` exclusive — the last drawn bucket is
 * the one containing `to - 1ms`); without it the legacy period names derive
 * the same sliding windows locally.
 */
export function heatmapSpan(period: string, now: number, earliest?: string, window?: WindowEcho | null) {
  if (window) {
    const step = window.bucket_seconds * 1000
    const bounded = (rawFrom: string | null, end: number) => {
      const from = rawFrom ? Date.parse(rawFrom) : earliest ? Date.parse(earliest) : Number.NaN
      const start = Number.isNaN(from) ? end : Math.floor(from / step) * step
      return { start: Math.min(start, end), end, step }
    }
    // The gateway echoes whole-second bounds while requests carry fractional
    // RFC3339 timestamps.
    // `to` is exclusive: the last drawn bucket is the one containing
    // `to - 1ms`. Flooring `to` itself would append a phantom zero bucket
    // whenever the bound sits on a bucket boundary (every calendar period).
    // A window still following the clock keeps the bucket the clock is in.
    const end = window.to
      ? Math.floor((Date.parse(window.to) - 1) / step) * step
      : Math.floor(now / step) * step
    return bounded(window.from, end)
  }
  const step = period === '24 hours' ? HOUR : DAY
  const end = Math.floor(now / step) * step
  if (period === 'all') {
    const first = earliest ? Date.parse(earliest) : Number.NaN
    return { start: Number.isNaN(first) ? end : Math.floor(first / step) * step, end, step }
  }
  const days = period === '7 days' ? 7 : period === '30 days' ? 30 : period === '90 days' ? 90 : 1
  const length = period === '24 hours' ? 24 * HOUR : days * DAY
  return { start: Math.floor((now - length) / step) * step, end, step }
}

export function heatmapBuckets(
  period: string,
  series: { time: string; requests: number }[] | undefined,
  now: Date,
  earliest?: string,
  window?: WindowEcho | null,
): HeatmapBucket[] {
  const points = series ?? []
  // An unbounded window has no lower bound of its own; without a single bucket
  // (and without a caller-supplied start) there is nothing to place on the grid.
  const unbounded = window ? window.from === null : period === 'all'
  if (unbounded && !points.length && !earliest) return []
  // The rows are not guaranteed to be sorted, so the start is the oldest bucket
  // rather than whichever row happens to come first.
  const oldest = points.reduce<string | undefined>(
    (min, point) => (!min || point.time < min ? point.time : min),
    undefined,
  )
  const { start, end, step } = heatmapSpan(period, now.getTime(), earliest ?? oldest, window)
  const counts = new Map(points.map((point) => [point.time, point.requests]))
  const buckets: HeatmapBucket[] = []
  for (let ms = start; ms <= end; ms += step) {
    const time = bucketKey(ms)
    buckets.push({ time, requests: counts.get(time) ?? 0 })
  }
  return buckets
}

export type AnalyticsTrendBucket = {
  time: string
  requests: number
  successful: number
  tokens: number
  cost_micros: number
  latency_ms?: number
}

/** Volume has real zeros in quiet buckets; latency has no sample there. */
export function analyticsTrendBuckets(
  period: string,
  series: AnalyticsTrendBucket[] | undefined,
  now: Date,
  window?: WindowEcho | null,
): AnalyticsTrendBucket[] {
  const points = new Map((series ?? []).map((point) => [point.time, point]))
  return heatmapBuckets(period, series, now, undefined, window).map((bucket) =>
    points.get(bucket.time) ?? { ...bucket, successful: 0, tokens: 0, cost_micros: 0 },
  )
}

// The Overview's token activity grid is a fixed calendar, not a period-bound
// chart: it always covers the last `weeks` ISO weeks of UTC days, opening on a
// Monday so one column is one week, and ends today — the days still ahead in
// the current week simply are not listed. It reads its own all-time day
// series; a day the gateway never reported counts as 0, exactly like a gap
// inside a period window.
export function heatmapCalendarBuckets(
  series: { time: string; requests: number }[] | undefined,
  now: Date,
  weeks: number,
): HeatmapBucket[] {
  const end = Math.floor(now.getTime() / DAY) * DAY
  const endWeekday = (new Date(end).getUTCDay() + 6) % 7
  const start = end - endWeekday * DAY - (weeks - 1) * 7 * DAY
  const counts = new Map((series ?? []).map((point) => [point.time, point.requests]))
  const buckets: HeatmapBucket[] = []
  for (let ms = start; ms <= end; ms += DAY) {
    const time = bucketKey(ms)
    buckets.push({ time, requests: counts.get(time) ?? 0 })
  }
  return buckets
}
