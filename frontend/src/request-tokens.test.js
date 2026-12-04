import assert from 'node:assert/strict'
import test from 'node:test'

import {
  realInputTokens,
  requestCacheHitRate,
  requestTotalTokens,
} from './request-tokens.ts'

// The gateway folds Anthropic's exclusive `input_tokens` into the inclusive
// shape OpenAI/Gemini already report, so one row shape covers every protocol.
const row = {
  inputTokens: 1000,
  outputTokens: 200,
  cachedTokens: 400,
  cacheWriteTokens: 150,
}

test('the cache hit rate divides cache reads by the whole input', () => {
  assert.equal(requestCacheHitRate(row), 0.4)
  assert.equal(requestCacheHitRate({ ...row, cacheWriteTokens: 0 }), 0.4)
  // A cache write is part of the input, so it must not shrink the denominator.
  assert.equal(requestCacheHitRate({ ...row, cachedTokens: 250, cacheWriteTokens: 750 }), 0.25)
  assert.equal(requestCacheHitRate({ ...row, inputTokens: 0, cachedTokens: 0 }), null)
})

test('the total counts the whole input plus the output', () => {
  assert.equal(requestTotalTokens(row), 1200)
  assert.equal(requestTotalTokens({ ...row, cachedTokens: 0, cacheWriteTokens: 0 }), 1200)
})

test('the real input excludes cache reads and cache writes and clamps at zero', () => {
  assert.equal(realInputTokens(row), 450)
  assert.equal(realInputTokens({ ...row, cachedTokens: 0, cacheWriteTokens: 0 }), 1000)
  // An upstream that reports more cached than input tokens must not go negative.
  assert.equal(realInputTokens({ ...row, cachedTokens: 900, cacheWriteTokens: 300 }), 0)
})
