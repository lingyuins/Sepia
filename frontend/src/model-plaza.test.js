import assert from 'node:assert/strict'
import test from 'node:test'

import {
  canUseQuote, catalogTimestamp, channelPriceDraft, channelPriceInput, channelPriceRange, readChannelPriceTarget,
  filterFamilies, formatContext, formatPrice, formatReferencePrice, globMatch,
  groupFamilies, mapCatalog, mapMetadata, modelKind, modelRoutable, paginateFamilies, referenceVariant, routeForModel,
} from './model-plaza.ts'

const route = (overrides = {}) => ({
  id: 1, name: 'smart', slug: 'smart-x', description: '', primary: 'alpha', primaryModel: 'gpt-x',
  fallback: '', fallbackModel: '', strategy: 'Failover', active: true, requests: '0',
  patterns: ['smart-x'], listMembers: true, isDefault: false,
  candidates: [{ id: '1-0', provider: 'alpha', model: 'gpt-x', enabled: true, weight: 1 }],
  ...overrides,
})

const channel = (overrides = {}) => ({
  provider_id: 1, provider: 'alpha', group_id: 'official', protocol: 'openai', enabled: true,
  key_count: 2, input_price_micros: 1_000_000, output_price_micros: 2_000_000, cache_read_price_micros: 100_000,
  cache_write_price_micros: 200_000,
  routes: [{ slug: 'smart-x', name: 'Smart X' }],
  ...overrides,
})

const meta = (overrides = {}) => ({
  source_id: 'openai/gpt-x', base_model: 'gpt-x', display_name: 'GPT-X', description: 'a model',
  context_length: 128000, input_modalities: ['text', 'image'], output_modalities: ['text'],
  capabilities: ['tools', 'reasoning', 'vision'], input_price_nanos: 1_000, output_price_nanos: 2_000,
  cache_read_price_nanos: 100, cache_write_price_nanos: null,
  ...overrides,
})

const catalog = [
  { model: 'gpt-x', base_model: 'gpt-x', metadata: meta(), channels: [channel(), channel({ provider_id: 2, provider: 'beta', group_id: 'free', enabled: false, key_count: 0, input_price_micros: null, output_price_micros: null, routes: [] })] },
  { model: 'gpt-x-2024-08-06', base_model: 'gpt-x', metadata: meta({ source_id: 'openai/gpt-x-2024-08-06', display_name: 'GPT-X (dated)' }), channels: [channel({ routes: [] })] },
  { model: 'text-embedding-3-small', base_model: 'text-embedding-3-small', metadata: null, channels: [channel({ key_count: 1, input_price_micros: 20_000, output_price_micros: null, routes: [] })] },
]

test('mapCatalog converts snake_case records including metadata', () => {
  const models = mapCatalog(catalog)
  assert.equal(models[0].baseModel, 'gpt-x')
  assert.equal(models[0].metadata.displayName, 'GPT-X')
  assert.equal(models[0].metadata.inputPriceNanos, 1_000)
  assert.equal(models[0].channels[0].inputPriceMicros, 1_000_000)
  assert.equal(models[0].channels[1].inputPriceMicros, null)
  assert.equal(models[0].channels[0].cacheReadPriceMicros, 100_000)
  assert.equal(models[0].channels[1].cacheReadPriceMicros, 100_000)
  assert.equal(mapCatalog([{ model: 'm', base_model: 'm', metadata: null, channels: [channel({ cache_read_price_micros: null })] }])[0].channels[0].cacheReadPriceMicros, null)
  assert.equal(models[0].channels[0].cacheWritePriceMicros, 200_000)
  assert.equal(mapCatalog([{ model: 'm', base_model: 'm', metadata: null, channels: [channel({ cache_write_price_micros: null })] }])[0].channels[0].cacheWritePriceMicros, null)
  assert.equal(models[0].metadata.cacheReadPriceNanos, 100)
  assert.equal(models[0].metadata.cacheWritePriceNanos, null)
  assert.equal(mapCatalog([{ model: 'm', base_model: 'm', metadata: meta({ cache_read_price_nanos: null, cache_write_price_nanos: 250 }), channels: [] }])[0].metadata.cacheWritePriceNanos, 250)
  assert.equal(models[2].metadata, null)
})

test('mapCatalog normalizes owning-route strategies for plaza chips', () => {
  const models = mapCatalog([catalog[0]])
  // Fixture routes omit strategy (legacy wire shape) → default strategy.
  assert.deepEqual(models[0].channels[0].routes, [{ slug: 'smart-x', name: 'Smart X', strategy: 'conversation-sticky' }])
  const weighted = mapCatalog([{ model: 'gpt-x', base_model: 'gpt-x', metadata: null, channels: [channel({ routes: [{ slug: 'smart-x', name: 'Smart X', strategy: 'weighted' }] })] }])
  assert.equal(weighted[0].channels[0].routes[0].strategy, 'weighted')
})

test('groupFamilies collapses variants of one base model', () => {
  const families = groupFamilies(mapCatalog(catalog))
  assert.equal(families.length, 2)
  const gpt = families.find((f) => f.base === 'gpt-x')
  assert.equal(gpt.variants.length, 2)
  assert.equal(gpt.variants[0].model, 'gpt-x')
  assert.equal(gpt.displayName, 'GPT-X')
  assert.equal(gpt.channels.length, 3)
  const embed = families.find((f) => f.base === 'text-embedding-3-small')
  assert.equal(embed.metadata, null)
  assert.equal(embed.displayName, 'text-embedding-3-small')
})

test('a source quote keeps zero, missing and configured channel prices distinct', () => {
  const raw = meta({ input_price_nanos: 0, output_price_nanos: null, cache_write_price_nanos: 1_125 })
  const source = mapMetadata(raw)
  assert.equal(formatReferencePrice(source.inputPriceNanos), '$0')
  assert.equal(formatReferencePrice(source.outputPriceNanos), '—')
  assert.equal(formatReferencePrice(source.cacheWritePriceNanos), '$1.125')
  assert.equal(formatPrice(1_125_000), '$1.125')
  assert.equal(formatPrice(1), '$0.000001')
  assert.equal(formatReferencePrice(150_125), '$150.125')
})

test('SQL sync timestamps use UTC and already zoned timestamps retain their offset', () => {
  assert.equal(catalogTimestamp('2026-12-13 14:25:36'), '2026-12-13T14:25:36Z')
  assert.equal(catalogTimestamp('2026-12-13T22:25:36+08:00'), '2026-12-13T22:25:36+08:00')
})

test('source prices prefill one original model channel in the channel editor units', () => {
  const models = mapCatalog(catalog)
  const target = models[1].channels[0]
  const quote = mapMetadata(meta({
    input_price_nanos: 1_125,
    output_price_nanos: 5_000,
    cache_read_price_nanos: 125,
    cache_write_price_nanos: null,
  }))

  assert.equal(canUseQuote(quote), true)
  const draft = channelPriceDraft(target, quote)
  assert.deepEqual(draft, {
    input: '1.125', output: '5', cacheRead: '0.125', cacheWrite: '0.2',
  })
  assert.deepEqual(channelPriceInput(target.providerId, target.model, draft), {
    provider_id: 1,
    model: 'gpt-x-2024-08-06',
    input_price_micros: 1_125_000,
    output_price_micros: 5_000_000,
    cache_read_price_micros: 125_000,
    cache_write_price_micros: 200_000,
  })
})

test('missing source fields keep the target price and explicit zero prices remain visible', () => {
  const target = mapCatalog(catalog)[0].channels[0]
  const partial = mapMetadata(meta({
    input_price_nanos: null,
    output_price_nanos: 12_000,
    cache_read_price_nanos: null,
    cache_write_price_nanos: 1_200,
  }))
  const free = mapMetadata(meta({ input_price_nanos: 0 }))
  const zeroCache = mapMetadata(meta({
    input_price_nanos: 9_000,
    output_price_nanos: 10_000,
    cache_read_price_nanos: 0,
  }))

  assert.deepEqual(channelPriceDraft(target, partial), {
    input: '1', output: '12', cacheRead: '0.1', cacheWrite: '1.2',
  })
  assert.equal(canUseQuote(free), true)
  assert.deepEqual(channelPriceDraft(target, free), {
    input: '0', output: '2', cacheRead: '0.1', cacheWrite: '0.2',
  })
  assert.equal(channelPriceInput(target.providerId, 'free-model', channelPriceDraft(target, free)), null)
  assert.equal(channelPriceInput(target.providerId, 'free-model', {
    ...channelPriceDraft(target, free), input: '1',
  }).output_price_micros, 2_000_000)
  assert.deepEqual(channelPriceDraft(target), {
    input: '1', output: '2', cacheRead: '0.1', cacheWrite: '0.2',
  })
  assert.deepEqual(channelPriceDraft(target, zeroCache), {
    input: '9', output: '10', cacheRead: '0.1', cacheWrite: '0.2',
  })
})

test('a single input quote can be reviewed and needs an output price to become billable', () => {
  const channel = mapCatalog(catalog)[2].channels[0]
  const unpriced = mapMetadata(meta({
    input_price_nanos: null, output_price_nanos: null, cache_read_price_nanos: null,
  }))
  assert.equal(canUseQuote(unpriced), false)
  assert.equal(canUseQuote({ ...unpriced, cacheWritePriceNanos: 0 }), false)
  const quote = { ...unpriced, inputPriceNanos: 25, cacheWritePriceNanos: 0 }
  assert.equal(canUseQuote(quote), true)
  const draft = channelPriceDraft(channel, quote)
  assert.deepEqual(draft, { input: '0.025', output: '', cacheRead: '0.1', cacheWrite: '0.2' })
  assert.equal(channelPriceInput(channel.providerId, catalog[2].model, draft), null)
  assert.equal(channelPriceInput(channel.providerId, catalog[2].model, { ...draft, output: '1' }).cache_write_price_micros, 200_000)
})

test('an input-only quote keeps an existing output price on the selected channel', () => {
  const target = mapCatalog(catalog)[0].channels[0]
  const quote = mapMetadata(meta({
    input_price_nanos: 1_125, output_price_nanos: null, cache_read_price_nanos: null,
  }))
  assert.equal(canUseQuote(quote), true)
  const draft = channelPriceDraft(target, quote)
  assert.deepEqual(draft, { input: '1.125', output: '2', cacheRead: '0.1', cacheWrite: '0.2' })
  assert.equal(channelPriceInput(target.providerId, target.model, draft).output_price_micros, 2_000_000)
})

test('price save validation accepts zero cache prices and rejects invalid values', () => {
  const valid = { input: '1.25', output: '2', cacheRead: '', cacheWrite: '0' }
  assert.equal(channelPriceInput(4, 'dmxapi-gpt-x-cc', valid).model, 'dmxapi-gpt-x-cc')
  assert.equal(channelPriceInput(4, 'gpt-x', { ...valid, input: '' }), null)
  assert.equal(channelPriceInput(4, 'gpt-x', { ...valid, output: '-1' }), null)
  assert.equal(channelPriceInput(4, 'gpt-x', { ...valid, cacheRead: '-0.1' }), null)
  assert.equal(channelPriceInput(4, 'gpt-x', { ...valid, cacheWrite: '0.0000001' }), null)
  assert.equal(channelPriceInput(4, 'gpt-x', { ...valid, output: 'Infinity' }), null)
})

test('reference selection follows the visible variant and prefers the exact family ID over earlier aliases', () => {
  const alias = {
    model: 'dmxapi-gpt-x-cc', base_model: 'dmxapi-gpt-x-cc',
    metadata: meta({ source_id: 'vendor/alias', input_price_nanos: 7_000 }),
    channels: [channel({ provider_id: 3, provider: 'gamma' })],
  }
  const families = groupFamilies(mapCatalog([alias, ...catalog.slice(0, 2)]))
  assert.equal(families.length, 1)
  assert.equal(families[0].metadata.inputPriceNanos, 1_000)
  assert.equal(referenceVariant('gpt-x', families[0].variants).model, 'gpt-x')
  const [filtered] = filterFamilies(families, [], {
    query: '', kind: 'all', groupId: 'all', providerId: '3', availableOnly: true, routableOnly: false,
  })
  assert.equal(filtered.metadata.inputPriceNanos, 7_000)
  assert.equal(referenceVariant(filtered.base, filtered.variants).model, alias.model)
})

test('groupFamilies keeps dated snapshots under one trunk and strips date from the title', () => {
  const families = groupFamilies(mapCatalog([
    {
      model: 'deepseek-v4.1-flash',
      base_model: 'deepseek-v4.1-flash',
      metadata: meta({ source_id: 'deepseek/base', display_name: 'DeepSeek V4.1 Flash 1017', base_model: 'deepseek-v4.1-flash' }),
      channels: [channel()],
    },
    {
      model: 'deepseek-v4.1-flash-1017',
      base_model: 'deepseek-v4.1-flash',
      metadata: meta({ source_id: 'deepseek/1017', display_name: 'DeepSeek V4.1 Flash 1017', base_model: 'deepseek-v4.1-flash' }),
      channels: [channel({ provider_id: 2, provider: 'beta' })],
    },
    {
      model: 'deepseek-v4.1-flash-261017',
      base_model: 'deepseek-v4.1-flash',
      metadata: meta({ source_id: 'deepseek/261017', display_name: 'DeepSeek V4.1 Flash 261017', base_model: 'deepseek-v4.1-flash' }),
      channels: [channel({ provider_id: 3, provider: 'gamma' })],
    },
    {
      model: 'deepseek-v4-flash-0731',
      base_model: 'deepseek-v4-flash',
      metadata: meta({ source_id: 'deepseek/v4-flash', display_name: 'DeepSeek V4 Flash 0731', base_model: 'deepseek-v4-flash' }),
      channels: [channel({ provider_id: 4, provider: 'delta' })],
    },
  ]))

  assert.equal(families.length, 2)
  const v41 = families.find((family) => family.base === 'deepseek-v4.1-flash')
  assert.equal(v41.displayName, 'DeepSeek V4.1 Flash')
  assert.deepEqual(v41.variants.map((model) => model.model), [
    'deepseek-v4.1-flash',
    'deepseek-v4.1-flash-1017',
    'deepseek-v4.1-flash-261017',
  ])
  assert.equal(v41.channels.length, 3)

  const attachedDateFamilies = groupFamilies(mapCatalog([
    {
      model: 'deepseekv4.1flash0721', base_model: 'deepseekv4.1flash0721',
      metadata: meta({ display_name: 'DeepSeek V4.1 Flash 0721' }), channels: [channel()],
    },
    {
      model: 'deepseekv4.1flash1214', base_model: 'deepseekv4.1flash1214',
      metadata: meta({ display_name: 'DeepSeek V4.1 Flash 1214' }), channels: [channel({ provider_id: 2 })],
    },
  ]))
  assert.equal(attachedDateFamilies.length, 1)
  assert.equal(attachedDateFamilies[0].displayName, 'DeepSeek V4.1 Flash')
  assert.deepEqual(attachedDateFamilies[0].variants.map((model) => model.model), [
    'deepseekv4.1flash0721', 'deepseekv4.1flash1214',
  ])

  // Letter-only stems (`xxx1231`) and digit-ending stems (`gpt40431`) are
  // product/version numbers: their trailing digits must never be stripped
  // as an attached date.
  const digitStems = groupFamilies(mapCatalog([
    {
      model: 'xxx1231', base_model: 'xxx1231',
      metadata: meta({ display_name: 'XXX1231' }), channels: [channel()],
    },
    {
      model: 'gpt40431', base_model: 'gpt40431',
      metadata: meta({ display_name: 'GPT40431' }), channels: [channel({ provider_id: 2 })],
    },
  ]))
  assert.equal(digitStems.length, 2)
  assert.deepEqual(digitStems.map((family) => family.base).sort(), ['gpt40431', 'xxx1231'])
  assert.deepEqual(digitStems.map((family) => family.displayName).sort(), ['GPT40431', 'XXX1231'])

  const v4 = families.find((family) => family.base === 'deepseek-v4-flash')
  assert.equal(v4.displayName, 'DeepSeek V4 Flash')
  assert.deepEqual(v4.variants.map((model) => model.model), ['deepseek-v4-flash-0731'])
})

test('explicit canonical names keep their own families and unmapped dated variants still merge', () => {
  const families = groupFamilies(mapCatalog([
    {
      model: 'vendor-special-1017', base_model: 'vendor-special-1017',
      metadata: meta({ display_name: 'Vendor Special 1017', base_model: 'vendor-special-1017' }), channels: [channel()],
    },
    {
      model: 'other-special-1214', base_model: 'other-special-1214',
      metadata: meta({ display_name: 'Other Special 1214', base_model: 'other-special-1214' }), channels: [channel({ provider_id: 2 })],
    },
  ]), { explicitMappings: [
    { variant: 'vendor-special-1017', canonical: 'vendor-special-alpha' },
    { variant: 'other-special-1214', canonical: 'other-special-beta' },
  ] })

  assert.equal(families.length, 2)
  assert.deepEqual(families.map((family) => family.base), ['other-special-beta', 'vendor-special-alpha'])

  // One explicit mapping must not disable date merging for the whole catalog:
  // an unmapped dated snapshot still joins its undated trunk as a variant.
  const mixed = groupFamilies(mapCatalog([
    {
      model: 'deepseek-v4.1-flash', base_model: 'deepseek-v4.1-flash',
      metadata: meta({ display_name: 'DeepSeek V4.1 Flash' }), channels: [channel()],
    },
    {
      model: 'deepseek-v4.1-flash-1017', base_model: 'deepseek-v4.1-flash-1017',
      metadata: meta({ display_name: 'DeepSeek V4.1 Flash 1017' }), channels: [channel({ provider_id: 2 })],
    },
  ]), { explicitMappings: [{ variant: 'vendor-special-1017', canonical: 'vendor-special-alpha' }] })

  assert.equal(mixed.length, 1)
  assert.equal(mixed[0].base, 'deepseek-v4.1-flash')
  assert.equal(mixed[0].displayName, 'DeepSeek V4.1 Flash')
  assert.deepEqual(mixed[0].variants.map((model) => model.model), [
    'deepseek-v4.1-flash', 'deepseek-v4.1-flash-1017',
  ])
})

test('copies an existing dated variant when no undated model exists', () => {
  const [family] = groupFamilies(mapCatalog([{
    model: 'deepseek-v4.1-flash-1017', base_model: 'deepseek-v4.1-flash',
    metadata: meta({ display_name: 'DeepSeek V4.1 Flash 1017', base_model: 'deepseek-v4.1-flash' }),
    channels: [channel()],
  }]))

  assert.equal(family.base, 'deepseek-v4.1-flash')
  assert.equal(referenceVariant(family.base, family.variants).model, 'deepseek-v4.1-flash-1017')
})

test('globMatch mirrors the gateway wildcard semantics', () => {
  assert.equal(globMatch('*', 'anything'), true)
  assert.equal(globMatch('gpt-*', 'gpt-4o'), true)
  assert.equal(globMatch('gpt-*', 'claude-3'), false)
  assert.equal(globMatch('*-free', 'model-free'), true)
  assert.equal(globMatch('a*b*c', 'axxbyyc'), true)
  assert.equal(globMatch('a*b*c', 'axxbyy'), false)
  assert.equal(globMatch('exact', 'exact'), true)
  assert.equal(globMatch('exact', 'exactly'), false)
  assert.equal(globMatch('', ''), true)
  assert.equal(globMatch('', 'x'), false)
})

test('routeForModel prefers slug, then exact candidate, then pattern, then default', () => {
  const routes = [
    route({ slug: 'other', patterns: ['gpt-*'], candidates: [] }),
    route({ slug: 'default', isDefault: true, patterns: [], candidates: [] }),
    route(),
  ]
  assert.equal(routeForModel(routes, 'smart-x').slug, 'smart-x')
  assert.equal(routeForModel(routes, 'gpt-x').slug, 'smart-x')
  assert.equal(routeForModel(routes, 'gpt-z').slug, 'other')
  assert.equal(routeForModel(routes, 'zzz').slug, 'default')
  assert.equal(routeForModel([route({ active: false })], 'gpt-x'), null)
})

test('modelRoutable is false without any enabled matching route', () => {
  const models = mapCatalog(catalog)
  assert.equal(modelRoutable([route()], models[0]), true)
  assert.equal(modelRoutable([], models[0]), false)
})

test('modelKind classifies by naming convention', () => {
  assert.equal(modelKind('gpt-4o'), 'chat')
  assert.equal(modelKind('claude-3-5-sonnet'), 'chat')
  assert.equal(modelKind('bge-reranker-v2'), 'rerank')
  assert.equal(modelKind('text-embedding-3-small'), 'embedding')
  assert.equal(modelKind('omni-moderation-latest'), 'moderation')
  assert.equal(modelKind('suno_music'), 'music')
  assert.equal(modelKind('dall-e-3'), 'image')
  assert.equal(modelKind('gpt-image-1'), 'image')
  assert.equal(modelKind('whisper-1'), 'audio')
  assert.equal(modelKind('sora-2'), 'video')
  assert.equal(modelKind('kimi-k3'), 'chat')
})

test('filterFamilies combines query, kind, group, provider, routable and availability', () => {
  const families = groupFamilies(mapCatalog(catalog))
  const routes = [route()]
  const base = { query: '', kind: 'all', groupId: 'all', providerId: 'all', routableOnly: false, availableOnly: false }
  assert.equal(filterFamilies(families, routes, base).length, 2)
  assert.equal(filterFamilies(families, routes, { ...base, query: 'EMBED' })[0].base, 'text-embedding-3-small')
  assert.equal(filterFamilies(families, routes, { ...base, query: 'beta' })[0].base, 'gpt-x')
  assert.equal(filterFamilies(families, routes, { ...base, kind: 'chat' }).length, 1)
  assert.equal(filterFamilies(families, routes, { ...base, groupId: 'free' })[0].base, 'gpt-x')
  assert.equal(filterFamilies(families, routes, { ...base, providerId: '2' })[0].base, 'gpt-x')
  assert.equal(filterFamilies(families, routes, { ...base, routableOnly: true }).length, 1)
  assert.equal(filterFamilies(families, routes, { ...base, providerId: '2', availableOnly: true }).length, 0)
  assert.equal(filterFamilies(families, routes, { ...base, availableOnly: true }).length, 2)
  // query matches the family display name even when no variant id contains it
  assert.equal(filterFamilies(families, routes, { ...base, query: 'GPT-X' })[0].base, 'gpt-x')
})

test('provider and group filters return only matching variant channels', () => {
  const families = groupFamilies(mapCatalog(catalog))
  const base = { query: '', kind: 'all', groupId: 'all', providerId: 'all', routableOnly: false, availableOnly: false }
  const [byProvider] = filterFamilies(families, [], { ...base, providerId: '2' })
  assert.deepEqual(byProvider.channels.map((item) => item.providerId), [2])
  assert.deepEqual(byProvider.variants.map((variant) => variant.channels.map((item) => item.providerId)), [[2]])
  const [byGroup] = filterFamilies(families, [], { ...base, groupId: 'free' })
  assert.deepEqual(byGroup.channels.map((item) => item.groupId), ['free'])
  assert.deepEqual(byGroup.variants.map((variant) => variant.channels.map((item) => item.groupId)), [['free']])
})

test('a price refresh matches both the provider and the original model in a normalized family', () => {
  const [base, dated] = mapCatalog(catalog)
  const [original, otherProvider] = base.channels
  const sibling = dated.channels[0]
  const refreshed = { ...original, inputPriceMicros: 9_000_000 }
  const channels = [sibling, otherProvider, refreshed]
  assert.deepEqual(readChannelPriceTarget(channels, original), refreshed)
  assert.deepEqual(readChannelPriceTarget(channels, otherProvider), otherProvider)
  assert.deepEqual(readChannelPriceTarget(channels, sibling), sibling)
})

test('a removed price target cannot be replaced by a sibling variant or a different provider', () => {
  const [base, dated] = mapCatalog(catalog)
  const [original, otherProvider] = base.channels
  assert.equal(readChannelPriceTarget([dated.channels[0], otherProvider], original), null)
  assert.equal(readChannelPriceTarget([], original), null)
  assert.equal(readChannelPriceTarget(base.channels, null), null)
})

test('channel price ranges skip unset prices and report min-to-max', () => {
  const channels = mapCatalog(catalog)[0].channels
  assert.equal(channelPriceRange(channels, 'inputPriceMicros'), '$1.00')
  assert.equal(channelPriceRange(channels, 'cacheReadPriceMicros'), '$0.1')
  assert.equal(channelPriceRange([], 'outputPriceMicros'), '—')
  assert.equal(channelPriceRange([
    { ...channels[0], inputPriceMicros: 1_000_000 },
    { ...channels[0], inputPriceMicros: 2_500_000 },
  ], 'inputPriceMicros'), '$1.00–$2.50')
})

test('large model catalogs render in bounded pages without losing records', () => {
  const families = Array.from({ length: 300 }, (_, index) => ({ base: `model-${index}` }))
  const first = paginateFamilies(families, 1, 48)
  assert.equal(first.total, 300)
  assert.equal(first.pages, 7)
  assert.equal(first.page, 1)
  assert.equal(first.items.length, 48)
  assert.equal(first.items[0].base, 'model-0')
  assert.equal(paginateFamilies(families, 7, 48).items.at(-1).base, 'model-299')
  assert.equal(paginateFamilies(families, 99, 48).page, 7)
  assert.equal(paginateFamilies(families, -2, 48).page, 1)
  assert.equal(paginateFamilies([], 3, 48).pages, 1)
  assert.equal(paginateFamilies([], 3, 48).items.length, 0)
})

test('formatPrice renders per-million USD prices', () => {
  assert.equal(formatPrice(null), '—')
  assert.equal(formatPrice(1_000_000), '$1.00')
  assert.equal(formatPrice(2_500_000), '$2.50')
  assert.equal(formatPrice(20_000), '$0.02')
  assert.equal(formatPrice(150_000_000), '$150')
  assert.equal(formatPrice(2_000), '$0.002')
})

test('formatReferencePrice renders nanos per token as per-million USD', () => {
  assert.equal(formatReferencePrice(null), '—')
  assert.equal(formatReferencePrice(1_000), '$1.00')
  assert.equal(formatReferencePrice(2_500), '$2.50')
  assert.equal(formatReferencePrice(20), '$0.02')
  assert.equal(formatReferencePrice(150_000), '$150')
  assert.equal(formatReferencePrice(2), '$0.002')
})

test('formatContext renders token windows compactly', () => {
  assert.equal(formatContext(0), '—')
  assert.equal(formatContext(8192), '8K')
  assert.equal(formatContext(128000), '128K')
  assert.equal(formatContext(1_000_000), '1M')
  assert.equal(formatContext(2_500_000), '2.5M')
})

test('explicit variant mapping uses the raw name rather than metadata base matching', () => {
  const models = mapCatalog([
    { ...catalog[0], model: 'gpt-x-preview', base_model: 'gpt-x' },
    { ...catalog[0], model: 'gpt-x', base_model: 'gpt-x' },
  ])
  const families = groupFamilies(models, { explicitMappings: [{ variant: 'gpt-x-preview', canonical: 'gpt-x-beta' }] })
  assert.deepEqual(families.map((family) => ({ base: family.base, variants: family.variants.map((variant) => variant.model) })), [
    { base: 'gpt-x', variants: ['gpt-x'] },
    { base: 'gpt-x-beta', variants: ['gpt-x-preview'] },
  ])
})
