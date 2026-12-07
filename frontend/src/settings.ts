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
