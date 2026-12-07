/**
 * Tests for the pure half of the Overview "Live routing" panel: a port of
 * Oh-My-CPA's routingLayout.ts, usageRouting.ts and routingPackets.ts.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import assert from 'node:assert/strict'
import test from 'node:test'

import {
  FAILED_TARGET_ID,
  MAX_REPLAYED_ROUTES,
  buildRoutingTopology,
  clientNodeId,
  computeRoutingLayout,
  cubicLengthOf,
  edgeIdOf,
  finishedAt,
  freshPacketRoutes,
  holdFor,
  laneBetween,
  liveRoutingRecords,
  isRoutingFailure,
  nextRoutingExpiryDelayMs,
  orderColumns,
  packetSteps,
  planeInsetFor,
  reconcilePresence,
  routingMetrics,
  routingPulseOf,
  spreadColumn,
  targetNodeId,
} from './overview-routing.ts'
import { routingRecordsOf } from './overview-routing.ts'

const T0 = Date.parse('2026-12-05T10:00:00Z')
const iso = (offset) => new Date(T0 + offset).toISOString()

function record(overrides = {}) {
  const base = {
    id: 'r1',
    createdAt: iso(0),
    model: 'claude-sonnet',
    requestedModel: '',
    provider: 'Anthropic',
    route: 'default',
    status: 'success',
    latencyMs: 1000,
    key: 'laptop',
    client: '',
    userAgent: '',
    attempts: [],
    ...overrides,
  }
  // Without an explicit chain, the record's own provider is its single hop.
  if (overrides.attempts === undefined && base.provider) {
    base.attempts = [{
      provider: base.provider,
      providerId: 1,
      providerKeyId: null,
      status: base.status === 'success' ? 'success' : 'failed',
      latencyMs: base.latencyMs,
    }]
  }
  return base
}

test('a row belongs to the minute it finished in', () => {
  assert.equal(finishedAt({ createdAt: iso(0), latencyMs: 1500 }), T0 + 1500)
  assert.equal(finishedAt({ createdAt: iso(0), latencyMs: -20 }), T0)
  assert.ok(Number.isNaN(finishedAt({ createdAt: 'not a date', latencyMs: 1 })))
})

test('the rolling minute includes a row ending exactly on the boundary', () => {
  const now = T0 + 30_000
  const rows = [
    record({ id: 'end', createdAt: iso(-61_000), latencyMs: 31_000 }),
    record({ id: 'inside', createdAt: iso(0), latencyMs: 0 }),
    record({ id: 'old', createdAt: iso(-61_000), latencyMs: 30_999 }),
    record({ id: 'broken', createdAt: 'nope', latencyMs: 0 }),
  ]
  assert.deepEqual(
    liveRoutingRecords(rows, now).map((entry) => entry.id),
    ['end', 'inside'],
  )
})

test('the clock waits for the earliest expiry, coalesced and never under a quarter second', () => {
  const now = T0 + 50_000
  const rows = [record({ id: 'a', createdAt: iso(0), latencyMs: 0 })]
  assert.equal(nextRoutingExpiryDelayMs(rows, now), 10_025)
  assert.equal(nextRoutingExpiryDelayMs(rows, T0 + 60_000 - 1), 250)
  assert.equal(nextRoutingExpiryDelayMs(rows, T0 + 60_001), null)
  assert.equal(nextRoutingExpiryDelayMs([], now), null)
})

test('builds a client, a model and a provider with their lanes', () => {
  const topology = buildRoutingTopology([
    record({ requestedModel: 'gpt-5', model: 'gpt-5-2025', provider: 'OpenAI', route: 'fast' }),
  ])
  assert.equal(topology.requests, 1)
  assert.equal(topology.clients[0].name, 'laptop')
  assert.equal(topology.clients[0].count, 1)
  assert.equal(topology.models[0].name, 'gpt-5')
  assert.equal(topology.models[0].meta, 'fast')
  assert.equal(topology.targets[0].name, 'OpenAI')
  assert.equal(topology.targets[0].isFailedTarget, undefined)
  assert.deepEqual(
    topology.edges.map((edge) => [edge.from, edge.to, edge.count]),
    [
      [clientNodeId({ client: '', key: 'laptop' }), 'model:gpt-5', 1],
      ['model:gpt-5', 'provider:OpenAI', 1],
    ],
  )
  assert.deepEqual(topology.hidden, { client: 0, model: 0, target: 0 })
})

test('rows without a key or agent are one anonymous client', () => {
  const topology = buildRoutingTopology([
    record({ id: 'a', key: '' }),
    record({ id: 'b', key: '   ' }),
  ])
  assert.equal(topology.clients.length, 1)
  assert.equal(topology.clients[0].name, '—')
  assert.equal(topology.clients[0].count, 2)
  assert.equal(clientNodeId({ client: '', key: '  edge ' }), 'client:edge')
})

test('the client column groups by agent family across keys, OMCP parity', () => {
  const topology = buildRoutingTopology([
    record({ id: 'a', key: 'laptop', client: 'Claude Code', userAgent: 'claude-cli/2.1.0 (external, cli)' }),
    record({ id: 'b', key: 'server', client: 'Claude Code', userAgent: 'claude-cli/2.1.0 (external, cli)' }),
    record({ id: 'c', key: 'laptop', client: 'Codex', userAgent: 'codex_cli_rs/0.98' }),
    record({ id: 'd', key: 'ci', client: '', userAgent: '' }),
  ])
  // Columns are link-ordered, not volume-ordered; compare as a set.
  assert.deepEqual(
    topology.clients.map((node) => [node.name, node.count]).sort(),
    [['Claude Code', 2], ['Codex', 1], ['ci', 1]].sort(),
  )
  // The raw User-Agent rides on meta for the card tooltip.
  assert.equal(topology.clients.find((node) => node.name === 'Claude Code')?.meta, 'claude-cli/2.1.0 (external, cli)')
  assert.equal(clientNodeId({ client: 'Claude Code', key: 'laptop' }), 'client:Claude Code')
  // The replay docks on the agent node, not the key.
  const routes = freshPacketRoutes(
    [record({ id: 'x', key: 'laptop', client: 'Claude Code', userAgent: 'claude-cli/2.1.0' })],
    new Set(),
    T0,
  )
  assert.equal(routes[0].clientId, 'client:Claude Code')
})

test('a model is named by what the caller asked for, else the model that answered', () => {
  assert.equal(buildRoutingTopology([record({ requestedModel: 'alias', model: 'served' })]).models[0].name, 'alias')
  assert.equal(buildRoutingTopology([record({ requestedModel: '', model: 'served' })]).models[0].name, 'served')
  assert.equal(buildRoutingTopology([record({ requestedModel: '', model: '' })]).models[0].name, '—')
})

test('failures without a provider fold into one failed target', () => {
  const topology = buildRoutingTopology([
    record({ id: 'a', provider: '', status: 'failed' }),
    record({ id: 'b', provider: '', status: 'cancelled' }),
    record({ id: 'c', provider: 'OpenAI' }),
  ])
  assert.equal(topology.targets.length, 2)
  const failed = topology.targets.find((node) => node.id === FAILED_TARGET_ID)
  assert.ok(failed)
  assert.equal(failed.isFailedTarget, true)
  assert.equal(failed.count, 2)
  assert.equal(failed.failures, 2)
  const model = topology.models[0]
  assert.equal(model.failures, 2)
  assert.equal(model.count, 3)
  assert.deepEqual(
    topology.edges
      .filter((edge) => edge.to === FAILED_TARGET_ID)
      .map((edge) => [edge.count, edge.failures]),
    [[2, 2]],
  )
})

test('all known unsuccessful terminal statuses reach the failed target without attempts', () => {
  for (const status of ['failed', 'cancelled', 'no_route', 'denied', 'quota_denied', 'invalid']) {
    assert.equal(isRoutingFailure(status), true, status)
    const topology = buildRoutingTopology([record({ provider: '', status })])
    assert.equal(topology.clients[0].failures, 1, status)
    assert.equal(topology.models[0].failures, 1, status)
    assert.deepEqual(topology.targets.map((node) => [node.id, node.count, node.failures]), [[FAILED_TARGET_ID, 1, 1]], status)
    assert.deepEqual(topology.edges.map((edge) => edge.failures), [1, 1], status)
  }
  for (const status of ['success', 'pending', 'routing', 'unknown']) {
    assert.equal(isRoutingFailure(status), false, status)
    assert.equal(targetNodeId({ provider: '', status }), undefined, status)
  }
})

test('a successful row without a provider draws no target', () => {
  const topology = buildRoutingTopology([record({ provider: '' })])
  assert.equal(topology.targets.length, 0)
  assert.equal(topology.edges.length, 1)
  assert.equal(targetNodeId({ provider: '', status: 'success' }), undefined)
  assert.equal(targetNodeId({ provider: 'P', status: 'failed' }), 'provider:P')
  assert.equal(targetNodeId({ provider: '', status: 'failed' }), FAILED_TARGET_ID)
})

test('the newest row names a node and supplies its route slug', () => {
  const topology = buildRoutingTopology([
    record({ id: 'old', createdAt: iso(0), route: 'old-route' }),
    record({ id: 'new', createdAt: iso(5_000), route: 'new-route' }),
  ])
  assert.equal(topology.models[0].meta, 'new-route')
})

test('only the four busiest nodes a column are drawn', () => {
  const rows = []
  for (let index = 0; index < 6; index++) {
    for (let copy = 0; copy <= index; copy++) {
      rows.push(record({ id: `k${index}-${copy}`, key: `key-${index}` }))
    }
  }
  const topology = buildRoutingTopology(rows)
  assert.equal(topology.clients.length, 4)
  assert.deepEqual(
    topology.clients.map((node) => node.count).sort((left, right) => right - left),
    [6, 5, 4, 3],
  )
  assert.equal(topology.hidden.client, 2)
  assert.equal(topology.hidden.model, 0)
  // Every lane end must still be on the map.
  const drawn = new Set(
    [...topology.clients, ...topology.models, ...topology.targets].map((node) => node.id),
  )
  assert.ok(topology.edges.every((edge) => drawn.has(edge.from) && drawn.has(edge.to)))
  assert.equal(topology.edges.length, 5)
})

test('columns are ordered by their links, not by volume', () => {
  const topology = buildRoutingTopology([
    record({ id: 'a', key: 'a', requestedModel: 'm2' }),
    record({ id: 'b', key: 'b', requestedModel: 'm1' }),
  ])
  assert.deepEqual(topology.models.map((node) => node.name), ['m2', 'm1'])
  assert.deepEqual(topology.clients.map((node) => node.name), ['a', 'b'])
})

test('orderColumns keeps name order when nothing links a column', () => {
  const node = (name) => ({ id: `n:${name}`, stage: 'model', name, meta: '', count: 1, failures: 0, lastAtMs: 0 })
  const ordered = orderColumns([[node('c'), node('a'), node('b')], [], []], [])
  assert.deepEqual(ordered[0].map((entry) => entry.name), ['a', 'b', 'c'])
})

test('the plane keeps one height and the cards give way to their lanes', () => {
  const wide = routingMetrics(1200)
  assert.equal(wide.isCompact, false)
  assert.equal(wide.cardHeight, 48)
  assert.equal(wide.tile, 40)
  assert.equal(wide.pitch, 60)
  assert.equal(wide.planeHeight, 320)
  assert.equal(wide.cardWidth, 248)
  assert.deepEqual(wide.columnX, { client: 28, model: 476, target: 924 })

  const phone = routingMetrics(400)
  assert.equal(phone.isCompact, true)
  assert.equal(phone.cardHeight, 40)
  assert.equal(phone.tile, 32)
  assert.equal(phone.pitch, 50)
  assert.equal(phone.planeHeight, 272)
  assert.equal(phone.cardWidth, 40)
  assert.deepEqual(phone.columnX, { client: 8, model: 180, target: 352 })

  const middle = routingMetrics(700)
  assert.equal(middle.cardWidth, 188)
  assert.deepEqual(middle.columnX, { client: 16, model: 256, target: 496 })

  assert.equal(planeInsetFor(400), 8)
  assert.equal(planeInsetFor(700), 16)
  assert.equal(planeInsetFor(1200), 28)
})

test('spreadColumn respects the gap and the bounds, and spreads evenly when it cannot fit', () => {
  assert.deepEqual(spreadColumn([], 10, 0, 100), [])
  assert.deepEqual(spreadColumn([0, 0, 0], 10, -100, 100), [-10, 0, 10])
  assert.deepEqual(spreadColumn([-50, 500], 10, 0, 100), [0, 100])
  assert.deepEqual(spreadColumn([0, 0, 0], 10, 0, 15), [0, 7.5, 15])
})

test('a single chain sweeps across the plane, no lane a straight rail', () => {
  const layout = computeRoutingLayout({
    width: 1200,
    columns: {
      client: ['client:a'],
      model: ['model:m'],
      target: ['provider:p'],
    },
    links: [
      ['client:a', 'model:m'],
      ['model:m', 'provider:p'],
    ],
  })
  assert.deepEqual(layout.get('client:a'), { x: 28, y: 115 })
  assert.deepEqual(layout.get('model:m'), { x: 476, y: 136 })
  assert.deepEqual(layout.get('provider:p'), { x: 924, y: 163 })
  for (const point of layout.values()) {
    assert.ok(point.y >= 0 && point.y + 48 <= 320)
  }
})

test('lanes run from a card edge to the next card edge', () => {
  const path = laneBetween({ x: 10, y: 0 }, { x: 100, y: 20 }, { cardWidth: 100, cardHeight: 48 })
  assert.equal(
    path,
    'M 110.0 24.0 C 105.0 24.0, 105.0 44.0, 100.0 44.0',
  )
})

test('lane length is measured from the cubic itself', () => {
  const straight = cubicLengthOf('M 0.0 0.0 C 10.0 0.0, 20.0 0.0, 30.0 0.0')
  assert.ok(Math.abs(straight - 30) < 1e-6)
  assert.ok(cubicLengthOf('M 0.0 0.0 C 0.0 10.0, 0.0 20.0, 0.0 30.0') > 29.9)
  assert.equal(cubicLengthOf('M 0 0 L 10 10'), undefined)
})

test('a hold is a breath between 120 and 480ms', () => {
  assert.equal(holdFor(0), 120)
  assert.equal(holdFor(4000), 200)
  assert.equal(holdFor(20_000), 480)
})

test('a successful trip goes out and comes back green', () => {
  const steps = packetSteps({
    key: 'r1',
    clientId: 'client:a',
    modelId: 'model:m',
    attempts: [{ targetId: 'provider:p', failed: false, latencyMs: 4000 }],
  })
  assert.deepEqual(
    steps.filter((step) => step.kind === 'hop').map((step) => [step.laneKey, step.backward, step.tone]),
    [
      [edgeIdOf('client:a', 'model:m'), false, 'request'],
      [edgeIdOf('model:m', 'provider:p'), false, 'request'],
      [edgeIdOf('model:m', 'provider:p'), true, 'success'],
      [edgeIdOf('client:a', 'model:m'), true, 'success'],
    ],
  )
  assert.deepEqual(
    steps.filter((step) => step.kind === 'dock' && step.tone !== 'request').map((step) => [step.nodeId, step.tone]),
    [['provider:p', 'success']],
  )
  assert.ok(steps.some((step) => step.kind === 'wait' && step.durationMs === 200))
})

test('a refused last attempt returns to the client in the danger tone', () => {
  const steps = packetSteps({
    key: 'r1',
    clientId: 'client:a',
    modelId: 'model:m',
    attempts: [{ targetId: 'provider:p', failed: true, latencyMs: 1000 }],
  })
  assert.deepEqual(
    steps.filter((step) => step.kind === 'hop').map((step) => step.tone),
    ['request', 'request', 'failure', 'failure'],
  )
  assert.ok(steps.some((step) => step.kind === 'dock' && step.tone === 'failure'))
})

test('a refusal moves on to the next provider before coming home', () => {
  const steps = packetSteps({
    key: 'r1',
    clientId: 'client:a',
    modelId: 'model:m',
    attempts: [
      { targetId: 'provider:p1', failed: true, latencyMs: 1000 },
      { targetId: 'provider:p2', failed: false, latencyMs: 2000 },
    ],
  })
  assert.deepEqual(
    steps.filter((step) => step.kind === 'hop').map((step) => [step.laneKey, step.tone]),
    [
      [edgeIdOf('client:a', 'model:m'), 'request'],
      [edgeIdOf('model:m', 'provider:p1'), 'request'],
      [edgeIdOf('model:m', 'provider:p1'), 'failure'],
      [edgeIdOf('model:m', 'provider:p2'), 'request'],
      [edgeIdOf('model:m', 'provider:p2'), 'success'],
      [edgeIdOf('client:a', 'model:m'), 'success'],
    ],
  )
})

test('a row with no provider still reaches its model', () => {
  const steps = packetSteps({
    key: 'r1',
    clientId: 'client:a',
    modelId: 'model:m',
    attempts: [],
  })
  assert.deepEqual(steps.map((step) => step.kind), ['dock', 'hop', 'dock'])
})

test('only rows that are new and finished since the panel was shown replay', () => {
  const rows = []
  for (let index = 0; index < 12; index++) {
    rows.push(record({ id: `r${index}`, createdAt: iso(index * 1000), latencyMs: 0 }))
  }
  const routes = freshPacketRoutes(rows, new Set(['r11']), T0 + 1500)
  assert.equal(routes.length, MAX_REPLAYED_ROUTES)
  assert.equal(routes[0].key, 'r3')
  assert.equal(routes.at(-1).key, 'r10')
  assert.deepEqual(routes[0].attempts, [
    { targetId: 'provider:Anthropic', failed: false, latencyMs: 0 },
  ])
})

test('presence enters, exits in place and comes back', () => {
  const initial = reconcilePresence([], ['a', 'b'], (value) => value)
  assert.deepEqual(initial.map((entry) => [entry.key, entry.phase]), [
    ['a', 'entering'],
    ['b', 'entering'],
  ])
  const leaving = reconcilePresence(initial, ['a', 'c'], (value) => value)
  assert.deepEqual(leaving.map((entry) => [entry.key, entry.phase]), [
    ['a', 'present'],
    ['b', 'exiting'],
    ['c', 'entering'],
  ])
  const gone = reconcilePresence(initial, ['a'], (value) => value)
  assert.deepEqual(gone.map((entry) => [entry.key, entry.phase]), [
    ['a', 'present'],
    ['b', 'exiting'],
  ])
  const back = reconcilePresence(gone, ['a', 'b'], (value) => value)
  assert.deepEqual(back.map((entry) => [entry.key, entry.phase]), [
    ['a', 'present'],
    ['b', 'present'],
  ])
})

test('the pulse divides total cached input by total input, never weighted by output tokens', () => {
  const groups = [
    { requests: 3, tokens: 100, input_tokens: 100, cached_tokens: 100, tps: 0, cache_rate: 1 },
    { requests: 2, tokens: 1000, input_tokens: 100, cached_tokens: 0, tps: 15, cache_rate: 0 },
  ]
  assert.deepEqual(routingPulseOf(groups), {
    requests: 5,
    tokens: 1100,
    tps: 15,
    cache: 0.5,
  })
  assert.deepEqual(routingPulseOf([{ requests: 1, tokens: 100, input_tokens: 0, cached_tokens: 0, tps: 2, cache_rate: 0 }]), {
    requests: 1,
    tokens: 100,
    tps: 2,
    cache: null,
  })
  assert.deepEqual(routingPulseOf([]), { requests: 0, tokens: 0, tps: 0, cache: null })
})

test('the wire adapter resolves provider names and keeps every hop of a failover', () => {
  const wire = [{
    request_id: 'req-1',
    created_at: iso(0),
    latency_ms: 4200,
    client_key_id: 3,
    key_name: 'production',
    route: 'gpt',
    model: 'gpt-5',
    status: 'success',
    user_agent: 'claude-cli/2.1.0 (external, cli)',
    attempts: [
      { provider_id: 1, provider_key_id: 9, status: 'retry', error: 'upstream HTTP 503', latency_ms: 640 },
      { provider_id: 2, provider_key_id: 11, status: 'success', error: null, latency_ms: 3560 },
    ],
  }]
  const names = new Map([[1, 'Flaky'], [2, 'Steady']])
  const [adapted] = routingRecordsOf(wire, (id) => names.get(id) ?? `#${id}`)
  assert.equal(adapted.id, 'req-1')
  assert.equal(adapted.key, 'production')
  assert.equal(adapted.provider, 'Steady')
  assert.equal(adapted.client, 'Claude Code')
  assert.equal(adapted.userAgent, 'claude-cli/2.1.0 (external, cli)')
  assert.equal(adapted.route, 'gpt')
  assert.deepEqual(adapted.attempts.map((attempt) => [attempt.provider, attempt.providerKeyId, attempt.status]), [
    ['Flaky', 9, 'retry'],
    ['Steady', 11, 'success'],
  ])
  // Both hops draw: the failed first provider stays on the map with its failure.
  const topology = buildRoutingTopology([adapted])
  assert.equal(topology.requests, 1)
  assert.equal(topology.attempts, 2)
  assert.deepEqual(topology.targets.map((node) => [node.name, node.count, node.failures]).sort(), [['Flaky', 1, 1], ['Steady', 1, 0]])
  // The replay walks the whole chain: refusal at Flaky, success at Steady.
  const [route] = freshPacketRoutes([adapted], new Set(), T0)
  assert.deepEqual(route.attempts, [
    { targetId: 'provider:Flaky', failed: true, latencyMs: 640 },
    { targetId: 'provider:Steady', failed: false, latencyMs: 3560 },
  ])
  // An unknown provider id keeps a readable placeholder rather than vanishing.
  const [unknown] = routingRecordsOf(wire, () => '')
  assert.equal(unknown.provider, '')
  // A row without a User-Agent keeps an empty family and falls back to its key.
  const [legacy] = routingRecordsOf([{ ...wire[0], user_agent: null }], () => '')
  assert.equal(legacy.client, '')
  assert.equal(legacy.userAgent, '')
  assert.equal(clientNodeId(legacy), 'client:production')
})
