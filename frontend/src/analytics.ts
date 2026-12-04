import type { TranslationKey } from './i18n'
import { heatmapBuckets } from './overview-heatmap.ts'

export const analyticsPeriods = ['24 hours', '7 days', '30 days', '90 days', 'all'] as const
export type AnalyticsPeriod = (typeof analyticsPeriods)[number]
const periodLabelKeys: Record<AnalyticsPeriod, TranslationKey> = {
  '24 hours': '24h',
  '7 days': '7d',
  '30 days': '30d',
  '90 days': '90d',
  all: 'allTime',
}

export function analyticsPeriodLabelKey(period: string): TranslationKey {
  return periodLabelKeys[period as AnalyticsPeriod] ?? '30d'
}

// Request records span days (retention allows up to 3650 days), so every
// request surface renders the date with the time: a bare clock time cannot
// identify a record.
export function formatRequestDateTime(value: string, locale: string) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  const time = date.toLocaleTimeString(locale, {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  })
  return `${date.toLocaleDateString(locale, { month: 'numeric', day: 'numeric' })} ${time}`
}

export function chartTimeLabel(value: string, period: string, language: string, timeZone?: string) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  return new Intl.DateTimeFormat(language, period === '24 hours'
    ? { hour: '2-digit', minute: '2-digit', hour12: false, timeZone }
    : { month: 'numeric', day: 'numeric', timeZone },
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

export function rankRoutePerformance<T extends { requests: number }>(rows: T[], limit = 5) {
  const ranked = rows.filter((row) => row.requests > 0).sort((a, b) => b.requests - a.requests)
  return { ranked, top: ranked.slice(0, limit), hasMore: ranked.length > limit }
}

// `analytics_for` reports the immediately preceding window of equal length in
// `previous_totals`; an all-time window has none and reports null. A previous
// window without traffic has no ratio at all, so it reports an em dash instead
// of an invented percentage.
export function periodDelta(current: number, previous: number | null | undefined): string {
  if (previous === null || previous === undefined) return '—'
  if (!Number.isFinite(current) || !Number.isFinite(previous) || previous === 0) return '—'
  const rounded = Math.round(((current - previous) / previous) * 1000) / 10
  if (!Number.isFinite(rounded) || rounded === 0) return '0%'
  return `${rounded > 0 ? '+' : '−'}${Math.abs(rounded).toFixed(1)}%`
}

export type ProviderSeriesRow = { time: string; provider_id: number; attempts: number }

// `by_provider_series` shares the `series` bucket keys and omits empty buckets,
// so a per-provider trend is rebuilt on the same contiguous grid the heatmap
// uses (an all-time window with no rows yields an empty grid). The all-time grid
// starts at the oldest bucket of ANY provider, so every provider row has the
// same length and the sparklines stay comparable.
export function providerSeriesBuckets(
  period: AnalyticsPeriod,
  rows: ProviderSeriesRow[] | undefined,
  providerId: number,
  now: Date,
): { time: string; attempts: number }[] {
  const all = rows ?? []
  const points = all
    .filter((row) => row.provider_id === providerId)
    .map((row) => ({ time: row.time, requests: row.attempts }))
  const earliest = all.reduce<string | undefined>(
    (min, row) => (!min || row.time < min ? row.time : min),
    undefined,
  )
  return heatmapBuckets(period, points, now, earliest).map((bucket) => ({
    time: bucket.time,
    attempts: bucket.requests,
  }))
}

// SVG polyline points for an inline sparkline; an all-zero series sits on the
// midline instead of collapsing onto the bottom edge. A caller that draws
// several sparklines side by side passes their shared `peak` so the shapes stay
// comparable instead of each filling its own box.
export function sparklinePoints(values: number[], width: number, height: number, peak?: number): string {
  if (!values.length) return ''
  const scale = peak ?? Math.max(...values, 0)
  const step = values.length > 1 ? width / (values.length - 1) : 0
  return values
    .map((value, index) => {
      const x = values.length > 1 ? index * step : width / 2
      const y = scale > 0 ? height - (value / scale) * height : height / 2
      return `${x.toFixed(1)},${y.toFixed(1)}`
    })
    .join(' ')
}
