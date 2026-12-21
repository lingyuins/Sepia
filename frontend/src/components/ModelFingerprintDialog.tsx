import { useEffect, useState } from 'react'
import { Fingerprint, History, Loader2 } from 'lucide-react'
import { api } from '../api'
import { formatRequestDateTime } from '../analytics'
import {
  fingerprintDecisionInfo,
  formatFingerprintProbability,
  type FingerprintResponse,
  type FingerprintRun,
} from '../model-fingerprint'
import { useLocale, useTranslation } from '../workspace'
import { InfoTip, Modal, StatusText } from './UI'

export type ModelFingerprintTarget = {
  providerId: number
  provider: string
  model: string
}

export function ModelFingerprintDialog({
  target,
  onClose,
}: {
  target: ModelFingerprintTarget | null
  onClose: () => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  const [result, setResult] = useState<FingerprintResponse | null>(null)
  const [error, setError] = useState('')
  const [runs, setRuns] = useState<FingerprintRun[] | null>(null)
  const [historyError, setHistoryError] = useState('')
  const [selectedId, setSelectedId] = useState<number | null>(null)

  useEffect(() => {
    if (!target) return
    const controller = new AbortController()
    const historyPath = `/api/v1/providers/${target.providerId}/fingerprint/history?${new URLSearchParams({ model: target.model })}`
    // A history read that starts later always wins, so the list shown after
    // a test is never replaced by the read that started before it.
    let historyRead = 0
    const loadHistory = () => {
      const read = ++historyRead
      api<{ runs: FingerprintRun[] }>(historyPath, { signal: controller.signal })
        .then((value) => {
          if (!controller.signal.aborted && read === historyRead) {
            setRuns(value.runs)
            setHistoryError('')
          }
        })
        .catch((cause) => {
          if (!controller.signal.aborted && read === historyRead) {
            setHistoryError(cause instanceof Error ? cause.message : String(cause))
          }
        })
    }
    setResult(null)
    setError('')
    setRuns(null)
    setHistoryError('')
    setSelectedId(null)
    loadHistory()
    api<FingerprintResponse>(`/api/v1/providers/${target.providerId}/fingerprint`, {
      method: 'POST',
      body: JSON.stringify({ model: target.model }),
      signal: controller.signal,
    })
      .then((value) => {
        if (!controller.signal.aborted) setResult(value)
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : String(cause))
      })
      // The gateway stores every attempted test, so the new one is listed too.
      .finally(() => {
        if (!controller.signal.aborted) loadHistory()
      })
    return () => controller.abort()
  }, [target])

  const selected = runs?.find((run) => run.id === selectedId) ?? null

  return (
    <Modal
      open={Boolean(target)}
      onClose={onClose}
      title={target ? t('plazaFingerprintTitle', { model: target.model }) : t('plazaFingerprint')}
      description={t('plazaFingerprintDescription')}
      descriptionTip
      size="plaza-fingerprint-dialog"
    >
      {target && (
        <div className="plaza-fingerprint">
          <div className="plaza-fingerprint-target">
            <Fingerprint size={18} aria-hidden="true" />
            <div>
              <span>{t('plazaFingerprintProvider')}</span>
              <strong>{target.provider}</strong>
              <code className="mono" title={target.model}>{target.model}</code>
            </div>
          </div>
          {selected ? (
            <>
              <div className="plaza-fingerprint-past">
                <span>
                  {t('plazaFingerprintViewingHistory', { time: formatRequestDateTime(selected.created_at, locale) })}
                </span>
                <button type="button" className="button secondary" onClick={() => setSelectedId(null)}>
                  {t('plazaFingerprintBackToLatest')}
                </button>
              </div>
              <FingerprintOutcome value={selected.response} />
            </>
          ) : error ? (
            <div className="plaza-fingerprint-error" role="alert">{error}</div>
          ) : !result ? (
            <div className="plaza-fingerprint-state" role="status">
              <Loader2 className="spin" size={16} />
              {t('plazaFingerprintLoading')}
            </div>
          ) : (
            <FingerprintOutcome value={result} />
          )}
          <section className="plaza-fingerprint-history" aria-label={t('plazaFingerprintHistory')}>
            <strong>
              <History size={15} aria-hidden="true" />
              {t('plazaFingerprintHistory')}
              {runs && <span className="tabular">{runs.length}</span>}
              <InfoTip text={t('plazaFingerprintHistoryHint')} />
            </strong>
            {historyError ? (
              <div className="plaza-fingerprint-history-note" role="alert">
                {t('plazaFingerprintHistoryLoadError')} {historyError}
              </div>
            ) : !runs ? (
              <div className="plaza-fingerprint-history-note" role="status">
                <Loader2 className="spin" size={14} />
                {t('plazaFingerprintHistoryLoading')}
              </div>
            ) : runs.length === 0 ? (
              <div className="plaza-fingerprint-history-note">{t('plazaFingerprintHistoryEmpty')}</div>
            ) : (
              <div className="plaza-fingerprint-history-list">
                {runs.map((run) => {
                  const decision = fingerprintDecisionInfo(run.decision)
                  return (
                    <button
                      key={run.id}
                      type="button"
                      className="plaza-fingerprint-history-row"
                      aria-pressed={run.id === selectedId}
                      onClick={() => setSelectedId(run.id)}
                    >
                      <span className="plaza-fingerprint-history-time">
                        {formatRequestDateTime(run.created_at, locale)}
                      </span>
                      <StatusText tone={decision.tone}>{t(decision.key)}</StatusText>
                      {run.decision === 'failed' ? (
                        <span className="plaza-fingerprint-history-error" title={run.error ?? undefined}>
                          {run.error}
                        </span>
                      ) : (
                        <span className="plaza-fingerprint-history-model" title={run.prediction}>
                          <strong className="mono">{run.prediction || t('plazaFingerprintNoPrediction')}</strong>
                          {run.prediction_name && <small>{run.prediction_name}</small>}
                        </span>
                      )}
                      <span className="tabular">{formatFingerprintProbability(run.probability)}</span>
                    </button>
                  )
                })}
              </div>
            )}
          </section>
        </div>
      )}
    </Modal>
  )
}

function FingerprintOutcome({ value }: { value: FingerprintResponse }) {
  const t = useTranslation()
  const analysis = value.analysis
  const decision = analysis ? fingerprintDecisionInfo(analysis.decision) : null
  const confidence = formatFingerprintProbability(analysis?.probability)

  return (
    <>
      {analysis && decision ? (
        <>
          <div className="plaza-fingerprint-summary">
            <div>
              <span>{t('plazaFingerprintPrediction')}</span>
              <strong className="mono">{analysis.prediction || t('plazaFingerprintNoPrediction')}</strong>
              {analysis.prediction_name && <small>{analysis.prediction_name}</small>}
            </div>
            <StatusText tone={decision.tone}>{t(decision.key)}</StatusText>
            {confidence && (
              <div>
                <span>{t('plazaFingerprintConfidence')}</span>
                <strong className="tabular">{confidence}</strong>
              </div>
            )}
          </div>
          {analysis.family_prediction_name && (
            <p className="plaza-fingerprint-family">
              {t('plazaFingerprintFamily')} <strong>{analysis.family_prediction_name}</strong>
              {analysis.family_prediction && <code className="mono">{analysis.family_prediction}</code>}
            </p>
          )}
          {analysis.results.length > 0 && (
            <ol className="plaza-fingerprint-ranking">
              {analysis.results.slice(0, 5).map((candidate, index) => {
                const probability = formatFingerprintProbability(candidate.probability)
                return (
                  <li key={candidate.model}>
                    <span className="plaza-fingerprint-rank tabular">{index + 1}</span>
                    <div>
                      <strong>{candidate.display_name || candidate.model}</strong>
                      <code className="mono">{candidate.model}</code>
                    </div>
                    {probability && <span className="tabular">{probability}</span>}
                  </li>
                )
              })}
            </ol>
          )}
        </>
      ) : (
        <div className="plaza-fingerprint-error" role="alert">
          {value.error || t('plazaFingerprintNoResult')}
        </div>
      )}
      <div className="plaza-fingerprint-samples">
        <strong>{t('plazaFingerprintSamples', { count: value.samples.length })}</strong>
        {value.samples.map((sample, index) => (
          <span key={index} className={sample.state === 'failed' ? 'failed' : sample.state === 'truncated' ? 'truncated' : ''}>
            {index + 1} · {sample.count}/{sample.expected_count}
            {sample.first_byte_ms != null && ` · ${sample.first_byte_ms} ms`}
            {sample.state === 'truncated' && ` · ${t('plazaFingerprintTruncated')}`}
            {sample.error && ` · ${sample.error}`}
          </span>
        ))}
      </div>
      <p className="plaza-fingerprint-note">
        {t('plazaFingerprintDisclaimer')}
        {value.built_at && <span>{t('plazaFingerprintReference')} · {value.built_at}</span>}
      </p>
    </>
  )
}
