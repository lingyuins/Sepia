import { useEffect, useState } from 'react'
import { Filter, Pencil, Plus, Search, Trash2 } from 'lucide-react'
import { openAIEndpointPolicies, protocolOf, useWorkspace, useTranslation, type Provider } from '../workspace'
import { api, providerInput, providerMonitorInput, type ProviderKeyDraft } from '../api'
import { ProviderDialog, ProviderMark } from '../components/Provider'
import { ChannelGroupsDialog } from '../components/ChannelGroupsDialog'
import { DialogActions, Modal, SectionHeading, StatusDot, StatusText, Toggle } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { enabledFirst } from '../management-list'

export function ProvidersView() {
  const { providers, notify, routes, channelGroups, run, session, plugins } = useWorkspace()
  const canEdit = Boolean(session?.can_edit)
  const t = useTranslation()

  const groupLabel = (id: string) =>
    id === 'official'
      ? t('officialChannels')
      : id === 'free'
        ? t('freeChannels')
        : id === 'team'
          ? t('teamChannels')
          : channelGroups.find((item) => item.id === id)?.name || t('noGroup')

  const protocolLabel = (provider: Provider) => {
    const protocol = protocolOf(provider)
    if (protocol === 'anthropic') return t('anthropicCompatible')
    if (protocol === 'gemini') return t('geminiCompatible')
    return `${t('openaiCompatible')} · ${t(openAIEndpointPolicies[protocol])}`
  }

  const [editing, setEditing] = useState<Provider | null>(null)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [deleting, setDeleting] = useState<Provider | null>(null)
  const [removing, setRemoving] = useState(false)
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState('All')
  const [groupFilter, setGroupFilter] = useState('all')
  const [groupsOpen, setGroupsOpen] = useState(false)
  // A filter left on a group that was deleted would show an empty list
  // with no way to tell why; fall back to every group.
  useEffect(() => {
    if (groupFilter !== 'all' && !channelGroups.some((item) => item.id === groupFilter)) setGroupFilter('all')
  }, [channelGroups, groupFilter])

  const filtered = enabledFirst(
    providers.filter(
      (p) =>
        p.name.toLowerCase().includes(query.toLowerCase()) &&
        (filter === 'All' || (filter === 'Active' ? p.enabled : !p.enabled)) &&
        (groupFilter === 'all' || p.group === groupFilter),
    ),
    (provider) => provider.enabled,
  )

  const save = async (provider: Provider, keys: ProviderKeyDraft[], removedKeyIds: number[]) => {
    const existing = providers.some((item) => item.id === provider.id)
    const input = providerInput(provider, keys, existing ? removedKeyIds : undefined)
    const result = await run(() =>
      api(existing ? `/api/v1/providers/${provider.id}` : '/api/v1/providers', {
        method: existing ? 'PUT' : 'POST',
        body: JSON.stringify(input),
      }), ['providers', 'routes'],
    )
    const monitorId = existing ? provider.id : (result as { id?: number }).id
    if (monitorId) {
      await run(() => api(`/api/v1/providers/${monitorId}/monitor`, {
        method: 'PUT',
        body: JSON.stringify(providerMonitorInput(provider)),
      }), ['providers', 'routes'])
    }
    setDialogOpen(false)
    setEditing(null)
    notify(
      editing
        ? t('providerUpdated', { name: provider.name })
        : t('providerConnected', { name: provider.name }),
    )
  }

  const removeProvider = async () => {
    if (!deleting || removing) return
    setRemoving(true)
    try {
      await run(() =>
        api(`/api/v1/providers/${deleting.id}`, { method: 'DELETE' }), ['providers', 'routes', 'keys'],
      )
      notify(t('providerRemoved', { name: deleting.name }))
      setDeleting(null)
      setEditing(null)
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setRemoving(false)
    }
  }

  const enabledCount = providers.filter((p) => p.enabled).length
  const totalModels = providers.reduce((sum, p) => sum + p.models, 0)

  return (
    <>
      <SectionHeading
        eyebrow={t('providers')}
        title={t('providers')}
        description={t('providersSubtitle')}
        action={
          <button
            type="button"
            className="button primary"
            disabled={!canEdit}
            onClick={() => {
              setEditing(null)
              setDialogOpen(true)
            }}
          >
            <Plus size={16} />
            {t('addProvider')}
          </button>
        }
      />

      <section className="management-panel glass-panel">
        <div className="toolbar-row provider-toolbar">
          <label className="search-field">
            <Search size={15} />
            <input
              type="search"
              aria-label={t('findProvider')}
              placeholder={t('findProvider')}
              value={query}
              onChange={(event) => setQuery(event.target.value)}
            />
          </label>
          <Dropdown
            className="filter-select"
            variant="compact"
            icon={<Filter size={14} />}
            label={t('allGroups')}
            value={groupFilter}
            options={[
              { value: 'all', label: t('allGroups') },
              ...channelGroups.map((item) => ({ value: item.id, label: groupLabel(item.id) })),
            ]}
            onChange={setGroupFilter}
            onCreate={() => setGroupsOpen(true)}
          />
          <div className="filter-tabs">
            {['All', 'Active', 'Paused'].map((item) => (
              <button
                type="button"
                key={item}
                aria-pressed={filter === item}
                className={filter === item ? 'active' : ''}
                onClick={() => setFilter(item)}
              >
                {item === 'All' ? t('all') : item === 'Active' ? t('active') : t('pausedFilter')}
              </button>
            ))}
          </div>
          <span className="toolbar-count tabular">
            {enabledCount > 0 && <StatusDot />}
            {t('providerSummary', { enabled: enabledCount, total: providers.length, models: totalModels })}
          </span>
        </div>

        {filtered.length ? (
            <table className="management-table providers-table">
              <thead>
                <tr>
                  <th className="provider-identity">{t('channelColumn')}</th>
                  <th className="provider-connection">{t('providerConnection')}</th>
                  <th>{t('modelsColumn')}</th>
                  <th>{t('keysColumn')}</th>
                  <th>{t('requestCount')}</th>
                  <th>{t('attempts')}</th>
                  <th className="provider-success">{t('successRate')}</th>
                  <th className="provider-latency">{t('avgLatency')}</th>
                  <th className="management-actions">{t('actions')}</th>
                </tr>
              </thead>
              <tbody>
                {filtered.map((provider) => (
                  <tr key={provider.id} className={provider.enabled ? '' : 'is-disabled'}>
                    <td className="provider-identity">
                      <div className="overview-channel">
                        <ProviderMark {...provider} />
                        <div>
                          <strong title={provider.name}>{provider.name}</strong>
                          <div className="management-meta">
                            <StatusText tone={provider.enabled ? 'positive' : 'neutral'}>
                              {provider.enabled ? t('enabled') : t('paused')}
                            </StatusText>
                            <span title={groupLabel(provider.group)}>{groupLabel(provider.group)}</span>
                          </div>
                        </div>
                      </div>
                    </td>
                    <td className="provider-connection">
                      {protocolLabel(provider)}
                      {provider.monitor?.enabled && (
                        <span className="management-meta">
                          <StatusText tone={provider.monitor.status === 'online' ? 'positive' : provider.monitor.status === 'offline' ? 'danger' : 'neutral'}>
                            {provider.monitor.status === 'online' ? t('providerHealthOnline') : provider.monitor.status === 'offline' ? t('providerHealthOffline') : t('providerHealthUnknown')}
                          </StatusText>
                          {provider.monitor.lastLatencyMs !== null && ` · ${provider.monitor.lastLatencyMs} ms`}
                        </span>
                      )}
                      {provider.pluginId && (
                        <span className="management-meta" title={provider.pluginId}>
                          {plugins.find((plugin) => plugin.id === provider.pluginId)?.name || provider.pluginId}
                        </span>
                      )}
                      <code className="provider-endpoint" title={provider.endpoint}>
                        {provider.endpoint || '—'}
                      </code>
                    </td>
                    <td data-label={t('modelsColumn')}>{provider.models}</td>
                    <td data-label={t('keysColumn')}>{provider.keyCount ?? 0}</td>
                    <td data-label={t('requestCount')}>{provider.requests}</td>
                    <td data-label={t('attempts')}>{provider.attempts}</td>
                    <td data-label={t('successRate')}>{provider.success}</td>
                    <td data-label={t('avgLatency')}>
                      {provider.latency ? `${provider.latency} ms` : '—'}
                    </td>
                    <td className="management-actions">
                      <div className="row-actions">
                        <button
                          type="button"
                          className="icon-button"
                          disabled={!canEdit}
                          aria-label={t('editNamed', { name: provider.name })}
                          title={t('editNamed', { name: provider.name })}
                          onClick={() => {
                            setEditing(provider)
                            setDialogOpen(true)
                          }}
                        >
                          <Pencil size={15} />
                        </button>
                        <Toggle
                          checked={provider.enabled}
                          label={t('toggleNamed', { name: provider.name })}
                          disabled={!canEdit}
                          onChange={() =>
                            run(() =>
                              api(`/api/v1/providers/${provider.id}/enabled`, {
                                method: 'POST',
                                body: JSON.stringify({ enabled: !provider.enabled }),
                              }), ['providers', 'routes'],
                            ).catch((cause) =>
                              notify(cause instanceof Error ? cause.message : String(cause)),
                            )
                          }
                        />
                        <button
                          type="button"
                          className="icon-button danger-icon"
                          aria-label={t('removeNamed', { name: provider.name })}
                          title={t('removeProvider')}
                          disabled={!canEdit}
                          onClick={() => setDeleting(provider)}
                        >
                          <Trash2 size={15} />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
        ) : providers.length === 0 ? (
          <div className="empty-state">
            <strong>{t('noProvidersConfigured')}</strong>
            <p>{t('noProvidersConfiguredHint')}</p>
          </div>
        ) : (
          <div className="empty-state">
            {t('noProviderMatch')}
            <button
              type="button"
              className="button text-button"
              onClick={() => {
                setQuery('')
                setFilter('All')
                setGroupFilter('all')
              }}
            >
              {t('clearFilters')}
            </button>
          </div>
        )}
      </section>

      <ProviderDialog
        key={editing?.id || 'new'}
        open={canEdit && dialogOpen}
        onClose={() => {
          setDialogOpen(false)
          setEditing(null)
        }}
        provider={editing}
        onSave={save}
        onTest={async (provider, keyId, secret) =>
          (
            await api<{ models: string[] }>(`/api/v1/providers/${provider.id}/test`, {
              method: 'POST',
              body: JSON.stringify({
                protocol: provider.type,
                endpoint: provider.endpoint,
                secret,
                key_id: secret ? undefined : keyId,
                // Honor the dialog's current pool selection (null = direct).
                proxy_pool_id: provider.proxyPoolId ?? null,
                // Omitted only when the caller provided no draft; an explicit
                // empty array clears stored headers for this test.
                ...(provider.headers !== undefined ? { headers: provider.headers } : {}),
              }),
            })
          ).models
        }
        onDelete={
          editing && canEdit
            ? () => {
                setDeleting(editing)
                setDialogOpen(false)
              }
            : undefined
        }
      />

      <Modal
        open={canEdit && !!deleting}
        onClose={() => { if (!removing) setDeleting(null) }}
        title={t('removeNamed', { name: deleting?.name || '' })}
        description={t('removeProviderWarning')}
      >
        <div className="delete-warning">
          <Trash2 size={17} />
          {
            routes.filter(
              (r) =>
                r.candidates?.some((candidate) => candidate.provider === deleting?.name),
            ).length
          }{' '}
          {t('routesReference')}
        </div>
        <form
          onSubmit={(e) => {
            e.preventDefault()
            void removeProvider()
          }}
        >
          <DialogActions
            onClose={() => { if (!removing) setDeleting(null) }}
            label={removing ? t('loading') : t('confirmRemoveProvider')}
            disabled={removing}
            danger
          />
        </form>
      </Modal>

      {groupsOpen && <ChannelGroupsDialog onClose={() => setGroupsOpen(false)} />}
    </>
  )
}
