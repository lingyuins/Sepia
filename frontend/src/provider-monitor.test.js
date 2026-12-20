import test from 'node:test'
import assert from 'node:assert/strict'
import { monitorCardLayout, monitorHistoryCells } from './provider-monitor.ts'

test('monitor history is right-aligned and keeps missing checks empty', () => {
  const checks = [
    { checkedAt: '2026-12-20T12:00:00Z', status: 'online' },
    { checkedAt: '2026-12-20T12:01:00Z', status: 'offline' },
  ]

  assert.deepEqual(monitorHistoryCells(checks, 4), [
    null,
    null,
    checks[0],
    checks[1],
  ])
})

test('small monitor sets use a bento layout with two featured cards', () => {
  assert.deepEqual(
    [0, 1, 2, 3].map((index) => monitorCardLayout(index, 4)),
    ['featured', 'featured', 'compact', 'compact'],
  )
  assert.equal(monitorCardLayout(0, 1), 'featured')
  assert.equal(monitorCardLayout(0, 7), 'featured')
  assert.equal(monitorCardLayout(2, 7), 'compact')
})
