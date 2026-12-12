import { useCallback, useEffect, useMemo, useState } from 'react'
import { CheckCircle2, ChevronRight, Filter, RefreshCw, Search, XCircle } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { api } from '../api'
import { formatRequestDateTime } from '../analytics'
import { SectionHeading, StatusText, Toggle, InfoTip } from '../components/UI'
import { Dropdown } from '../components/Dropdown'

// Wire shape of `GET /api/v1/audit` (`Store::mcp_audit`, newest first).
type AuditRecord = {
  id: number
  client_key_id: number | null
  key_name: string
  tool: string
  write: boolean
  ok: boolean
  error: string | null
  args_summary: string
  client_ip: string | null
  created_at: string
}

const AUDIT_LIMIT = 200

// The MCP audit trail is its own destination (the reference console lists it
// under Records): one row per tool call, including unauthorized writes and
// unknown-tool probes, with arguments masked server-side.
export function AuditView() {
  const t = useTranslation()
  const locale = useLocale()
  const [records, setRecords] = useState<AuditRecord[]>([])
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [query, setQuery] = useState('')
  const [onlyFailed, setOnlyFailed] = useState(false)
  const [tool, setTool] = useState('all')

  const load = useCallback(async () => {
    setState('loading')
    try {
      setRecords(await api<AuditRecord[]>(`/api/v1/audit?limit=${AUDIT_LIMIT}`))
      setState('ready')
    } catch {
      setState('error')
    }
  }, [])

  useEffect(() => {
    void load()
  }, [load])

  const tools = useMemo(
    () => [...new Set(records.map((record) => record.tool))].sort((a, b) => a.localeCompare(b)),
    [records],
  )

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase()
    return records.filter((record) => {
      if (onlyFailed && record.ok) return false
      if (tool !== 'all' && record.tool !== tool) return false
      if (!needle) return true
      return [record.tool, record.key_name, record.args_summary, record.error ?? '', record.client_ip ?? '']
        .join(' ')
        .toLowerCase()
        .includes(needle)
    })
  }, [records, query, onlyFailed, tool])

  return (
    <>
      <SectionHeading
        eyebrow={t('audit')}
        title={t('audit')}
        description={t('auditSubtitle')}
        action={
          <button type="button" className="button secondary" disabled={state === 'loading'} onClick={() => void load()}>
            <RefreshCw size={15} className={state === 'loading' ? 'spin' : ''} />
            {t('refresh')}
          </button>
        }
      />

      <section className="management-panel glass-panel">
        <div className="toolbar-row audit-toolbar">
          <label className="search-field">
            <Search size={15} />
            <input
              type="search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder={t('auditSearchPlaceholder')}
              aria-label={t('auditSearchPlaceholder')}
            />
          </label>
          <Dropdown
            className="filter-select audit-tool-select"
            variant="compact"
            icon={<Filter size={14} />}
            label={t('auditTool')}
            value={tool}
            options={[
              { value: 'all', label: t('auditAllTools') },
              ...tools.map((name) => ({ value: name, label: name })),
            ]}
            onChange={setTool}
          />
          <label className="audit-failures">
            <Toggle label={t('auditOnlyFailed')} checked={onlyFailed} onChange={() => setOnlyFailed((value) => !value)} />
            {t('auditOnlyFailed')}
          </label>
          <span className="toolbar-count tabular">
            {t('auditCount', { count: visible.length })}
            <InfoTip text={t('auditWindowNote')} />
          </span>
        </div>

        {state === 'error' ? (
          <div className="empty-state">
            <p>{t('auditLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : visible.length ? (
          <table className="management-table audit-table">
            <thead>
              <tr>
                <th className="audit-time">{t('time')}</th>
                <th className="audit-tool">{t('auditTool')}</th>
                <th className="audit-key">{t('auditKey')}</th>
                <th className="audit-access">{t('auditAccess')}</th>
                <th className="audit-result">{t('auditResult')}</th>
                <th className="audit-source">{t('auditSource')}</th>
                <th>{t('auditArguments')} <InfoTip text={t('auditRetentionNote')} /></th>
              </tr>
            </thead>
            <tbody>
              {visible.map((record) => (
                <tr key={record.id}>
                  <td className="audit-time mono">{formatRequestDateTime(record.created_at, locale)}</td>
                  <td className="audit-tool"><code>{record.tool}</code></td>
                  <td className="audit-key" data-label={t('auditKey')}>{record.key_name || '—'}</td>
                  <td className="audit-access">
                    <StatusText tone={record.write ? 'warning' : 'neutral'}>
                      {record.write ? t('auditWrite') : t('auditRead')}
                    </StatusText>
                  </td>
                  <td className="audit-result">
                    <StatusText tone={record.ok ? 'positive' : 'danger'}>
                      {record.ok ? <CheckCircle2 size={14} /> : <XCircle size={14} />}
                      {record.ok ? t('auditOk') : t('auditFailed')}
                    </StatusText>
                  </td>
                  <td className="audit-source mono" data-label={t('auditSource')}>{record.client_ip ?? '—'}</td>
                  <td className="audit-args">
                    {record.error || (record.args_summary && record.args_summary !== '{}') ? (
                      <details>
                        <summary>
                          <ChevronRight size={15} />
                          <span>
                            <code>{record.args_summary || '—'}</code>
                            {record.error && <span className="audit-error">{record.error}</span>}
                          </span>
                        </summary>
                      </details>
                    ) : <code>{record.args_summary || '—'}</code>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : state === 'ready' && (
          <div className="empty-state">
            {records.length === 0 ? t('auditEmpty') : (
              <>
                {t('auditNoMatch')}
                <button type="button" className="button text-button" onClick={() => {
                  setQuery('')
                  setTool('all')
                  setOnlyFailed(false)
                }}>
                  {t('clearFilters')}
                </button>
              </>
            )}
          </div>
        )}
        {state === 'loading' && <div className="empty-state compact-empty">{t('loading')}</div>}
      </section>
    </>
  )
}
