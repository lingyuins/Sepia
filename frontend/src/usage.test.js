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
  receiptKeyGroups,
  shareOf,
  successRate,
  totalTokens,
  usageIdentity,
  usageLabel,
  usageMetricValue,
  usageSeriesIdentity,
  usageSeriesValue,
  usageTrendGroups,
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

test('series identity separates same-name keys and disambiguates their legends', () => {
  const row = (time, key, client_key_id, requests, input_tokens = 0) => ({
    time,
    requests,
    input_tokens,
    output_tokens: 0,
    cached_tokens: 0,
    reasoning_tokens: 0,
    cost_micros: 0,
    key,
    client_key_id,
  })
  const rows = [
    row('2026-12-01T00:00:00Z', 'shared', 1, 3),
    row('2026-12-02T00:00:00Z', 'shared', 1, 2),
    row('2026-12-01T00:00:00Z', 'shared', 2, 1),
    row('2026-12-01T00:00:00Z', 'unique', 3, 1),
  ]
  // Same display name, different key identity; same identity across buckets.
  assert.notEqual(usageSeriesIdentity(rows[0], 'key'), usageSeriesIdentity(rows[2], 'key'))
  assert.equal(usageSeriesIdentity(rows[0], 'key'), usageSeriesIdentity(rows[1], 'key'))
  const { groups, hasOther } = usageTrendGroups(rows, 'key', (entry) => entry.requests, 6, 'UNKNOWN')
  assert.equal(hasOther, false)
  assert.deepEqual(groups.map((entry) => [entry.label, entry.name, entry.total]), [
    ['shared', 'shared #1', 5],
    ['shared', 'shared #2', 1],
    ['unique', 'unique', 1],
  ])
  const limited = usageTrendGroups(rows, 'key', (entry) => entry.requests, 2, 'UNKNOWN')
  assert.equal(limited.groups.length, 2)
  assert.equal(limited.hasOther, true)
  // Label-identified dimensions still merge by label.
  const models = usageTrendGroups(
    [{ ...rows[0], model: 'm' }, { ...rows[2], model: 'm' }],
    'model',
    (entry) => entry.requests,
    6,
    'UNKNOWN',
  )
  assert.deepEqual(models, {
    groups: [{ key: 'model:m', label: 'm', name: 'm', identity: null, total: 4 }],
    hasOther: false,
  })
  const unnamed = usageTrendGroups(
    [row('2026-12-01T00:00:00Z', '', 4, 2)],
    'key',
    (entry) => entry.requests,
    6,
    'UNKNOWN',
  )
  assert.equal(unnamed.groups[0].name, 'UNKNOWN')
})

test('an unfiltered receipt keeps the deleted-key group and its cost lines', () => {
  const deleted = {
    ...group,
    key: '(deleted key)',
    client_key_id: null,
    cost_micros: 84,
    models: [{ model: 'gpt-x', requests: 2, input_tokens: 10, output_tokens: 5, cost_micros: 84 }],
  }
  const groups = [group, deleted]
  assert.deepEqual(receiptKeyGroups(groups, null).map((entry) => entry.key), ['traffic', '(deleted key)'])
  assert.deepEqual(receiptKeyGroups(groups, null)[1].models, deleted.models)
  assert.deepEqual(receiptKeyGroups(groups, 7).map((entry) => entry.key), ['traffic'])
  assert.deepEqual(receiptKeyGroups(undefined, null), [])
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

test('a deleted provider stays one unnumbered provider series group', () => {
  const rows = [
    { ...group, time: '2026-12-01T00:00:00Z', provider: '(deleted provider)', provider_id: null, requests: 2 },
    { ...group, time: '2026-12-02T00:00:00Z', provider: '(deleted provider)', provider_id: null, requests: 1 },
  ]
  assert.equal(usageIdentity(rows[0], 'provider'), null)
  assert.equal(usageSeriesIdentity(rows[0], 'provider'), 'provider:(deleted provider)')
  const { groups, hasOther } = usageTrendGroups(rows, 'provider', (entry) => entry.requests, 6, 'UNKNOWN')
  assert.equal(hasOther, false)
  assert.deepEqual(groups, [
    {
      key: 'provider:(deleted provider)',
      label: '(deleted provider)',
      name: '(deleted provider)',
      identity: null,
      total: 3,
    },
  ])
})
