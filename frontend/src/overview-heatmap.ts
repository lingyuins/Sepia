import type { AnalyticsPeriod } from './analytics'

export type HeatmapBucket = { time: string; requests: number }
export type HeatmapCell = HeatmapBucket & { level: 0 | 1 | 2 | 3 | 4; weekday: number }
/** Seven rows, Monday first; a column is one ISO week and holds one cell per day. */
export type HeatmapColumn = (HeatmapCell | null)[]

const HOUR = 3_600_000
const DAY = 86_400_000

// `analytics_for` buckets `series` with strftime('%Y-%m-%dT%H:00:00Z') for the
// hourly window and strftime('%Y-%m-%dT00:00:00Z') otherwise, and it groups by
// that string, so a day without traffic is missing from the response. The
// heatmap needs contiguous columns, so the keys are rebuilt in exactly the
// gateway's format (always UTC) and missing buckets are filled with 0.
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

// The Overview heatmap is a fixed calendar, not a period-bound chart: a 30-day
// KPI window is far too short to read a weekly rhythm from, so the grid always
// covers the last `HEATMAP_WEEKS` ISO weeks of UTC days and reads its own
// all-time day series. A day the gateway never reported counts as 0, exactly
// like a gap inside a period window.
export const HEATMAP_WEEKS = 26

export function heatmapCalendarBuckets(
  series: { time: string; requests: number }[] | undefined,
  now: Date,
  weeks: number = HEATMAP_WEEKS,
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

// Request counts are heavy-tailed (one busy day next to a handful of quiet
// ones), so a linear scale would leave every quiet bucket uncoloured. The
// square root keeps the quiet days readable while the peak still stands out.
export function heatmapLevel(requests: number, peak: number): 0 | 1 | 2 | 3 | 4 {
  if (requests <= 0 || peak <= 0) return 0
  return Math.min(4, Math.max(1, Math.ceil(4 * Math.sqrt(requests / peak)))) as 1 | 2 | 3 | 4
}

// Buckets must be contiguous UTC days starting on a Monday
// (`heatmapCalendarBuckets` guarantees it): every Monday opens the next column,
// so the days still ahead in the current week stay placeholders instead of
// spilling into a column of their own.
export function heatmapColumns(buckets: HeatmapBucket[]): HeatmapColumn[] {
  const peak = buckets.reduce((max, bucket) => Math.max(max, bucket.requests), 0)
  const columns: HeatmapColumn[] = []
  for (const bucket of buckets) {
    const weekday = (new Date(bucket.time).getUTCDay() + 6) % 7
    if (!columns.length || weekday === 0) columns.push([null, null, null, null, null, null, null])
    columns[columns.length - 1][weekday] = {
      ...bucket,
      level: heatmapLevel(bucket.requests, peak),
      weekday,
    }
  }
  return columns
}

export function heatmapBucketLabel(time: string, locale: string) {
  const date = new Date(time)
  if (Number.isNaN(date.getTime())) return time
  return new Intl.DateTimeFormat(locale, {
    month: 'numeric',
    day: 'numeric',
    timeZone: 'UTC',
  }).format(date)
}
