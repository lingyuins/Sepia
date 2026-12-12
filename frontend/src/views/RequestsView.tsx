import { useEffect, useMemo, useRef, useState } from 'react'
import {
  Bot,
  ChevronLeft,
  ChevronRight,
  Filter,
  RefreshCw,
  Search,
  X,
} from 'lucide-react'
import { useWorkspace, useTranslation, useLocale, type RequestRecord } from '../workspace'
import { ProviderCell, StatusBadge } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { api, type ApiLiveRequests } from '../api'
import { formatRequestDateTime } from '../analytics'
import { isActiveStatus, requestStatuses, statusMeta } from '../status'
import {
  elapsedSeconds,
  formatElapsedSeconds,
  hasActiveRequests,
  liveProgressMap,
  type LiveRequestProgress,
} from '../request-live'
import { themeSkin } from '../theme'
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
  const { requests, notify, refresh, settings } = useWorkspace()
  const t = useTranslation()
  const [query, setQuery] = useState('')
  const [provider, setProvider] = useState('All providers')
  const [status, setStatus] = useState('All statuses')
  const [page, setPage] = useState(1)
  const pageSize = 8
  const octopus = themeSkin(settings.theme) === 'octopus'

  // The request list is period-independent; analytics/overview period pickers
  // may have left the shared snapshot on a narrower window. Re-read the
  // unfiltered latest records whenever this page opens.
  useEffect(() => {
    refresh(undefined, ['requests']).catch((cause) =>
      notify(cause instanceof Error ? cause.message : String(cause)),
    )
  }, [])

  // Live log stream (Issue #10): while any row is in flight, one 1 s clock
  // drives the elapsed counters AND the progress poll — the gateway keeps
  // only the latest snapshot per stream, so a faster poll would just re-read
  // fresher numbers at a cost the display cannot show. Nothing runs without
  // active rows or while the tab is hidden.
  const active = hasActiveRequests(requests)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [live, setLive] = useState<Map<string, LiveRequestProgress>>(new Map())
  const requestsRef = useRef(requests)
  requestsRef.current = requests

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

  const filtered = useMemo(
    () =>
      requests.filter(
        (row) =>
          `${row.model} ${row.requestedModel} ${row.route} ${row.provider} ${row.key} ${row.id}`
            .toLowerCase()
            .includes(query.toLowerCase()) &&
          (provider === 'All providers' || row.provider === provider) &&
          (status === 'All statuses' || row.status === status),
      ),
    [requests, query, provider, status],
  )

  const pages = Math.max(1, Math.ceil(filtered.length / pageSize))
  const currentPage = Math.min(page, pages)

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
              onClick={() => setQuery('')}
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
            { value: 'All providers', label: t('allProviders') },
            ...Array.from(new Set(requests.map((row) => row.provider))).map((item) => ({
              value: item,
              label: item,
            })),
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
            { value: 'All statuses', label: t('allStatuses') },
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

        <button
          type="button"
          className="button secondary request-refresh"
          onClick={() => {
            refresh(undefined, ['requests', 'analytics']).catch((cause) =>
              notify(cause instanceof Error ? cause.message : String(cause)),
            )
          }}
        >
          <RefreshCw size={14} />
          {t('refresh')}
        </button>
      </div>

      {octopus ? (
        <RequestLogCards
          rows={filtered.slice((currentPage - 1) * pageSize, currentPage * pageSize)}
          onSelect={onSelect}
          isDark={settings.theme !== 'Octopus light'}
          live={live}
          nowMs={nowMs}
        />
      ) : (
        <RequestsTable
          rows={filtered.slice((currentPage - 1) * pageSize, currentPage * pageSize)}
          onSelect={onSelect}
          live={live}
          nowMs={nowMs}
        />
      )}

      <div className="table-pagination tabular">
        <span>
          {filtered.length ? (currentPage - 1) * pageSize + 1 : 0}–
          {Math.min(currentPage * pageSize, filtered.length)} / {filtered.length}
        </span>
        <div>
          <button
            type="button"
            className="icon-button"
            disabled={currentPage === 1}
            onClick={() => setPage(currentPage - 1)}
            aria-label={t('previousPage')}
          >
            <ChevronLeft size={15} />
          </button>
          <span>
            {currentPage} / {pages}
          </span>
          <button
            type="button"
            className="icon-button"
            disabled={currentPage === pages}
            onClick={() => setPage(currentPage + 1)}
            aria-label={t('nextPage')}
          >
            <ChevronRight size={15} />
          </button>
        </div>
      </div>
    </section>
  )
}
