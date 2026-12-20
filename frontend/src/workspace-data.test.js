import assert from 'node:assert/strict'
import test from 'node:test'
import { changedServerSettings, defaultSettings } from './settings.ts'
import { emptyAnalytics, loadWorkspaceSnapshot, mergeServerSettings, WorkspaceRefreshQueue, completeWorkspaceMutation } from './workspace-data.ts'

const provider = {
  id: 7,
  name: 'Alpha',
  protocol: 'openai',
  endpoint: 'http://alpha.test/v1',
  models: ['model-a'],
  key_count: 1,
  enabled: true,
  group_id: 'official',
  mode: 'single',
  keys: [{ id: 11, models: null, endpoint_id: null }],
  endpoints: [],
}
const route = {
  id: 4,
  slug: 'chat',
  name: 'Chat',
  description: '',
  patterns: ['model-a'],
  is_default: false,
  list_members: false,
  enabled: true,
  candidates: [[7, 'model-a']],
  strategy: 'priority',
  weights: [1],
}
const analytics = {
  requests: 10,
  successful: 9,
  input_tokens: 100,
  output_tokens: 50,
  cost_micros: 42,
  by_provider: [{ provider_id: 7, attempts: 12, requests: 10, successful_requests: 9, successful_attempts: 11, latency_ms: 25 }],
}

function fixtureFetch(calls, overrides = {}) {
  return async (url) => {
    calls.push(url)
    if (url === '/api/v1/providers') return Response.json([overrides.provider ?? provider])
    if (url === '/api/v1/routes') return Response.json([route])
    if (url.startsWith('/api/v1/analytics')) return Response.json(overrides.analytics ?? analytics)
    if (url === '/api/v1/settings') return Response.json(overrides.settings ?? { workspace_name: 'Server workspace', max_attempts: 5 })
    if (url === '/api/v1/version') return Response.json({ version: '0.1.3' })
    if (url === '/api/v1/requests') return Response.json([])
    if (url === '/api/v1/keys') return Response.json([])
    if (url === '/api/v1/groups') return Response.json([])
    if (url === '/api/v1/plugins') return Response.json([])
    throw new Error(`Unexpected request: ${url}`)
  }
}

const current = {
  providers: [],
  routes: [],
  requests: [],
  analytics: emptyAnalytics,
  clientKeys: [],
  channelGroups: [],
  modelGroups: [],
  plugins: [],
  version: '',
  settings: { ...defaultSettings, language: '简体中文', theme: 'Light' },
}

test('scoped refresh loads only requested domains and preserves other references', async () => {
  const calls = []
  const seeded = await loadWorkspaceSnapshot(fixtureFetch(calls), current, ['providers', 'routes', 'analytics', 'settings'], '7 days', true)
  calls.length = 0
  const next = await loadWorkspaceSnapshot(fixtureFetch(calls, { provider: { ...provider, name: 'Renamed' } }), seeded, ['providers', 'routes'], '7 days', false)
  assert.deepEqual(calls.sort(), ['/api/v1/providers', '/api/v1/routes'])
  assert.equal(next.providers[0].name, 'Renamed')
  assert.equal(next.providers[0].success, '91.67%')
  assert.equal(next.routes[0].candidates[0].provider, 'Renamed')
  assert.equal(next.requests, seeded.requests)
  assert.equal(next.analytics, seeded.analytics)
  assert.equal(next.settings, seeded.settings)
  assert.equal(next.version, seeded.version)
})

test('analytics refresh updates provider stats without refetching configuration', async () => {
  const calls = []
  const seeded = await loadWorkspaceSnapshot(fixtureFetch(calls), current, ['providers', 'routes', 'analytics'], '30 days', false)
  calls.length = 0
  const next = await loadWorkspaceSnapshot(fixtureFetch(calls, { analytics: { ...analytics, by_provider: [{ provider_id: 7, attempts: 24, requests: 20, successful_requests: 19, successful_attempts: 22, latency_ms: 40 }] } }), seeded, ['analytics'], '24 hours', false)
  assert.deepEqual(calls, ['/api/v1/analytics?period=24%20hours'])
  assert.equal(next.providers[0].latency, 40)
  assert.equal(next.providers[0].success, '91.67%')
  assert.equal(next.providers[0].requests, '20')
  assert.equal(next.providers[0].attempts, '24')
  assert.equal(next.routes, seeded.routes)
})

test('server settings merge over browser preferences without replacing local choices', () => {
  const merged = mergeServerSettings(current.settings, {
    workspace_name: 'Gateway',
    gateway_host: 'gateway.example',
    gateway_port: '443',
    max_attempts: 6,
    log_bodies: true,
    body_retention_days: 14,
  })
  assert.equal(merged.workspace, 'Gateway')
  assert.equal(merged.host, 'gateway.example')
  assert.equal(merged.port, '443')
  assert.equal(merged.retries, '6')
  assert.equal(merged.logBodies, true)
  assert.equal(merged.bodyRetentionDays, '14')
  assert.equal(merged.language, '简体中文')
  assert.equal(merged.theme, 'Light')
})

test('absent server settings fall back to gateway defaults instead of stale browser state', () => {
  const stale = {
    ...current.settings,
    workspace: 'Old workspace',
    deployment: 'cloud',
    protocol: 'https',
    host: 'old.example',
    port: '3425',
    retries: '9',
    connectTimeout: '45',
    firstByteTimeout: '120',
    streamIdleTimeout: '120',
    retryAfterCap: '30',
    logBodies: true,
    bodyRetentionDays: '30',
    normalizePrefixes: ['legacy-'],
    normalizeSuffixes: ['-legacy'],
    normalizeMappings: [{ variant: 'old', canonical: 'new' }],
    aiPoolEnabled: true,
    mcpServerEnabled: false,
    proxyPoolEnabled: true,
    requireTotpForKeyCopy: false,
    singBoxPath: '/old/sing-box',
  }
  const merged = mergeServerSettings(stale, {})
  assert.equal(merged.language, '简体中文')
  assert.equal(merged.theme, 'Light')
  for (const key of [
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
    'requireTotpForKeyCopy',
    'singBoxPath',
  ]) {
    assert.deepEqual(merged[key], defaultSettings[key], key)
  }
})

test('switching to an empty database library never migrates the previous server settings', () => {
  // The old library had body logging, retention, proxy pool and rules enabled.
  const oldServer = {
    workspace_name: 'Old workspace',
    log_bodies: true,
    body_retention_days: 30,
    proxy_pool_enabled: true,
    require_totp_for_key_copy: false,
    model_normalize_router_prefixes: ['legacy-'],
    model_normalize_functional_suffixes: ['-legacy'],
    model_normalize_explicit_mappings: [{ variant: 'old', canonical: 'new' }],
  }
  const oldDisplayed = mergeServerSettings(defaultSettings, oldServer)
  assert.equal(oldDisplayed.logBodies, true)
  // After switching, the new library returns an empty settings map.
  const newDisplayed = mergeServerSettings(oldDisplayed, {})
  assert.equal(newDisplayed.logBodies, false)
  assert.equal(newDisplayed.bodyRetentionDays, '0')
  assert.equal(newDisplayed.proxyPoolEnabled, false)
  assert.deepEqual(newDisplayed.normalizePrefixes, [])
  assert.deepEqual(newDisplayed.normalizeMappings, [])
  // The admin edits only the workspace name: no old server field is submitted.
  const renamed = { ...newDisplayed, workspace: 'New workspace' }
  const patch = changedServerSettings(renamed, newDisplayed)
  assert.deepEqual(patch, { workspace_name: 'New workspace' })
  // Storing that patch leaves the new library at gateway defaults.
  const newServer = { ...patch }
  const afterSave = mergeServerSettings(newDisplayed, newServer)
  assert.equal(afterSave.logBodies, false)
  assert.equal(afterSave.bodyRetentionDays, '0')
  assert.equal(afterSave.proxyPoolEnabled, false)
  assert.deepEqual(afterSave.normalizePrefixes, [])
})

test('overlapping scoped refresh merges against the latest committed snapshot', async () => {
  const seeded = await loadWorkspaceSnapshot(fixtureFetch([]), current, ['providers', 'routes', 'analytics'], '30 days', false)
  let latest = seeded
  let releaseScoped
  const scopedGate = new Promise((resolve) => { releaseScoped = resolve })
  let scopedStarted
  const scopedStart = new Promise((resolve) => { scopedStarted = resolve })
  const scopedFetch = async (url) => {
    if (url === '/api/v1/providers') {
      scopedStarted()
      await scopedGate
      return Response.json([{ ...provider, name: 'Scoped rename' }])
    }
    return fixtureFetch([])(url)
  }
  const scopedPromise = loadWorkspaceSnapshot(scopedFetch, () => latest, ['providers'], '30 days', false, (next) => { latest = next })
  await scopedStart
  const full = await loadWorkspaceSnapshot(fixtureFetch([], { provider: { ...provider, name: 'Full rename' } }), () => latest, ['providers', 'routes', 'analytics'], '30 days', false, (next) => { latest = next })
  releaseScoped()
  const scoped = await scopedPromise
  assert.equal(scoped.providers[0].name, 'Scoped rename')
  assert.equal(scoped.routes[0].candidates[0].provider, 'Scoped rename')
  assert.equal(scoped.analytics, full.analytics)
})

test('configuration and traffic refreshes both commit while a configuration read is in flight', async () => {
  let latest = await loadWorkspaceSnapshot(fixtureFetch([]), current, ['providers', 'routes'], '30 days', false)
  const queue = new WorkspaceRefreshQueue()
  let release
  const gate = new Promise((resolve) => { release = resolve })
  let started
  const start = new Promise((resolve) => { started = resolve })
  const configuration = queue.run(async () => {
    started()
    await gate
    await loadWorkspaceSnapshot(fixtureFetch([], { provider: { ...provider, name: 'Saved name' } }), () => latest, ['providers'], '30 days', false, (next) => { latest = next })
  })
  await start
  const traffic = queue.run(() => loadWorkspaceSnapshot(fixtureFetch([]), () => latest, ['analytics'], '30 days', false, (next) => { latest = next }))
  release()
  await Promise.all([configuration, traffic])
  assert.equal(latest.providers[0].name, 'Saved name')
  assert.equal(latest.routes[0].candidates[0].provider, 'Saved name')
  assert.equal(latest.providers[0].requests, '10')
})

test('a failed refresh does not prevent the next queued domain from loading', async () => {
  const queue = new WorkspaceRefreshQueue()
  const failed = queue.run(async () => { throw new Error('temporary failure') })
  const next = queue.run(() => loadWorkspaceSnapshot(fixtureFetch([]), current, ['providers'], '30 days', false))
  await assert.rejects(failed, /temporary failure/)
  assert.equal((await next).providers[0].name, 'Alpha')
})

test('successful mutation keeps its one-time result when the refresh fails', async () => {
  const created = { id: 12, plaintext: 'one-time-client-key' }
  const errors = []
  const result = await completeWorkspaceMutation(async () => created, async () => { throw new Error('refresh unavailable') }, (cause) => errors.push(cause.message))
  assert.equal(result, created)
  assert.deepEqual(errors, ['refresh unavailable'])
  assert.equal(result.id, 12)
  assert.equal(result.plaintext, 'one-time-client-key')
})

test('mutation rejection is not misreported as a refresh failure', async () => {
  let refreshed = false
  let notified = false
  await assert.rejects(completeWorkspaceMutation(async () => { throw new Error('create rejected') }, async () => { refreshed = true }, () => { notified = true }), /create rejected/)
  assert.equal(refreshed, false)
  assert.equal(notified, false)
})
