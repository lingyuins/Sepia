import { useEffect, useMemo, useState } from 'react'
import { ArrowUpRight, CheckCircle2, ChevronDown, DollarSign, Gauge, Inbox, KeyRound, Plus, RefreshCw, Sigma } from 'lucide-react'
import { useLocale, useTranslation, useWorkspace, type Provider } from '../workspace'
import { gatewayUrl } from '../gateway'
import { CopyButton } from '../components/Provider'
import { InfoTip, MetricCard, ProviderCell, SectionHeading, StatusDot, StatusText } from '../components/UI'
import { OverviewHeatmap } from '../components/OverviewHeatmap'
import { analyticsPeriodLabelKey, analyticsPeriods, type AnalyticsPeriod } from '../analytics'
import { heatmapBuckets } from '../overview-heatmap'
import { api } from '../api'
import { cacheReadRate, formatCount, formatShare, reasoningShare, totalTokens, type UsageResponse } from '../usage'
import type { Page } from '../nav'

const PROVIDER_PREVIEW = 8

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

  const enabledProviders = providers.filter((provider) => provider.enabled).length
  const buckets = useMemo(
    () => heatmapBuckets(period, analytics.series, new Date()),
    [period, analytics.series],
  )
  // Attempts, not client requests: the gateway's by_provider aggregate counts
  // upstream attempts (failover retries included) — see the column InfoTip.
  const providerRows = useMemo(
    () =>
      [...providers].sort(
        (a, b) => Number(b.requests ?? 0) - Number(a.requests ?? 0) || a.name.localeCompare(b.name),
      ),
    [providers],
  )
  const visibleProviders = showAllProviders ? providerRows : providerRows.slice(0, PROVIDER_PREVIEW)
  const successRate = analytics.requests > 0
    ? `${((analytics.successful / analytics.requests) * 100).toFixed(2)}%`
    : '—'
  const latency = analytics.latency_ms ? `${Math.round(analytics.latency_ms)} ms` : '—'
  const cost = `$${(analytics.cost_micros / 1_000_000).toFixed(4)}`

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
        <div className="connection-status">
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
          foot={t(analyticsPeriodLabelKey(period))}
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
          foot={t(analyticsPeriodLabelKey(period))}
          icon={Gauge}
          tip={t('kpiFootLatency')}
        />
        <MetricCard
          title={t('estimatedCostShort')}
          value={cost}
          foot={t(analyticsPeriodLabelKey(period))}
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
              <p>{t('heatmapSubtitle')}</p>
            </div>
            <div className="segmented" role="group" aria-label={t('analyticsPeriod')}>
              {analyticsPeriods.map((item) => (
                <button
                  key={item}
                  type="button"
                  className={period === item ? 'active' : ''}
                  onClick={() => setPeriod(item)}
                >
                  {t(analyticsPeriodLabelKey(item))}
                </button>
              ))}
            </div>
          </div>
          <OverviewHeatmap buckets={buckets} hourly={period === '24 hours'} />
          <div className="heat-foot">
            <span>{t('heatmapRange', { period: t(analyticsPeriodLabelKey(period)) })}</span>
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
              onClick={() => navigate('Settings')}
            >
              <ArrowUpRight size={15} />
            </button>
          </div>
          <div className="key-list">
            {clientKeys.map((key) => (
              <div className="key-row" key={key.id}>
                <span className="key-tile" aria-hidden="true">
                  <KeyRound size={15} />
                </span>
                <span className="key-main">
                  <strong>{key.name}</strong>
                  <span className="key-meta tabular">
                    {t('modelsCount', { count: key.models.length })}
                    {key.rpm ? ` · RPM ${key.rpm}` : ''}
                    {key.tpm ? ` · TPM ${key.tpm}` : ''}
                    {key.expires_at
                      ? ` · ${t('expiresOn', { date: new Date(key.expires_at).toLocaleDateString(locale) })}`
                      : ` · ${t('neverExpires')}`}
                  </span>
                </span>
                <StatusText tone={key.enabled ? 'positive' : 'neutral'}>
                  {key.enabled ? t('enabled') : t('disabled')}
                </StatusText>
              </div>
            ))}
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
                      {t('attempts')}
                      <InfoTip text={t('attemptsHint')} />
                    </th>
                    <th className="num-col">{t('successRate')}</th>
                    <th className="num-col">{t('avgLatencyShort')}</th>
                  </tr>
                </thead>
                <tbody>
                  {visibleProviders.map((provider) => (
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
                      <td className={`num-col tabular ${rateTone(provider.success)}`}>
                        {provider.success}
                      </td>
                      <td className="num-col tabular">
                        {provider.latency ? `${provider.latency} ms` : '—'}
                      </td>
                    </tr>
                  ))}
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
    </>
  )
}
