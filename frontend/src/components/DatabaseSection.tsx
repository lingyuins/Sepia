import { useEffect, useState } from 'react'
import { Check, Copy, Database, LoaderCircle, RefreshCw, TriangleAlert } from 'lucide-react'
import { api } from '../api'
import { useTranslation, useWorkspace } from '../workspace'
import {
  databaseKindLabels,
  databaseKinds,
  databasePreparePath,
  databaseStatusPath,
  databaseSwitchPath,
  databaseSwitchRequest,
  databaseTargetRequest,
  databaseTestPath,
  parseDatabasePreflight,
  parseDatabasePrepare,
  parseDatabaseStatus,
  parseSwitchAccepted,
  rememberTransition,
  selectableModes,
  transitionEventName,
  transitionPhaseLabels,
  validateDatabaseTarget,
  type DatabaseKind,
  type DatabaseMode,
  type DatabasePrepare,
  type DatabasePreflight,
  type DatabaseStatus,
  type DraftIssue,
} from '../db-settings'
import { Dropdown } from './Dropdown'
import { Field, Modal } from './UI'

const kindPlaceholders: Record<Exclude<DatabaseKind, 'sqlite'>, string> = {
  postgres: 'postgres://user:pass@host:5432/sepia',
  mysql: 'mysql://user:pass@host:3306/sepia',
}

function errorText(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause)
}

export function DatabaseSection() {
  const t = useTranslation()
  const { notify } = useWorkspace()
  const [status, setStatus] = useState<DatabaseStatus | null>(null)
  const [loading, setLoading] = useState(true)
  const [statusError, setStatusError] = useState('')
  const [kind, setKind] = useState<DatabaseKind>('postgres')
  const [mode, setMode] = useState<DatabaseMode>('connect')
  // The connection value lives only in this component: no workspace draft, no
  // storage. It is cleared as soon as it has been sent for preflight.
  const [value, setValue] = useState('')
  const [issue, setIssue] = useState<DraftIssue | null>(null)
  const [busy, setBusy] = useState<'test' | 'prepare' | 'confirm' | null>(null)
  const [preflight, setPreflight] = useState<DatabasePreflight | null>(null)
  const [actionError, setActionError] = useState('')
  const [confirmation, setConfirmation] = useState<{ prepared: DatabasePrepare; preflight: DatabasePreflight | null } | null>(null)
  const [modalError, setModalError] = useState('')
  const [bootstrapSaved, setBootstrapSaved] = useState(false)
  const [tokenCopied, setTokenCopied] = useState(false)

  const loadStatus = async () => {
    setLoading(true)
    setStatusError('')
    try {
      const parsed = parseDatabaseStatus(await api<unknown>(databaseStatusPath(), { cache: 'no-store' }))
      if (!parsed) {
        setStatusError(t('databaseLoadFailed'))
        return
      }
      setStatus(parsed)
    } catch (cause) {
      setStatusError(errorText(cause))
    } finally {
      setLoading(false)
    }
  }

  useEffect(() => {
    void loadStatus()
  }, [])

  // Unmounting is a credential boundary: the draft and any one-time token are
  // component state only, and must not survive into the next mount.
  useEffect(
    () => () => {
      setValue('')
      setConfirmation(null)
      setBootstrapSaved(false)
      setTokenCopied(false)
    },
    [],
  )

  const sourceKey = status
    ? status.source === 'configured' || (!status.source && status.configured)
      ? 'databaseSourceConfigured'
      : status.source === 'environment' || (!status.source && status.environmentOverridden)
        ? 'databaseSourceEnvironment'
        : 'databaseSourceDefault'
    : 'databaseSourceDefault'
  const locked = !status || !status.writable || status.transitionActive
  const modes = status ? selectableModes(status.kind, kind) : (['connect'] as DatabaseMode[])

  const changeKind = (next: DatabaseKind) => {
    setKind(next)
    setValue('')
    setMode('connect')
    setPreflight(null)
    setIssue(null)
    setActionError('')
    setTokenCopied(false)
  }

  const changeMode = (next: DatabaseMode) => {
    setMode(next)
    setPreflight(null)
    setIssue(null)
  }

  const targetDraft = () => (status ? validateDatabaseTarget(status, { kind, mode, value }) : null)

  const testTarget = async () => {
    if (!status) return
    const checked = targetDraft()
    if (!checked || !checked.ok) {
      if (checked) setIssue(checked.issue)
      return
    }
    setIssue(null)
    setActionError('')
    setBusy('test')
    try {
      const raw = await api<unknown>(databaseTestPath(), {
        method: 'POST',
        body: JSON.stringify(databaseTargetRequest(kind, checked.url, checked.mode)),
      })
      const parsed = parseDatabasePreflight(raw)
      if (!parsed) {
        setActionError(t('databasePrepareInvalid'))
        return
      }
      setPreflight(parsed)
    } catch (cause) {
      setPreflight(null)
      setActionError(errorText(cause))
    } finally {
      setBusy(null)
    }
  }

  const reviewSwitch = async () => {
    if (!status) return
    const checked = targetDraft()
    if (!checked || !checked.ok) {
      if (checked) setIssue(checked.issue)
      return
    }
    setIssue(null)
    setActionError('')
    const previousPreflight = preflight
    setBusy('prepare')
    try {
      const raw = await api<unknown>(databasePreparePath(), {
        method: 'POST',
        body: JSON.stringify(databaseTargetRequest(kind, checked.url, checked.mode)),
      })
      const prepared = parseDatabasePrepare(raw)
      if (!prepared) {
        setActionError(t('databasePrepareInvalid'))
        return
      }
      const effectivePreflight = parseDatabasePreflight(raw) ?? previousPreflight
      if ((prepared.ready ?? effectivePreflight?.ready) === false) {
        const blockers = prepared.blockers.length ? prepared.blockers : (effectivePreflight?.blockers ?? [])
        setActionError(blockers.join(' · ') || t('databasePrepareInvalid'))
        return
      }
      // Sent once; the gateway never echoes it and the form starts blank.
      setValue('')
      setPreflight(effectivePreflight)
      setConfirmation({ prepared, preflight: effectivePreflight })
      setBootstrapSaved(false)
      setTokenCopied(false)
      setModalError('')
    } catch (cause) {
      setActionError(errorText(cause))
    } finally {
      setBusy(null)
    }
  }

  const closeConfirmation = () => {
    if (busy === 'confirm') return
    setConfirmation(null)
    setModalError('')
    setBootstrapSaved(false)
    setTokenCopied(false)
  }

  const copyToken = async (token: string) => {
    try {
      await navigator.clipboard.writeText(token)
      setTokenCopied(true)
      notify(t('copied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const confirmSwitch = async () => {
    if (!confirmation) return
    const { prepared } = confirmation
    if (prepared.bootstrapToken && !bootstrapSaved) return
    setBusy('confirm')
    setModalError('')
    try {
      const raw = await api<unknown>(databaseSwitchPath(), {
        method: 'POST',
        body: JSON.stringify(databaseSwitchRequest(prepared.transitionId, Boolean(prepared.bootstrapToken) && bootstrapSaved)),
      })
      const accepted = parseSwitchAccepted(raw, prepared.transitionId)
      rememberTransition(sessionStorage, accepted.transitionId)
      window.dispatchEvent(new Event(transitionEventName))
      setConfirmation(null)
      setModalError('')
      setBootstrapSaved(false)
      setTokenCopied(false)
      setPreflight(null)
      notify(t('databaseSwitchStarted'))
    } catch (cause) {
      setModalError(errorText(cause))
    } finally {
      setBusy(null)
    }
  }

  const confirmMode = confirmation?.prepared.mode ?? mode
  const confirmToken = confirmation?.prepared.bootstrapToken ?? null

  return (
    <>
      <section className="settings-card glass-panel">
        <div className="settings-card-title">
          <div>
            <h3>{t('databaseCurrent')}</h3>
            <p>{t('databaseDescription')}</p>
          </div>
          <Database size={18} />
        </div>
        {statusError && !status ? (
          <div className="database-status-error" role="alert">
            <TriangleAlert size={16} />
            <span>{statusError}</span>
            <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading}>
              {t('retry')}
            </button>
          </div>
        ) : (
          <div className="database-facts">
            <div className="database-fact">
              <span>{t('databaseBackend')}</span>
              <strong>{status ? t(databaseKindLabels[status.kind]) : t('loading')}</strong>
            </div>
            <div className="database-fact">
              <span>{t('databaseSource')}</span>
              <strong>{t(sourceKey)}</strong>
            </div>
            <div className="database-fact">
              <span>{t('databaseWritableLabel')}</span>
              <strong>{status ? (status.writable ? t('databaseWritableYes') : t('databaseWritableNo')) : t('loading')}</strong>
            </div>
            <div className="database-fact">
              <span>{t('databaseTransitionLabel')}</span>
              <strong>
                {status?.transition
                  ? t(transitionPhaseLabels[status.transition.phase])
                  : status?.transitionActive
                    ? t('databaseTransitionRunning')
                    : t('databaseTransitionIdle')}
              </strong>
            </div>
          </div>
        )}
        {status?.environmentOverridden && <p className="setting-note">{t('databaseEnvironmentShadowed')}</p>}
        {statusError && status && <p className="setting-note database-error" role="alert">{statusError}</p>}
        {status && (
          <div className="database-status-foot">
            {/* The gateway never returns the stored URL; only its origin is shown. */}
            <p className="setting-note">{t('databaseWriteOnly')}</p>
            <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading}>
              {loading ? <LoaderCircle className="spin" size={14} /> : <RefreshCw size={14} />}
              {t('refresh')}
            </button>
          </div>
        )}
        {status && !status.writable && <p className="setting-note database-warning" role="alert">{t('databaseReadOnly')}</p>}
        {status?.transitionActive && <p className="setting-note database-warning" role="alert">{t('databaseTransitionBusy')}</p>}
      </section>

      <section className="settings-card glass-panel">
        <h3>{t('databaseTargetTitle')}</h3>
        <fieldset className="settings-readonly-group database-target" disabled={locked || busy !== null}>
          <div className="settings-fields">
            <Dropdown
              label={t('databaseBackend')}
              value={kind}
              options={databaseKinds.map((item) => ({ value: item, label: t(databaseKindLabels[item]) }))}
              onChange={(next) => changeKind(next as DatabaseKind)}
            />
            <div
              className="database-url"
              onKeyDown={(event) => {
                if (event.key === 'Enter') {
                  event.preventDefault()
                  void testTarget()
                }
              }}
            >
              <Field
                label={kind === 'sqlite' ? t('databaseSqliteFilename') : t('databaseConnectionUrl')}
                value={value}
                placeholder={kind === 'sqlite' ? 'sepia.db' : kindPlaceholders[kind]}
                autoComplete="off"
                hint={kind === 'sqlite' ? t('databaseSqliteHint') : t('databaseUrlHint')}
                onChange={(next) => {
                  setValue(next)
                  setPreflight(null)
                  setIssue(null)
                }}
              />
            </div>
          </div>

          <div className="database-mode">
            <span>{t('databaseMode')}</span>
            <div className="segmented" role="group" aria-label={t('databaseMode')}>
              {(['connect', 'migrate'] as const).map((item) => {
                const selectable = modes.includes(item)
                return (
                  <button
                    type="button"
                    key={item}
                    className={mode === item ? 'active' : ''}
                    aria-pressed={mode === item}
                    disabled={!selectable}
                    title={selectable ? undefined : t('databaseMigrationUnavailable')}
                    onClick={() => changeMode(item)}
                  >
                    {item === 'connect' ? t('databaseModeConnect') : t('databaseModeMigrate')}
                  </button>
                )
              })}
            </div>
          </div>
          {kind === 'sqlite' && <p className="setting-note">{t('databaseSqliteHint')}</p>}
          <p className="setting-note">{mode === 'migrate' ? t('databaseModeMigrateHint') : t('databaseModeConnectHint')}</p>
          <p className="setting-note">{t('databaseMigrationScope')}</p>

          {issue && <p className="setting-note database-error" role="alert">{t(issue)}</p>}
          {actionError && <p className="setting-note database-error" role="alert">{actionError}</p>}

          <div className="database-actions">
            <button type="button" className="button secondary" onClick={() => void testTarget()} disabled={busy !== null}>
              {busy === 'test' ? <LoaderCircle className="spin" size={14} /> : <RefreshCw size={14} />}
              {t('databaseTestConnection')}
            </button>
            <button type="button" className="button primary" onClick={() => void reviewSwitch()} disabled={busy !== null}>
              {busy === 'prepare' ? <LoaderCircle className="spin" size={14} /> : null}
              {t('databaseReviewSwitch')}
            </button>
          </div>
        </fieldset>

        {preflight && (
          <div className="database-preflight">
            <div className="database-preflight-head">
              <strong>{t('databasePreflightTitle')}</strong>
              {preflight.ready === false ? (
                <span className="status-text tone-danger">
                  <TriangleAlert size={13} />
                  {t('databasePreflightBlocked')}
                </span>
              ) : (
                <span className="status-text tone-positive">
                  <Check size={13} />
                  {t('databasePreflightPassed')}
                </span>
              )}
            </div>
            <div className="database-facts">
              <div className="database-fact">
                <span>{t('databaseConfirmTarget')}</span>
                <code className="mono">{preflight.targetId}</code>
              </div>
              <div className="database-fact">
                <span>{t('databaseBackend')}</span>
                <strong>{t(databaseKindLabels[preflight.kind])}</strong>
              </div>
              <div className="database-fact">
                <span>{t('databasePreflightState')}</span>
                <strong>
                  {preflight.empty
                    ? t('databasePreflightEmpty')
                    : preflight.initialized
                      ? t('databasePreflightInitialized')
                      : t('databasePreflightUnknownState')}
                </strong>
              </div>
              <div className="database-fact">
                <span>{t('databasePreflightBootstrapLabel')}</span>
                <strong>{preflight.needsBootstrap ? t('databaseWritableYes') : t('databaseWritableNo')}</strong>
              </div>
            </div>
            {preflight.blockers.length > 0 && (
              <ul className="database-blockers">
                {preflight.blockers.map((blocker) => <li key={blocker}>{blocker}</li>)}
              </ul>
            )}
            <p className="setting-note">{t('databasePreflightNoWrites')}</p>
          </div>
        )}
      </section>

      <Modal
        open={confirmation !== null}
        onClose={closeConfirmation}
        title={confirmToken ? t('databaseBootstrapTitle') : t('databaseConfirmTitle')}
      >
        {confirmation && (
          <div className="database-confirmation">
            <div className="database-facts">
              <div className="database-fact">
                <span>{t('databaseConfirmTarget')}</span>
                <code className="mono">{confirmation.prepared.target}</code>
              </div>
              <div className="database-fact">
                <span>{t('databaseMode')}</span>
                <strong>{confirmMode === 'migrate' ? t('databaseModeMigrate') : t('databaseModeConnect')}</strong>
              </div>
              <div className="database-fact">
                <span>{t('databasePreflightState')}</span>
                <strong>
                  {confirmation.preflight?.empty
                    ? t('databasePreflightEmpty')
                    : confirmation.preflight?.initialized
                      ? t('databasePreflightInitialized')
                      : t('databasePreflightUnknownState')}
                </strong>
              </div>
            </div>
            <p className={`database-warning ${confirmMode === 'migrate' ? 'database-warning-migrate' : ''}`} role="alert">
              {confirmMode === 'migrate' ? t('databaseConfirmMigrateWarning') : t('databaseConfirmConnectWarning')}
            </p>
            <p className="setting-note">{t('databaseConfirmStay')}</p>
            <p className="setting-note">{t('databaseConfirmRestart')}</p>

            {confirmToken && (
              <div className="database-bootstrap">
                <h4>{t('databaseBootstrapTitle')}</h4>
                <div className="database-token">
                  <code className="mono">{confirmToken}</code>
                  <button type="button" className="button secondary" onClick={() => void copyToken(confirmToken)}>
                    {tokenCopied ? <Check size={14} /> : <Copy size={14} />}
                    {tokenCopied ? t('copied') : t('databaseBootstrapCopy')}
                  </button>
                </div>
                <p className="setting-note">{t('databaseBootstrapOnce')}</p>
                <label className="database-ack">
                  <input
                    type="checkbox"
                    checked={bootstrapSaved}
                    onChange={(event) => setBootstrapSaved(event.target.checked)}
                  />
                  <span>{t('databaseBootstrapSavedLabel')}</span>
                </label>
                <p className="setting-note">{t('databaseBootstrapDiscardHint')}</p>
              </div>
            )}

            {modalError && <p className="setting-note database-error" role="alert">{modalError}</p>}

            <div className="dialog-actions">
              <button type="button" className="button secondary" onClick={closeConfirmation} disabled={busy === 'confirm'}>
                {t('cancel')}
              </button>
              <button
                type="button"
                className="button primary"
                onClick={() => void confirmSwitch()}
                disabled={busy === 'confirm' || (Boolean(confirmToken) && !bootstrapSaved)}
              >
                {busy === 'confirm' && <LoaderCircle className="spin" size={14} />}
                {confirmToken ? t('databaseBootstrapContinue') : t('databaseConfirmAction')}
              </button>
            </div>
          </div>
        )}
      </Modal>
    </>
  )
}
