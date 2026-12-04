import { useEffect, useMemo, useState } from 'react'
import { ArrowUpRight, CheckCircle2, ChevronDown, DollarSign, Gauge, Inbox, KeyRound, Plus, RefreshCw, Sigma } from 'lucide-react'
import { useLocale, useTranslation, useWorkspace, type Provider } from '../workspace'
import { gatewayUrl } from '../gateway'
import { CopyButton } from '../components/Provider'
import { InfoTip, MetricCard, ProviderCell, SectionHeading, StatusDot, StatusText } from '../components/UI'
import { OverviewHeatmap } from '../components/OverviewHeatmap'
import type { TranslationKey } from '../i18n'
import {
  analyticsPeriodLabelKey,
  analyticsPeriods,
  periodDelta,
  providerSeriesBuckets,
  sparklinePoints,
  type AnalyticsPeriod,
} from '../analytics'
import { HEATMAP_WEEKS, heatmapCalendarBuckets } from '../overview-heatmap'
import { api, type ApiAnalytics } from '../api'
import {
  cacheReadRate,
  formatCostMicros,
  formatCount,
  formatShare,
  reasoningShare,
  totalTokens,
  type KeyUsageResponse,
  type KeyUsageRow,
  type LiveUsageResponse,
  type UsageResponse,
} from '../usage'
import type { Page } from '../nav'

const PROVIDER_PREVIEW = 8
const SPARK_WIDTH = 88
const SPARK_HEIGHT = 22
const LIVE_WINDOWS = [60, 300, 900] as const
const liveWindowKeys: Record<(typeof LIVE_WINDOWS)[number], TranslationKey> = {
  60: 'liveWindow60',
  300: 'liveWindow300',
  900: 'liveWindow900',
}
// `/api/v1/usage/live` is the one readout with no SSE domain behind it (the
// gateway pushes requests/analytics/providers changes, not a live window), so
// this card polls. It is a deliberate exception to the event-driven refresh
// everywhere else; `load` already skips a hidden tab.
const LIVE_POLL_MS = 15_000

function rateTone(value: string) {
  const rate = Number.parseFloat(value)
  if (Number.isNaN(rate)) return ''
  return rate >= 95 ? 'positive' : rate >= 80 ? 'warning-text' : 'danger-text'
}

export function OverviewView({
  providers,
  navigate,
  onAdd,
  onNotify,
}: {
  providers: Provider[]
  navigate: (page: Page) => void
  onAdd: () => void
  onNotify: (message: string) => void
}) {
  const { analytics, clientKeys, refresh, settings } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const endpoint = gatewayUrl(settings)
  const [period, setPeriod] = useState<AnalyticsPeriod>('30 days')
  const [refreshing, setRefreshing] = useState(false)
  const [showAllProviders, setShowAllProviders] = useState(false)
  // Token detail (cached / reasoning) only exists in the usage aggregate, not in
  // the analytics window, so the token KPI reads its own endpoint.
  const [usage, setUsage] = useState<UsageResponse['totals'] | null>(null)
  const [usageFailed, setUsageFailed] = useState(false)
  // Quota counters are window independent (all-time tokens, today's amount,
  // current minute), so one read is enough for the key card.
  const [keyUsage, setKeyUsage] = useState<Record<number, KeyUsageRow>>({})
  const [live, setLive] = useState<LiveUsageResponse | null>(null)
  const [liveWindow, setLiveWindow] = useState<number>(LIVE_WINDOWS[0])
  const [liveFailed, setLiveFailed] = useState(false)
  // The heatmap is a fixed 26-week calendar rather than a period-bound chart, so
  // it reads its own all-time day series (the same `series` semantics as the KPI
  // window, just wider) and refetches with the analytics domain.
  const [heatSeries, setHeatSeries] = useState<{ time: string; requests: number }[]>([])
  useEffect(() => {
    let cancelled = false
    api<ApiAnalytics>('/api/v1/analytics?period=all')
      .then((response) => {
        if (!cancelled) setHeatSeries(response.series ?? [])
      })
      .catch(() => {
        // Supplementary readout: a transient failure must not blank the grid, so
        // the previous calendar stays on screen.
      })
    return () => {
      cancelled = true
    }
  }, [analytics.requests])

  useEffect(() => {
    let cancelled = false
    api<UsageResponse>(`/api/v1/usage?period=${encodeURIComponent(period)}&group_by=key`)
      .then((response) => {
        if (cancelled) return
        setUsage(response.totals)
        setUsageFailed(false)
      })
      .catch(() => {
        if (cancelled) return
        setUsage(null)
        setUsageFailed(true)
      })
    return () => {
      cancelled = true
    }
  }, [period, analytics.requests])

  useEffect(() => {
    let cancelled = false
    api<KeyUsageResponse>('/api/v1/keys/usage?period=30%20days')
      .then((response) => {
        if (cancelled) return
        const next: Record<number, KeyUsageRow> = {}
        for (const row of response.keys) next[row.key_id] = row
        setKeyUsage(next)
      })
      .catch(() => {
        // Supplementary readout: a failure must not hide the key card.
        if (!cancelled) setKeyUsage({})
      })
    return () => {
      cancelled = true
    }
  }, [clientKeys.length])

  useEffect(() => {
    let cancelled = false
    const load = () => {
      // A hidden tab would only burn requests; the next visible tick catches up.
      if (document.visibilityState !== 'visible') return
      api<LiveUsageResponse>(`/api/v1/usage/live?window=${liveWindow}`)
        .then((response) => {
          if (cancelled) return
          setLive(response)
          setLiveFailed(false)
        })
        .catch(() => {
          if (!cancelled) setLiveFailed(true)
        })
    }
    load()
    const timer = window.setInterval(load, LIVE_POLL_MS)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [liveWindow])

  const enabledProviders = providers.filter((provider) => provider.enabled).length
  const buckets = useMemo(() => heatmapCalendarBuckets(heatSeries, new Date()), [heatSeries])
  // `requests` counts distinct client requests and `attempts` counts upstream
  // attempts (failover retries included) — see the column InfoTips.
  const providerRows = useMemo(
    () =>
      [...providers].sort(
        (a, b) => Number(b.requests ?? 0) - Number(a.requests ?? 0) || a.name.localeCompare(b.name),
      ),
    [providers],
  )
  const visibleProviders = showAllProviders ? providerRows : providerRows.slice(0, PROVIDER_PREVIEW)
  const sparklines = useMemo(() => {
    const map = new Map<number, string>()
    const series = providers.map((provider) =>
      providerSeriesBuckets(period, analytics.by_provider_series, provider.id, new Date()),
    )
    // One shared peak keeps the sparklines comparable: a quiet provider must
    // read as quiet next to a busy one instead of filling its own box.
    const peak = series.reduce(
      (max, points) => points.reduce((inner, point) => Math.max(inner, point.attempts), max),
      0,
    )
    providers.forEach((provider, index) => {
      const points = series[index]
      if (points.length) {
        map.set(
          provider.id,
          sparklinePoints(
            points.map((point) => point.attempts),
            SPARK_WIDTH,
            SPARK_HEIGHT,
            peak,
          ),
        )
      }
    })
    return map
  }, [providers, analytics.by_provider_series, period])
  const previous = analytics.previous_totals ?? null
  const deltaFoot = (current: number, before: number | null | undefined) =>
    previous && before !== null && before !== undefined
      ? ` · ${periodDelta(current, before)} ${t('previousPeriod')}`
      : ''
  const successRate = analytics.requests > 0
    ? `${((analytics.successful / analytics.requests) * 100).toFixed(2)}%`
    : '—'
  const latency = analytics.latency_ms ? `${Math.round(analytics.latency_ms)} ms` : '—'
  const latencyTip = analytics.successful_latency_ms
    ? `${t('kpiFootLatency')} · ${t('successfulLatency')} ${Math.round(analytics.successful_latency_ms)} ms`
    : t('kpiFootLatency')
  const cost = formatCostMicros(analytics.cost_micros)

  async function refreshData() {
    setRefreshing(true)
    try {
      await refresh(period, ['providers', 'routes', 'requests', 'analytics'])
      onNotify(t('metricsRefreshed'))
    } finally {
      setRefreshing(false)
    }
  }

  return (
    <>
      <SectionHeading
        eyebrow={t('overview')}
        title={t('overview')}
        description={t('overviewSubtitle')}
        action={
          <>
            <div className="segmented" role="group" aria-label={t('analyticsPeriod')}>
              {analyticsPeriods.map((item) => (
                <button
                  key={item}
                  type="button"
                  className={period === item ? 'active' : ''}
                  onClick={() => {
                    setPeriod(item)
                    // The analytics window is server-side: switching the picker
                    // without refetching leaves every card on the old period.
                    // Only the analytics domain is refreshed — refetching
                    // `requests` here would narrow the period-independent
                    // request history.
                    refresh(item, ['analytics']).catch((cause) =>
                      onNotify(cause instanceof Error ? cause.message : String(cause)),
                    )
                  }}
                >
                  {t(analyticsPeriodLabelKey(item))}
                </button>
              ))}
            </div>
            <button className="button" type="button" onClick={refreshData} disabled={refreshing}>
              <RefreshCw size={15} className={refreshing ? 'spin' : ''} />
              {t('refresh')}
            </button>
            <button className="button primary" type="button" onClick={onAdd}>
              <Plus size={15} />
              {t('addProvider')}
            </button>
          </>
        }
      />
      <div className="connection-band glass-panel">
        <div className="connection-band-status">
          <StatusDot />
          <div>
            <strong>{t('gatewayOperational')}</strong>
            <span>
              {settings.workspace} · {enabledProviders}{' '}
              {t('providersEnabledShort')}
            </span>
          </div>
        </div>
        <div className="connection-endpoint">
          <span>{t('configuredEndpoint')}</span>
          <code className="mono">{endpoint}</code>
          <CopyButton value={endpoint} onCopy={() => onNotify(t('endpointCopied'))} />
        </div>
      </div>

      <div className="metrics-grid">
        <MetricCard
          title={t('totalRequests')}
          value={analytics.requests.toLocaleString(locale)}
          foot={`${t(analyticsPeriodLabelKey(period))}${deltaFoot(analytics.requests, previous?.requests)}`}
          icon={Inbox}
          tip={t('kpiFootRequests')}
        />
        <MetricCard
          title={t('successRate')}
          value={successRate}
          foot={`${analytics.successful.toLocaleString(locale)} ${t('successful')} / ${analytics.requests.toLocaleString(locale)} ${t('requestsShort')}`}
          icon={CheckCircle2}
        />
        <MetricCard
          title={t('avgLatencyShort')}
          value={latency}
          foot={`${t(analyticsPeriodLabelKey(period))}${deltaFoot(analytics.latency_ms ?? 0, previous?.latency_ms)}`}
          icon={Gauge}
          tip={latencyTip}
        />
        <MetricCard
          title={t('estimatedCostShort')}
          value={cost}
          foot={`${t(analyticsPeriodLabelKey(period))}${deltaFoot(analytics.cost_micros, previous?.cost_micros)}`}
          icon={DollarSign}
          tip={t('kpiFootCost')}
        />
        <MetricCard
          title={t('totalTokens')}
          value={usage ? formatCount(totalTokens(usage), locale) : '—'}
          foot={
            usage
              ? `${t('cacheReadRate')} ${formatShare(cacheReadRate(usage))} · ${t('reasoningShare')} ${formatShare(reasoningShare(usage))}`
              : usageFailed
                ? t('usageLoadFailed')
                : t('loading')
          }
          icon={Sigma}
          tip={t('insightsCacheNote')}
        />
      </div>

      <div className="overview-top">
        <section className="heat-card glass-panel">
          <div className="panel-heading">
            <div>
              <h3>{t('requestHeatmap')}</h3>
              <p>{t('heatmapSubtitle', { weeks: HEATMAP_WEEKS })}</p>
            </div>
          </div>
          <OverviewHeatmap buckets={buckets} />
          <div className="heat-foot">
            <span>{t('heatmapRange', { weeks: HEATMAP_WEEKS })}</span>
            <span className="heat-legend" aria-hidden="true">
              {t('heatmapLess')}
              <i className="heat-cell l0" />
              <i className="heat-cell l1" />
              <i className="heat-cell l2" />
              <i className="heat-cell l3" />
              <i className="heat-cell l4" />
              {t('heatmapMore')}
            </span>
          </div>
        </section>

        <section className="key-card glass-panel">
          <div className="panel-heading">
            <div>
              <h3>{t('clientKeys')}</h3>
              <p>{t('overviewKeysSubtitle')}</p>
            </div>
            <button
              type="button"
              className="icon-button"
              aria-label={t('manage')}
              title={t('manage')}
              onClick={() => navigate('Keys')}
            >
              <ArrowUpRight size={15} />
            </button>
          </div>
          <div className="key-list">
            {clientKeys.map((key) => {
              const quota = keyUsage[key.id]
              return (
                <div className="key-row" key={key.id}>
                  <span className="key-tile" aria-hidden="true">
                    <KeyRound size={15} />
                  </span>
                  <span className="key-main">
                    <strong>{key.name}</strong>
                    {key.token_hint && <code className="mono key-hint">{key.token_hint}</code>}
                    <span className="key-meta tabular">
                      {t('modelsCount', { count: key.models.length })}
                      {key.rpm ? ` · RPM ${key.rpm}` : ''}
                      {key.tpm ? ` · TPM ${key.tpm}` : ''}
                      {key.expires_at
                        ? ` · ${t('expiresOn', { date: new Date(key.expires_at).toLocaleDateString(locale) })}`
                        : ` · ${t('neverExpires')}`}
                    </span>
                    {quota && key.token_limit > 0 && (
                      <span className="key-meta tabular">
                        {t('quotaUsed')} {formatCount(quota.token_limit_used, locale)} /{' '}
                        {formatCount(key.token_limit, locale)}
                      </span>
                    )}
                  </span>
                  <StatusText tone={key.enabled ? 'positive' : 'neutral'}>
                    {key.enabled ? t('enabled') : t('disabled')}
                  </StatusText>
                </div>
              )
            })}
            {!clientKeys.length && (
              <div className="empty-state compact-empty">{t('noPreviewKeys')}</div>
            )}
          </div>
        </section>
      </div>

      <h2 className="overview-section-title">{t('providers')}</h2>
      <section className="provider-table-card glass-panel">
        {providerRows.length ? (
          <>
            <div className="table-scroll">
              <table className="overview-table">
                <thead>
                  <tr>
                    <th>{t('channel')}</th>
                    <th>{t('credentials')}</th>
                    <th className="num-col">
                      {t('requestCount')}
                      <InfoTip text={t('requestsHint')} />
                    </th>
                    <th className="num-col">
                      {t('attempts')}
                      <InfoTip text={t('attemptsHint')} />
                    </th>
                    <th className="num-col">{t('successRate')}</th>
                    <th className="num-col">{t('avgLatencyShort')}</th>
                    <th>{t('sparkline')}</th>
                  </tr>
                </thead>
                <tbody>
                  {visibleProviders.map((provider) => {
                    const sparkline = sparklines.get(provider.id)
                    return (
                      <tr key={provider.id}>
                        <td>
                          <span className="overview-channel">
                            <ProviderCell name={provider.name} />
                            <span className="overview-type-badge">{provider.type}</span>
                          </span>
                        </td>
                        <td className="tabular">
                          {t('credentialCount', { count: provider.keyCount ?? 0 })}
                        </td>
                        <td className="num-col tabular strong">
                          {Number(provider.requests ?? 0).toLocaleString(locale)}
                        </td>
                        <td className="num-col tabular">
                          {Number(provider.attempts ?? 0).toLocaleString(locale)}
                        </td>
                        <td className={`num-col tabular ${rateTone(provider.success)}`}>
                          {provider.success}
                        </td>
                        <td className="num-col tabular">
                          {provider.latency ? `${provider.latency} ms` : '—'}
                        </td>
                        <td className="spark-cell">
                          {sparkline ? (
                            <svg
                              className="sparkline"
                              viewBox={`0 0 ${SPARK_WIDTH} ${SPARK_HEIGHT}`}
                              preserveAspectRatio="none"
                              role="img"
                              aria-label={t('sparkline')}
                            >
                              <polyline points={sparkline} />
                            </svg>
                          ) : (
                            '—'
                          )}
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </div>
            {providerRows.length > PROVIDER_PREVIEW && (
              <button
                type="button"
                className="provider-table-foot"
                onClick={() => setShowAllProviders((value) => !value)}
              >
                {showAllProviders
                  ? t('collapseRoutes')
                  : t('showAllProviders', { count: providerRows.length })}
                <ChevronDown size={14} className={showAllProviders ? 'flip' : ''} />
              </button>
            )}
          </>
        ) : (
          <div className="empty-state compact-empty">
            <strong>{t('noProvidersYet')}</strong>
            <button className="button" type="button" onClick={onAdd}>
              <Plus size={15} />
              {t('addProvider')}
            </button>
          </div>
        )}
      </section>

      <section className="live-card glass-panel">
        <div className="panel-heading">
          <div>
            <h3>{t('liveRouting')}</h3>
            <p>{t('liveRoutingSubtitle', { window: liveWindow })}</p>
          </div>
          <div className="segmented" role="group" aria-label={t('liveWindow')}>
            {LIVE_WINDOWS.map((item) => (
              <button
                key={item}
                type="button"
                className={liveWindow === item ? 'active' : ''}
                onClick={() => setLiveWindow(item)}
              >
                {t(liveWindowKeys[item])}
              </button>
            ))}
          </div>
        </div>
        {liveFailed ? (
          <div className="empty-state compact-empty">{t('usageLoadFailed')}</div>
        ) : live && live.groups.length ? (
          <div className="table-scroll">
            <table className="overview-table">
              <thead>
                <tr>
                  <th>{t('keyName')}</th>
                  <th>{t('model')}</th>
                  <th className="num-col">{t('requestCount')}</th>
                  <th className="num-col">{t('tokens')}</th>
                  <th className="num-col">{t('tps')}</th>
                  <th className="num-col">{t('cacheReadRate')}</th>
                </tr>
              </thead>
              <tbody>
                {live.groups.map((group, index) => (
                  <tr key={`${group.key_id ?? 'none'}-${group.model}-${index}`}>
                    <td>
                      {group.key_id === null
                        ? '—'
                        : clientKeys.find((key) => key.id === group.key_id)?.name ?? '—'}
                    </td>
                    <td className="mono">{group.model || '—'}</td>
                    <td className="num-col tabular">{formatCount(group.requests, locale)}</td>
                    <td className="num-col tabular">{formatCount(group.tokens, locale)}</td>
                    <td className="num-col tabular">{group.tps.toFixed(1)}</td>
                    <td className="num-col tabular">{formatShare(group.cache_rate)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <div className="empty-state compact-empty">{t('liveEmpty')}</div>
        )}
      </section>
    </>
  )
}
