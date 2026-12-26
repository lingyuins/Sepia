import { splitExcludedProviders, type KeyPolicy, type KeyPolicyDraft } from './key-policy.ts'
import { requestPrivacy } from './privacy.ts'
import type { HeaderRule, ParamDefaultRule, ParamReplaceRule, PromptReplaceRule } from './rewrite'
import type { AttemptRecord, Plugin, ProtocolType, Provider, ProviderModelSyncStatus, RequestRecord, RouteRule } from './workspace'
import { clampWeight, normalizeRouteStrategy } from './route-strategy.ts'
type ProviderProtocol = ProtocolType
// Rewrite rule shapes are identical on the wire and in the UI; only the
// container field names differ (snake_case vs camelCase).
type WireRewrite = { headers?: HeaderRule[]; param_replace?: ParamReplaceRule[]; prompt_replace?: PromptReplaceRule[]; param_defaults?: ParamDefaultRule[] }

export type ApiProviderMonitor = { provider_id: number; enabled: boolean; interval_seconds: number; timeout_seconds: number; failure_threshold: number; recovery_threshold: number; status: string; consecutive_failures: number; consecutive_successes: number; last_checked_at: string | null; last_success_at: string | null; last_error: string; last_latency_ms: number | null }
export type ApiProviderMonitorCheck = { provider_id: number; checked_at: string; status: string; latency_ms: number | null; error: string }
export type ApiProviderMonitorHistory = { checks: ApiProviderMonitorCheck[] }
export type ApiProvider = { id: number; name: string; protocol: ProviderProtocol; endpoint: string; models: string[]; key_count: number; enabled: boolean; group_id: string; auto_sync_models?: boolean; model_sync_last_attempt_at?: string | null; model_sync_last_error?: string; model_sync_status?: ProviderModelSyncStatus | null; plugin_id?: string | null; proxy_pool_id?: number | null; mode?: 'single' | 'unified'; monitor?: ApiProviderMonitor; keys?: { id: number; models: string[] | null; endpoint_id?: number | null }[]; endpoints?: { id: number; endpoint: string; keys?: { id: number; models: string[] | null }[] }[] } & WireRewrite
export type ApiRoute = { id: number; slug: string; name: string; description: string; patterns: string[]; is_default: boolean; list_members: boolean; enabled: boolean; candidates: [number, string][]; strategy?: string; weights?: number[]; max_attempts?: number | null } & WireRewrite
export type ApiRequest = { id: string; protocol: string; model: string; requested_model?: string; route?: string; status: string; input_tokens: number; output_tokens: number; cost_micros: number; latency_ms: number; created_at: string; provider?: string; key?: string; client_ip?: string | null; user_agent?: string | null; reasoning_effort?: string | null; first_byte_ms?: number | null; cached_tokens?: number; cache_write_tokens?: number; reasoning_tokens?: number; has_body?: boolean; errors?: string[]; privacy?: unknown }
export type ApiRequestPage = { items: ApiRequest[]; total: number; page: number; page_size: number }
export type ApiLiveRequest = { request_id: string; input_tokens?: number; output_tokens?: number; cached_tokens?: number; cache_write_tokens?: number; reasoning_tokens?: number; output_chars?: number }
export type ApiLiveRequests = { requests: ApiLiveRequest[] }
export type ApiAttempt = { id: number; request_id: string; provider_id: number | null; provider_key_id: number | null; model: string; status: string; error: string | null; input_tokens: number; output_tokens: number; latency_ms: number; created_at: string }
export type ApiClientKey = { id: number; name: string; token_hint?: string | null; copyable?: boolean; models: string[]; token_limit: number; max_amount_micros: number; rpm: number; tpm: number; expires_at: string | null; enabled: boolean; mcp_enabled?: boolean; mcp_write?: boolean; model_groups?: number[]; ip_whitelist?: string[]; model_quotas?: Record<string, { rpm: number; tpm: number }>; allowed_groups?: string[]; excluded_providers?: number[] }
export type ApiGroup = { id: string; name: string; description: string }
export type ApiModelGroup = { id: number; name: string; description: string; members: string[]; created_at: string; updated_at: string }
export type ApiPlugin = { id: string; name: string; version: string; enabled: boolean; status: string; description: string; events: string[]; permissions: string[]; priority: number; has_ui: boolean; ui_title: string; config_schema: Record<string, unknown>; config: Record<string, unknown>; sha256: string; installed_at: string; updated_at: string }
export type ApiSettings = Partial<{ connect_timeout_seconds: number; first_byte_timeout_seconds: number; stream_idle_timeout_seconds: number; max_attempts: number; retry_after_cap_seconds: number; provider_monitor_interval_seconds: number; provider_monitor_timeout_seconds: number; provider_monitor_failure_threshold: number; provider_monitor_recovery_threshold: number; provider_monitor_exempt_status_codes: number[]; log_bodies: boolean; body_retention_days: number; model_normalize_router_prefixes: string[]; model_normalize_functional_suffixes: string[]; model_normalize_explicit_mappings: { variant: string; canonical: string }[]; ai_pool_enabled: boolean; mcp_server_enabled: boolean; proxy_pool_enabled: boolean; require_totp_for_key_copy: boolean; sing_box_path: string; workspace_name: string; gateway_deployment: 'local' | 'cloud'; gateway_protocol: 'http' | 'https'; gateway_host: string; gateway_port: string }>
export type ApiAnalyticsTotals = { requests: number; successful: number; failed?: number; cancelled?: number; in_flight?: number; input_tokens: number; output_tokens: number; cost_micros: number; latency_ms?: number; successful_latency_ms?: number; priced_requests?: number; unpriced_requests?: number }
// `by_provider` splits upstream attempts from distinct client requests;
// `by_provider_series` shares the `series` bucket keys and omits empty buckets.
export type ApiProviderAggregate = { provider_id: number | null; attempts: number; requests: number; successful_requests: number; successful_attempts: number; latency_ms: number }
export type ApiProviderSeriesPoint = { time: string; provider_id: number | null; attempts: number; successful_attempts?: number }
export type ApiAnalytics = ApiAnalyticsTotals & { previous_totals?: ApiAnalyticsTotals | null; window?: { from: string | null; to: string | null; bucket_seconds: number }; coverage?: { has_usage: boolean; first_request_at: string | null; latest_request_at: string | null }; series?: { time: string; requests: number; successful: number; cost_micros: number; tokens: number; latency_ms: number }[]; by_model?: { model: string; requests: number }[]; by_provider?: ApiProviderAggregate[]; by_provider_series?: ApiProviderSeriesPoint[]; by_route?: { route: string; requests: number; successful: number; tokens: number; latency_ms: number }[] }
export type ApiProxyPool = { id: number; name: string; enabled: boolean; strategy: string; fail_threshold: number; cooldown_seconds: number; entry_count: number }
export type ApiProxyEntry = { id: number; pool_id: number; scheme: string; host: string; port: number; username: string; has_secret: boolean; enabled: boolean; source: string; subscription_id: number | null; position: number; is_tunnel: boolean; local_port: number | null }
export type ApiProxyHealth = { consecutive_failures: number; cooldown_until: string | null; last_error: string; last_latency_ms: number | null }
export type ApiProxySubscription = { id: number; pool_id: number; url_masked: string; format: string; refresh_seconds: number; enabled: boolean; last_refreshed_at: string | null; last_error: string; last_imported: number; last_skipped: number }
export type ApiTunnelStatus = { state: string; binary_path: string; version: string; error: string; entries: number; ready: number }

export class ApiError extends Error {
  readonly status: number

  constructor(message: string, status: number) {
    super(message)
    this.name = 'ApiError'
    this.status = status
  }
}

export function apiClient(fetcher: typeof fetch = fetch) {
  return async <T>(url: string, options: RequestInit = {}): Promise<T> => {
    const isForm = typeof FormData !== 'undefined' && options.body instanceof FormData
    const response = await fetcher(url, {
      credentials: 'same-origin',
      ...options,
      headers: {
        ...(options.body && !isForm ? { 'content-type': 'application/json' } : {}),
        ...options.headers,
      },
    })
    const text = response.status === 204 ? '' : await response.text()
    let body: unknown = {}
    if (text.trim()) {
      try {
        body = JSON.parse(text)
      } catch {
        if (response.ok || response.headers.get('content-type')?.includes('application/json')) {
          throw new ApiError(`Gateway returned invalid JSON (${response.status})`, response.status)
        }
      }
    }
    if (!response.ok) {
      const message = typeof body === 'object' && body !== null && 'error' in body
        ? (body.error as { message?: string } | null)?.message
        : undefined
      throw new ApiError(message || `Request failed (${response.status})`, response.status)
    }
    return body as T
  }
}
export const api = apiClient()
const color = ['#dcf1d2', '#e8cdb7', '#c5d9ef', '#c8c5ee']
// The gateway derives this shape from the status sentence it stores; an absent
// or unrecognized one leaves that sentence to be shown as-is.
export function modelSyncStatusOf(status: ProviderModelSyncStatus | null | undefined): ProviderModelSyncStatus | null {
  if (status?.kind === 'failed') return { kind: 'failed' }
  if (status?.kind === 'partial') return { kind: 'partial', answered: status.answered, total: status.total, failed: status.failed }
  return null
}
export function mapProvider(provider: ApiProvider): Provider {
  const monitor = provider.monitor
  return { id: provider.id, name: provider.name, short: provider.name.charAt(0).toUpperCase(), type: provider.protocol, models: provider.models.length, latency: 0, success: '—', requests: '0', attempts: '0', color: color[provider.id % color.length], enabled: provider.enabled, endpoint: provider.endpoint, autoSyncModels: provider.auto_sync_models ?? false, modelSyncLastAttemptAt: provider.model_sync_last_attempt_at ?? null, modelSyncLastError: provider.model_sync_last_error ?? '', modelSyncStatus: modelSyncStatusOf(provider.model_sync_status), pluginId: provider.plugin_id ?? undefined, proxyPoolId: provider.proxy_pool_id ?? null, mode: provider.mode === 'unified' ? 'unified' : 'single', endpoints: (provider.endpoints || []).map((entry) => ({ id: entry.id, endpoint: entry.endpoint, keys: (entry.keys || []).map((key) => ({ id: key.id, models: key.models, endpointId: entry.id })) })), group: provider.group_id, modelsList: provider.models, keyCount: provider.key_count, keyScopes: provider.keys?.map((key) => ({ id: key.id, models: key.models, endpointId: key.endpoint_id ?? undefined })), headers: provider.headers || [], paramReplace: provider.param_replace || [], promptReplace: provider.prompt_replace || [], paramDefaults: provider.param_defaults || [], monitor: monitor ? { providerId: monitor.provider_id, enabled: monitor.enabled, intervalSeconds: monitor.interval_seconds, timeoutSeconds: monitor.timeout_seconds, failureThreshold: monitor.failure_threshold, recoveryThreshold: monitor.recovery_threshold, status: monitor.status, consecutiveFailures: monitor.consecutive_failures, consecutiveSuccesses: monitor.consecutive_successes, lastCheckedAt: monitor.last_checked_at, lastSuccessAt: monitor.last_success_at, lastError: monitor.last_error, lastLatencyMs: monitor.last_latency_ms } : undefined }
}
export function providerMonitorInput(provider: Provider) {
  return { enabled: provider.monitor?.enabled ?? false }
}
export function mapRoute(route: ApiRoute, providers: Provider[]): RouteRule {
  const candidates = route.candidates.map(([provider, model], index) => ({
    id: `${route.id}-${index}`,
    provider: providers.find((item) => item.id === provider)?.name || String(provider),
    model,
    enabled: true,
    weight: clampWeight(route.weights?.[index] ?? 1),
  }))
  return {
    id: route.id,
    name: route.name || route.slug,
    slug: route.slug,
    description: route.description || '',
    strategy: normalizeRouteStrategy(route.strategy),
    active: route.enabled,
    requests: '0',
    candidates,
    maxAttempts: route.max_attempts ?? null,
    patterns: route.patterns,
    listMembers: route.list_members,
    isDefault: route.is_default,
    headers: route.headers || [],
    paramReplace: route.param_replace || [],
    promptReplace: route.prompt_replace || [],
    paramDefaults: route.param_defaults || [],
  }
}
export function mapRequest(request: ApiRequest): RequestRecord {
  const total = request.input_tokens + request.output_tokens
  return {
    id: request.id,
    createdAt: request.created_at,
    time: '',
    model: request.model || 'unknown',
    requestedModel: request.requested_model || request.model || 'unknown',
    provider: request.provider || '—',
    tokens: String(total),
    inputTokens: request.input_tokens,
    outputTokens: request.output_tokens,
    latency: `${request.latency_ms} ms`,
    latencyMs: request.latency_ms,
    status: request.status,
    key: request.key || '—',
    cost: `$${(request.cost_micros / 1000000).toFixed(6)}`,
    route: request.route || '—',
    clientIp: request.client_ip ?? null,
    userAgent: request.user_agent ?? null,
    reasoningEffort: request.reasoning_effort ?? null,
    privacy: requestPrivacy(request.privacy),
    firstByteMs: request.first_byte_ms ?? null,
    cachedTokens: request.cached_tokens ?? 0,
    cacheWriteTokens: request.cache_write_tokens ?? 0,
    reasoningTokens: request.reasoning_tokens ?? 0,
    protocol: request.protocol,
    hasBody: request.has_body === true,
    errors: request.errors ?? [],
  }
}
export function mapAttempt(attempt: ApiAttempt): AttemptRecord {
  return { id: attempt.id, requestId: attempt.request_id, providerId: attempt.provider_id, providerKeyId: attempt.provider_key_id, model: attempt.model, status: attempt.status, error: attempt.error, inputTokens: attempt.input_tokens, outputTokens: attempt.output_tokens, latencyMs: attempt.latency_ms, createdAt: attempt.created_at }
}
export function mapPlugin(plugin: ApiPlugin): Plugin {
  return { id: plugin.id, name: plugin.name, description: plugin.description, version: plugin.version, enabled: plugin.enabled, status: plugin.status, events: plugin.events, permissions: plugin.permissions, priority: plugin.priority, hasUi: plugin.has_ui, uiTitle: plugin.ui_title, configSchema: plugin.config_schema || {}, config: plugin.config || {}, sha256: plugin.sha256, installedAt: plugin.installed_at, updatedAt: plugin.updated_at }
}
export type ProviderKeyDraft = { value: string; models: string[] | null; endpointId?: number; storedId?: number | null }
type RewriteSource = { headers?: HeaderRule[]; paramReplace?: ParamReplaceRule[]; promptReplace?: PromptReplaceRule[]; paramDefaults?: ParamDefaultRule[] }
function rewriteWire(source: RewriteSource): WireRewrite {
  return {
    headers: source.headers || [],
    param_replace: source.paramReplace || [],
    prompt_replace: source.promptReplace || [],
    param_defaults: (source.paramDefaults || []).map(({ field, value }) => ({ field, value })),
  }
}
export function providerInput(provider: Provider, keyDrafts: ProviderKeyDraft[] = [], removedKeyIds?: number[]) {
  // Stored-key edits with a new value replace that row in place and travel
  // only through key_replacements: they never enter secrets/key_models or
  // removed_key_ids. Blank stored keys keep the existing row untouched.
  const replacements = keyDrafts.flatMap((key) =>
    key.storedId !== undefined && key.storedId !== null && key.value.trim()
      ? [{ key_id: key.storedId, secret: key.value.trim() }]
      : [])
  const entered = keyDrafts.filter((key) => key.value.trim() && (key.storedId === undefined || key.storedId === null))
  const base = {
    name: provider.name,
    protocol: provider.type,
    endpoint: provider.endpoint,
    models: provider.modelsList,
    secret: entered[0]?.value.trim() || '',
    secrets: entered.map((key) => key.value.trim()),
    key_models: entered
      .filter((key) => key.models !== null)
      .map((key) => ({ secret: key.value.trim(), models: key.models })),
    group_id: provider.group,
    enabled: provider.enabled,
    mode: provider.mode,
    proxy_pool_id: provider.proxyPoolId ?? null,
    ...(provider.pluginId !== undefined ? { plugin_id: provider.pluginId } : {}),
    ...rewriteWire(provider),
    ...(removedKeyIds !== undefined || replacements.length
      ? {
          key_updates: keyScopeChanges(provider.keyScopes || [], keyDrafts),
          ...(removedKeyIds !== undefined ? { removed_key_ids: removedKeyIds } : {}),
          ...(replacements.length ? { key_replacements: replacements } : {}),
        }
      : {}),
  }
  if (!provider.endpoints.length) return base
  const active = provider.mode === 'unified' ? provider.endpoints : provider.endpoints.slice(0, 1)
  const endpoints = active.map((entry) => {
    const enteredKeys = entered.filter((key) => key.endpointId === entry.id)
    return { id: entry.id > 0 ? entry.id : null, endpoint: entry.endpoint, secrets: enteredKeys.map((key) => key.value.trim()), key_models: enteredKeys.filter((key) => key.models !== null).map((key) => ({ secret: key.value.trim(), models: key.models })) }
  })
  return { ...base, endpoint: endpoints[0]?.endpoint || provider.endpoint, secret: endpoints[0]?.secrets[0] || '', secrets: endpoints[0]?.secrets || [], key_models: endpoints[0]?.key_models || [], endpoints }
}
// Scope edits of already-stored keys are matched by stored key id, never by
// draft position: adding or removing keys shifts positions and would otherwise
// rewrite the wrong key's model scope. Stored keys keep their scope across a
// value replacement unless the draft explicitly changed it; new keys persist
// their scope with their address in that same request.
export function keyScopeChanges(
  scopes: { id: number; models: string[] | null }[],
  drafts: ProviderKeyDraft[],
): { id: number; models: string[] | null }[] {
  return scopes.flatMap((scope) => {
    const draft = drafts.find((key) => key.storedId === scope.id)
    if (!draft) return []
    if (JSON.stringify(scope.models) === JSON.stringify(draft.models)) return []
    return [{ id: scope.id, models: draft.models }]
  })
}
function expirationDraft(value: string | null): string {
  if (!value) return ''
  const date = new Date(value)
  const part = (value: number) => String(value).padStart(2, '0')
  return `${date.getFullYear()}-${part(date.getMonth() + 1)}-${part(date.getDate())}T${part(date.getHours())}:${part(date.getMinutes())}`
}
export function keyInput(policy: KeyPolicy, original?: ApiClientKey, providers?: Provider[]) {
  // Unchanged minute-precision UI values must retain the original seconds and
  // offset, especially for expired keys whose metadata is still editable.
  const expiresAt = original && policy.expiresAt === (expirationDraft(original.expires_at) || null)
    ? original.expires_at
    : policy.expiresAt ? new Date(policy.expiresAt).toISOString() : null
  return {
    name: policy.name,
    models: policy.models,
    token_limit: policy.tokenLimit || 0,
    max_amount_micros: Math.round((policy.maxAmount || 0) * 1000000),
    rpm: policy.rpm,
    tpm: policy.tpm,
    expires_at: expiresAt,
    mcp_enabled: policy.mcpEnabled === true,
    mcp_write: policy.mcpEnabled === true && policy.mcpWrite === true,
    ...(providers ? { enabled: policy.enabled, policy: policyInput(policy, providers) } : {}),
  }
}
// Creation is the only request that may carry key material. Metadata edits
// reuse `keyInput`, which never emits `secret`, even when the original key is
// hash-only and its plaintext is unknown. A blank custom value omits `secret`
// so the gateway generates random key material.
export function keyCreateInput(policy: KeyPolicy, providers?: Provider[]) {
  const input = keyInput(policy, undefined, providers)
  return policy.customValue ? { ...input, secret: policy.customValue } : input
}
// Prefills the edit dialog from a stored key. Scope entries are split back
// into the two independent selections by the current route catalog; entries
// that match neither stay in providerModels so saving never silently drops
// stored grants (including ones a model group authorizes).
export function keyEditDraft(key: ApiClientKey, routeSlugs: string[]): KeyPolicyDraft {
  const routeSet = new Set(routeSlugs)
  return {
    name: key.name,
    customValue: '',
    maxAmount: key.max_amount_micros ? String(key.max_amount_micros / 1000000) : '',
    tokenLimit: key.token_limit ? String(key.token_limit) : '',
    rpm: String(key.rpm),
    tpm: String(key.tpm),
    modelQuotas: Object.keys(key.model_quotas ?? {}).length ? JSON.stringify(key.model_quotas) : '',
    ipWhitelist: (key.ip_whitelist ?? []).join(', '),
    expiresAt: expirationDraft(key.expires_at),
    routeModels: key.models.filter((model) => routeSet.has(model)),
    providerModels: key.models.filter((model) => !routeSet.has(model)),
    allowedGroups: key.allowed_groups ?? [],
    modelGroups: key.model_groups ?? [],
    excludedProviders: [...new Set(key.excluded_providers ?? [])],
    enabled: key.enabled,
    mcpEnabled: key.mcp_enabled === true,
    mcpWrite: key.mcp_enabled === true && key.mcp_write === true,
  }
}
export function policyInput(policy: KeyPolicy, providers: Provider[]) {
  return { ip_whitelist: policy.ipWhitelist, model_quotas: policy.modelQuotas, allowed_groups: policy.allowedGroups, model_groups: policy.modelGroups ?? [], excluded_providers: splitExcludedProviders(policy.excludedProviders, providers).valid }
}
export function routeInput(route: RouteRule, providers: Provider[]) {
  const enabled = (route.candidates || []).filter((candidate) => candidate.enabled)
  const candidates = enabled.map((candidate) => { const provider = providers.find((item) => item.name === candidate.provider); if (!provider) throw new Error(`Unknown provider: ${candidate.provider}`); return [provider.id, candidate.model] as [number, string] })
  return { slug: route.slug, name: route.name, description: route.description, patterns: route.patterns, is_default: route.isDefault === true, list_members: route.listMembers === true, enabled: route.active, candidates, strategy: normalizeRouteStrategy(route.strategy), weights: enabled.map((candidate) => clampWeight(candidate.weight ?? 1)), max_attempts: route.maxAttempts ?? null, ...rewriteWire(route) }
}
