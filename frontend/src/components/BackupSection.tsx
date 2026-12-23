import { useEffect, useState } from 'react'
import { Check, Download, LoaderCircle, RefreshCw, RotateCcw, ShieldCheck, Trash2, TriangleAlert, Upload } from 'lucide-react'
import { api } from '../api'
import { formatRequestDateTime } from '../analytics'
import {
  backupActionPath,
  backupConfigRequest,
  backupDownloadPath,
  backupPath,
  canDeleteBackup,
  formatBackupSize,
  parseBackupStatus,
  recoveryPhraseIssue,
  remoteDraft,
  remoteRequest,
  remoteStateKey,
  scheduleDraft,
  validateRemoteDraft,
  type BackupIssue,
  type BackupRecord,
  type BackupScheduleDraft,
  type BackupStatus,
  type RemoteDraft,
} from '../backup'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { Field, Modal, Toggle } from './UI'
import { BackupRestoreDialog } from './BackupRestoreDialog'

function errorText(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause)
}

export function BackupSection() {
  const t = useTranslation()
  const locale = useLocale()
  const { notify } = useWorkspace()
  const [status, setStatus] = useState<BackupStatus | null>(null)
  const [loading, setLoading] = useState(true)
  const [statusError, setStatusError] = useState('')
  const [draft, setDraft] = useState<BackupScheduleDraft>(() =>
    scheduleDraft({ enabled: false, daily_time: '02:00', include_bodies: true, keep_daily: 7, keep_weekly: 4, keep_monthly: 12, max_bytes: 10 * 1024 ** 3 }),
  )
  const [scheduleIssue, setScheduleIssue] = useState<BackupIssue | null>(null)
  const [recoveryPhrase, setRecoveryPhrase] = useState('')
  const [recoveryConfirm, setRecoveryConfirm] = useState('')
  const [recoveryIssue, setRecoveryIssue] = useState<BackupIssue | null>(null)
  const [remote, setRemote] = useState<RemoteDraft>({ endpoint: '', bucket: '', region: '', accessKey: '', secretKey: '', prefix: '' })
  const [remoteIssue, setRemoteIssue] = useState<BackupIssue | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [verifyPhrase, setVerifyPhrase] = useState('')
  const [results, setResults] = useState<Record<string, string>>({})
  const [pendingDelete, setPendingDelete] = useState<BackupRecord | null>(null)
  const [restoring, setRestoring] = useState<{ mode: 'import' | 'existing'; id?: string } | null>(null)

  // `keepDrafts` re-reads the list after an action without discarding edits the
  // operator typed into the schedule or destination forms.
  const loadStatus = async (keepDrafts = false) => {
    if (!keepDrafts) setLoading(true)
    try {
      const next = parseBackupStatus(await api<unknown>(backupPath(), { cache: 'no-store' }))
      setStatus(next)
      if (!keepDrafts) {
        setDraft(scheduleDraft(next.config))
        setRemote(remoteDraft(next.remote))
      }
      setStatusError('')
    } catch (cause) {
      setStatusError(errorText(cause))
    } finally {
      setLoading(false)
    }
  }

  useEffect(() => {
    void loadStatus()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const run = async (key: string, action: () => Promise<void>) => {
    setBusy(key)
    try {
      await action()
    } catch (cause) {
      notify(errorText(cause))
    } finally {
      setBusy(null)
    }
  }

  const saveRecovery = () =>
    run('recovery', async () => {
      const issue = recoveryPhraseIssue(recoveryPhrase, recoveryConfirm)
      setRecoveryIssue(issue)
      if (issue) return
      await api(`${backupPath()}/recovery`, { method: 'POST', body: JSON.stringify({ recovery_password: recoveryPhrase }) })
      setRecoveryPhrase('')
      setRecoveryConfirm('')
      notify(t('backupRecoverySaved'))
      await loadStatus(true)
    })

  const saveSchedule = () =>
    run('schedule', async () => {
      const outcome = backupConfigRequest(draft)
      if ('issue' in outcome) {
        setScheduleIssue(outcome.issue)
        return
      }
      setScheduleIssue(null)
      await api(backupPath(), { method: 'PUT', body: JSON.stringify(outcome.request) })
      notify(t('backupScheduleSaved'))
      await loadStatus(true)
    })

  const saveRemote = () =>
    run('remote', async () => {
      const issue = validateRemoteDraft(remote, status?.remote.configured ?? false)
      setRemoteIssue(issue)
      if (issue) return
      await api(`${backupPath()}/remote`, { method: 'PUT', body: JSON.stringify(remoteRequest(remote)) })
      setRemote({ ...remote, secretKey: '' })
      notify(t('backupRemoteSaved'))
      await loadStatus(true)
    })

  const removeRemote = () =>
    run('remote', async () => {
      await api(`${backupPath()}/remote`, { method: 'DELETE' })
      notify(t('backupRemoteRemoved'))
      await loadStatus(true)
    })

  const createNow = (includeBodies: boolean) =>
    run('create', async () => {
      const record = await api<BackupRecord>(backupPath(), { method: 'POST', body: JSON.stringify({ include_bodies: includeBodies }) })
      notify(record.remote === 'failed' ? t('backupCreatedRemoteFailed', { error: record.error }) : t('backupCreated'))
      await loadStatus(true)
    })

  const checkRecord = (record: BackupRecord, action: 'verify' | 'restore-check') =>
    run(`${action}:${record.id}`, async () => {
      if (!verifyPhrase.trim()) return
      await api(backupActionPath(record.id, action), { method: 'POST', body: JSON.stringify({ recovery_password: verifyPhrase }) })
      setResults((previous) => ({ ...previous, [record.id]: action === 'verify' ? t('backupVerified') : t('backupRestoreChecked') }))
      await loadStatus(true)
    })

  const deleteRecord = () =>
    run(`delete:${pendingDelete?.id ?? ''}`, async () => {
      if (!pendingDelete) return
      await api(`${backupPath()}/${encodeURIComponent(pendingDelete.id)}`, { method: 'DELETE' })
      setPendingDelete(null)
      notify(t('backupDeleted'))
      await loadStatus(true)
    })

  const locked = busy !== null
  return (
    <>
      <section className="settings-card glass-panel">
        <h3>{t('backupTitle')}</h3>
        <p className="setting-note">{t('backupDescription')}</p>
        {statusError && (
          <div className="database-status-error" role="alert">
            <TriangleAlert size={16} />
            <span>{statusError}</span>
            <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading}>
              {t('retry')}
            </button>
          </div>
        )}
        {status && (
          <>
            <div className="setting-row">
              <div>
                <h4>{t('backupRecoveryTitle')}</h4>
                <p>{status.configured ? t('backupRecoveryConfigured') : t('backupRecoveryNotConfigured')}</p>
              </div>
              {status.configured && <ShieldCheck size={18} className="backup-configured-icon" aria-hidden="true" />}
            </div>
            <fieldset className="settings-readonly-group backup-form" disabled={locked}>
              <div className="settings-fields">
                <Field
                  label={t('backupRecoveryPhrase')}
                  value={recoveryPhrase}
                  type="password"
                  autoComplete="new-password"
                  onChange={(next) => {
                    setRecoveryPhrase(next)
                    setRecoveryIssue(null)
                  }}
                />
                <Field
                  label={t('backupRecoveryConfirm')}
                  value={recoveryConfirm}
                  type="password"
                  autoComplete="new-password"
                  onChange={(next) => {
                    setRecoveryConfirm(next)
                    setRecoveryIssue(null)
                  }}
                />
              </div>
              {status.configured && <p className="setting-note">{t('backupRecoveryReplaceWarning')}</p>}
              {recoveryIssue && <p className="setting-note database-error" role="alert">{t(recoveryIssue)}</p>}
              <div className="database-actions">
                <button type="button" className="button primary" onClick={() => void saveRecovery()} disabled={locked || !recoveryPhrase}>
                  {busy === 'recovery' && <LoaderCircle className="spin" size={14} />}
                  {status.configured ? t('backupRecoveryReplace') : t('backupRecoverySet')}
                </button>
              </div>
            </fieldset>
          </>
        )}

        {status && (
          <fieldset className="settings-readonly-group backup-form" disabled={locked}>
            <div className="setting-row backup-row-title">
              <div>
                <h4>{t('backupScheduleTitle')}</h4>
                <p>{status.schedule.last_success_date ? t('backupScheduleLast', { date: status.schedule.last_success_date }) : t('backupScheduleNever')}</p>
                {status.schedule.last_error && <p className="database-error" role="alert">{t('backupScheduleFailed', { error: status.schedule.last_error })}</p>}
              </div>
              <Toggle
                label={t('backupScheduleEnabled')}
                checked={draft.enabled}
                disabled={!status.configured}
                onChange={() => setDraft({ ...draft, enabled: !draft.enabled })}
              />
            </div>
            {!status.configured && <p className="setting-note">{t('backupScheduleNeedsRecovery')}</p>}
            <div className="settings-fields">
              <Field
                label={t('backupScheduleTime')}
                value={draft.dailyTime}
                placeholder="02:00"
                hint={t('backupScheduleTimeHint')}
                autoComplete="off"
                onChange={(next) => setDraft({ ...draft, dailyTime: next })}
              />
              <Field
                label={t('backupCap')}
                value={draft.capGiB}
                hint={t('backupCapHint')}
                autoComplete="off"
                onChange={(next) => setDraft({ ...draft, capGiB: next })}
              />
              <Field label={t('backupKeepDaily')} value={draft.keepDaily} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepDaily: next })} />
              <Field label={t('backupKeepWeekly')} value={draft.keepWeekly} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepWeekly: next })} />
              <Field label={t('backupKeepMonthly')} value={draft.keepMonthly} autoComplete="off" onChange={(next) => setDraft({ ...draft, keepMonthly: next })} />
              <div className="setting-row backup-bodies-row">
                <span>{t('backupScheduleBodies')}</span>
                <Toggle label={t('backupScheduleBodies')} checked={draft.includeBodies} onChange={() => setDraft({ ...draft, includeBodies: !draft.includeBodies })} />
              </div>
            </div>
            <p className="setting-note">{t('backupScheduleBodiesHint')}</p>
            {scheduleIssue && <p className="setting-note database-error" role="alert">{t(scheduleIssue)}</p>}
            <div className="database-actions">
              <button type="button" className="button primary" onClick={() => void saveSchedule()} disabled={locked}>
                {busy === 'schedule' && <LoaderCircle className="spin" size={14} />}
                {t('backupScheduleSave')}
              </button>
            </div>
          </fieldset>
        )}

        {status && (
          <fieldset className="settings-readonly-group backup-form" disabled={locked}>
            <div className="setting-row backup-row-title">
              <div>
                <h4>{t('backupRemoteTitle')}</h4>
                <p>
                  {status.remote.configured
                    ? t('backupRemoteConfigured', { bucket: status.remote.bucket, endpoint: status.remote.endpoint })
                    : t('backupRemoteNotConfigured')}
                </p>
              </div>
              {status.remote.configured && (
                <button type="button" className="button secondary" onClick={() => void removeRemote()} disabled={locked}>
                  {t('backupRemoteRemove')}
                </button>
              )}
            </div>
            <div className="settings-fields">
              <Field label={t('backupRemoteEndpoint')} value={remote.endpoint} placeholder="https://s3.example.com" autoComplete="off" onChange={(next) => { setRemote({ ...remote, endpoint: next }); setRemoteIssue(null) }} />
              <Field label={t('backupRemoteBucket')} value={remote.bucket} placeholder="sepia-backups" autoComplete="off" onChange={(next) => { setRemote({ ...remote, bucket: next }); setRemoteIssue(null) }} />
              <Field label={t('backupRemoteRegion')} value={remote.region} placeholder="us-east-1" autoComplete="off" onChange={(next) => { setRemote({ ...remote, region: next }); setRemoteIssue(null) }} />
              <Field label={t('backupRemotePrefix')} value={remote.prefix} hint={t('backupRemotePrefixHint')} autoComplete="off" onChange={(next) => { setRemote({ ...remote, prefix: next }); setRemoteIssue(null) }} />
              <Field
                label={t('backupRemoteAccessKey')}
                value={remote.accessKey}
                autoComplete="off"
                hint={status.remote.configured ? t('backupRemoteAccessKeyKeep') : undefined}
                onChange={(next) => { setRemote({ ...remote, accessKey: next }); setRemoteIssue(null) }}
              />
              <Field
                label={t('backupRemoteSecretKey')}
                value={remote.secretKey}
                type="password"
                autoComplete="new-password"
                hint={status.remote.configured ? t('backupRemoteSecretKeep') : undefined}
                onChange={(next) => { setRemote({ ...remote, secretKey: next }); setRemoteIssue(null) }}
              />
            </div>
            {remoteIssue && <p className="setting-note database-error" role="alert">{t(remoteIssue)}</p>}
            <div className="database-actions">
              <button type="button" className="button primary" onClick={() => void saveRemote()} disabled={locked}>
                {busy === 'remote' && <LoaderCircle className="spin" size={14} />}
                {t('backupRemoteSave')}
              </button>
            </div>
          </fieldset>
        )}

        {status && (
          <>
            <div className="backup-list-head">
              <h4>{t('backupListTitle')}</h4>
              <div className="database-actions">
                <button type="button" className="button primary" onClick={() => void createNow(true)} disabled={locked || !status.configured}>
                  {busy === 'create' && <LoaderCircle className="spin" size={14} />}
                  {t('backupNow')}
                </button>
                <button type="button" className="button secondary" onClick={() => void createNow(false)} disabled={locked || !status.configured}>
                  {t('backupNowWithoutBodies')}
                </button>
                <button type="button" className="button secondary" onClick={() => setRestoring({ mode: 'import' })} disabled={locked}>
                  <Upload size={14} />
                  {t('backupImportButton')}
                </button>
                <button type="button" className="button secondary" onClick={() => void loadStatus()} disabled={loading || locked}>
                  {loading ? <LoaderCircle className="spin" size={14} /> : <RefreshCw size={14} />}
                  {t('refresh')}
                </button>
              </div>
            </div>
            <div className="backup-verify-row">
              <Field
                label={t('backupVerifyPhrase')}
                value={verifyPhrase}
                type="password"
                autoComplete="off"
                hint={t('backupVerifyPhraseHint')}
                onChange={setVerifyPhrase}
              />
            </div>
            {status.backups.length === 0 ? (
              <p className="setting-note">{t('backupEmpty')}</p>
            ) : (
              <div className="backup-table-wrap">
                <table className="management-table backup-table">
                  <thead>
                    <tr>
                      <th>{t('backupColTime')}</th>
                      <th>{t('backupColSize')}</th>
                      <th>{t('backupColBodies')}</th>
                      <th>{t('backupColRemote')}</th>
                      <th className="management-actions">{t('backupColActions')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {status.backups.map((record) => (
                      <tr key={record.id}>
                        <td>
                          <strong>{record.created_at ? formatRequestDateTime(record.created_at, locale) : record.id}</strong>
                          <span className="backup-id">{record.id}</span>
                        </td>
                        <td>{formatBackupSize(record.bytes, locale)}</td>
                        <td>{record.include_bodies ? t('backupBodiesIncluded') : t('backupBodiesExcluded')}</td>
                        <td>
                          <strong>{t(remoteStateKey(record))}</strong>
                          {record.error && <span className="database-error backup-id" title={record.error}>{record.error}</span>}
                          {results[record.id] && <span className="backup-result"><Check size={13} /> {results[record.id]}</span>}
                        </td>
                        <td className="management-actions">
                          <div className="row-actions">
                            <button type="button" className="icon-button" title={t('backupVerify')} disabled={locked || !verifyPhrase.trim()} onClick={() => void checkRecord(record, 'verify')}>
                              {busy === `verify:${record.id}` ? <LoaderCircle className="spin" size={15} /> : <ShieldCheck size={15} />}
                            </button>
                            <button type="button" className="icon-button" title={t('backupRestoreCheck')} disabled={locked || !verifyPhrase.trim()} onClick={() => void checkRecord(record, 'restore-check')}>
                              {busy === `restore-check:${record.id}` ? <LoaderCircle className="spin" size={15} /> : <Check size={15} />}
                            </button>
                            <a className="icon-button" title={t('backupDownload')} href={backupDownloadPath(record.id)} download={`${record.id}.sepia`} aria-label={t('backupDownload')}>
                              <Download size={15} />
                            </a>
                          <button type="button" className="icon-button" title={t('backupRestoreStart')} disabled={locked} onClick={() => setRestoring({ mode: 'existing', id: record.id })}>
                            <RotateCcw size={15} />
                          </button>
                            <button
                              type="button"
                              className="icon-button danger-icon"
                              title={canDeleteBackup(record, status.backups) ? t('backupDelete') : t('backupProtected')}
                              disabled={locked || !canDeleteBackup(record, status.backups)}
                              onClick={() => setPendingDelete(record)}
                            >
                              <Trash2 size={15} />
                            </button>
                          </div>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            <p className="setting-note">{t('backupRestoreNote')}</p>
          </>
        )}
      </section>

      {restoring && (
        <BackupRestoreDialog
          open
          mode={restoring.mode}
          backupId={restoring.id}
          onClose={() => {
            setRestoring(null)
            void loadStatus(true)
          }}
        />
      )}
      {pendingDelete && (
        <Modal open onClose={() => setPendingDelete(null)} title={t('backupDeleteTitle')} description={t('backupDeleteDescription', { id: pendingDelete.id })}>
          <div className="dialog-actions">
            <button type="button" className="button secondary" onClick={() => setPendingDelete(null)} disabled={locked}>
              {t('cancel')}
            </button>
            <button type="button" className="button danger-solid" onClick={() => void deleteRecord()} disabled={locked}>
              {busy === `delete:${pendingDelete.id}` && <LoaderCircle className="spin" size={14} />}
              {t('backupDeleteConfirm')}
            </button>
          </div>
        </Modal>
      )}
    </>
  )
}
