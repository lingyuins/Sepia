import test from 'node:test'
import assert from 'node:assert/strict'
import {
  elapsedSeconds,
  formatElapsedSeconds,
  hasActiveRequests,
  liveCharsPerSecond,
  liveProgressMap,
  mapLiveRequest,
} from './request-live.ts'

test('only pending and routing rows count as in-flight', () => {
  assert.equal(hasActiveRequests([{ status: 'success' }, { status: 'routing' }]), true)
  assert.equal(hasActiveRequests([{ status: 'pending' }]), true)
  assert.equal(hasActiveRequests([{ status: 'success' }, { status: 'failed' }, { status: 'cancelled' }]), false)
  assert.equal(hasActiveRequests([]), false)
})

test('elapsed seconds floor at zero and reject unparseable timestamps', () => {
  const started = Date.parse('2026-12-05T10:00:00+00:00')
  assert.equal(elapsedSeconds('2026-12-05T10:00:00+00:00', started + 4999), 4)
  assert.equal(elapsedSeconds('2026-12-05T10:00:00+00:00', started), 0)
  // Browser clock behind the gateway never renders a negative duration.
  assert.equal(elapsedSeconds('2026-12-05T10:00:00+00:00', started - 5000), 0)
  assert.equal(elapsedSeconds('', started), null)
  assert.equal(elapsedSeconds('not-a-date', started), null)
})

test('elapsed formatting switches to minutes past 60 s', () => {
  assert.equal(formatElapsedSeconds(0), '0s')
  assert.equal(formatElapsedSeconds(59), '59s')
  assert.equal(formatElapsedSeconds(60), '1m00s')
  assert.equal(formatElapsedSeconds(125), '2m05s')
})

test('live wire entries map to camelCase progress keyed by request id', () => {
  const map = liveProgressMap([
    { request_id: 'r1', input_tokens: 10, output_tokens: 0, cached_tokens: 4, cache_write_tokens: 2, reasoning_tokens: 0, output_chars: 42 },
    { request_id: 'r2', output_chars: 7 },
  ])
  assert.deepEqual(map.get('r1'), {
    requestId: 'r1',
    inputTokens: 10,
    outputTokens: 0,
    cachedTokens: 4,
    cacheWriteTokens: 2,
    reasoningTokens: 0,
    outputChars: 42,
  })
  // Missing usage fields default to zero, never NaN.
  assert.deepEqual(mapLiveRequest({ request_id: 'r2', output_chars: 7 }), {
    requestId: 'r2',
    inputTokens: 0,
    outputTokens: 0,
    cachedTokens: 0,
    cacheWriteTokens: 0,
    reasoningTokens: 0,
    outputChars: 7,
  })
  assert.equal(liveProgressMap([]).size, 0)
})

test('live char speed measures generation time after the first byte only', () => {
  const progress = mapLiveRequest({ request_id: 'r1', output_chars: 100 })
  // 100 chars over (3000 − 500) ms of generation = 40 c/s.
  assert.equal(liveCharsPerSecond(progress, 3000, 500), 40)
  // Nothing generated yet, or the first byte has not arrived: no fabricated rate.
  assert.equal(liveCharsPerSecond(mapLiveRequest({ request_id: 'r1', output_chars: 0 }), 3000, 500), null)
  assert.equal(liveCharsPerSecond(progress, 3000, null), null)
  assert.equal(liveCharsPerSecond(progress, 400, 500), null)
  // An unparseable start timestamp yields null, like elapsedSeconds — never NaN.
  assert.equal(liveCharsPerSecond(progress, Number.NaN, 500), null)
})