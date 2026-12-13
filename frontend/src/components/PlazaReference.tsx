import { useEffect, useState } from 'react'
import { api } from '../api'
import {
  formatContext,
  formatReferencePrice,
  mapMetadata,
  referenceVariant,
  type ModelMeta,
  type PlazaFamily,
  type PlazaModel,
  type SourceMetadata,
} from '../model-plaza'
import { useTranslation } from '../workspace'
import { Dropdown } from './Dropdown'

function ReferenceDetails({ meta }: { meta: ModelMeta }) {
  const t = useTranslation()
  const prices = [
    [t('plazaInputPrice'), meta.inputPriceNanos],
    [t('plazaOutputPrice'), meta.outputPriceNanos],
    [t('plazaCacheReadPrice'), meta.cacheReadPriceNanos],
    [t('plazaCacheWritePrice'), meta.cacheWritePriceNanos],
  ] as const
  return (
    <>
      <div className="plaza-meta-heading">
        {meta.displayName && meta.displayName !== meta.sourceId && <strong>{meta.displayName}</strong>}
        <span className="plaza-meta-source mono">{meta.sourceId}</span>
        <span className="plaza-meta-unit">{t('plazaReferencePrice')} · USD {t('plazaPriceUnit')}</span>
      </div>
      <dl className="plaza-meta-prices tabular">
        {prices.map(([label, price]) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd>{formatReferencePrice(price)}</dd>
          </div>
        ))}
      </dl>
      <div className="plaza-meta-facts tabular">
        {meta.contextLength > 0 && (
          <span>{t('plazaContext')} <strong>{formatContext(meta.contextLength)}</strong></span>
        )}
        {meta.inputModalities.length > 0 && (
          <span>{t('plazaInputModalities')} <strong>{meta.inputModalities.join(' · ')}</strong></span>
        )}
        {meta.outputModalities.length > 0 && (
          <span>{t('plazaOutputModalities')} <strong>{meta.outputModalities.join(' · ')}</strong></span>
        )}
        {meta.capabilities.length > 0 && <span>{meta.capabilities.join(' · ')}</span>}
      </div>
      {meta.description && <p className="plaza-meta-desc">{meta.description}</p>}
    </>
  )
}

type SourceResult = {
  variant: PlazaModel
  data?: SourceMetadata
  error?: string
}

export function PlazaReference({ family }: { family: PlazaFamily }) {
  const t = useTranslation()
  const [model, setModel] = useState('')
  const [source, setSource] = useState<'merged' | 'models_dev' | 'openrouter' | 'litellm'>('merged')
  const [result, setResult] = useState<SourceResult>()
  const [retry, setRetry] = useState(0)
  const variant = family.variants.find((item) => item.model === model)
    ?? referenceVariant(family.base, family.variants)

  useEffect(() => {
    const controller = new AbortController()
    const query = new URLSearchParams({ model: variant.model })
    api<SourceMetadata>(`/api/v1/models/metadata/sources?${query}`, { signal: controller.signal })
      .then((data) => {
        if (!controller.signal.aborted) setResult({ variant, data })
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setResult({ variant, error: String(cause) })
      })
    return () => controller.abort()
  }, [variant, retry])

  // Old requests and previous catalog revisions must never label another
  // variant's price as the one currently selected.
  const current = result?.variant === variant ? result : undefined
  const data = current?.data
  const customPrimary = data?.primary !== undefined
  const tabs = [
    ['merged', t('plazaMerged')],
    ['models_dev', customPrimary ? t('plazaPrimary') : 'models.dev'],
    ['openrouter', 'OpenRouter'],
    ['litellm', 'LiteLLM'],
  ] as const

  function retryLoad() {
    setResult(undefined)
    setRetry((value) => value + 1)
  }

  function details() {
    if (source === 'merged') {
      return variant.metadata
        ? <ReferenceDetails meta={variant.metadata} />
        : <p className="plaza-meta-desc">{t('plazaNoReference')}</p>
    }
    if (current?.error) {
      return (
        <div className="plaza-meta-heading" role="alert">
          <span>{current.error}</span>
          <button type="button" className="button secondary" onClick={retryLoad}>
            {t('plazaRetry')}
          </button>
        </div>
      )
    }
    if (!data) return <p className="plaza-meta-desc">{t('plazaLoading')}</p>
    const entry = data[source === 'models_dev' && customPrimary ? 'primary' : source]
    if (entry === undefined) {
      return <p className="plaza-meta-desc">{t(Object.keys(data).length ? 'plazaSourceUnavailable' : 'plazaSyncSourcesHint')}</p>
    }
    const meta = mapMetadata(entry)
    return meta
      ? <ReferenceDetails meta={meta} />
      : <p className="plaza-meta-desc">{t('plazaSourceMissing')}</p>
  }

  return (
    <section className="plaza-meta glass-panel">
      <div className="plaza-meta-controls">
        <div className="segmented plaza-source-tabs" role="group" aria-label={t('plazaDataSource')}>
          {tabs.map(([id, label]) => (
            <button
              type="button"
              key={id}
              className={source === id ? 'active' : ''}
              aria-pressed={source === id}
              onClick={() => setSource(id)}
            >
              {label}
            </button>
          ))}
        </div>
        {family.variants.length > 1 && (
          <Dropdown
            variant="compact"
            label={t('plazaReferenceVariant')}
            value={variant.model}
            options={family.variants.map((item) => ({ value: item.model, label: item.model }))}
            onChange={setModel}
          />
        )}
      </div>
      {details()}
    </section>
  )
}
