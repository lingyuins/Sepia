import { useState } from 'react'
import { Globe2, Pencil, Plus, Search, Trash2 } from 'lucide-react'
import { useWorkspace, useTranslation, type Provider } from '../workspace'
import { ApiError, api, keyScopeChanges, providerInput, type ProviderKeyDraft } from '../api'
import { ProviderDialog, ProviderMark } from '../components/Provider'
import { DialogActions, Modal, SectionHeading, StatusDot, StatusText } from '../components/UI'
import { Dropdown } from '../components/Dropdown'

export function ProvidersView() {
  const { providers, notify, routes, channelGroups, run } = useWorkspace()
  const t = useTranslation()

  const groupLabel = (id: string) =>
    id === 'official'
      ? t('officialChannels')
      : id === 'free'
        ? t('freeChannels')
        : id === 'team'
          ? t('teamChannels')
          : channelGroups.find((item) => item.id === id)?.name || t('noGroup')

  const protocolLabel = (type: string) =>
    type === 'anthropic'
      ? t('anthropicCompatible')
      : type === 'gemini'
        ? t('geminiCompatible')
        : type === 'openai-responses'
          ? t('openaiResponsesCompatible')
          : t('openaiCompatible')

  const [editing, setEditing] = useState<Provider | null>(null)
  const [dialogOpen, setDialogOpen] = useState(false)
  const [deleting, setDeleting] = useState<Provider | null>(null)
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState('All')
  const [groupFilter, setGroupFilter] = useState('all')

  const filtered = providers.filter(
    (p) =>
      p.name.toLowerCase().includes(query.toLowerCase()) &&
      (filter === 'All' || (filter === 'Active' ? p.enabled : !p.enabled)) &&
      (groupFilter === 'all' || p.group === groupFilter),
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
      // Single-address channels persist new entered keys here; unified PUTs
      // already persist every address's keys via endpoints[].secrets, so
      // posting them again would duplicate. Stored keys only update scope.
      if (provider.mode !== 'unified') {
        for (const key of keys) {
          if (key.value.trim()) {
            await run(() =>
              api(`/api/v1/providers/${provider.id}/keys`, {
                method: 'POST',
                // Single-mode saves only submit first-address keys, and the
                // PUT above already reconciled the address rows: null lets
                // the backend resolve the stored first row. Dialog-local
                // draft ids must never reach the wire (FK failure or, worse,
                // a collision with another channel's endpoint row).
                body: JSON.stringify({ secret: key.value.trim(), models: key.models, endpoint_id: null }),
              }), ['providers'],
            )
          }
        }
      }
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

  const remove = async () => {
    if (!deleting) return
    await run(() =>
      api(`/api/v1/providers/${deleting.id}/enabled`, {
        method: 'POST',
        body: JSON.stringify({ enabled: false }),
      }), ['providers', 'routes'],
    )
    notify(t('providerDisconnected', { name: deleting.name }))
    setDeleting(null)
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

      <div className="provider-overview glass-panel">
        <span className="provider-overview-icon" aria-hidden="true">
          <Globe2 size={19} />
        </span>
        <div className="tabular">
          <strong>
            {enabledCount} {t('providersConnected')}
          </strong>
          <span>
            {totalModels} {t('modelsAvailable')}
          </span>
        </div>
        <span className="provider-overview-status">
          {enabledCount > 0 && <StatusDot />}
          <StatusText tone={enabledCount > 0 ? 'positive' : 'neutral'}>
            {enabledCount > 0
              ? t('readyNext')
              : providers.length
                ? t('gatewayPaused')
                : t('noProvidersConfigured')}
          </StatusText>
        </span>
      </div>

      <div className="list-toolbar provider-toolbar">
        <div className="search-field">
          <Search size={15} />
          <input
            aria-label={t('findProvider')}
            placeholder={t('findProvider')}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <div className="filter-tabs">
          {['All', 'Active', t('paused')].map((item) => (
            <button
              type="button"
              key={item}
              className={filter === item ? 'active' : ''}
              onClick={() => setFilter(item)}
            >
              {item === 'All' ? t('all') : item === 'Active' ? t('active') : t('pausedFilter')}
            </button>
          ))}
        </div>
        <Dropdown
          className="filter-select"
          variant="compact"
          label={t('allGroups')}
          value={groupFilter}
          options={[
            { value: 'all', label: t('allGroups') },
            ...channelGroups.map((item) => ({ value: item.id, label: groupLabel(item.id) })),
          ]}
          onChange={setGroupFilter}
        />
      </div>

      {filtered.length ? (
        <>
          <div className="table-scroll">
            <table className="overview-table providers-table">
              <thead>
                <tr>
                  <th>{t('channelColumn')}</th>
                  <th>{t('protocol')}</th>
                  <th>{t('endpointColumn')}</th>
                  <th>{t('modelsColumn')}</th>
                  <th>{t('keysColumn')}</th>
                  <th>{t('requestCount')}</th>
                  <th>{t('attempts')}</th>
                  <th>{t('successRate')}</th>
                  <th>{t('avgLatency')}</th>
                  <th>{t('status')}</th>
                  <th>{t('actions')}</th>
                </tr>
              </thead>
              <tbody>
                {filtered.map((provider) => (
                  <tr key={provider.id} className={provider.enabled ? '' : 'is-disabled'}>
                    <td>
                      <div className="overview-channel">
                        <ProviderMark {...provider} />
                        <div>
                          <strong>{provider.name}</strong>
                          <span className="muted">{groupLabel(provider.group)}</span>
                        </div>
                      </div>
                    </td>
                    <td>
                      <span className="overview-type-badge">{protocolLabel(provider.type)}</span>
                    </td>
                    <td className="mono provider-endpoint" title={provider.endpoint}>
                      {provider.endpoint || '—'}
                    </td>
                    <td className="tabular">{provider.models}</td>
                    <td className="tabular">{provider.keyCount ?? 0}</td>
                    <td className="tabular">{provider.requests}</td>
                    <td className="tabular">{provider.attempts}</td>
                    <td className="tabular">{provider.success}</td>
                    <td className="tabular">
                      {provider.latency ? `${provider.latency} ms` : '—'}
                    </td>
                    <td>
                      <StatusText tone={provider.enabled ? 'positive' : 'neutral'}>
                        {provider.enabled ? t('operational') : t('paused')}
                      </StatusText>
                    </td>
                    <td>
                      <div className="row-actions">
                        <button
                          type="button"
                          role="switch"
                          aria-checked={provider.enabled}
                          aria-label={t('toggleNamed', { name: provider.name })}
                          onClick={() =>
                            run(() =>
                              api(`/api/v1/providers/${provider.id}/enabled`, {
                                method: 'POST',
                                body: JSON.stringify({ enabled: !provider.enabled }),
                              }), ['providers', 'routes'],
                            ).catch((cause) =>
                              notify(cause instanceof Error ? cause.message : String(cause)),
                            )
                          }
                          className={`toggle ${provider.enabled ? 'enabled' : ''}`}
                        >
                          <span />
                        </button>
                        <button
                          type="button"
                          className="icon-button"
                          aria-label={t('manage')}
                          onClick={() => {
                            setEditing(provider)
                            setDialogOpen(true)
                          }}
                        >
                          <Pencil size={14} />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <button
            type="button"
            className="provider-table-foot"
            onClick={() => {
              setEditing(null)
              setDialogOpen(true)
            }}
          >
            <Plus size={15} />
            {t('bringProvider')}
          </button>
        </>
      ) : providers.length === 0 ? (
        <div className="empty-state glass-panel">
          <strong>{t('noProvidersConfigured')}</strong>
          <p>{t('noProvidersConfiguredHint')}</p>
          <button
            type="button"
            className="button primary"
            onClick={() => {
              setEditing(null)
              setDialogOpen(true)
            }}
          >
            <Plus size={15} />
            {t('addProvider')}
          </button>
        </div>
      ) : (
        <div className="empty-state glass-panel">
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
          editing
            ? () => {
                setDeleting(editing)
                setDialogOpen(false)
              }
            : undefined
        }
      />

      <Modal
        open={!!deleting}
        onClose={() => setDeleting(null)}
        title={t('disconnectNamed', { name: deleting?.name || '' })}
        description={t('disconnectWarning')}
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
            void remove()
          }}
        >
          <DialogActions
            onClose={() => setDeleting(null)}
            label={t('confirmDisconnect')}
            danger
          />
        </form>
      </Modal>
    </>
  )
}
