import { useCallback, useEffect, useMemo, useState } from 'react'
import { Clock3, Copy, KeyRound, Lock, Pencil, Plus, ShieldCheck, Trash2 } from 'lucide-react'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { api, keyCreateInput, keyEditDraft, keyInput, policyInput } from '../api'
import type { KeyPolicy, KeyPolicyDraft } from '../key-policy'
import { formatRequestDateTime } from '../analytics'
import { LiveRefreshCoalescer } from '../live-refresh'
import { enabledFirst } from '../management-list'
import { WorkspaceRefreshQueue } from '../workspace-data'
import {
  formatCount,
  formatCostMicros,
  type KeyUsageResponse,
  type KeyUsageRow,
  type UsageResponse,
} from '../usage'
import { DialogActions, Modal, SectionHeading, StatusText, Toggle } from '../components/UI'
import KeyPolicyDialog from '../components/KeyPolicyDialog'
import KeyCopyDialog from '../components/KeyCopyDialog'

type KeyUsage = { requests: number; tokens: number; cost: number }

// Key management is its own destination (the reference console lists it under
// Gateway) and carries the 24-hour traffic the MCP usage projection already
// computes; the Settings → Security tab keeps only gateway-wide switches.
export function KeysView() {
  const { clientKeys, providers, routes, requests, analytics, notify, run, session } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const isAdmin = session?.role === 'admin'
  const [copyingKeyId, setCopyingKeyId] = useState<number | null>(null)
  const [newKeyOpen, setNewKeyOpen] = useState(false)
  const [editingKeyId, setEditingKeyId] = useState<number | null>(null)
  const [deletingKeyId, setDeletingKeyId] = useState<number | null>(null)
  const [usage, setUsage] = useState<Record<number, KeyUsage>>({})
  const [usageFailed, setUsageFailed] = useState(false)
  const [quota, setQuota] = useState<Record<number, KeyUsageRow>>({})
  const [quotaFailed, setQuotaFailed] = useState(false)

  const loadUsage = useCallback(async () => {
    try {
      const response = await api<UsageResponse>('/api/v1/usage?period=24%20hours&group_by=key')
      const next: Record<number, KeyUsage> = {}
      for (const group of response.groups) {
        if (group.client_key_id === null || group.client_key_id === undefined) continue
        next[group.client_key_id] = {
          requests: group.requests,
          tokens: group.input_tokens + group.output_tokens,
          cost: group.cost_micros,
        }
      }
      setUsage(next)
      setUsageFailed(false)
    } catch {
      // Traffic is supplementary: a failure must not hide the key list.
      setUsageFailed(true)
    }
  }, [])

  // The quota counters are window independent (all-time tokens, today's amount,
  // the current UTC minute), so this load is separate from the 24h traffic one;
  // a failure only blanks the quota columns.
  const loadQuota = useCallback(async () => {
    try {
      const response = await api<KeyUsageResponse>('/api/v1/keys/usage?period=30%20days')
      const next: Record<number, KeyUsageRow> = {}
      for (const row of response.keys) next[row.key_id] = row
      setQuota(next)
      setQuotaFailed(false)
    } catch {
      // Counters are supplementary too: drop them so the columns fall back to
      // the configured limits / em dashes instead of showing stale numbers.
      setQuota({})
      setQuotaFailed(true)
    }
  }, [])

  const usageRefresh = useMemo(() => {
    const queue = new WorkspaceRefreshQueue()
    return new LiveRefreshCoalescer(() => queue.run(async () => {
      await Promise.all([loadUsage(), loadQuota()])
    }))
  }, [loadUsage, loadQuota])

  useEffect(() => {
    if (!document.hidden) void usageRefresh.schedule(['keys'])
  }, [usageRefresh, clientKeys, requests, analytics])

  useEffect(() => {
    const refreshVisible = () => {
      if (!document.hidden) void usageRefresh.schedule(['keys'])
    }
    // Counters expire even without traffic: re-read rolling minute/day windows.
    const timer = window.setInterval(refreshVisible, 15_000)
    document.addEventListener('visibilitychange', refreshVisible)
    return () => {
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', refreshVisible)
      usageRefresh.cancel()
    }
  }, [usageRefresh])

  const createKey = async (policy: KeyPolicy) => {
    const created = await run(() =>
      api<{ id: number }>('/api/v1/keys', {
        method: 'POST',
        body: JSON.stringify(keyCreateInput(policy)),
      }), ['keys'],
    )
    try {
      await run(() =>
        api(`/api/v1/keys/${created.id}/policy`, {
          method: 'POST',
          body: JSON.stringify(policyInput(policy, providers)),
        }), ['keys'],
      )
    } catch (cause) {
      await run(() => api(`/api/v1/keys/${created.id}/revoke`, { method: 'POST' }), ['keys']).catch(
        () => undefined,
      )
      throw cause
    }
    if (!policy.enabled) {
      await run(() =>
        api(`/api/v1/keys/${created.id}/enabled`, {
          method: 'POST',
          body: JSON.stringify({ enabled: false }),
        }), ['keys'],
      )
    }
    setNewKeyOpen(false)
    notify(t('keyGenerated'))
  }

  const updateKey = async (id: number, policy: KeyPolicy) => {
    await run(() =>
      api(`/api/v1/keys/${id}`, {
        method: 'PUT',
        body: JSON.stringify(keyInput(policy, clientKeys.find((key) => key.id === id))),
      }), ['keys'],
    )
    await run(() =>
      api(`/api/v1/keys/${id}/policy`, {
        method: 'POST',
        body: JSON.stringify(policyInput(policy, providers)),
      }), ['keys'],
    )
    await run(() =>
      api(`/api/v1/keys/${id}/enabled`, {
        method: 'POST',
        body: JSON.stringify({ enabled: policy.enabled }),
      }), ['keys'],
    )
    setEditingKeyId(null)
    notify(t('keyUpdated'))
  }

  const editingKey = editingKeyId === null ? null : clientKeys.find((key) => key.id === editingKeyId) ?? null
  const editingDraft: KeyPolicyDraft | undefined = useMemo(
    () =>
      editingKey
        ? keyEditDraft(
            editingKey,
            routes.filter((route) => route.active).map((route) => route.slug || String(route.id)),
            new Map(providers.map((provider) => [provider.id, provider.name])),
          )
        : undefined,
    [editingKey, routes, providers],
  )
  const orderedClientKeys = enabledFirst(clientKeys, (key) => key.enabled)

  const toggleKey = async (id: number, enabled: boolean) => {
    try {
      await run(() =>
        api(`/api/v1/keys/${id}/enabled`, {
          method: 'POST',
          body: JSON.stringify({ enabled }),
        }), ['keys'],
      )
      notify(t(enabled ? 'keyEnabledNotice' : 'keyDisabledNotice'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }

  return (
    <>
      <SectionHeading
        eyebrow={t('keys')}
        title={t('keys')}
        description={t('keysSubtitle')}
        action={
          isAdmin ? (
            <button type="button" className="button primary" onClick={() => setNewKeyOpen(true)}>
              <Plus size={15} />
              {t('createKey')}
            </button>
          ) : undefined
        }
      />

      <section className="management-panel glass-panel">
        {clientKeys.length > 0 && (
          <table className="management-table keys-table">
            <thead>
              <tr>
                <th className="key-identity">{t('keyName')}</th>
                <th className="key-rates">{t('rateLimits')}</th>
                <th>{t('keyUsageLimits')}</th>
                <th className="key-traffic">{t('last24h')}</th>
                {isAdmin && <th className="management-actions">{t('actions')}</th>}
              </tr>
            </thead>
            <tbody>
              {orderedClientKeys.map((key) => {
                const traffic = usage[key.id]
                const limits = quota[key.id]
                const rate = (used: number | undefined, limit: number) => {
                  if (used === undefined) return limit > 0 ? formatCount(limit, locale) : '—'
                  return limit > 0 ? `${formatCount(used, locale)} / ${formatCount(limit, locale)}` : formatCount(used, locale)
                }
                return (
                  <tr key={key.id} className={key.enabled ? '' : 'is-disabled'}>
                    <td className="key-identity">
                      <div className="key-cell">
                        <span className="key-icon"><KeyRound size={16} /></span>
                        <div>
                          <div className="key-name">
                            <strong title={key.name}>{key.name}</strong>
                            {isAdmin && (key.copyable ? (
                              <button
                                type="button"
                                className="icon-button"
                                onClick={() => setCopyingKeyId(key.id)}
                                aria-label={t('copyApiKey')}
                                title={t('copyApiKey')}
                              >
                                <Copy size={15} />
                              </button>
                            ) : (
                              <span className="key-legacy-copy" title={t('keyNotCopyable')} aria-label={t('keyNotCopyable')}>
                                <Lock size={13} />
                              </span>
                            ))}
                          </div>
                          <div className="management-meta">
                            <StatusText tone={key.enabled ? 'positive' : 'warning'}>
                              {key.enabled ? t('enabled') : t('disabled')}
                            </StatusText>
                            {key.mcp_enabled && <span className="key-mcp">{key.mcp_write ? t('mcpBadgeWrite') : t('mcpBadgeRead')}</span>}
                            <span>{t('modelsCount', { count: key.models.length })}</span>
                          </div>
                          <div className="key-expiry" title={t('expires')}>
                            <Clock3 size={12} />
                            {key.expires_at ? formatRequestDateTime(key.expires_at, locale) : t('neverExpires')}
                          </div>
                        </div>
                      </div>
                    </td>
                    <td className="key-rates" data-label={t('rateLimits')}>
                      <dl className="key-metrics">
                        <dt>RPM</dt><dd>{rate(limits?.rpm_used, key.rpm)}</dd>
                        <dt>TPM</dt><dd>{rate(limits?.tpm_used, key.tpm)}</dd>
                      </dl>
                    </td>
                    <td className="key-quotas" data-label={t('keyUsageLimits')}>
                      <dl className="key-metrics">
                        <dt>{t('keyQuotaTokens')}</dt>
                        <dd>{limits ? rate(limits.token_limit_used, key.token_limit) : '—'}</dd>
                        <dt>{t('keyQuotaAmount')}</dt>
                        <dd>
                          {limits ? formatCostMicros(limits.amount_used_today_micros) : '—'}
                          {limits && key.max_amount_micros > 0 && ` / ${formatCostMicros(key.max_amount_micros)}`}
                        </dd>
                      </dl>
                    </td>
                    <td className="key-traffic" data-label={t('last24h')}>
                      <dl className="key-metrics">
                        <dt>{t('requestCount')}</dt><dd>{traffic ? formatCount(traffic.requests, locale) : '—'}</dd>
                        <dt>{t('tokens')}</dt><dd>{traffic ? formatCount(traffic.tokens, locale) : '—'}</dd>
                        <dt>{t('cost')}</dt><dd>{traffic ? formatCostMicros(traffic.cost) : '—'}</dd>
                      </dl>
                    </td>
                    {isAdmin && (
                      <td className="management-actions">
                        <div className="row-actions">
                          <button
                            type="button"
                            className="icon-button"
                            onClick={() => setEditingKeyId(key.id)}
                            aria-label={t('editNamed', { name: key.name })}
                            title={t('editNamed', { name: key.name })}
                          >
                            <Pencil size={15} />
                          </button>
                          <Toggle
                            label={t('toggleNamed', { name: key.name })}
                            checked={key.enabled}
                            onChange={() => void toggleKey(key.id, !key.enabled)}
                          />
                          <button
                            type="button"
                            className="icon-button danger-icon"
                            onClick={() => setDeletingKeyId(key.id)}
                            aria-label={t('deleteNamed', { name: key.name })}
                            title={t('deleteNamed', { name: key.name })}
                          >
                            <Trash2 size={15} />
                          </button>
                        </div>
                      </td>
                    )}
                  </tr>
                )
              })}
            </tbody>
          </table>
        )}

        {clientKeys.length === 0 && <div className="empty-state">{t('noPreviewKeys')}</div>}
        {(usageFailed || quotaFailed) && <p className="setting-note">{t('usageUnavailable')}</p>}
        <div className="settings-inline-note">
          <ShieldCheck size={14} />
          {t('keyOneTime')}
        </div>
      </section>

      <KeyPolicyDialog open={newKeyOpen} onClose={() => setNewKeyOpen(false)} onCreate={createKey} />

      <KeyPolicyDialog
        key={editingKeyId ?? 'edit'}
        open={editingKey !== null}
        onClose={() => setEditingKeyId(null)}
        onCreate={(policy) => updateKey(editingKeyId!, policy)}
        initial={editingDraft}
      />

      <KeyCopyDialog
        open={copyingKeyId !== null}
        keyId={copyingKeyId}
        keyName={clientKeys.find((key) => key.id === copyingKeyId)?.name ?? ''}
        onClose={() => setCopyingKeyId(null)}
        onCopied={() => {
          setCopyingKeyId(null)
          notify(t('copiedApiKey'))
        }}
      />

      <Modal
        open={deletingKeyId !== null}
        onClose={() => setDeletingKeyId(null)}
        title={t('deleteKeyTitle')}
        description={t('deleteKeyDescription', {
          name: clientKeys.find((key) => key.id === deletingKeyId)?.name ?? '',
        })}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            const id = deletingKeyId!
            setDeletingKeyId(null)
            run(() => api(`/api/v1/keys/${id}`, { method: 'DELETE' }), ['keys'])
              .then(() => {
                notify(t('keyDeletedNotice'))
              })
              .catch((cause) => notify(cause instanceof Error ? cause.message : String(cause)))
          }}
        >
          <DialogActions
            onClose={() => setDeletingKeyId(null)}
            label={t('deleteKeyConfirm')}
            danger
          />
        </form>
      </Modal>
    </>
  )
}
