import { useMemo, useState } from 'react'
import { useLiveRead } from '../use-live-read'
import { type ApiProviderMonitorCheck, type ApiProviderMonitorHistory } from '../api'
import { useLocale, useTranslation, type Provider } from '../workspace'
import { InfoTip, ProviderCell, StatusText } from './UI'
import { monitorCardLayout, monitorHistoryCells, type ProviderMonitorTrendCheck } from '../provider-monitor'

const HISTORY_COUNT = 24

function statusLabelKey(status: string) {
  if (status === 'online') return 'providerHealthOnline' as const
  if (status === 'offline') return 'providerHealthOffline' as const
  return 'providerHealthUnknown' as const
}

function statusTone(status: string): 'positive' | 'danger' | 'neutral' {
  if (status === 'online') return 'positive'
  if (status === 'offline') return 'danger'
  return 'neutral'
}

function toCheck(check: ApiProviderMonitorCheck): ProviderMonitorTrendCheck {
  return {
    checkedAt: check.checked_at,
    status: check.status,
    latencyMs: check.latency_ms,
    error: check.error,
  }
}

function formatCheckTime(value: string, locale: string) {
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString(locale)
}

export function ProviderMonitorTrend({
  providers,
  revision,
}: {
  providers: Provider[]
  revision: unknown
}) {
  const t = useTranslation()
  const locale = useLocale()
  const [retry, setRetry] = useState(0)
  const monitored = useMemo(() => providers.filter((provider) => provider.monitor?.enabled), [providers])
  const readRevision = useMemo(() => ({ revision, retry }), [revision, retry])
  const history = useLiveRead<ApiProviderMonitorHistory>(
    `/api/v1/providers/monitor/history?limit=${HISTORY_COUNT}`,
    readRevision,
  )
  const checksByProvider = useMemo(() => {
    const grouped = new Map<number, ProviderMonitorTrendCheck[]>()
    for (const check of history.data?.checks ?? []) {
      const current = grouped.get(check.provider_id)
      if (current) current.push(toCheck(check))
      else grouped.set(check.provider_id, [toCheck(check)])
    }
    return grouped
  }, [history.data])

  if (!monitored.length) return null

  return (
    <section className="provider-monitor-trend glass-panel">
      <div className="panel-heading">
        <div>
          <h3>
            {t('providerAvailabilityTrend')} <InfoTip text={t('providerAvailabilityTrendHint')} />
          </h3>
          <p>{t('providerMonitorChecks', { count: HISTORY_COUNT })}</p>
        </div>
        {history.failed && history.data && <span className="provider-monitor-stale">{t('providerMonitorStale')}</span>}
      </div>
      {history.failed && !history.data ? (
        <div className="empty-state">
          <p>{t('providerMonitorLoadFailed')}</p>
          <button type="button" className="button" onClick={() => setRetry((current) => current + 1)}>{t('retry')}</button>
        </div>
      ) : history.loading && !history.data ? (
        <div className="empty-state">{t('loading')}</div>
      ) : (
        <div className="provider-monitor-grid" data-count={monitored.length}>
          {monitored.map((provider, index) => {
            const checks = checksByProvider.get(provider.id) ?? []
            const cells = monitorHistoryCells(checks, HISTORY_COUNT)
            const currentStatus = provider.monitor?.status ?? 'unknown'
            const lastCheck = checks.length ? checks[checks.length - 1] : undefined
            const lastCheckedAt = lastCheck?.checkedAt ?? provider.monitor?.lastCheckedAt
            const lastLatency = lastCheck?.latencyMs ?? provider.monitor?.lastLatencyMs
            const statusLabel = t(statusLabelKey(currentStatus))
            return (
              <article
                key={provider.id}
                className={`provider-monitor-card ${monitorCardLayout(index, monitored.length) === 'featured' ? 'is-featured' : ''}`}
              >
                <div className="provider-monitor-card-head">
                  <ProviderCell name={provider.name} />
                  <StatusText tone={statusTone(currentStatus)}>{statusLabel}</StatusText>
                </div>
                <div className="provider-monitor-card-meta">
                  <span>{provider.monitor?.lastCheckedAt ? t('providerHealthLastCheck', { time: formatCheckTime(provider.monitor.lastCheckedAt, locale) }) : t('providerMonitorNoChecks')}</span>
                </div>
                <div className="provider-monitor-cells" role="list" aria-label={t('providerAvailabilityTrend')}>
                  {cells.map((check, cellIndex) => {
                    const status = check?.status === 'online' || check?.status === 'offline' ? check.status : 'empty'
                    const label = check
                      ? `${t(statusLabelKey(check.status))} · ${formatCheckTime(check.checkedAt, locale)}${check.latencyMs === null ? '' : ` · ${check.latencyMs} ms`}`
                      : t('providerMonitorNoCheck')
                    return (
                      <span
                        key={`${check?.checkedAt ?? 'empty'}-${cellIndex}`}
                        role="listitem"
                        aria-label={label}
                        title={label}
                        className={`provider-monitorcell is-${status}`}
                      />
                    )
                  })}
                </div>
                <div className="provider-monitor-card-foot tabular">
                  <span>{checks.length ? t('providerMonitorChecks', { count: checks.length }) : t('providerMonitorNoChecks')}</span>
                  <span>{lastCheckedAt ? formatCheckTime(lastCheckedAt, locale) : '—'}{lastLatency === null || lastLatency === undefined ? '' : ` · ${lastLatency} ms`}</span>
                </div>
              </article>
            )
          })}
        </div>
      )}
    </section>
  )
}
