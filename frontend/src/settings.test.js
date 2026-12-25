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
  const local = { ...baseline, themeMode: 'light', logStyle: 'octopus', normalizePrefixes: ['local-'] }
  const latest = { ...baseline, workspace: 'Other window', retries: '7', normalizePrefixes: ['remote-'] }
  const merged = mergeSettingsDraft(local, baseline, latest)
  assert.equal(merged.themeMode, 'light')
  assert.equal(merged.logStyle, 'octopus')
  assert.deepEqual(merged.normalizePrefixes, ['local-'])
  assert.equal(merged.workspace, 'Other window')
  assert.equal(merged.retries, '7')
})

test('browser storage restores interface preferences and ignores server settings', () => {
  // Storage written before themes split has no skin, mode or log style of its
  // own, so the server fields alone are spread here.
  const { themeSkin, themeMode, logStyle, ...serverFields } = defaultSettings
  assert.equal(themeSkin, 'sepia')
  assert.equal(themeMode, 'dark')
  assert.equal(logStyle, 'sepia')
  const raw = JSON.stringify({
    settings: {
      ...serverFields,
      language: '简体中文',
      theme: 'Octopus light',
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
  // The combined theme name saved by an older console still selects the same
  // look, and with it the log style that theme used to show.
  const restored = readBrowserSettings(raw)
  assert.equal(restored.language, '简体中文')
  assert.equal(restored.themeSkin, 'octopus')
  assert.equal(restored.themeMode, 'light')
  assert.equal(restored.logStyle, 'octopus')
  assert.equal(restored.accent, 'Sky')
  assert.equal(restored.reducedMotion, true)
  assert.equal(restored.compact, true)
  assert.deepEqual(pickInterfacePreferences(restored), {
    language: '简体中文',
    themeSkin: 'octopus',
    themeMode: 'light',
    logStyle: 'octopus',
    accent: 'Sky',
    reducedMotion: true,
    compact: true,
  })
  // A stored choice made after the split is never overridden by the legacy name.
  const explicit = readBrowserSettings(
    JSON.stringify({ settings: { theme: 'Octopus light', themeSkin: 'sepia', themeMode: 'system', logStyle: 'sepia' } }),
  )
  assert.equal(explicit.themeSkin, 'sepia')
  assert.equal(explicit.themeMode, 'system')
  assert.equal(explicit.logStyle, 'sepia')
  for (const key of serverSettingKeys) {
    assert.deepEqual(restored[key], defaultSettings[key], key)
  }
  // Malformed or missing storage never breaks startup.
  assert.deepEqual(readBrowserSettings('{not json'), defaultSettings)
  assert.deepEqual(readBrowserSettings(null), defaultSettings)
})

test('settings save sends only the server fields intentionally changed', () => {
  const baseline = readBrowserSettings(JSON.stringify({
    settings: { language: '简体中文', themeMode: 'light' },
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
