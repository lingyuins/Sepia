import assert from 'node:assert/strict'
import test from 'node:test'

import { keyCreateInput, keyEditDraft, keyInput, policyInput } from './api.ts'
import { parseKeyPolicy } from './key-policy.ts'

process.env.TZ = 'UTC'

const stored = {
  id: 7,
  name: 'prod-bot',
  models: ['smart-route', 'gpt-4o', 'legacy-model'],
  token_limit: 1000000,
  max_amount_micros: 2500000,
  rpm: 60,
  tpm: 1000,
  expires_at: '2099-01-01T00:00:00.000Z',
  enabled: false,
  mcp_enabled: true,
  mcp_write: true,
  model_groups: [3],
  ip_whitelist: ['10.0.0.1', '192.168.0.0/16'],
  model_quotas: { 'gpt-4o': { rpm: 5, tpm: 50000 } },
  allowed_groups: ['official'],
  excluded_providers: [2],
}
const providers = [{ id: 2, name: 'Upstream B' }]

test('splits stored scope back into route and provider selections', () => {
  const draft = keyEditDraft(stored, ['smart-route', 'other-route'])
  assert.deepEqual(draft.routeModels, ['smart-route'])
  // Unknown entries stay in providerModels so saving never drops stored grants.
  assert.deepEqual(draft.providerModels, ['gpt-4o', 'legacy-model'])
  assert.deepEqual(draft.modelGroups, [3])
  assert.deepEqual(draft.allowedGroups, ['official'])
  assert.deepEqual(draft.excludedProviders, [2])
  assert.equal(draft.enabled, false)
  assert.equal(draft.customValue, '')
  assert.equal(draft.mcpEnabled, true)
  assert.equal(draft.mcpWrite, true)
})

test('restores limits, quotas, whitelist and minute-precision expiry', () => {
  const draft = keyEditDraft(stored, ['smart-route'])
  assert.equal(draft.maxAmount, '2.5')
  assert.equal(draft.tokenLimit, '1000000')
  assert.equal(draft.rpm, '60')
  assert.equal(draft.tpm, '1000')
  assert.deepEqual(JSON.parse(draft.modelQuotas), { 'gpt-4o': { rpm: 5, tpm: 50000 } })
  assert.equal(draft.ipWhitelist, '10.0.0.1, 192.168.0.0/16')
  assert.equal(draft.expiresAt, '2099-01-01T00:00')
})

test('metadata updates never carry key material for hash-only keys', () => {
  const draft = keyEditDraft({ ...stored, copyable: false, token_hint: null }, ['smart-route'])
  const policy = parseKeyPolicy({ ...draft, customValue: 'abcdefghijklmnop' })
  assert.equal('secret' in keyInput(policy, stored), false)
  assert.equal(keyCreateInput(policy).secret, 'abcdefghijklmnop')
})

test('an edited key round-trips to the same wire metadata', () => {
  const draft = keyEditDraft(stored, ['smart-route'])
  const policy = parseKeyPolicy(draft)
  const wire = keyInput(policy, stored)
  assert.equal(wire.name, stored.name)
  assert.deepEqual(wire.models, stored.models)
  assert.equal(wire.token_limit, stored.token_limit)
  assert.equal(wire.max_amount_micros, stored.max_amount_micros)
  assert.equal(wire.rpm, stored.rpm)
  assert.equal(wire.tpm, stored.tpm)
  assert.equal(wire.expires_at, '2099-01-01T00:00:00.000Z')
  assert.equal(wire.mcp_enabled, stored.mcp_enabled)
  assert.equal(wire.mcp_write, stored.mcp_write)
  const policyWire = policyInput(policy, providers)
  assert.deepEqual(policyWire.ip_whitelist, stored.ip_whitelist)
  assert.deepEqual(policyWire.model_quotas, stored.model_quotas)
  assert.deepEqual(policyWire.allowed_groups, stored.allowed_groups)
  assert.deepEqual(policyWire.model_groups, stored.model_groups)
  assert.deepEqual(policyWire.excluded_providers, stored.excluded_providers)
})

test('one client-key save carries metadata, access policy and enabled state', () => {
  const draft = keyEditDraft(stored, ['smart-route'])
  const policy = parseKeyPolicy({ ...draft, customValue: 'management-test-key' })
  const wire = keyInput(policy, stored, providers)
  assert.equal(wire.enabled, false)
  assert.equal(wire.name, stored.name)
  assert.equal(wire.expires_at, stored.expires_at)
  assert.equal('secret' in wire, false)
  assert.deepEqual(wire.policy, {
    ip_whitelist: stored.ip_whitelist,
    model_quotas: stored.model_quotas,
    allowed_groups: stored.allowed_groups,
    model_groups: stored.model_groups,
    excluded_providers: stored.excluded_providers,
  })
  const created = keyCreateInput(policy, providers)
  assert.equal(created.secret, 'management-test-key')
  assert.equal(created.enabled, false)
  assert.deepEqual(created.policy, wire.policy)
})

test('MCP write access never survives without read access', () => {
  // A stored key whose read grant was revoked must not keep write access,
  // and the wire must never carry write without read.
  const draft = keyEditDraft({ ...stored, mcp_enabled: false, mcp_write: true }, [])
  assert.equal(draft.mcpEnabled, false)
  assert.equal(draft.mcpWrite, false)
  const wire = keyInput(parseKeyPolicy(draft))
  assert.equal(wire.mcp_enabled, false)
  assert.equal(wire.mcp_write, false)
  // Toggling read off in the dialog clears write on the way out.
  const granted = keyInput(parseKeyPolicy({ ...draft, mcpEnabled: false, mcpWrite: true }))
  assert.equal(granted.mcp_write, false)
  // Keys stored before the MCP columns existed get no MCP access.
  const legacy = keyEditDraft({ id: 2, name: 'legacy', models: [], token_limit: 0, max_amount_micros: 0, rpm: 0, tpm: 0, expires_at: null, enabled: true }, [])
  assert.equal(legacy.mcpEnabled, false)
  assert.equal(legacy.mcpWrite, false)
})

test('zero budgets and missing policy fields prefill as unlimited/empty', () => {
  const draft = keyEditDraft({ id: 1, name: 'minimal', models: [], token_limit: 0, max_amount_micros: 0, rpm: 0, tpm: 0, expires_at: null, enabled: true }, [])
  assert.equal(draft.maxAmount, '')
  assert.equal(draft.tokenLimit, '')
  assert.equal(draft.expiresAt, '')
  assert.equal(draft.modelQuotas, '')
  assert.equal(draft.ipWhitelist, '')
  assert.deepEqual(draft.routeModels, [])
  assert.deepEqual(draft.providerModels, [])
  assert.deepEqual(draft.modelGroups, [])
  assert.deepEqual(draft.allowedGroups, [])
  assert.deepEqual(draft.excludedProviders, [])
  assert.equal(draft.enabled, true)
  const policy = parseKeyPolicy(draft)
  const wire = keyInput(policy)
  assert.equal(wire.token_limit, 0)
  assert.equal(wire.max_amount_micros, 0)
  assert.equal(wire.expires_at, null)
})

test('unrelated edits preserve the exact expired wire timestamp', () => {
  const expired = { ...stored, expires_at: '2020-01-01T09:12:37.123Z' }
  const draft = keyEditDraft(expired, ['smart-route'])
  const policy = parseKeyPolicy({ ...draft, name: 'renamed expired key' })
  assert.equal(keyInput(policy, expired).expires_at, '2020-01-01T09:12:37.123Z')
  assert.equal(keyInput({ ...policy, expiresAt: null }, expired).expires_at, null)
})

test('keeps numeric exclusions across ambient names and drops only stale ids when saving', () => {
  const providers = [
    { id: 1, name: 'A' },
    { id: 2, name: '1' },
    { id: 3, name: 'Upstream B' },
  ]
  const excludedKey = { ...stored, excluded_providers: [2, 999, 2] }
  const draft = keyEditDraft(excludedKey, ['smart-route'])
  assert.deepEqual(draft.excludedProviders, [2, 999])
  const renamed = parseKeyPolicy({ ...draft, name: 'renamed after provider deletion' })
  const wire = keyInput(renamed, excludedKey, providers)
  assert.equal(wire.name, 'renamed after provider deletion')
  assert.deepEqual(wire.policy.excluded_providers, [2])
  const rescoped = parseKeyPolicy({ ...draft, excludedProviders: [2, 3, 999] })
  assert.deepEqual(keyInput(rescoped, excludedKey, providers).policy.excluded_providers, [2, 3])
})

test('datetime-local expiration round-trips in the local timezone', () => {
  const previous = process.env.TZ
  process.env.TZ = 'Asia/Tokyo'
  try {
    const draft = keyEditDraft(stored, [])
    assert.equal(draft.expiresAt, '2099-01-01T09:00')
    const changed = parseKeyPolicy({ ...draft, expiresAt: '2099-01-01T10:30' })
    assert.equal(keyInput(changed, stored).expires_at, '2099-01-01T01:30:00.000Z')
  } finally {
    if (previous === undefined) delete process.env.TZ
    else process.env.TZ = previous
  }
})
