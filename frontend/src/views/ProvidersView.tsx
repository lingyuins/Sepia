import { useState } from 'react'
import { Filter, Pencil, Plus, Search, Trash2 } from 'lucide-react'
import { openAIEndpointPolicies, protocolOf, useWorkspace, useTranslation, type Provider } from '../workspace'
import { ApiError, api, keyScopeChanges, providerInput, type ProviderKeyDraft } from '../api'
import { ProviderDialog, ProviderMark } from '../components/Provider'
import { DialogActions, Modal, SectionHeading, StatusDot, StatusText, Toggle } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { enabledFirst } from '../management-list'

export function ProvidersView() {
  const { providers, notify, routes, channelGroups, run, session } = useWorkspace()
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
    const input = providerInput(provider, keys)
    await run(() =>
      api(existing ? `/api/v1/providers/${provider.id}` : '/api/v1/providers', {
        method: existing ? 'PUT' : 'POST',
        body: JSON.stringify(input),
      }), ['providers', 'routes'],
    )
    if (existing) {
      // The provider PUT runs first and already reconciles addresses: a
      // unified→single save cascades away dropped addresses and their keys,
      // so a removed key may already be gone — a 404 here is success, not an
      // error. Recorded history keeps its attempts (no FK on provider_key_id).
      for (const keyId of removedKeyIds) {
        try {
          await run(() =>
            api(`/api/v1/providers/${provider.id}/keys/${keyId}`, { method: 'DELETE' }), ['providers'],
          )
        } catch (cause) {
          if (!(cause instanceof ApiError && cause.status === 404)) throw cause
        }
      }
      // Both modes persist new keys atomically with their address identities.
      // Stored keys only need a separate model-scope update.
      for (const change of keyScopeChanges(provider.keyScopes || [], keys)) {
        await run(() =>
          api(`/api/v1/providers/${provider.id}/keys/${change.id}/models`, {
            method: 'PUT',
            body: JSON.stringify({ models: change.models }),
          }), ['providers'],
        )
      }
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
        api(`/api/v1/providers/${deleting.id}`, { method: 'DELETE' }), ['providers', 'routes'],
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
                          disabled={!session?.can_edit}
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
        open={dialogOpen}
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
              }),
            })
          ).models
        }
        onDelete={
          editing && session?.can_edit
            ? () => {
                setDeleting(editing)
                setDialogOpen(false)
              }
            : undefined
        }
      />

      <Modal
        open={!!deleting}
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
    </>
  )
}
