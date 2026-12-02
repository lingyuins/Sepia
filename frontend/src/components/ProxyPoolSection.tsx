import { useEffect, useState } from 'react'
import { ChevronDown, ChevronRight, Globe, Pencil, Plus, RefreshCw, Trash2 } from 'lucide-react'
import { api, type ApiProxyEntry, type ApiProxyHealth, type ApiProxyPool } from '../api'
import { useWorkspace, useTranslation } from '../workspace'
import { DialogActions, Field, Modal, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import type { TranslationKey } from '../i18n'
import {
  emptyProxyEntryDraft,
  emptyProxyPoolDraft,
  mapProxyEntry,
  mapProxyHealth,
  mapProxyPool,
  proxyAddress,
  proxyCoolingDown,
  proxyEntryDraftFrom,
  proxyEntryInput,
  proxyPoolDraftFrom,
  proxyPoolInput,
  proxySchemes,
  validateProxyEntryDraft,
  validateProxyPoolDraft,
  type ProxyEntry,
  type ProxyEntryDraft,
  type ProxyHealth,
  type ProxyPool,
  type ProxyPoolDraft,
} from '../proxy-pool'

function PoolForm({ pool, onClose, onSaved }: { pool: ProxyPool | null; onClose: () => void; onSaved: () => Promise<void> }) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState<ProxyPoolDraft>(() => pool ? proxyPoolDraftFrom(pool) : { ...emptyProxyPoolDraft })
  const [busy, setBusy] = useState(false)
  const update = <K extends keyof ProxyPoolDraft>(key: K, value: ProxyPoolDraft[K]) => setDraft((current) => ({ ...current, [key]: value }))
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    const invalid = validateProxyPoolDraft(draft)
    if (invalid) { notify(t(invalid.key as TranslationKey)); return }
    setBusy(true)
    try {
      await api(pool ? `/api/v1/proxy-pools/${pool.id}` : '/api/v1/proxy-pools', { method: pool ? 'PUT' : 'POST', body: JSON.stringify(proxyPoolInput(draft)) })
      await onSaved()
      notify(t(pool ? 'proxyPoolUpdated' : 'proxyPoolAdded'))
      onClose()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
    finally { setBusy(false) }
  }
  return <form className="ai-service-form" onSubmit={save}>
    <Field label={t('proxyPoolName')} value={draft.name} onChange={(v) => update('name', v)} placeholder="Residential pool" required />
    <div className="ai-service-limits">
      <Field label={t('proxyPoolThreshold')} value={draft.failThreshold} onChange={(v) => update('failThreshold', v)} type="number" hint={t('proxyPoolThresholdHint')} />
      <Field label={t('proxyPoolCooldown')} value={draft.cooldownSeconds} onChange={(v) => update('cooldownSeconds', v)} type="number" hint={t('proxyPoolCooldownHint')} />
    </div>
    <DialogActions onClose={onClose} label={t(pool ? 'saveChanges' : 'proxyPoolAdd')} disabled={busy} />
  </form>
}

function EntryForm({ poolId, entry, onClose, onSaved }: { poolId: number; entry: ProxyEntry | null; onClose: () => void; onSaved: () => Promise<void> }) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState<ProxyEntryDraft>(() => entry ? proxyEntryDraftFrom(entry) : { ...emptyProxyEntryDraft })
  const [busy, setBusy] = useState(false)
  const update = <K extends keyof ProxyEntryDraft>(key: K, value: ProxyEntryDraft[K]) => setDraft((current) => ({ ...current, [key]: value }))
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    const invalid = validateProxyEntryDraft(draft)
    if (invalid) { notify(t(invalid.key as TranslationKey)); return }
    setBusy(true)
    try {
      await api(entry ? `/api/v1/proxy-pools/${poolId}/entries/${entry.id}` : `/api/v1/proxy-pools/${poolId}/entries`, { method: entry ? 'PUT' : 'POST', body: JSON.stringify(proxyEntryInput(draft)) })
      await onSaved()
      notify(t(entry ? 'proxyEntryUpdated' : 'proxyEntryAdded'))
      onClose()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
    finally { setBusy(false) }
  }
  return <form className="ai-service-form" onSubmit={save}>
    <Dropdown label={t('proxyEntryScheme')} value={draft.scheme} options={proxySchemes.map((scheme) => ({ value: scheme, label: scheme }))} onChange={(v) => update('scheme', v)} />
    <div className="ai-service-limits">
      <Field label={t('proxyEntryHost')} value={draft.host} onChange={(v) => update('host', v)} placeholder="proxy.example.com" required />
      <Field label={t('proxyEntryPort')} value={draft.port} onChange={(v) => update('port', v)} type="number" placeholder="8080" required />
    </div>
    <Field label={t('proxyEntryUsername')} value={draft.username} onChange={(v) => update('username', v)} placeholder={t('proxyEntryOptional')} />
    <Field label={t('proxyEntryPassword')} value={draft.secret} onChange={(v) => update('secret', v)} type="password" placeholder={entry ? t('proxyEntryPasswordKept') : t('proxyEntryOptional')} hint={entry ? t('proxyEntryPasswordKept') : undefined} autoComplete="new-password" />
    <div className="setting-row"><div><h4>{t('enabled')}</h4><p>{t('proxyEntryEnabledHint')}</p></div><div className="setting-control"><Toggle checked={draft.enabled} onChange={() => update('enabled', !draft.enabled)} label={t('enabled')} /></div></div>
    <DialogActions onClose={onClose} label={t(entry ? 'saveChanges' : 'proxyEntryAdd')} disabled={busy} />
  </form>
}

export function ProxyPoolSection() {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [pools, setPools] = useState<ProxyPool[]>([])
  const [expanded, setExpanded] = useState<Set<number>>(new Set())
  const [entries, setEntries] = useState<Record<number, ProxyEntry[]>>({})
  const [health, setHealth] = useState<Record<number, Record<string, ProxyHealth>>>({})
  const [poolEditing, setPoolEditing] = useState<ProxyPool | null>(null)
  const [poolFormOpen, setPoolFormOpen] = useState(false)
  const [entryForm, setEntryForm] = useState<{ poolId: number; entry: ProxyEntry | null } | null>(null)
  const load = async () => {
    try { setPools((await api<ApiProxyPool[]>('/api/v1/proxy-pools')).map(mapProxyPool)) }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const loadEntries = async (poolId: number) => {
    try {
      const [list, healthMap] = await Promise.all([
        api<ApiProxyEntry[]>(`/api/v1/proxy-pools/${poolId}/entries`),
        api<Record<string, ApiProxyHealth>>(`/api/v1/proxy-pools/${poolId}/health`),
      ])
      setEntries((current) => ({ ...current, [poolId]: list.map(mapProxyEntry) }))
      setHealth((current) => ({ ...current, [poolId]: Object.fromEntries(Object.entries(healthMap).map(([id, value]) => [id, mapProxyHealth(value)])) }))
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  useEffect(() => { void load() }, [])
  const toggleExpand = (poolId: number) => {
    setExpanded((current) => {
      const next = new Set(current)
      if (next.has(poolId)) next.delete(poolId)
      else { next.add(poolId); void loadEntries(poolId) }
      return next
    })
  }
  const togglePool = async (pool: ProxyPool) => {
    try {
      await api(`/api/v1/proxy-pools/${pool.id}/enabled`, { method: 'POST', body: JSON.stringify({ enabled: !pool.enabled }) })
      await load()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const removePool = async (pool: ProxyPool) => {
    try { await api(`/api/v1/proxy-pools/${pool.id}`, { method: 'DELETE' }); await load(); notify(t('proxyPoolRemoved')) }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const toggleEntry = async (poolId: number, entry: ProxyEntry) => {
    try {
      await api(`/api/v1/proxy-pools/${poolId}/entries/${entry.id}`, { method: 'PUT', body: JSON.stringify(proxyEntryInput({ ...proxyEntryDraftFrom(entry), enabled: !entry.enabled })) })
      await loadEntries(poolId); await load()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const removeEntry = async (poolId: number, entry: ProxyEntry) => {
    try { await api(`/api/v1/proxy-pools/${poolId}/entries/${entry.id}`, { method: 'DELETE' }); await loadEntries(poolId); await load(); notify(t('proxyEntryRemoved')) }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const now = Date.now()
  return <section className="settings-card glass-panel">
    <div className="settings-card-title"><div><h3>{t('proxyPoolServices')}</h3><p>{t('proxyPoolServicesDescription')}</p></div><button type="button" className="button secondary" onClick={() => { setPoolEditing(null); setPoolFormOpen(true) }}><Plus size={14} />{t('proxyPoolAdd')}</button></div>
    {pools.map((pool) => <div className="proxy-pool-card" key={pool.id}>
      <div className="api-key-row">
        <button type="button" className="icon-button proxy-pool-expand" onClick={() => toggleExpand(pool.id)} aria-label={t('proxyPoolEntries')} aria-expanded={expanded.has(pool.id)}>{expanded.has(pool.id) ? <ChevronDown size={15} /> : <ChevronRight size={15} />}</button>
        <span className="key-icon"><Globe size={17} /></span>
        <div><strong>{pool.name}</strong><span>{t('proxyPoolSummary', { count: pool.entryCount, threshold: pool.failThreshold, cooldown: pool.cooldownSeconds })}</span></div>
        <Toggle checked={pool.enabled} onChange={() => void togglePool(pool)} label={t('toggleNamed', { name: pool.name })} />
        <button type="button" className="icon-button" onClick={() => { setPoolEditing(pool); setPoolFormOpen(true) }} aria-label={t('editNamed', { name: pool.name })}><Pencil size={15} /></button>
        <button type="button" className="icon-button danger-icon" onClick={() => void removePool(pool)} aria-label={t('deleteNamed', { name: pool.name })}><Trash2 size={15} /></button>
      </div>
      {expanded.has(pool.id) && <div className="proxy-pool-entries">
        <div className="proxy-pool-entries-head"><button type="button" className="button text-button" onClick={() => setEntryForm({ poolId: pool.id, entry: null })}><Plus size={12} />{t('proxyEntryAdd')}</button><button type="button" className="button text-button" onClick={() => void loadEntries(pool.id)}><RefreshCw size={12} />{t('proxyHealthRefresh')}</button></div>
        {(entries[pool.id] || []).map((entry) => {
          const entryHealth = health[pool.id]?.[String(entry.id)]
          const cooling = proxyCoolingDown(entryHealth, now)
          return <div className={`api-key-row proxy-entry-row ${entry.enabled ? '' : 'is-disabled'}`} key={entry.id}>
            <div><strong><code>{proxyAddress(entry)}</code></strong><span>{entry.hasSecret ? t('proxyEntryHasSecret') : t('proxyEntryNoSecret')} · {entryHealth ? t('proxyHealthSummary', { failures: entryHealth.consecutiveFailures, latency: entryHealth.lastLatencyMs ?? 0 }) : t('proxyHealthNone')}{cooling ? ` · ${t('proxyCooling')}` : ''}</span>{entryHealth?.lastError && <span className="proxy-entry-error">{entryHealth.lastError}</span>}</div>
            <Toggle checked={entry.enabled} onChange={() => void toggleEntry(pool.id, entry)} label={t('toggleNamed', { name: proxyAddress(entry) })} />
            <button type="button" className="icon-button" onClick={() => setEntryForm({ poolId: pool.id, entry })} aria-label={t('editNamed', { name: proxyAddress(entry) })}><Pencil size={15} /></button>
            <button type="button" className="icon-button danger-icon" onClick={() => void removeEntry(pool.id, entry)} aria-label={t('deleteNamed', { name: proxyAddress(entry) })}><Trash2 size={15} /></button>
          </div>
        })}
        {(entries[pool.id] || []).length === 0 && <div className="empty-state">{t('proxyPoolEntriesEmpty')}</div>}
      </div>}
    </div>)}
    {pools.length === 0 && <div className="empty-state">{t('proxyPoolEmpty')}</div>}
    <Modal open={poolFormOpen} onClose={() => setPoolFormOpen(false)} title={t(poolEditing ? 'proxyPoolEdit' : 'proxyPoolAdd')} description={t('proxyPoolDialogSubtitle')}>
      <PoolForm key={poolEditing?.id || 'new'} pool={poolEditing} onClose={() => setPoolFormOpen(false)} onSaved={load} />
    </Modal>
    <Modal open={entryForm !== null} onClose={() => setEntryForm(null)} title={t(entryForm?.entry ? 'proxyEntryEdit' : 'proxyEntryAdd')} description={t('proxyEntryDialogSubtitle')}>
      {entryForm && <EntryForm key={`${entryForm.poolId}-${entryForm.entry?.id || 'new'}`} poolId={entryForm.poolId} entry={entryForm.entry} onClose={() => setEntryForm(null)} onSaved={async () => { await loadEntries(entryForm.poolId); await load() }} />}
    </Modal>
  </section>
}