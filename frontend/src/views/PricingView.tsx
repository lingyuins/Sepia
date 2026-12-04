import { useCallback, useEffect, useMemo, useState } from 'react'
import { Pencil, RefreshCw, Search } from 'lucide-react'
import { useTranslation, useWorkspace } from '../workspace'
import { api } from '../api'
import {
  formatPrice,
  formatReferencePrice,
  mapCatalog,
  type ApiCatalogModel,
  type ModelMeta,
  type PlazaChannel,
} from '../model-plaza'
import { SectionHeading, StatusText } from '../components/UI'

type PriceRow = { model: string; channel: PlazaChannel; metadata: ModelMeta | null }

type Draft = { input: string; output: string; cache: string; cacheWrite: string }

// Model pricing is its own destination (the reference console lists it under
// Analytics): one row per model × channel with the configured prices, the
// synced reference prices and an inline editor that mirrors the Plaza editor.
export function PricingView() {
  const { run, notify, session } = useWorkspace()
  const t = useTranslation()
  const [rows, setRows] = useState<PriceRow[]>([])
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [query, setQuery] = useState('')
  const [editing, setEditing] = useState<string | null>(null)
  const [draft, setDraft] = useState<Draft>({ input: '', output: '', cache: '', cacheWrite: '' })

  const load = useCallback(async () => {
    setState('loading')
    try {
      const catalog = await api<{ models: ApiCatalogModel[] }>('/api/v1/models/catalog')
      const next: PriceRow[] = []
      for (const model of mapCatalog(catalog.models)) {
        for (const channel of model.channels) {
          next.push({ model: model.model, channel, metadata: model.metadata })
        }
      }
      next.sort((a, b) => a.model.localeCompare(b.model) || a.channel.provider.localeCompare(b.channel.provider))
      setRows(next)
      setState('ready')
    } catch {
      setState('error')
    }
  }, [])

  useEffect(() => {
    void load()
  }, [load])

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase()
    if (!needle) return rows
    return rows.filter((row) =>
      `${row.model} ${row.channel.provider} ${row.channel.protocol}`.toLowerCase().includes(needle),
    )
  }, [rows, query])

  const startEdit = (row: PriceRow) => {
    const id = `${row.channel.providerId}::${row.model}`
    setEditing(id)
    setDraft({
      input: row.channel.inputPriceMicros ? String(row.channel.inputPriceMicros / 1_000_000) : '',
      output: row.channel.outputPriceMicros ? String(row.channel.outputPriceMicros / 1_000_000) : '',
      cache: row.channel.cacheReadPriceMicros ? String(row.channel.cacheReadPriceMicros / 1_000_000) : '',
      cacheWrite: row.channel.cacheWritePriceMicros
        ? String(row.channel.cacheWritePriceMicros / 1_000_000)
        : '',
    })
  }

  const save = async (row: PriceRow) => {
    const input = Number(draft.input)
    const output = Number(draft.output)
    const cache = draft.cache.trim() === '' ? 0 : Number(draft.cache)
    const cacheWrite = draft.cacheWrite.trim() === '' ? 0 : Number(draft.cacheWrite)
    if (
      !Number.isFinite(input) ||
      input <= 0 ||
      !Number.isFinite(output) ||
      output <= 0 ||
      !Number.isFinite(cache) ||
      cache < 0 ||
      !Number.isFinite(cacheWrite) ||
      cacheWrite < 0
    ) {
      notify(t('plazaPriceInvalid'))
      return
    }
    try {
      await run(
        () =>
          api('/api/v1/models/pricing', {
            method: 'POST',
            body: JSON.stringify({
              provider_id: row.channel.providerId,
              model: row.model,
              input_price_micros: Math.round(input * 1_000_000),
              output_price_micros: Math.round(output * 1_000_000),
              cache_read_price_micros: Math.round(cache * 1_000_000),
              cache_write_price_micros: Math.round(cacheWrite * 1_000_000),
            }),
          }),
        ['providers', 'routes'],
      )
      setEditing(null)
      notify(t('plazaPriceSaved'))
      await load()
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }

  return (
    <>
      <SectionHeading
        eyebrow={t('pricing')}
        title={t('pricing')}
        description={t('pricingSubtitle')}
        action={
          <button type="button" className="button" onClick={() => void load()}>
            <RefreshCw size={15} />
            {t('refresh')}
          </button>
        }
      />

      <div className="toolbar-row glass-panel">
        <label className="search-field">
          <Search size={15} />
          <input
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder={t('pricingSearchPlaceholder')}
            aria-label={t('pricingSearchPlaceholder')}
          />
        </label>
        <span className="toolbar-count tabular">
          {t('pricingCount', { count: visible.length })}
        </span>
      </div>

      <section className="settings-card glass-panel">
        {state === 'error' ? (
          <div className="empty-state">
            <p>{t('pricingLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : (
          <div className="table-scroll">
            <table className="requests-table overview-table">
              <thead>
                <tr>
                  <th>{t('model')}</th>
                  <th>{t('provider')}</th>
                  <th>{t('protocol')}</th>
                  <th>{t('inputPrice')}</th>
                  <th>{t('outputPrice')}</th>
                  <th>{t('plazaCacheReadPrice')}</th>
                  <th>{t('plazaCacheWritePrice')}</th>
                  <th>{t('pricingReference')}</th>
                  <th aria-label={t('actions')} />
                </tr>
              </thead>
              <tbody>
                {visible.map((row) => {
                  const id = `${row.channel.providerId}::${row.model}`
                  const isEditing = editing === id
                  return (
                    <tr key={id}>
                      <td>
                        <code className="mono">{row.model}</code>
                      </td>
                      <td>
                        {row.channel.provider}
                        {!row.channel.enabled && (
                          <StatusText tone="warning">{t('disabled')}</StatusText>
                        )}
                      </td>
                      <td className="muted">{row.channel.protocol}</td>
                      {isEditing ? (
                        <>
                          <td>
                            <input
                              className="price-input tabular"
                              inputMode="decimal"
                              value={draft.input}
                              onChange={(event) => setDraft({ ...draft, input: event.target.value })}
                              aria-label={t('inputPrice')}
                            />
                          </td>
                          <td>
                            <input
                              className="price-input tabular"
                              inputMode="decimal"
                              value={draft.output}
                              onChange={(event) => setDraft({ ...draft, output: event.target.value })}
                              aria-label={t('outputPrice')}
                            />
                          </td>
                          <td>
                            <input
                              className="price-input tabular"
                              inputMode="decimal"
                              value={draft.cache}
                              onChange={(event) => setDraft({ ...draft, cache: event.target.value })}
                              aria-label={t('plazaCacheReadPrice')}
                              placeholder={t('pricingUnset')}
                            />
                          </td>
                          <td>
                            <input
                              className="price-input tabular"
                              inputMode="decimal"
                              value={draft.cacheWrite}
                              onChange={(event) =>
                                setDraft({ ...draft, cacheWrite: event.target.value })
                              }
                              aria-label={t('plazaCacheWritePrice')}
                              placeholder={t('pricingUnset')}
                            />
                          </td>
                          <td className="muted">—</td>
                          <td>
                            <div className="row-actions">
                              <button type="button" className="button primary" onClick={() => void save(row)}>
                                {t('save')}
                              </button>
                              <button type="button" className="button" onClick={() => setEditing(null)}>
                                {t('cancel')}
                              </button>
                            </div>
                          </td>
                        </>
                      ) : (
                        <>
                          <td className="tabular">{formatPrice(row.channel.inputPriceMicros)}</td>
                          <td className="tabular">{formatPrice(row.channel.outputPriceMicros)}</td>
                          <td className="tabular">{formatPrice(row.channel.cacheReadPriceMicros)}</td>
                          <td className="tabular">{formatPrice(row.channel.cacheWritePriceMicros)}</td>
                          <td className="tabular muted">
                            {formatReferencePrice(row.metadata?.inputPriceNanos ?? null)}
                          </td>
                          <td>
                            {session?.can_edit && (
                              <button
                                type="button"
                                className="icon-button"
                                onClick={() => startEdit(row)}
                                aria-label={t('pricingEdit', { model: row.model })}
                              >
                                <Pencil size={15} />
                              </button>
                            )}
                          </td>
                        </>
                      )}
                    </tr>
                  )
                })}
              </tbody>
            </table>
          </div>
        )}
        {state === 'ready' && rows.length === 0 && <div className="empty-state">{t('pricingEmpty')}</div>}
        {state === 'loading' && <div className="empty-state compact-empty">{t('loading')}</div>}
        <p className="setting-note">{t('pricingNote')}</p>
      </section>
    </>
  )
}
