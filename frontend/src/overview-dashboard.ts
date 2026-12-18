// Overview dashboard logic: the window's KPI readings, the trend grid, the
// model/client ranking, key quotas and the board's saved arrangement. Ported
// from Oh-My-CPA's dashboard (apps/web/src/features/dashboard and
// apps/web/src/shared/types/dashboard*.ts), MIT License — see
// frontend/THIRD_PARTY_NOTICES.md. Pure: no React, no DOM.
import { customRangeError, overviewPeriods, providerSeriesBuckets, type CustomRange, type OverviewPeriod, type WindowEcho } from './analytics.ts'
import { clientFamily, type KeyUsageRow, type UsageGroup, type UsageMeasures, type UsageSeriesRow } from './usage.ts'
import { heatmapBuckets } from './overview-heatmap.ts'
import type { ApiAnalyticsTotals, ApiClientKey, ApiProviderAggregate, ApiProviderSeriesPoint } from './api.ts'
import type { TranslationKey } from './i18n'

export const NO_READING = '—'

/** Provider-attributed request volume and true attempt success rate, before display rounding. */
export function providerGroupMetrics(ids: readonly number[], rows: readonly ApiProviderAggregate[] | undefined) {
  const members = new Set(ids)
  let requests = 0
  let successfulAttempts = 0
  let attempts = 0
  let latencyTotal = 0
  for (const row of rows ?? []) {
    if (row.provider_id === null || !members.has(row.provider_id)) continue
    requests += row.requests
    successfulAttempts += row.successful_attempts
    attempts += row.attempts
    latencyTotal += row.latency_ms * row.attempts
  }
  return {
    requests,
    success: attempts > 0 ? successfulAttempts / attempts : null,
    latency: attempts > 0 ? latencyTotal / attempts : null,
  }
}

/**
 * Window length in whole minutes, read from the response's `window` echo.
 * The all-time window has no fixed length; its rate spans from the first
 * recorded request (`coverage.first_request_at`) to now instead.
 */
export function windowMinutes(window: WindowEcho | null | undefined, now: number, firstRequestAt?: string | null): number | null {
  if (!window) return null
  if (window.from && window.to) {
    return Math.max(0, (Date.parse(window.to) - Date.parse(window.from)) / 60_000)
  }
  if (!window.from && firstRequestAt) {
    const first = Date.parse(firstRequestAt)
    if (Number.isFinite(first) && now > first) return (now - first) / 60_000
  }
  return null
}

/** Minutes in one trend bucket, from the response's `window` echo (daily until the first read lands). */
export function bucketMinutes(window: WindowEcho | null | undefined): number {
  return window ? Math.max(1, Math.round(window.bucket_seconds / 60)) : 1440
}

/**
 * The comparison window's bounds for the delta tooltip. Sliding and custom
 * windows compare against the immediately preceding equal-length span;
 * calendar windows against the previous calendar segment (the gateway's own
 * rule, mirrored here for the tooltip only — the figures come from
 * `previous_totals`). All time has none.
 */
export function previousWindow(
  period: string,
  now: number,
  window?: WindowEcho | null,
): { from: number; to: number } | null {
  if (period === 'all') return null
  const day = 86_400_000
  const utcMidnight = (ms: number) => Math.floor(ms / day) * day
  if (period === 'today') {
    const start = utcMidnight(now)
    return { from: start - day, to: start }
  }
  if (period === 'yesterday') {
    const start = utcMidnight(now)
    return { from: start - 2 * day, to: start - day }
  }
  if (period === 'this week' || period === 'last week') {
    const today = utcMidnight(now)
    const monday = today - ((new Date(today).getUTCDay() + 6) % 7) * day
    const start = period === 'this week' ? monday : monday - 7 * day
    return { from: start - 7 * day, to: start }
  }
  if (period === 'this month' || period === 'last month') {
    const date = new Date(now)
    const first = Date.UTC(date.getUTCFullYear(), date.getUTCMonth(), 1)
    const before = Date.UTC(date.getUTCFullYear(), date.getUTCMonth() - 1, 1)
    const start = period === 'this month' ? first : before
    const previous = period === 'this month' ? before : Date.UTC(date.getUTCFullYear(), date.getUTCMonth() - 2, 1)
    return { from: previous, to: start }
  }
  if (!window?.from || !window?.to) return null
  const from = Date.parse(window.from)
  const to = Date.parse(window.to)
  const length = to - from
  return { from: from - length, to: from }
}

/** One window bucket on the trend grid. */
export type TrendPoint = {
  time: string
  requests: number
  tokens: number
  /** Input tokens alone: the cache-rate sparkline divides by input, not total. */
  input: number
  cacheRead: number
  costMicros: number
}

/**
 * Lays the window's buckets on one zero-filled grid and sums the per-key usage
 * rows into each bucket. Request counts always come from the same-scoped
 * analytics series (cancelled and active arrivals included, as in the totals).
 * The caller scopes analytics to the selected key before passing it here.
 */
export function trendPoints(args: {
  period: string
  now: Date
  analyticsSeries: { time: string; requests: number }[] | undefined
  usageSeries: UsageSeriesRow[] | undefined
  keyId: number | null
  window?: WindowEcho | null
}): TrendPoint[] {
  const grid = heatmapBuckets(args.period, args.analyticsSeries, args.now, undefined, args.window)
  const sums = new Map<string, { tokens: number; input: number; cacheRead: number; costMicros: number }>()
  for (const row of args.usageSeries ?? []) {
    if (args.keyId !== null && row.client_key_id !== args.keyId) continue
    const tokens = row.input_tokens + row.output_tokens
    const bucket = sums.get(row.time)
    if (bucket) {
      bucket.tokens += tokens
      bucket.input += row.input_tokens
      bucket.cacheRead += row.cached_tokens
      bucket.costMicros += row.cost_micros
    } else {
      sums.set(row.time, { tokens, input: row.input_tokens, cacheRead: row.cached_tokens, costMicros: row.cost_micros })
    }
  }
  return grid.map((bucket) => {
    const sum = sums.get(bucket.time)
    return {
      time: bucket.time,
      requests: bucket.requests,
      tokens: sum?.tokens ?? 0,
      input: sum?.input ?? 0,
      cacheRead: sum?.cacheRead ?? 0,
      costMicros: sum?.costMicros ?? 0,
    }
  })
}

/** Token detail of one usage measure set (totals or one group). */
export function tokenDetail(measures: UsageMeasures) {
  return {
    total: measures.input_tokens + measures.output_tokens,
    input: measures.input_tokens,
    output: measures.output_tokens,
    cacheRead: measures.cached_tokens,
    reasoning: measures.reasoning_tokens,
  }
}

export type Change = { kind: 'new' } | { kind: 'change'; change: number } | { kind: 'none' }

/** A reading against the window before it: no previous window, a window that had none of it (new), or a ratio. */
export function changeOf(current: number, previous: number | null | undefined): Change {
  if (previous === null || previous === undefined) return { kind: 'none' }
  if (previous === 0) return current > 0 ? { kind: 'new' } : { kind: 'none' }
  return { kind: 'change', change: (current - previous) / previous }
}

/** `+12.3%`, `+469%` (no decimal from 100%), `0%` below 0.05% — the sign travels in the text for assistive tech. */
export function formatChange(change: number): string {
  const percent = change * 100
  if (Math.abs(percent) < 0.05) return '0%'
  const digits = Math.abs(percent) >= 100 ? 0 : 1
  return `${percent > 0 ? '+' : '−'}${Math.abs(percent).toFixed(digits)}%`
}

/** Which way a change went; a change too small to print has no direction. */
export function changeTrend(change: Change): 'up' | 'down' | undefined {
  if (change.kind !== 'change' || Math.abs(change.change) < 0.0005) return undefined
  return change.change > 0 ? 'up' : 'down'
}

const COMPACT_TOKENS = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 1 })
const COMPACT_RATE = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 2 })
const EXACT_RATE = new Intl.NumberFormat('en', { maximumFractionDigits: 3 })
const EXACT_COUNT = new Intl.NumberFormat('en')

/** A token volume in the dashboard's compact style: `5.7M`, `652.9K`, `999`. */
export function formatTokensCompact(value: number): string {
  return Number.isFinite(value) ? COMPACT_TOKENS.format(value) : NO_READING
}

/** A token rate: compact, two decimals (`3.96K`). */
export function formatRateCompact(value: number | null): string {
  return value === null || !Number.isFinite(value) ? NO_READING : COMPACT_RATE.format(value)
}

/** A request rate: exact digits, at most three decimals (`0.232`, `14.5`). */
export function formatRateExact(value: number | null): string {
  return value === null || !Number.isFinite(value) ? NO_READING : EXACT_RATE.format(value)
}

/** A ratio as a percentage: one decimal, none at 100%. */
export function formatPercent(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return NO_READING
  return `${(value * 100).toFixed(value >= 0.9995 ? 0 : 1)}%`
}

/** Dollars with two decimals for a per-request average; a positive figure never prints as `$0.00`. */
export function formatPerRequest(micros: number): string {
  const dollars = micros / 1_000_000
  if (!(dollars > 0)) return '$0.00'
  return dollars < 0.005 ? '<$0.01' : `$${dollars.toFixed(2)}`
}

/** The exact count behind a compact reading, for titles and accessible names. */
export function formatFull(value: number): string {
  return Number.isFinite(value) ? EXACT_COUNT.format(value) : NO_READING
}

export type CostCaption =
  | { kind: 'per_request'; perRequestMicros: number; priced: number | null; total: number }
  | { kind: 'partial'; priced: number; total: number }
  | { kind: 'unpriced' }
  | { kind: 'empty' }

/**
 * The one-line caption under the cost tile. With the gateway's pricing
 * coverage (`priced`/`total` from analytics totals) a partially priced window
 * says so, and a fully priced one shows the average over the PRICED requests
 * beside the coverage count. Without coverage (older gateway) the average
 * spans every request, as before.
 */
export function costCaption(costMicros: number, requests: number, priced?: number | null): CostCaption {
  if (requests <= 0) return { kind: 'empty' }
  const covered = priced !== null && priced !== undefined
  if (covered && priced === 0) return { kind: 'unpriced' }
  if (covered && priced < requests) return { kind: 'partial', priced, total: requests }
  if (costMicros <= 0) return covered ? { kind: 'per_request', perRequestMicros: 0, priced, total: requests } : { kind: 'unpriced' }
  return {
    kind: 'per_request',
    perRequestMicros: costMicros / (covered ? priced : requests),
    priced: covered ? priced : null,
    total: requests,
  }
}

/**
 * Failed requests in a window: terminal non-success outcomes, never the
 * in-flight (`pending`/`routing`) or cancelled rows that `requests` also
 * counts. Uses the gateway's breakdown when present; the fallback still
 * subtracts the cancelled/in-flight counts a gateway reports.
 */
export function failedRequests(
  totals: Pick<ApiAnalyticsTotals, 'requests' | 'successful' | 'failed' | 'cancelled' | 'in_flight'>,
): number {
  if (totals.failed !== undefined) return totals.failed
  return Math.max(0, totals.requests - totals.successful - (totals.cancelled ?? 0) - (totals.in_flight ?? 0))
}

export type RankDimension = 'model' | 'upstream_model' | 'client'

export const RANK_LIMIT = 5

export type RankGroup = {
  key: string
  label: string
  tokens: number
  requests: number
  costMicros: number
  folded: boolean
}

/** How one lens names a group: a client by its agent family, a model by its id; both fall back to the unnamed label. */
export function groupLabel(raw: string | undefined, dimension: RankDimension, unnamed: string): string {
  if (dimension === 'client') return clientFamily(raw) || unnamed
  return raw?.trim() || unnamed
}

/**
 * Ranks a window's groups by tokens and folds everything past the limit into
 * one remainder, so the legend and the bar keep at most five names.
 */
export function rankGroups(
  groups: UsageGroup[] | undefined,
  dimension: RankDimension,
  labels: { folded: string; unnamed: string },
): RankGroup[] {
  // Two raw clients of one family (two curl versions) read as one client.
  const merged = new Map<string, { tokens: number; requests: number; costMicros: number }>()
  for (const group of groups ?? []) {
    const label = groupLabel(group[dimension], dimension, labels.unnamed)
    const entry = merged.get(label) ?? { tokens: 0, requests: 0, costMicros: 0 }
    entry.tokens += group.input_tokens + group.output_tokens
    entry.requests += group.requests
    entry.costMicros += group.cost_micros
    merged.set(label, entry)
  }
  const ranked = [...merged]
    .map(([label, entry]) => ({ key: label, label, ...entry, folded: false }))
    .sort((left, right) => right.tokens - left.tokens || right.requests - left.requests || left.key.localeCompare(right.key))
  const rest = ranked.slice(RANK_LIMIT)
  if (rest.length === 0) return ranked.slice(0, RANK_LIMIT)
  return [
    ...ranked.slice(0, RANK_LIMIT),
    {
      key: 'folded',
      label: labels.folded,
      tokens: rest.reduce((sum, group) => sum + group.tokens, 0),
      requests: rest.reduce((sum, group) => sum + group.requests, 0),
      costMicros: rest.reduce((sum, group) => sum + group.costMicros, 0),
      folded: true,
    },
  ]
}

/** A group's identity in the two model cards: the rank colours follow position, the focus follows this key. */
export function seriesKey(group: RankGroup): string {
  return group.folded ? 'folded' : `named:${group.key}`
}

/** One value per bucket and per ranked group, in rank order — the stacked columns of the token trend. */
export function trendColumns(
  groups: RankGroup[],
  rows: UsageSeriesRow[] | undefined,
  points: TrendPoint[],
  dimension: RankDimension,
  unnamed: string,
): number[][] {
  const rankOfLabel = new Map<string, number>()
  groups.forEach((group, index) => {
    if (!group.folded) rankOfLabel.set(group.key, index)
  })
  const fold = groups.findIndex((group) => group.folded)
  const bucketAt = new Map(points.map((point, index) => [point.time, index]))
  const values = points.map(() => groups.map(() => 0))
  for (const row of rows ?? []) {
    const bucket = bucketAt.get(row.time)
    if (bucket === undefined) continue
    const rank = rankOfLabel.get(groupLabel(row[dimension], dimension, unnamed)) ?? (fold >= 0 ? fold : -1)
    if (rank < 0) continue
    values[bucket]![rank]! += row.input_tokens + row.output_tokens
  }
  return values
}

/** A group's share of the ranking, rounded to whole percent; no share when nothing was used. */
export function shareLabel(tokens: number, total: number): string {
  return total > 0 ? `${Math.round((tokens / total) * 100)}%` : NO_READING
}

/**
 * Spend first, then volume: a receipt is read for what cost the most. The
 * first `limit` lines print; the rest fold into one muted line.
 */
export function rankReceiptLines<T extends { requests: number; tokens: number; costMicros: number }>(
  lines: readonly T[],
  limit: number,
): { top: T[]; rest: T[] } {
  const ranked = [...lines].sort((left, right) => right.costMicros - left.costMicros || right.requests - left.requests)
  return { top: ranked.slice(0, limit), rest: ranked.slice(limit) }
}

export const RECEIPT_KEY_LIMIT = 8
export const RECEIPT_MODEL_LIMIT = 8

export type QuotaSlot =
  | { kind: 'tokens' | 'daily'; remaining: number | null; used: number | null; limit: number }
  | { kind: 'unlimited' }

export type QuotaRow = {
  keyId: number
  name: string
  state: 'expired' | 'blocked' | 'unread' | 'serving'
  slots: QuotaSlot[]
  expiresAt: string | null
}

export type QuotaBoard = {
  rows: QuotaRow[]
  serving: number
  blocked: number
  disabled: number
}

const QUOTA_URGENCY: Record<QuotaRow['state'], number> = { expired: 0, blocked: 1, unread: 2, serving: 3 }

function remainingPercent(limit: number, used: number | null): number | null {
  if (used === null) return null
  return Math.max(0, Math.min(100, Math.round(100 * (1 - used / limit))))
}

function lowestRemaining(row: QuotaRow): number {
  const readings = row.slots.flatMap((slot) => (slot.kind === 'unlimited' ? [] : slot.remaining === null ? [] : [slot.remaining]))
  return readings.length ? Math.min(...readings) : Infinity
}

/**
 * The key quota board: every enabled key with the meters its limits define —
 * the all-time token quota and the daily budget — ordered by urgency (out of
 * quota or expired first, then the least remaining). A limit of 0 means
 * unlimited and draws no meter; a key whose usage read has not arrived is
 * `unread` rather than shown as full.
 */
export function quotaBoard(
  keys: readonly Pick<ApiClientKey, 'id' | 'name' | 'enabled' | 'token_limit' | 'max_amount_micros' | 'expires_at'>[],
  usage: Record<number, KeyUsageRow>,
  now: number,
): QuotaBoard {
  const rows: QuotaRow[] = []
  let disabled = 0
  for (const key of keys) {
    if (!key.enabled) {
      disabled += 1
      continue
    }
    const counters = usage[key.id]
    const slots: QuotaSlot[] = []
    if (key.token_limit > 0) {
      slots.push({
        kind: 'tokens',
        limit: key.token_limit,
        used: counters?.token_limit_used ?? null,
        remaining: remainingPercent(key.token_limit, counters?.token_limit_used ?? null),
      })
    }
    if (key.max_amount_micros > 0) {
      slots.push({
        kind: 'daily',
        limit: key.max_amount_micros,
        used: counters?.amount_used_today_micros ?? null,
        remaining: remainingPercent(key.max_amount_micros, counters?.amount_used_today_micros ?? null),
      })
    }
    if (slots.length === 0) slots.push({ kind: 'unlimited' })
    const expiresMs = key.expires_at ? Date.parse(key.expires_at) : Number.NaN
    const state: QuotaRow['state'] = !Number.isNaN(expiresMs) && expiresMs <= now
      ? 'expired'
      // Blocked compares the RAW counters: the displayed percent is rounded,
      // and 99.6% used would round remaining to 0 while the gateway still
      // serves requests that fit under the limit.
      : slots.some((slot) => slot.kind !== 'unlimited' && slot.used !== null && slot.used >= slot.limit)
        ? 'blocked'
        : slots.some((slot) => slot.kind !== 'unlimited' && slot.remaining === null)
          ? 'unread'
          : 'serving'
    rows.push({ keyId: key.id, name: key.name, state, slots, expiresAt: key.expires_at })
  }
  rows.sort((left, right) =>
    QUOTA_URGENCY[left.state] - QUOTA_URGENCY[right.state]
    || lowestRemaining(left) - lowestRemaining(right)
    || left.name.localeCompare(right.name),
  )
  return {
    rows,
    serving: rows.filter((row) => row.state === 'serving').length,
    blocked: rows.filter((row) => row.state === 'expired' || row.state === 'blocked').length,
    disabled,
  }
}

export type Verdict = 'success' | 'warn' | 'danger' | 'neutral'

/** The console's one published band for a success rate: healthy from 80%, degraded from 50%. */
export function successRateTone(rate: number | null): Verdict {
  if (rate === null || !Number.isFinite(rate)) return 'neutral'
  if (rate >= 0.8) return 'success'
  if (rate >= 0.5) return 'warn'
  return 'danger'
}

/** One bucket of a provider's window on the activity strip. */
export type ProviderBlock = { time: string; attempts: number; successful: number; fill: number; tone: Verdict; failedShare: number }

/**
 * One provider's window, bucket by bucket: the attempts in each bucket, the
 * height of its bar against the row's own busiest bucket (square root keeps a
 * quiet hour visible), and the bucket's OWN success verdict — the share of
 * attempts whose own status succeeded — with the failed share drawn as a dark
 * cap on the bar's top.
 */
export function providerActivity(
  period: string,
  rows: ApiProviderSeriesPoint[] | undefined,
  providerId: number,
  now: Date,
  window?: WindowEcho | null,
): ProviderBlock[] {
  const buckets = providerSeriesBuckets(period, rows, providerId, now, window)
  const peak = buckets.reduce((max, bucket) => Math.max(max, bucket.attempts), 0)
  return buckets.map((bucket) => ({
    time: bucket.time,
    attempts: bucket.attempts,
    successful: bucket.successful,
    fill: peak > 0 ? Math.sqrt(bucket.attempts / peak) : 0,
    tone: successRateTone(bucket.attempts > 0 ? bucket.successful / bucket.attempts : null),
    failedShare: bucket.attempts > 0 ? Math.max(0, 1 - bucket.successful / bucket.attempts) : 0,
  }))
}

// ── the board ───────────────────────────────────────────────────────────────

export type OverviewWidgetId =
  | 'requests'
  | 'tokens'
  | 'rpm'
  | 'tpm'
  | 'cache_rate'
  | 'cost'
  | 'model_trend'
  | 'model_usage'
  | 'routing'
  | 'token_activity'
  | 'credential_quota'
  | 'providers'

export type OverviewWidgetSpec = {
  id: OverviewWidgetId
  labelKey: TranslationKey
  /** Columns of the four-column board the widget spans. */
  span: 1 | 2 | 4
  /** Rows of the board the widget is at least tall as (rows grow with content). */
  rows: number
  /** True for the six KPI tiles, which read the page's own window. */
  kind: 'metric' | 'panel'
}

/** The board's catalog, in default reading order. */
export const OVERVIEW_WIDGETS: readonly OverviewWidgetSpec[] = Object.freeze([
  { id: 'requests', labelKey: 'dashTotalRequests', span: 2, rows: 7, kind: 'metric' },
  { id: 'tokens', labelKey: 'dashTotalTokens', span: 2, rows: 7, kind: 'metric' },
  { id: 'rpm', labelKey: 'dashRpm', span: 1, rows: 7, kind: 'metric' },
  { id: 'tpm', labelKey: 'dashTpm', span: 1, rows: 7, kind: 'metric' },
  { id: 'cache_rate', labelKey: 'dashCacheRate', span: 1, rows: 7, kind: 'metric' },
  { id: 'cost', labelKey: 'dashTotalCost', span: 1, rows: 7, kind: 'metric' },
  { id: 'model_trend', labelKey: 'dashTrendTitle', span: 2, rows: 9, kind: 'panel' },
  { id: 'model_usage', labelKey: 'dashUsageTitle', span: 2, rows: 9, kind: 'panel' },
  { id: 'routing', labelKey: 'liveRouting', span: 4, rows: 8, kind: 'panel' },
  { id: 'token_activity', labelKey: 'dashHeatTitle', span: 2, rows: 6, kind: 'panel' },
  { id: 'credential_quota', labelKey: 'dashQuotaTitle', span: 2, rows: 6, kind: 'panel' },
  { id: 'providers', labelKey: 'providers', span: 4, rows: 3, kind: 'panel' },
])

const SPEC_BY_ID = new Map(OVERVIEW_WIDGETS.map((spec) => [spec.id, spec]))

export function overviewWidgetSpec(id: OverviewWidgetId): OverviewWidgetSpec {
  return SPEC_BY_ID.get(id)!
}

export type OverviewLayoutItem = { id: OverviewWidgetId; hidden: boolean }

/** Every catalog widget exactly once, in reading order. */
export type OverviewLayout = readonly OverviewLayoutItem[]

export const DEFAULT_OVERVIEW_LAYOUT: OverviewLayout = Object.freeze(
  OVERVIEW_WIDGETS.map((spec) => Object.freeze({ id: spec.id, hidden: false })),
)

/** A stored arrangement is trusted only when it lists every catalog widget exactly once. */
export function parseOverviewLayout(raw: unknown): OverviewLayout | undefined {
  if (!Array.isArray(raw) || raw.length !== OVERVIEW_WIDGETS.length) return undefined
  const seen = new Set<string>()
  const items: OverviewLayoutItem[] = []
  for (const entry of raw) {
    if (entry === null || typeof entry !== 'object') return undefined
    const { id, hidden } = entry as { id?: unknown; hidden?: unknown }
    if (typeof id !== 'string' || !SPEC_BY_ID.has(id as OverviewWidgetId) || seen.has(id)) return undefined
    seen.add(id)
    items.push({ id: id as OverviewWidgetId, hidden: hidden === true })
  }
  return items
}

/**
 * Steps `id` one place earlier or later among the widgets on screen. Hidden
 * widgets are skipped unless `includeHidden` (the arrangement editor moves them
 * too). A widget at the edge stays where it is.
 */
export function moveOverviewWidget(
  layout: OverviewLayout,
  id: OverviewWidgetId,
  direction: -1 | 1,
  includeHidden = false,
): OverviewLayout {
  const shown = layout.filter((item) => includeHidden || !item.hidden)
  const position = shown.findIndex((item) => item.id === id)
  const neighbour = shown[position + direction]
  if (position < 0 || !neighbour) return layout
  const moving = shown[position]!
  return layout.map((item) => (item.id === moving.id ? neighbour : item.id === neighbour.id ? moving : item))
}

export function setOverviewWidgetHidden(layout: OverviewLayout, id: OverviewWidgetId, hidden: boolean): OverviewLayout {
  return layout.map((item) => (item.id === id && item.hidden !== hidden ? { ...item, hidden } : item))
}

export type OverviewPrefs = {
  period: OverviewPeriod
  /** The custom range's bounds; kept only when valid, used only under `custom`. */
  range: CustomRange | null
  compare: boolean
  layout: OverviewLayout
}

/** Browser preference holding the board's period, comparison switch and arrangement. */
export const OVERVIEW_PREFS_KEY = 'sepia.overview.v1'

const DEFAULT_PREFS: OverviewPrefs = { period: '30 days', range: null, compare: true, layout: DEFAULT_OVERVIEW_LAYOUT }

export function readOverviewPrefs(storage?: Pick<Storage, 'getItem'>): OverviewPrefs {
  try {
    const raw = (storage ?? window.localStorage).getItem(OVERVIEW_PREFS_KEY)
    if (!raw) return DEFAULT_PREFS
    const parsed = JSON.parse(raw) as Record<string, unknown>
    let period = (overviewPeriods as readonly string[]).includes(parsed.period as OverviewPeriod)
      ? parsed.period as OverviewPeriod
      : DEFAULT_PREFS.period
    const candidate = parsed.range as Partial<CustomRange> | null | undefined
    const range = candidate && typeof candidate.from === 'string' && typeof candidate.to === 'string'
      && customRangeError({ from: candidate.from, to: candidate.to }) === null
      ? { from: candidate.from, to: candidate.to }
      : null
    // A remembered custom period without usable bounds opens on the default window.
    if (period === 'custom' && range === null) period = DEFAULT_PREFS.period
    return {
      period,
      range,
      compare: typeof parsed.compare === 'boolean' ? parsed.compare : DEFAULT_PREFS.compare,
      layout: parseOverviewLayout(parsed.layout) ?? DEFAULT_OVERVIEW_LAYOUT,
    }
  } catch {
    return DEFAULT_PREFS
  }
}

/** False when the browser refuses storage (private mode, quota): the board still works, it just does not remember. */
export function writeOverviewPrefs(prefs: OverviewPrefs, storage?: Pick<Storage, 'setItem'>): boolean {
  try {
    ;(storage ?? window.localStorage).setItem(OVERVIEW_PREFS_KEY, JSON.stringify(prefs))
    return true
  } catch {
    return false
  }
}
