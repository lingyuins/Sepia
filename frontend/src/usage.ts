// Wire shape of `GET /api/v1/usage` (the REST projection of `Store::usage_for`,
// which the MCP `get_usage` tool already used). The label field name follows
// `group_by`, and identity columns are present only for the key/provider
// dimensions because `client_keys.name` has no unique constraint.
export type UsageDimension = 'key' | 'model' | 'upstream_model' | 'provider' | 'route' | 'client'

export const usageDimensions: UsageDimension[] = ['key', 'model', 'upstream_model', 'provider', 'route', 'client']

/** The dimension label and identity columns shared by usage aggregates and series rows. */
export type UsageDimensionFields = {
  key?: string
  route?: string
  provider?: string
  model?: string
  upstream_model?: string
  client?: string
  client_key_id?: number | null
  provider_id?: number | null
}

export type UsageMeasures = {
  requests: number
  successful: number
  input_tokens: number
  output_tokens: number
  cached_tokens: number
  reasoning_tokens: number
  cost_micros: number
  // Averages over successful requests only; null when the window has none.
  avg_first_byte_ms?: number | null
  last_active?: string | null
}

export type UsageGroup = UsageMeasures & {
  key?: string
  route?: string
  provider?: string
  model?: string
  upstream_model?: string
  client?: string
  client_key_id?: number | null
  provider_id?: number | null
  /** `group_by=key` rows nest the key's called-model breakdown (requested names). */
  models?: { model: string; requests: number; input_tokens: number; output_tokens: number; cost_micros: number }[]
}

export type UsageResponse = {
  period: string
  group_by: string
  window?: { from: string | null; to: string | null; bucket_seconds: number }
  totals: UsageMeasures
  groups: UsageGroup[]
}

// `GET /api/v1/usage/series`: one row per bucket and dimension label. Buckets
// without traffic are omitted (the console zero-fills them) and rows carry no
// success or latency measures — do not reuse `UsageMeasures` here.
export type UsageSeriesRow = {
  time: string
  requests: number
  input_tokens: number
  output_tokens: number
  cached_tokens: number
  reasoning_tokens: number
  cost_micros: number
  key?: string
  route?: string
  provider?: string
  model?: string
  upstream_model?: string
  client?: string
  client_key_id?: number | null
  provider_id?: number | null
}

export type UsageSeriesResponse = {
  period: string
  group_by: string
  window?: { from: string | null; to: string | null; bucket_seconds: number }
  series: UsageSeriesRow[]
}

// `GET /api/v1/usage/live?window=<1..3600>`: the last N seconds grouped by
// client key and model. `tps` is output tokens over the whole window.
export type LiveUsageGroup = {
  key_id: number | null
  model: string
  requests: number
  tokens: number
  input_tokens: number
  cached_tokens: number
  tps: number
  cache_rate: number
}

export type LiveUsageResponse = {
  window_seconds: number
  groups: LiveUsageGroup[]
}

// `GET /api/v1/keys/usage?period=`: every stored key is present with zeros for an
// idle window. The three quota counters are window independent (all-time token
// usage, today's amount, the current UTC minute).
export type KeyUsageRow = {
  key_id: number
  requests: number
  successful: number
  tokens: number
  cost_micros: number
  token_limit_used: number
  amount_used_today_micros: number
  rpm_used: number
  tpm_used: number
}

export type KeyUsageResponse = { keys: KeyUsageRow[] }

// `GET /api/v1/usage/routing?window=<1..3600>`: per-request attempt chains over
// the last N seconds (judged by request END time), plus the live upstream-key
// cooldowns. Cancelled requests are excluded server-side.
export type RoutingAttemptWire = {
  provider_id: number | null
  provider_key_id: number | null
  status: string
  error: string | null
  latency_ms: number
}

export type RoutingRecordWire = {
  request_id: string
  created_at: string
  latency_ms: number
  client_key_id: number | null
  key_name: string
  route: string | null
  model: string
  status: string
  user_agent: string | null
  attempts: RoutingAttemptWire[]
}

export type UsageRoutingResponse = {
  window_seconds: number
  records: RoutingRecordWire[]
  cooldowns: { provider_key_id: number; until: string }[]
}

export function usageLabel(group: UsageDimensionFields, dimension: UsageDimension): string {
  return group[dimension] ?? ''
}

// `key` and `provider` rows carry a stable id; `model`, `route` and `client`
// rows are identified by their label alone.
export function usageIdentity(
  group: Pick<UsageDimensionFields, 'client_key_id' | 'provider_id'>,
  dimension: UsageDimension,
): number | null {
  if (dimension === 'key') return group.client_key_id ?? null
  if (dimension === 'provider') return group.provider_id ?? null
  return null
}

/** Identity key for a series row: ids for key/provider, display label otherwise. */
export function usageSeriesIdentity(row: UsageSeriesRow, dimension: UsageDimension): string {
  const identity = usageIdentity(row, dimension)
  return identity === null ? `${dimension}:${usageLabel(row, dimension)}` : `${dimension}:id:${identity}`
}

export type UsageTrendGroup = {
  key: string
  label: string
  /** Legend name; duplicate display labels get their numeric id appended. */
  name: string
  identity: number | null
  total: number
}

/**
 * Aggregates series rows by dimension identity (never display label alone),
 * keeps the heaviest `limit` groups and names them for the chart legend. Two
 * keys or providers sharing a display name stay separate bars and get their
 * id appended so the legend can tell them apart.
 */
export function usageTrendGroups(
  rows: readonly UsageSeriesRow[] | undefined,
  dimension: UsageDimension,
  value: (row: UsageSeriesRow) => number,
  limit: number,
  fallbackLabel: string,
): { groups: UsageTrendGroup[]; hasOther: boolean } {
  const totals = new Map<string, { label: string; identity: number | null; total: number }>()
  for (const row of rows ?? []) {
    const key = usageSeriesIdentity(row, dimension)
    const entry = totals.get(key) ?? {
      label: usageLabel(row, dimension),
      identity: usageIdentity(row, dimension),
      total: 0,
    }
    entry.total += value(row)
    totals.set(key, entry)
  }
  const ordered = [...totals.entries()]
    .sort((left, right) => right[1].total - left[1].total || left[1].label.localeCompare(right[1].label))
    .slice(0, Math.max(0, limit))
  const rawNames = ordered.map(([, entry]) => entry.label || fallbackLabel)
  const counts = new Map<string, number>()
  for (const name of rawNames) counts.set(name, (counts.get(name) ?? 0) + 1)
  const groups = ordered.map(([key, entry], index): UsageTrendGroup => {
    const raw = rawNames[index]!
    const duplicate = (counts.get(raw) ?? 0) > 1
    return {
      key,
      label: entry.label,
      name: duplicate && entry.identity !== null ? `${raw} #${entry.identity}` : raw,
      identity: entry.identity,
      total: entry.total,
    }
  })
  return { groups, hasOther: totals.size > groups.length }
}

/**
 * Key-group rows shown on a receipt: unfiltered receipts keep every key row,
 * including traffic detached from a hard-deleted key (client_key_id NULL); a
 * selected key filter shows only that key's rows.
 */
export function receiptKeyGroups(groups: readonly UsageGroup[] | undefined, keyFilter: number | null): UsageGroup[] {
  return (groups ?? []).filter((group) => keyFilter === null || group.client_key_id === keyFilter)
}

// The gateway normalizes every upstream protocol so `input_tokens` includes
// the cached and the cache-write tokens, which makes this ratio exact instead
// of an approximation across a mixed-protocol aggregate.
export function cacheReadRate(group: UsageMeasures): number | null {
  return group.input_tokens > 0 ? group.cached_tokens / group.input_tokens : null
}

export function reasoningShare(group: UsageMeasures): number | null {
  return group.output_tokens > 0 ? group.reasoning_tokens / group.output_tokens : null
}

export function successRate(group: UsageMeasures): number | null {
  return group.requests > 0 ? group.successful / group.requests : null
}

// A zero total has no share at all: null renders as an em dash instead of a
// fabricated 0%.
export function shareOf(value: number, total: number): number | null {
  return total > 0 ? value / total : null
}

export function totalTokens(group: UsageMeasures): number {
  return group.input_tokens + group.output_tokens
}

export function formatCostMicros(micros: number): string {
  if (!Number.isFinite(micros) || micros <= 0) return '$0'
  const dollars = micros / 1_000_000
  // Anything below half of the smallest printed digit would round to a
  // misleading `$0.0000`, so it reports the bound instead.
  if (dollars < 0.00005) return '$<0.0001'
  return `$${dollars >= 100 ? dollars.toFixed(0) : dollars >= 1 ? dollars.toFixed(2) : dollars.toFixed(4)}`
}

export function formatShare(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return '—'
  return `${(value * 100).toFixed(value >= 0.9995 ? 0 : 1)}%`
}

export function formatCount(value: number, locale: string): string {
  return Math.round(value).toLocaleString(locale)
}

export type UsageMetric = 'cost' | 'tokens' | 'requests' | 'output'

export function usageMetricValue(group: UsageGroup, metric: UsageMetric): number {
  if (metric === 'cost') return group.cost_micros
  if (metric === 'tokens') return totalTokens(group)
  if (metric === 'output') return group.output_tokens
  return group.requests
}

export function rankUsageGroups(groups: UsageGroup[], metric: UsageMetric): UsageGroup[] {
  return [...groups].sort((a, b) => usageMetricValue(b, metric) - usageMetricValue(a, metric))
}

// Series rows carry no `successful`/latency measures, so the metric value is
// computed from the fields they do have.
export function usageSeriesValue(row: UsageSeriesRow, metric: UsageMetric): number {
  if (metric === 'cost') return row.cost_micros
  if (metric === 'tokens') return row.input_tokens + row.output_tokens
  if (metric === 'output') return row.output_tokens
  return row.requests
}

export function formatFirstByteMs(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value) || value <= 0) return '—'
  return `${Math.round(value)} ms`
}

export function formatLastActive(value: string | null | undefined, locale: string): string {
  if (!value) return '—'
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  return date.toLocaleString(locale, {
    month: 'numeric',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  })
}

// `group_by=client` aggregates the RAW stored User-Agent (capped at 256 bytes
// by the gateway), so the console maps a family name for display and keeps the
// raw value for the tooltip. An unknown agent falls back to the raw string.
const clientFamilies: [RegExp, string][] = [
  [/opencode/i, 'OpenCode'],
  // claude-cli is Claude Code's own User-Agent (`claude-cli/2.1.0 (external, cli)`).
  [/claude[-_ ]?(code|cli)/i, 'Claude Code'],
  [/codex/i, 'Codex'],
  [/cursor/i, 'Cursor'],
  [/cline/i, 'Cline'],
  [/roo[-_ ]?code/i, 'Roo Code'],
  [/aider/i, 'Aider'],
  [/continue/i, 'Continue'],
  [/python-httpx|httpx/i, 'Python HTTPX'],
  [/python-requests/i, 'Python Requests'],
  [/openai[/-]python|openai-python/i, 'OpenAI SDK'],
  [/anthropic/i, 'Anthropic SDK'],
  [/google[-_ ]?genai|generativelanguage|googleapis/i, 'Google SDK'],
  [/ai-sdk|vercel/i, 'Vercel AI SDK'],
  [/langchain/i, 'LangChain'],
  [/llamaindex|llama-index/i, 'LlamaIndex'],
  [/node-fetch|undici/i, 'Node'],
  [/deno/i, 'Deno'],
  [/bun\//i, 'Bun'],
  [/go-http-client/i, 'Go'],
  [/okhttp|java\//i, 'Java'],
  [/axios/i, 'axios'],
  [/postman/i, 'Postman'],
  [/insomnia/i, 'Insomnia'],
  [/httpie/i, 'HTTPie'],
  [/wget/i, 'Wget'],
  [/curl/i, 'curl'],
  [/mozilla\//i, 'Browser'],
]

export function clientFamily(userAgent: string | null | undefined): string {
  const raw = (userAgent ?? '').trim()
  if (!raw) return ''
  for (const [pattern, family] of clientFamilies) {
    if (pattern.test(raw)) return family
  }
  return raw
}
