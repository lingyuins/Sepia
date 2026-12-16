// The Overview's provider list: one row per provider with its window traffic and
// an activity strip bucket by bucket. Ported from Oh-My-CPA
// apps/web/src/features/dashboard/components/DashboardProviders.tsx and
// shared/components/common/ActivityStrip.tsx.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { ChevronDown, ChevronRight, Plus } from 'lucide-react'
import { useMemo, useState, type CSSProperties, type KeyboardEvent } from 'react'
import { useLocale, useTranslation, type Provider } from '../workspace'
import type { ApiAnalytics } from '../api'
import { chartTimeLabel } from '../analytics'
import { providerActivity, successRateTone, type ProviderBlock, type Verdict } from '../overview-dashboard'
import { formatCount } from '../usage'
import { ProviderMark } from './Provider'

const PROVIDER_PREVIEW = 8

/** The token each verdict paints with; a window with no requests has no verdict. */
const RATE_TONE_COLOR: Record<Verdict, string> = {
  success: 'var(--ov-success)',
  warn: 'var(--ov-warning)',
  danger: 'var(--ov-danger)',
  neutral: 'var(--ov-meta)',
}

function ActivityStrip({ name, blocks, period, bucketSeconds }: { name: string; blocks: ProviderBlock[]; period: string; bucketSeconds?: number }) {
  const t = useTranslation()
  const locale = useLocale()
  const reading = (index: number) => `${chartTimeLabel(blocks[index]!.time, period, locale, undefined, bucketSeconds)}: ${t('dashProvidersActivityBlock', { n: blocks[index]!.attempts, ok: blocks[index]!.successful })}`
  const active = blocks.flatMap((block, index) => (block.attempts > 0 ? [index] : []))
  // One focus stop gives keyboard and screen-reader users the whole history without turning
  // dozens of decorative bars into dozens of tab stops.
  const history = active
    .slice(-6)
    .map(reading)
    .join('; ')
  const idle = blocks.length - active.length
  const summary = active.length === 0
    ? t('dashProvidersActivityIdle')
    : `${history}${idle > 0 ? `; ${t('dashProvidersActivityIdleOther', { n: idle })}` : ''}`
  return (
    <div className="ov-provider-strip" role="img" aria-label={t('dashProvidersActivity', { name })} tabIndex={0} title={summary}>
      {blocks.map((block, index) =>
        block.attempts > 0 ? (
          <span
            key={index}
            className="ov-provider-bar"
            style={{
              '--bar-fill': block.fill,
              '--bar-tone': RATE_TONE_COLOR[block.tone],
              '--bar-failed': block.failedShare,
            } as CSSProperties}
            title={reading(index)}
          />
        ) : (
          <span key={index} className="ov-provider-bar is-idle" />
        ),
      )}
    </div>
  )
}

export function OverviewProvidersList({
  providers,
  stats,
  period,
  onOpen,
  onAdd,
}: {
  providers: Provider[]
  /** The window's provider aggregates and per-bucket attempts; null until the first read lands. */
  stats: Pick<ApiAnalytics, 'by_provider' | 'by_provider_series' | 'window'> | null
  period: string
  onOpen: () => void
  onAdd?: () => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  const [showAll, setShowAll] = useState(false)
  const now = useMemo(() => new Date(), [stats])
  const rows = useMemo(() => {
    const totals = new Map((stats?.by_provider ?? []).map((item) => [item.provider_id, item]))
    return providers
      .map((provider) => ({ provider, stat: totals.get(provider.id) }))
      .sort((left, right) => (right.stat?.requests ?? 0) - (left.stat?.requests ?? 0) || left.provider.name.localeCompare(right.provider.name))
  }, [providers, stats])
  const visible = showAll ? rows : rows.slice(0, PROVIDER_PREVIEW)
  const activity = useMemo(
    () => new Map(visible.map(({ provider }) => [
      provider.id,
      stats ? providerActivity(period, stats.by_provider_series, provider.id, now, stats.window) : null,
    ])),
    // `visible` is a new list every render; the inputs it is cut from are the memo's inputs.
    [rows, showAll, stats, period, now],
  )

  const open = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      onOpen()
    }
  }

  return (
    <section className="ov-section">
      <h2 className="ov-section-title">{t('providers')}</h2>
      <div className="ov-tile ov-provider-panel">
        {providers.length === 0 ? (
          <div className="empty-state compact-empty">
            <strong>{t('noProvidersYet')}</strong>
            <button type="button" className="button secondary" disabled={!onAdd} onClick={onAdd}>
              <Plus size={15} />
              {t('addProvider')}
            </button>
          </div>
        ) : stats === null ? (
          <div className="ov-provider-placeholder" aria-hidden="true">
            {[0, 1, 2].map((index) => (
              <span key={index} className="ov-skeleton is-row" />
            ))}
          </div>
        ) : (
          <>
            <div className="ov-provider-list">
              {visible.map(({ provider, stat }) => {
                // Health is the true attempt success rate, not the share of
                // requests that finally succeeded after failover.
                const rate = stat && stat.attempts > 0 ? stat.successful_attempts / stat.attempts : null
                const blocks = activity.get(provider.id) ?? null
                return (
                  <div
                    key={provider.id}
                    className="ov-provider-row"
                    role="button"
                    tabIndex={0}
                    onClick={onOpen}
                    onKeyDown={open}
                  >
                    <div className="ov-provider-main">
                      <div className="ov-provider-badge">
                        <ProviderMark name={provider.name} short={provider.short} color={provider.color} small />
                        <span className={`ov-pip is-${provider.enabled ? 'success' : 'danger'}`} />
                      </div>
                      <span className="ov-provider-title">{provider.name}</span>
                      {!provider.enabled && <span className="ov-provider-off">{t('disabled')}</span>}
                      <ChevronRight size={12} className="ov-provider-jump" aria-hidden="true" />
                    </div>
                    <div className="ov-provider-creds">{t('credentialCount', { count: provider.keyCount ?? 0 })}</div>
                    <div className="ov-provider-total">{formatCount(stat?.requests ?? 0, locale)}</div>
                    <div className="ov-provider-rate" style={{ color: RATE_TONE_COLOR[successRateTone(rate)] }}>
                      {rate === null ? '—' : `${(rate * 100).toFixed(2)}%`}
                    </div>
                    <div className="ov-provider-visual">{blocks && <ActivityStrip name={provider.name} blocks={blocks} period={period} bucketSeconds={stats?.window?.bucket_seconds} />}</div>
                  </div>
                )
              })}
            </div>
            {rows.length > PROVIDER_PREVIEW && (
              <button
                type="button"
                className={`ov-provider-toggle${showAll ? ' is-open' : ''}`}
                aria-expanded={showAll}
                onClick={() => setShowAll((current) => !current)}
              >
                {showAll ? t('dashProvidersShowLess') : t('showAllProviders', { count: rows.length })}
                <ChevronDown size={14} aria-hidden="true" />
              </button>
            )}
          </>
        )}
      </div>
    </section>
  )
}
