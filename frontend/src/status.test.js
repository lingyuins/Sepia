import assert from 'node:assert/strict'
import test from 'node:test'

import { isKnownStatus, requestStatuses, statusMeta } from './status.ts'

test('maps every stored request status to its own tone', () => {
  assert.deepEqual(requestStatuses, [
    'success',
    'failed',
    'cancelled',
    'no_route',
    'denied',
    'quota_denied',
    'invalid',
    'pending',
    'routing',
  ])
  assert.equal(statusMeta('success').tone, 'positive')
  assert.equal(statusMeta('failed').tone, 'danger')
  assert.equal(statusMeta('cancelled').tone, 'neutral')
  assert.equal(statusMeta('no_route').tone, 'warning')
  assert.equal(statusMeta('denied').tone, 'danger')
  assert.equal(statusMeta('quota_denied').tone, 'warning')
  assert.equal(statusMeta('invalid').tone, 'danger')
  assert.equal(statusMeta('pending').tone, 'connection')
  assert.equal(statusMeta('routing').tone, 'connection')
})

test('a status the gateway never stores never renders as a success', () => {
  const meta = statusMeta('Failover')
  assert.equal(meta.tone, 'neutral')
  assert.equal(meta.icon, 'unknown')
  assert.equal(meta.labelKey, 'statusUnknown')
  assert.equal(isKnownStatus('Failover'), false)
  assert.equal(isKnownStatus('routing'), true)
})

test('every mapped status carries a label and a description key', () => {
  for (const status of requestStatuses) {
    const meta = statusMeta(status)
    assert.match(meta.labelKey, /^status[A-Z]/)
    assert.match(meta.descriptionKey, /^status[A-Z].*Description$/)
    assert.notEqual(meta.labelKey, 'statusUnknown')
  }
})
