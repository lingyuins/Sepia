import { useRef, useState } from 'react'
import { ArrowDown, ArrowRight } from 'lucide-react'
import { api } from '../api'
import { useWorkspace, useTranslation } from '../workspace'
import {
  channelPriceDraft,
  channelPriceInput,
  formatPrice,
  priceFields,
  type ModelMeta,
  type PlazaChannel,
} from '../model-plaza'
import { DialogActions, InfoTip, Modal } from './UI'

export type PlazaQuoteChoice = { label: string; meta: ModelMeta }
export type PriceTarget = {
  channel: PlazaChannel
  providerId: number
  model: string
  quote?: PlazaQuoteChoice
}

export function PlazaPriceEditor({
  target,
  current,
  onClose,
}: {
  target: PriceTarget
  current?: PlazaChannel
  onClose: () => void
}) {
  const { channel, model, quote } = target
  const { notify, run } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState(() => channelPriceDraft(channel, quote?.meta))
  const [error, setError] = useState('')
  const [saving, setSaving] = useState(false)
  const saveInFlight = useRef(false)
  const stale =
    !current || priceFields.some((field) => current[field.channel] !== channel[field.channel])
  const input = channelPriceInput(channel.providerId, model, draft)

  const close = () => {
    if (!saveInFlight.current) onClose()
  }

  const save = async () => {
    if (saveInFlight.current || stale || !input) return
    saveInFlight.current = true
    setSaving(true)
    setError('')
    try {
      await run(
        () => api('/api/v1/models/pricing', {
          method: 'POST',
          body: JSON.stringify(input),
        }),
        ['providers', 'routes'],
      )
      notify(t('plazaPriceSaved'))
      onClose()
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      saveInFlight.current = false
      setSaving(false)
    }
  }

  return (
    <Modal
      open
      onClose={close}
      title={t(quote ? 'plazaAdoptSourcePrice' : 'plazaEditPrice')}
      description={t('plazaPriceHint')}
      descriptionTip
      size="plaza-price-dialog"
    >
      <form
        className="plaza-price-editor"
        onSubmit={(event) => {
          event.preventDefault()
          void save()
        }}
      >
        <div className="plaza-price-target-strip">
          {quote && (
            <>
              <div>
                <strong>{quote.label}</strong>
                <span className="mono">{quote.meta.sourceId}</span>
              </div>
              <ArrowRight size={17} aria-hidden="true" />
            </>
          )}
          <div>
            <strong>{channel.provider}</strong>
            <span className="mono">{model}</span>
          </div>
          {quote && <ArrowDown className="plaza-price-target-down" size={17} aria-hidden="true" />}
        </div>
        <div className="plaza-editor-row plaza-price-heading">
          <span>USD {t('plazaPriceUnit')}</span>
          <span>{t('plazaCurrentChannelPrice')}</span>
          <span>{t('plazaNewPrice')}</span>
        </div>
        {priceFields.map((field) => (
          <label className="plaza-editor-row tabular" key={field.key}>
            <span>{t(field.label)} <InfoTip text={t(field.hint)} /></span>
            <span>{formatPrice(channel[field.channel])}</span>
            <input
              className="field"
              type="number"
              aria-label={t(field.label)}
              value={draft[field.key]}
              onChange={(event) => {
                setDraft({ ...draft, [field.key]: event.target.value })
                setError('')
              }}
              disabled={saving}
              step={0.000001}
              min={0}
            />
          </label>
        ))}
        {quote && (quote.meta.cacheReadPriceNanos === 0 || quote.meta.cacheWritePriceNanos === 0) && (
          <p className="plaza-editor-note">{t('plazaCacheZeroNote')}</p>
        )}
        {!saving && (stale || error || !input) && (
          <p className="plaza-editor-note" role="alert">
            {stale ? t('plazaPriceChanged') : error || t('plazaPriceInvalid')}
          </p>
        )}
        {quote?.meta.outputPriceNanos === null && draft.output === '' && (
          <p className="plaza-editor-note">{t('plazaMissingOutput')}</p>
        )}
        <DialogActions onClose={close} label={t('saveChanges')} disabled={saving || stale || !input} />
      </form>
    </Modal>
  )
}
