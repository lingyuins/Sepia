import { useEffect, useMemo, useState } from 'react'
import { ChevronDown, ChevronRight, Copy, Download, ShieldCheck } from 'lucide-react'
import {
  downloadFile,
  useTranslation,
  useWorkspace,
  useLocale,
  type AttemptRecord,
  type RequestRecord,
} from '../workspace'
import { formatRequestDateTime } from '../analytics'
import { api, mapAttempt, type ApiAttempt } from '../api'
import { requestCacheHitRate, requestTotalTokens, realInputTokens } from '../request-tokens'
import { privacyFindingRows, privacyKinds } from '../privacy'
import { bodyPreview, BODY_PREVIEW_CHARS } from '../request-body'
import { isActiveStatus, statusMeta, type StatusTone } from '../status'
import type { TranslationKey } from '../i18n'
import { ProviderCell, StatusBadge, ThinkingBadge } from './UI'

type Bodies = { request_body: string; response_body: string | null }

export function formatTps(row: RequestRecord): string {
  if (row.firstByteMs === null || row.outputTokens <= 0) return '—'
  const generationMs = row.latencyMs - row.firstByteMs
  if (generationMs <= 0) return '—'
  return `${((row.outputTokens / generationMs) * 1000).toFixed(1)} tk/s`
}

export function cacheHitRate(row: RequestRecord): string {
  const rate = requestCacheHitRate(row)
  if (rate === null || rate <= 0) return '—'
  return `${(rate * 100).toFixed(1)}%`
}

// Attempt statuses are not request statuses: `retry` and `streaming` describe
// an upstream hop the status table does not know, so they get explicit labels
// instead of falling through to an "unknown success".
function attemptStatus(status: string): { tone: StatusTone; labelKey: TranslationKey } {
  if (status === 'retry') return { tone: 'warning', labelKey: 'attemptRetry' }
  if (status === 'streaming') return { tone: 'connection', labelKey: 'attemptStreaming' }
  const meta = statusMeta(status)
  return { tone: meta.tone, labelKey: meta.labelKey }
}

function AttemptsList({ request }: { request: RequestRecord }) {
  const t = useTranslation()
  const { providers } = useWorkspace()
  const terminal = !isActiveStatus(request.status)
  const [attempts, setAttempts] = useState<{ requestId: string; records: AttemptRecord[] } | null>(
    null,
  )
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(true)
  const [reload, setReload] = useState(0)

  // The list follows the request it was opened for: an in-flight row is read
  // again once its terminal status lands, so the last failed hop and the
  // successful retry are both present. The response is bound to its request
  // id, so a stale reply can never label another request's hops.
  useEffect(() => {
    const controller = new AbortController()
    let active = true
    setAttempts(null)
    setError('')
    setLoading(true)
    api<ApiAttempt[]>(`/api/v1/requests/${request.id}/attempts`, { signal: controller.signal })
      .then((records) => {
        if (active) setAttempts({ requestId: request.id, records: records.map(mapAttempt) })
      })
      .catch((cause) => {
        if (active && !controller.signal.aborted) {
          setError(cause instanceof Error ? cause.message : String(cause))
        }
      })
      .finally(() => {
        if (active) setLoading(false)
      })
    return () => {
      active = false
      controller.abort()
    }
  }, [request.id, terminal, reload])

  const records = attempts?.requestId === request.id ? attempts.records : []
  const providerName = (providerId: number | null) => {
    if (providerId === null) return t('attemptProviderUnknown')
    const provider = providers.find((item) => item.id === providerId)
    // Current catalog names win; a non-null id missing from the catalog keeps
    // its id visible (the catalog may hide channels, so it is not "deleted").
    return provider ? provider.name : `#${providerId}`
  }

  return (
    <section className="attempts-section">
      <div className="attempts-head">
        <span className="attempts-title">{t('attempts')}</span>
        {attempts?.requestId === request.id && records.length > 0 && (
          <span className="attempts-count tabular">{records.length}</span>
        )}
      </div>
      {error ? (
        <div className="attempts-state attempts-error">
          <p>
            {t('attemptsLoadFailed')}: {error}
          </p>
          <button
            type="button"
            className="button secondary"
            onClick={() => setReload((value) => value + 1)}
          >
            {t('retry')}
          </button>
        </div>
      ) : loading ? (
        <p className="attempts-state">{t('loading')}</p>
      ) : records.length === 0 ? (
        <p className="attempts-state">
          {t('attemptsEmpty')}
          {!terminal && ` ${t('attemptsPending')}`}
        </p>
      ) : (
        <ol className="attempt-list">
          {records.map((attempt, index) => {
            const outcome = attemptStatus(attempt.status)
            const [diagnostic, ...message] = attempt.error?.startsWith('upstream HTTP ')
              ? attempt.error.split('\n') : [attempt.error]
            return (
              <li className="attempt-row" key={attempt.id}>
                <div className="attempt-head">
                  <span className="attempt-seq tabular">#{index + 1}</span>
                  <ProviderCell name={providerName(attempt.providerId)} />
                  <code className="mono attempt-model" title={attempt.model}>
                    {attempt.model}
                  </code>
                  <span className={`status-text tone-${outcome.tone}`}>{t(outcome.labelKey)}</span>
                  <span className="attempt-duration tabular">{attempt.latencyMs} ms</span>
                </div>
                {diagnostic && (
                  <div className="attempt-error">
                    <p>{diagnostic}</p>
                    {message.length > 0 && (
                      <p className="attempt-error-message">
                        <strong>{t('attemptUpstreamMessage')}</strong>
                        {message.join('\n')}
                      </p>
                    )}
                  </div>
                )}
              </li>
            )
          })}
        </ol>
      )}
    </section>
  )
}

function BodyViewer({ request }: { request: RequestRecord }) {
  const t = useTranslation()
  const locale = useLocale()
  const { notify } = useWorkspace()
  const [bodies, setBodies] = useState<Bodies | null>(null)
  const [error, setError] = useState('')
  const [tab, setTab] = useState<'request' | 'response'>('request')
  const [reload, setReload] = useState(0)

  // The response body is only recorded when the request finishes: a dialog
  // opened on an in-flight row must re-fetch once the terminal status lands,
  // or the Response tab would keep showing "unavailable" for a recorded body.
  const terminal = !isActiveStatus(request.status)
  useEffect(() => {
    const controller = new AbortController()
    let active = true
    setBodies(null)
    setError('')
    setTab('request')
    api<Bodies>(`/api/v1/requests/${request.id}/bodies`, { signal: controller.signal })
      .then((value) => {
        if (active) setBodies(value)
      })
      .catch((cause) => {
        if (active && !controller.signal.aborted) {
          setError(cause instanceof Error ? cause.message : String(cause))
        }
      })
    return () => {
      active = false
      // Collapsing the section unmounts this viewer and aborts the read: a
      // large body must not keep downloading after its tab is gone.
      controller.abort()
    }
  }, [request.id, terminal, reload])

  const raw = tab === 'request' ? (bodies?.request_body ?? null) : (bodies?.response_body ?? null)
  // Each body is memoized by its raw text: switching tabs never re-parses it,
  // and a body above the preview bound is clipped instead of parsed.
  const requestPreview = useMemo(
    () => bodyPreview(bodies?.request_body ?? null),
    [bodies?.request_body],
  )
  const responsePreview = useMemo(
    () => bodyPreview(bodies?.response_body ?? null),
    [bodies?.response_body],
  )
  const preview = tab === 'request' ? requestPreview : responsePreview

  const copy = async () => {
    if (!raw) return
    try {
      await navigator.clipboard.writeText(raw)
      notify(t('copied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const download = () => {
    if (!raw) return
    downloadFile(`${request.id}-${tab}.txt`, raw, 'text/plain')
  }

  return (
    <div className="body-viewer">
      <div className="body-viewer-tabs" role="tablist" aria-label={t('bodiesSection')}>
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'request'}
          className={tab === 'request' ? 'active' : ''}
          onClick={() => setTab('request')}
        >
          {t('requestBody')}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'response'}
          className={tab === 'response' ? 'active' : ''}
          onClick={() => setTab('response')}
        >
          {t('responseBody')}
        </button>
        <div className="body-viewer-actions">
          <button
            type="button"
            className="icon-button"
            onClick={copy}
            disabled={!raw}
            aria-label={t('copyBody')}
            title={t('copyBody')}
          >
            <Copy size={14} />
          </button>
          <button
            type="button"
            className="icon-button"
            onClick={download}
            disabled={!raw}
            aria-label={t('downloadBody')}
            title={t('downloadBody')}
          >
            <Download size={14} />
          </button>
        </div>
      </div>
      {error ? (
        <div className="body-viewer-empty body-viewer-error">
          <p>
            {t('bodiesLoadFailed')}: {error}
          </p>
          <button
            type="button"
            className="button secondary"
            onClick={() => setReload((value) => value + 1)}
          >
            {t('retry')}
          </button>
        </div>
      ) : !bodies ? (
        <p className="body-viewer-empty">{t('loading')}</p>
      ) : !raw ? (
        <p className="body-viewer-empty">{t('bodiesUnavailable')}</p>
      ) : (
        <>
          {preview.truncated && (
            <p className="body-viewer-notice">
              {t('bodyPreviewNotice', { limit: BODY_PREVIEW_CHARS.toLocaleString(locale) })}
            </p>
          )}
          <pre className="body-viewer-content mono">{preview.text}</pre>
        </>
      )}
    </div>
  )
}

// Saved bodies stay collapsed until asked for: opening the details must not
// download, parse or render a multi-megabyte body. The caller keys this
// component by request id, so reusing the dialog for another request always
// starts collapsed; collapsing unmounts the viewer and aborts its read.
function SavedBodies({ request }: { request: RequestRecord }) {
  const t = useTranslation()
  const [open, setOpen] = useState(false)
  return (
    <section className="body-section">
      <button
        type="button"
        className="body-section-toggle"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
      >
        {open ? <ChevronDown size={15} /> : <ChevronRight size={15} />}
        <span>{t('bodiesSection')}</span>
        {!open && <span className="body-section-hint">{t('bodiesSectionHint')}</span>}
      </button>
      {open && <BodyViewer request={request} />}
    </section>
  )
}

export function RequestDetails({ request }: { request: RequestRecord }) {
  const t = useTranslation()
  const locale = useLocale()
  return (
    <div className="request-details-layout">
      <dl className="request-details">
        <div className="request-detail-wide">
          <dt>{t('requestId')}</dt>
          <dd className="mono">{request.id}</dd>
        </div>
        <div>
          <dt>{t('time')}</dt>
          <dd className="mono tabular">{formatRequestDateTime(request.createdAt, locale)}</dd>
        </div>
        <div>
          <dt>{t('model')}</dt>
          <dd className="mono">{request.model}</dd>
        </div>
        <div>
          <dt>{t('provider')}</dt>
          <dd>
            <ProviderCell name={request.provider} />
          </dd>
        </div>
        <div>
          <dt>{t('route')}</dt>
          <dd className="mono">{request.route}</dd>
        </div>
        <div>
          <dt>{t('apiKey')}</dt>
          <dd>{request.key}</dd>
        </div>
        {request.clientIp && (
          <div>
            <dt>{t('clientIp')}</dt>
            <dd className="mono">{request.clientIp}</dd>
          </div>
        )}
        {request.userAgent && (
          <div>
            <dt>{t('userAgent')}</dt>
            <dd className="mono">{request.userAgent}</dd>
          </div>
        )}
        <div>
          <dt>{t('thinkingLevelLabel')}</dt>
          <dd>{request.reasoningEffort ? <ThinkingBadge level={request.reasoningEffort} /> : '—'}</dd>
        </div>
        <div className="request-detail-wide">
          <dt>{t('tokensDetail')}</dt>
          <dd className="tabular">
            {t('inputOutput', {
              input: request.inputTokens.toLocaleString(locale),
              output: request.outputTokens.toLocaleString(locale),
            })}
          </dd>
        </div>
        <div>
          <dt>{t('totalTokens')}</dt>
          <dd className="tabular">{requestTotalTokens(request).toLocaleString(locale)}</dd>
        </div>
        <div>
          <dt>{t('cachedTokens')}</dt>
          <dd className="tabular">
            {request.cachedTokens.toLocaleString(locale)} · {cacheHitRate(request)}
          </dd>
        </div>
        {request.cacheWriteTokens > 0 && (
          <div>
            <dt>{t('cacheWriteTokens')}</dt>
            <dd className="tabular">{request.cacheWriteTokens.toLocaleString(locale)}</dd>
          </div>
        )}
        <div>
          <dt>{request.cachedTokens > 0 || request.cacheWriteTokens > 0 ? t('logRealInput') : t('inputTokens')}</dt>
          <dd className="tabular">{realInputTokens(request).toLocaleString(locale)}</dd>
        </div>
        <div>
          <dt>{t('reasoningTokens')}</dt>
          <dd className="tabular">{request.reasoningTokens.toLocaleString(locale)}</dd>
        </div>
        {request.privacy && (
          <div className="request-detail-wide">
            <dt>{t('privacyOutcome')}</dt>
            <dd>
              {t(request.privacy.decision === 'block' ? 'privacyDecisionBlock' : request.privacy.decision === 'warn' ? 'privacyDecisionWarn' : request.privacy.decision === 'redact' ? 'privacyDecisionRedact' : 'privacyDecisionAllow')}
              {privacyFindingRows(request.privacy.findings).map((row) => (
                <span key={row.kind}>
                  {' · '}
                  {t(privacyKinds.find((kind) => kind.id === row.kind)?.labelKey ?? 'privacyKindEmail')} × {row.count}
                </span>
              ))}
            </dd>
          </div>
        )}
        {request.firstByteMs !== null && (
          <div>
            <dt>{t('firstByte')}</dt>
            <dd className="tabular">{request.firstByteMs} ms</dd>
          </div>
        )}
        <div>
          <dt>{t('tps')}</dt>
          <dd className="tabular">{formatTps(request)}</dd>
        </div>
        <div>
          <dt>{t('latency')}</dt>
          <dd className="tabular">{request.latency}</dd>
        </div>
        <div>
          <dt>{t('estimatedCost')}</dt>
          <dd className="tabular">{request.cost}</dd>
        </div>
        <div>
          <dt>{t('status')}</dt>
          <dd>
            <StatusBadge status={request.status} />
          </dd>
        </div>
      </dl>
      <AttemptsList request={request} />
      <div className="request-details-bodies">
        {request.hasBody && <SavedBodies key={request.id} request={request} />}
        <div className="secure-note">
          <ShieldCheck size={15} />
          {request.hasBody ? t('bodiesRecorded') : t('metadataOnly')}
        </div>
      </div>
    </div>
  )
}
