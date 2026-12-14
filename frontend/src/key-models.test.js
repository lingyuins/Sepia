import assert from 'node:assert/strict'
import test from 'node:test'

import { ALL_ROUTES_GROUP_ID, allRouteModels, setVisibleMembers } from './key-models.ts'

const route = (id, slug, active, candidates) => ({ id, slug, active, candidates })
const candidate = (model, enabled = true) => ({ id: model, provider: 'p', model, enabled, weight: 1 })

test('built-in group id matches the gateway sentinel', () => {
  assert.equal(ALL_ROUTES_GROUP_ID, -1)
})

test('all-route members list enabled slugs first, then candidate models, deduplicated', () => {
  const members = allRouteModels([
    route(1, 'smart', true, [candidate('gpt-x'), candidate('gpt-y')]),
    route(2, 'gpt-x', true, [candidate('gpt-x'), candidate('claude-z')]),
    route(3, 'off', false, [candidate('hidden')]),
    route(4, 'drafts', true, [candidate('paused', false)]),
  ])
  assert.deepEqual(members, ['smart', 'gpt-x', 'gpt-y', 'claude-z', 'drafts'])
})

test('routes without candidates or slug fall back safely', () => {
  assert.deepEqual(allRouteModels([route(7, undefined, true, undefined)]), ['7'])
  assert.deepEqual(allRouteModels([]), [])
})

test('select all and clear only change matching group members, even on repeated clicks', () => {
  const matches = ['alpha', 'alpha-mini']
  const selected = setVisibleMembers(['beta', 'alpha'], matches, true)
  assert.deepEqual(selected, ['beta', 'alpha', 'alpha-mini'])
  assert.deepEqual(setVisibleMembers(selected, matches, true), selected)
  assert.deepEqual(setVisibleMembers(selected, matches, false), ['beta'])
})

test('no matches leave existing group members intact', () => {
  assert.deepEqual(setVisibleMembers(['beta'], [], true), ['beta'])
  assert.deepEqual(setVisibleMembers(['beta'], [], false), ['beta'])
})
