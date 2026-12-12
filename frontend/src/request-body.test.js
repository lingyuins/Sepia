import test from 'node:test'
import assert from 'node:assert/strict'
import { BODY_PREVIEW_CHARS, bodyPreview } from './request-body.ts'

test('valid small JSON is pretty-printed', () => {
  const raw = '{"b":1,"a":[2]}'
  const preview = bodyPreview(raw)
  assert.equal(preview.formatted, true)
  assert.equal(preview.truncated, false)
  assert.equal(preview.text, JSON.stringify(JSON.parse(raw), null, 2))
  assert.equal(preview.total, raw.length)
})

test('invalid small JSON is shown verbatim', () => {
  const raw = '{"broken":'
  assert.deepEqual(bodyPreview(raw), {
    text: raw,
    formatted: false,
    truncated: false,
    total: raw.length,
  })
})

test('bodies above the bound are clipped without JSON parsing', () => {
  const raw = JSON.stringify({ data: 'x'.repeat(BODY_PREVIEW_CHARS) })
  const parse = JSON.parse
  let calls = 0
  JSON.parse = ((...args) => {
    calls += 1
    return parse(...args)
  })
  let preview
  try {
    preview = bodyPreview(raw)
  } finally {
    JSON.parse = parse
  }
  assert.equal(calls, 0)
  assert.equal(preview.formatted, false)
  assert.equal(preview.truncated, true)
  // A parsed body would start with the pretty-printed `{\n  "data"`; the raw
  // prefix proves the large body never went through JSON.parse/stringify.
  assert.equal(preview.text, raw.slice(0, BODY_PREVIEW_CHARS))
  assert.equal(preview.total, raw.length)
})

test('a small body whose pretty form exceeds the bound is truncated', () => {
  const raw = '{"a":1}'
  const preview = bodyPreview(raw, 8)
  assert.equal(preview.formatted, true)
  assert.equal(preview.truncated, true)
  assert.equal(preview.text.length, 8)
})

test('clipping never splits a surrogate pair', () => {
  const limit = 10
  const raw = 'a'.repeat(limit - 1) + '😀tail'
  const preview = bodyPreview(raw, limit)
  assert.equal(preview.text, 'a'.repeat(limit - 1))
  assert.equal(preview.truncated, true)
  assert.ok(!/[\uD800-\uDBFF]$/.test(preview.text))
})

test('empty bodies have an empty preview', () => {
  assert.deepEqual(bodyPreview(null), { text: '', formatted: false, truncated: false, total: 0 })
  assert.deepEqual(bodyPreview(''), { text: '', formatted: false, truncated: false, total: 0 })
})
