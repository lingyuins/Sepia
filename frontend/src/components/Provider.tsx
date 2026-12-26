import { useEffect, useState } from 'react'
import { Activity, AlertCircle, Check, ChevronDown, Copy, Play, Plus, RefreshCw, Search, Settings2, Trash2, X } from 'lucide-react'
import { DialogActions, Field, InfoTip, Modal, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import { api, modelSyncStatusOf, type ApiProxyPool, type ProviderKeyDraft } from '../api'
import { openAIEndpointPolicies, protocolOf, useTranslation, useWorkspace, type OpenAIEndpointPolicy, type Provider, type ProviderEndpoint, type ProviderModelSyncStatus } from '../workspace'
import { addSelectedModels, filterModels, mergeDetectedModels } from '../fetch-models'
import { RewriteEditor } from './RewriteEditor'
import { ChannelGroupsDialog } from './ChannelGroupsDialog'
import { rewriteCount, rewriteOf, validateRewrite, type RewriteConfig } from '../rewrite'
import { detectedKeyScope, planProviderKeySave, updateProviderKeyValue, type ProviderEndpointDraftState, type ProviderKeyDraftState } from '../key-drafts'
export type { Provider } from '../workspace'
export type { ProviderKeyDraft } from '../api'

type KeyCheck = { ok: boolean; models: string[]; latency_ms: number; error: string | null }
type KeyProbe = { ok: boolean; model: string; latency_ms: number; endpoint: string; error: string | null }
type KeyDraft = ProviderKeyDraftState<KeyCheck, KeyProbe>
type EndpointDraft = ProviderEndpointDraftState & { endpoint: string }
let keyDraftId = 0
let endpointDraftId = 0
const createKeyDraft = (endpointId: number, configured = false, models: string[] | null = null, storedId: number | null = null): KeyDraft => ({ id: ++keyDraftId, value: '', configured, models, error: null, check: null, probe: null, endpointId, storedId })
const initialDrafts = (provider?: Provider | null): { endpoints: EndpointDraft[]; keys: KeyDraft[] } => {
  if (!provider) {
    const first = ++endpointDraftId
    return { endpoints: [{ id: first, storedId: null, endpoint: '' }], keys: [createKeyDraft(first)] }
  }
  const entries = provider.endpoints.length
    ? provider.endpoints
    : [{ id: -1, endpoint: provider.endpoint, keys: (provider.keyScopes || []).map((scope) => ({ id: scope.id, models: scope.models })) }]
  const endpoints: EndpointDraft[] = entries.map((entry) => ({ id: ++endpointDraftId, storedId: entry.id > 0 ? entry.id : null, endpoint: entry.endpoint }))
  const keys = entries.flatMap((entry, index) => {
    const local = endpoints[index].id
    if (entry.keys.length) return entry.keys.map((scope) => createKeyDraft(local, true, scope.models, scope.id > 0 ? scope.id : null))
    return Array.from({ length: Math.max(provider.keyCount || 1, 1) }, () => createKeyDraft(local, true))
  })
  return { endpoints, keys }
}
const maskKey = (value: string) => value.length > 12 ? `${value.slice(0, 4)}…${value.slice(-4)}` : '••••'

export function ProviderMark({ name, short, color, small = false }: Pick<Provider, 'name' | 'short' | 'color'> & { small?: boolean }) {
  return <span className={`provider-mark ${small ? 'small' : ''}`} style={{ background: `${color}14`, color }} aria-label={name}>{short}</span>
}

export function ProviderDialog({ open, onClose, onSave, onDelete, onTest, provider }: { open: boolean; onClose: () => void; onSave: (provider: Provider, keys: ProviderKeyDraft[], removedKeyIds: number[]) => Promise<void>; onDelete?: () => void; onTest?: (provider: Provider, keyId?: number, secret?: string) => Promise<string[]>; provider?: Provider | null }) {
  const [name, setName] = useState('')
  const { channelGroups, plugins, notify, run } = useWorkspace()
  const t = useTranslation()
  const [family, setFamily] = useState<'openai' | 'anthropic' | 'gemini'>('openai')
  const [openAIPolicy, setOpenAIPolicy] = useState<OpenAIEndpointPolicy>('openai')
  const type = family === 'openai' ? openAIPolicy : family
  const [group, setGroup] = useState('official')
  const [mode, setMode] = useState<'single' | 'unified'>('single')
  const [pluginId, setPluginId] = useState('')
  const [endpointDrafts, setEndpointDrafts] = useState<EndpointDraft[]>(() => initialDrafts(provider).endpoints)
  const [enabled, setEnabled] = useState(provider?.enabled ?? true)
  const [testing, setTesting] = useState(false)
  const [keyDrafts, setKeyDrafts] = useState<KeyDraft[]>(() => initialDrafts(provider).keys)
  const [groupOpen, setGroupOpen] = useState(false)
  const [models, setModels] = useState<string[]>(provider?.modelsList || [])
  const [autoSyncModels, setAutoSyncModels] = useState(provider?.autoSyncModels ?? false)
  const [modelSyncBusy, setModelSyncBusy] = useState(false)
  // Outcome of the sync run inside this dialog, a clean run included; the
  // provider row the dialog was opened from keeps the status from before it.
  const [modelSyncRun, setModelSyncRun] = useState<{ status: ProviderModelSyncStatus | null } | null>(null)
  const [modelDraft, setModelDraft] = useState('')
  const [modelSettingsOpen, setModelSettingsOpen] = useState(false)
  const [fetchOpen, setFetchOpen] = useState(false)
  const [fetchQuery, setFetchQuery] = useState('')
  const [fetching, setFetching] = useState(false)
  const [fetchResults, setFetchResults] = useState<{ keyId: number; models: string[] | null; error: string | null }[]>([])
  const [removedKeyIds, setRemovedKeyIds] = useState<number[]>([])
  const [probing, setProbing] = useState(false)
  const [scopeDetecting, setScopeDetecting] = useState<number[]>([])
  const [selectedModels, setSelectedModels] = useState<string[]>([])
  const [rewrite, setRewrite] = useState<RewriteConfig>(() => rewriteOf(provider))
  const [proxyPoolId, setProxyPoolId] = useState<number | null>(provider?.proxyPoolId ?? null)
  const [proxyPools, setProxyPools] = useState<ApiProxyPool[]>([])
  const [monitorEnabled, setMonitorEnabled] = useState(provider?.monitor?.enabled ?? false)
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [autoSyncOpen, setAutoSyncOpen] = useState(true)
  const [monitorOpen, setMonitorOpen] = useState(true)
  const [rewriteOpen, setRewriteOpen] = useState(false)
  useEffect(() => {
    if (!open) return
    const nextType = provider ? protocolOf(provider) : 'openai'
    const drafts = initialDrafts(provider)
    setName(provider?.name || '')
    if (nextType === 'anthropic' || nextType === 'gemini') {
      setFamily(nextType)
      setOpenAIPolicy('openai')
    } else {
      setFamily('openai')
      setOpenAIPolicy(nextType)
    }
    setGroup(provider?.group || 'official')
    setMode(provider?.mode || 'single')
    setPluginId(provider?.pluginId || '')
    setEndpointDrafts(drafts.endpoints)
    setEnabled(provider?.enabled ?? true)
    setKeyDrafts(drafts.keys)
    setModels([...(provider?.modelsList || [])])
    setAutoSyncModels(provider?.autoSyncModels ?? false)
    setModelSyncBusy(false)
    setModelSyncRun(null)
    setModelDraft('')
    setModelSettingsOpen(false)
    setFetchOpen(false)
    setFetchResults([])
    setRemovedKeyIds([])
    setProbing(false)
    setScopeDetecting([])
    setGroupOpen(false)
    setTesting(false)
    setRewrite(rewriteOf(provider))
    setProxyPoolId(provider?.proxyPoolId ?? null)
    setMonitorEnabled(provider?.monitor?.enabled ?? false)
    setAdvancedOpen(false)
    setAutoSyncOpen(true)
    setMonitorOpen(true)
    setRewriteOpen(false)
  }, [open, provider?.id])
  useEffect(() => {
    if (!open) return
    let active = true
    void api<ApiProxyPool[]>('/api/v1/proxy-pools')
      .then((pools) => { if (active) setProxyPools(pools) })
      .catch(() => { if (active) setProxyPools([]) })
    return () => { active = false }
  }, [open])
  const firstEndpoint = endpointDrafts[0]
  const endpoint = firstEndpoint?.endpoint || ''
  const firstKeys = keyDrafts.filter((key) => key.endpointId === firstEndpoint?.id)
  const pluginAdapters = plugins.filter((item) => item.enabled && item.events.includes('provider.fetch'))
  const selectedPlugin = pluginAdapters.find((item) => item.id === pluginId)
  const bindingChanged = Boolean(provider && (provider.pluginId || '') !== pluginId)
  const canDiscover = !bindingChanged && (!pluginId || selectedPlugin?.events.includes('provider.models'))
  const pluginHint = bindingChanged ? 'pluginBindingChanged' : !selectedPlugin ? 'pluginUnavailable'
    : canDiscover ? 'pluginProviderHint' : 'pluginModelsUnavailable'
  const clearProbes = () => setKeyDrafts((current) => current.map((key) => ({ ...key, probe: null })))
  const addModel = () => {
    const id = modelDraft.trim()
    if (!id) { notify(t('modelIdRequired')); return }
    if (models.includes(id)) { notify(t('modelExists')); return }
    setModels((current) => [...current, id])
    setModelDraft('')
    notify(t('modelAdded', { name: id }))
  }
  // Detection always targets the first address: unified channels share one
  // model catalog, so every key of the first address is probed and later
  // addresses only participate in inference failover.
  const discoverKey = (key: KeyDraft, address: string) => {
    const secret = key.value.trim()
    if (provider && !bindingChanged && onTest && key.storedId !== null) return onTest({ ...provider, type, endpoint: address, proxyPoolId, headers: rewrite.headers }, key.storedId, secret || undefined)
    if (!secret) return Promise.reject(new Error(t('apiKeyRequired')))
    return api<{ models: string[] }>('/api/v1/providers/test', {
      method: 'POST',
      body: JSON.stringify({ protocol: type, endpoint: address, secret, plugin_id: pluginId || undefined, proxy_pool_id: proxyPoolId, headers: rewrite.headers }),
    }).then((result) => result.models)
  }
  // A key can only serve the provider models its own catalog lists, so a
  // limited scope starts from that intersection instead of every model.
  // A detection that settles after the limit was cleared must not limit the
  // key again, and one that fails leaves the manual checkboxes in place.
  const detectKeyScope = async (key: KeyDraft) => {
    const address = endpointDrafts.find((entry) => entry.id === key.endpointId)?.endpoint || ''
    setScopeDetecting((current) => [...current, key.id])
    try {
      const detected = await discoverKey(key, address)
      const scope = detectedKeyScope(models, detected)
      setKeyDrafts((current) => current.map((item) => item.id !== key.id || item.models === null ? item : { ...item, models: scope, error: scope.length ? null : t('keyScopeNoMatch') }))
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause)
      setKeyDrafts((current) => current.map((item) => item.id === key.id ? { ...item, error: message } : item))
    } finally {
      setScopeDetecting((current) => current.filter((id) => id !== key.id))
    }
  }
  const limitKeyModels = (key: KeyDraft) => {
    setKeyDrafts((current) => current.map((item) => item.id === key.id ? { ...item, models: [], error: null } : item))
    const address = endpointDrafts.find((entry) => entry.id === key.endpointId)?.endpoint || ''
    if (canDiscover && (pluginId || address.trim())) void detectKeyScope(key)
  }
  const runFetch = async () => {
    setFetching(true)
    setFetchResults([])
    try {
      const results = await Promise.all(firstKeys.map(async (key) => {
        try { return { keyId: key.id, models: await discoverKey(key, endpoint), error: null as string | null } } catch (cause) { return { keyId: key.id, models: null, error: cause instanceof Error ? cause.message : String(cause) } }
      }))
      setFetchResults(results)
      const union = mergeDetectedModels(results)
      setSelectedModels(models.filter((model) => union.includes(model)))
      const failed = results.find((result) => result.error)
      if (failed?.error && !union.length) notify(failed.error)
    } finally { setFetching(false) }
  }
  const openFetch = () => {
    if (!pluginId && !endpoint.trim()) { notify(t('endpointRequired')); return }
    if (!provider && !firstKeys.some((key) => key.value.trim())) { notify(t('apiKeyRequired')); return }
    setFetchQuery('')
    setFetchOpen(true)
    void runFetch()
  }
  const toggleAutoSyncModels = async (checked: boolean) => {
    if (!provider) return
    setModelSyncBusy(true)
    try {
      await run(() => api(`/api/v1/providers/${provider.id}/model-sync`, {
        method: 'PUT',
        body: JSON.stringify({ enabled: checked }),
      }), ['providers'])
      setAutoSyncModels(checked)
      notify(checked ? t('providerModelAutoSyncEnabled') : t('providerModelAutoSyncDisabled'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setModelSyncBusy(false)
    }
  }
  const syncModelsNow = async () => {
    if (!provider) return
    setModelSyncBusy(true)
    try {
      const result = await run(() => api<{ added_models: number; removed_models: number; added_candidates: number; removed_candidates: number; models: string[]; key_errors: { key_index: number; message: string }[]; status: ProviderModelSyncStatus | null }>(`/api/v1/providers/${provider.id}/models/sync`, { method: 'POST' }), ['providers', 'routes'])
      setModelSyncRun({ status: modelSyncStatusOf(result.status) })
      setModels((current) => [...new Set([
        ...result.models,
        ...current.filter((model) => !provider.modelsList.includes(model)),
      ])])
      // Keys that failed (for example a revoked one) did not block the sync:
      // name them so the operator knows which key to fix.
      const summary = t('providerModelSyncComplete', { added: result.added_models, removed: result.removed_models, routesAdded: result.added_candidates, routesRemoved: result.removed_candidates })
      notify(result.key_errors.length
        ? `${summary} ${t('providerModelSyncPartial', { failed: result.key_errors.length })} ${result.key_errors.map((item) => t('providerModelSyncKeyError', { number: item.key_index, message: item.message })).join(' ')}`
        : summary)
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setModelSyncBusy(false)
    }
  }
  const applyFetch = () => {
    if (!selectedModels.length) return
    setModels((current) => addSelectedModels(current, selectedModels))
    notify(t('modelsAddedCount', { count: selectedModels.length }))
    setFetchOpen(false)
  }
  const toggleSelected = (model: string) => setSelectedModels((current) => current.includes(model) ? current.filter((item) => item !== model) : [...current, model])
  const testKeys = async () => {
    if (!pluginId && !endpoint.trim()) { notify(t('endpointRequired')); return }
    if (!provider && !keyDrafts.some((key) => key.value.trim())) { notify(t('apiKeyRequired')); return }
    setTesting(true)
    try {
      const results = await Promise.all(keyDrafts.map(async (key) => {
        const address = endpointDrafts.find((entry) => entry.id === key.endpointId)
        const started = Date.now()
        try {
          const discovered = await discoverKey(key, address?.endpoint || endpoint)
          const check: KeyCheck = { ok: discovered.length > 0, models: discovered, latency_ms: Date.now() - started, error: discovered.length ? null : t('keyTestNoModels') }
          return { id: key.id, endpoint: address?.endpoint || '', check }
        } catch (cause) {
          return { id: key.id, endpoint: address?.endpoint || '', check: { ok: false, models: [], latency_ms: Date.now() - started, error: cause instanceof Error ? cause.message : String(cause) } }
        }
      }))
      setKeyDrafts((current) => current.map((key) => {
        const result = results.find((item) => item.id === key.id)
        if (!result) return key
        return { ...key, check: result.check, error: result.check.error }
      }))
      const ok = results.filter((result) => result.check.ok).length
      notify(t('keyTestSummary', { ok, total: results.length }))
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) } finally { setTesting(false) }
  }
  // Inference probe: a key can list models while /chat/completions is broken,
  // so catalog detection and a real minimal inference ping are shown separately.
  const probeKeys = async () => {
    if (!provider) { notify(t('probeSaveFirst')); return }
    if (!models.length) { notify(t('modelsRequired')); return }
    if (!pluginId && !endpoint.trim()) { notify(t('endpointRequired')); return }
    setProbing(true)
    try {
      const results = await Promise.all(firstKeys.map(async (key) => {
        const started = Date.now()
        try {
          const response = await api<{ model: string; result: { ok: boolean; latency_ms: number; endpoint: string; error: string | null } }>(`/api/v1/providers/${provider.id}/probe`, {
            method: 'POST',
            body: JSON.stringify({ model: models[0], protocol: type, endpoint: endpoint.trim(), secret: key.value.trim() || undefined, key_id: key.value.trim() ? undefined : key.storedId ?? undefined, proxy_pool_id: proxyPoolId, headers: rewrite.headers }),
          })
          return { id: key.id, probe: { ok: response.result.ok, model: response.model, latency_ms: response.result.latency_ms, endpoint: response.result.endpoint, error: response.result.error } as KeyProbe }
        } catch (cause) {
          return { id: key.id, probe: { ok: false, model: models[0], latency_ms: Date.now() - started, endpoint: '', error: cause instanceof Error ? cause.message : String(cause) } as KeyProbe }
        }
      }))
      setKeyDrafts((current) => current.map((key) => {
        const result = results.find((item) => item.id === key.id)
        return result ? { ...key, probe: result.probe } : key
      }))
      const ok = results.filter((result) => result.probe.ok).length
      notify(t('keyProbeSummary', { ok, total: results.length }))
    } finally { setProbing(false) }
  }
  const clearModels = () => {
    setModels([])
    notify(t('modelsCleared'))
  }
  const addKey = (endpointId: number) => setKeyDrafts((current) => [...current, createKeyDraft(endpointId)])
  const updateKey = (id: number, value: string) => setKeyDrafts((current) => updateProviderKeyValue(current, id, value))
  const removeKey = (id: number) => {
    const key = keyDrafts.find((item) => item.id === id)
    if (!key || keyDrafts.filter((item) => item.endpointId === key.endpointId).length <= 1) return
    if (key.storedId !== null) setRemovedKeyIds((current) => [...current, key.storedId as number])
    setKeyDrafts((current) => current.filter((item) => item.id !== id))
  }
  const addEndpoint = () => {
    const id = ++endpointDraftId
    setEndpointDrafts((current) => [...current, { id, storedId: null, endpoint: '' }])
    setKeyDrafts((current) => [...current, createKeyDraft(id)])
  }
  const updateEndpoint = (id: number, value: string) => setEndpointDrafts((current) => current.map((entry) => entry.id === id ? { ...entry, endpoint: value } : entry))
  const removeEndpoint = (id: number) => {
    if (endpointDrafts.length <= 1) return
    const removed = keyDrafts.filter((key) => key.endpointId === id).flatMap((key) => key.storedId === null ? [] : [key.storedId])
    setRemovedKeyIds((current) => [...current, ...removed])
    setEndpointDrafts((current) => current.filter((entry) => entry.id !== id))
    setKeyDrafts((current) => current.filter((key) => key.endpointId !== id))
  }
  const toggleKeyModel = (id: number, model: string) => setKeyDrafts((current) => current.map((key) => {
    if (key.id !== id) return key
    const scope = key.models || []
    return { ...key, models: scope.includes(model) ? scope.filter((item) => item !== model) : [...scope, model] }
  }))
  const clearKeyScope = (id: number) => setKeyDrafts((current) => current.map((key) => key.id === id ? { ...key, models: null } : key))
  const submit = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!name.trim()) { notify(t('channelNameRequired')); return }
    if (!provider && !keyDrafts.some((key) => key.value.trim())) { notify(t('apiKeyRequired')); return }
    if (!pluginId && !endpoint.trim()) { notify(t('endpointRequired')); return }
    if (mode === 'unified' && endpointDrafts.some((entry) => !entry.endpoint.trim())) { notify(t('endpointRequired')); return }
    if (!models.length) { notify(t('modelsRequired')); return }
    const rewriteIssues = validateRewrite(rewrite)
    if (rewriteIssues.length) { notify(t(rewriteIssues[0].key, rewriteIssues[0].values)); return }
    try {
      // Single-address channels keep only the first address; keys of dropped
      // addresses are deleted by the endpoint cascade, so never submit them.
      // Stored keys with a new value are replaced in place by key id; blank
      // stored keys keep their row and model scope.
      const { activeDrafts, submitKeys, wireKeys, removed } = planProviderKeySave(keyDrafts, endpointDrafts, mode, removedKeyIds, Boolean(provider))
      if (activeDrafts.some((entry) => !submitKeys.some((key) => key.endpointId === entry.id))) {
        notify(t('apiKeyRequired'))
        return
      }
      const endpoints: ProviderEndpoint[] = activeDrafts.map((entry) => ({ id: entry.storedId ?? -entry.id, endpoint: entry.endpoint.trim(), keys: submitKeys.filter((key) => key.endpointId === entry.id).map((key) => ({ id: key.storedId ?? 0, models: key.models, endpointId: entry.storedId ?? -entry.id })) }))
      const saved: Provider = { id: provider?.id || Date.now(), name: name.trim(), short: name.trim().charAt(0).toUpperCase(), type, group, models: models.length, latency: provider?.latency || 0, success: provider?.success || '—', requests: provider?.requests || '0', attempts: provider?.attempts || '0', color: provider?.color || '#c4f4aa', enabled, endpoint: endpoint.trim(), mode, endpoints, modelsList: models, autoSyncModels, modelSyncLastAttemptAt: provider?.modelSyncLastAttemptAt, modelSyncLastError: provider?.modelSyncLastError, keyCount: submitKeys.length, keyScopes: provider?.keyScopes, pluginId: pluginId || (provider?.pluginId ? null : undefined), proxyPoolId, monitor: { providerId: provider?.id || 0, enabled: monitorEnabled, intervalSeconds: provider?.monitor?.intervalSeconds ?? 60, timeoutSeconds: provider?.monitor?.timeoutSeconds ?? 10, failureThreshold: provider?.monitor?.failureThreshold ?? 1, recoveryThreshold: provider?.monitor?.recoveryThreshold ?? 1, status: provider?.monitor?.status || 'unknown', consecutiveFailures: provider?.monitor?.consecutiveFailures || 0, consecutiveSuccesses: provider?.monitor?.consecutiveSuccesses || 0, lastCheckedAt: provider?.monitor?.lastCheckedAt || null, lastSuccessAt: provider?.monitor?.lastSuccessAt || null, lastError: provider?.monitor?.lastError || '', lastLatencyMs: provider?.monitor?.lastLatencyMs || null }, ...rewrite }
      await onSave(saved, wireKeys, removed)
    } catch (cause) { notify(cause instanceof Error ? cause.message : String(cause)) }
  }
  const openGroupManager = () => setGroupOpen(true)
  const groupLabel = (id: string) => {
    if (id === 'official') return t('officialChannels')
    if (id === 'free') return t('freeChannels')
    if (id === 'team') return t('teamChannels')
    return channelGroups.find((item) => item.id === id)?.name || t('noGroup')
  }
  const protocolOptions = [
    { value: 'openai', label: t('openaiCompatible'), description: t('openaiProtocolHint'), badge: 'OpenAI' },
    { value: 'anthropic', label: t('anthropicCompatible'), description: t('anthropicProtocolHint'), badge: 'Claude' },
    { value: 'gemini', label: t('geminiCompatible'), description: t('geminiProtocolHint'), badge: 'Gemini' },
  ]
  const selectPlugin = (nextId: string) => {
    setPluginId(nextId)
    setKeyDrafts((current) => current.map((key) => ({ ...key, check: null, error: null, probe: null })))
    setEndpointDrafts((current) => current.map((entry) => {
      if (entry.endpoint && entry.endpoint !== `plugin://${pluginId}`) return entry
      return { ...entry, endpoint: nextId ? `plugin://${nextId}` : '' }
    }))
  }
  const busy = testing || fetching || probing || scopeDetecting.length > 0
  const syncStatus = modelSyncRun ? modelSyncRun.status : (provider?.modelSyncStatus ?? null)
  // The gateway's own status is translated. Text it stored without a status
  // this console knows shows as-is until a sync runs here.
  const syncStatusText = syncStatus
    ? (syncStatus.kind === 'failed'
      ? t('providerModelSyncFailed')
      : t('providerModelSyncPartialStatus', { answered: syncStatus.answered, total: syncStatus.total, keys: syncStatus.failed.join(', ') }))
    : (modelSyncRun ? '' : provider?.modelSyncLastError || '')
  const checkResults = keyDrafts.flatMap((key) => key.check ? [{ key, check: key.check, endpoint: endpointDrafts.find((entry) => entry.id === key.endpointId)?.endpoint || '' }] : [])
  const checkPassed = checkResults.length > 0 && checkResults.every((item) => item.check.ok)
  const probeResults = firstKeys.flatMap((key) => key.probe ? [{ key, probe: key.probe }] : [])
  const probePassed = probeResults.length > 0 && probeResults.every((item) => item.probe.ok)
  const fetchUnion = mergeDetectedModels(fetchResults)
  const visibleUnion = filterModels(fetchUnion, fetchQuery)
  // A completed fetch that found nothing must not leave a SAVED provider's
  // model list looking freshly verified — it is labeled prior configuration.
  // A brand-new channel has no saved configuration, so the note never applies.
  const fetchFailed = !!provider && !fetching && fetchResults.length > 0 && !fetchUnion.length
  const renderKeys = (endpointId: number) => {
    const keys = keyDrafts.filter((key) => key.endpointId === endpointId)
    return <div className="key-input-list">{keys.map((key, index) => <div className="key-input-item" key={key.id}>
      <div className="key-input-row">
        <input
          className="field"
          type="password"
          value={key.value}
          onChange={(event) => updateKey(key.id, event.target.value)}
          placeholder={key.configured ? t('keepStoredKey') : t('apiKeyPlaceholder')}
          aria-label={t('apiKeyNumber', { number: index + 1 })}
          autoComplete="new-password"
        />
        <button type="button" className="icon-button" disabled={keys.length === 1} onClick={() => removeKey(key.id)} aria-label={t('removeApiKey', { number: index + 1 })}>
          <X size={14} />
        </button>
      </div>
      {key.configured && key.value.trim() && <small className="field-hint">{t('keyReplacesStored')}</small>}
      {key.models === null
        ? <small className="field-hint">{key.configured && !key.value.trim() ? t('keyScopeStored') : t('keyScopeAll')}</small>
        : <small className="field-hint">{t('keyScopeCount', { count: key.models.length })} · <button type="button" className="button text-button key-scope-edit" onClick={() => setModelSettingsOpen(true)}>{t('keyModelsEdit')}</button></small>}
      {key.error && !key.check && <small className="key-scope-error">{key.error}</small>}
    </div>)}</div>
  }
  const keyLabel = (
    <span className="field-label">
      {t('apiKeys')}
      <InfoTip text={`${t('multipleKeysHint')} ${t('keyScopeHint')}`} />
    </span>
  )
  const testDrafts = mode === 'single' ? keyDrafts : firstKeys
  const testButton = (
    <button
      type="button"
      className="button text-button"
      disabled={busy || !canDiscover || (!pluginId && !endpoint.trim()) || (!provider && !testDrafts.some((key) => key.value.trim()))}
      onClick={testKeys}
    >
      <Play size={13} />{testing ? t('keyTesting') : t('testKeys')}
    </button>
  )
  const addKeyButton = (endpointId: number) => (
    <button type="button" className="button text-button" onClick={() => addKey(endpointId)}>
      <Plus size={14} />{t('addKey')}
    </button>
  )
  if (!open) return null
  return <>{!groupOpen && !modelSettingsOpen && !fetchOpen && <Modal open={open} onClose={onClose} title={provider ? t('manageProvider', { name: provider.name }) : t('connectProviderTitle')} description={t('providerDialogSubtitle')} descriptionTip size="channel-dialog">
    <form className="channel-form" onSubmit={submit}>
      <div className="channel-scroll">
      <div className="channel-section-title">
        <h3>{t('basicInformation')}</h3>
        <label className="channel-enabled">
          {t('enableProvider')}
          <Toggle label={t('enableProvider')} checked={enabled} onChange={() => setEnabled(!enabled)} />
        </label>
      </div>
      <div className="channel-fields">
        <Field label={t('channelName')} value={name} onChange={setName} required placeholder={t('channelNamePlaceholder')} />
        <Dropdown
          label={t('providerConnectionType')}
          value={pluginId}
          options={[
            { value: '', label: t('httpProvider') },
            ...(provider?.pluginId && !pluginAdapters.some((item) => item.id === provider.pluginId)
              ? [{ value: provider.pluginId, label: provider.pluginId, description: t('pluginUnavailable') }]
              : []),
            ...pluginAdapters.map((item) => ({
              value: item.id,
              label: item.name,
              description: item.id,
            })),
          ]}
          onChange={selectPlugin}
          disabled={busy}
        />
        {(pluginId || bindingChanged) && (
          <p className="setting-note plugin-provider-hint">{t(pluginHint)}</p>
        )}
        <div className={`provider-type-fields${family === 'openai' ? ' has-policy' : ''}`}>
          <Dropdown label={t('providerType')} value={family} options={protocolOptions} onChange={(value) => { setFamily(value as typeof family); clearProbes() }} />
          {family === 'openai' && <Dropdown label={t('openaiEndpointPolicy')} value={openAIPolicy} options={Object.entries(openAIEndpointPolicies).map(([value, label]) => ({ value, label: t(label) }))} onChange={(value) => { setOpenAIPolicy(value as OpenAIEndpointPolicy); clearProbes() }} />}
        </div>
        <Dropdown label={t('channelGroup')} value={group} options={channelGroups.map((item) => ({ value: item.id, label: groupLabel(item.id), description: item.id === 'official' ? t('officialGroupHint') : item.id === 'free' ? t('freeGroupHint') : item.id === 'team' ? t('teamGroupHint') : item.description }))} onChange={setGroup} onCreate={openGroupManager} />
        <Dropdown label={t('channelMode')} value={mode} options={[{ value: 'single', label: t('singleChannel'), description: t('singleChannelHint') }, { value: 'unified', label: t('unifiedChannel'), description: t('unifiedChannelHint') }]} onChange={(value) => setMode(value as 'single' | 'unified')} />
        <Dropdown label={t('proxyPoolBinding')} value={proxyPoolId === null ? 'direct' : String(proxyPoolId)} options={[{ value: 'direct', label: t('proxyPoolDirect'), description: t('proxyPoolDirectHint') }, ...proxyPools.map((pool) => ({ value: String(pool.id), label: pool.name, description: t('proxyPoolEntryCount', { count: pool.entry_count }) }))]} onChange={(value) => setProxyPoolId(value === 'direct' ? null : Number(value))} />
      </div>
      <section className="channel-connections">
        {mode === 'unified' && (
          <div className="channel-section-title">
            <h3>{t('unifiedAddresses')}<InfoTip text={t('unifiedChannelHint')} /></h3>
            <div className="key-manager-actions">
              {testButton}
              <button type="button" className="button text-button" onClick={addEndpoint}>
                <Plus size={14} />{t('addEndpoint')}
              </button>
            </div>
          </div>
        )}
        {(mode === 'unified' ? endpointDrafts : [firstEndpoint]).map((entry, addressIndex) => (
          <div className={mode === 'unified' ? 'unified-endpoint-card' : undefined} key={entry.id}>
            {mode === 'unified' && (
              <div className="unified-endpoint-head">
                <strong>{t('endpointNumber', { number: addressIndex + 1 })}</strong>
                <button
                  type="button"
                  className="icon-button"
                  disabled={endpointDrafts.length === 1}
                  onClick={() => removeEndpoint(entry.id)}
                  aria-label={t('removeEndpoint', { number: addressIndex + 1 })}
                >
                  <X size={15} />
                </button>
              </div>
            )}
            <div className="channel-connection-fields">
              <Field label={t('baseUrl')} type={pluginId ? 'text' : 'url'} value={entry.endpoint}
                onChange={(value) => updateEndpoint(entry.id, value)}
                placeholder={pluginId ? 'plugin://' + pluginId : 'https://api.example.com'}
                hint={pluginId ? t('pluginProviderHint') : t('baseUrlHint')} />
              <div className="key-manager">
                <div className="key-manager-heading">
                  {keyLabel}
                  <div className="key-manager-actions">
                    {mode === 'single' && testButton}
                    {mode === 'single' && provider && (
                      <button type="button" className="button text-button" disabled={busy || bindingChanged || (!!pluginId && !selectedPlugin) || !models.length} onClick={probeKeys}>
                        <Activity size={13} />{probing ? t('keyProbing') : t('probeKeys')}
                      </button>
                    )}
                    {addKeyButton(entry.id)}
                  </div>
                </div>
                {renderKeys(entry.id)}
              </div>
            </div>
          </div>
        ))}
        {checkResults.length > 0 && <div className="key-test-panel">
          <div className={`key-test-panel-head ${checkPassed ? 'pass' : 'fail'}`}>{checkPassed ? <Check size={14} /> : <X size={14} />}<strong>{checkPassed ? t('keyTestPassed') : t('keyTestFailed')}</strong><small>{t('keyTestResultCount', { count: checkResults.length })}</small></div>
          {checkResults.map(({ key, check, endpoint: address }) => <div className="key-test-row" key={key.id}>
            <div className="key-test-row-top"><code>{address.replace(/\/+$/, '')}</code><span className="key-test-badge">{key.value.trim() ? maskKey(key.value.trim()) : t('apiKeyNumber', { number: keyDrafts.filter((item) => item.endpointId === key.endpointId).findIndex((item) => item.id === key.id) + 1 })}</span><span className={`key-test-status ${check.ok ? 'pass' : 'fail'}`}>{check.ok ? <Check size={12} /> : <X size={12} />}{check.latency_ms} ms · {check.ok ? t('testPassed') : t('testFailed')}</span></div>
            <p className={`key-test-row-note ${check.ok ? '' : 'error'}`}>{check.ok ? t('keyTestCatalogOk', { count: check.models.length }) : check.error}</p>
          </div>)}
        </div>}
        {mode === 'single' && probeResults.length > 0 && <div className="key-test-panel">
          <div className={`key-test-panel-head ${probePassed ? 'pass' : 'fail'}`}>{probePassed ? <Check size={14} /> : <X size={14} />}<strong>{probePassed ? t('keyProbePassed') : t('keyProbeFailed')}</strong><small>{t('keyTestResultCount', { count: probeResults.length })}</small></div>
          {probeResults.map(({ key, probe }) => <div className="key-test-row" key={key.id}>
            <div className="key-test-row-top"><code>{probe.model}</code><span className="key-test-badge">{key.value.trim() ? maskKey(key.value.trim()) : t('apiKeyNumber', { number: firstKeys.findIndex((item) => item.id === key.id) + 1 })}</span><span className={`key-test-status ${probe.ok ? 'pass' : 'fail'}`}>{probe.ok ? <Check size={12} /> : <X size={12} />}{probe.latency_ms} ms · {probe.ok ? t('testPassed') : t('testFailed')}</span></div>
            <p className={`key-test-row-note ${probe.ok ? '' : 'error'}`}>{probe.ok ? t('keyProbeOk', { model: probe.model }) : probe.error}</p>
          </div>)}
        </div>}
      </section>
      <section className="model-manager">
        <div className="channel-section-title">
          <h3>{t('modelManagement')}<span className="model-count tabular">{models.length}</span></h3>
          <button type="button" className="button text-button" disabled={!models.length} onClick={clearModels}>{t('clear')}</button>
        </div>
        <div className="model-toolbar">
          <input className="field model-id-input" value={modelDraft} onChange={(event) => setModelDraft(event.target.value)} onKeyDown={(event) => { if (event.key === 'Enter') { event.preventDefault(); addModel() } }} placeholder={t('modelIdPlaceholder')} aria-label={t('modelIdPlaceholder')} />
          <button type="button" className="button secondary" disabled={!modelDraft.trim() || busy} onClick={addModel}><Plus size={13} />{t('addModel')}</button>
          <button type="button" className="button secondary" disabled={busy || !canDiscover} onClick={openFetch}><RefreshCw className={fetching ? 'spin' : ''} size={13} />{t('fetchModels')}</button>
          <button type="button" className="button secondary" title={t('keyModelsTitle')} onClick={() => setModelSettingsOpen(true)}><Settings2 size={13} />{t('keyModelScope')}</button>
        </div>
        <div className={`model-chip-list ${models.length ? '' : 'is-empty'}`}>
          {models.map((model) => <span className="model-chip" key={model}><code title={model}>{model}</code><button type="button" onClick={() => setModels((current) => current.filter((item) => item !== model))} aria-label={t('removeModel', { name: model })}><X size={12} /></button></span>)}
          {!models.length && <span>{t('noModelsConfigured')}</span>}
        </div>
        {fetchFailed && models.length > 0 && <small className="setting-note"><AlertCircle size={13} />{t('savedModelsNote')}</small>}
      </section>
      <section className={`provider-advanced-options ${advancedOpen ? 'expanded' : ''}`}>
        <button type="button" className="key-section-toggle" aria-expanded={advancedOpen} onClick={() => setAdvancedOpen(!advancedOpen)}>
          <span>{t('advancedOptions')}</span>
          <ChevronDown size={15} />
        </button>
        {advancedOpen && <div className="provider-advanced-options-content">
          {provider && <section className={`provider-advanced-option ${autoSyncOpen ? 'expanded' : ''}`}>
            <button type="button" className="key-section-toggle" aria-expanded={autoSyncOpen} onClick={() => setAutoSyncOpen(!autoSyncOpen)}>
              <span>{t('providerModelAutoSync')} <InfoTip text={t('providerModelAutoSyncHint')} /></span>
              <ChevronDown size={15} />
            </button>
            {autoSyncOpen && <div className="provider-advanced-option-body">
              <div className="provider-model-sync-copy">
                {syncStatusText && <small className="key-scope-error">{syncStatusText}</small>}
              </div>
              <Toggle label={t('providerModelAutoSync')} checked={autoSyncModels} onChange={() => { void toggleAutoSyncModels(!autoSyncModels) }} disabled={modelSyncBusy || busy} />
              <button type="button" className="button secondary" disabled={modelSyncBusy || busy} onClick={() => { void syncModelsNow() }}>
                <RefreshCw className={modelSyncBusy ? 'spin' : ''} size={13} />{t('providerModelSyncNow')}
              </button>
            </div>}
          </section>}
          <section className={`provider-advanced-option ${monitorOpen ? 'expanded' : ''}`}>
            <button type="button" className="key-section-toggle" aria-expanded={monitorOpen} onClick={() => setMonitorOpen(!monitorOpen)}>
              <span>{t('providerHealthMonitor')} <InfoTip text={t('providerHealthMonitorHint')} /></span>
              <ChevronDown size={15} />
            </button>
            {monitorOpen && <div className="provider-advanced-option-body provider-health-monitor">
              <div className="provider-model-sync-copy">
                {provider?.monitor?.enabled && provider.monitor.status === 'offline' && (
                  <small className="key-scope-error">{provider.monitor.lastError || t('providerHealthOffline')}</small>
                )}
                {provider?.monitor?.enabled && provider.monitor.lastCheckedAt && <small className="field-hint">{t('providerHealthLastCheck', { time: new Date(provider.monitor.lastCheckedAt).toLocaleString() })}</small>}
              </div>
              <Toggle label={t('providerHealthMonitor')} checked={monitorEnabled} onChange={() => setMonitorEnabled(!monitorEnabled)} disabled={busy} />
            </div>}
          </section>
          <section className={`provider-advanced-option provider-rewrite-option ${rewriteOpen ? 'expanded' : ''}`}>
            <RewriteEditor value={rewrite} onChange={setRewrite} open={rewriteOpen} onOpenChange={setRewriteOpen} />
            {!rewriteOpen && rewriteCount(rewrite) > 0 && <small className="rewrite-count tabular provider-rewrite-count">{rewriteCount(rewrite)}</small>}
          </section>
        </div>}
      </section>
      </div>
      <DialogActions
        onClose={onClose}
        label={provider ? t('saveProvider') : t('connectProvider')}
        disabled={busy}
        leading={provider && onDelete && (
          <button type="button" className="icon-button danger-icon" onClick={onDelete} aria-label={t('removeProvider')} title={t('removeProvider')}>
            <Trash2 size={16} />
          </button>
        )}
      />
    </form>
  </Modal>}
  <Modal open={fetchOpen} onClose={() => setFetchOpen(false)} title={t('fetchModels')} description={t('fetchModelsHint')} size="nested-dialog fetch-models-dialog">
    <div className="fetch-models-body">
      <label className="form-field fetch-models-search"><span className="field-label">{t('searchModels')}</span><span className="fetch-search-input"><Search size={14} /><input className="field" value={fetchQuery} onChange={(event) => setFetchQuery(event.target.value)} placeholder={t('searchModels')} aria-label={t('searchModels')} /></span></label>
      {fetching && <div className="fetch-models-loading"><RefreshCw className="spin" size={14} />{t('fetchingModels')}</div>}
      {!fetching && <section className="fetch-models-section">
        <div className="fetch-models-section-head"><strong>{t('allModels')}</strong><small>{t('modelsCount', { count: fetchUnion.length })}</small>{!!visibleUnion.length && <button type="button" className="button text-button" onClick={() => setSelectedModels(visibleUnion.every((model) => selectedModels.includes(model)) ? selectedModels.filter((model) => !visibleUnion.includes(model)) : [...new Set([...selectedModels, ...visibleUnion])])}>{visibleUnion.every((model) => selectedModels.includes(model)) ? t('clearSelection') : t('selectAll')}</button>}</div>
        <div className="fetch-models-list">
          {visibleUnion.map((model) => <label className={`fetch-model-item ${selectedModels.includes(model) ? 'selected' : ''}`} key={model}><input type="checkbox" checked={selectedModels.includes(model)} onChange={() => toggleSelected(model)} /><code>{model}</code>{models.includes(model) && <small>{t('alreadyConfigured')}</small>}</label>)}
          {!visibleUnion.length && <span className="fetch-models-empty">{fetchUnion.length ? t('noMatchingModels') : t('noModelsDetected')}</span>}
        </div>
        {fetchFailed && models.length > 0 && <p className="setting-note fetch-saved-note"><AlertCircle size={13} />{t('savedModelsNote')}</p>}
      </section>}
      {!fetching && fetchResults.map((result) => {
        const key = firstKeys.find((item) => item.id === result.keyId)
        const index = firstKeys.findIndex((item) => item.id === result.keyId)
        const visible = filterModels(result.models || [], fetchQuery)
        return <section className="fetch-models-section" key={result.keyId}>
          <div className="fetch-models-section-head"><strong>{t('apiKeyNumber', { number: index + 1 })}</strong><small>{key?.value.trim() ? maskKey(key.value.trim()) : t('notStored')}</small></div>
          {result.error && <p className="key-scope-error">{result.error}</p>}
          <div className="fetch-models-list">
            {visible.map((model) => <label className={`fetch-model-item ${selectedModels.includes(model) ? 'selected' : ''}`} key={model}><input type="checkbox" checked={selectedModels.includes(model)} onChange={() => toggleSelected(model)} /><code>{model}</code></label>)}
            {!visible.length && !result.error && <span className="fetch-models-empty">{result.models?.length ? t('noMatchingModels') : t('keyTestNoModels')}</span>}
          </div>
        </section>
      })}
    </div>
    <div className="dialog-actions"><button type="button" className="button secondary" onClick={() => setFetchOpen(false)}>{t('cancel')}</button><button type="button" className="button primary" disabled={!selectedModels.length} onClick={applyFetch}>{t('addSelected', { count: selectedModels.length })}</button></div>
  </Modal>
  <Modal open={modelSettingsOpen} onClose={() => setModelSettingsOpen(false)} title={t('keyModelsTitle')} description={t('keyModelsSubtitle')} size="nested-dialog model-settings-dialog">
    <div className="model-settings-body">
      <div className="key-scope-sections">{keyDrafts.map((key) => {
        const addressIndex = endpointDrafts.findIndex((entry) => entry.id === key.endpointId)
        const index = keyDrafts.filter((item) => item.endpointId === key.endpointId).findIndex((item) => item.id === key.id)
        const detecting = scopeDetecting.includes(key.id)
        return <section className="key-scope-section" key={key.id}>
        <div className="key-scope-section-head"><strong>{mode === 'unified' ? `${t('endpointNumber', { number: addressIndex + 1 })} · ${t('apiKeyNumber', { number: index + 1 })}` : t('apiKeyNumber', { number: index + 1 })}</strong></div>
        {key.error && <small className="key-scope-error">{key.error}</small>}
        {key.models === null
          ? <div className="key-scope-all-row">
            <small className="field-hint">{key.configured && !key.value.trim() ? t('keyScopeStored') : t('keyScopeAll')}</small>
            {!!models.length && <button type="button" className="button text-button" disabled={detecting} onClick={() => limitKeyModels(key)}>{t('keyScopeLimit')}</button>}
          </div>
          : <>
            <div className="key-scope-chips">
              {models.map((model) => <label className={`key-scope-chip ${key.models?.includes(model) ? 'selected' : ''}`} key={model}><input type="checkbox" checked={key.models?.includes(model) || false} onChange={() => toggleKeyModel(key.id, model)} /><code>{model}</code></label>)}
              <button type="button" className="button text-button" onClick={() => clearKeyScope(key.id)}>{t('keyScopeAll')}</button>
              <button type="button" className="button text-button" disabled={!canDiscover || detecting} onClick={() => { void detectKeyScope(key) }}><RefreshCw className={detecting ? 'spin' : ''} size={12} />{t('detectKeyModels')}</button>
            </div>
            {detecting && <small className="field-hint">{t('keyScopeDetecting')}</small>}
            {!models.length && <small className="field-hint">{t('noModelsConfigured')}</small>}
          </>}
      </section>})}</div>
    </div>
    <div className="dialog-actions"><button type="button" className="button primary" onClick={() => setModelSettingsOpen(false)}>{t('done')}</button></div>
  </Modal>
  {groupOpen && <ChannelGroupsDialog
    onClose={() => setGroupOpen(false)}
    onCreated={(id) => { setGroup(id); setGroupOpen(false) }}
    onDeleted={(id) => { if (group === id) setGroup('official') }}
  />}
  </>
}

export function CopyButton({ value, onCopy }: { value: string; onCopy: () => void }) {
  const t = useTranslation()
  const [copied, setCopied] = useState(false)
  const copy = async () => {
    try { await navigator.clipboard.writeText(value) } catch { const input = document.createElement('textarea'); input.value = value; document.body.appendChild(input); input.select(); document.execCommand('copy'); input.remove() }
    setCopied(true); onCopy(); setTimeout(() => setCopied(false), 1800)
  }
  return <button className="icon-button" onClick={copy} aria-label={t('copyClipboard')}>{copied ? <Check size={15} /> : <Copy size={15} />}</button>
}
