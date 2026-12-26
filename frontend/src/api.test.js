import assert from 'node:assert/strict'
import test from 'node:test'
import { ApiError, apiClient, keyCreateInput, keyInput, policyInput, mapProvider, mapRequest, mapRoute, providerInput, routeInput, keyScopeChanges } from './api.ts'
import { scopedModels } from './key-models.ts'

const remoteProvider = { id: 7, name: 'Local OpenAI', protocol: 'openai', endpoint: 'http://127.0.0.1:9000/v1', models: ['local-model'], key_count: 2, enabled: true, group_id: 'official' }
const remoteRoute = { id: 4, slug: 'chat', name: 'Chat route', description: 'Real description', patterns: ['chat-*'], is_default: true, list_members: true, enabled: true, candidates: [[7, 'local-model']] }
const thirdProvider = { ...remoteProvider, id: 8, name: 'Third provider' }
const threeCandidateRoute = { ...remoteRoute, candidates: [[7, 'local-model'], [8, 'local-model'], [7, 'backup-model']] }
const remoteRequest = { id: 'req-real', protocol: 'openai', model: 'local-model', route: 'chat', status: 'success', input_tokens: 10, output_tokens: 5, cost_micros: 42, latency_ms: 25, created_at: '2026-11-11T10:00:00Z' }

test('offers smart route groups separately from provider models', () => {
  const models = scopedModels([mapProvider(remoteProvider)], [mapRoute(remoteRoute, [mapProvider(remoteProvider)])])
  assert.equal(models.length, 2)
  assert.deepEqual(models.filter((model) => model.route), [{ value: 'chat', label: 'Chat route', detail: 'chat', route: true }])
  assert.equal(models.filter((model) => !model.route).length, 1)
})

test('maps real backend records to existing UI shapes', () => {
  assert.equal(mapProvider(remoteProvider).id, 7)
  assert.equal(mapProvider(remoteProvider).keyCount, 2)
  assert.equal(mapProvider(remoteProvider).models, 1)
  assert.equal(mapProvider(remoteProvider).autoSyncModels, false)
  assert.equal(mapProvider({ ...remoteProvider, auto_sync_models: true, model_sync_last_attempt_at: '2026-12-16T12:00:00Z', model_sync_last_error: '' }).autoSyncModels, true)
  assert.equal(mapRoute(remoteRoute, [mapProvider(remoteProvider)]).slug, 'chat')
  assert.equal(mapRoute(remoteRoute, [mapProvider(remoteProvider)]).name, 'Chat route')
  assert.equal(mapRoute(remoteRoute, [mapProvider(remoteProvider)]).description, 'Real description')
  assert.equal(mapRoute(remoteRoute, [mapProvider(remoteProvider)]).candidates[0].model, 'local-model')
  assert.equal(mapRequest(remoteRequest).tokens, '15')
  assert.equal(mapRequest(remoteRequest).status, 'success')
  assert.equal(mapRequest(remoteRequest).cost, '$0.000042')
  assert.equal(mapRequest(remoteRequest).model, 'local-model')
  assert.equal(mapRequest(remoteRequest).route, 'chat')
  assert.equal(mapRequest(remoteRequest).requestedModel, 'local-model')
  assert.deepEqual(mapRequest(remoteRequest).errors, [])
  const failedRequest = mapRequest({ ...remoteRequest, status: 'failed', requested_model: 'gpt-4o', model: '', errors: ['upstream HTTP 529', 'upstream HTTP 500'] })
  assert.equal(failedRequest.status, 'failed')
  assert.equal(failedRequest.requestedModel, 'gpt-4o')
  assert.deepEqual(failedRequest.errors, ['upstream HTTP 529', 'upstream HTTP 500'])
})

test('maps the model sync status the console translates', () => {
  const partial = { kind: 'partial', answered: 2, total: 3, failed: [1] }
  assert.deepEqual(mapProvider({ ...remoteProvider, model_sync_status: partial }).modelSyncStatus, partial)
  assert.deepEqual(mapProvider({ ...remoteProvider, model_sync_status: { kind: 'failed' } }).modelSyncStatus, { kind: 'failed' })
  // An absent or unrecognized status leaves the stored sentence to show as-is.
  assert.equal(mapProvider(remoteProvider).modelSyncStatus, null)
  assert.equal(mapProvider({ ...remoteProvider, model_sync_status: { kind: 'mystery' } }).modelSyncStatus, null)
})

test('serializes editor data for the real management API', () => {
  const provider = mapProvider(remoteProvider)
  const route = mapRoute(remoteRoute, [provider])
  assert.deepEqual(providerInput(provider, [{ value: 'secret', models: null }]), { name: 'Local OpenAI', protocol: 'openai', endpoint: 'http://127.0.0.1:9000/v1', models: ['local-model'], secret: 'secret', secrets: ['secret'], key_models: [], group_id: 'official', enabled: true, mode: 'single', proxy_pool_id: null, headers: [], param_replace: [], prompt_replace: [], param_defaults: [] })
  assert.deepEqual(routeInput(route, [provider]), { slug: 'chat', name: 'Chat route', description: 'Real description', patterns: ['chat-*'], is_default: true, list_members: true, enabled: true, candidates: [[7, 'local-model']], strategy: 'conversation-sticky', weights: [1], max_attempts: null, headers: [], param_replace: [], prompt_replace: [], param_defaults: [] })
  // Unspecified listing defaults to group-only so member models stay hidden.
  assert.equal(routeInput({ ...route, listMembers: undefined }, [provider]).list_members, false)
})

test('round-trips request rewrite rules through the management API shapes', () => {
  const remote = { ...remoteProvider, headers: [{ name: 'User-Agent', value: 'agent' }], param_replace: [{ field: 'model', pattern: '^gpt', replacement: 'qwen' }], prompt_replace: [{ pattern: 'a', replacement: 'b' }], param_defaults: [{ field: 'temperature', value: 0.2 }] }
  const provider = mapProvider(remote)
  assert.deepEqual(provider.headers, [{ name: 'User-Agent', value: 'agent' }])
  assert.deepEqual(provider.paramReplace, [{ field: 'model', pattern: '^gpt', replacement: 'qwen' }])
  assert.deepEqual(provider.promptReplace, [{ pattern: 'a', replacement: 'b' }])
  assert.deepEqual(provider.paramDefaults, [{ field: 'temperature', value: 0.2 }])
  assert.deepEqual(providerInput(provider).headers, [{ name: 'User-Agent', value: 'agent' }])
  assert.deepEqual(providerInput(provider).param_replace, [{ field: 'model', pattern: '^gpt', replacement: 'qwen' }])
  assert.deepEqual(mapProvider(remoteProvider).headers, [])
  const route = mapRoute({ ...remoteRoute, prompt_replace: [{ pattern: 'x', replacement: 'y' }] }, [provider])
  assert.deepEqual(route.promptReplace, [{ pattern: 'x', replacement: 'y' }])
  assert.deepEqual(routeInput(route, [provider]).prompt_replace, [{ pattern: 'x', replacement: 'y' }])
  assert.deepEqual(routeInput(mapRoute(remoteRoute, [provider]), [provider]).param_defaults, [])
  // The editor keeps raw JSON text beside the parsed value; only the value is sent.
  assert.deepEqual(
    providerInput({ ...provider, paramDefaults: [{ field: 'temperature', value: 0.2, text: '0.2' }] }).param_defaults,
    [{ field: 'temperature', value: 0.2 }],
  )
})

test('round-trips strategy and per-candidate weights through the route API shapes', () => {
  const provider = mapProvider(remoteProvider)
  const remote = { ...remoteRoute, candidates: [[7, 'local-model'], [7, 'local-model']], strategy: 'weighted', weights: [70, 30] }
  const route = mapRoute(remote, [provider])
  assert.equal(route.strategy, 'weighted')
  assert.deepEqual(route.candidates.map((candidate) => candidate.weight), [70, 30])
  const input = routeInput(route, [provider])
  assert.equal(input.strategy, 'weighted')
  assert.deepEqual(input.weights, [70, 30])
  // Legacy records without strategy/weights take the default strategy and unit weights.
  const legacy = mapRoute(remoteRoute, [provider])
  assert.equal(legacy.strategy, 'conversation-sticky')
  assert.deepEqual(routeInput(legacy, [provider]).weights, [1])
})

test('round-trips the per-route attempt budget through the route API shapes', () => {
  const provider = mapProvider(remoteProvider)
  // Legacy records without max_attempts inherit the gateway setting (null).
  const legacy = mapRoute(remoteRoute, [provider])
  assert.equal(legacy.maxAttempts, null)
  assert.equal(routeInput(legacy, [provider]).max_attempts, null)
  // 0 (unlimited) and a fixed budget survive the round trip.
  const unlimited = mapRoute({ ...remoteRoute, max_attempts: 0 }, [provider])
  assert.equal(unlimited.maxAttempts, 0)
  assert.equal(routeInput(unlimited, [provider]).max_attempts, 0)
  const bounded = mapRoute({ ...remoteRoute, max_attempts: 5 }, [provider])
  assert.equal(bounded.maxAttempts, 5)
  assert.equal(routeInput(bounded, [provider]).max_attempts, 5)
})

test('routes retain every candidate without primary/fallback copies', () => {
  const route = mapRoute(threeCandidateRoute, [mapProvider(remoteProvider), mapProvider(thirdProvider)])
  assert.deepEqual(route.candidates.map(({ provider, model }) => ({ provider, model })), [
    { provider: 'Local OpenAI', model: 'local-model' },
    { provider: 'Third provider', model: 'local-model' },
    { provider: 'Local OpenAI', model: 'backup-model' },
  ])
  assert.equal('primary' in route, false)
  assert.equal('fallback' in route, false)
})

test('uses the first entered secret for discovery and retains additional keys', () => {
  const provider = mapProvider(remoteProvider)
  assert.deepEqual(providerInput(provider, [{ value: 'first-secret', models: ['claude-a'] }, { value: 'second-secret', models: null }]), { name: 'Local OpenAI', protocol: 'openai', endpoint: 'http://127.0.0.1:9000/v1', models: ['local-model'], secret: 'first-secret', secrets: ['first-secret', 'second-secret'], key_models: [{ secret: 'first-secret', models: ['claude-a'] }], group_id: 'official', enabled: true, mode: 'single', proxy_pool_id: null, headers: [], param_replace: [], prompt_replace: [], param_defaults: [] })
})

test('preserves the plugin binding through provider map and save payloads', () => {
  const pluginProvider = mapProvider({ ...remoteProvider, plugin_id: 'echo' })
  assert.equal(pluginProvider.pluginId, 'echo')
  assert.equal(providerInput(pluginProvider).plugin_id, 'echo')
  assert.equal(providerInput({ ...pluginProvider, pluginId: 'other' }).plugin_id, 'other')
  assert.equal(providerInput({ ...pluginProvider, pluginId: null }).plugin_id, null)
  // Plain HTTP providers keep the wire shape unchanged (no plugin_id key).
  assert.equal(mapProvider(remoteProvider).pluginId, undefined)
  assert.equal('plugin_id' in providerInput(mapProvider(remoteProvider)), false)
})

test('round-trips the per-channel proxy pool binding', () => {
  const direct = mapProvider(remoteProvider)
  assert.equal(direct.proxyPoolId, null)
  assert.equal(providerInput(direct).proxy_pool_id, null)
  const bound = mapProvider({ ...remoteProvider, proxy_pool_id: 5 })
  assert.equal(bound.proxyPoolId, 5)
  assert.equal(providerInput(bound).proxy_pool_id, 5)
  const cleared = mapProvider({ ...remoteProvider, proxy_pool_id: null })
  assert.equal(providerInput(cleared).proxy_pool_id, null)
})

test('maps unified channel addresses and serializes per-address keys', () => {
  const remote = { ...remoteProvider, mode: 'unified', keys: [{ id: 11, models: null, endpoint_id: 21 }, { id: 12, models: ['m-b'], endpoint_id: 22 }], endpoints: [{ id: 21, endpoint: 'http://a.test/v1', keys: [{ id: 11, models: null }] }, { id: 22, endpoint: 'http://b.test/v1', keys: [{ id: 12, models: ['m-b'] }] }] }
  const provider = mapProvider(remote)
  assert.equal(provider.mode, 'unified')
  assert.deepEqual(provider.endpoints.map((entry) => entry.endpoint), ['http://a.test/v1', 'http://b.test/v1'])
  assert.deepEqual(provider.keyScopes.map((key) => key.endpointId), [21, 22])
  const input = providerInput(provider, [
    { value: '', models: null, endpointId: 21 },
    { value: 'new-a', models: null, endpointId: 21 },
    { value: 'new-b', models: ['m-b'], endpointId: 22 },
  ])
  assert.equal(input.endpoint, 'http://a.test/v1')
  assert.equal(input.secret, 'new-a')
  assert.deepEqual(input.endpoints, [
    { id: 21, endpoint: 'http://a.test/v1', secrets: ['new-a'], key_models: [] },
    { id: 22, endpoint: 'http://b.test/v1', secrets: ['new-b'], key_models: [{ secret: 'new-b', models: ['m-b'] }] },
  ])
})

test('address identity survives removal and single conversion; new draft ids stay off the wire', () => {
  const provider = mapProvider({ ...remoteProvider, mode: 'unified', endpoints: [
    { id: 21, endpoint: 'http://a.test/v1' },
    { id: 23, endpoint: 'http://c.test/v1' },
  ] })
  assert.deepEqual(providerInput(provider).endpoints.map((entry) => entry.id), [21, 23])
  provider.mode = 'single'
  provider.endpoints = [provider.endpoints[1]]
  assert.deepEqual(providerInput(provider).endpoints.map((entry) => entry.id), [23])
  provider.mode = 'unified'
  provider.endpoints.push({ id: -123, endpoint: 'http://new.test/v1', keys: [] })
  const wire = providerInput(provider, [{ endpointId: -123, value: 'new-key', models: ['local-model'] }])
  assert.deepEqual(wire.endpoints.map((entry) => entry.id), [23, null])
  assert.deepEqual(wire.endpoints[1].key_models, [{ secret: 'new-key', models: ['local-model'] }])
})

test('sends key material only on creation, never on metadata updates', () => {
  const policy = { name: 'CI', customValue: 'sk-client-value', maxAmount: 12.5, tokenLimit: 5000, rpm: 60, tpm: 10000, modelQuotas: { chat: { rpm: 10, tpm: 500 } }, ipWhitelist: ['127.0.0.1'], expiresAt: '2026-12-01', models: ['chat'], allowedGroups: ['official'], modelGroups: [3], excludedProviders: [7], enabled: true, mcpEnabled: false, mcpWrite: false }
  const metadata = { name: 'CI', models: ['chat'], token_limit: 5000, max_amount_micros: 12500000, rpm: 60, tpm: 10000, expires_at: '2026-12-01T00:00:00.000Z', mcp_enabled: false, mcp_write: false }
  // PUT /keys/{id} reuses this shape for keys whose plaintext is unknown: it must never carry a secret.
  assert.deepEqual(keyInput(policy), metadata)
  assert.deepEqual(keyCreateInput(policy), { ...metadata, secret: 'sk-client-value' })
  // A blank custom value lets the gateway generate the secret.
  assert.deepEqual(keyCreateInput({ ...policy, customValue: '' }), metadata)
  assert.deepEqual(policyInput(policy, [mapProvider(remoteProvider)]), { ip_whitelist: ['127.0.0.1'], model_quotas: { chat: { rpm: 10, tpm: 500 } }, allowed_groups: ['official'], model_groups: [3], excluded_providers: [7] })
})

test('preserves the selected client key expiration for the gateway', () => {
  const policy = { name: 'timed', customValue: '', maxAmount: null, tokenLimit: null, rpm: 0, tpm: 0, modelQuotas: {}, ipWhitelist: [], expiresAt: '2027-12-31T18:30', models: ['chat'], allowedGroups: [], excludedProviders: [], enabled: true }
  assert.equal(keyInput(policy).expires_at, new Date('2027-12-31T18:30').toISOString())
})

test('loads workspace only through real API and surfaces failures', async () => {
  const calls = []
  const client = apiClient(async (url, options) => { calls.push({ url, options }); return Response.json([]) })
  await client('/api/v1/providers')
  assert.equal(calls[0].url, '/api/v1/providers')
  assert.equal(calls[0].options.credentials, 'same-origin')
  await assert.rejects(apiClient(async () => Response.json({ error: { message: 'offline' } }, { status: 503 }))('/api/v1/providers'), (error) => {
    assert.ok(error instanceof ApiError)
    assert.equal(error.status, 503)
    assert.equal(error.message, 'offline')
    return true
  })
})

test('malformed JSON responses fail instead of becoming empty successful records', async () => {
  const client = apiClient(async () => new Response('<html>Bad Gateway</html>', {
    status: 200,
    headers: { 'content-type': 'application/json' },
  }))
  await assert.rejects(client('/api/v1/models/catalog'), /invalid JSON/)
})

test('empty and plain-text gateway errors remain readable', async () => {
  const noContent = apiClient(async () => new Response(null, { status: 204 }))
  assert.deepEqual(await noContent('/api/v1/requests', { method: 'DELETE' }), {})
  const badGateway = apiClient(async () => new Response('<html>Bad Gateway</html>', {
    status: 502,
    headers: { 'content-type': 'text/html' },
  }))
  await assert.rejects(badGateway('/api/v1/models/catalog'), (error) => {
    assert.equal(error.status, 502)
    assert.equal(error.message, 'Request failed (502)')
    return true
  })
})

test('scope edits follow stored key identity, never draft position', () => {
  // Issue #7: removing the first key shifted draft positions, so the old
  // index-based loop rewrote the wrong key's model scope.
  const scopes = [
    { id: 11, models: ['a'] },
    { id: 12, models: null },
    { id: 13, models: ['b'] },
  ]
  const drafts = [
    { value: '', models: ['a'], storedId: 11 }, // unchanged scope: no PUT
    { value: '', models: ['a', 'c'], storedId: 12 }, // null -> scoped: PUT
    { value: '', models: ['b'], storedId: 13 },
    { value: 'fresh-secret', models: ['a'], storedId: null }, // entered keys persist scope on creation
  ]
  assert.deepEqual(keyScopeChanges(scopes, drafts), [{ id: 12, models: ['a', 'c'] }])
  // A removed stored key has no draft left: its scope is never rewritten.
  assert.deepEqual(keyScopeChanges(scopes, drafts.slice(1)), [{ id: 12, models: ['a', 'c'] }])
  // Clearing a scope back to all models is a real change too.
  assert.deepEqual(
    keyScopeChanges(scopes, [{ value: '', models: null, storedId: 11 }]),
    [{ id: 11, models: null }],
  )
})

test('uses numeric provider ids so duplicate-looking names cannot exclude the wrong channel', () => {
  const providers = [
    mapProvider({ ...remoteProvider, id: 1, name: 'A' }),
    mapProvider({ ...remoteProvider, id: 2, name: '1' }),
  ]
  const policy = { name: 'CI', customValue: '', maxAmount: null, tokenLimit: null, rpm: 0, tpm: 0, modelQuotas: {}, ipWhitelist: [], expiresAt: null, models: [], allowedGroups: [], modelGroups: [], excludedProviders: [2], enabled: true, mcpEnabled: false, mcpWrite: false }
  assert.deepEqual(policyInput(policy, providers).excluded_providers, [2])
})

test('removes only stale excluded provider ids on save and preserves valid ones', () => {
  const providers = [
    mapProvider({ ...remoteProvider, id: 1, name: 'A' }),
    mapProvider({ ...remoteProvider, id: 2, name: '1' }),
    { id: 3, name: 'Upstream B' },
  ]
  const policy = { name: 'CI', customValue: '', maxAmount: null, tokenLimit: null, rpm: 0, tpm: 0, modelQuotas: {}, ipWhitelist: [], expiresAt: null, models: [], allowedGroups: [], modelGroups: [], excludedProviders: [2, 999, 3, 2], enabled: true, mcpEnabled: false, mcpWrite: false }
  assert.deepEqual(policyInput(policy, providers).excluded_providers, [2, 3])
})

test('provider save includes stored key scopes and removals beside new address keys', () => {
  const provider = mapProvider({
    ...remoteProvider,
    keys: [{ id: 11, models: null, endpoint_id: 21 }, { id: 12, models: null, endpoint_id: 21 }],
    endpoints: [{ id: 21, endpoint: remoteProvider.endpoint, keys: [{ id: 11, models: null }, { id: 12, models: null }] }],
  })
  const drafts = [
    { storedId: 12, endpointId: 21, value: '', models: ['local-model'] },
    { endpointId: 21, value: 'new-secret', models: null },
  ]
  const wire = providerInput(provider, drafts, [11])
  assert.deepEqual(wire.key_updates, [{ id: 12, models: ['local-model'] }])
  assert.deepEqual(wire.removed_key_ids, [11])
  assert.deepEqual(wire.endpoints[0].secrets, ['new-secret'])
  assert.deepEqual(providerInput(provider, drafts, []).removed_key_ids, [])
  assert.equal('key_updates' in providerInput(provider, drafts), false)
})

test('stored provider key edits replace by key id without touching secrets or removals', () => {
  const provider = mapProvider({
    ...remoteProvider,
    mode: 'unified',
    keys: [{ id: 11, models: ['local-model'], endpoint_id: 21 }],
    endpoints: [{ id: 21, endpoint: 'http://a.test/v1', keys: [{ id: 11, models: ['local-model'] }] }],
  })
  const replaced = providerInput(provider, [
    { storedId: 11, endpointId: 21, value: 'replacement', models: ['local-model'] },
  ], [])
  assert.deepEqual(replaced.key_replacements, [{ key_id: 11, secret: 'replacement' }])
  assert.deepEqual(replaced.key_updates, [])
  assert.deepEqual(replaced.removed_key_ids, [])
  assert.equal(replaced.secret, '')
  assert.deepEqual(replaced.secrets, [])
  assert.deepEqual(replaced.key_models, [])
  assert.deepEqual(replaced.endpoints[0].secrets, [])
  assert.deepEqual(replaced.endpoints[0].key_models, [])

  // An explicitly changed scope is still carried through key_updates.
  const rescoped = providerInput(provider, [
    { storedId: 11, endpointId: 21, value: 'replacement', models: ['other-model'] },
  ], [])
  assert.deepEqual(rescoped.key_replacements, [{ key_id: 11, secret: 'replacement' }])
  assert.deepEqual(rescoped.key_updates, [{ id: 11, models: ['other-model'] }])

  // A blank stored key keeps its row; a separately added key is the only secret sent.
  const blankAndAdded = providerInput(provider, [
    { storedId: 11, endpointId: 21, value: '', models: ['local-model'] },
    { storedId: null, endpointId: 21, value: 'added', models: ['local-model'] },
  ], [])
  assert.equal('key_replacements' in blankAndAdded, false)
  assert.deepEqual(blankAndAdded.removed_key_ids, [])
  assert.deepEqual(blankAndAdded.key_updates, [])
  assert.deepEqual(blankAndAdded.secrets, ['added'])
  assert.deepEqual(blankAndAdded.key_models, [{ secret: 'added', models: ['local-model'] }])
  assert.deepEqual(blankAndAdded.endpoints[0].secrets, ['added'])

  // A replacement equal to another stored secret must never be deleted first:
  // it is only a key_replacements entry so the backend can reject it atomically.
  const duplicate = providerInput(provider, [
    { storedId: 11, endpointId: 21, value: 'already-stored', models: ['local-model'] },
  ], [])
  assert.deepEqual(duplicate.key_replacements, [{ key_id: 11, secret: 'already-stored' }])
  assert.deepEqual(duplicate.removed_key_ids, [])
  assert.deepEqual(duplicate.secrets, [])
})
