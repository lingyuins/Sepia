import { useCallback, useEffect, useMemo, useState } from 'react'
import { Filter, RefreshCw, Search } from 'lucide-react'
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
          <button type="button" className="button" onClick={() => void load()}>
            <RefreshCw size={15} />
            {t('refresh')}
          </button>
        }
      />

      <div className="toolbar-row glass-panel">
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
          icon={<Filter size={13} />}
          label={t('auditTool')}
          value={tool}
          options={[
            { value: 'all', label: t('auditAllTools') },
            ...tools.map((name) => ({ value: name, label: name })),
          ]}
          onChange={setTool}
        />
        <Toggle label={t('auditOnlyFailed')} checked={onlyFailed} onChange={() => setOnlyFailed((value) => !value)} />
        <span className="toolbar-count tabular">
          {t('auditCount', { count: visible.length })}
          <InfoTip text={t('auditWindowNote')} />
        </span>
      </div>

      <section className="settings-card glass-panel">
        {state === 'error' ? (
          <div className="empty-state">
            <p>{t('auditLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : (
          <div className="table-scroll">
            <table className="requests-table overview-table">
              <thead>
                <tr>
                  <th>{t('time')}</th>
                  <th>{t('auditTool')}</th>
                  <th>{t('auditKey')}</th>
                  <th>{t('auditAccess')}</th>
                  <th>{t('auditResult')}</th>
                  <th>{t('auditSource')}</th>
                  <th>{t('auditArguments')}</th>
                </tr>
              </thead>
              <tbody>
                {visible.map((record) => (
                  <tr key={record.id}>
                    <td className="tabular mono">{formatRequestDateTime(record.created_at, locale)}</td>
                    <td>
                      <code className="mono">{record.tool}</code>
                    </td>
                    <td>{record.key_name || '—'}</td>
                    <td>
                      <StatusText tone={record.write ? 'warning' : 'neutral'}>
                        {record.write ? t('auditWrite') : t('auditRead')}
                      </StatusText>
                    </td>
                    <td>
                      <StatusText tone={record.ok ? 'positive' : 'danger'}>
                        {record.ok ? t('auditOk') : t('auditFailed')}
                      </StatusText>
                      {record.error && <span className="muted audit-error">{record.error}</span>}
                    </td>
                    <td className="mono">{record.client_ip ?? '—'}</td>
                    <td className="audit-args" title={record.args_summary}>
                      {record.args_summary || '—'}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        {state === 'ready' && records.length === 0 && (
          <div className="empty-state">{t('auditEmpty')}</div>
        )}
        {state === 'loading' && <div className="empty-state compact-empty">{t('loading')}</div>}
        <p className="setting-note">{t('auditRetentionNote')}</p>
      </section>
    </>
  )
}
