import { useState } from 'react'
import { Check, ChevronDown, ShieldCheck } from 'lucide-react'
import { parseKeyPolicy, splitExcludedProviders, type KeyPolicy, type KeyPolicyDraft } from '../key-policy'
import { ALL_ROUTES_GROUP_ID, allRouteModels, scopedModels, setVisibleKeyModels } from '../key-models'
import { useTranslation, useWorkspace } from '../workspace'
import { DialogActions, InfoTip, Modal, Toggle } from './UI'

function KeyField({ label, value, onChange, placeholder = '', type = 'text', hint, required = false, disabled = false }: { label: string; value: string; onChange: (value: string, badInput: boolean) => void; placeholder?: string; type?: string; hint?: string; required?: boolean; disabled?: boolean }) {
  return (
    <label className="key-policy-field">
      <span>{label}{hint && <InfoTip text={hint} />}</span>
      {/* `badInput` travels with the value: a number input holding a lone `.` reports
          value '' while the text is unparseable, and a collapsed section unmounts
          the native check that would otherwise catch it on submit (#598). */}
      <input className="field" type={type} value={value} placeholder={placeholder} onChange={(event) => onChange(event.target.value, event.target.validity.badInput)} required={required} min={type === 'number' ? '0' : undefined} step={type === 'number' ? 'any' : undefined} disabled={disabled} />
    </label>
  )
}

export default function KeyPolicyDialog({ onClose, onCreate, initial }: { onClose: () => void; onCreate: (policy: KeyPolicy) => Promise<void>; initial?: KeyPolicyDraft }) {
  const { providers, channelGroups, routes, modelGroups } = useWorkspace()
  const t = useTranslation()
  const modelOptions = scopedModels(providers, routes)
  const routeModels = modelOptions.filter((model) => model.route).map((model) => model.value)
  const providerModels = modelOptions.filter((model) => !model.route).map((model) => model.value)
  const emptyDraft = (): KeyPolicyDraft => ({ name: '', customValue: '', maxAmount: '', tokenLimit: '', rpm: '0', tpm: '0', modelQuotas: '', ipWhitelist: '', expiresAt: '', routeModels: [...routeModels], providerModels: [...providerModels], allowedGroups: [], modelGroups: [], excludedProviders: [], enabled: true, mcpEnabled: false, mcpWrite: false })
  // Each open mounts a fresh form. Later catalog updates only change the options.
  const [draft, setDraft] = useState<KeyPolicyDraft>(() => (initial ? { ...initial } : emptyDraft()))
  const [limitsOpen, setLimitsOpen] = useState(false)
  const [accessTab, setAccessTab] = useState<'modelGroups' | 'routeGroups' | 'keyModels' | 'keyGroups' | 'keyExcluded'>('modelGroups')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const update = <K extends keyof KeyPolicyDraft>(key: K, value: KeyPolicyDraft[K]) => { setDraft((current) => ({ ...current, [key]: value })); setError('') }
  // Number fields remember whether the browser could read their text; see
  // KeyPolicyDraft.badInput. A later valid edit clears the mark.
  const updateNumber = (key: 'maxAmount' | 'rpm' | 'tpm', value: string, badInput: boolean) => {
    setDraft((current) => {
      const marked = new Set(current.badInput)
      if (badInput) marked.add(key); else marked.delete(key)
      return { ...current, [key]: value, badInput: marked }
    })
    setError('')
  }
  const numberFields = (key: 'maxAmount' | 'rpm' | 'tpm') => ({
    value: draft[key],
    onChange: (value: string, badInput: boolean) => updateNumber(key, value, badInput),
  })
  const toggleListItem = (key: 'routeModels' | 'providerModels' | 'allowedGroups', value: string) => update(key, draft[key].includes(value) ? draft[key].filter((item) => item !== value) : [...draft[key], value])
  const toggleExcludedProvider = (id: number) => update('excludedProviders', draft.excludedProviders.includes(id) ? draft.excludedProviders.filter((item) => item !== id) : [...draft.excludedProviders, id])
  const toggleModelGroup = (id: number) => update('modelGroups', draft.modelGroups.includes(id) ? draft.modelGroups.filter((item) => item !== id) : [...draft.modelGroups, id])
  // Members granted through a checked model group: shown checked but locked,
  // since the group (not the individual checkbox) authorizes them.
  const groupGranted = new Map<string, string>()
  for (const group of modelGroups) {
    if (!draft.modelGroups.includes(group.id)) continue
    const name = group.id === ALL_ROUTES_GROUP_ID ? t('allRoutesGroupName') : group.name
    // The built-in group's members are recomputed from the live route catalog
    // so newly created routes/candidates show as granted immediately.
    const members = group.id === ALL_ROUTES_GROUP_ID ? allRouteModels(routes) : group.members
    for (const member of members) if (!groupGranted.has(member)) groupGranted.set(member, name)
  }
  const grantHint = (value: string) => t('modelGroupFromGroup', { name: groupGranted.get(value) || t('modelGroups') })
  const selectVisible = (field: 'routeModels' | 'providerModels', selected: boolean) => {
    const visible = field === 'routeModels' ? routeModels : providerModels
    setDraft((current) => setVisibleKeyModels(current, field, visible, groupGranted, selected))
    setError('')
  }
  const submit = async (event: React.FormEvent) => {
    event.preventDefault()
    if (busy) return
    try {
      const policy = parseKeyPolicy(draft)
      if (!policy.name) { setError(t('keyPolicyName')); return }
      setBusy(true)
      try { await onCreate(policy) }
      catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)) }
      finally { setBusy(false) }
    } catch (cause) {
      if (cause instanceof Error && cause.message === 'Invalid custom key') {
        setError(t('keyCustomValueInvalid'))
      } else {
        // Parse failures live on the limits fields; show them even when the
        // section was collapsed so the error is not hidden.
        setLimitsOpen(true)
        setError(t('keyPolicyError'))
      }
    }
  }
  const groupLabel = (id: string, fallback: string) => id === 'official' ? t('officialChannels') : id === 'free' ? t('freeChannels') : id === 'team' ? t('teamChannels') : fallback
  const missingExcluded = splitExcludedProviders(draft.excludedProviders, providers).missing

  return <Modal open onClose={onClose} title={initial ? t('editKeyTitle') : t('createKey')} description={initial ? t('editKeyDescription') : t('newKeyDescription')} descriptionTip size="key-policy-dialog key-editor-dialog">
    <form className="key-policy-form" onSubmit={submit}>
      {/* A submitted save is in flight until the dialog unmounts; edits made
          while the submit button is disabled never reach any request and are
          silently dropped when success closes the dialog (#592). */}
      <fieldset className="key-policy-scroll" disabled={busy}>
        <section className="key-policy-section">
          <div className="key-policy-grid">
            <KeyField label={t('keyName')} value={draft.name} onChange={(value) => update('name', value)} placeholder={t('keyPolicyNamePlaceholder')} required />
            {!initial && <KeyField label={t('keyCustomValue')} value={draft.customValue} onChange={(value) => update('customValue', value)} placeholder={t('keyCustomValuePlaceholder')} type="password" hint={t('keyCustomValueHint')} />}
          </div>
        </section>
        <section className={`key-policy-section key-limits-section ${limitsOpen ? 'expanded' : ''}`}>
          <h3><button type="button" className="key-section-toggle" aria-expanded={limitsOpen} onClick={() => setLimitsOpen(!limitsOpen)}><span>{t('keyLimits')}</span><ChevronDown size={15} /></button></h3>
          {limitsOpen && <>
          <div className="key-policy-grid">
            <KeyField label={t('keyMaxAmount')} {...numberFields('maxAmount')} placeholder={t('keyAmountPlaceholder')} type="number" hint={t('keyUnlimited')} />
            <KeyField label={t('keyTokenLimit')} value={draft.tokenLimit} onChange={(value) => update('tokenLimit', value)} placeholder={t('keyTokenPlaceholder')} hint={t('keyUnlimited')} />
            <KeyField label={t('keyRpm')} {...numberFields('rpm')} type="number" />
            <KeyField label={t('keyTpm')} {...numberFields('tpm')} type="number" />
          </div>
          <label className="key-policy-field">
            <span>{t('keyQuotas')}</span>
            <textarea className="field key-quota-input" value={draft.modelQuotas} placeholder={'{"gpt-4o":{"rpm":5,"tpm":50000}}'} onChange={(event) => update('modelQuotas', event.target.value)} spellCheck={false} rows={3} />
          </label>
          <KeyField label={t('keyIpWhitelist')} value={draft.ipWhitelist} onChange={(value) => update('ipWhitelist', value)} placeholder={t('keyIpPlaceholder')} />
          <div className="key-policy-grid">
            <KeyField label={t('keyExpiry')} value={draft.expiresAt} onChange={(value) => update('expiresAt', value)} type="datetime-local" />
            <button type="button" className="key-never-expiry" onClick={() => update('expiresAt', '')}><ShieldCheck size={15} />{t('keyNever')}{!draft.expiresAt && <Check size={14} />}</button>
          </div>
          </>}
        </section>
        <section className="key-policy-section">
          <h3>{t('keyAccess')}{accessTab === 'modelGroups' && <InfoTip text={t('modelGroupsHint')} />}</h3>
          <div className="key-access-tabs" role="tablist" aria-label={t('keyAccess')}>
            {([
              ['modelGroups', t('modelGroups'), draft.modelGroups.length],
              ['routeGroups', t('routeGroups'), routeModels.filter((model) => draft.routeModels.includes(model) || groupGranted.has(model)).length],
              ['keyModels', t('keyModels'), providerModels.filter((model) => draft.providerModels.includes(model) || groupGranted.has(model)).length],
              ['keyGroups', t('keyGroups'), draft.allowedGroups.length],
              ['keyExcluded', t('keyExcluded'), draft.excludedProviders.length],
            ] as const).map(([id, label, count]) => (
              <button
                key={id}
                type="button"
                role="tab"
                aria-selected={accessTab === id}
                className={accessTab === id ? 'active' : ''}
                onClick={() => setAccessTab(id)}
              >
                {label}
                {count > 0 && <span className="key-access-count">{count}</span>}
              </button>
            ))}
          </div>
          <fieldset className="key-policy-field" hidden={accessTab !== 'modelGroups'}>
            <legend className="sr-only">{t('modelGroups')}</legend>
            <div className="key-option-grid">
              {modelGroups.map((group) => {
                const builtin = group.id === ALL_ROUTES_GROUP_ID
                return (
                  <label className={draft.modelGroups.includes(group.id) ? 'selected' : ''} key={group.id} title={builtin ? t('allRoutesGroupHint') : undefined}>
                    <input type="checkbox" checked={draft.modelGroups.includes(group.id)} onChange={() => toggleModelGroup(group.id)} />
                    <span>
                      {builtin ? t('allRoutesGroupName') : group.name}
                      <small>{builtin ? t('allRoutesGroupScope') : `${group.members.length} ${t('models')}`}</small>
                    </span>
                  </label>
                )
              })}
            </div>
          </fieldset>
          <fieldset className="key-policy-field" hidden={accessTab !== 'routeGroups'}>
            <legend className="sr-only">{t('routeGroups')}</legend>
            <div className="key-selection-actions">
              <button type="button" onClick={() => selectVisible('routeModels', true)}>{t('selectAll')}</button>
              <button type="button" onClick={() => selectVisible('routeModels', false)}>{t('clear')}</button>
              <span>{routeModels.filter((model) => draft.routeModels.includes(model) || groupGranted.has(model)).length} / {routeModels.length}</span>
            </div>
            <div className="key-option-grid">
              {modelOptions.filter((model) => model.route).map((model) => {
                const granted = groupGranted.has(model.value)
                const checked = draft.routeModels.includes(model.value) || granted
                return (
                  <label className={`${checked ? 'selected' : ''} ${granted ? 'group-granted' : ''}`} key={model.value}>
                    <input type="checkbox" checked={checked} disabled={granted} onChange={() => toggleListItem('routeModels', model.value)} />
                    <span>{model.label}<small>{granted ? grantHint(model.value) : model.detail}</small></span>
                  </label>
                )
              })}
            </div>
          </fieldset>
          <fieldset className="key-policy-field" hidden={accessTab !== 'keyModels'}>
            <legend className="sr-only">{t('keyModels')}</legend>
            <div className="key-selection-actions">
              <button type="button" onClick={() => selectVisible('providerModels', true)}>{t('selectAll')}</button>
              <button type="button" onClick={() => selectVisible('providerModels', false)}>{t('clear')}</button>
              <span>{providerModels.filter((model) => draft.providerModels.includes(model) || groupGranted.has(model)).length} / {providerModels.length}</span>
            </div>
            <div className="key-option-grid">
              {modelOptions.filter((model) => !model.route).map((model) => {
                const granted = groupGranted.has(model.value)
                const checked = draft.providerModels.includes(model.value) || granted
                return (
                  <label className={`${checked ? 'selected' : ''} ${granted ? 'group-granted' : ''}`} key={model.value}>
                    <input type="checkbox" checked={checked} disabled={granted} onChange={() => toggleListItem('providerModels', model.value)} />
                    <span>{model.label}{granted && <small>{grantHint(model.value)}</small>}</span>
                  </label>
                )
              })}
            </div>
          </fieldset>
          <fieldset className="key-policy-field" hidden={accessTab !== 'keyGroups'}>
            <legend className="sr-only">{t('keyGroups')}</legend>
            {channelGroups.length ? (
              <div className="key-option-grid">
                {channelGroups.map((group) => (
                  <label className={draft.allowedGroups.includes(group.id) ? 'selected' : ''} key={group.id}>
                    <input type="checkbox" checked={draft.allowedGroups.includes(group.id)} onChange={() => toggleListItem('allowedGroups', group.id)} />
                    <span>{groupLabel(group.id, group.name)}</span>
                  </label>
                ))}
              </div>
            ) : <p className="key-empty-options">{t('keyNoGroups')}</p>}
          </fieldset>
          <fieldset className="key-policy-field" hidden={accessTab !== 'keyExcluded'}>
            <legend className="sr-only">{t('keyExcluded')}</legend>
            <div className="key-option-grid">
              {providers.map((provider) => (
                <label className={draft.excludedProviders.includes(provider.id) ? 'selected' : ''} key={provider.id}>
                  <input type="checkbox" checked={draft.excludedProviders.includes(provider.id)} onChange={() => toggleExcludedProvider(provider.id)} />
                  <span>{provider.name}</span>
                </label>
              ))}
              {missingExcluded.map((id) => (
                <label className="selected" key={`missing-${id}`}>
                  <input type="checkbox" checked onChange={() => toggleExcludedProvider(id)} />
                  <span>{t('excludedProviderMissing', { id })}</span>
                </label>
              ))}
            </div>
          </fieldset>
        </section>
        <section className="key-policy-section key-switch-section">
          <h3>{t('keySettings')}</h3>
          <div className="key-switches">
            <div className="key-enabled-row"><span>{t('keyEnabled')}</span><Toggle label={t('keyEnabled')} checked={draft.enabled} onChange={() => update('enabled', !draft.enabled)} /></div>
            <div className="key-enabled-row"><span>{t('keyMcpEnabled')}</span><Toggle label={t('keyMcpEnabled')} checked={draft.mcpEnabled} onChange={() => setDraft((current) => ({ ...current, mcpEnabled: !current.mcpEnabled, mcpWrite: current.mcpEnabled ? false : current.mcpWrite }))} /></div>
            {draft.mcpEnabled && (
              <div className="key-enabled-row"><span>{t('keyMcpWrite')}</span><Toggle label={t('keyMcpWrite')} checked={draft.mcpWrite} onChange={() => update('mcpWrite', !draft.mcpWrite)} /></div>
            )}
          </div>
          {draft.mcpEnabled && <p className="setting-note">{t(draft.mcpWrite ? 'keyMcpWriteNote' : 'keyMcpReadNote')}</p>}
        </section>
      </fieldset>
      {error && <p className="key-policy-error" role="alert">{error}</p>}
      <DialogActions onClose={onClose} label={initial ? t('saveChanges') : t('generateKey')} disabled={busy} />
    </form>
  </Modal>
}
