// The six KPI tiles of the Overview board. Ported from Oh-My-CPA
// apps/web/src/features/dashboard/DashboardPage.tsx (its six `isMetric`
// widgets and `KpiDelta`).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { ArrowDown, ArrowUp, ChevronRight, Receipt } from 'lucide-react'
import type { ReactNode } from 'react'
import { useLocale, useTranslation } from '../workspace'
import { chartTimeLabel } from '../analytics'
import { formatCostMicros, formatCount } from '../usage'
import {
  changeTrend,
  costCaption,
  formatChange,
  formatFull,
  formatPercent,
  formatPerRequest,
  formatRateCompact,
  formatRateExact,
  formatTokensCompact,
  successRateTone,
  type Change,
  type TrendPoint,
} from '../overview-dashboard'
import { Sparkline } from './Sparkline'
import { InfoTip } from './UI'

export type TileId = 'requests' | 'tokens' | 'rpm' | 'tpm' | 'cache_rate' | 'cost'

export type TileData = {
  loading: boolean
  period: string
  /** The window's bucket width in seconds, from the response echo; drives the axis label style. */
  bucketSeconds?: number
  requests: number
  successful: number
  /** Terminal failures only: pending/routing and cancelled requests are excluded. */
  failed: number
  /** Token detail; null until the usage read lands. */
  tokens: { total: number; input: number; output: number; cacheRead: number; reasoning: number } | null
  costMicros: number
  /** Requests served by a priced channel; null when the gateway reports no coverage. */
  pricedRequests: number | null
  rpm: number | null
  tpm: number | null
  cacheRate: number | null
  points: TrendPoint[]
  bucketMinutes: number
  /** Comparison against the previous window; null when the comparison is off or unavailable. */
  deltas: { requests: Change; tokens: Change; cost: Change } | null
  /** The previous window's readings and bounds, for the delta's tooltip. */
  previous: { requests: number; tokens: number; costMicros: number; from: number; to: number } | null
}

// Cache rate sits in a narrow band, so its sparkline fits that band; a token-heavy bucket counts
// for more than a stray request, and 10 points is the least it zooms to.
const CACHE_RATE_FIT = { minSpan: 10, floor: 0, ceiling: 100 }

function Delta({ change, previous, format, tip }: { change: Change; previous: number | null; format: (value: number) => string; tip: string }) {
  const t = useTranslation()
  if (change.kind === 'none') return null
  const text = change.kind === 'change' ? formatChange(change.change) : null
  const trend = changeTrend(change)
  return (
    <span className={`ov-delta${trend ? ` is-${trend}` : ''}`} title={tip} tabIndex={0}>
      {change.kind === 'new' ? (
        <span className="ov-delta-new">{t('dashChangeNew')}</span>
      ) : change.kind === 'change' && text !== null ? (
        <>
          {trend === 'up' && <ArrowUp size={11} aria-hidden="true" />}
          {trend === 'down' && <ArrowDown size={11} aria-hidden="true" />}
          {change.change === 0 ? (
            <span>{text}</span>
          ) : (
            <>
              <span aria-hidden="true">{text.replace(/^[+−]/, '')}</span>
              <span className="sr-only">{text}</span>
            </>
          )}
        </>
      ) : null}
      {previous !== null && <span className="sr-only">, {t('dashChangeWas', { value: format(previous) })}</span>}
    </span>
  )
}

function TileLink({ onClick, icon, children }: { onClick: () => void; icon?: ReactNode; children: ReactNode }) {
  return (
    <button type="button" className="ov-tile-link" onClick={onClick}>
      {icon}
      {children}
      <ChevronRight size={12} aria-hidden="true" />
    </button>
  )
}

function Tile({ label, tip, link, children }: { label: string; tip?: string; link?: ReactNode; children: ReactNode }) {
  return (
    <section className="ov-tile ov-kpi">
      <div className="ov-tile-body">
        <div className="ov-tile-head">
          <div className="ov-tile-label">
            {label}
            {tip && <InfoTip text={tip} />}
          </div>
          {link}
        </div>
        {children}
      </div>
    </section>
  )
}

function TileSkeleton({ wide }: { wide: boolean }) {
  return (
    <section className="ov-tile ov-kpi" aria-hidden="true">
      <div className="ov-tile-body">
        <span className="ov-skeleton is-label" />
        <span className="ov-skeleton is-value" />
        <span className="ov-skeleton is-caption" />
        <span className={`ov-skeleton is-spark${wide ? '' : ' is-short'}`} />
      </div>
    </section>
  )
}

export function OverviewTile({
  id,
  data,
  onOpenRequests,
  onOpenReceipt,
}: {
  id: TileId
  data: TileData
  onOpenRequests: () => void
  onOpenReceipt: () => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  if (data.loading) return <TileSkeleton wide={id === 'requests' || id === 'tokens'} />
  const count = (value: number) => formatCount(value, locale)
  const at = (point: TrendPoint) => Date.parse(point.time)
  const time = (ms: number) => chartTimeLabel(new Date(ms).toISOString(), data.period, locale, undefined, data.bucketSeconds)
  const stamp = (ms: number) =>
    new Date(ms).toLocaleString(locale, { month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit', hour12: false })
  const tip = data.previous ? t('dashCompareTip', { from: stamp(data.previous.from), to: stamp(data.previous.to) }) : ''
  const failed = Math.max(0, data.failed)
  const rate = data.requests > 0 ? data.successful / data.requests : null

  switch (id) {
    case 'requests':
      return (
        <Tile label={t('dashTotalRequests')} link={<TileLink onClick={onOpenRequests}>{t('requests')}</TileLink>}>
          <div className="ov-tile-value">
            {count(data.requests)}
            {data.deltas && <Delta change={data.deltas.requests} previous={data.previous?.requests ?? null} format={count} tip={tip} />}
          </div>
          <div className="ov-tile-caption">
            <span className="ov-tile-rate">
              <i className={`ov-pip is-${successRateTone(rate)}`} />
              {t('dashSuccessRateShort')} <b>{formatPercent(rate)}</b>
            </span>
            <span className="ov-tile-split">
              <span>{t('dashSuccessLabel')} <b>{count(data.successful)}</b></span>
              <span className={failed > 0 ? 'is-danger' : 'is-zero'}>
                {t('dashFailureLabel')} <b>{count(failed)}</b>
              </span>
            </span>
          </div>
          <Sparkline
            ariaLabel={t('dashTotalRequests')}
            samples={data.points.map((point) => ({ t: at(point), value: point.requests }))}
            tone="accent"
            height={64}
            label={time}
            format={(value) => `${formatFull(value)} ${t('dashUnitRequests')}`}
          />
        </Tile>
      )
    case 'tokens':
      return (
        <Tile label={t('dashTotalTokens')}>
          <div className="ov-tile-value" title={data.tokens ? formatFull(data.tokens.total) : undefined}>
            {data.tokens ? formatTokensCompact(data.tokens.total) : '—'}
            {data.deltas && data.tokens && <Delta change={data.deltas.tokens} previous={data.previous?.tokens ?? null} format={formatTokensCompact} tip={tip} />}
          </div>
          <div className="ov-tile-caption">
            {data.tokens ? (
              <>
                <span>{t('dashTokensInput')} <b title={formatFull(data.tokens.input)}>{formatTokensCompact(data.tokens.input)}</b></span>
                <span>{t('dashTokensOutput')} <b title={formatFull(data.tokens.output)}>{formatTokensCompact(data.tokens.output)}</b></span>
                <span>{t('dashTokensCacheRead')} <b title={formatFull(data.tokens.cacheRead)}>{formatTokensCompact(data.tokens.cacheRead)}</b></span>
                {data.tokens.reasoning > 0 && (
                  <span>{t('dashTokensReasoning')} <b title={formatFull(data.tokens.reasoning)}>{formatTokensCompact(data.tokens.reasoning)}</b></span>
                )}
              </>
            ) : (
              <span>{t('loading')}</span>
            )}
          </div>
          <Sparkline
            ariaLabel={t('dashTotalTokens')}
            samples={data.points.map((point) => ({ t: at(point), value: point.tokens }))}
            tone="accent"
            height={64}
            label={time}
            format={(value) => `${formatTokensCompact(value)} ${t('dashUnitTokens')}`}
          />
        </Tile>
      )
    case 'rpm':
      return (
        <Tile label={t('dashRpm')}>
          <div className="ov-tile-value">{formatRateExact(data.rpm)}</div>
          <div className="ov-tile-caption">
            <span>{t('dashTotalRequests')} <b>{count(data.requests)}</b></span>
          </div>
          <Sparkline
            ariaLabel={t('dashRpm')}
            samples={data.points.map((point) => ({ t: at(point), value: point.requests / data.bucketMinutes }))}
            tone="success"
            height={44}
            label={time}
            format={(value) => `${formatRateExact(value)} ${t('dashUnitRequestsPerMin')}`}
          />
        </Tile>
      )
    case 'tpm':
      return (
        <Tile label={t('dashTpm')}>
          <div className="ov-tile-value">{formatRateCompact(data.tpm)}</div>
          <div className="ov-tile-caption">
            <span>{t('dashTotalTokens')} <b>{data.tokens ? formatTokensCompact(data.tokens.total) : '—'}</b></span>
          </div>
          <Sparkline
            ariaLabel={t('dashTpm')}
            samples={data.points.map((point) => ({ t: at(point), value: point.tokens / data.bucketMinutes }))}
            tone="warn"
            height={44}
            label={time}
            format={(value) => `${formatRateCompact(value)} ${t('dashUnitTokensPerMin')}`}
          />
        </Tile>
      )
    case 'cache_rate':
      return (
        <Tile label={t('dashCacheRate')} tip={t('dashCacheRateHint')}>
          <div className="ov-tile-value">{formatPercent(data.cacheRate)}</div>
          <div className="ov-tile-caption">
            <span>{t('dashTokensCacheRead')} <b>{data.tokens ? formatTokensCompact(data.tokens.cacheRead) : '—'}</b></span>
            <span>{t('dashTokensInput')} <b>{data.tokens ? formatTokensCompact(data.tokens.input) : '—'}</b></span>
          </div>
          <Sparkline
            ariaLabel={t('dashCacheRate')}
            samples={data.points.map((point) => ({ t: at(point), value: point.input > 0 ? (point.cacheRead / point.input) * 100 : null, weight: point.input }))}
            tone="neutral"
            height={44}
            fit={CACHE_RATE_FIT}
            label={time}
            format={(value) => formatPercent(value / 100)}
          />
        </Tile>
      )
    case 'cost': {
      const caption = costCaption(data.costMicros, data.requests, data.pricedRequests)
      return (
        <Tile
          label={t('dashTotalCost')}
          tip={t('dashCostHint')}
          link={<TileLink onClick={onOpenReceipt} icon={<Receipt size={12} aria-hidden="true" />}>{t('dashReceiptOpen')}</TileLink>}
        >
          <div className="ov-tile-value">
            {formatCostMicros(data.costMicros)}
            {data.deltas && <Delta change={data.deltas.cost} previous={data.previous?.costMicros ?? null} format={formatCostMicros} tip={tip} />}
          </div>
          <div className="ov-tile-caption">
            {caption.kind === 'per_request' ? (
              <>
                <span>{t('dashCostPerRequest')} <b>{formatPerRequest(caption.perRequestMicros)}</b></span>
                {caption.priced !== null && (
                  <span>{t('dashCostPricedCount', { priced: caption.priced, total: caption.total })}</span>
                )}
              </>
            ) : caption.kind === 'partial' ? (
              <span
                className="ov-caption-note"
                tabIndex={0}
                title={t('dashCostPartialNote', { unpriced: caption.total - caption.priced, total: caption.total })}
              >
                {t('dashCostPartial')} · {t('dashCostPricedCount', { priced: caption.priced, total: caption.total })}
              </span>
            ) : caption.kind === 'unpriced' ? (
              <span className="ov-caption-note" tabIndex={0} title={t('dashCostPlaceholderNote')}>
                {t('dashCostNoPrices')}
              </span>
            ) : (
              <span>{t('dashCostNoPricedRequests')}</span>
            )}
          </div>
          <Sparkline
            ariaLabel={t('dashTotalCost')}
            samples={data.points.map((point) => ({ t: at(point), value: point.costMicros / 1_000_000 }))}
            tone="neutral"
            height={44}
            label={time}
            format={(value) => formatCostMicros(Math.round(value * 1_000_000))}
          />
        </Tile>
      )
    }
  }
}
