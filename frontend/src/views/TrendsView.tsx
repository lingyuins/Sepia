import { useEffect, useState } from 'react'
import { ArrowDownRight, ArrowUpDown, ChevronDown, Coins, Gauge, Layers, Layers3, Route } from 'lucide-react'
import { useWorkspace, useTranslation, useLocale } from '../workspace'
import { api } from '../api'
import { chartTimeLabel, analyticsPeriodLabelKey, analyticsPeriods, modelPerformanceRows, rankProviderTraffic, rankRoutePerformance, routeAggregate, type AnalyticsPeriod } from '../analytics'
import { analyticsTrendBuckets, heatmapBuckets } from '../overview-heatmap'
import { providerGroupMetrics } from '../overview-dashboard'
import type { TranslationKey } from '../i18n'
import { formatShare, usageSeriesValue, type UsageDimension, type UsageSeriesResponse, type UsageSeriesRow } from '../usage'
import { routeDisplayCandidates } from '../route-display'
import { InfoTip, ProviderCell, SectionHeading } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { strategyLabelKey } from '../route-strategy'
import { LazyCategoryBars, LazyDimensionChart, LazyProviderPie, LazyTrafficChart } from '../components/LazyChart'
import type { DimensionPoint, DimensionSeries } from '../components/DimensionChart'

type TrendMetric = 'requests' | 'tokens' | 'cost'

const dimensionLabelKeys: Record<UsageDimension, TranslationKey> = {
  key: 'usageKey',
  model: 'usageModel',
  upstream_model: 'usageUpstreamModel',
  provider: 'usageProvider',
  route: 'usageRoute',
  client: 'usageClient',
}

const trendMetricLabelKeys: Record<TrendMetric, TranslationKey> = {
  requests: 'requestCount',
  tokens: 'tokens',
  cost: 'cost',
}

const PROVIDER_PREVIEW = 8

// The stacked trend plots dollars: `usageSeriesValue` reports cost in micros,
// which would draw the series six orders of magnitude above the axis labels.
// Both accumulations (the top-label ranking and the per-bucket points) must use
// this same value or the ranking would disagree with the bars.
const trendValue = (row: UsageSeriesRow, metric: TrendMetric) =>
  usageSeriesValue(row, metric) / (metric === 'cost' ? 1_000_000 : 1)

export function TrendsView() {
  const { providers, routes, channelGroups, analytics, refresh, notify } =
    useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const [period, setPeriod] = useState('30 days')
  const [metric, setMetric] = useState('Requests')
  const [showAllRoutes, setShowAllRoutes] = useState(false)
  const [showAllProviders, setShowAllProviders] = useState(false)
  const [dimension, setDimension] = useState<UsageDimension>('provider')
  const [trendMetric, setTrendMetric] = useState<TrendMetric>('requests')
  const [seriesState, setSeriesState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [seriesRows, setSeriesRows] = useState<UsageSeriesResponse['series']>([])
  const [seriesWindow, setSeriesWindow] = useState<UsageSeriesResponse['window']>(undefined)
  const [seriesAttempt, setSeriesAttempt] = useState(0)
  const periodLabel = t(analyticsPeriodLabelKey(period))

  // Aggregate cards read only the analytics domain; never refetch the shared
  // request list with a narrower period — that would silently shrink the
  // Requests page's period-independent history.
  useEffect(() => {
    refresh('30 days', ['analytics']).catch((cause) =>
      notify(cause instanceof Error ? cause.message : String(cause)),
    )
  }, [])

  // The per-dimension trend reads its own series endpoint because the analytics
  // window has no per-label buckets. `analytics.requests` is a dependency so a
  // shared refresh (period switch or SSE tick) reloads the stack too.
  useEffect(() => {
    let cancelled = false
    setSeriesState('loading')
    api<UsageSeriesResponse>(
      `/api/v1/usage/series?period=${encodeURIComponent(period)}&group_by=${dimension}`,
    )
      .then((response) => {
        if (cancelled) return
        setSeriesRows(response.series ?? [])
        setSeriesWindow(response.window)
        setSeriesState('ready')
      })
      .catch(() => {
        if (cancelled) return
        setSeriesRows([])
        setSeriesWindow(undefined)
        setSeriesState('error')
      })
    return () => {
      cancelled = true
    }
  }, [period, dimension, seriesAttempt, analytics.requests])

  const data = analyticsTrendBuckets(period, analytics.series, new Date(), analytics.window).map((point) => ({
    ...point,
    time: chartTimeLabel(point.time, period, locale, undefined, analytics.window?.bucket_seconds),
    cost: point.cost_micros / 1_000_000,
    latency: point.latency_ms === undefined ? undefined : Math.round(point.latency_ms),
  }))

  const colors = [
    'var(--chart-accent)',
    'var(--chart-series-2)',
    'var(--chart-series-3)',
    'var(--chart-series-4)',
  ]

  const rankedProviders = rankProviderTraffic(providers)
  const visibleProviders = showAllProviders ? rankedProviders : rankedProviders.slice(0, PROVIDER_PREVIEW)
  const providerData = rankedProviders.map(({ provider, share }, index) => ({
    id: provider.id,
    name: provider.name,
    value: share ?? 0,
    color: share ? colors[index % colors.length] : 'var(--border-strong)',
  }))
  const activeProviders = providerData.filter((row) => row.value > 0)

  const groupLabel = (id: string) =>
    id === 'official'
      ? t('officialChannels')
      : id === 'free'
        ? t('freeChannels')
        : id === 'team'
          ? t('teamChannels')
          : channelGroups.find((group) => group.id === id)?.name || t('noGroup')

  const groupTotals = channelGroups.map((group, index) => {
    const members = providers.filter((provider) => provider.group === group.id)
    const metrics = providerGroupMetrics(members.map((provider) => provider.id), analytics.by_provider)
    return {
      id: group.id,
      name: groupLabel(group.id),
      color: colors[index % colors.length],
      requests: metrics.requests,
      providerCount: members.length,
      models: members.reduce((sum, provider) => sum + provider.models, 0),
      latency: metrics.latency === null ? '—' : Math.round(metrics.latency),
      success: metrics.success === null ? '—' : `${(metrics.success * 100).toFixed(2)}%`,
    }
  })

  const totalGroupRequests = groupTotals.reduce((sum, group) => sum + group.requests, 0)
  const groupData = groupTotals
    .map((group) => ({
      ...group,
      share: totalGroupRequests ? (group.requests / totalGroupRequests) * 100 : 0,
    }))
    .sort((a, b) => b.requests - a.requests)

  const strategyLabel = (value: string) => t(strategyLabelKey(value))
  const routeTotals = routes.map((route, index) => {
    const candidates = routeDisplayCandidates(route)
    const metrics = routeAggregate(analytics.by_route, route.slug ?? '')
    const name = route.name || route.slug || `Route ${route.id}`
    return {
      id: route.id,
      name,
      chartName: name.length > 20 ? `${name.slice(0, 18)}…` : name,
      color: colors[index % colors.length],
      ...metrics,
      candidateCount: candidates.length,
      strategy: strategyLabel(route.strategy),
    }
  })

  const totalRouteRequests = routeTotals.reduce((sum, route) => sum + route.requests, 0)
  const routePerformance = rankRoutePerformance(
    routeTotals.map((route) => ({
      ...route,
      share: totalRouteRequests ? (route.requests / totalRouteRequests) * 100 : 0,
    })),
  )
  const routeData = routePerformance.ranked
  const visibleRouteData = showAllRoutes ? routeData : routePerformance.top

  const modelData = modelPerformanceRows(analytics.by_model)

  // Stacked per-dimension trend: the series endpoint emits one row per bucket
  // and label, so the grid is rebuilt contiguous here and absent labels count
  // as 0. Only the six heaviest labels stay separate; the tail shares `other`.
  const trendBuckets = heatmapBuckets(
    period as AnalyticsPeriod,
    seriesRows.map((row) => ({ time: row.time, requests: row.requests })),
    new Date(),
    undefined,
    seriesWindow,
  )
  const trendTotals = new Map<string, number>()
  for (const row of seriesRows) {
    const label = row[dimension] ?? ''
    trendTotals.set(label, (trendTotals.get(label) ?? 0) + trendValue(row, trendMetric))
  }
  const trendTop = [...trendTotals.entries()]
    .sort((a, b) => b[1] - a[1])
    .slice(0, 6)
  const trendKeys = new Map(trendTop.map(([label], index) => [label, `s${index}`]))
  const hasOther = trendTotals.size > trendTop.length
  const trendSeries: DimensionSeries[] = trendTop.map(([label], index) => ({
    key: `s${index}`,
    name: label || (dimension === 'client' ? t('usageClientUnknown') : '—'),
    color: colors[index % colors.length],
  }))
  if (hasOther) {
    trendSeries.push({
      key: 'other',
      name: t('seriesOther'),
      color: colors[trendTop.length % colors.length],
    })
  }
  const trendRowsByTime = new Map<string, UsageSeriesResponse['series']>()
  for (const row of seriesRows) {
    const list = trendRowsByTime.get(row.time)
    if (list) list.push(row)
    else trendRowsByTime.set(row.time, [row])
  }
  const trendPoints: DimensionPoint[] = trendBuckets.map((bucket) => {
    const point: DimensionPoint = { time: chartTimeLabel(bucket.time, period, locale) }
    for (const item of trendSeries) point[item.key] = 0
    for (const row of trendRowsByTime.get(bucket.time) ?? []) {
      const key = trendKeys.get(row[dimension] ?? '') ?? (hasOther ? 'other' : null)
      if (!key) continue
      point[key] = (point[key] as number) + trendValue(row, trendMetric)
    }
    return point
  })
  const trendInterval = Math.max(0, Math.ceil(trendBuckets.length / 8) - 1)

  return (
    <>
      <SectionHeading
        eyebrow={t('trends')}
        title={t('trends')}
        description={t('trendsSubtitle')}
        action={
          <div className="segmented">
            {analyticsPeriods.map((item) => (
              <button
                type="button"
                key={item}
                className={period === item ? 'active' : ''}
                aria-pressed={period === item}
                onClick={() => {
                  setPeriod(item)
                  refresh(item, ['analytics']).catch((cause) =>
                    notify(cause instanceof Error ? cause.message : String(cause)),
                  )
                }}
              >
                {t(analyticsPeriodLabelKey(item))}
              </button>
            ))}
          </div>
        }
      />

      <dl className="analytics-highlight glass-panel tabular">
        <div>
          <dt>{t('totalRequests')}</dt>
          <dd>{analytics.requests.toLocaleString(locale)}</dd>
        </div>
        <div>
          <dt>{t('successful')}</dt>
          <dd>{analytics.successful.toLocaleString(locale)}</dd>
        </div>
        <div>
          <dt>{t('totalCost')} <InfoTip text={t('costDescription')} /></dt>
          <dd>${(analytics.cost_micros / 1_000_000).toFixed(4)}</dd>
        </div>
      </dl>

      <div className="analytics-tabs">
        {(
          [
            ['Requests', Route],
            ['Cost', ArrowDownRight],
            ['Tokens', Coins],
            ['Latency', Gauge],
          ] as [string, typeof Route][]
        ).map(([label, Icon]) => (
          <button
            type="button"
            key={label}
            className={metric === label ? 'active' : ''}
            aria-pressed={metric === label}
            onClick={() => setMetric(label)}
          >
            <Icon size={15} />
            {label === 'Requests' ? t('requestCount') : label === 'Cost' ? t('cost') : label === 'Tokens' ? t('tokens') : t('latency')}
          </button>
        ))}
      </div>

      <div className="trends-overview">
        <section className="chart-panel glass-panel">
          <div className="panel-heading">
            <div>
              <h3>
                {metric === 'Requests'
                  ? t('usageOverTime')
                  : metric === 'Cost'
                    ? t('lessSpend')
                    : metric === 'Tokens'
                      ? t('tokenVolume')
                      : t('fastGuesswork')}
              </h3>
              <p>
                {periodLabel} {t('acrossProviders')}
              </p>
            </div>
            <span className="chart-unit">
              {metric === 'Cost' ? 'USD' : metric === 'Latency' ? t('milliseconds') : metric === 'Tokens' ? t('tokens') : t('requestCount')}
            </span>
          </div>
          <div className="traffic-chart tall">
            <LazyTrafficChart
              data={data}
              metric={metric === 'Requests' ? 'requests' : metric === 'Cost' ? 'cost' : metric === 'Tokens' ? 'tokens' : 'latency'}
              gradientId="analyticsGradient"
              margin={{ top: 20, right: 10, left: -20 }}
            />
          </div>
        </section>

        <section className="health-panel glass-panel">
          <div className="panel-heading">
            <div>
              <h3>{t('requestsByProvider')}</h3>
              <p>{periodLabel} · {providers.length.toLocaleString(locale)} {t('providersShort')}</p>
            </div>
          </div>
          {activeProviders.length ? (
            <div className="provider-pie">
              <div className="provider-pie-chart">
                <LazyProviderPie data={activeProviders} />
              </div>
              <div
                className="provider-pie-legend tabular"
                role="region"
                aria-label={t('requestsByProvider')}
                tabIndex={0}
              >
                {providerData.map((provider) => (
                  <div key={provider.id}>
                    <i style={{ background: provider.color }} />
                    <span title={provider.name}>{provider.name}</span>
                    <strong>{formatShare(provider.value)}</strong>
                  </div>
                ))}
              </div>
            </div>
          ) : (
            <div className="empty-state">{providers.length ? t('usageEmpty') : t('noProvidersYet')}</div>
          )}
        </section>
      </div>

      <section className="chart-panel glass-panel">
        <div className="panel-heading">
          <div>
            <h3>{t('trendByDimension')}</h3>
            <p>{t('trendByDimensionSubtitle')}</p>
          </div>
          <div className="trend-filters">
            <Dropdown
              className="filter-select"
              variant="compact"
              icon={<Layers size={13} />}
              label={t('dimension')}
              value={dimension}
              options={(Object.keys(dimensionLabelKeys) as UsageDimension[]).map((item) => ({
                value: item,
                label: t(dimensionLabelKeys[item]),
              }))}
              onChange={(value) => setDimension(value as UsageDimension)}
            />
            <Dropdown
              className="filter-select"
              variant="compact"
              icon={<ArrowUpDown size={13} />}
              label={t('sortBy')}
              value={trendMetric}
              options={(Object.keys(trendMetricLabelKeys) as TrendMetric[]).map((item) => ({
                value: item,
                label: t(trendMetricLabelKeys[item]),
              }))}
              onChange={(value) => setTrendMetric(value as TrendMetric)}
            />
          </div>
        </div>
        {seriesState === 'error' ? (
          <div className="empty-state">
            <p>{t('usageLoadFailed')}</p>
            <button
              type="button"
              className="button"
              onClick={() => setSeriesAttempt(seriesAttempt + 1)}
            >
              {t('retry')}
            </button>
          </div>
        ) : seriesState === 'loading' ? (
          <div className="empty-state">{t('loading')}</div>
        ) : !seriesRows.length ? (
          <div className="empty-state">{t('usageEmpty')}</div>
        ) : (
          <div className="traffic-chart tall">
            <LazyDimensionChart
              data={trendPoints}
              series={trendSeries}
              interval={trendInterval}
              margin={{ top: 8, right: 8, left: 0, bottom: 0 }}
              allowDecimals={trendMetric === 'cost'}
            />
          </div>
        )}
      </section>

      <div className="performance-pair">
        <section className="group-performance glass-panel">
          <div className="panel-heading">
            <div>
              <h3>{t('groupPerformance')}</h3>
              <p>{t('groupPerformanceSubtitle')}</p>
            </div>
            <span className="chart-unit">{periodLabel}</span>
          </div>
          <div className="group-performance-layout">
            <div
              className="group-performance-chart"
              style={{ height: Math.max(190, groupData.length * 52) }}
            >
              <LazyCategoryBars data={groupData} />
            </div>
            <div className="group-performance-list tabular">
              {groupData.map((group, index) => (
                <div className="group-performance-row" key={group.id}>
                  <div className="group-performance-name">
                    <span className="group-rank">{index + 1}</span>
                    <div>
                      <strong>
                        {group.name}
                        {index === 0 && group.requests > 0 && (
                          <em className="rank-leader"> · {t('mostUsed')}</em>
                        )}
                      </strong>
                      <small>
                        {group.providerCount} {t('providersShort')} · {group.models} {t('models')}
                      </small>
                    </div>
                  </div>
                  <div className="group-performance-usage">
                    <strong>{group.requests.toLocaleString(locale)}</strong>
                    <small>{group.share.toFixed(1)}%</small>
                  </div>
                  <div className="group-performance-health">
                    <span>
                      {group.success} {t('successShort')}
                    </span>
                    <span>{group.latency === '—' ? '—' : `${group.latency} ${t('avgShort')}`}</span>
                  </div>
                </div>
              ))}
            </div>
          </div>
        </section>

        <section className="group-performance route-performance glass-panel">
          <div className="panel-heading">
            <div>
              <h3>{t('routePerformance')}</h3>
              <p>
                {t('routePerformanceSubtitle')} · {t('aggregatedAnalyticsNote')}
              </p>
            </div>
            <span className="chart-unit">{periodLabel}</span>
          </div>
          <div className="group-performance-layout">
            {routeData.length ? (
              <>
                <div
                  className="group-performance-chart"
                  style={{ height: Math.max(190, routePerformance.top.length * 52) }}
                >
                  <LazyCategoryBars
                    data={routePerformance.top}
                    labelKey="chartName"
                    labelWidth={125}
                  />
                </div>
                <div className="group-performance-list tabular">
                  {visibleRouteData.map((route, index) => (
                    <div className="group-performance-row" key={route.id}>
                      <div className="group-performance-name">
                        <span className="group-rank">{index + 1}</span>
                        <div>
                          <strong>
                            {route.name}
                            {index === 0 && route.requests > 0 && (
                              <em className="rank-leader"> · {t('mostUsed')}</em>
                            )}
                          </strong>
                          <small>
                            {route.candidateCount} {t('candidatesShort')} · {route.strategy}
                          </small>
                        </div>
                      </div>
                      <div className="group-performance-usage">
                        <strong>{route.requests.toLocaleString(locale)}</strong>
                        <small>{route.share.toFixed(1)}%</small>
                      </div>
                      <div className="group-performance-health">
                        <span>
                          {route.success} {t('successShort')}
                        </span>
                        <span>{route.latency ? `${route.latency} ${t('avgShort')}` : '—'}</span>
                        <span>
                          {route.tokens.toLocaleString(locale)} {t('tokensShort')}
                        </span>
                      </div>
                    </div>
                  ))}
                  {routePerformance.hasMore && (
                    <button
                      type="button"
                      className="button text-button route-performance-toggle"
                      aria-expanded={showAllRoutes}
                      onClick={() => setShowAllRoutes(!showAllRoutes)}
                    >
                      {showAllRoutes ? t('collapseRoutes') : t('showAllRoutes')}
                    </button>
                  )}
                </div>
              </>
            ) : (
              <div className="empty-state compact-empty route-performance-empty">
                <strong>{t('noRouteTraffic')}</strong>
                <p>{t('noRouteTrafficHint')}</p>
              </div>
            )}
          </div>
        </section>
      </div>

      <section className="model-performance glass-panel">
        <div className="panel-heading">
          <div>
            <h3>{t('modelPerformance')}</h3>
            <p>
              {t('modelPerformanceSubtitle')} · {t('aggregatedAnalyticsNote')}
            </p>
          </div>
          <Layers3 size={17} />
        </div>
        <div className="model-bars">
          <LazyCategoryBars
            data={modelData}
            labelKey="model"
            labelWidth={100}
            barSize={10}
            margin={{ left: 15, right: 20 }}
          />
        </div>
      </section>

      <div className="provider-performance">
        <div className="panel-heading">
          <div>
            <h3>{t('providerComparison')}</h3>
            <p>{t('providerComparisonSubtitle')}</p>
          </div>
        </div>
        <div className="provider-performance-grid tabular">
          {visibleProviders.map(({ provider }) => (
            <div key={provider.id} className="glass-panel" title={provider.name}>
              <ProviderCell name={provider.name} />
              <span>
                {provider.success} {t('successShort')}
              </span>
              <strong>
                {provider.latency || '—'}
                <small>{provider.latency ? t('avgShort') : ''}</small>
              </strong>
            </div>
          ))}
        </div>
        {rankedProviders.length > PROVIDER_PREVIEW && (
          <button
            type="button"
            className="provider-table-foot"
            aria-expanded={showAllProviders}
            onClick={() => setShowAllProviders((current) => !current)}
          >
            {showAllProviders ? t('dashProvidersShowLess') : t('showAllProviders', { count: rankedProviders.length })}
            <ChevronDown size={15} className={showAllProviders ? 'flip' : ''} />
          </button>
        )}
      </div>
    </>
  )
}
