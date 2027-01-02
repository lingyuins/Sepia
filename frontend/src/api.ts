import { splitExcludedProviders, type KeyPolicy, type KeyPolicyDraft } from './key-policy.ts'
import { readCache } from './read-cache.ts'
import { parsePluginList } from './plugin-config.ts'
import { requestPrivacy } from './privacy.ts'
import { translations, type Language, type TranslationKey } from './i18n.ts'
import { readBrowserSettings } from './settings.ts'
import type { ThemeModeChoice, ThemeSkin } from './theme.ts'
import type { NavLayout } from './nav.ts'
import { translate } from './translation.ts'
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
export type ApiProvider = { id: number; name: string; protocol: ProviderProtocol; endpoint: string; endpoint_requires_edit?: boolean; models: string[]; key_count: number; enabled: boolean; group_id: string; auto_sync_models?: boolean; model_sync_last_attempt_at?: string | null; model_sync_last_error?: string; model_sync_status?: ProviderModelSyncStatus | null; plugin_id?: string | null; proxy_pool_id?: number | null; mode?: 'single' | 'unified'; monitor?: ApiProviderMonitor; keys?: { id: number; models: string[] | null; endpoint_id?: number | null }[]; endpoints?: { id: number; endpoint: string; endpoint_requires_edit?: boolean; keys?: { id: number; models: string[] | null }[] }[] } & WireRewrite
export type ApiRoute = { id: number; slug: string; name: string; description: string; patterns: string[]; is_default: boolean; list_members: boolean; enabled: boolean; candidates: [number, string][]; strategy?: string; weights?: number[]; max_attempts?: number | null } & WireRewrite
export type ApiRequest = { id: string; protocol: string; served_protocol?: string | null; model: string; requested_model?: string; route?: string; status: string; input_tokens: number; output_tokens: number; cost_micros: number; latency_ms: number; created_at: string; provider?: string; key?: string; client_ip?: string | null; user_agent?: string | null; reasoning_effort?: string | null; origin_site?: string; first_byte_ms?: number | null; cached_tokens?: number; cache_write_tokens?: number; reasoning_tokens?: number; has_body?: boolean; errors?: string[]; privacy?: unknown }
export type ApiRequestPage = { items: ApiRequest[]; total: null; has_more: boolean; page: number; page_size: number }
export type ApiLiveRequest = { request_id: string; input_tokens?: number; output_tokens?: number; cached_tokens?: number; cache_write_tokens?: number; reasoning_tokens?: number; output_chars?: number }
export type ApiLiveRequests = { requests: ApiLiveRequest[] }
export type ApiAttempt = { id: number; request_id: string; provider_id: number | null; provider_key_id: number | null; model: string; protocol?: string | null; status: string; error: string | null; input_tokens: number; output_tokens: number; latency_ms: number; created_at: string }
export type ApiClientKey = { id: number; name: string; token_hint?: string | null; copyable?: boolean; models: string[]; token_limit: number; max_amount_micros: number; rpm: number; tpm: number; expires_at: string | null; enabled: boolean; mcp_enabled?: boolean; mcp_write?: boolean; model_groups?: number[]; ip_whitelist?: string[]; model_quotas?: Record<string, { rpm: number; tpm: number }>; allowed_groups?: string[]; excluded_providers?: number[] }
export type ApiGroup = { id: string; name: string; description: string }
export type ApiModelGroup = { id: number; name: string; description: string; members: string[]; created_at: string; updated_at: string }
export type ApiPlugin = { id: string; name: string; version: string; enabled: boolean; status: string; description: string; events: string[]; permissions: string[]; http_origins?: string[]; http_origins_invalid?: boolean; priority: number; has_ui: boolean; ui_title: string; config_schema: Record<string, unknown>; config: Record<string, unknown>; sha256: string; installed_at: string; updated_at: string }
/** The console theme the gateway shares with every browser, answered by the public status endpoint. */
export type ApiSharedTheme = {
  skin: ThemeSkin
  mode: ThemeModeChoice
  accent: string
  log_style: 'sepia' | 'octopus'
  nav_layout: NavLayout
  sidebar_width: number
}
export type ApiSettings = Partial<{ shared_theme_enabled?: boolean; shared_theme_skin?: ThemeSkin; shared_theme_mode?: ThemeModeChoice; shared_theme_accent?: string; shared_theme_log_style?: 'sepia' | 'octopus'; shared_theme_nav_layout?: NavLayout; shared_theme_sidebar_width?: number; connect_timeout_seconds: number; first_byte_timeout_seconds: number; stream_idle_timeout_seconds: number; max_attempts: number; retry_after_cap_seconds: number; key_login_max_failed: number; provider_monitor_interval_seconds: number; provider_monitor_timeout_seconds: number; provider_monitor_failure_threshold: number; provider_monitor_recovery_threshold: number; provider_monitor_exempt_status_codes: number[]; log_bodies: boolean; body_retention_days: number; stats_retention_days: number; model_normalize_router_prefixes: string[]; model_normalize_functional_suffixes: string[]; model_normalize_explicit_mappings: { variant: string; canonical: string }[]; ai_pool_enabled: boolean; mcp_server_enabled: boolean; proxy_pool_enabled: boolean; require_totp_for_key_copy: boolean; sing_box_path: string; update_mirrors: string[]; workspace_name: string; gateway_deployment: 'local' | 'cloud'; gateway_protocol: 'http' | 'https'; gateway_host: string; gateway_port: string }>
export type ApiAnalyticsTotals = { requests: number; successful: number; failed?: number; cancelled?: number; in_flight?: number; input_tokens: number; output_tokens: number; cost_micros: number; latency_ms?: number; successful_latency_ms?: number; priced_requests?: number; unpriced_requests?: number }
// `by_provider` splits upstream attempts from distinct client requests;
// `by_provider_series` shares the `series` bucket keys and omits empty buckets.
export type ApiProviderAggregate = { provider_id: number | null; attempts: number; requests: number; successful_requests: number; successful_attempts: number; latency_ms: number }
export type ApiProviderSeriesPoint = { time: string; provider_id: number | null; attempts: number; successful_attempts?: number }
export type ApiAnalytics = ApiAnalyticsTotals & { previous_totals?: ApiAnalyticsTotals | null; window?: { from: string | null; to: string | null; bucket_seconds: number }; coverage?: { has_usage: boolean; first_request_at: string | null; latest_request_at: string | null; details_pruned_through?: string | null }; series?: { time: string; requests: number; successful: number; cost_micros: number; tokens: number; latency_ms: number }[]; by_model?: { model: string; requests: number }[]; by_provider?: ApiProviderAggregate[]; by_provider_series?: ApiProviderSeriesPoint[]; by_route?: { route: string; requests: number; successful: number; tokens: number; latency_ms: number }[] }
/** The Overview's window read: `/analytics?fields=…` returns only the sections the board uses. */
export type ApiOverviewAnalytics = Omit<ApiAnalytics, 'by_model' | 'by_route'>
/** `GET /api/v1/analytics/activity` — daily buckets over the 53 Monday-first weeks the activity grid shows. */
export type ApiActivityResponse = { window: { from: string | null; to: string | null; bucket_seconds: number }; series: { time: string; requests: number; tokens: number }[] }
export type ApiProxyPool = { id: number; name: string; enabled: boolean; strategy: string; fail_threshold: number; cooldown_seconds: number; entry_count: number }
export type ApiProxyEntry = { id: number; pool_id: number; scheme: string; host: string; port: number; username: string; has_secret: boolean; enabled: boolean; source: string; subscription_id: number | null; position: number; is_tunnel: boolean; local_port: number | null }
export type ApiProxyHealth = { consecutive_failures: number; cooldown_until: string | null; last_error: string; last_latency_ms: number | null }
export type ApiProxySubscription = { id: number; pool_id: number; url_masked: string; format: string; refresh_seconds: number; enabled: boolean; last_refreshed_at: string | null; last_error: string; last_imported: number; last_skipped: number }
/** A proxy subscription refresh job (`…/subscriptions/{id}/refresh`): the download as far as it got and, once the job ends, the refreshed subscription or why nothing was merged. */
export type ApiProxyRefreshJob = { subscription_id: number; pool_id: number; started_at: string; phase: 'downloading' | 'parsing' | 'merging' | 'done' | 'failed' | 'cancelled'; bytes_done: number; bytes_total: number; result: ApiProxySubscription | null; error: string | null }
export type ApiTunnelStatus = { state: string; binary_path: string; version: string; error: string; entries: number; ready: number }

/**
 * Gateway answers whose reason the console names in the operator's language
 * (`code` → translation key). Every other message is shown as the gateway
 * wrote it, so the mapping stays the single place that decides.
 */
const describedErrors: Record<string, TranslationKey> = {
  replica_readonly: 'replicaReadonlyNotice',
  invalid_key: 'keyLoginInvalid',
  key_login_blocked: 'keyLoginBlocked',
}

function describeGatewayError(message: string, code?: string): string {
  const key = code ? describedErrors[code] : undefined
  if (!key) return message
  const language = browserLanguage()
  return language ? translate(translations, language, key) : message
}

function browserLanguage() {
  try {
    return readBrowserSettings(localStorage.getItem('sepia.workspace.v1')).language as Language
  } catch {
    // No browser storage (tests, server-side renders): keep the gateway's own words.
    return undefined
  }
}

export class ApiError extends Error {
  readonly status: number
  /** A machine-readable reason the gateway attaches to some errors, so the
   *  console can name it in the operator's language. */
  readonly code?: string

  constructor(message: string, status: number, code?: string) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
  }
}

type ApiOptions<T> =
  | (RequestInit & { inFlight?: never })
  | ({ inFlight: Map<string, Promise<T>> } & { [K in keyof RequestInit]?: never })

// RequestInit is a Web IDL dictionary. Read its members on the original receiver
// so native Request getters and non-enumerable properties survive the fetch spread.
function mixedRequestInit(options: RequestInit): RequestInit {
  const fields = new Set([
    ...Object.keys(options),
    'body', 'cache', 'credentials', 'duplex', 'headers', 'integrity', 'keepalive', 'method',
    'mode', 'priority', 'redirect', 'referrer', 'referrerPolicy', 'signal', 'window',
  ])
  fields.delete('inFlight')
  return Object.fromEntries([...fields].filter(field => field in options).map(field => [field, Reflect.get(options, field)]))
}

export function apiClient(fetcher: typeof fetch = fetch) {
  const request = async <T>(url: string, options: RequestInit = {}): Promise<T> => {
    const isForm = typeof FormData !== 'undefined' && options.body instanceof FormData
    // Spreading a Headers instance or a list of pairs loses the header names.
    const headers = typeof Headers !== 'undefined' && (options.headers instanceof Headers || Array.isArray(options.headers))
      ? Object.fromEntries(new Headers(options.headers))
      : options.headers
    const response = await fetcher(url, {
      credentials: 'same-origin',
      ...options,
      headers: {
        ...(options.body && !isForm ? { 'content-type': 'application/json' } : {}),
        ...headers,
      },
    })
    const text = response.status === 204 ? '' : await response.text()
    let body: unknown = {}
    if (text.trim()) {
      try {
        body = response.ok && url === '/api/v1/plugins' ? parsePluginList(text) : JSON.parse(text)
      } catch {
        if (response.ok || response.headers.get('content-type')?.includes('application/json')) {
          throw new ApiError(`Gateway returned invalid JSON (${response.status})`, response.status)
        }
      }
    }
    if (!response.ok) {
      const detail = typeof body === 'object' && body !== null && 'error' in body
        ? (body.error as { message?: string; code?: string } | null)
        : null
      throw new ApiError(
        describeGatewayError(detail?.message || `Request failed (${response.status})`, detail?.code),
        response.status,
        detail?.code,
      )
    }
    return body as T
  }

  // Only plain GETs opt in. Each poller owns its map so a refresh can detach
  // earlier reads without sharing data between components or sessions.
  return <T>(url: string, options: ApiOptions<T> = {}): Promise<T> => {
    if (!('inFlight' in options)) return request<T>(url, options)
    const prototype = Object.getPrototypeOf(options)
    const keys = Reflect.ownKeys(options)
    const inFlight = (prototype === Object.prototype || prototype === null) && keys.length === 1 && keys[0] === 'inFlight'
      ? options.inFlight
      : undefined
    if (!(inFlight instanceof Map)) return request<T>(url, mixedRequestInit(options))
    const pending = inFlight.get(url)
    if (pending) return pending
    const read = request<T>(url).finally(() => {
      if (inFlight.get(url) === read) inFlight.delete(url)
    })
    inFlight.set(url, read)
    return read
  }
}
export const api = apiClient()

/**
 * A GET through the read cache: the answer served before (if any) reaches
 * `onCached` at once, then the fresh answer is returned and remembered.
 */
export async function cachedApi<Value>(url: string, onCached?: (value: Value) => void): Promise<Value> {
  const request = readCache.beginRequest(url)
  try {
    const cached = await readCache.get<Value>(url)
    if (cached && request.current()) onCached?.(cached.value)
    const fresh = await api<Value>(url)
    request.remember(fresh, true)
    return fresh
  } finally {
    request.finish()
  }
}
const color = ['#dcf1d2', '#e8cdb7', '#c5d9ef', '#c8c5ee']
// The gateway derives this shape from the status sentence it stores; an absent
// or unrecognized one leaves that sentence to be shown as-is.
export function modelSyncStatusOf(status: ProviderModelSyncStatus | null | undefined): ProviderModelSyncStatus | null {
  if (status?.kind === 'failed') return { kind: 'failed' }
  if (status?.kind === 'cancelled') return { kind: 'cancelled' }
  if (status?.kind === 'partial') return { kind: 'partial', answered: status.answered, total: status.total, failed: status.failed }
  return null
}
/** One key's discovery progress in a provider model sync job, as the gateway reports it. */
export type ApiModelSyncKey = { key_index: number; state: 'pending' | 'running' | 'answered' | 'failed' | 'cancelled'; models: number; error: string | null }
export type ApiModelSyncResult = { added_models: number; removed_models: number; added_candidates: number; removed_candidates: number; models: string[]; key_errors: { key_index: number; message: string }[]; status: ProviderModelSyncStatus | null }
/** A provider model sync job (`/api/v1/providers/:id/models/sync`): what each key has reported so far and, once the job ends, what was applied or why nothing was. */
export type ApiModelSyncJob = { provider_id: number; started_at: string; phase: 'running' | 'writing' | 'cancelled' | 'done'; keys: ApiModelSyncKey[]; result: ApiModelSyncResult | null; error: string | null }
export type ModelSyncKeyProgress = { index: number; state: ApiModelSyncKey['state']; models: number; error: string }
export type ModelSyncOutcome = { addedModels: number; removedModels: number; addedCandidates: number; removedCandidates: number; models: string[]; keyErrors: { index: number; message: string }[]; status: ProviderModelSyncStatus | null }
export type ModelSyncJob = { providerId: number; startedAt: string; phase: ApiModelSyncJob['phase']; keys: ModelSyncKeyProgress[]; result: ModelSyncOutcome | null; error: string }
export function mapModelSyncJob(raw: ApiModelSyncJob): ModelSyncJob {
  return {
    providerId: raw.provider_id,
    startedAt: raw.started_at,
    phase: raw.phase,
    keys: (raw.keys ?? []).map((key) => ({ index: key.key_index, state: key.state, models: key.models ?? 0, error: key.error ?? '' })),
    result: raw.result
      ? {
          addedModels: raw.result.added_models,
          removedModels: raw.result.removed_models,
          addedCandidates: raw.result.added_candidates,
          removedCandidates: raw.result.removed_candidates,
          models: raw.result.models ?? [],
          keyErrors: (raw.result.key_errors ?? []).map((item) => ({ index: item.key_index, message: item.message })),
          status: modelSyncStatusOf(raw.result.status),
        }
      : null,
    error: raw.error ?? '',
  }
}
export function mapProvider(provider: ApiProvider): Provider {
  const monitor = provider.monitor
  return { id: provider.id, name: provider.name, short: provider.name.charAt(0).toUpperCase(), type: provider.protocol, models: provider.models.length, latency: 0, success: '—', requests: '0', attempts: '0', color: color[provider.id % color.length], enabled: provider.enabled, endpoint: provider.endpoint, endpointRequiresEdit: provider.endpoint_requires_edit, autoSyncModels: provider.auto_sync_models ?? false, modelSyncLastAttemptAt: provider.model_sync_last_attempt_at ?? null, modelSyncLastError: provider.model_sync_last_error ?? '', modelSyncStatus: modelSyncStatusOf(provider.model_sync_status), pluginId: provider.plugin_id ?? undefined, proxyPoolId: provider.proxy_pool_id ?? null, mode: provider.mode === 'unified' ? 'unified' : 'single', endpoints: (provider.endpoints || []).map((entry) => ({ id: entry.id, endpoint: entry.endpoint, endpointRequiresEdit: entry.endpoint_requires_edit, keys: (entry.keys || []).map((key) => ({ id: key.id, models: key.models, endpointId: entry.id })) })), group: provider.group_id, modelsList: provider.models, keyCount: provider.key_count, keyScopes: provider.keys?.map((key) => ({ id: key.id, models: key.models, endpointId: key.endpoint_id ?? undefined })), headers: provider.headers || [], paramReplace: provider.param_replace || [], promptReplace: provider.prompt_replace || [], paramDefaults: provider.param_defaults || [], monitor: monitor ? { providerId: monitor.provider_id, enabled: monitor.enabled, intervalSeconds: monitor.interval_seconds, timeoutSeconds: monitor.timeout_seconds, failureThreshold: monitor.failure_threshold, recoveryThreshold: monitor.recovery_threshold, status: monitor.status, consecutiveFailures: monitor.consecutive_failures, consecutiveSuccesses: monitor.consecutive_successes, lastCheckedAt: monitor.last_checked_at, lastSuccessAt: monitor.last_success_at, lastError: monitor.last_error, lastLatencyMs: monitor.last_latency_ms } : undefined }
}
export function mapRoute(route: ApiRoute, providers: Provider[]): RouteRule {
  const candidates = route.candidates.map(([providerId, model], index) => ({
    id: `${route.id}-${index}`,
    providerId,
    provider: providers.find((item) => item.id === providerId)?.name || String(providerId),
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
    originSite: request.origin_site ?? '',
    privacy: requestPrivacy(request.privacy),
    firstByteMs: request.first_byte_ms ?? null,
    cachedTokens: request.cached_tokens ?? 0,
    cacheWriteTokens: request.cache_write_tokens ?? 0,
    reasoningTokens: request.reasoning_tokens ?? 0,
    protocol: request.protocol,
    servedProtocol: request.served_protocol ?? null,
    hasBody: request.has_body === true,
    errors: request.errors ?? [],
  }
}
export function mapAttempt(attempt: ApiAttempt): AttemptRecord {
  return { id: attempt.id, requestId: attempt.request_id, providerId: attempt.provider_id, providerKeyId: attempt.provider_key_id, model: attempt.model, protocol: attempt.protocol ?? null, status: attempt.status, error: attempt.error, inputTokens: attempt.input_tokens, outputTokens: attempt.output_tokens, latencyMs: attempt.latency_ms, createdAt: attempt.created_at }
}
export type ApiPluginPreview = Pick<ApiPlugin, 'id' | 'name' | 'version' | 'sha256' | 'permissions' | 'http_origins' | 'http_origins_invalid'>

export function mapPluginPreview(plugin: ApiPluginPreview) {
  const { id, name, version, sha256, permissions } = plugin
  const declared = plugin.http_origins
  const origins = new Set<string>()
  let invalid = plugin.http_origins_invalid === true
  if (Array.isArray(declared)) {
    for (const raw of declared) {
      try {
        const url = new URL(raw)
        // The gateway compares the exact origin after trimming trailing slashes.
        if ((url.protocol === 'http:' || url.protocol === 'https:') &&
            raw.startsWith(url.origin) && /^\/*$/.test(raw.slice(url.origin.length))) {
          origins.add(url.origin)
          continue
        }
      } catch { /* Malformed declarations must not be displayed verbatim. */ }
      invalid = true
    }
  }
  return { id, name, version, sha256, permissions, httpOrigins: Array.isArray(declared) ? [...origins] : undefined, httpOriginsInvalid: invalid }
}

export function mapPlugin(plugin: ApiPlugin): Plugin {
  return { ...mapPluginPreview(plugin), description: plugin.description, enabled: plugin.enabled, status: plugin.status, events: plugin.events, priority: plugin.priority, hasUi: plugin.has_ui, uiTitle: plugin.ui_title, configSchema: plugin.config_schema || {}, config: plugin.config || {}, installedAt: plugin.installed_at, updatedAt: plugin.updated_at }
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
export function needsEndpointEdit(entry: { endpoint: string; endpointRequiresEdit?: boolean }) {
  return entry.endpointRequiresEdit && !entry.endpoint.trim()
}
export function providerInput(provider: Provider, keyDrafts: ProviderKeyDraft[] = [], removedKeyIds?: number[]) {
  if (needsEndpointEdit(provider) || provider.endpoints.some(needsEndpointEdit)) {
    throw new Error(translate(translations, browserLanguage() ?? 'English', 'endpointRequiresEdit'))
  }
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
    // The health monitor toggle rides on the same write, so one save is one
    // request and one runtime refresh; the gateway keeps the stored monitor
    // policy (interval, timeouts, thresholds) and only moves `enabled`.
    monitor: provider.monitor?.enabled ?? false,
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
    return {
      id: entry.id > 0 ? entry.id : null, endpoint: entry.endpoint,
      ...(entry.endpointRequiresEdit ? { endpoint_requires_edit: true } : {}),
      secrets: enteredKeys.map((key) => key.value.trim()),
      key_models: enteredKeys.filter((key) => key.models !== null).map((key) => ({ secret: key.value.trim(), models: key.models })),
    }
  })
  // On PUT, top-level scopes apply to every address with a matching key.
  const keyModels = removedKeyIds !== undefined && endpoints.length > 1 ? [] : endpoints[0]?.key_models || []
  return { ...base, endpoint: endpoints[0].endpoint, secret: endpoints[0]?.secrets[0] || '', secrets: endpoints[0]?.secrets || [], key_models: keyModels, endpoints }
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
    // parseKeyPolicy carries the exact µ$ value; the fallback only serves
    // hand-built policies in tests (#614).
    max_amount_micros: policy.maxAmountMicros ?? Math.round((policy.maxAmount || 0) * 1000000),
    rpm: policy.rpm,
    tpm: policy.tpm,
    expires_at: expiresAt,
    mcp_enabled: policy.mcpEnabled === true,
    mcp_write: policy.mcpEnabled === true && policy.mcpWrite === true,
    ...(providers ? { policy: policyInput(policy, providers) } : {}),
    ...(providers && policy.enabled !== original?.enabled ? { enabled: policy.enabled } : {}),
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
/** The summary of a model metadata sync: what the sources yielded and how many unset channel prices were filled. */
export type ApiMetadataSyncResult = { count: number; prices_filled: number; source?: string; sources?: string[]; warnings?: string[]; fetched_at: string | null }
/** One configured metadata source in a sync job, as the gateway reports it. */
export type ApiMetadataSyncSource = { name: string; state: 'pending' | 'done' | 'failed'; error: string | null }
/** A metadata sync job (`/api/v1/models/metadata/sync`): what each source has reported so far and, once the job ends, what was applied or why nothing was. */
export type ApiMetadataSyncJob = { started_at: string; phase: 'fetching' | 'writing' | 'done' | 'failed' | 'cancelled'; sources: ApiMetadataSyncSource[]; warnings: string[]; result: ApiMetadataSyncResult | null; error: string | null }
export type MetadataSyncSource = { name: string; state: ApiMetadataSyncSource['state']; error: string }
export type MetadataSyncJob = { startedAt: string; phase: ApiMetadataSyncJob['phase']; sources: MetadataSyncSource[]; warnings: string[]; result: ApiMetadataSyncResult | null; error: string }
export function mapMetadataSyncJob(raw: ApiMetadataSyncJob): MetadataSyncJob {
  return {
    startedAt: raw.started_at,
    phase: raw.phase,
    sources: (raw.sources ?? []).map((source) => ({ name: source.name, state: source.state, error: source.error ?? '' })),
    warnings: raw.warnings ?? [],
    result: raw.result ?? null,
    error: raw.error ?? '',
  }
}
/** A gateway older than the sync job answers the sync request with the result itself; it is reported as a job that already ended. */
export function mapMetadataSyncAnswer(raw: ApiMetadataSyncJob | ApiMetadataSyncResult): MetadataSyncJob {
  if ('phase' in raw) return mapMetadataSyncJob(raw)
  return { startedAt: '', phase: 'done', sources: [], warnings: raw.warnings ?? [], result: raw, error: '' }
}
/** One filler probe in a context-probe job, as the gateway reports it. */
export type ApiContextProbeStep = { tokens: number; outcome: 'accepted' | 'rejected_overflow' | 'error'; latency_ms: number; error: string | null }
/** The measured window of a finished context probe. */
export type ApiContextProbeResult = { fits_advertised: boolean; lower_bound: number; upper_bound: number | null }
/** A context probe job (`/api/v1/providers/{id}/context-probe`): the probe ladder so far and, once the job ends, the measured window or why nothing was measured. One job runs gateway-wide; the snapshot names its provider and model. */
export type ApiContextProbeJob = { started_at: string; provider_id: number; model: string; phase: 'probing' | 'done' | 'failed' | 'cancelled'; advertised_tokens: number; probes: ApiContextProbeStep[]; result: ApiContextProbeResult | null; error: string | null }
export type ContextProbeStep = { tokens: number; outcome: ApiContextProbeStep['outcome']; latencyMs: number; error: string }
export type ContextProbeResult = { fitsAdvertised: boolean; lowerBound: number; upperBound: number | null }
export type ContextProbeJob = { startedAt: string; providerId: number; model: string; phase: ApiContextProbeJob['phase']; advertisedTokens: number; probes: ContextProbeStep[]; result: ContextProbeResult | null; error: string }
export function mapContextProbeJob(raw: ApiContextProbeJob): ContextProbeJob {
  return {
    startedAt: raw.started_at,
    providerId: raw.provider_id,
    model: raw.model,
    phase: raw.phase,
    advertisedTokens: raw.advertised_tokens,
    probes: (raw.probes ?? []).map((step) => ({ tokens: step.tokens, outcome: step.outcome, latencyMs: step.latency_ms, error: step.error ?? '' })),
    result: raw.result
      ? { fitsAdvertised: raw.result.fits_advertised, lowerBound: raw.result.lower_bound, upperBound: raw.result.upper_bound }
      : null,
    error: raw.error ?? '',
  }
}
export type ContextProbeTone = 'positive' | 'warning' | 'danger' | 'neutral'
/** Visible label and tone of one probe-ladder row. */
export function contextProbeOutcomeInfo(outcome: ApiContextProbeStep['outcome']): { key: TranslationKey; tone: ContextProbeTone } {
  switch (outcome) {
    case 'accepted':
      return { key: 'plazaContextProbeAccepted', tone: 'positive' }
    case 'rejected_overflow':
      return { key: 'plazaContextProbeOverflow', tone: 'warning' }
    default:
      return { key: 'plazaContextProbeError', tone: 'danger' }
  }
}
/** The verdict of a finished probe: the advertised window fit, or the real window is a narrower measured range. Null while probing or without a result. */
export function contextProbeVerdict(job: ContextProbeJob): { key: TranslationKey; tone: ContextProbeTone; lower: number; upper: number | null; advertised: number } | null {
  const result = job.result
  if (!result) return null
  return result.fitsAdvertised
    ? { key: 'plazaContextProbeFits', tone: 'positive', lower: result.lowerBound, upper: null, advertised: job.advertisedTokens }
    : { key: 'plazaContextProbeNarrower', tone: 'warning', lower: result.lowerBound, upper: result.upperBound, advertised: job.advertisedTokens }
}
/** Rough input-cost upper bound of a probe ladder in currency micros: the advertised window billed once at the channel's per-million input rate. Null without a usable price. */
export function contextProbeCostMicros(advertisedTokens: number, inputPriceMicros: number | null): number | null {
  if (inputPriceMicros == null || inputPriceMicros <= 0 || advertisedTokens <= 0) return null
  return Math.round((advertisedTokens * inputPriceMicros) / 1_000_000)
}
export function routeInput(route: RouteRule, providers: Provider[]) {
  const enabled = (route.candidates || []).filter((candidate) => candidate.enabled)
  const candidates = enabled.map((candidate, index) => {
    const provider = providers.find((item) => item.id === candidate.providerId)
    if (!provider || provider.name !== candidate.provider) {
      throw new Error(translate(translations, browserLanguage() ?? 'English', 'routeProviderChanged', { number: index + 1 }))
    }
    return [provider.id, candidate.model] as [number, string]
  })
  return { slug: route.slug, name: route.name, description: route.description, patterns: route.patterns, is_default: route.isDefault === true, list_members: route.listMembers === true, enabled: route.active, candidates, strategy: normalizeRouteStrategy(route.strategy), weights: enabled.map((candidate) => clampWeight(candidate.weight ?? 1)), max_attempts: route.maxAttempts ?? null, ...rewriteWire(route) }
}
