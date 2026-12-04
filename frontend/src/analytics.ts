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
