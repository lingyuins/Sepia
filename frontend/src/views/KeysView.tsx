import { useCallback, useEffect, useMemo, useState } from 'react'
import { Check, Copy, Eye, EyeOff, KeyRound, Pencil, Plus, ShieldCheck, Trash2 } from 'lucide-react'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { api, keyEditDraft, keyInput, policyInput } from '../api'
import type { KeyPolicy, KeyPolicyDraft } from '../key-policy'
import { formatRequestDateTime } from '../analytics'
import { LiveRefreshCoalescer } from '../live-refresh'
import { WorkspaceRefreshQueue } from '../workspace-data'
import {
  formatCount,
  formatCostMicros,
  type KeyUsageResponse,
  type KeyUsageRow,
  type UsageResponse,
} from '../usage'
import { DialogActions, Modal, SectionHeading, StatusText, Toggle } from '../components/UI'
import KeyPolicyDialog, { type PreviewKey } from '../components/KeyPolicyDialog'

type KeyUsage = { requests: number; tokens: number; cost: number }

// Key management is its own destination (the reference console lists it under
// Gateway) and carries the 24-hour traffic the MCP usage projection already
// computes; the Settings → Security tab keeps only gateway-wide switches.
export function KeysView() {
  const { clientKeys, providers, routes, requests, analytics, notify, run, session } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const isAdmin = session?.role === 'admin'
  const [revealed, setRevealed] = useState<number | null>(null)
  const [copied, setCopied] = useState<number | null>(null)
  const [createdKey, setCreatedKey] = useState<PreviewKey | null>(null)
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
      api<{ id: number; plaintext: string }>('/api/v1/keys', {
        method: 'POST',
        body: JSON.stringify(keyInput(policy)),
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
    setCreatedKey({ ...policy, id: created.id, value: created.plaintext, created: t('justNow') })
    setRevealed(created.id)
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

  const toggleKey = async (id: number, enabled: boolean) => {
    try {
      await run(() =>
        api(`/api/v1/keys/${id}/enabled`, {
          method: 'POST',
          body: JSON.stringify({ enabled }),
        }), ['keys'],
      )
      if (!enabled && createdKey?.id === id) setCreatedKey(null)
      notify(t(enabled ? 'keyEnabledNotice' : 'keyDisabledNotice'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }

  const copy = async (id: number, value: string) => {
    try {
      await navigator.clipboard.writeText(value)
      setCopied(id)
      setTimeout(() => setCopied(null), 1500)
    } catch {
      notify(t('clipboardUnavailable'))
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

      <section className="settings-card glass-panel">
        <div className="table-scroll">
          <table className="requests-table overview-table">
            <thead>
              <tr>
                <th>{t('keyName')}</th>
                <th>{t('status')}</th>
                <th>{t('keyModelsHeader')}</th>
                <th>{t('rateLimits')}</th>
                <th>{t('keyQuotaTokens')}</th>
                <th>{t('keyQuotaAmount')}</th>
                <th>{t('requests24h')}</th>
                <th>{t('tokens24h')}</th>
                <th>{t('cost24h')}</th>
                <th>{t('expires')}</th>
                <th aria-label={t('actions')} />
              </tr>
            </thead>
            <tbody>
              {clientKeys.map((key) => {
                const value = createdKey?.id === key.id ? createdKey.value : ''
                const traffic = usage[key.id]
                const limits = quota[key.id]
                // A limit of 0 means "no limit", so the used counter stands
                // alone instead of rendering `12/0 RPM`. Without counters only
                // the configured limits exist and an unlimited one is omitted,
                // exactly like the overview key card.
                const rateCell = limits
                  ? `${key.rpm > 0 ? `${formatCount(limits.rpm_used, locale)}/${key.rpm}` : formatCount(limits.rpm_used, locale)} RPM · ${key.tpm > 0 ? `${formatCount(limits.tpm_used, locale)}/${key.tpm}` : formatCount(limits.tpm_used, locale)} TPM`
                  : [key.rpm > 0 ? `${key.rpm} RPM` : '', key.tpm > 0 ? `${key.tpm} TPM` : '']
                      .filter(Boolean)
                      .join(' · ') || '—'
                return (
                  <tr key={key.id} className={key.enabled ? '' : 'is-disabled'}>
                    <td>
                      <div className="key-cell">
                        <span className="key-icon">
                          <KeyRound size={15} />
                        </span>
                        <div>
                          <strong>{key.name}</strong>
                          <code className="mono">
                            {value && revealed === key.id ? value : key.token_hint ?? 'sk-sepia-••••••••'}
                          </code>
                        </div>
                        {value && (
                          <button
                            type="button"
                            className="icon-button"
                            onClick={() => setRevealed(revealed === key.id ? null : key.id)}
                            aria-label={revealed === key.id ? t('hideApiKey') : t('showApiKey')}
                          >
                            {revealed === key.id ? <EyeOff size={15} /> : <Eye size={15} />}
                          </button>
                        )}
                        {value && (
                          <button
                            type="button"
                            className="icon-button"
                            onClick={() => copy(key.id, value)}
                            aria-label={t('copyApiKey')}
                          >
                            {copied === key.id ? <Check size={15} /> : <Copy size={15} />}
                          </button>
                        )}
                      </div>
                    </td>
                    <td>
                      <StatusText tone={key.enabled ? 'positive' : 'warning'}>
                        {key.enabled ? t('enabled') : t('disabled')}
                      </StatusText>
                      {key.mcp_enabled && (
                        <StatusText tone="positive">
                          {key.mcp_write ? t('mcpBadgeWrite') : t('mcpBadgeRead')}
                        </StatusText>
                      )}
                    </td>
                    <td className="tabular">{key.models.length}</td>
                    <td className="tabular">{rateCell}</td>
                    <td className="tabular">
                      {limits
                        ? key.token_limit > 0
                          ? `${formatCount(limits.token_limit_used, locale)} / ${formatCount(key.token_limit, locale)}`
                          : formatCount(limits.token_limit_used, locale)
                        : '—'}
                    </td>
                    <td className="tabular">
                      {limits
                        ? key.max_amount_micros > 0
                          ? `${formatCostMicros(limits.amount_used_today_micros)} / ${formatCostMicros(key.max_amount_micros)}`
                          : formatCostMicros(limits.amount_used_today_micros)
                        : '—'}
                    </td>
                    <td className="tabular strong">
                      {traffic ? formatCount(traffic.requests, locale) : '—'}
                    </td>
                    <td className="tabular">{traffic ? formatCount(traffic.tokens, locale) : '—'}</td>
                    <td className="tabular">{traffic ? formatCostMicros(traffic.cost) : '—'}</td>
                    <td className="tabular">
                      {key.expires_at ? formatRequestDateTime(key.expires_at, locale) : t('neverExpires')}
                    </td>
                    <td>
                      {isAdmin && (
                        <div className="row-actions">
                          <button
                            type="button"
                            className="icon-button"
                            onClick={() => setEditingKeyId(key.id)}
                            aria-label={t('editNamed', { name: key.name })}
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
                          >
                            <Trash2 size={15} />
                          </button>
                        </div>
                      )}
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        </div>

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
                if (createdKey?.id === id) setCreatedKey(null)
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
