import type { Settings } from './workspace'

export const defaultSettings: Settings = {
  workspace: 'Personal workspace', language: 'English', telemetry: false, updates: true,
  deployment: 'local', protocol: 'http', host: '127.0.0.1', port: '5000', allowLan: false, requestLogging: true, logBodies: false, bodyRetentionDays: '0',
  retries: '3', connectTimeout: '10', firstByteTimeout: '60', streamIdleTimeout: '60', retryAfterCap: '5',
  strategy: 'Failover', affinity: false, affinityTtl: '30', circuitBreaker: false,
  theme: 'Sepia dark', accent: 'Sage', reducedMotion: false, compact: false,
  requireApproval: true, pluginNetwork: false, pluginSecrets: false,
  normalizePrefixes: [], normalizeSuffixes: [], normalizeMappings: [],
  aiPoolEnabled: false,
  mcpServerEnabled: true,
  proxyPoolEnabled: false,
  singBoxPath: '',
}

/** Browser-local interface preferences; gateway configuration is persisted by the gateway. */
export const interfacePreferenceKeys = ['language', 'theme', 'accent', 'reducedMotion', 'compact'] as const

export function pickInterfacePreferences(settings: Partial<Settings>): Partial<Settings> {
  const picked: Partial<Settings> = {}
  for (const key of interfacePreferenceKeys) {
    if (settings[key] !== undefined) Object.assign(picked, { [key]: settings[key] })
  }
  return picked
}

/** Restore only interface preferences; a previous database's server fields never leak across databases. */
export function readBrowserSettings(raw: string | null): Settings {
  try {
    const stored = raw ? JSON.parse(raw)?.settings : undefined
    return { ...defaultSettings, ...pickInterfacePreferences(stored ?? {}) }
  } catch {
    return defaultSettings
  }
}

/** Every field the console persists through POST /api/v1/settings. */
export const serverSettingKeys = [
  'workspace',
  'deployment',
  'protocol',
  'host',
  'port',
  'retries',
  'connectTimeout',
  'firstByteTimeout',
  'streamIdleTimeout',
  'retryAfterCap',
  'logBodies',
  'bodyRetentionDays',
  'normalizePrefixes',
  'normalizeSuffixes',
  'normalizeMappings',
  'aiPoolEnabled',
  'mcpServerEnabled',
  'proxyPoolEnabled',
  'singBoxPath',
] as const

type ServerSettingKey = (typeof serverSettingKeys)[number]

const serverSettingWireKeys: Record<ServerSettingKey, string> = {
  workspace: 'workspace_name',
  deployment: 'gateway_deployment',
  protocol: 'gateway_protocol',
  host: 'gateway_host',
  port: 'gateway_port',
  retries: 'max_attempts',
  connectTimeout: 'connect_timeout_seconds',
  firstByteTimeout: 'first_byte_timeout_seconds',
  streamIdleTimeout: 'stream_idle_timeout_seconds',
  retryAfterCap: 'retry_after_cap_seconds',
  logBodies: 'log_bodies',
  bodyRetentionDays: 'body_retention_days',
  normalizePrefixes: 'model_normalize_router_prefixes',
  normalizeSuffixes: 'model_normalize_functional_suffixes',
  normalizeMappings: 'model_normalize_explicit_mappings',
  aiPoolEnabled: 'ai_pool_enabled',
  mcpServerEnabled: 'mcp_server_enabled',
  proxyPoolEnabled: 'proxy_pool_enabled',
  singBoxPath: 'sing_box_path',
}

function serverSettingWireValue(key: ServerSettingKey, settings: Settings): unknown {
  switch (key) {
    case 'retries':
      return Number(settings.retries)
    case 'connectTimeout':
      return Number(settings.connectTimeout)
    case 'firstByteTimeout':
      return Number(settings.firstByteTimeout)
    case 'streamIdleTimeout':
      return Number(settings.streamIdleTimeout)
    case 'retryAfterCap':
      return Number(settings.retryAfterCap)
    case 'bodyRetentionDays':
      return Number(settings.bodyRetentionDays)
    default:
      return settings[key]
  }
}

/** Only server fields the admin intentionally changed; untouched server state stays out of the PATCH. */
export function changedServerSettings(draft: Settings, baseline: Settings): Record<string, unknown> {
  const changed: Record<string, unknown> = {}
  for (const key of serverSettingKeys) {
    if (JSON.stringify(draft[key]) === JSON.stringify(baseline[key])) continue
    changed[serverSettingWireKeys[key]] = serverSettingWireValue(key, draft)
  }
  return changed
}

/** Rebase only untouched fields; external refreshes are not local edits. */
export function mergeSettingsDraft(draft: Settings, baseline: Settings, latest: Settings): Settings {
  const merged = { ...latest }
  for (const key of Object.keys(draft) as (keyof Settings)[]) {
    if (JSON.stringify(draft[key]) !== JSON.stringify(baseline[key])) {
      Object.assign(merged, { [key]: draft[key] })
    }
  }
  return merged
}
