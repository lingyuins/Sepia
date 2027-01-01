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

test('commas are thousand separators, not noise (#605)', () => {
  assert.equal(parseTokenLimit('10,000'), 10000)
  assert.equal(parseTokenLimit('1,000,000'), 1000000)
  assert.throws(() => parseTokenLimit(','), /Token/)
  assert.throws(() => parseTokenLimit('1,,2'), /Token/)
  assert.throws(() => parseTokenLimit('1,5万'), /Token/)
  assert.throws(() => parseTokenLimit('10,000,'), /Token/)
  // A mis-grouped comma must fail the same way through the full policy parse
  // so the dialog keeps the draft and shows its correction hint.
  assert.throws(() => parseKeyPolicy({ ...defaults, tokenLimit: '1,,2' }), /Token/)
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

test('an unfinished number is rejected instead of reading as a blank limit', () => {
  // A number input holding a lone `.` reports value '' with validity.badInput
  // true (#598). Blank means unlimited; badInput means "not done typing", and
  // the two must not collapse once a collapsed section unmounts the input.
  assert.equal(parseKeyPolicy({ ...defaults, maxAmount: '' }).maxAmount, null)
  assert.throws(() => parseKeyPolicy({ ...defaults, maxAmount: '', badInput: new Set(['maxAmount']) }), /Invalid number input/)
  assert.throws(() => parseKeyPolicy({ ...defaults, rpm: '0', badInput: new Set(['rpm']) }), /Invalid number input/)
  // The mark is per field: a valid edit elsewhere does not clear it, and a
  // draft that never set the field parses as before.
  assert.equal(parseKeyPolicy({ ...defaults, maxAmount: '5', badInput: new Set() }).maxAmount, 5)
  // The mark is form state only: it never travels with the parsed policy.
  assert.equal('badInput' in parseKeyPolicy({ ...defaults, badInput: new Set() }), false)
  assert.equal(parseKeyPolicy(defaults).maxAmount, null)
})
