import assert from 'node:assert/strict'
import test from 'node:test'

import { parseKeyPolicy, parseTokenLimit, splitExcludedProviders } from './key-policy.ts'

const defaults = { name: 'bot', customValue: '', maxAmount: '', tokenLimit: '', rpm: '0', tpm: '0', modelQuotas: '', ipWhitelist: '', expiresAt: '', routeModels: ['smart-route'], providerModels: ['gpt-4o'], allowedGroups: [], excludedProviders: [], enabled: true, mcpEnabled: false, mcpWrite: false }

test('accepts human-friendly token limits', () => {
  assert.equal(parseTokenLimit('100w'), 1000000)
  assert.equal(parseTokenLimit('100万'), 1000000)
  assert.equal(parseTokenLimit('1000000'), 1000000)
  assert.equal(parseTokenLimit(''), null)
})

test('Chinese and Japanese hundred-million units use the same token limit multiplier', () => {
  for (const unit of ['亿', '億']) {
    assert.equal(parseTokenLimit(`5${unit}`), 500000000)
    assert.equal(parseKeyPolicy({ ...defaults, tokenLimit: `1.5${unit}` }).tokenLimit, 150000000)
  }
})

test('rejects invalid token limits', () => {
  assert.throws(() => parseTokenLimit('many'), /Token/)
  assert.throws(() => parseTokenLimit('5億万'), /Token/)
})

test('defaults to no per-model quotas', () => {
  const policy = parseKeyPolicy(defaults)
  assert.deepEqual(policy.modelQuotas, {})
})

test('accepts explicit per-model quotas', () => {
  const policy = parseKeyPolicy({ ...defaults, modelQuotas: '{"gpt-4o":{"rpm":5,"tpm":50000}}' })
  assert.deepEqual(policy.modelQuotas, { 'gpt-4o': { rpm: 5, tpm: 50000 } })
})

test('builds a complete key policy with unlimited optional limits', () => {
  const policy = parseKeyPolicy({ ...defaults, modelQuotas: '{"gpt-4o":{"rpm":5,"tpm":50000}}', maxAmount: '', tokenLimit: '', expiresAt: '' })
  assert.equal(policy.maxAmount, null)
  assert.equal(policy.tokenLimit, null)
  assert.equal(policy.expiresAt, null)
  assert.equal(policy.rpm, 0)
  assert.deepEqual(policy.modelQuotas, { 'gpt-4o': { rpm: 5, tpm: 50000 } })
})

test('rejects invalid per-model quota JSON', () => {
  assert.throws(() => parseKeyPolicy({ ...defaults, modelQuotas: '{"gpt-4o":{"rpm":-1}}' }), /model quota/)
  assert.throws(() => parseKeyPolicy({ ...defaults, modelQuotas: '[]' }), /model quota/)
})

test('validates IPv4, IPv6 and CIDR whitelist entries', () => {
  const policy = parseKeyPolicy({ ...defaults, ipWhitelist: '10.0.0.1, 192.168.0.0/16, ::1, 2001:db8::/32' })
  assert.deepEqual(policy.ipWhitelist, ['10.0.0.1', '192.168.0.0/16', '::1', '2001:db8::/32'])
  assert.throws(() => parseKeyPolicy({ ...defaults, ipWhitelist: '999.0.0.1' }), /IP/)
})

test('accepts only complete bearer tokens as a custom secret', () => {
  const value = 'Abcdefghijklmnop-._~+/='
  const policy = parseKeyPolicy({ ...defaults, customValue: `  ${value}  `, expiresAt: '2027-12-31T00:00' })
  assert.equal(policy.customValue, value)
  assert.equal(policy.expiresAt, '2027-12-31T00:00')
  assert.equal(parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(256) }).customValue.length, 256)
  assert.equal(parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(255) + '=' }).customValue.length, 256)
  assert.equal(parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(15) + '=' }).customValue.endsWith('='), true)
  // Shorter than 16, longer than 256, whitespace, or a misplaced '=' are rejected.
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(15) }), /custom key/)
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(257) }), /custom key/)
  // The optional trailing '=' counts toward the 256-character total.
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(256) + '=' }), /custom key/)
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(8) + ' ' + 'b'.repeat(8) }), /custom key/)
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(16) + '=b' }), /custom key/)
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(16) + '==' }), /custom key/)
  assert.throws(() => parseKeyPolicy({ ...defaults, customValue: 'a'.repeat(15) + '!' }), /custom key/)
})

test('merges the two scope selections into one deduplicated wire model list', () => {
  const policy = parseKeyPolicy({ ...defaults, routeModels: ['qwen4-max', 'smart-route'], providerModels: ['qwen4-max', 'gpt-4o'] })
  assert.deepEqual(policy.models, ['qwen4-max', 'smart-route', 'gpt-4o'])
  assert.equal('routeModels' in policy, false)
  assert.equal('providerModels' in policy, false)
})

test('keeps numeric provider exclusions and marks deleted provider ids separately', () => {
  const providers = [{ id: 1, name: 'A' }, { id: 2, name: '1' }, { id: 3, name: 'Upstream B' }]
  assert.deepEqual(splitExcludedProviders([2, 999, 2], providers), { valid: [2], missing: [999] })
  const policy = parseKeyPolicy({ ...defaults, excludedProviders: [2, 999] })
  assert.deepEqual(policy.excludedProviders, [2, 999])
})

test('clearing one scope selection never removes the other', () => {
  const routesOnly = parseKeyPolicy({ ...defaults, routeModels: ['smart-route'], providerModels: [] })
  assert.deepEqual(routesOnly.models, ['smart-route'])
  const providersOnly = parseKeyPolicy({ ...defaults, routeModels: [], providerModels: ['gpt-4o'] })
  assert.deepEqual(providersOnly.models, ['gpt-4o'])
  const bothCleared = parseKeyPolicy({ ...defaults, routeModels: [], providerModels: [] })
  assert.deepEqual(bothCleared.models, [])
})

test('a comma is a thousands separator, never silently deleted', () => {
  // Issue #605: stripping commas turned a lone `,` into "unlimited" and glued
  // the digits around a misplaced one (`1,,2` → 12). Well-formed grouping
  // passes; anything else the user should fix.
  assert.equal(parseTokenLimit('10,000'), 10000)
  assert.equal(parseTokenLimit('1,000,000'), 1000000)
  assert.equal(parseTokenLimit('1,000,000,000'), 1000000000)
  for (const bad of [',', '1,,2', '1,00', '12,34', ',5', '5,', '1,5万', '10,000.5']) {
    assert.throws(() => parseTokenLimit(bad), /Invalid Token limit/, JSON.stringify(bad))
  }
  // A deliberate blank still clears the limit.
  assert.equal(parseTokenLimit(''), null)
  assert.equal(parseTokenLimit('   '), null)
})
