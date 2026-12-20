import { useEffect, useState } from 'react'
import { Fingerprint, Loader2 } from 'lucide-react'
import { api } from '../api'
import {
  fingerprintDecisionInfo,
  formatFingerprintProbability,
  type FingerprintResponse,
} from '../model-fingerprint'
import { useTranslation } from '../workspace'
import { Modal, StatusText } from './UI'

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
  const [result, setResult] = useState<FingerprintResponse | null>(null)
  const [error, setError] = useState('')

  useEffect(() => {
    if (!target) return
    const controller = new AbortController()
    setResult(null)
    setError('')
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
    return () => controller.abort()
  }, [target])

  const analysis = result?.analysis
  const decision = analysis ? fingerprintDecisionInfo(analysis.decision) : null
  const confidence = formatFingerprintProbability(analysis?.probability)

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
          {error && <div className="plaza-fingerprint-error" role="alert">{error}</div>}
          {!error && !result && (
            <div className="plaza-fingerprint-state" role="status">
              <Loader2 className="spin" size={16} />
              {t('plazaFingerprintLoading')}
            </div>
          )}
          {result && (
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
                  {result.error || t('plazaFingerprintNoResult')}
                </div>
              )}
              <div className="plaza-fingerprint-samples">
                <strong>{t('plazaFingerprintSamples', { count: result.samples.length })}</strong>
                {result.samples.map((sample, index) => (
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
                {result.built_at && <span>{t('plazaFingerprintReference')} · {result.built_at}</span>}
              </p>
            </>
          )}
        </div>
      )}
    </Modal>
  )
}
