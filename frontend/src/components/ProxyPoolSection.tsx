import { useEffect, useState } from 'react'
import { ChevronDown, ChevronRight, ClipboardPaste, Globe, Pencil, Plus, RefreshCw, Rss, Trash2 } from 'lucide-react'
import { api, type ApiProxyEntry, type ApiProxyHealth, type ApiProxyPool, type ApiProxySubscription, type ApiTunnelStatus } from '../api'
import { useWorkspace, useTranslation } from '../workspace'
import { DialogActions, Field, InfoTip, Modal, StatusText, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import type { TranslationKey } from '../i18n'
import {
  emptyProxyEntryDraft,
  emptyProxyPoolDraft,
  emptyProxySubscriptionDraft,
  mapProxyEntry,
  mapProxyHealth,
  mapProxyPool,
  mapProxySubscription,
  proxyAddress,
  proxyCoolingDown,
  proxyEntryDraftFrom,
  proxyEntryInput,
  proxyPoolDraftFrom,
  proxyPoolInput,
  proxySubscriptionDraftFrom,
  proxySubscriptionFormats,
  proxySubscriptionInput,
  proxySchemes,
  validateProxyEntryDraft,
  validateProxyImportBody,
  validateProxyPoolDraft,
  validateProxySubscriptionDraft,
  type ProxyEntry,
  type ProxyEntryDraft,
  type ProxyHealth,
  type ProxyPool,
  type ProxyPoolDraft,
  type ProxySubscription,
  type ProxySubscriptionDraft,
} from '../proxy-pool'

function PoolForm({ pool, onClose, onSaved }: { pool: ProxyPool | null; onClose: () => void; onSaved: () => Promise<void> }) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState<ProxyPoolDraft>(() => pool ? proxyPoolDraftFrom(pool) : { ...emptyProxyPoolDraft })
  const [busy, setBusy] = useState(false)
  const update = <K extends keyof ProxyPoolDraft>(key: K, value: ProxyPoolDraft[K]) => setDraft((current) => ({ ...current, [key]: value }))
  const save = async (event: React.FormEvent) => {
    // The dialog portals into the Settings <form>; React events still bubble
    // through the component tree, so stop propagation or the outer save fires.
    event.preventDefault()
    event.stopPropagation()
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
    event.stopPropagation()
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

function SubscriptionForm({ poolId, subscription, onClose, onSaved }: { poolId: number; subscription: ProxySubscription | null; onClose: () => void; onSaved: () => Promise<void> }) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState<ProxySubscriptionDraft>(() => subscription ? proxySubscriptionDraftFrom(subscription) : { ...emptyProxySubscriptionDraft })
  const [busy, setBusy] = useState(false)
  const update = <K extends keyof ProxySubscriptionDraft>(key: K, value: ProxySubscriptionDraft[K]) => setDraft((current) => ({ ...current, [key]: value }))
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    event.stopPropagation()
    const invalid = validateProxySubscriptionDraft(draft, subscription !== null)
    if (invalid) { notify(t(invalid.key as TranslationKey)); return }
    setBusy(true)
    try {
      await api(subscription ? `/api/v1/proxy-pools/${poolId}/subscriptions/${subscription.id}` : `/api/v1/proxy-pools/${poolId}/subscriptions`, { method: subscription ? 'PUT' : 'POST', body: JSON.stringify(proxySubscriptionInput(draft)) })
      await onSaved()
      notify(t(subscription ? 'proxySubscriptionUpdated' : 'proxySubscriptionAdded'))
      onClose()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
    finally { setBusy(false) }
  }
  return <form className="ai-service-form" onSubmit={save}>
    <Field label={t('proxySubscriptionUrl')} value={draft.url} onChange={(v) => update('url', v)} placeholder="https://example.com/sub?token=…" required={subscription === null} hint={subscription ? t('proxySubscriptionUrlKept') : undefined} />
    <div className="ai-service-limits">
      <Dropdown label={t('proxySubscriptionFormat')} value={draft.format} options={proxySubscriptionFormats.map((format) => ({ value: format, label: format }))} onChange={(v) => update('format', v)} />
      <Field label={t('proxySubscriptionRefresh')} value={draft.refreshSeconds} onChange={(v) => update('refreshSeconds', v)} type="number" hint={t('proxySubscriptionRefreshHint')} />
    </div>
    <div className="setting-row"><div><h4>{t('enabled')}</h4><p>{t('proxySubscriptionEnabledHint')}</p></div><div className="setting-control"><Toggle checked={draft.enabled} onChange={() => update('enabled', !draft.enabled)} label={t('enabled')} /></div></div>
    <DialogActions onClose={onClose} label={t(subscription ? 'saveChanges' : 'proxySubscriptionAdd')} disabled={busy} />
  </form>
}

function ImportForm({ poolId, onClose, onSaved }: { poolId: number; onClose: () => void; onSaved: () => Promise<void> }) {
  const { notify } = useWorkspace()
  const t = useTranslation()
  const [body, setBody] = useState('')
  const [busy, setBusy] = useState(false)
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    event.stopPropagation()
    const invalid = validateProxyImportBody(body)
    if (invalid) { notify(t(invalid.key as TranslationKey)); return }
    setBusy(true)
    try {
      const result = await api<{ imported: number; skipped: number }>(`/api/v1/proxy-pools/${poolId}/entries/import`, { method: 'POST', body: JSON.stringify({ body }) })
      await onSaved()
      notify(t('proxyImportResult', { imported: result.imported, skipped: result.skipped }))
      onClose()
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
    finally { setBusy(false) }
  }
  return <form className="ai-service-form" onSubmit={save}>
    <label className="form-field"><span className="field-label">{t('proxyImportBody')}<InfoTip size={12} text={t('proxyImportHint')} /></span><textarea className="field proxy-import-body" rows={6} value={body} onChange={(event) => setBody(event.target.value)} placeholder={t('proxyImportPlaceholder')} spellCheck={false} /></label>
    <DialogActions onClose={onClose} label={t('proxyImportSubmit')} disabled={busy} />
  </form>
}

export function ProxyPoolSection() {
  const { notify, providersRevision } = useWorkspace()
  const t = useTranslation()
  const [pools, setPools] = useState<ProxyPool[]>([])
  const [expanded, setExpanded] = useState<Set<number>>(new Set())
  const [entries, setEntries] = useState<Record<number, ProxyEntry[]>>({})
  const [health, setHealth] = useState<Record<number, Record<string, ProxyHealth>>>({})
  const [subscriptions, setSubscriptions] = useState<Record<number, ProxySubscription[]>>({})
  const [poolEditing, setPoolEditing] = useState<ProxyPool | null>(null)
  const [poolFormOpen, setPoolFormOpen] = useState(false)
  const [entryForm, setEntryForm] = useState<{ poolId: number; entry: ProxyEntry | null } | null>(null)
  const [subscriptionForm, setSubscriptionForm] = useState<{ poolId: number; subscription: ProxySubscription | null } | null>(null)
  const [importForm, setImportForm] = useState<number | null>(null)
  const [refreshingSub, setRefreshingSub] = useState<number | null>(null)
  const load = async () => {
    try {
      const list = await api<ApiProxyPool[]>('/api/v1/proxy-pools')
      setPools(list.map(mapProxyPool))
    }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const loadEntries = async (poolId: number) => {
    try {
      const [list, healthMap, subs] = await Promise.all([
        api<ApiProxyEntry[]>(`/api/v1/proxy-pools/${poolId}/entries`),
        api<Record<string, ApiProxyHealth>>(`/api/v1/proxy-pools/${poolId}/health`),
        api<ApiProxySubscription[]>(`/api/v1/proxy-pools/${poolId}/subscriptions`),
      ])
      setEntries((current) => ({ ...current, [poolId]: list.map(mapProxyEntry) }))
      setHealth((current) => ({ ...current, [poolId]: Object.fromEntries(Object.entries(healthMap).map(([id, value]) => [id, mapProxyHealth(value)])) }))
      setSubscriptions((current) => ({ ...current, [poolId]: subs.map(mapProxySubscription) }))
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  // Reload when a refresh touched the providers domain (SSE pushes included),
  // not only on mount — pools/entries changed by another browser must appear.
  // Requests/analytics-only refreshes never trigger this (no request storm).
  useEffect(() => {
    void load()
    for (const poolId of expanded) void loadEntries(poolId)
    // load/loadEntries/expanded are intentionally read fresh, not dependencies.
  }, [providersRevision])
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
  const toggleSubscription = async (poolId: number, subscription: ProxySubscription) => {
    try {
      await api(`/api/v1/proxy-pools/${poolId}/subscriptions/${subscription.id}`, { method: 'PUT', body: JSON.stringify(proxySubscriptionInput({ ...proxySubscriptionDraftFrom(subscription), enabled: !subscription.enabled })) })
      await loadEntries(poolId)
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const removeSubscription = async (poolId: number, subscription: ProxySubscription) => {
    try { await api(`/api/v1/proxy-pools/${poolId}/subscriptions/${subscription.id}`, { method: 'DELETE' }); await loadEntries(poolId); await load(); notify(t('proxySubscriptionRemoved')) }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const refreshSubscription = async (poolId: number, subscription: ProxySubscription) => {
    setRefreshingSub(subscription.id)
    try { await api(`/api/v1/proxy-pools/${poolId}/subscriptions/${subscription.id}/refresh`, { method: 'POST' }); await loadEntries(poolId); await load(); notify(t('proxySubscriptionRefreshed')) }
    catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
    finally { setRefreshingSub(null) }
  }
  const now = Date.now()
  return <section className="settings-card glass-panel">
    <div className="settings-card-title"><div><h3>{t('proxyPoolServices')}</h3><p>{t('proxyPoolServicesDescription')}</p></div><button type="button" className="button secondary" onClick={() => { setPoolEditing(null); setPoolFormOpen(true) }}><Plus size={14} />{t('proxyPoolAdd')}</button></div>
    {/* sing-box status lives in the Settings → Proxy tunnel card (TunnelStatusCard). */}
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
        <div className="proxy-subscriptions">
          <div className="proxy-pool-entries-head"><span className="proxy-subscriptions-title">{t('proxySubscriptionTitle')}<InfoTip size={12} text={t('proxySubscriptionHint')} /></span><button type="button" className="button text-button" onClick={() => setSubscriptionForm({ poolId: pool.id, subscription: null })}><Plus size={12} />{t('proxySubscriptionAdd')}</button></div>
          {(subscriptions[pool.id] || []).map((subscription) => <div className={`api-key-row proxy-entry-row ${subscription.enabled ? '' : 'is-disabled'}`} key={subscription.id}>
            <span className="key-icon"><Rss size={15} /></span>
            <div><strong><code>{subscription.urlMasked}</code></strong><span>{subscription.format} · {t('proxySubscriptionSummary', { imported: subscription.lastImported, skipped: subscription.lastSkipped })} · {subscription.lastRefreshedAt ? subscription.lastRefreshedAt.slice(0, 16).replace('T', ' ') : t('proxySubscriptionNever')}</span>{subscription.lastError && <span className="proxy-entry-error">{subscription.lastError}</span>}</div>
            <button type="button" className="icon-button" disabled={refreshingSub === subscription.id} onClick={() => void refreshSubscription(pool.id, subscription)} aria-label={t('proxySubscriptionRefreshNow')}><RefreshCw size={15} /></button>
            <Toggle checked={subscription.enabled} onChange={() => void toggleSubscription(pool.id, subscription)} label={t('toggleNamed', { name: subscription.urlMasked })} />
            <button type="button" className="icon-button" onClick={() => setSubscriptionForm({ poolId: pool.id, subscription })} aria-label={t('editNamed', { name: subscription.urlMasked })}><Pencil size={15} /></button>
            <button type="button" className="icon-button danger-icon" onClick={() => void removeSubscription(pool.id, subscription)} aria-label={t('deleteNamed', { name: subscription.urlMasked })}><Trash2 size={15} /></button>
          </div>)}
          {(subscriptions[pool.id] || []).length === 0 && <div className="empty-state">{t('proxySubscriptionEmpty')}</div>}
        </div>
        <div className="proxy-pool-entries-head"><button type="button" className="button text-button" onClick={() => setEntryForm({ poolId: pool.id, entry: null })}><Plus size={12} />{t('proxyEntryAdd')}</button><button type="button" className="button text-button" onClick={() => setImportForm(pool.id)}><ClipboardPaste size={12} />{t('proxyImportTitle')}</button><button type="button" className="button text-button" onClick={() => void loadEntries(pool.id)}><RefreshCw size={12} />{t('proxyHealthRefresh')}</button></div>
        {(entries[pool.id] || []).map((entry) => {
          const entryHealth = health[pool.id]?.[String(entry.id)]
          const cooling = proxyCoolingDown(entryHealth, now)
          return <div className={`api-key-row proxy-entry-row ${entry.enabled ? '' : 'is-disabled'}`} key={entry.id}>
            <div><strong><code>{proxyAddress(entry)}</code></strong><span>{entry.isTunnel ? `${entry.scheme} · ${entry.host}:${entry.port} · ` : ''}{entry.source === 'subscription' ? `${t('proxyEntryFromSubscription')} · ` : ''}{entry.hasSecret || entry.isTunnel ? t('proxyEntryHasSecret') : t('proxyEntryNoSecret')} · {entryHealth ? t('proxyHealthSummary', { failures: entryHealth.consecutiveFailures, latency: entryHealth.lastLatencyMs ?? 0 }) : t('proxyHealthNone')}{cooling ? ` · ${t('proxyCooling')}` : ''}</span>{entryHealth?.lastError && <span className="proxy-entry-error">{entryHealth.lastError}</span>}</div>
            <Toggle checked={entry.enabled} onChange={() => void toggleEntry(pool.id, entry)} label={t('toggleNamed', { name: proxyAddress(entry) })} />
            {!entry.isTunnel && <button type="button" className="icon-button" onClick={() => setEntryForm({ poolId: pool.id, entry })} aria-label={t('editNamed', { name: proxyAddress(entry) })}><Pencil size={15} /></button>}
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
    <Modal open={subscriptionForm !== null} onClose={() => setSubscriptionForm(null)} title={t(subscriptionForm?.subscription ? 'proxySubscriptionEdit' : 'proxySubscriptionAdd')} description={t('proxySubscriptionHint')}>
      {subscriptionForm && <SubscriptionForm key={`${subscriptionForm.poolId}-${subscriptionForm.subscription?.id || 'new'}`} poolId={subscriptionForm.poolId} subscription={subscriptionForm.subscription} onClose={() => setSubscriptionForm(null)} onSaved={async () => { await loadEntries(subscriptionForm.poolId); await load() }} />}
    </Modal>
    <Modal open={importForm !== null} onClose={() => setImportForm(null)} title={t('proxyImportTitle')} description={t('proxyImportHint')}>
      {importForm !== null && <ImportForm key={importForm} poolId={importForm} onClose={() => setImportForm(null)} onSaved={async () => { await loadEntries(importForm); await load() }} />}
    </Modal>
  </section>
}

// Always-visible sing-box sidecar status: state, version, binary path and inlet
// readiness, polled every 5 s to match the supervisor's reconcile cadence.
export function TunnelStatusCard() {
  const t = useTranslation()
  const [tunnel, setTunnel] = useState<ApiTunnelStatus | null>(null)
  useEffect(() => {
    let active = true
    const load = async () => {
      try {
        const status = await api<ApiTunnelStatus>('/api/v1/proxy-pools/tunnel')
        if (active) setTunnel(status)
      } catch { /* transient poll failure keeps the last known state */ }
    }
    void load()
    const timer = window.setInterval(() => void load(), 5000)
    return () => { active = false; window.clearInterval(timer) }
  }, [])
  return <div className="proxy-tunnel-status">
    {tunnel ? <>
      <span><StatusText tone={tunnel.state === 'running' ? 'positive' : tunnel.state === 'error' ? 'danger' : tunnel.state === 'downloading' ? 'warning' : 'neutral'}>{t(tunnel.state === 'running' ? 'tunnelStatusRunning' : tunnel.state === 'downloading' ? 'tunnelStatusDownloading' : tunnel.state === 'error' ? 'tunnelStatusError' : 'tunnelStatusIdle')}</StatusText>{tunnel.entries > 0 && <> · {t('tunnelReadySummary', { ready: tunnel.ready, entries: tunnel.entries })}</>}</span>
      {tunnel.version && <span className="proxy-tunnel-detail">{t('tunnelVersion')}: <code>{tunnel.version}</code></span>}
      {tunnel.binary_path && <span className="proxy-tunnel-detail">{t('tunnelBinaryPath')}: <code>{tunnel.binary_path}</code></span>}
      {tunnel.error && <span className="proxy-entry-error">{tunnel.error}</span>}
    </> : <span>{t('loading')}</span>}
    <InfoTip size={12} text={t('tunnelStatusHint')} />
  </div>
}