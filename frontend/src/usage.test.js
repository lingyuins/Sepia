import test from 'node:test'
import assert from 'node:assert/strict'
import {
  cacheReadRate,
  formatCostMicros,
  formatShare,
  rankUsageGroups,
  reasoningShare,
  shareOf,
  successRate,
  totalTokens,
  usageIdentity,
  usageLabel,
  usageMetricValue,
} from './usage.ts'

const group = {
  requests: 4,
  successful: 3,
  input_tokens: 1000,
  output_tokens: 200,
  cached_tokens: 400,
  reasoning_tokens: 50,
  cost_micros: 12_500,
  key: 'traffic',
  client_key_id: 7,
}

test('the label field follows the dimension and identity exists only for key and provider', () => {
  assert.equal(usageLabel(group, 'key'), 'traffic')
  assert.equal(usageLabel({ ...group, model: 'gpt-5' }, 'model'), 'gpt-5')
  assert.equal(usageLabel({ ...group, route: 'alpha' }, 'route'), 'alpha')
  assert.equal(usageLabel({ ...group, provider: 'Cache Mock', provider_id: 2 }, 'provider'), 'Cache Mock')
  assert.equal(usageIdentity(group, 'key'), 7)
  assert.equal(usageIdentity({ ...group, provider_id: 2 }, 'provider'), 2)
  assert.equal(usageIdentity({ ...group, model: 'gpt-5' }, 'model'), null)
  assert.equal(usageIdentity({ ...group, route: 'alpha' }, 'route'), null)
})

test('derived rates return null instead of dividing by zero', () => {
  assert.equal(cacheReadRate(group), 0.4)
  assert.equal(reasoningShare(group), 0.25)
  assert.equal(successRate(group), 0.75)
  assert.equal(totalTokens(group), 1200)
  const empty = { ...group, requests: 0, successful: 0, input_tokens: 0, output_tokens: 0 }
  assert.equal(cacheReadRate(empty), null)
  assert.equal(reasoningShare(empty), null)
  assert.equal(successRate(empty), null)
  assert.equal(shareOf(5, 0), 0)
})

test('a missing id or label never renders as the string undefined', () => {
  assert.equal(usageLabel({ ...group, key: undefined }, 'key'), '')
  assert.equal(usageIdentity({ ...group, client_key_id: null }, 'key'), null)
})

test('cost, share and metric formatting stay finite', () => {
  assert.equal(formatCostMicros(0), '$0')
  assert.equal(formatCostMicros(6_400), '$0.0064')
  assert.equal(formatCostMicros(1_500_000), '$1.50')
  assert.equal(formatCostMicros(250_000_000), '$250')
  assert.equal(formatShare(null), '—')
  assert.equal(formatShare(0.4483), '44.8%')
  assert.equal(formatShare(1), '100%')
  assert.equal(usageMetricValue(group, 'cost'), 12_500)
  assert.equal(usageMetricValue(group, 'tokens'), 1200)
  assert.equal(usageMetricValue(group, 'output'), 200)
  assert.equal(usageMetricValue(group, 'requests'), 4)
})

test('ranking sorts by the selected metric without mutating the input', () => {
  const groups = [
    { ...group, key: 'a', cost_micros: 10, requests: 90 },
    { ...group, key: 'b', cost_micros: 90, requests: 10 },
    { ...group, key: 'c', cost_micros: 50, requests: 50 },
  ]
  assert.deepEqual(rankUsageGroups(groups, 'cost').map((item) => item.key), ['b', 'c', 'a'])
  assert.deepEqual(rankUsageGroups(groups, 'requests').map((item) => item.key), ['a', 'c', 'b'])
  assert.deepEqual(groups.map((item) => item.key), ['a', 'b', 'c'])
})
