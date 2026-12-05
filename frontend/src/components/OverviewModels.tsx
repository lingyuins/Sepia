// The two model-level cards of the Overview board — the window's token trend
// and its usage ranking — and the lens they share. Ported from Oh-My-CPA
// apps/web/src/features/dashboard/components/ModelUsagePanels.tsx.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import { AlertTriangle, Layers } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { ModelAvatar } from '../model-brand'
import { formatCostMicros, type UsageSeriesRow } from '../usage'
import { evenTickIndices } from '../overview-columns'
import {
  formatFull,
  formatTokensCompact,
  seriesKey,
  shareLabel,
  trendColumns,
  type RankGroup,
  type TrendPoint,
} from '../overview-dashboard'
import { StackedColumns } from './StackedColumns'
import { useIsDarkSurface } from './UI'

export type ModelLens = 'models' | 'clients'
/** Which name the model lens groups by: the called alias or the upstream model that served. */
export type ModelNaming = 'call' | 'upstream'

type Focus = { key: string }

type ModelPanelsValue = {
  lens: ModelLens
  setLens: (lens: ModelLens) => void
  naming: ModelNaming
  setNaming: (naming: ModelNaming) => void
  focus: Focus | null
  toggleFocus: (key: string) => void
  clearFocus: () => void
  /** The ranking drawn: the lens's groups, the five heaviest and the fold. */
  groups: RankGroup[]
  rows: UsageSeriesRow[] | undefined
  points: TrendPoint[]
  /** `loading` until a first ranking lands, `error` when that read failed, `ready` with a ranking in hand. */
  state: 'loading' | 'error' | 'ready'
  /** A later refresh failed; the ranking on screen is the last good one. */
  stale: boolean
  reload: () => void
}

const ModelPanelsContext = createContext<ModelPanelsValue | null>(null)

export type ModelPanelsData = Pick<ModelPanelsValue, 'lens' | 'naming' | 'groups' | 'rows' | 'points' | 'state' | 'stale' | 'reload'> & {
  onLensChange: (lens: ModelLens) => void
  onNamingChange: (naming: ModelNaming) => void
}

/**
 * Holds the lens and the series focus both cards read together: they are two
 * views of one ranking, so "the model I am reading" is one fact. The lens is not
 * stored — the page opens on models, the cards' primary reading.
 */
export function OverviewModelsProvider({ children, lens, onLensChange, naming, onNamingChange, ...data }: ModelPanelsData & { children: ReactNode }) {
  const [focus, setFocus] = useState<Focus | null>(null)
  const toggleFocus = useCallback(
    (key: string) => setFocus((current) => (current?.key === key ? null : { key })),
    [],
  )
  const clearFocus = useCallback(() => setFocus(null), [])
  // A focus names a group of one lens only, so changing the lens clears it.
  const setLens = useCallback(
    (next: ModelLens) => {
      setFocus(null)
      onLensChange(next)
    },
    [onLensChange],
  )
  // A regrouping renames every series, so the naming switch clears the focus too.
  const setNaming = useCallback(
    (next: ModelNaming) => {
      setFocus(null)
      onNamingChange(next)
    },
    [onNamingChange],
  )
  const value = useMemo<ModelPanelsValue>(
    () => ({ lens, setLens, naming, setNaming, focus, toggleFocus, clearFocus, ...data }),
    [lens, setLens, naming, setNaming, focus, toggleFocus, clearFocus, data],
  )
  return <ModelPanelsContext.Provider value={value}>{children}</ModelPanelsContext.Provider>
}

function useModelPanels(): ModelPanelsValue {
  const value = useContext(ModelPanelsContext)
  if (value === null) throw new Error('The Overview model panels must be rendered inside OverviewModelsProvider')
  return value
}

/**
 * The shared selection, resolved against the ranking actually drawn. A key no
 * longer in the ranking — the window moved, or it fell into the fold — is
 * cleared rather than dimming every remaining series.
 */
function useSeriesFocus() {
  const panel = useModelPanels()
  const available = useMemo(() => new Set(panel.groups.map(seriesKey)), [panel.groups])
  const isStale = panel.focus !== null && !available.has(panel.focus.key)
  const { clearFocus, toggleFocus } = panel
  useEffect(() => {
    if (panel.state === 'ready' && isStale) clearFocus()
  }, [panel.state, isStale, clearFocus])
  const focusedKey = isStale ? null : panel.focus?.key ?? null
  const toggle = useCallback((key: string) => toggleFocus(key), [toggleFocus])
  return { focusedKey, toggle, clear: clearFocus }
}

/** A slot is a rank, never a model: colour follows position, so a regrouping re-colours by rank. */
function useSeriesColors(): string[] {
  const { groups } = useModelPanels()
  return useMemo(
    () => groups.map((group, index) => (group.folded ? 'var(--ov-muted)' : `var(--ov-series-${(index % 6) + 1})`)),
    [groups],
  )
}

function SeriesName({ group }: { group: RankGroup }) {
  const { lens } = useModelPanels()
  const isDark = useIsDarkSurface()
  return (
    <span className="ov-series-name" title={group.label}>
      {group.folded ? (
        <Layers size={16} strokeWidth={1.75} className="ov-series-fold" aria-hidden="true" />
      ) : lens === 'clients' ? (
        <span className="ov-series-client" aria-hidden="true">{group.label.charAt(0).toUpperCase()}</span>
      ) : (
        <ModelAvatar model={group.key} size={16} isDark={isDark} />
      )}
      <span className="ov-series-text">{group.label}</span>
    </span>
  )
}

/** The lens switch, which is the usage card's title: what the card counts is its subject. */
function LensTabs() {
  const panel = useModelPanels()
  const t = useTranslation()
  return (
    <div className="ov-lens" role="tablist" aria-label={t('dashLensLabel')}>
      {(['models', 'clients'] as const).map((value) => (
        <button
          key={value}
          type="button"
          role="tab"
          aria-selected={panel.lens === value}
          className={`ov-lens-tab${panel.lens === value ? ' is-active' : ''}`}
          onClick={() => panel.setLens(value)}
        >
          {t(value === 'models' ? 'dashLensModels' : 'dashLensClients')}
        </button>
      ))}
    </div>
  )
}

/**
 * How a model is named: by the call point a client asked for, or by the
 * upstream model that actually served the request (after rewriting and
 * failover) — the gateway's `group_by=upstream_model` dimension.
 */
function NamingViewToggle() {
  const panel = useModelPanels()
  const t = useTranslation()
  return (
    <div className="segmented ov-view-toggle" role="group" aria-label={t('dashViewToggleLabel')}>
      <button
        type="button"
        className={panel.naming === 'call' ? 'active' : ''}
        aria-pressed={panel.naming === 'call'}
        title={t('dashViewCallTip')}
        onClick={() => panel.setNaming('call')}
      >
        {t('dashViewCall')}
      </button>
      <button
        type="button"
        className={panel.naming === 'upstream' ? 'active' : ''}
        aria-pressed={panel.naming === 'upstream'}
        title={t('dashViewUpstreamTip')}
        onClick={() => panel.setNaming('upstream')}
      >
        {t('dashViewModel')}
      </button>
    </div>
  )
}

function PanelShell({
  title,
  extra,
  errorTitle,
  staleTitle,
  className = '',
  children,
}: {
  title: ReactNode
  extra?: ReactNode
  errorTitle: string
  staleTitle: string
  className?: string
  children: ReactNode
}) {
  const panel = useModelPanels()
  const t = useTranslation()
  return (
    <section className={`ov-tile ov-panel ${className}`}>
      <header className="ov-panel-head">
        <div className="ov-panel-title">{title}</div>
        {extra !== undefined && <div className="ov-panel-extra">{extra}</div>}
      </header>
      <div className="ov-panel-body">
        {panel.stale && (
          <div className="ov-alert" role="status">
            <AlertTriangle size={14} aria-hidden="true" />
            <span>{staleTitle}</span>
            <button type="button" className="button text-button" onClick={panel.reload}>
              {t('retry')}
            </button>
          </div>
        )}
        {panel.state === 'error' ? (
          <div className="ov-panel-state" role="alert">
            <p>{errorTitle}</p>
            <button type="button" className="button secondary" onClick={panel.reload}>
              {t('retry')}
            </button>
          </div>
        ) : panel.state === 'loading' ? (
          <PanelPlaceholder />
        ) : (
          children
        )}
      </div>
    </section>
  )
}

function PanelPlaceholder() {
  return (
    <div className="ov-panel-placeholder" aria-hidden="true">
      <span className="ov-skeleton is-chip" />
      <span className="ov-skeleton is-chip" />
      <span className="ov-skeleton is-chip is-narrow" />
      <div className="ov-panel-placeholder-bars">
        {[52, 78, 40, 90, 64, 30, 84].map((height, index) => (
          <span key={index} className="ov-skeleton is-bar" style={{ height: `${height}%` }} />
        ))}
      </div>
    </div>
  )
}

function PanelEmpty({ title }: { title: string }) {
  return (
    <div className="ov-panel-empty">
      <p>{title}</p>
    </div>
  )
}

const DAY_MS = 24 * 60 * 60 * 1000

export function OverviewModelTrend({ hasLensTabs = false }: { hasLensTabs?: boolean }) {
  const panel = useModelPanels()
  const t = useTranslation()
  const locale = useLocale()
  const { focusedKey, toggle, clear } = useSeriesFocus()
  const colors = useSeriesColors()
  const title = t('dashTrendTitle')
  const isClients = panel.lens === 'clients'
  const unnamed = isClients ? t('usageClientUnknown') : t('dashUnnamedModel')
  const dimension = isClients ? 'client' : panel.naming === 'upstream' ? 'upstream_model' : 'model'
  const values = useMemo(
    () => trendColumns(panel.groups, panel.rows, panel.points, dimension, unnamed),
    [panel.groups, panel.rows, panel.points, dimension, unnamed],
  )
  const buckets = useMemo(() => panel.points.map((point) => Date.parse(point.time)), [panel.points])
  const tickIndices = useMemo(() => evenTickIndices(buckets.length, 4), [buckets.length])
  const dayLabel = buckets.length > 1 && buckets[buckets.length - 1] - buckets[0] > DAY_MS
  // A daily bucket is a UTC day, so its label is the UTC date: a local time would print the hour the day starts here.
  const stamp = (ms: number) => new Date(ms).toLocaleDateString(locale, { month: '2-digit', day: '2-digit', timeZone: 'UTC' })
  const clock = (ms: number) => new Date(ms).toLocaleTimeString(locale, { hour: '2-digit', minute: '2-digit', hour12: false })
  const tickLabel = (index: number) => (buckets[index] === undefined ? '' : dayLabel ? stamp(buckets[index]) : clock(buckets[index]))
  // An hourly window closes on the next whole hour, so its last bucket repeats the first one's
  // clock label; that duplicate is dropped rather than reading the axis as "02:00 … 02:00".
  const shownTicks = tickIndices.filter(
    (index, position) => !(position === tickIndices.length - 1 && tickLabel(index) === tickLabel(tickIndices[0])),
  )
  const readout = (index: number) => {
    const column = values[index]
    const ms = buckets[index]
    if (!column || ms === undefined) return null
    const total = column.reduce((sum, value) => sum + value, 0)
    // Only the models that moved in this bucket, largest first: a column of zeros buries the row being read.
    const moved = panel.groups
      .map((group, rank) => ({ group, rank, value: column[rank] ?? 0 }))
      .filter((entry) => entry.value > 0)
      .sort((left, right) => right.value - left.value)
    return {
      heading: dayLabel ? stamp(ms) : `${stamp(ms)} ${clock(ms)}`,
      rows: [
        ...moved.map(({ group, rank, value }) => ({
          key: seriesKey(group),
          name: group.label,
          color: colors[rank],
          value: formatTokensCompact(value),
          share: moved.length > 1 ? shareLabel(value, total) : undefined,
        })),
        { key: 'total', name: t('dashModelsTotal'), value: `${formatTokensCompact(total)} ${t('dashUnitTokens')}`, isTotal: true },
      ],
    }
  }

  return (
    <PanelShell
      className="ov-model-trend-card"
      // The trend takes the lens tabs as its title only while the usage card is off the board.
      title={hasLensTabs ? <LensTabs /> : <span className="ov-tile-label">{title}</span>}
      // The naming toggle refines the model lens only; under the client lens the head has nothing extra.
      extra={panel.lens === 'models' ? <NamingViewToggle /> : undefined}
      errorTitle={t(isClients ? 'dashClientsError' : 'dashModelsError')}
      staleTitle={t(isClients ? 'dashClientsStale' : 'dashModelsStale')}
    >
      {panel.groups.length === 0 ? (
        <PanelEmpty title={t(isClients ? 'dashClientsEmpty' : 'dashModelsEmpty')} />
      ) : (
        <>
          <ul className="ov-legend" aria-label={title}>
            {panel.groups.map((group, index) => {
              const key = seriesKey(group)
              return (
                <li key={key}>
                  <button
                    type="button"
                    className={`ov-legend-button${focusedKey === key ? ' is-pressed' : ''}`}
                    aria-pressed={focusedKey === key}
                    data-dimmed={focusedKey !== null && focusedKey !== key ? '' : undefined}
                    title={t(focusedKey === key ? 'dashClearSeriesFocus' : 'dashFocusSeries')}
                    onClick={() => toggle(key)}
                  >
                    <i className="ov-legend-swatch" style={{ background: colors[index] }} />
                    <SeriesName group={group} />
                  </button>
                </li>
              )
            })}
          </ul>
          <div className="ov-model-trend">
            <StackedColumns
              series={panel.groups.map((group, index) => ({ id: seriesKey(group), color: colors[index] }))}
              values={values}
              label={panel.groups.map((group) => group.label).join(', ')}
              tickIndices={shownTicks}
              tickLabel={tickLabel}
              readout={readout}
              focusedId={focusedKey}
              onPickSeries={toggle}
              onClear={clear}
            />
          </div>
        </>
      )}
    </PanelShell>
  )
}

function ModelCost({ group, onOpenPricing }: { group: RankGroup; onOpenPricing: () => void }) {
  const t = useTranslation()
  const isUnpriced = group.costMicros <= 0
  if (!isUnpriced) return <span className="ov-usage-cost">{formatCostMicros(group.costMicros)}</span>
  // A group with no priced request reports that instead of a zero: a zero would claim these calls were free.
  const note = t('dashModelsCostUnpriced')
  if (group.folded) return <span className="ov-usage-cost is-unpriced" title={note}>—</span>
  return (
    <button
      type="button"
      className="ov-usage-cost is-unpriced ov-usage-cost-action"
      title={`${note}. ${t('dashSetPrice')}`}
      aria-label={`${note}. ${t('dashSetPrice')}`}
      onClick={onOpenPricing}
    >
      —
    </button>
  )
}

export function OverviewModelUsage({ hasViewToggle = false, onOpenPricing }: { hasViewToggle?: boolean; onOpenPricing: () => void }) {
  const panel = useModelPanels()
  const t = useTranslation()
  const { focusedKey, toggle } = useSeriesFocus()
  const colors = useSeriesColors()
  const isClients = panel.lens === 'clients'
  const lensLabel = t(isClients ? 'dashLensClients' : 'dashLensModels')
  const total = panel.groups.reduce((sum, group) => sum + group.tokens, 0)
  // A pointer over a row or a segment marks that group in the bar and washes its row; only a click
  // dims the rest, and that choice is the one the trend card shares. The mark clears when the pointer
  // leaves the bar or the list, not between two rows. Mouse only — a tap is a choice.
  const [hoveredKey, setHoveredKey] = useState<string | null>(null)
  const markedKey = focusedKey ?? hoveredKey
  const onHover = (key: string) => (event: ReactPointerEvent<HTMLElement>) => {
    if (event.pointerType === 'mouse') setHoveredKey(key)
  }
  const clearHover = () => setHoveredKey(null)

  return (
    <PanelShell
      className="ov-model-usage-card"
      title={<LensTabs />}
      extra={hasViewToggle ? <NamingViewToggle /> : undefined}
      errorTitle={t(isClients ? 'dashClientsError' : 'dashModelsError')}
      staleTitle={t(isClients ? 'dashClientsStale' : 'dashModelsStale')}
    >
      {panel.groups.length === 0 ? (
        <PanelEmpty title={t(isClients ? 'dashClientsEmpty' : 'dashModelsEmpty')} />
      ) : (
        <>
          <div className="ov-usage-bar" aria-hidden="true" data-has-mark={markedKey !== null ? '' : undefined} onPointerLeave={clearHover}>
            {panel.groups.map((group, index) =>
              group.tokens > 0 ? (
                <span
                  key={index}
                  className="ov-usage-segment"
                  data-marked={markedKey === seriesKey(group) ? '' : undefined}
                  style={{ flexGrow: group.tokens, background: colors[index] }}
                  onPointerEnter={onHover(seriesKey(group))}
                  onClick={() => toggle(seriesKey(group))}
                />
              ) : null,
            )}
          </div>
          <ol className="ov-usage-list" aria-label={lensLabel} data-has-focus={focusedKey !== null ? '' : undefined} onPointerLeave={clearHover}>
            {panel.groups.map((group, index) => {
              const key = seriesKey(group)
              const isFocused = focusedKey === key
              return (
                // Reading order is name, cost, volume, share.
                <li
                  key={key}
                  className="ov-usage-row"
                  data-hovered={hoveredKey === key ? '' : undefined}
                  data-focused={isFocused ? '' : undefined}
                  onPointerEnter={onHover(key)}
                >
                  <span className="ov-usage-name">
                    <span className="ov-usage-key" style={{ background: colors[index] }} aria-hidden="true" />
                    <button type="button" className="ov-usage-name-button" aria-pressed={isFocused} onClick={() => toggle(key)}>
                      <SeriesName group={group} />
                    </button>
                  </span>
                  <ModelCost group={group} onOpenPricing={onOpenPricing} />
                  {/* The exact count lives in the accessible name: the compact cell is for scanning. */}
                  <span className="ov-usage-tokens" title={`${formatFull(group.tokens)} ${t('dashUnitTokens')}`}>
                    {formatTokensCompact(group.tokens)}
                  </span>
                  <span className="ov-usage-share">{shareLabel(group.tokens, total)}</span>
                </li>
              )
            })}
          </ol>
        </>
      )}
    </PanelShell>
  )
}
