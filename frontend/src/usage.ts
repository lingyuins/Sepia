// Wire shape of `GET /api/v1/usage` (the REST projection of `Store::usage_for`,
// which the MCP `get_usage` tool already used). The label field name follows
// `group_by`, and identity columns are present only for the key/provider
// dimensions because `client_keys.name` has no unique constraint.
export type UsageDimension = 'key' | 'model' | 'provider' | 'route'

export const usageDimensions: UsageDimension[] = ['key', 'model', 'provider', 'route']

export type UsageMeasures = {
  requests: number
  successful: number
  input_tokens: number
  output_tokens: number
  cached_tokens: number
  reasoning_tokens: number
  cost_micros: number
}

export type UsageGroup = UsageMeasures & {
  key?: string
  route?: string
  provider?: string
  model?: string
  client_key_id?: number | null
  provider_id?: number | null
}

export type UsageResponse = {
  period: string
  group_by: string
  totals: UsageMeasures
  groups: UsageGroup[]
}

export function usageLabel(group: UsageGroup, dimension: UsageDimension): string {
  return group[dimension] ?? ''
}

// `key` and `provider` rows carry a stable id; `model` and `route` rows are
// identified by their label alone.
export function usageIdentity(group: UsageGroup, dimension: UsageDimension): number | null {
  if (dimension === 'key') return group.client_key_id ?? null
  if (dimension === 'provider') return group.provider_id ?? null
  return null
}

// OpenAI/Gemini usage counts include cached tokens in `input_tokens` while
// Anthropic excludes them, so across a mixed-protocol aggregate this ratio is
// an approximation — the UI discloses that instead of pretending otherwise.
export function cacheReadRate(group: UsageMeasures): number | null {
  return group.input_tokens > 0 ? group.cached_tokens / group.input_tokens : null
}

export function reasoningShare(group: UsageMeasures): number | null {
  return group.output_tokens > 0 ? group.reasoning_tokens / group.output_tokens : null
}

export function successRate(group: UsageMeasures): number | null {
  return group.requests > 0 ? group.successful / group.requests : null
}

export function shareOf(value: number, total: number): number {
  return total > 0 ? value / total : 0
}

export function totalTokens(group: UsageMeasures): number {
  return group.input_tokens + group.output_tokens
}

export function formatCostMicros(micros: number): string {
  if (!Number.isFinite(micros) || micros <= 0) return '$0'
  const dollars = micros / 1_000_000
  return `$${dollars >= 100 ? dollars.toFixed(0) : dollars >= 1 ? dollars.toFixed(2) : dollars.toFixed(4)}`
}

export function formatShare(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return '—'
  return `${(value * 100).toFixed(value >= 0.995 ? 0 : 1)}%`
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
