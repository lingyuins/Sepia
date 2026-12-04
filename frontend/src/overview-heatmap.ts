import type { AnalyticsPeriod } from './analytics'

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

export function heatmapSpan(period: AnalyticsPeriod, now: number, earliest?: string) {
  const step = period === '24 hours' ? HOUR : DAY
  const end = Math.floor(now / step) * step
  if (period === 'all') {
    const first = earliest ? Date.parse(earliest) : Number.NaN
    return { start: Number.isNaN(first) ? end : Math.floor(first / step) * step, end, step }
  }
  const window = period === '24 hours'
    ? 24 * HOUR
    : (period === '7 days' ? 7 : period === '30 days' ? 30 : 90) * DAY
  return { start: Math.floor((now - window) / step) * step, end, step }
}

export function heatmapBuckets(
  period: AnalyticsPeriod,
  series: { time: string; requests: number }[] | undefined,
  now: Date,
  earliest?: string,
): HeatmapBucket[] {
  const points = series ?? []
  // An all-time window has no lower bound of its own; without a single bucket
  // (and without a caller-supplied start) there is nothing to place on the grid.
  if (period === 'all' && !points.length && !earliest) return []
  // The rows are not guaranteed to be sorted, so the start is the oldest bucket
  // rather than whichever row happens to come first.
  const oldest = points.reduce<string | undefined>(
    (min, point) => (!min || point.time < min ? point.time : min),
    undefined,
  )
  const { start, end, step } = heatmapSpan(period, now.getTime(), earliest ?? oldest)
  const counts = new Map(points.map((point) => [point.time, point.requests]))
  const buckets: HeatmapBucket[] = []
  for (let ms = start; ms <= end; ms += step) {
    const time = bucketKey(ms)
    buckets.push({ time, requests: counts.get(time) ?? 0 })
  }
  return buckets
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
