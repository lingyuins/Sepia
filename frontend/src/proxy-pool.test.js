import assert from 'node:assert/strict'
import test from 'node:test'
import {
  emptyProxyEntryDraft,
  emptyProxyPoolDraft,
  mapProxyEntry,
  emptyProxySubscriptionDraft,
  mapProxyHealth,
  mapProxyPool,
  mapProxySubscription,
  proxyAddress,
  proxyCoolingDown,
  proxyEntryDraftFrom,
  proxyEntryInput,
  proxyPoolDraftFrom,
  proxyPoolInput,
  proxySubscriptionDraftFrom,
  proxySubscriptionInput,
  validateProxyEntryDraft,
  validateProxyImportBody,
  validateProxyPoolDraft,
  validateProxySubscriptionDraft,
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

test('tunnel entries map their local inlet and address, never the tunnel credential', () => {
  const entry = mapProxyEntry({ id: 11, pool_id: 1, scheme: 'vmess', host: 'airport.example', port: 443, username: '', has_secret: true, enabled: true, source: 'subscription', subscription_id: 4, position: 0, is_tunnel: true, local_port: 19001 })
  assert.equal(entry.isTunnel, true)
  assert.equal(entry.localPort, 19001)
  // Traffic flows through the local sing-box SOCKS inlet; socks5h hands the
  // target hostname to the tunnel exit (same URL the production client uses).
  assert.equal(proxyAddress(entry), 'socks5h://127.0.0.1:19001')
  // A tunnel with no inlet yet falls back to the remote endpoint display.
  assert.equal(proxyAddress({ ...entry, localPort: null }), 'vmess://airport.example:443')
  // Plain entries default to non-tunnel even when the wire omits the fields.
  const plain = mapProxyEntry({ id: 12, pool_id: 1, scheme: 'http', host: 'h', port: 80, username: '', has_secret: false, enabled: true, source: 'static', position: 0 })
  assert.equal(plain.isTunnel, false)
  assert.equal(plain.localPort, null)
  assert.equal(proxyAddress(plain), 'http://h:80')
})

test('cooling down reflects a future cooldown timestamp', () => {
  const now = Date.parse('2026-12-02T12:00:00Z')
  assert.equal(proxyCoolingDown(undefined, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 0, cooldownUntil: null, lastError: '', lastLatencyMs: null }, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: '2026-12-02T12:01:00Z', lastError: '', lastLatencyMs: null }, now), true)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: '2026-12-02T11:59:00Z', lastError: '', lastLatencyMs: null }, now), false)
  assert.equal(proxyCoolingDown({ consecutiveFailures: 3, cooldownUntil: 'not-a-date', lastError: '', lastLatencyMs: null }, now), false)
})

test('subscription draft validation mirrors the backend bounds', () => {
  const valid = { ...emptyProxySubscriptionDraft, url: 'https://example.com/sub?token=abc' }
  assert.equal(validateProxySubscriptionDraft(valid, false), null)
  // Create requires a URL; edit may leave it blank (keep-stored).
  assert.equal(validateProxySubscriptionDraft(emptyProxySubscriptionDraft, false).key, 'proxySubscriptionUrlRequired')
  assert.equal(validateProxySubscriptionDraft(emptyProxySubscriptionDraft, true), null)
  for (const url of ['ftp://x/y', 'not a url', 'https://a b/c']) {
    assert.equal(validateProxySubscriptionDraft({ ...valid, url }, false).key, 'proxySubscriptionUrlInvalid')
  }
  assert.equal(validateProxySubscriptionDraft({ ...valid, format: 'yaml' }, false).key, 'proxySubscriptionFormatInvalid')
  for (const refreshSeconds of ['0', '59', '86401', '1.5', 'abc']) {
    assert.equal(validateProxySubscriptionDraft({ ...valid, refreshSeconds }, false).key, 'proxySubscriptionRefreshInvalid')
  }
})

test('subscription input keeps the stored URL when the field is blank', () => {
  const draft = { ...emptyProxySubscriptionDraft, url: '  ', refreshSeconds: '1800' }
  // Blank URL omits `url` entirely (backend keep-stored on edit).
  assert.deepEqual(proxySubscriptionInput(draft), { format: 'auto', refresh_seconds: 1800, enabled: true })
  assert.deepEqual(proxySubscriptionInput({ ...draft, url: ' https://x/y ' }), { format: 'auto', refresh_seconds: 1800, enabled: true, url: 'https://x/y' })
})

test('subscription mapper round-trips the masked wire shape and never pre-fills the URL', () => {
  const subscription = mapProxySubscription({ id: 4, pool_id: 1, url_masked: 'https://example.com/…', format: 'clash', refresh_seconds: 3600, enabled: true, last_refreshed_at: '2026-12-02T10:00:00Z', last_error: '', last_imported: 5, last_skipped: 12 })
  assert.deepEqual(subscription, { id: 4, poolId: 1, urlMasked: 'https://example.com/…', format: 'clash', refreshSeconds: 3600, enabled: true, lastRefreshedAt: '2026-12-02T10:00:00Z', lastError: '', lastImported: 5, lastSkipped: 12 })
  // The wire never returns the full URL (token), so editing starts blank.
  assert.deepEqual(proxySubscriptionDraftFrom(subscription), { url: '', format: 'clash', refreshSeconds: '3600', enabled: true })
  const entry = mapProxyEntry({ id: 9, pool_id: 1, scheme: 'socks5', host: '127.0.0.1', port: 1080, username: '', has_secret: false, enabled: true, source: 'subscription', subscription_id: 4, position: 0 })
  assert.equal(entry.subscriptionId, 4)
  assert.equal(mapProxyEntry({ id: 10, pool_id: 1, scheme: 'http', host: 'h', port: 80, username: '', has_secret: false, enabled: true, source: 'static', subscription_id: null, position: 1 }).subscriptionId, null)
})

test('import body validation only requires non-empty pasted links', () => {
  assert.equal(validateProxyImportBody('   ').key, 'proxyImportBodyRequired')
  assert.equal(validateProxyImportBody('').key, 'proxyImportBodyRequired')
  assert.equal(validateProxyImportBody('vmess://eyJhZGQiOiJ4In0='), null)
  assert.equal(validateProxyImportBody('trojan://pass@edge.example:8443\nhttp://127.0.0.1:8080'), null)
})