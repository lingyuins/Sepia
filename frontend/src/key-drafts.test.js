import assert from 'node:assert/strict'
import test from 'node:test'

import { mapProvider, providerInput } from './api.ts'
import { detectedKeyScope, planProviderKeySave, updateProviderKeyValue } from './key-drafts.ts'

const remoteProvider = {
  id: 7,
  name: 'Upstream',
  protocol: 'openai',
  endpoint: 'http://a.test/v1',
  models: ['m', 'm2'],
  key_count: 2,
  enabled: true,
  group_id: 'official',
  keys: [{ id: 11, models: ['m'], endpoint_id: 21 }, { id: 12, models: null, endpoint_id: 21 }],
  endpoints: [{ id: 21, endpoint: 'http://a.test/v1', keys: [{ id: 11, models: ['m'] }, { id: 12, models: null }] }],
}
const endpointDrafts = [{ id: 100, storedId: 21, endpoint: 'http://a.test/v1' }]
const endpointDraftsWithSecond = [
  ...endpointDrafts,
  { id: 200, storedId: 22, endpoint: 'http://b.test/v1' },
]
const storedKey = {
  id: 1,
  value: '',
  configured: true,
  models: ['m'],
  error: null,
  check: null,
  probe: null,
  endpointId: 100,
  storedId: 11,
}
const addedKey = {
  id: 2,
  value: 'added',
  configured: false,
  models: ['m2'],
  error: null,
  check: null,
  probe: null,
  endpointId: 100,
  storedId: null,
}

test('a limited scope starts from the provider models the key itself can see', () => {
  // Provider order is kept and models only the upstream carries stay out.
  assert.deepEqual(
    detectedKeyScope(['m', 'm2', 'm3'], ['m3', 'upstream-only', 'm']),
    ['m', 'm3'],
  )
  // Nothing in common leaves an empty scope for the operator to fill.
  assert.deepEqual(detectedKeyScope(['m'], ['other']), [])
})

test('editing a stored key value preserves its model scope and clears feedback', () => {
  const withFeedback = {
    ...storedKey,
    error: 'boom',
    check: { ok: true, models: ['m'], latency_ms: 10, error: null },
    probe: { ok: true, model: 'm', latency_ms: 10, endpoint: '', error: null },
  }
  const typed = updateProviderKeyValue([withFeedback], 1, 'replacement')
  assert.equal(typed[0].value, 'replacement')
  assert.deepEqual(typed[0].models, ['m'])
  assert.equal(typed[0].error, null)
  assert.equal(typed[0].check, null)
  assert.equal(typed[0].probe, null)
  const cleared = updateProviderKeyValue(typed, 1, '')
  assert.equal(cleared[0].value, '')
  assert.deepEqual(cleared[0].models, ['m'])
  assert.equal(cleared[0].configured, true)
  assert.equal(cleared[0].storedId, 11)
})

test('a stored key value replacement travels by id only, keeping scope and never removal', () => {
  const provider = mapProvider(remoteProvider)
  const draft = updateProviderKeyValue([storedKey], 1, 'replacement')[0]
  const plan = planProviderKeySave([draft], endpointDrafts, 'single', [], true)
  assert.deepEqual(plan.removed, [])
  assert.deepEqual(plan.wireKeys, [
    { value: 'replacement', models: ['m'], storedId: 11, endpointId: 21 },
  ])
  const wire = providerInput(provider, plan.wireKeys, plan.removed)
  assert.deepEqual(wire.key_replacements, [{ key_id: 11, secret: 'replacement' }])
  assert.deepEqual(wire.key_updates, [])
  assert.deepEqual(wire.removed_key_ids, [])
  assert.equal(wire.secret, '')
  assert.deepEqual(wire.secrets, [])
  assert.deepEqual(wire.key_models, [])

  // An explicit scope edit alongside replacement uses key_updates for that row.
  const rescoped = { ...draft, models: ['m2'] }
  const rescopedWire = providerInput(
    provider,
    planProviderKeySave([rescoped], endpointDrafts, 'single', [], true).wireKeys,
    [],
  )
  assert.deepEqual(rescopedWire.key_replacements, [{ key_id: 11, secret: 'replacement' }])
  assert.deepEqual(rescopedWire.key_updates, [{ id: 11, models: ['m2'] }])
  assert.deepEqual(rescopedWire.secrets, [])
})

test('blank stored key keeps its row and scope while Add key sends only the new key', () => {
  const provider = mapProvider(remoteProvider)
  const blankPlan = planProviderKeySave([storedKey], endpointDrafts, 'single', [], true)
  assert.deepEqual(blankPlan.removed, [])
  assert.deepEqual(blankPlan.wireKeys, [
    { value: '', models: ['m'], storedId: 11, endpointId: 21 },
  ])
  const blankWire = providerInput(provider, blankPlan.wireKeys, blankPlan.removed)
  assert.equal('key_replacements' in blankWire, false)
  assert.deepEqual(blankWire.secrets, [])
  assert.deepEqual(blankWire.key_models, [])
  assert.deepEqual(blankWire.removed_key_ids, [])
  assert.deepEqual(blankWire.key_updates, [])

  const addPlan = planProviderKeySave([storedKey, addedKey], endpointDrafts, 'single', [], true)
  assert.deepEqual(addPlan.removed, [])
  assert.deepEqual(addPlan.wireKeys, [
    { value: '', models: ['m'], storedId: 11, endpointId: 21 },
    { value: 'added', models: ['m2'], storedId: null, endpointId: 21 },
  ])
  const addWire = providerInput(provider, addPlan.wireKeys, addPlan.removed)
  assert.equal('key_replacements' in addWire, false)
  assert.equal(addWire.secret, 'added')
  assert.deepEqual(addWire.secrets, ['added'])
  assert.deepEqual(addWire.key_models, [{ secret: 'added', models: ['m2'] }])
  assert.deepEqual(addWire.removed_key_ids, [])
})

test('replacement and Add key can be saved together without mixing their payloads', () => {
  const provider = mapProvider(remoteProvider)
  const replaced = { ...storedKey, value: 'replacement' }
  const plan = planProviderKeySave([replaced, addedKey], endpointDrafts, 'single', [], true)
  assert.deepEqual(plan.removed, [])
  const wire = providerInput(provider, plan.wireKeys, plan.removed)
  assert.deepEqual(wire.key_replacements, [{ key_id: 11, secret: 'replacement' }])
  assert.equal(wire.secret, 'added')
  assert.deepEqual(wire.secrets, ['added'])
  assert.deepEqual(wire.key_models, [{ secret: 'added', models: ['m2'] }])
  assert.deepEqual(wire.removed_key_ids, [])
})

test('dropping an endpoint in single mode removes its stored keys once', () => {
  const secondKey = { ...storedKey, id: 3, models: null, endpointId: 200, storedId: 12 }
  const plan = planProviderKeySave([storedKey, secondKey], endpointDraftsWithSecond, 'single', [], true)
  assert.deepEqual(plan.activeDrafts.map((entry) => entry.id), [100])
  assert.deepEqual(plan.submitKeys.map((key) => key.id), [1])
  assert.deepEqual(plan.removed, [12])
  const explicit = planProviderKeySave([storedKey, secondKey], endpointDraftsWithSecond, 'single', [12], true)
  assert.deepEqual(explicit.removed, [12])
})
