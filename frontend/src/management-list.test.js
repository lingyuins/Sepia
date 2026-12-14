import assert from 'node:assert/strict'
import test from 'node:test'

import { enabledFirst } from './management-list.ts'

test('moves enabled rows ahead while retaining order within each state', () => {
  const rows = [
    { name: 'paused one', enabled: false },
    { name: 'enabled one', enabled: true },
    { name: 'paused two', enabled: false },
    { name: 'enabled two', enabled: true },
  ]

  assert.deepEqual(
    enabledFirst(rows, (row) => row.enabled).map((row) => row.name),
    ['enabled one', 'enabled two', 'paused one', 'paused two'],
  )
  assert.deepEqual(rows.map((row) => row.name), ['paused one', 'enabled one', 'paused two', 'enabled two'])
})

test('allows callers to order records with a differently named active field', () => {
  const routes = [
    { name: 'paused', active: false },
    { name: 'active', active: true },
  ]

  assert.deepEqual(enabledFirst(routes, (route) => route.active).map((route) => route.name), [
    'active',
    'paused',
  ])
})
