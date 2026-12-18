import type { TranslationKey } from './i18n'
import { heatmapBuckets } from './overview-heatmap.ts'
import { shareOf } from './usage.ts'

export const analyticsPeriods = ['24 hours', '7 days', '30 days', '90 days', 'all'] as const
export type AnalyticsPeriod = (typeof analyticsPeriods)[number]

/** The Overview's fuller range list: sliding windows, UTC calendar segments and a custom span. */
export const overviewPeriods = [
  'today',
  'yesterday',
  'this week',
  'last week',
  'this month',
  'last month',
  '24 hours',
  '7 days',
  '30 days',
  '90 days',
  'all',
  'custom',
] as const
export type OverviewPeriod = (typeof overviewPeriods)[number]

/** A custom range: both ends are ISO 8601 instants, `to` exclusive, span ≤ 366 days. */
export type CustomRange = { from: string; to: string }

const periodLabelKeys: Record<OverviewPeriod, TranslationKey> = {
  today: 'dashPeriodToday',
  yesterday: 'dashPeriodYesterday',
  'this week': 'dashPeriodThisWeek',
  'last week': 'dashPeriodLastWeek',
  'this month': 'dashPeriodThisMonth',
  'last month': 'dashPeriodLastMonth',
  '24 hours': '24h',
  '7 days': '7d',
  '30 days': '30d',
  '90 days': '90d',
  all: 'allTime',
  custom: 'dashPeriodCustom',
}

export function analyticsPeriodLabelKey(period: string): TranslationKey {
  return periodLabelKeys[period as OverviewPeriod] ?? '30d'
}

/**
 * The query string every period-scoped endpoint reads. `custom` carries its
 * bounds; a custom range without valid bounds falls back to the default window
 * rather than sending a request the gateway would reject.
 */
export function periodQuery(period: string, range?: CustomRange | null): string {
  if (period === 'custom' && range && customRangeError(range) === null) {
    return `period=custom&from=${encodeURIComponent(range.from)}&to=${encodeURIComponent(range.to)}`
  }
  return `period=${encodeURIComponent(period === 'custom' ? '30 days' : period)}`
}

/**
 * The gateway's custom-range contract, mirrored for the form: null when
 * valid. Bounds must be RFC 3339 instants WITH an explicit offset — the
 * gateway's parser rejects date-only or offset-less strings that a lax
 * Date.parse would accept (and read in the browser's local zone).
 */
const RFC3339_INSTANT = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d+)?(?:Z|([+-])(\d{2}):(\d{2}))$/
// Date.parse rolls invalid calendar dates over (02-30 → March); the gateway's
// chrono parser rejects them. Shift the written fields to UTC by the offset
// and round-trip Y/M/D so only real dates pass.
function realInstant(value: string): number {
  const parts = RFC3339_INSTANT.exec(value)
  if (!parts) return Number.NaN
  const ms = Date.parse(value)
  if (!Number.isFinite(ms)) return Number.NaN
  const offsetMinutes = parts[7] === undefined
    ? 0
    : (parts[7] === '-' ? -1 : 1) * (Number(parts[8]) * 60 + Number(parts[9]))
  const utc = new Date(ms + offsetMinutes * 60_000)
  if (
    utc.getUTCFullYear() !== Number(parts[1]) ||
    utc.getUTCMonth() + 1 !== Number(parts[2]) ||
    utc.getUTCDate() !== Number(parts[3])
  ) return Number.NaN
  return ms
}
export function customRangeError(range: CustomRange): 'bounds' | 'order' | 'span' | null {
  const from = realInstant(range.from)
  const to = realInstant(range.to)
  if (!Number.isFinite(from) || !Number.isFinite(to)) return 'bounds'
  if (to <= from) return 'order'
  if (to - from > 366 * 86_400_000) return 'span'
  return null
}

// Request records span days (retention allows up to 3650 days), so every
// request surface renders the date with the time: a bare clock time cannot
// identify a record.
export function formatRequestDateTime(value: string, locale: string, timeZone?: string) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  const options = timeZone ? { timeZone } : {}
  const time = date.toLocaleTimeString(locale, {
    ...options,
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  })
  return `${date.toLocaleDateString(locale, { ...options, month: 'numeric', day: 'numeric' })} ${time}`
}

/**
 * One bucket's axis label. The hourly/daily choice follows the window's actual
 * bucket width when the caller knows it (`bucketSeconds`, from the response's
 * `window` echo); the legacy `24 hours` string check remains for callers that
 * only carry a period name.
 */
export function chartTimeLabel(value: string, period: string, language: string, timeZone?: string, bucketSeconds?: number) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  const hourly = bucketSeconds !== undefined ? bucketSeconds <= 3600 : period === '24 hours'
  // Gateway day buckets start at UTC midnight; printing them in a negative
  // local offset would label the bucket with the previous calendar day.
  return new Intl.DateTimeFormat(language, hourly
    ? { hour: '2-digit', minute: '2-digit', hour12: false, timeZone }
    : { month: 'numeric', day: 'numeric', timeZone: 'UTC' },
  ).format(date)
}

export type RouteAggregate = {
  route: string
  requests: number
  successful: number
  tokens: number
  latency_ms: number
}

// Route health must come from the server-side window aggregate (analytics.by_route):
// provider-level averages and the newest request page both undercount routes whose
// traffic aged out of that page.
export function routeAggregate(rows: RouteAggregate[] | undefined, slug: string) {
  const row = rows?.find((item) => item.route === slug)
  if (!row || row.requests <= 0) return { requests: 0, latency: 0, tokens: 0, success: '—' }
  return {
    requests: row.requests,
    latency: Math.round(row.latency_ms),
    tokens: row.tokens,
    success: `${((row.successful / row.requests) * 100).toFixed(2)}%`,
  }
}

export function modelPerformanceRows(
  rows: { model: string; requests: number }[] | undefined,
  limit = 6,
) {
  return [...(rows ?? [])]
    .sort((a, b) => b.requests - a.requests)
    .slice(0, limit)
    .map((row) => ({
      model: row.model.replace('claude-', '').replace('gemini-', ''),
      requests: row.requests,
    }))
}

function requestCount(value: string) {
  const normalized = value.toLowerCase().replace(/,/g, '')
  const amount = Number.parseFloat(normalized)
  if (!Number.isFinite(amount)) return 0
  return amount * (normalized.includes('m') ? 1_000_000 : normalized.includes('k') ? 1_000 : 1)
}

// The distribution and the comparison preview share one ranking. All providers
// contribute to the denominator, including those outside the preview.
export function rankProviderTraffic<T extends { requests: string }>(providers: readonly T[]) {
  const rows = providers.map((provider) => ({ provider, requests: requestCount(provider.requests) }))
  const total = rows.reduce((sum, row) => sum + row.requests, 0)
  return rows
    .sort((a, b) => b.requests - a.requests)
    .map(({ provider, requests }) => ({ provider, share: shareOf(requests, total) }))
}

export function rankRoutePerformance<T extends { requests: number }>(rows: T[], limit = 5) {
  const ranked = rows.filter((row) => row.requests > 0).sort((a, b) => b.requests - a.requests)
  return { ranked, top: ranked.slice(0, limit), hasMore: ranked.length > limit }
}

export type ProviderSeriesRow = { time: string; provider_id: number | null; attempts: number; successful_attempts?: number }

/** The `window` echo every period-scoped response carries. */
export type WindowEcho = { from: string | null; to: string | null; bucket_seconds: number }

// `by_provider_series` shares the `series` bucket keys and omits empty buckets,
// so a per-provider trend is rebuilt on the same contiguous grid the heatmap
// uses (an all-time window with no rows yields an empty grid). The all-time grid
// starts at the oldest bucket of ANY provider, so every provider row has the
// same length and the sparklines stay comparable.
export function providerSeriesBuckets(
  period: string,
  rows: ProviderSeriesRow[] | undefined,
  providerId: number,
  now: Date,
  window?: WindowEcho | null,
): { time: string; attempts: number; successful: number }[] {
  const all = rows ?? []
  const own = all.filter((row) => row.provider_id === providerId)
  const points = own.map((row) => ({ time: row.time, requests: row.attempts }))
  const successOf = new Map(own.map((row) => [row.time, row.successful_attempts ?? 0]))
  const earliest = all.reduce<string | undefined>(
    (min, row) => (!min || row.time < min ? row.time : min),
    undefined,
  )
  return heatmapBuckets(period, points, now, earliest, window).map((bucket) => ({
    time: bucket.time,
    attempts: bucket.requests,
    successful: successOf.get(bucket.time) ?? 0,
  }))
}
