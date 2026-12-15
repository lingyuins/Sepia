import { useState } from 'react'
import { CheckCircle2, ChevronRight, Filter, RefreshCw, Search, XCircle } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { useLogPage } from '../components/LogPage'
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
type AuditPage = { items: AuditRecord[]; total: number; page: number; page_size: number; tools: string[] }
const AUDIT_PAGE_SIZE = 25

// The MCP audit trail is its own destination (the reference console lists it
// under Records): one row per tool call, including unauthorized writes and
// unknown-tool probes, with arguments masked server-side.
export function AuditView() {
  const t = useTranslation()
  const locale = useLocale()
  const [revision, setRevision] = useState(0)
  const load = () => setRevision((value) => value + 1)
  const [query, setQuery] = useState('')
  const [onlyFailed, setOnlyFailed] = useState(false)
  const [tool, setTool] = useState('')
  const { result, loading, failed, timeFields, pagination, filtered, clearTime, setPage } = useLogPage<AuditPage>(
    '/api/v1/audit', AUDIT_PAGE_SIZE, { search: query.trim(), tool, only_failed: onlyFailed ? 'true' : '' }, revision,
  )
  const tools = result?.tools ?? (tool ? [tool] : [])
  const records = result?.items ?? []
  const total = result?.total ?? 0

  return (
    <>
      <SectionHeading
        eyebrow={t('audit')}
        title={t('audit')}
        description={t('auditSubtitle')}
        action={
          <button type="button" className="button secondary" disabled={loading} onClick={() => void load()}>
            <RefreshCw size={15} className={loading ? 'spin' : ''} />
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
              onChange={(event) => { setQuery(event.target.value); setPage(1) }}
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
              { value: '', label: t('auditAllTools') },
              ...tools.map((name) => ({ value: name, label: name })),
            ]}
            onChange={(value) => { setTool(value); setPage(1) }}
          />
          <label className="audit-failures">
            <Toggle label={t('auditOnlyFailed')} checked={onlyFailed} onChange={() => { setOnlyFailed((value) => !value); setPage(1) }} />
            {t('auditOnlyFailed')}
          </label>
          {timeFields}
          <span className="toolbar-count tabular">
            {t('auditCount', { count: total })}
            <InfoTip text={t('auditWindowNote')} />
          </span>
        </div>

        {failed ? (
          <div className="empty-state">
            <p>{t('auditLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : records.length ? (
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
              {records.map((record) => (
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
        ) : result && (
          <div className="empty-state">
            {filtered ? t('auditNoMatch') : t('auditEmpty')}
            {filtered && <button type="button" className="button text-button" onClick={() => {
              setQuery('')
              setTool('')
              setOnlyFailed(false)
              clearTime()
            }}>{t('clearFilters')}</button>}
          </div>
        )}
        {loading && <div className="empty-state compact-empty">{t('loading')}</div>}
        {pagination}
      </section>
    </>
  )
}
