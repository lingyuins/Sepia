import { useEffect, useState } from 'react'
import { ArrowDownToLine, Loader2 } from 'lucide-react'
import { api } from '../api'
import {
  canUseQuote,
  formatContext,
  formatReferencePrice,
  mapMetadata,
  priceFields,
  type ModelMeta,
  type PlazaChannel,
  type PlazaFamily,
  type PlazaModel,
  type SourceMetadata,
} from '../model-plaza'
import { useTranslation } from '../workspace'
import { Dropdown } from './Dropdown'
import type { PlazaQuoteChoice } from './PlazaPriceEditor'

function ReferenceDetails({ meta }: { meta: ModelMeta }) {
  const t = useTranslation()
  return (
    <>
      <div className="plaza-meta-heading">
        {meta.displayName && meta.displayName !== meta.sourceId && <strong>{meta.displayName}</strong>}
        <span className="plaza-meta-source mono">{meta.sourceId}</span>
        <span className="plaza-meta-unit">{t('plazaReferencePrice')} · USD {t('plazaPriceUnit')}</span>
      </div>
      <dl className="plaza-meta-prices tabular">
        {priceFields.map((field) => (
          <div key={field.key}>
            <dt>{t(field.label)}</dt>
            <dd>{formatReferencePrice(meta[field.reference])}</dd>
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

export function PlazaReference({
  family,
  variant,
  onChangeVariant,
  canEdit,
  onAdopt,
  onEdit,
}: {
  family: PlazaFamily
  variant: PlazaModel
  onChangeVariant: (model: string) => void
  onAdopt: (channel: PlazaChannel, quote: PlazaQuoteChoice) => void
  canEdit: boolean
  onEdit: (channel: PlazaChannel) => void
}) {
  const t = useTranslation()
  const [source, setSource] = useState<'merged' | 'models_dev' | 'openrouter' | 'litellm'>('models_dev')
  const [result, setResult] = useState<SourceResult>()
  const [retry, setRetry] = useState(0)
  const [targetProviderId, setTargetProviderId] = useState<number | null>(null)
  const channels = variant.channels
  const selectedChannel =
    channels.find((channel) => channel.providerId === targetProviderId) ?? channels[0] ?? null

  useEffect(() => {
    const controller = new AbortController()
    setResult(undefined)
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
  const tabs = {
    models_dev: customPrimary ? t('plazaPrimary') : 'models.dev',
    openrouter: 'OpenRouter',
    litellm: 'LiteLLM',
    merged: t('plazaMerged'),
  }

  function retryLoad() {
    setResult(undefined)
    setRetry((value) => value + 1)
  }

  const sourceKey: keyof SourceMetadata | 'merged' =
    source === 'models_dev' && customPrimary ? 'primary' : source
  const entry = source === 'merged' || !data
    ? undefined
    : data[sourceKey as keyof SourceMetadata]
  const shownMeta = source === 'merged' ? variant.metadata : mapMetadata(entry ?? null)
  const hasPrice = shownMeta && canUseQuote(shownMeta)
  const canAdopt = Boolean(selectedChannel && hasPrice && shownMeta?.outputPriceNanos !== null)

  function sourceState() {
    if (shownMeta) return <ReferenceDetails meta={shownMeta} />
    if (source === 'merged') {
      return <p className="plaza-meta-desc">{t('plazaNoReference')}</p>
    }
    if (current?.error) {
      return (
        <div className="plaza-source-state" role="alert">
          <span>{current.error}</span>
          <button type="button" className="button secondary" onClick={retryLoad}>
            {t('plazaRetry')}
          </button>
        </div>
      )
    }
    if (!current) {
      return (
        <div className="plaza-source-state" role="status">
          <Loader2 className="spin" size={15} />
          {t('plazaLoading')}
        </div>
      )
    }
    if (!data || !Object.keys(data).length) {
      return <p className="plaza-meta-desc">{t('plazaSyncSourcesHint')}</p>
    }
    return <p className="plaza-meta-desc">{t(entry === null ? 'plazaSourceMissing' : 'plazaSourceUnavailable')}</p>
  }

  return (
    <section className="plaza-meta glass-panel">
      <div className="plaza-meta-controls">
        {family.variants.length > 1 && (
          <Dropdown
            label={t('plazaReferenceVariant')}
            value={variant.model}
            options={family.variants.map((item) => ({ value: item.model, label: item.model }))}
            onChange={onChangeVariant}
          />
        )}
        {canEdit && channels.length > 1 && (
          <Dropdown
            label={t('plazaPriceTarget')}
            value={selectedChannel ? String(selectedChannel.providerId) : ''}
            options={channels.map((channel) => ({
              value: String(channel.providerId),
              label: channel.provider,
            }))}
            onChange={(value) => setTargetProviderId(Number(value))}
          />
        )}
      </div>
      {sourceState()}
      <div className="segmented plaza-source-tabs" role="group" aria-label={t('plazaDataSource')}>
        {(Object.keys(tabs) as (keyof typeof tabs)[]).map((id) => {
          const sourceEntry = id === 'merged'
            ? undefined
            : data?.[id === 'models_dev' && customPrimary ? 'primary' : id]
          const unavailable = sourceEntry === null
          return (
            <button
              type="button"
              key={id}
              className={source === id ? 'active' : ''}
              aria-pressed={source === id}
              title={unavailable ? t('plazaSourceMissing') : undefined}
              onClick={() => setSource(id)}
            >
              {tabs[id]}{unavailable ? ' · —' : ''}
            </button>
          )
        })}
      </div>
      {selectedChannel && canEdit && (
        <div className="plaza-reference-actions">
          <button
            type="button"
            className="button primary"
            disabled={!canAdopt || (source !== 'merged' && data !== undefined && entry === null)}
            title={hasPrice ? undefined : t('plazaQuoteMissingPrices')}
            onClick={() => shownMeta && onAdopt(selectedChannel, { label: tabs[source], meta: shownMeta })}
          >
            <ArrowDownToLine size={15} />
            {t('plazaAdoptSourcePrice')}
          </button>
          <button type="button" className="button secondary" onClick={() => onEdit(selectedChannel)}>
            {t('plazaEditPrice')}
          </button>
        </div>
      )}
      {canEdit && shownMeta && !hasPrice && (
        <p className="plaza-no-adopt-note">{t('plazaQuoteMissingPrices')}</p>
      )}
      {canEdit && shownMeta && hasPrice && shownMeta.outputPriceNanos === null && (
        <p className="plaza-no-adopt-note">{t('plazaMissingOutput')}</p>
      )}
      {canEdit && shownMeta && hasPrice && (shownMeta.inputPriceNanos === 0 || shownMeta.outputPriceNanos === 0) && (
        <p className="plaza-no-adopt-note">{t('plazaZeroQuoteSaveNote')}</p>
      )}
    </section>
  )
}
