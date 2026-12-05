// The wording of the receipt, checked against the ported Oh-My-CPA receipt
// (features/dashboard/components/receipt: ReceiptPaper/ReceiptShowcase buildSheet).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import assert from 'node:assert/strict'
import test from 'node:test'

import { RECEIPT_CSS, buildReceiptSheet } from './overview-receipt.ts'

// A stand-in translator: the key, plus every substitution it was handed, so a
// test can see which words the sheet asked for and what it passed in.
const t = (key, values) => {
  let text = key
  for (const [name, value] of Object.entries(values ?? {})) text += `:${name}=${value}`
  return text
}

const ISSUED = Date.parse('2026-12-04T12:00:00Z')
const FROM = Date.parse('2026-12-03T12:00:00Z')
const TO = Date.parse('2026-12-04T12:00:00Z')

function baseInput(overrides = {}) {
  return {
    periodLabel: '24 hours',
    from: FROM,
    to: TO,
    requests: 100,
    successful: 92,
    failed: 8,
    costMicros: 12_340_000,
    costPerRequestMicros: 123_400,
    latencyMs: 820.4,
    firstByteMs: 1500,
    costChange: 0.12,
    tokens: { total: 1_234_567, input: 900_000, output: 334_567, reasoning: 0, cacheRead: 0 },
    cacheRate: 0.42,
    keys: [],
    models: [],
    ...overrides,
  }
}

const sheetOf = (overrides = {}) => buildReceiptSheet({ ...baseInput(overrides) }, t, ISSUED)

const row = (rows, label) => rows.find((entry) => entry.label === label)

test('prints the headline money and per-request figures at two decimals', () => {
  const sheet = sheetOf()
  assert.equal(sheet.total, '$12.34')
  assert.equal(row(sheet.summary, 'dashReceiptPerRequest').value, '$0.12')
  assert.equal(row(sheet.summary, 'dashReceiptRequests').value, '100')
  assert.equal(row(sheet.summary, 'dashReceiptSuccessRate').value, '92.0%')
  assert.equal(row(sheet.summary, 'dashReceiptFailures').value, '8')
  assert.equal(sheet.totalLabel, 'dashReceiptTotal')
  assert.equal(sheet.totalNote, 'dashReceiptPriceBasis:currency=USD')
})

test('a real zero still prints as $0.00, never as $0', () => {
  const sheet = sheetOf({ costMicros: 0, costPerRequestMicros: 0 })
  assert.equal(sheet.total, '$0.00')
  assert.equal(row(sheet.summary, 'dashReceiptPerRequest').value, '$0.00')
})

test('money groups thousands and rounds to cents', () => {
  const sheet = sheetOf({ costMicros: 1_234_567_890 })
  assert.equal(sheet.total, '$1,234.57')
})

test('a failed read of the itemised lines prints the unavailable placeholder', () => {
  const sheet = sheetOf({ isItemsUnavailable: true })
  assert.equal(sheet.placeholder, 'dashReceiptItemsUnavailable')
})

test('a window without requests and without lines says so instead of an empty list', () => {
  const sheet = sheetOf({ requests: 0, successful: 0, failed: 0, keys: [], models: [] })
  assert.equal(sheet.placeholder, 'dashReceiptItemsEmpty')
  assert.equal(row(sheet.summary, 'dashReceiptSuccessRate').value, '—')
  assert.equal(row(sheet.summary, 'dashReceiptFailures').tone, 'muted')
})

test('every optional row disappears when its figure is absent', () => {
  const sheet = sheetOf({
    keyLabel: undefined,
    costChange: null,
    costPerRequestMicros: null,
    latencyMs: null,
    firstByteMs: null,
    tokens: { total: 0, input: 0, output: 0, reasoning: 0, cacheRead: 0 },
    cacheRate: null,
  })
  const labels = sheet.summary.map((entry) => entry.label)
  assert.ok(!labels.includes('dashReceiptVsPrevious'))
  assert.ok(!labels.includes('dashReceiptPerRequest'))
  assert.ok(!labels.includes('dashReceiptLatency'))
  assert.ok(!labels.includes('dashReceiptTtft'))
  assert.ok(!sheet.meta.some((entry) => entry.label === 'dashReceiptKey'))
  assert.ok(!sheet.tokens.some((entry) => entry.label === 'dashReceiptTokensReasoning'))
  assert.ok(!sheet.tokens.some((entry) => entry.label === 'dashReceiptTokensCacheRead'))
  assert.equal(row(sheet.tokens, 'dashReceiptCacheRate').value, '—')
})

test('restates the key filter, the closed span and the time zone', () => {
  const sheet = sheetOf({ keyLabel: 'production' })
  assert.equal(row(sheet.meta, 'dashReceiptKey').value, 'production')
  assert.match(row(sheet.meta, 'dashReceiptPeriod').value, /^\d{4}-\d{2}-\d{2} \d{2}:\d{2} – \d{4}-\d{2}-\d{2} \d{2}:\d{2}$/)
  assert.match(row(sheet.meta, 'dashReceiptTimezone').value, /^[\w/+-]+ UTC[+-]\d{2}:\d{2}$/)
  assert.equal(row(sheet.meta, 'dashReceiptIssued').value, sheet.meta[1].value)
})

test('an open window ends at the until-now word, and its title names the period', () => {
  const running = sheetOf({ to: null })
  assert.ok(row(running.meta, 'dashReceiptPeriod').value.endsWith(' – dashReceiptUntilNow'))
  assert.equal(running.title, 'dashReceiptTitle')
  assert.equal(sheetOf().title, 'dashReceiptTitleSpan:period=24 hours')
})

test('spend against the previous window carries a sign and a tone', () => {
  assert.equal(row(sheetOf({ costChange: 0.12 }).summary, 'dashReceiptVsPrevious').value, '+12.0%')
  assert.equal(row(sheetOf({ costChange: 0.12 }).summary, 'dashReceiptVsPrevious').tone, 'up')
  assert.equal(row(sheetOf({ costChange: -0.05 }).summary, 'dashReceiptVsPrevious').value, '−5.0%')
  assert.equal(row(sheetOf({ costChange: -0.05 }).summary, 'dashReceiptVsPrevious').tone, 'down')
  assert.equal(row(sheetOf({ costChange: 0 }).summary, 'dashReceiptVsPrevious').tone, 'muted')
  assert.equal(row(sheetOf({ costChange: Number.POSITIVE_INFINITY }).summary, 'dashReceiptVsPrevious').value, 'dashReceiptNew')
})

test('latency switches to seconds past a thousand milliseconds', () => {
  assert.equal(row(sheetOf({ latencyMs: 820.4 }).summary, 'dashReceiptLatency').value, '820ms')
  assert.equal(row(sheetOf({ latencyMs: 1500 }).summary, 'dashReceiptTtft').value, '1.50s')
})

test('tokens print in the compact English scale and optional rows stay away at zero', () => {
  const sheet = sheetOf({
    tokens: { total: 1_234_567, input: 999, output: 0, reasoning: 1200, cacheRead: 45_000 },
  })
  assert.equal(row(sheet.tokens, 'dashReceiptTokensTotal').value, '1.2M')
  assert.equal(row(sheet.tokens, 'dashReceiptTokensInput').value, '999')
  assert.equal(row(sheet.tokens, 'dashReceiptTokensReasoning').value, '1.2K')
  assert.equal(row(sheet.tokens, 'dashReceiptTokensCacheRead').value, '45K')
  assert.equal(row(sheet.tokens, 'dashReceiptCacheRate').value, '42.0%')
})

test('itemised lines keep the order and the fold the caller gave them, models nested under their key', () => {
  const sheet = sheetOf({
    keys: [
      {
        label: 'production',
        detail: 'sk-…a91f',
        requests: 70,
        tokens: 0,
        costMicros: 9_000_000,
        models: [
          { label: 'gpt-4o', model: 'gpt-4o', requests: 60, tokens: 800_000, costMicros: 8_000_000 },
          { label: '3 more models', requests: 10, tokens: 434_567, costMicros: 1_000_000, isMuted: true },
        ],
      },
      { label: '2 more keys', requests: 30, tokens: 0, costMicros: 3_340_000, isMuted: true },
    ],
  })
  assert.equal(sheet.itemsHeader[0], 'dashReceiptItemsName')
  assert.deepEqual(sheet.keys.map((line) => line.label), ['production', '2 more keys'])
  assert.equal(sheet.keys[0].detail, 'sk-…a91f')
  assert.equal(sheet.keys[0].requests, '70')
  assert.equal(sheet.keys[0].amount, '$9.00')
  assert.equal(sheet.keys[1].isMuted, true)
  assert.deepEqual(sheet.keys[0].models.map((line) => line.label), ['gpt-4o', '3 more models'])
  assert.equal(sheet.keys[0].models[0].model, 'gpt-4o')
  assert.equal(sheet.keys[0].models[0].amount, '$8.00')
  assert.equal(sheet.keys[0].models[1].isMuted, true)
  assert.equal(sheet.keys[1].models, undefined)
  assert.equal(sheet.placeholder, undefined)
})

test('pricing coverage prints as a summary row when the gateway reports it', () => {
  const covered = sheetOf({ pricedRequests: 92 })
  assert.equal(row(covered.summary, 'dashReceiptPriced').value, 'dashCostPricedCount:priced=92:total=100')
  assert.equal(row(covered.summary, 'dashReceiptPriced').tone, undefined)
  const full = sheetOf({ pricedRequests: 100 })
  assert.equal(row(full.summary, 'dashReceiptPriced').tone, 'muted')
  assert.equal(row(sheetOf().summary, 'dashReceiptPriced'), undefined)
})

test('the paper keeps its own colours, face and tear line in the exported sheet', () => {
  assert.match(RECEIPT_CSS, /\.ov-receipt-paper \{/)
  assert.match(RECEIPT_CSS, /font-family: ui-monospace, 'SF Mono', Menlo, Consolas, 'Liberation Mono', monospace;/)
  assert.match(RECEIPT_CSS, /conic-gradient\(from -45deg at bottom/)
  assert.doesNotMatch(RECEIPT_CSS, /@font-face|var\(--font-/)
})
