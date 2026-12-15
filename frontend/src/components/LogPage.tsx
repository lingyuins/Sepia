import { useEffect, useState } from 'react'
import { ChevronLeft, ChevronRight } from 'lucide-react'
import { useTranslation } from '../workspace'
import { useLiveRead } from '../use-live-read'

type Page = { total: number; items: unknown[] }

export function useLogPage<Result extends Page>(path: string, pageSize: number, filters: Record<string, string>, revision: unknown) {
  const [page, setPage] = useState(1)
  const [from, setFrom] = useState('')
  const [to, setTo] = useState('')
  const invalid = Boolean(from && to && new Date(from) > new Date(to))
  const params = new URLSearchParams({ page: String(page), page_size: String(pageSize) })
  for (const [name, value] of Object.entries(filters)) if (value) params.set(name, value)
  if (from) params.set('from', new Date(from).toISOString())
  if (to) params.set('to', new Date(to).toISOString())
  const { data, failed, loading } = useLiveRead<Result>(invalid ? null : path + '?' + params, revision, 180)
  const result = data && Array.isArray(data.items) ? data : undefined
  const total = result?.total ?? 0
  const pages = Math.max(1, Math.ceil(total / pageSize))
  useEffect(() => {
    if (result && page > pages) setPage(pages)
  }, [result, page, pages])
  const t = useTranslation()
  const timeFields = <>
    <label className="request-time-filter">
      <span>{t('logTimeFrom')}</span>
      <input type="datetime-local" step="1" max={to} value={from} onChange={(event) => { setFrom(event.target.value); setPage(1) }} />
    </label>
    <label className="request-time-filter">
      <span>{t('logTimeTo')}</span>
      <input type="datetime-local" step="1" min={from} value={to} onChange={(event) => { setTo(event.target.value); setPage(1) }} />
    </label>
    {invalid && <span role="alert">{t('logTimeInvalid')}</span>}
  </>
  const pagination = result && (
    <div className="table-pagination tabular">
      <span>{total ? (page - 1) * pageSize + 1 : 0}–{Math.min(page * pageSize, total)} / {total}</span>
      <div>
        <button type="button" className="icon-button" disabled={page === 1 || loading} onClick={() => setPage(page - 1)} aria-label={t('previousPage')}><ChevronLeft size={15} /></button>
        <span>{page} / {pages}</span>
        <button type="button" className="icon-button" disabled={page >= pages || loading} onClick={() => setPage(page + 1)} aria-label={t('nextPage')}><ChevronRight size={15} /></button>
      </div>
    </div>
  )
  const clearTime = () => { setFrom(''); setTo(''); setPage(1) }
  return { result, clearTime, failed: failed || Boolean(data && !result), loading, setPage, timeFields, pagination, filtered: Boolean(from || to || Object.values(filters).some(Boolean)) }
}
