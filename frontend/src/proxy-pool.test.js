import assert from 'node:assert/strict'
import test from 'node:test'
import {
  emptyProxyEntryDraft,
  emptyProxyPoolDraft,
  mapProxyEntry,
  mapProxyHealth,
  mapProxyPool,
  proxyAddress,
  proxyCoolingDown,
  proxyEntryDraftFrom,
  proxyEntryInput,
  proxyPoolDraftFrom,
  proxyPoolInput,
  validateProxyEntryDraft,
  validateProxyPoolDraft,
} from './proxy-pool.ts'

test('pool draft validation mirrors the backend policy bounds', () => {
  assert.equal(validateProxyPoolDraft({ ...emptyProxyPoolDraft, name: 'edge' }), null)
  assert.equal(validateProxyPoolDraft(emptyProxyPoolDraft).key, 'proxyPoolNameRequired')
  assert.equal(validateProxyPoolDraft({ ...emptyProxyPoolDraft, name: '  ' }).key, 'proxyPoolNameRequired')
  for (const failThreshold of ['0', '101', '1.5', 'abc']) {
    assert.equal(validateProxyPoolDraft({ ...emptyProxyPoolDraft, name: 'edge', failThreshold }).key, 'proxyPoolThresholdInvalid')
  }
  for (const cooldownSeconds of ['0', '3601', '2.5', '']) {
    assert.equal(validateProxyPoolDraft({ ...emptyProxyPoolDraft, name: 'edge', cooldownSeconds }).key, 'proxyPoolCooldownInvalid')
  }
  assert.deepEqual(proxyPoolInput({ name: ' edge ', failThreshold: '5', cooldownSeconds: '120' }), { name: 'edge', fail_threshold: 5, cooldown_seconds: 120 })
})

test('entry draft validation rejects bad scheme, host and port', () => {
  const valid = { ...emptyProxyEntryDraft, host: '127.0.0.1', port: '8080' }
  assert.equal(validateProxyEntryDraft(valid), null)
  assert.equal(validateProxyEntryDraft({ ...valid, scheme: 'ftp' }).key, 'proxyEntrySchemeInvalid')
  for (const host of ['', '   ', 'bad host', 'a/b', 'u@h']) {
    assert.equal(validateProxyEntryDraft({ ...valid, host }).key, 'proxyEntryHostInvalid')
  }
  for (const port of ['0', '65536', '1.5', 'abc']) {
    assert.equal(validateProxyEntryDraft({ ...valid, port }).key, 'proxyEntryPortInvalid')
  }
})

test('entry input keeps the stored credential when the password field is blank', () => {
  const draft = { ...emptyProxyEntryDraft, scheme: 'socks5', host: '127.0.0.1', port: '1080', username: 'u', secret: '' }
  // Blank password omits secret entirely (backend keep-stored on edit, no
  // credential on create) — never sends an empty string that would clear it.
  assert.deepEqual(proxyEntryInput(draft), { scheme: 'socks5', host: '127.0.0.1', port: 1080, username: 'u', enabled: true })
  assert.deepEqual(proxyEntryInput({ ...draft, secret: 'p@ss' }), { scheme: 'socks5', host: '127.0.0.1', port: 1080, username: 'u', enabled: true, secret: 'p@ss' })
})

test('mappers round-trip wire shapes and never expose credentials', () => {
  const pool = mapProxyPool({ id: 1, name: 'edge', enabled: true, strategy: 'round-robin', fail_threshold: 3, cooldown_seconds: 60, entry_count: 2 })
  assert.deepEqual(pool, { id: 1, name: 'edge', enabled: true, strategy: 'round-robin', failThreshold: 3, cooldownSeconds: 60, entryCount: 2 })
  assert.deepEqual(proxyPoolDraftFrom(pool), { name: 'edge', failThreshold: '3', cooldownSeconds: '60' })
  const entry = mapProxyEntry({ id: 9, pool_id: 1, scheme: 'http', host: '127.0.0.1', port: 8080, username: 'u', has_secret: true, enabled: true, source: 'static', position: 0 })
  assert.equal(entry.hasSecret, true)
  assert.equal(entry.poolId, 1)
  // Editing never pre-fills the password.
  assert.equal(proxyEntryDraftFrom(entry).secret, '')
  const health = mapProxyHealth({ consecutive_failures: 2, cooldown_until: null, last_error: '', last_latency_ms: 12 })
  assert.deepEqual(health, { consecutiveFailures: 2, cooldownUntil: null, lastError: '', lastLatencyMs: 12 })
})

test('proxy address shows username but never the password', () => {
  assert.equal(proxyAddress({ scheme: 'http', host: '127.0.0.1', port: 8080, username: '' }), 'http://127.0.0.1:8080')
  assert.equal(proxyAddress({ scheme: 'socks5', host: '127.0.0.1', port: 1080, username: 'u' }), 'socks5://u@127.0.0.1:1080')
})

test('cooling down reflects a future cooldown timestamp', () => {
  const now = Date.parse('2026-12-02T12:00:00Z')
  assert.equal(proxyCoolingDown(undefined, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 0, cooldownUntil: null, lastError: '', lastLatencyMs: null }, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: '2026-12-02T12:01:00Z', lastError: '', lastLatencyMs: null }, now), true)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: '2026-12-02T11:59:00Z', lastError: '', lastLatencyMs: null }, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: 'not-a-date', lastError: '', lastLatencyMs: null }, now), false)
})