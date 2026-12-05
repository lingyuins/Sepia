import test from 'node:test'
import assert from 'node:assert/strict'
import {
  cacheReadRate,
  clientFamily,
  formatCostMicros,
  formatFirstByteMs,
  formatLastActive,
  formatShare,
  rankUsageGroups,
  reasoningShare,
  shareOf,
  successRate,
  totalTokens,
  usageIdentity,
  usageLabel,
  usageMetricValue,
  usageSeriesValue,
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
  assert.equal(usageLabel({ ...group, client: 'opencode/1.2.3' }, 'client'), 'opencode/1.2.3')
  assert.equal(usageIdentity(group, 'key'), 7)
  assert.equal(usageIdentity({ ...group, provider_id: 2 }, 'provider'), 2)
  assert.equal(usageIdentity({ ...group, model: 'gpt-5' }, 'model'), null)
  assert.equal(usageIdentity({ ...group, route: 'alpha' }, 'route'), null)
  assert.equal(usageIdentity({ ...group, client: 'curl/8' }, 'client'), null)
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
  // A zero total has no share at all, not a 0%.
  assert.equal(shareOf(5, 0), null)
  assert.equal(shareOf(5, 20), 0.25)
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
  // A positive cost too small for four decimals reports its bound, never $0.0000.
  assert.equal(formatCostMicros(40), '$<0.0001')
  assert.equal(formatCostMicros(1), '$<0.0001')
  assert.equal(formatCostMicros(50), '$0.0001')
  assert.equal(formatShare(null), '—')
  assert.equal(formatShare(0.4483), '44.8%')
  assert.equal(formatShare(1), '100%')
  // Only a share that rounds to 100% at zero decimals may drop them.
  assert.equal(formatShare(0.9995), '100%')
  assert.equal(formatShare(0.997), '99.7%')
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

test('client rows keep the raw user agent and map a family for display', () => {
  assert.equal(clientFamily('opencode/1.2.3'), 'OpenCode')
  assert.equal(clientFamily('claude-code/0.9'), 'Claude Code')
  // Claude Code's own CLI User-Agent, as recorded on real requests.
  assert.equal(clientFamily('claude-cli/2.1.0 (external, cli)'), 'Claude Code')
  assert.equal(clientFamily('python-httpx/0.27'), 'Python HTTPX')
  assert.equal(clientFamily('curl/8.4.0'), 'curl')
  assert.equal(clientFamily('Cursor/0.42'), 'Cursor')
  assert.equal(clientFamily('roo-code/1.2'), 'Roo Code')
  assert.equal(clientFamily('langchain/0.2'), 'LangChain')
  assert.equal(clientFamily('Mozilla/5.0 (X11; Linux x86_64)'), 'Browser')
  assert.equal(clientFamily(''), '')
  assert.equal(clientFamily(null), '')
  // An unknown agent falls back to the raw string instead of a fabricated family.
  assert.equal(clientFamily('acme-agent/2'), 'acme-agent/2')
})

test('first byte and last active render an em dash instead of a zero', () => {
  assert.equal(formatFirstByteMs(412.4), '412 ms')
  assert.equal(formatFirstByteMs(0), '—')
  assert.equal(formatFirstByteMs(null), '—')
  assert.equal(formatFirstByteMs(undefined), '—')
  assert.equal(formatLastActive(null, 'en-US'), '—')
  assert.equal(formatLastActive('not-a-date', 'en-US'), 'not-a-date')
  assert.match(formatLastActive('2026-12-04T08:30:00Z', 'en-US'), /12/)
})

test('series rows expose only the measures they carry', () => {
  const row = {
    time: '2026-12-04T00:00:00Z',
    requests: 5,
    input_tokens: 100,
    output_tokens: 20,
    cached_tokens: 10,
    reasoning_tokens: 2,
    cost_micros: 300,
    model: 'gpt-x',
  }
  assert.equal(usageSeriesValue(row, 'requests'), 5)
  assert.equal(usageSeriesValue(row, 'tokens'), 120)
  assert.equal(usageSeriesValue(row, 'output'), 20)
  assert.equal(usageSeriesValue(row, 'cost'), 300)
})
