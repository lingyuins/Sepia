import { useEffect, useMemo, useRef, useState } from 'react'
import {
  Bot,
  ChevronRight,
  Filter,
  RefreshCw,
  Search,
  X,
} from 'lucide-react'
import { useWorkspace, useTranslation, useLocale, type RequestRecord } from '../workspace'
import { ProviderCell, StatusBadge, ThinkingBadge } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { api, mapRequest, type ApiLiveRequests, type ApiRequestPage } from '../api'
import { formatRequestDateTime } from '../analytics'
import { isActiveStatus, requestStatuses, statusMeta } from '../status'
import {
  elapsedSeconds,
  formatElapsedSeconds,
  hasActiveRequests,
  liveProgressMap,
  type LiveRequestProgress,
} from '../request-live'
import { resolveThemeMode, systemPrefersLight } from '../theme'
import { useLogPage } from '../components/LogPage'
import { RequestLogCards } from '../components/RequestLogCards'

export function RequestsTable({
  compact = false,
  rows,
  onSelect,
  live,
  nowMs,
}: {
  compact?: boolean
  rows: RequestRecord[]
  onSelect: (row: RequestRecord) => void
  live?: Map<string, LiveRequestProgress>
  nowMs?: number
}) {
  const t = useTranslation()
  const locale = useLocale()
  const formatTokens = (value: string) => Number(value.split(',').join('')).toLocaleString(locale)

  return (
    <div className="table-scroll">
      <table className="requests-table">
        <thead>
          <tr>
            <th>{t('time')}</th>
            <th>{t('model')}</th>
            <th>{t('route')}</th>
            <th>{t('provider')}</th>
            {!compact && <th>{t('apiKey')}</th>}
            <th className="num-col">{t('tokens')}</th>
            <th className="num-col">{t('latency')}</th>
            <th>{t('status')}</th>
            <th aria-label={t('requestDetails')} />
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => {
            const active = isActiveStatus(row.status)
            const progress = active ? live?.get(row.id) : undefined
            const elapsed = active && nowMs !== undefined ? elapsedSeconds(row.createdAt, nowMs) : null
            return (
              <tr key={row.id} onClick={() => onSelect(row)} className="clickable-row">
                <td className="request-time muted mono tabular">{formatRequestDateTime(row.createdAt, locale)}</td>
                <td className="request-model">
                  <span className="model-name mono">
                    <Bot size={13} />
                    {row.model}
                  </span>
                  {row.reasoningEffort && <ThinkingBadge level={row.reasoningEffort} />}
                </td>
                <td data-label={t('route')}>
                  <code className="mono">{row.route}</code>
                </td>
                <td data-label={t('provider')}>
                  <ProviderCell name={row.provider} />
                </td>
                {!compact && (
                  <td className="request-key" data-label={t('apiKey')}>
                    <span className="key-label">{row.key}</span>
                  </td>
                )}
                <td className="muted num-col tabular" data-label={t(active ? 'logOutputChars' : 'tokens')}>
                  {active ? (progress?.outputChars ?? 0).toLocaleString(locale) + t('logOutputCharsUnit') : formatTokens(row.tokens)}
                </td>
                <td className="muted num-col tabular" data-label={t(active ? 'logElapsed' : 'latency')}>
                  {active ? (elapsed === null ? '—' : formatElapsedSeconds(elapsed)) : row.latency}
                </td>
                <td className="request-status">
                  <StatusBadge status={row.status} />
                </td>
                <td className="request-open">
                  <button
                    type="button"
                    className="icon-button row-action"
                    aria-label={t('requestDetailsNamed', { id: row.id })}
                    onClick={(event) => {
                      event.stopPropagation()
                      onSelect(row)
                    }}
                  >
                    <ChevronRight size={14} />
                  </button>
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      {rows.length === 0 && <div className="empty-state">{t('noRequestMatch')}</div>}
    </div>
  )
}

export function RequestsView({ onSelect }: { onSelect: (row: RequestRecord) => void }) {
  const { requests: workspaceRequests, providers, notify, refresh, settings } = useWorkspace()
  const t = useTranslation()
  const [query, setQuery] = useState('')
  const [provider, setProvider] = useState('')
  const [status, setStatus] = useState('')
  const { result, loading, failed, timeFields, pagination, filtered, clearTime, setPage } = useLogPage<ApiRequestPage>(
    '/api/v1/requests', 8, { search: query.trim(), provider, status }, workspaceRequests,
  )
  const rows = useMemo(() => result?.items.map(mapRequest) ?? [], [result])
  const logCards = settings.logStyle === 'octopus'

  // Live log stream (Issue #10): while any row is in flight, one 1 s clock
  // drives the elapsed counters AND the progress poll — the gateway keeps
  // only the latest snapshot per stream, so a faster poll would just re-read
  // fresher numbers at a cost the display cannot show. Nothing runs without
  // active rows or while the tab is hidden.
  const active = hasActiveRequests(rows)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [live, setLive] = useState<Map<string, LiveRequestProgress>>(new Map())
  const requestsRef = useRef(rows)
  requestsRef.current = rows

  useEffect(() => {
    if (!active) {
      setLive(new Map())
      return
    }
    let cancelled = false
    let reading = false
    const tick = async () => {
      if (document.visibilityState !== 'visible' || reading) return
      setNowMs(Date.now())
      reading = true
      try {
        const response = await api<ApiLiveRequests>('/api/v1/requests/live')
        if (cancelled) return
        const next = liveProgressMap(response.requests)
        setLive(next)
        // The durable list, not the previous live poll, acknowledges terminal
        // rows. Keep reconciling active ids missing from live progress until a
        // successful list read actually replaces them with their terminal row.
        if (requestsRef.current.some((row) => isActiveStatus(row.status) && !next.has(row.id))) {
          await refresh(undefined, ['requests'], { background: true })
        }
      } catch {
        // Preserve the last durable list on failure. A later visible poll
        // retries reconciliation while any durable row is still active.
      } finally {
        reading = false
      }
    }
    void tick()
    const timer = window.setInterval(tick, 1000)
    const onVisibility = () => {
      if (document.visibilityState === 'visible') void tick()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      cancelled = true
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [active, refresh])

  return (
    <section className="requests-full glass-panel">
      <div className="request-filters">
        <div className="search-field">
          <Search size={15} />
          <input
            aria-label={t('searchRequests')}
            placeholder={t('searchRequests')}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value)
              setPage(1)
            }}
          />
          {query && (
            <button
              type="button"
              className="icon-button"
              onClick={() => { setQuery(''); setPage(1) }}
              aria-label={t('clearSearch')}
            >
              <X size={13} />
            </button>
          )}
        </div>

        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<Filter size={13} />}
          label={t('allProviders')}
          value={provider}
          options={[
            { value: '', label: t('allProviders') },
            ...providers.map((item) => ({ value: item.name, label: item.name })),
          ]}
          onChange={(value) => {
            setProvider(value)
            setPage(1)
          }}
        />

        <Dropdown
          className="filter-select"
          variant="compact"
          label={t('allStatuses')}
          value={status}
          options={[
            { value: '', label: t('allStatuses') },
            ...requestStatuses.map((value) => ({
              value,
              label: t(statusMeta(value).labelKey),
            })),
          ]}
          onChange={(value) => {
            setStatus(value)
            setPage(1)
          }}
        />

        {timeFields}
        {filtered && <button type="button" className="button text-button" onClick={() => {
          setQuery('')
          setProvider('')
          setStatus('')
          clearTime()
        }}>{t('clearFilters')}</button>}
        <button
          type="button"
          className="button secondary request-refresh"
          onClick={() => {
            void refresh(undefined, ['requests', 'analytics'], { background: true }).catch((cause) =>
              notify(cause instanceof Error ? cause.message : String(cause)))
          }}
          disabled={loading}
        >
          <RefreshCw size={14} />
          {t('refresh')}
        </button>
      </div>

      {failed && <div role="alert" className="empty-state">{t('requestLoadFailed')}</div>}
      {!result && loading && <div className="empty-state">{t('loading')}</div>}
      {result && (logCards ? (
        <RequestLogCards
          rows={rows}
          onSelect={onSelect}
          isDark={resolveThemeMode(settings.themeMode, systemPrefersLight()) === 'dark'}
          live={live}
          nowMs={nowMs}
        />
      ) : (
        <RequestsTable
          rows={rows}
          onSelect={onSelect}
          live={live}
          nowMs={nowMs}
        />
      ))}
      {pagination}
    </section>
  )
}
