import assert from 'node:assert/strict'
import test from 'node:test'
import {
  changedServerSettings,
  defaultSettings,
  mergeSettingsDraft,
  pickInterfacePreferences,
  readBrowserSettings,
  serverSettingKeys,
  parseProviderMonitorStatusCodes,
} from './settings.ts'

test('provider monitor status code exemptions parse, deduplicate and reject invalid values', () => {
  assert.deepEqual(parseProviderMonitorStatusCodes('401, 403 404,401'), [401, 403, 404])
  assert.deepEqual(parseProviderMonitorStatusCodes(''), [])
  assert.equal(parseProviderMonitorStatusCodes('99, 500'), null)
  assert.equal(parseProviderMonitorStatusCodes('401, nope'), null)
})

test('provider monitor settings serialize global thresholds and HTTP exemptions', () => {
  const baseline = { ...defaultSettings }
  const edited = {
    ...baseline,
    providerMonitorInterval: '300',
    providerMonitorTimeout: '15',
    providerMonitorFailureThreshold: '2',
    providerMonitorRecoveryThreshold: '3',
    providerMonitorExemptStatusCodes: '401, 403, 401',
  }
  assert.deepEqual(changedServerSettings(edited, baseline), {
    provider_monitor_interval_seconds: 300,
    provider_monitor_timeout_seconds: 15,
    provider_monitor_failure_threshold: 2,
    provider_monitor_recovery_threshold: 3,
    provider_monitor_exempt_status_codes: [401, 403],
  })
})

test('external settings replace untouched fields without manufacturing a dirty draft', () => {
  const baseline = { ...defaultSettings }
  const latest = { ...baseline, workspace: 'Other window', retries: '7' }
  assert.deepEqual(mergeSettingsDraft(baseline, baseline, latest), latest)
})

test('external settings merge alongside local preference and normalization edits', () => {
  const baseline = { ...defaultSettings, normalizePrefixes: ['router-'] }
  const local = { ...baseline, theme: 'Light', normalizePrefixes: ['local-'] }
  const latest = { ...baseline, workspace: 'Other window', retries: '7', normalizePrefixes: ['remote-'] }
  const merged = mergeSettingsDraft(local, baseline, latest)
  assert.equal(merged.theme, 'Light')
  assert.deepEqual(merged.normalizePrefixes, ['local-'])
  assert.equal(merged.workspace, 'Other window')
  assert.equal(merged.retries, '7')
})

test('browser storage restores interface preferences and ignores server settings', () => {
  const raw = JSON.stringify({
    settings: {
      ...defaultSettings,
      language: '简体中文',
      theme: 'Light',
      accent: 'Sky',
      reducedMotion: true,
      compact: true,
      workspace: 'Old workspace',
      host: 'old.example',
      port: '3425',
      retries: '9',
      logBodies: true,
      bodyRetentionDays: '30',
      normalizePrefixes: ['legacy-'],
      normalizeSuffixes: ['-legacy'],
      normalizeMappings: [{ variant: 'old', canonical: 'new' }],
      aiPoolEnabled: true,
      mcpServerEnabled: false,
      proxyPoolEnabled: true,
      singBoxPath: '/old/sing-box',
    },
  })
  const restored = readBrowserSettings(raw)
  assert.equal(restored.language, '简体中文')
  assert.equal(restored.theme, 'Light')
  assert.equal(restored.accent, 'Sky')
  assert.equal(restored.reducedMotion, true)
  assert.equal(restored.compact, true)
  assert.deepEqual(pickInterfacePreferences(restored), {
    language: '简体中文',
    theme: 'Light',
    accent: 'Sky',
    reducedMotion: true,
    compact: true,
  })
  for (const key of serverSettingKeys) {
    assert.deepEqual(restored[key], defaultSettings[key], key)
  }
  // Malformed or missing storage never breaks startup.
  assert.deepEqual(readBrowserSettings('{not json'), defaultSettings)
  assert.deepEqual(readBrowserSettings(null), defaultSettings)
})

test('settings save sends only the server fields intentionally changed', () => {
  const baseline = readBrowserSettings(JSON.stringify({
    settings: { language: '简体中文', theme: 'Light' },
  }))
  const renamed = { ...baseline, workspace: 'Renamed' }
  const workspacePatch = changedServerSettings(renamed, baseline)
  assert.deepEqual(workspacePatch, { workspace_name: 'Renamed' })
  assert.equal('log_bodies' in workspacePatch, false)
  assert.equal('body_retention_days' in workspacePatch, false)
  assert.equal('model_normalize_router_prefixes' in workspacePatch, false)
  assert.equal('proxy_pool_enabled' in workspacePatch, false)

  const edited = {
    ...renamed,
    retries: '5',
    bodyRetentionDays: '14',
    normalizePrefixes: ['router-'],
    proxyPoolEnabled: true,
    requireTotpForKeyCopy: false,
  }
  const patch = changedServerSettings(edited, baseline)
  assert.deepEqual(patch, {
    workspace_name: 'Renamed',
    max_attempts: 5,
    body_retention_days: 14,
    model_normalize_router_prefixes: ['router-'],
    proxy_pool_enabled: true,
    require_totp_for_key_copy: false,
  })
  assert.equal('mcp_server_enabled' in patch, false)
})
