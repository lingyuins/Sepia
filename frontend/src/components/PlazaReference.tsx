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
  /** The raw model id the stored sources were read for. */
  model: string
  data?: SourceMetadata
  error?: string
}

export function PlazaReference({
  variant,
  metadataSyncedAt,
  canEdit,
  onAdopt,
  onEdit,
}: {
  variant: PlazaModel
  /**
   * The catalog's `fetched_at`. It changes only when the gateway stores a new
   * metadata sync — the one event that can change the stored sources.
   */
  metadataSyncedAt: string | null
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
  const model = variant.model

  // The stored sources depend on the raw model id alone. Every providers/routes
  // SSE push re-reads the catalog, which re-creates this `variant` object even
  // when nothing about the model changed (the provider monitor publishes
  // `providers` on every check cycle). Such a reload must not clear the open
  // detail's reference data or flash the loading state: only another model, a
  // newer metadata sync or an explicit retry re-reads.
  useEffect(() => {
    const controller = new AbortController()
    setResult(undefined)
    const query = new URLSearchParams({ model })
    api<SourceMetadata>(`/api/v1/models/metadata/sources?${query}`, { signal: controller.signal })
      .then((data) => {
        if (!controller.signal.aborted) setResult({ model, data })
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setResult({ model, error: String(cause) })
      })
    return () => controller.abort()
  }, [model, metadataSyncedAt, retry])

  // A result belongs to the raw model id it was read for: a read that is still
  // in flight or finished for another variant must never label its price as
  // the one currently selected.
  const current = result?.model === model ? result : undefined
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
            disabled={!hasPrice}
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
      {canEdit && shownMeta?.inputPriceNanos != null && shownMeta.outputPriceNanos === null && !selectedChannel?.outputPriceMicros && (
        <p className="plaza-no-adopt-note">{t('plazaMissingOutput')}</p>
      )}
      {canEdit && shownMeta && hasPrice && (shownMeta.inputPriceNanos === 0 || shownMeta.outputPriceNanos === 0) && (
        <p className="plaza-no-adopt-note">{t('plazaZeroQuoteSaveNote')}</p>
      )}
    </section>
  )
}
