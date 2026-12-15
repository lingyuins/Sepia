import { useCallback, useEffect, useState } from 'react'
import { Check, ExternalLink, Github, RefreshCw, Server } from 'lucide-react'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { api } from '../api'
import {
  formatVersion,
  updateActionEnabled,
  updateButtonLabel,
  waitForRestart,
  type UpdateCheckResult,
} from '../self-update'
import { SectionHeading, StatusText } from '../components/UI'

// System information is its own destination (the reference console lists it
// under Control): the gateway build, the self-update flow and the workspace
// facts that used to live in Settings → About.
export function SystemView() {
  const { settings, version, session, providers, routes, plugins, clientKeys } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const isAdmin = session?.role === 'admin' && session.can_edit
  const [updateCheck, setUpdateCheck] = useState<UpdateCheckResult | null>(null)
  const [updatePhase, setUpdatePhase] = useState<'idle' | 'checking' | 'applying' | 'restarting'>('idle')
  const [updateError, setUpdateError] = useState('')

  const checkUpdate = useCallback(async () => {
    setUpdatePhase('checking')
    setUpdateError('')
    try {
      setUpdateCheck(await api<UpdateCheckResult>('/api/v1/update/check'))
    } catch (cause) {
      setUpdateError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setUpdatePhase('idle')
    }
  }, [])

  useEffect(() => {
    void checkUpdate()
  }, [checkUpdate])

  const applyUpdate = async () => {
    if (!updateCheck?.update_available || !updateCheck.platform_supported) return
    const previous = version
    setUpdatePhase('applying')
    setUpdateError('')
    try {
      await api('/api/v1/update', { method: 'POST' })
      setUpdatePhase('restarting')
      const restarted = await waitForRestart(previous, async () => (await api<{ version: string }>('/api/v1/version')).version)
      if (restarted) {
        window.location.reload()
        return
      }
      // A timeout is not a success: reloading a gateway that never came back
      // would leave the console on a dead page with no explanation.
      setUpdatePhase('idle')
      setUpdateError(t('updateRestartTimeout'))
    } catch (cause) {
      setUpdatePhase('idle')
      setUpdateError(cause instanceof Error ? cause.message : String(cause))
    }
  }

  return (
    <>
      <SectionHeading
        eyebrow={t('system')}
        title={t('system')}
        description={t('systemSubtitle')}
        action={
          <button type="button" className="button" onClick={() => void checkUpdate()}>
            <RefreshCw size={15} />
            {t('updates')}
          </button>
        }
      />

      <div className="system-grid">
        <section className="settings-card glass-panel">
          <div className="settings-card-title">
            <div>
              <h3>{t('systemUpdates')}</h3>
              <p>{t('updatesDescription')}</p>
            </div>
            <div className="system-update-actions">
              {updateCheck?.published_at && (
                <span className="system-published mono tabular">
                  {t('updatePublishedAt', {
                    date: new Date(updateCheck.published_at).toLocaleString(locale),
                  })}
                </span>
              )}
              <button
                type="button"
                className="button secondary"
                disabled={!isAdmin || !updateActionEnabled(updatePhase, updateCheck)}
                onClick={() => {
                  if (updateCheck?.update_available) void applyUpdate()
                  else void checkUpdate()
                }}
              >
                {updateButtonLabel(updatePhase, updateCheck, {
                  check: t('updates'),
                  checking: t('updateChecking'),
                  apply: t('updateNow'),
                  applying: t('updateApplying'),
                  restarting: t('updateRestarting'),
                })}
              </button>
            </div>
          </div>
          <dl className="system-facts">
            <div>
              <dt>{t('projectRepository')}</dt>
              <dd>
                <a
                  className="button text-button"
                  href="https://github.com/lingyuins/Sepia"
                  target="_blank"
                  rel="noreferrer"
                >
                  <Github size={14} />
                  {t('viewOnGithub')}
                  <ExternalLink size={13} />
                </a>
              </dd>
            </div>
            <div>
              <dt>{t('currentVersion')}</dt>
              <dd className="mono tabular">{formatVersion(version)}</dd>
            </div>
            <div>
              <dt>{t('latestVersion')}</dt>
              <dd className="mono tabular">
                {updateCheck ? formatVersion(updateCheck.latest_version) : '—'}
              </dd>
            </div>
            <div>
              <dt>{t('systemRole')}</dt>
              <dd>
                <StatusText tone="neutral">{session?.role ?? '—'}</StatusText>
              </dd>
            </div>
          </dl>
          {!isAdmin && <p className="setting-note">{t('updateAdminOnly')}</p>}
          {updateCheck && !updateCheck.update_available && (
            <p className="setting-note">{t('updateUpToDate')}</p>
          )}
          {updateCheck?.update_available && !updateCheck.platform_supported && (
            <p className="setting-note">{t('updatePlatformUnsupported')}</p>
          )}
          {updatePhase === 'restarting' && <p className="setting-note">{t('updateRestartingHint')}</p>}
          {updateError && (
            <p className="setting-note update-error" role="alert">
              {updateError}
            </p>
          )}
        </section>

        <section className="settings-card glass-panel">
          <div className="settings-card-title">
            <div>
              <h3>
                <Server size={15} />
                {t('systemGateway')}
              </h3>
              <p>{t('systemGatewaySubtitle')}</p>
            </div>
          </div>
          <dl className="system-facts">
            <div>
              <dt>{t('workspaceName')}</dt>
              <dd>{settings.workspace}</dd>
            </div>
            <div>
              <dt>{t('gatewayAddress')}</dt>
              <dd className="mono">
                {settings.protocol}://{settings.host}:{settings.port}
              </dd>
            </div>
            <div>
              <dt>{t('deployment')}</dt>
              <dd>{settings.deployment === 'cloud' ? t('cloud') : t('local')}</dd>
            </div>
            <div>
              <dt>{t('providers')}</dt>
              <dd className="tabular">{providers.length}</dd>
            </div>
            <div>
              <dt>{t('routing')}</dt>
              <dd className="tabular">{routes.length}</dd>
            </div>
            <div>
              <dt>{t('keys')}</dt>
              <dd className="tabular">{clientKeys.length}</dd>
            </div>
            <div>
              <dt>{t('plugins')}</dt>
              <dd className="tabular">{plugins.length}</dd>
            </div>
            <div>
              <dt>{t('bodyLogging')}</dt>
              <dd>
                <StatusText tone={settings.logBodies ? 'warning' : 'neutral'}>
                  {settings.logBodies ? t('enabled') : t('disabled')}
                </StatusText>
              </dd>
            </div>
          </dl>
          <div className="settings-inline-note">
            <Check size={14} />
            {t('systemSettingsMoved')}
          </div>
        </section>
      </div>

      {updateCheck?.update_available && (
        <section className="settings-card glass-panel">
          <h3>{t('releaseNotes')}</h3>
          {updateCheck.release_notes.trim() ? (
            <pre className="release-notes mono">{updateCheck.release_notes}</pre>
          ) : (
            <p className="setting-note">{t('noReleaseNotes')}</p>
          )}
          {updateCheck.release_url && (
            <a className="button text-button" href={updateCheck.release_url} target="_blank" rel="noreferrer">
              {t('viewRelease')}
              <ExternalLink size={13} />
            </a>
          )}
        </section>
      )}
    </>
  )
}
