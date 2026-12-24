import { useEffect, useState } from 'react'
import { LoaderCircle, Play, Plus, Save, Trash2 } from 'lucide-react'
import { api } from '../api'
import { useWorkspace, useTranslation } from '../workspace'
import { InfoTip, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import {
  formatAllowlist,
  parseAllowlist,
  parsePrivacyDryRun,
  parsePrivacyPolicy,
  privacyActions,
  privacyDryRunSegments,
  privacyKinds,
  privacyKindEnabled,
  privacyPolicyInput,
  togglePrivacyKind,
  type PrivacyDryRun,
  type PrivacyKind,
  type PrivacyPolicy,
  type PrivacyRule,
} from '../privacy'

const message = (cause: unknown) => (cause instanceof Error ? cause.message : String(cause))

/**
 * Settings → Privacy: the switch, policy and dry run of local privacy
 * protection. The switch persists on its own so it can always be turned
 * back off; the remaining fields are saved together.
 */
export function PrivacySection({ isAdmin }: { isAdmin: boolean }) {
  const { run, notify } = useWorkspace()
  const t = useTranslation()
  const [policy, setPolicy] = useState<PrivacyPolicy | null>(null)
  const [loadError, setLoadError] = useState('')
  const [busy, setBusy] = useState(false)
  const [sample, setSample] = useState('')
  const [preview, setPreview] = useState<PrivacyDryRun | null>(null)
  const [previewing, setPreviewing] = useState(false)

  const load = async () => {
    try {
      setPolicy(parsePrivacyPolicy(await api<Record<string, unknown>>('/api/v1/settings')))
      setLoadError('')
    } catch (cause) {
      setLoadError(message(cause))
    }
  }
  useEffect(() => {
    void load()
  }, [])

  const update = <K extends keyof PrivacyPolicy>(key: K, value: PrivacyPolicy[K]) =>
    setPolicy((current) => (current ? { ...current, [key]: value } : current))

  const persist = async (next: PrivacyPolicy) => {
    setBusy(true)
    try {
      await run(() =>
        api('/api/v1/settings', {
          method: 'POST',
          body: JSON.stringify(privacyPolicyInput(next)),
        }), ['settings'])
      setPolicy(next)
      setPreview(null)
      notify(t('settingsSaved'))
    } catch (cause) {
      notify(message(cause))
    } finally {
      setBusy(false)
    }
  }

  const toggleEnabled = () => {
    if (policy) void persist({ ...policy, enabled: !policy.enabled })
  }

  const dryRun = async () => {
    if (!policy) return
    setPreviewing(true)
    try {
      // The draft goes with the sample, so unsaved changes can be tried.
      setPreview(parsePrivacyDryRun(await api('/api/v1/privacy/dry-run', {
        method: 'POST',
        body: JSON.stringify({ text: sample, settings: privacyPolicyInput(policy) }),
      })))
    } catch (cause) {
      notify(message(cause))
    } finally {
      setPreviewing(false)
    }
  }

  const setRule = (index: number, patch: Partial<PrivacyRule>) =>
    update('customRules', (policy?.customRules ?? []).map((rule, at) => (at === index ? { ...rule, ...patch } : rule)))

  if (loadError) return <p className="setting-note">{loadError}</p>
  if (!policy) return <p className="setting-note"><LoaderCircle size={14} className="spin" />{t('loading')}</p>

  return (
    <section className="settings-card glass-panel privacy-section">
      <h3>{t('privacyTitle')}</h3>
      <fieldset className="settings-readonly-group" disabled={!isAdmin || busy}>
        <div className="setting-row">
          <div>
            <h4>{t('privacyEnable')}<InfoTip text={t('privacyEnableHint')} /></h4>
          </div>
          <div className="setting-control">
            <Toggle
              checked={policy.enabled}
              onChange={toggleEnabled}
              label={t('privacyEnable')}
              disabled={busy}
            />
          </div>
        </div>
        {policy.enabled && (
          <>
            <div className="setting-row">
              <div>
                <h4>{t('privacyAction')}<InfoTip text={t('privacyActionHint')} /></h4>
              </div>
              <div className="setting-control">
                <Dropdown
                  variant="compact"
                  className="filter-select"
                  label={t('privacyAction')}
                  value={policy.action}
                  options={privacyActions.map((action) => ({ value: action.value, label: t(action.labelKey) }))}
                  onChange={(value) => update('action', value as PrivacyPolicy['action'])}
                />
              </div>
            </div>
            <div className="setting-row">
              <div>
                <h4>{t('privacyRestore')}<InfoTip text={t('privacyRestoreHint')} /></h4>
              </div>
              <div className="setting-control">
                <Toggle
                  checked={policy.restore}
                  onChange={() => update('restore', !policy.restore)}
                  label={t('privacyRestore')}
                  disabled={busy}
                />
              </div>
            </div>
            <div className="privacy-kinds">
              {privacyKinds.map((kind) => (
                <label key={kind.id} className="privacy-kind">
                  <input
                    type="checkbox"
                    checked={privacyKindEnabled(policy, kind.id)}
                    onChange={() => update('kinds', togglePrivacyKind(policy, kind.id))}
                  />
                  {t(kind.labelKey)}
                </label>
              ))}
            </div>
            <label className="settings-field privacy-allowlist">
              <span>{t('privacyAllowlist')}<InfoTip text={t('privacyAllowlistHint')} /></span>
              <textarea
                className="field"
                rows={3}
                value={formatAllowlist(policy.allowlist)}
                placeholder={'example.com\n10.0.0.0/8'}
                onChange={(event) => update('allowlist', parseAllowlist(event.target.value))}
              />
            </label>
            <div className="privacy-rules">
              <span className="field-label">
                {t('privacyCustomRules')}
                <InfoTip text={t('privacyCustomRulesHint')} />
              </span>
              {policy.customRules.map((rule, index) => (
                <div className="privacy-rule-row" key={index}>
                  <Dropdown
                    variant="compact"
                    label={t('privacyRuleKind')}
                    value={rule.kind}
                    options={privacyKinds.map((kind) => ({ value: kind.id, label: t(kind.labelKey) }))}
                    onChange={(value) => setRule(index, { kind: value as PrivacyKind })}
                  />
                  <input
                    className="field"
                    value={rule.pattern}
                    placeholder={t('privacyRulePattern')}
                    onChange={(event) => setRule(index, { pattern: event.target.value })}
                  />
                  <button
                    type="button"
                    className="icon-button danger-icon"
                    title={t('privacyRemoveRule')}
                    onClick={() => update('customRules', policy.customRules.filter((_, at) => at !== index))}
                  >
                    <Trash2 size={15} />
                  </button>
                </div>
              ))}
              <button
                type="button"
                className="button secondary"
                onClick={() => update('customRules', [...policy.customRules, { kind: 'account', pattern: '' }])}
              >
                <Plus size={14} />
                {t('privacyAddRule')}
              </button>
            </div>
            <div className="privacy-actions">
              <button type="button" className="button primary" disabled={busy} onClick={() => void persist(policy)}>
                <Save size={15} />
                {t('privacySave')}
              </button>
            </div>
          </>
        )}
      </fieldset>
      {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
      {policy.enabled && (
        <div className="privacy-dry-run">
          <label className="settings-field">
            <span>{t('privacyDryRunLabel')}<InfoTip text={t('privacyDryRunHint')} /></span>
            <textarea
              className="field"
              rows={4}
              value={sample}
              placeholder={t('privacyDryRunPlaceholder')}
              onChange={(event) => {
                setSample(event.target.value)
                setPreview(null)
              }}
            />
          </label>
          <div className="privacy-actions">
            <button
              type="button"
              className="button secondary"
              disabled={previewing || !sample.trim()}
              onClick={() => void dryRun()}
            >
              {previewing ? <LoaderCircle size={15} className="spin" /> : <Play size={15} />}
              {t('privacyDryRun')}
            </button>
          </div>
          {preview && (
            <div className="privacy-dry-run-result">
              {preview.enabled ? (
                <>
                  <p className="setting-note">
                    {preview.findings.length
                      ? t('privacyDryRunFound', { count: preview.findings.length })
                      : t('privacyDryRunNone')}
                  </p>
                  {preview.findings.length > 0 && (
                    <p className="privacy-dry-run-output">
                      {privacyDryRunSegments(sample, preview.findings).map((segment, index) =>
                        segment.hit ? (
                          <mark key={index} className="privacy-dry-run-hit" title={t(privacyKinds.find((kind) => kind.id === segment.kind)?.labelKey ?? 'privacyKindEmail')}>
                            {segment.text}
                          </mark>
                        ) : (
                          <span key={index}>{segment.text}</span>
                        ),
                      )}
                    </p>
                  )}
                  <ul className="privacy-dry-run-list">
                    {preview.findings.map((finding, index) => (
                      <li key={index}>
                        {t(privacyKinds.find((kind) => kind.id === finding.kind)?.labelKey ?? 'privacyKindEmail')}
                        {preview.action === 'redact' && <> → <code>{finding.placeholder}</code></>}
                      </li>
                    ))}
                  </ul>
                </>
              ) : (
                <p className="setting-note">{t('privacyDryRunDisabled')}</p>
              )}
            </div>
          )}
        </div>
      )}
    </section>
  )
}
