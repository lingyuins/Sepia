import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  ArrowDownToLine,
  ArrowLeftRight,
  ArrowUpFromLine,
  Calendar,
  CloudDownload,
  CloudUpload,
  RefreshCw,
  Server,
  type LucideIcon,
} from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { api, cachedApi } from '../api'
import { analyticsPeriodLabelKey, chartTimeLabel } from '../analytics'
import { createPoll } from '../polling'
import { formatShare, shareOf } from '../usage'
import type { TranslationKey } from '../i18n'
import {
  formatBytes,
  formatRate,
  rankingTotal,
  trafficDirectionMeta,
  trafficDirections,
  trafficPeriods,
  trafficSeriesGrid,
  type TrafficDirection,
  type TrafficLiveResponse,
  type TrafficPeriod,
  type TrafficResponse,
  type TrafficScope,
} from '../traffic'
import { InfoTip, SectionHeading, StatusDot } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { Sparkline } from '../components/Sparkline'
import { LazyDimensionChart } from '../components/LazyChart'
import type { DimensionPoint, DimensionSeries } from '../components/DimensionChart'

const LIVE_POLL_MS = 5_000
const RANKING_PREVIEW = 10

const directionIcons: Record<TrafficDirection, LucideIcon> = {
  from_client: ArrowDownToLine,
  to_client: ArrowUpFromLine,
  from_upstream: CloudDownload,
  to_upstream: CloudUpload,
}

const scopeLabelKeys: Record<TrafficScope, TranslationKey> = {
  business: 'trafficBusiness',
  system: 'trafficSystem',
}

// Traffic is the byte-level sibling of the usage analytics: the same windowed
// rollup read, four direction KPIs with the live five-second rate, one
// multi-series chart and (business only) the key/provider byte rankings.
export function TrafficView() {
  const t = useTranslation()
  const locale = useLocale()
  const [scope, setScope] = useState<TrafficScope>('business')
  const [period, setPeriod] = useState<TrafficPeriod>('24 hours')
  const [data, setData] = useState<TrafficResponse | null>(null)
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [live, setLive] = useState<TrafficLiveResponse | null>(null)
  const [showAllKeys, setShowAllKeys] = useState(false)
  const [showAllProviders, setShowAllProviders] = useState(false)
  const sequence = useRef(0)

  const load = useCallback(async () => {
    const current = ++sequence.current
    setState('loading')
    try {
      const result = await cachedApi<TrafficResponse>(
        `/api/v1/traffic?period=${encodeURIComponent(period)}&scope=${scope}`,
        (cached) => {
          if (current !== sequence.current) return
          setData(cached)
          setState('ready')
        },
      )
      if (current !== sequence.current) return
      setData(result)
      setState('ready')
    } catch {
      if (current === sequence.current) setState('error')
    }
  }, [period, scope])

  useEffect(() => {
    setData(null)
    void load()
    return () => { ++sequence.current }
  }, [load])

  // The live lane only feeds the rate labels: both scopes arrive in one poll,
  // so switching scope never re-reads the window for a rate. Nothing polls
  // while the tab is hidden; returning to it refreshes at once.
  useEffect(() => {
    const reader = createPoll<TrafficLiveResponse>(
      (options) => api<TrafficLiveResponse>('/api/v1/traffic/live', options),
      (value) => setLive(value),
      () => {},
    )
    const poll = () => {
      if (document.visibilityState === 'visible') void reader.poll()
    }
    const onVisibility = () => {
      if (document.visibilityState === 'visible') void reader.refresh()
    }
    poll()
    const timer = setInterval(poll, LIVE_POLL_MS)
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      reader.invalidate()
      clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [])

  const bucketSeconds = data?.window.bucket_seconds
  const grid = useMemo(
    () => trafficSeriesGrid(period, data?.series, new Date(), data?.window),
    [period, data],
  )
  const timeLabel = useCallback(
    (ms: number) => chartTimeLabel(new Date(ms).toISOString(), period, locale, undefined, bucketSeconds),
    [period, locale, bucketSeconds],
  )
  const chartData = useMemo(() => grid.map((point) => {
    const row: DimensionPoint = { time: timeLabel(Date.parse(point.time)) }
    for (const direction of trafficDirections) row[direction] = point[direction]
    return row
  }), [grid, timeLabel])
  const chartSeries: DimensionSeries[] = trafficDirections.map((direction) => ({
    key: direction,
    name: t(trafficDirectionMeta[direction].labelKey),
    color: trafficDirectionMeta[direction].color,
  }))

  const totals = data?.totals
  const rates = live?.[scope]?.rates ?? data?.rates ?? null
  const totalBytes = totals
    ? trafficDirections.reduce((sum, direction) => sum + totals[direction], 0)
    : 0
  const isEmpty = state === 'ready' && (grid.length === 0 || totalBytes === 0)

  return (
    <>
      <SectionHeading
        eyebrow={t('traffic')}
        title={t('traffic')}
        description={t('trafficSubtitle')}
        action={
          <button type="button" className="button" onClick={() => void load()}>
            <RefreshCw size={15} />
            {t('refresh')}
          </button>
        }
      />

      <div className="toolbar-row glass-panel traffic-toolbar">
        <div className="analytics-tabs" role="group" aria-label={t('trafficScope')}>
          <button
            type="button"
            className={scope === 'business' ? 'active' : ''}
            aria-pressed={scope === 'business'}
            onClick={() => setScope('business')}
          >
            <ArrowLeftRight size={15} />
            {t('trafficBusiness')}
          </button>
          <button
            type="button"
            className={scope === 'system' ? 'active' : ''}
            aria-pressed={scope === 'system'}
            onClick={() => setScope('system')}
          >
            <Server size={15} />
            {t('trafficSystem')}
          </button>
        </div>
        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<Calendar size={13} />}
          label={t('usagePeriod')}
          value={period}
          options={trafficPeriods.map((item) => ({
            value: item,
            label: t(analyticsPeriodLabelKey(item)),
          }))}
          onChange={(value) => setPeriod(value as TrafficPeriod)}
        />
      </div>
      <p className="setting-note traffic-note">{t('trafficMeasureNote')}</p>

      <div className="traffic-kpis">
        {trafficDirections.map((direction) => {
          const meta = trafficDirectionMeta[direction]
          const Icon = directionIcons[direction]
          const rate = rates?.[direction]
          return (
            <section className="ov-tile ov-kpi traffic-kpi" key={direction}>
              <div className="ov-tile-body">
                <div className="ov-tile-head">
                  <div className="ov-tile-label">
                    <Icon size={14} aria-hidden="true" />
                    {t(meta.labelKey)}
                  </div>
                </div>
                <div className="ov-tile-value">{totals ? formatBytes(totals[direction], locale) : '—'}</div>
                <div className="ov-tile-caption">
                  <span className="ov-tile-rate">
                    <StatusDot />
                    {t('trafficLiveRate')} <b>{rate === undefined ? '—' : formatRate(rate, locale)}</b>
                  </span>
                </div>
                <Sparkline
                  ariaLabel={t(meta.labelKey)}
                  samples={data ? grid.map((point) => ({ t: Date.parse(point.time), value: point[direction] })) : []}
                  tone={meta.tone}
                  height={44}
                  label={timeLabel}
                  format={(value) => formatBytes(value, locale)}
                />
              </div>
            </section>
          )
        })}
      </div>

      <section className="chart-panel glass-panel traffic-chart-panel">
        <div className="panel-heading">
          <div>
            <h3>
              {data && data.window.bucket_seconds > 3600 ? t('trafficDaily') : t('trafficHourly')}
              <InfoTip text={t('trafficChartNote')} />
            </h3>
            <p>{t(analyticsPeriodLabelKey(period))} · {t(scopeLabelKeys[scope])}</p>
          </div>
          <span className="chart-unit">{t('trafficBytes')}</span>
        </div>
        {state === 'error' ? (
          <div className="empty-state">
            <p>{t('trafficLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : !data ? (
          <div className="empty-state">{t('loading')}</div>
        ) : isEmpty ? (
          <div className="empty-state">{t('trafficEmpty')}</div>
        ) : (
          <>
            <div className="traffic-legend" role="list" aria-label={t('trafficDirectionsLegend')}>
              {chartSeries.map((item) => (
                <span key={item.key} role="listitem">
                  <i style={{ background: item.color }} />
                  {item.name}
                </span>
              ))}
            </div>
            <div className="traffic-chart tall">
              <LazyDimensionChart
                data={chartData}
                series={chartSeries}
                stacked={false}
                formatValue={(value) => formatBytes(value, locale)}
                margin={{ top: 8, right: 8, left: 0, bottom: 0 }}
              />
            </div>
          </>
        )}
      </section>

      {scope === 'business' && data && state !== 'error' && (
        <div className="traffic-rankings">
          <RankingCard
            title={t('trafficKeyRanking')}
            rows={data.keys}
            locale={locale}
            showAll={showAllKeys}
            onToggle={() => setShowAllKeys(!showAllKeys)}
          />
          <RankingCard
            title={t('trafficProviderRanking')}
            rows={data.providers}
            locale={locale}
            showAll={showAllProviders}
            onToggle={() => setShowAllProviders(!showAllProviders)}
          />
        </div>
      )}
    </>
  )
}

// One byte ranking: the period total in the subtitle, share bars against that
// whole total (never just the preview), the same rows the Ranking page uses.
function RankingCard({
  title,
  rows,
  locale,
  showAll,
  onToggle,
}: {
  title: string
  rows: readonly { name: string; bytes: number }[]
  locale: string
  showAll: boolean
  onToggle: () => void
}) {
  const t = useTranslation()
  const total = rankingTotal(rows)
  const visible = showAll ? rows : rows.slice(0, RANKING_PREVIEW)
  return (
    <section className="settings-card glass-panel traffic-ranking">
      <div className="panel-heading">
        <div>
          <h3>{title}</h3>
          <p>{t('usageTotals')} · {formatBytes(total, locale)}</p>
        </div>
      </div>
      {rows.length === 0 ? (
        <div className="empty-state">{t('trafficEmpty')}</div>
      ) : (
        <ol className="ranking-list">
          {visible.map((row, index) => {
            const share = shareOf(row.bytes, total)
            return (
              <li className="ranking-row" key={`${row.name}-${index}`}>
                <span className="ranking-rank tabular">{index + 1}</span>
                <div className="ranking-main">
                  <div className="ranking-head">
                    <code className="mono" title={row.name}>{row.name}</code>
                    <span className="tabular">{formatBytes(row.bytes, locale)}</span>
                  </div>
                  <div className="ranking-bar">
                    <i style={{ width: `${Math.max((share ?? 0) * 100, (share ?? 0) > 0 ? 2 : 0)}%` }} />
                  </div>
                </div>
                <span className="ranking-share tabular">{formatShare(share)}</span>
              </li>
            )
          })}
        </ol>
      )}
      {rows.length > RANKING_PREVIEW && (
        <div className="provider-table-foot">
          <button type="button" className="text-button" onClick={onToggle}>
            {showAll ? t('collapseRoutes') : t('rankingShowAll', { count: rows.length })}
          </button>
        </div>
      )}
    </section>
  )
}