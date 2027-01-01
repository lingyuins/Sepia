import type { TranslationKey } from './i18n'
import { analyticsPeriods, type WindowEcho } from './analytics.ts'
import { heatmapBuckets } from './overview-heatmap.ts'

// Wire shapes of `GET /api/v1/traffic` and `GET /api/v1/traffic/live`
// (backend/src/traffic.rs). Bytes are application-layer payloads: the client
// pair lands on request rows, the upstream pair on attempt rows, and an hourly
// rollup serves the windowed read. Rates are bytes/second averaged over the
// last five seconds of the current gateway process.
export type TrafficScope = 'business' | 'system'
export type TrafficDirection = 'from_client' | 'to_client' | 'from_upstream' | 'to_upstream'

/** The four measured directions, in the console's card order. */
export const trafficDirections: readonly TrafficDirection[] = [
  'from_client',
  'to_client',
  'from_upstream',
  'to_upstream',
]

export type TrafficBytes = Record<TrafficDirection, number>
export type TrafficSeriesPoint = TrafficBytes & { time: string }
export type TrafficKeyRow = { key_id: number | null; name: string; bytes: number }
export type TrafficProviderRow = { provider_id: number | null; name: string; bytes: number }

export type TrafficResponse = {
  period: string
  scope: TrafficScope
  window: WindowEcho
  totals: TrafficBytes
  rates: TrafficBytes
  /** Sparse hourly (≤24 h window) or daily buckets; the console zero-fills them. */
  series: TrafficSeriesPoint[]
  /** Business only, descending by client bytes (from_client + to_client). */
  keys: TrafficKeyRow[]
  /** Business only, descending by upstream bytes (from_upstream + to_upstream). */
  providers: TrafficProviderRow[]
}

export type TrafficLiveScope = { rates: TrafficBytes; totals: TrafficBytes }
export type TrafficLiveResponse = Record<TrafficScope, TrafficLiveScope>

export type TrafficDirectionMeta = {
  labelKey: TranslationKey
  /** Chart series color, from the shared series tokens. */
  color: string
  /** Sparkline tone (the Overview's --ov-* palette). */
  tone: 'accent' | 'success' | 'warn' | 'neutral'
}

export const trafficDirectionMeta: Record<TrafficDirection, TrafficDirectionMeta> = {
  from_client: { labelKey: 'trafficFromClient', color: 'var(--ov-series-1)', tone: 'accent' },
  to_client: { labelKey: 'trafficToClient', color: 'var(--ov-series-2)', tone: 'success' },
  from_upstream: { labelKey: 'trafficFromUpstream', color: 'var(--ov-series-3)', tone: 'warn' },
  to_upstream: { labelKey: 'trafficToUpstream', color: 'var(--ov-series-4)', tone: 'neutral' },
}

/** The sliding windows the traffic picker offers (a subset of the analytics list). */
export type TrafficPeriod = '24 hours' | '7 days' | '30 days'
export const trafficPeriods: TrafficPeriod[] = analyticsPeriods.filter(
  (period): period is TrafficPeriod => period === '24 hours' || period === '7 days' || period === '30 days',
)

const BYTE_UNITS = ['B', 'KB', 'MB', 'GB', 'TB']

/** Binary byte units (1 KB = 1024 B) with locale-aware number grouping. */
export function formatBytes(bytes: number, locale: string): string {
  let unit = 0
  let scaled = bytes
  while (scaled >= 1024 && unit < BYTE_UNITS.length - 1) {
    scaled /= 1024
    unit += 1
  }
  const digits = unit === 0 ? 0 : scaled >= 100 ? 0 : scaled >= 10 ? 1 : 2
  const text = scaled.toLocaleString(locale, { maximumFractionDigits: digits, useGrouping: unit > 0 })
  return `${text} ${BYTE_UNITS[unit]}`
}

/** Bytes per second; the unit suffix follows the console language. */
export function formatRate(bytesPerSecond: number, locale: string): string {
  const suffix = locale.startsWith('zh') || locale.startsWith('ja') ? '/秒' : '/s'
  return `${formatBytes(bytesPerSecond, locale)}${suffix}`
}

/**
 * The window's contiguous bucket grid, zero-filled in the gateway's own UTC
 * bucket format (the same grid the analytics heatmap uses). An unbounded
 * window with no rows yields an empty grid.
 */
export function trafficSeriesGrid(
  period: string,
  series: readonly TrafficSeriesPoint[] | undefined,
  now: Date,
  window?: WindowEcho | null,
): TrafficSeriesPoint[] {
  const points = series ?? []
  const byTime = new Map(points.map((point) => [point.time, point]))
  const grid = heatmapBuckets(
    period,
    points.map((point) => ({ time: point.time, requests: 0 })),
    now,
    undefined,
    window,
  )
  return grid.map((bucket) => byTime.get(bucket.time) ?? {
    time: bucket.time,
    from_client: 0,
    to_client: 0,
    from_upstream: 0,
    to_upstream: 0,
  })
}

/** The ranking's share denominator: every row of the period, not just the preview. */
export function rankingTotal(rows: readonly { bytes: number }[]): number {
  return rows.reduce((sum, row) => sum + row.bytes, 0)
}