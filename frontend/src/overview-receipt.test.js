// The wording of the receipt, checked against the ported Oh-My-CPA receipt
// (features/dashboard/components/receipt: ReceiptPaper/ReceiptShowcase buildSheet).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import assert from 'node:assert/strict'
import test from 'node:test'

import { changeOf, costCaption, formatOverviewCost, formatPerRequest, receiptCostChange } from './overview-dashboard.ts'
import { RECEIPT_CSS, buildReceiptSheet } from './overview-receipt.ts'
import { formatCostMicros, formatUsdCents } from './usage.ts'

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

test('receipt and dashboard agree on zero, signed amounts and half cents for one priced request', () => {
  for (const [costMicros, expected] of [
    [0, '$0.00'],
    [-1_005_000, '-$1.01'],
    [1_004_999, '$1.00'],
    [1_005_000, '$1.01'],
    [2_675_000, '$2.68'],
    [12_345_675_000, '$12,345.68'],
  ]) {
    const caption = costCaption(costMicros, 1, 1)
    assert.equal(caption.kind, 'per_request')
    const sheet = sheetOf({
      requests: 1, successful: 1, failed: 0, pricedRequests: 1, costMicros,
      costPerRequestMicros: caption.perRequestMicros,
      keys: [{ label: 'A', requests: 1, costMicros }],
    })
    assert.equal(sheet.total, expected)
    assert.equal(sheet.keys[0].amount, expected)
    assert.equal(row(sheet.summary, 'dashReceiptPerRequest').value, expected)
    assert.equal(formatOverviewCost(costMicros), expected)
    assert.equal(formatPerRequest(caption.perRequestMicros), expected)
  }
})

test('half-cent boundaries suppress rounded negative zero and keep small positive readings', () => {
  for (const [micros, cents, overview, perRequest, compact] of [
    [-5_000, '-$0.01', '-$0.01', '-$0.01', '$0'],
    [-4_999, '$0.00', '$0.00', '$0.00', '$0'],
    [-1, '$0.00', '$0.00', '$0.00', '$0'],
    [-0, '$0.00', '$0.00', '$0.00', '$0'],
    [4_999, '$0.00', '$0.0050', '<$0.01', '$0.0050'],
    [5_000, '$0.01', '$0.0050', '$0.01', '$0.0050'],
  ]) {
    const sheet = sheetOf({
      requests: 1, successful: 1, failed: 0, pricedRequests: 1,
      costMicros: micros, costPerRequestMicros: micros,
      keys: [{ label: 'A', requests: 1, costMicros: micros }],
    })
    assert.equal(formatUsdCents(micros), cents)
    assert.equal(formatCostMicros(micros), compact)
    assert.equal(formatOverviewCost(micros), overview)
    assert.equal(formatPerRequest(micros), perRequest)
    assert.equal(sheet.total, cents)
    assert.equal(sheet.keys[0].amount, cents)
    assert.equal(row(sheet.summary, 'dashReceiptPerRequest').value, cents)
  }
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

function useTimeZone(context, zone) {
  const previous = process.env.TZ
  context.after(() => {
    if (previous === undefined) delete process.env.TZ
    else process.env.TZ = previous
  })
  process.env.TZ = zone
}

const period = (sheet) => row(sheet.meta, 'dashReceiptPeriod').value
const minute = 60_000

for (const { zone, firstHour, early, late, spring, springSpan } of [
  {
    zone: 'America/New_York', firstHour: '2024-11-03T05:00:00Z', early: 'UTC-04:00', late: 'UTC-05:00',
    spring: '2024-03-10T06:30:00Z', springSpan: '2024-03-10 01:30 UTC-05:00 – 2024-03-10 03:30 UTC-04:00',
  },
  {
    zone: 'Europe/London', firstHour: '2024-10-27T00:00:00Z', early: 'UTC+01:00', late: 'UTC+00:00',
    spring: '2024-03-31T00:30:00Z', springSpan: '2024-03-31 00:30 UTC+00:00 – 2024-03-31 02:30 UTC+01:00',
  },
]) {
  const day = firstHour.slice(0, 10)
  const at = (minutes) => Date.parse(firstHour) + minutes * minute
  const receipt = (from, to) => buildReceiptSheet(baseInput({
    from: at(from), to: to === null ? null : at(to),
  }), t, at(120))

  test(zone + ' distinguishes both occurrences of an entire closed or open period', (context) => {
    useTimeZone(context, zone)
    const first = receipt(15, 45)
    const second = receipt(75, 105)
    assert.equal(period(first), `${day} 01:15 ${early} – ${day} 01:45 ${early}`)
    assert.equal(period(second), `${day} 01:15 ${late} – ${day} 01:45 ${late}`)
    assert.notDeepEqual(first, second)

    const firstOpen = receipt(30, null)
    const secondOpen = receipt(90, null)
    assert.equal(period(firstOpen), `${day} 01:30 ${early} – dashReceiptUntilNow`)
    assert.equal(period(secondOpen), `${day} 01:30 ${late} – dashReceiptUntilNow`)
    assert.notDeepEqual(firstOpen, secondOpen)
  })

  test(zone + ' marks ambiguous endpoints independently and keeps ordinary hours short', (context) => {
    useTimeZone(context, zone)
    assert.equal(period(receipt(-15, 15)), `${day} 00:45 – ${day} 01:15 ${early}`)
    assert.equal(period(receipt(105, 135)), `${day} 01:45 ${late} – ${day} 02:15`)
    assert.equal(period(receipt(120, 180)), `${day} 02:00 – ${day} 03:00`)
    assert.equal(period(receipt(120, null)), `${day} 02:00 – dashReceiptUntilNow`)
  })

  test(zone + ' shows both offsets across fall and spring transitions', (context) => {
    useTimeZone(context, zone)
    assert.equal(period(receipt(30, 90)), `${day} 01:30 ${early} – ${day} 01:30 ${late}`)
    const from = Date.parse(spring)
    assert.equal(period(sheetOf({ from, to: from + 60 * minute })), springSpan)
  })
}

test('Shanghai sub-minute periods add only the precision needed to tell the endpoints apart', (context) => {
  useTimeZone(context, 'Asia/Shanghai')
  const from = Date.parse('2024-11-03T09:00:00Z')
  assert.equal(period(sheetOf({ from, to: from + 30_000 })), '2024-11-03 17:00:00 – 2024-11-03 17:00:30')
  assert.equal(period(sheetOf({ from, to: from + 125 })), '2024-11-03 17:00:00.000 – 2024-11-03 17:00:00.125')
  assert.equal(period(sheetOf({ from, to: from + 60 * minute })), '2024-11-03 17:00 – 2024-11-03 18:00')
})

test('a half-hour rollback marks precisely the overlapping local times', (context) => {
  useTimeZone(context, 'Australia/Lord_Howe')
  const from = Date.parse('2024-04-06T14:45:00Z')
  assert.equal(period(sheetOf({ from, to: null })), '2024-04-07 01:45 UTC+11:00 – dashReceiptUntilNow')
  assert.equal(period(sheetOf({ from: from + 30 * minute, to: null })), '2024-04-07 01:45 UTC+10:30 – dashReceiptUntilNow')
  assert.equal(period(sheetOf({ from: from - 30 * minute, to: null })), '2024-04-07 01:15 – dashReceiptUntilNow')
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

test('request and cost columns shrink-wrap instead of overlapping (#581)', () => {
  // Fixed 52px/84px columns let a long request count print on top of the
  // amount; both in the dialog and in the exported PNG. The number columns
  // must size to their content so the name column is the one that gives way.
  assert.match(RECEIPT_CSS, /grid-template-columns: minmax\(0, 1fr\) max-content max-content;/)
  assert.doesNotMatch(RECEIPT_CSS, /grid-template-columns: [^;]*\d+px \d+px;/)
})

test('a window that is new spend against an empty previous one keeps its vs-previous row', () => {
  // The dashboard hands the receipt the tile delta's three states: a ratio for
  // a real change, Infinity for "previous window had none" (新增), null when
  // there is nothing to compare. The conversion must not drop the new state.
  const sheet = sheetOf({ costChange: Number.POSITIVE_INFINITY })
  assert.equal(row(sheet.summary, 'dashReceiptVsPrevious').value, 'dashReceiptNew')
  assert.equal(row(sheet.summary, 'dashReceiptVsPrevious').tone, undefined)
  // A finite ratio still prints its percentage with a tone.
  assert.equal(row(sheetOf({ costChange: 0.12 }).summary, 'dashReceiptVsPrevious').value, '+12.0%')
  // null still hides the row entirely.
  assert.equal(row(sheetOf({ costChange: null }).summary, 'dashReceiptVsPrevious'), undefined)
})

test('the assembly step keeps every cost-delta state the tile can show', () => {
  // This is the exact conversion OverviewView performs between the tile's
  // delta and ReceiptInput.costChange (issue #571): the tile showed 新增 while
  // the receipt dropped the row.
  assert.equal(receiptCostChange(changeOf(1_000_000, 0)), Number.POSITIVE_INFINITY)
  assert.equal(receiptCostChange(changeOf(1_000_000, 500_000)), 1)
  assert.equal(receiptCostChange(changeOf(1_000_000, 1_000_000)), 0)
  // Both windows empty, or no previous window at all: nothing to compare.
  assert.equal(receiptCostChange(changeOf(0, 0)), null)
  assert.equal(receiptCostChange(changeOf(1_000_000, null)), null)
  assert.equal(receiptCostChange(null), null)
  // The tile's own reading stays as it was.
  assert.deepEqual(changeOf(1_000_000, 0), { kind: 'new' })
})
