// Ported from Oh-My-CPA apps/web/src/features/dashboard/components/receipt:
// ReceiptPaper.tsx (the sheet's shape), receiptStyles.ts (RECEIPT_CSS) and the
// wording half of ReceiptShowcase.tsx buildSheet(). Each key line nests the
// models it called (the gateway's key × model breakdown); this module words them.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import type { TranslationKey } from './i18n'
import { currencyCode, displayPrefs, formatChinaCount, formatRmb } from './display-format.ts'
import { formatUsdCents } from './usage.ts'

/** One already-folded line: a key with its nested models, or a bare model. */
export type ReceiptItem = {
  label: string
  detail?: string
  model?: string
  requests: number
  tokens: number
  costMicros: number
  isMuted?: boolean
  /** A key line's called-model breakdown, already ranked and folded. */
  models?: ReceiptItem[]
}

export type ReceiptInput = {
  /** The dashboard's period label, e.g. '近 24 小时'. */
  periodLabel: string
  /** Window start, epoch ms. */
  from: number
  /** Window end, epoch ms; null while the window still follows the clock. */
  to: number | null
  /** Set when the dashboard is filtered to one client key. */
  keyLabel?: string
  requests: number
  successful: number
  failed: number
  /** Whole dollars are micros / 1e6. */
  costMicros: number
  /** No per-request figure to print when null. */
  costPerRequestMicros: number | null
  /** Requests served by a priced channel; null when the gateway reports no coverage. */
  pricedRequests?: number | null
  /** Success-only averages; null hides the row. */
  latencyMs: number | null
  firstByteMs: number | null
  /** Cost against the previous window (0.12 = +12 %); a non-finite value prints 新增 (spend the previous window had none); null hides the row. */
  costChange: number | null
  tokens: { total: number; input: number; output: number; reasoning: number; cacheRead: number }
  /** 0..1, or null when there is no cache read to hit. */
  cacheRate: number | null
  keys: ReceiptItem[]
  /** The per-key read failed. */
  isItemsUnavailable?: boolean
}

/** One label/value band of the slip. */
export type ReceiptRow = { label: string; value: string; tone?: 'muted' | 'up' | 'down' }

/** One itemised line, its numbers already printed. */
export type ReceiptLine = {
  label: string
  detail?: string
  model?: string
  requests: string
  amount: string
  isMuted?: boolean
  /** A key line's nested model lines. */
  models?: ReceiptLine[]
}

/** Everything the paper prints, already worded and formatted. */
export type ReceiptSheet = {
  title: string
  tagline: string
  meta: ReceiptRow[]
  totalLabel: string
  total: string
  totalNote: string
  summary: ReceiptRow[]
  itemsHeader: [string, string, string]
  keys: ReceiptLine[]
  /** What the itemised section says instead of lines. */
  placeholder?: string
  tokens: ReceiptRow[]
  footer: string
}

export type ReceiptTranslate = (key: TranslationKey, values?: Record<string, string | number>) => string

/** Where the receipt says it was printed from, the way a till slip names its shop. */
const REPOSITORY = 'lingyuins/Sepia'

const COUNT = new Intl.NumberFormat('en')
const TOKEN_COUNT = new Intl.NumberFormat('en', { notation: 'compact', maximumFractionDigits: 1 })

const DASH = '—'

function money(micros: number): string {
  const prefs = displayPrefs()
  return prefs.chinaMode ? formatRmb(micros / 1e6, prefs) : formatUsdCents(micros)
}

function tokenCount(value: number): string {
  const prefs = displayPrefs()
  return prefs.chinaMode ? formatChinaCount(value, prefs) : TOKEN_COUNT.format(value)
}

function percent(ratio: number | null): string {
  return ratio === null ? DASH : `${(ratio * 100).toFixed(1)}%`
}

function latency(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)}s` : `${Math.round(ms)}ms`
}

function pad(value: number): string {
  return String(value).padStart(2, '0')
}

type StampPrecision = 'minute' | 'second' | 'millisecond'

function stamp(ms: number, precision: StampPrecision = 'minute'): string {
  const date = new Date(ms)
  let value = `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`
  if (precision !== 'minute') value += `:${pad(date.getSeconds())}`
  if (precision === 'millisecond') value += `.${String(date.getMilliseconds()).padStart(3, '0')}`
  return value
}

function zoneName(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'
  } catch {
    return 'UTC'
  }
}

/** 'UTC+08:00' for the zone a moment is read in. */
function zoneOffset(at: number): string {
  const minutes = -new Date(at).getTimezoneOffset()
  const sign = minutes >= 0 ? '+' : '-'
  const absolute = Math.abs(minutes)
  return `UTC${sign}${pad(Math.floor(absolute / 60))}:${pad(absolute % 60)}`
}

const MINUTE_MS = 60_000
const DAY_MS = 24 * 60 * MINUTE_MS

// A wall time repeats only if the offset on a neighboring day also maps
// that clock reading to a real instant. Check both sides of a rollback,
// using the actual offset change (which can be less than an hour).
function isRepeatedLocalTime(ms: number): boolean {
  const offset = new Date(ms).getTimezoneOffset()
  for (const neighbor of [ms - DAY_MS, ms + DAY_MS]) {
    const otherOffset = new Date(neighbor).getTimezoneOffset()
    if (otherOffset === offset) continue
    const otherInstant = ms + (otherOffset - offset) * MINUTE_MS
    if (new Date(otherInstant).getTimezoneOffset() === otherOffset) return true
  }
  return false
}

function receiptPeriod(from: number, to: number | null, t: ReceiptTranslate): string {
  const changingOffset = to !== null && new Date(from).getTimezoneOffset() !== new Date(to).getTimezoneOffset()
  let precision: StampPrecision = 'minute'
  if (to !== null && from !== to && Math.floor(from / MINUTE_MS) === Math.floor(to / MINUTE_MS)) {
    precision = Math.floor(from / 1000) === Math.floor(to / 1000) ? 'millisecond' : 'second'
  }
  const endpoint = (ms: number) => {
    const time = stamp(ms, precision)
    return changingOffset || isRepeatedLocalTime(ms) ? `${time} ${zoneOffset(ms)}` : time
  }
  return `${endpoint(from)} – ${to === null ? t('dashReceiptUntilNow') : endpoint(to)}`
}

/** Words the receipt: the headline figures as the dashboard states them, the lines as the caller folded them. */
export function buildReceiptSheet(
  input: ReceiptInput,
  t: ReceiptTranslate,
  issuedAt: number = Date.now(),
): ReceiptSheet {
  const title = input.to !== null && input.periodLabel
    ? t('dashReceiptTitleSpan', { period: input.periodLabel })
    : t('dashReceiptTitle')
  const meta: ReceiptRow[] = [
    { label: t('dashReceiptPeriod'), value: receiptPeriod(input.from, input.to, t) },
    { label: t('dashReceiptIssued'), value: stamp(issuedAt) },
    { label: t('dashReceiptTimezone'), value: `${zoneName()} ${zoneOffset(issuedAt)}` },
  ]
  if (input.keyLabel) meta.push({ label: t('dashReceiptKey'), value: input.keyLabel })

  const summary: ReceiptRow[] = [
    { label: t('dashReceiptRequests'), value: COUNT.format(input.requests) },
    { label: t('dashReceiptSuccessRate'), value: input.requests > 0 ? percent(input.successful / input.requests) : DASH },
    { label: t('dashReceiptFailures'), value: COUNT.format(input.failed), tone: input.failed > 0 ? undefined : 'muted' },
  ]
  const change = input.costChange
  if (change !== null) {
    if (!Number.isFinite(change)) {
      summary.push({ label: t('dashReceiptVsPrevious'), value: t('dashReceiptNew') })
    } else {
      const tone: ReceiptRow['tone'] = change > 0 ? 'up' : change < 0 ? 'down' : 'muted'
      const value = change === 0 ? '0.0%' : `${change > 0 ? '+' : '−'}${(Math.abs(change) * 100).toFixed(1)}%`
      summary.push({ label: t('dashReceiptVsPrevious'), value, tone })
    }
  }
  if (input.costPerRequestMicros !== null) {
    summary.push({ label: t('dashReceiptPerRequest'), value: money(input.costPerRequestMicros) })
  }
  if (input.pricedRequests !== null && input.pricedRequests !== undefined && input.requests > 0) {
    summary.push({
      label: t('dashReceiptPriced'),
      value: t('dashCostPricedCount', { priced: input.pricedRequests, total: input.requests }),
      tone: input.pricedRequests < input.requests ? undefined : 'muted',
    })
  }
  if (input.latencyMs !== null) summary.push({ label: t('dashReceiptLatency'), value: latency(input.latencyMs) })
  if (input.firstByteMs !== null) summary.push({ label: t('dashReceiptTtft'), value: latency(input.firstByteMs) })

  const line = (item: ReceiptItem): ReceiptLine => ({
    label: item.label,
    detail: item.detail,
    model: item.model,
    requests: COUNT.format(item.requests),
    amount: money(item.costMicros),
    isMuted: item.isMuted,
    models: item.models?.map(line),
  })

  const isEmpty = input.keys.length === 0
  const placeholder = input.isItemsUnavailable
    ? t('dashReceiptItemsUnavailable')
    : isEmpty && input.requests === 0 ? t('dashReceiptItemsEmpty') : undefined

  const tokenRows: ReceiptRow[] = [
    { label: t('dashReceiptTokensTotal'), value: tokenCount(input.tokens.total) },
    { label: t('dashReceiptTokensInput'), value: tokenCount(input.tokens.input) },
    { label: t('dashReceiptTokensOutput'), value: tokenCount(input.tokens.output) },
  ]
  if (input.tokens.reasoning > 0) {
    tokenRows.push({ label: t('dashReceiptTokensReasoning'), value: tokenCount(input.tokens.reasoning) })
  }
  if (input.tokens.cacheRead > 0) {
    tokenRows.push({ label: t('dashReceiptTokensCacheRead'), value: tokenCount(input.tokens.cacheRead) })
  }
  tokenRows.push({ label: t('dashReceiptCacheRate'), value: percent(input.cacheRate) })

  return {
    title,
    tagline: t('dashReceiptTagline'),
    meta,
    totalLabel: t('dashReceiptTotal'),
    total: money(input.costMicros),
    totalNote: t('dashReceiptPriceBasis', { currency: currencyCode() }),
    summary,
    itemsHeader: [t('dashReceiptItemsName'), t('dashReceiptItemsQty'), t('dashReceiptItemsAmount')],
    keys: input.keys.map(line),
    placeholder,
    tokens: tokenRows,
    footer: REPOSITORY,
  }
}

/**
 * The paper's stylesheet.
 *
 * It is a string rather than a stylesheet import because two documents read it: the page, which
 * shows the receipt, and the standalone SVG the receipt is rasterised from when it is copied or
 * exported. One sheet for both is what makes the picture the reader shares exactly the receipt
 * they looked at. A foreignObject picture cannot reach the page's own sheet, so the paper's face
 * is written here by value, as the device's monospace stack - never Sepia's self-hosted webfont.
 *
 * The paper keeps its own fixed colours in both themes, the way a slip of paper is the same colour
 * whatever room it is read in.
 */
export const RECEIPT_CSS = `
.ov-receipt-paper {
  --paper: #f6f4ef;
  --ink: #1c1c1e;
  --ink-2: #4b4b50;
  --muted: #6b6964;
  --rule: rgba(28, 28, 30, 0.22);
  --up: #b4462f;
  --down: #2f7a4a;
  position: relative;
  box-sizing: border-box;
  width: 400px;
  max-width: 100%;
  padding: 36px 30px 34px;
  background: var(--paper);
  color: var(--ink);
  font-family: ui-monospace, 'SF Mono', Menlo, Consolas, 'Liberation Mono', monospace;
  font-size: 13px;
  line-height: 1.6;
  font-variant-numeric: tabular-nums;
  text-align: left;
  -webkit-font-smoothing: antialiased;
}
/* The torn foot: a row of small teeth in the paper's colour, hung below its last line. */
.ov-receipt-paper::after {
  content: "";
  position: absolute;
  inset: 100% 0 auto;
  height: 7px;
  background: conic-gradient(from -45deg at bottom, var(--paper) 90deg, transparent 0) 0 0 / 14px 7px repeat-x;
}
.ov-receipt-paper * { box-sizing: border-box; margin: 0; padding: 0; }

.ov-receipt-head { display: flex; flex-direction: column; align-items: center; gap: 10px; text-align: center; }
.ov-receipt-logo { display: block; height: 17px; width: auto; }
/* The console sets its headings in a display face; the slip's title stays in the paper's own. */
.ov-receipt-title { margin-top: 6px; font-family: inherit; font-size: 26px; font-weight: 700; line-height: 1.2; letter-spacing: 0.08em; text-wrap: wrap; }
.ov-receipt-tagline { color: var(--muted); font-size: 12px; }

.ov-receipt-rule { margin: 16px 0; border: 0; border-top: 1px dashed var(--rule); }

.ov-receipt-rows { display: flex; flex-direction: column; gap: 3px; }
.ov-receipt-row { display: flex; align-items: baseline; justify-content: space-between; gap: 16px; }
.ov-receipt-row dt { flex: none; color: var(--ink-2); }
.ov-receipt-row dd { min-width: 0; text-align: right; overflow-wrap: anywhere; }
.ov-receipt-row.is-muted dd { color: var(--muted); }
.ov-receipt-row.is-up dd { color: var(--up); }
.ov-receipt-row.is-down dd { color: var(--down); }

.ov-receipt-total { display: flex; flex-direction: column; align-items: center; gap: 6px; padding: 4px 0; text-align: center; }
.ov-receipt-total-label { color: var(--ink-2); font-size: 12px; letter-spacing: 0.16em; }
.ov-receipt-total-value { font-size: 46px; font-weight: 700; line-height: 1.1; letter-spacing: -0.01em; }
.ov-receipt-total-note { color: var(--muted); font-size: 12px; letter-spacing: 0.04em; }

.ov-receipt-items { display: flex; flex-direction: column; }
.ov-receipt-line {
  display: grid;
  /* Requests and cost shrink-wrap to their content: the fixed 52px/84px
     columns overlapped when a long request count met a wide amount (#581).
     The name column keeps minmax(0,1fr) so it, not the numbers, gives way. */
  grid-template-columns: minmax(0, 1fr) max-content max-content;
  column-gap: 12px;
  align-items: baseline;
}
.ov-receipt-line > :not(:first-child) { text-align: right; white-space: nowrap; }
.ov-receipt-line-name { display: flex; align-items: center; gap: 8px; min-width: 0; }
.ov-receipt-line-name > span:last-child { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.ov-receipt-items-head { margin-bottom: 6px; color: var(--muted); font-size: 12px; letter-spacing: 0.04em; }
.ov-receipt-key { margin-top: 10px; font-weight: 700; }
.ov-receipt-key > :nth-child(2) { color: var(--ink-2); font-weight: 400; }
.ov-receipt-key-detail { margin: -2px 0 2px; color: var(--muted); font-size: 12px; }
.ov-receipt-model { padding-left: 14px; color: var(--ink-2); font-size: 12px; line-height: 1.75; }
.ov-receipt-model > :nth-child(2) { color: var(--muted); }
.ov-receipt-line.is-muted, .ov-receipt-line.is-muted > * { color: var(--muted); }
.ov-receipt-mark { display: inline-block; flex: none; width: 13px; height: 13px; }
.ov-receipt-mark.is-blank { display: inline-flex; align-items: center; justify-content: center; }
.ov-receipt-mark.is-blank::before { content: ""; width: 4px; height: 4px; border-radius: 50%; background: var(--muted); }
.ov-receipt-placeholder { padding: 14px 0 4px; color: var(--muted); text-align: center; }

.ov-receipt-foot { display: flex; align-items: center; justify-content: center; gap: 6px; color: var(--muted); font-size: 12px; }
`
