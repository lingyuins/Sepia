// The Overview page: Sepia's port of the Oh-My-CPA dashboard
// (apps/web/src/features/dashboard/DashboardPage.tsx) — its six KPI tiles,
// the model cards, the live routing map, the token activity grid, key quotas
// and the provider list, on one arrangeable board.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { Component, lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { ArrowLeftRight, Clock, History, KeyRound, LayoutGrid, Plus, Receipt, RefreshCw, Trophy } from 'lucide-react'
import { useTranslation, useWorkspace, type Provider } from '../workspace'
import { gatewayUrl } from '../gateway'
import { api, type ApiAnalytics } from '../api'
import { CopyButton } from '../components/Provider'
import { SectionHeading, StatusDot } from '../components/UI'
import { Dropdown, type DropdownOption } from '../components/Dropdown'
import { OverviewBoard } from '../components/OverviewBoard'
import { OverviewTile, type TileData, type TileId } from '../components/OverviewTiles'
import { OverviewModelTrend, OverviewModelUsage, OverviewModelsProvider, type ModelLens } from '../components/OverviewModels'
import { OverviewKeyQuotas } from '../components/OverviewKeyQuotas'
import { OverviewProvidersList } from '../components/OverviewProvidersList'
import { OverviewRouting } from '../components/OverviewRouting'
import { OverviewTokenHeatmap, type TokenHeatDay } from '../components/OverviewTokenHeatmap'
import type { ReceiptInput, ReceiptItem } from '../components/OverviewReceipt'
import { analyticsPeriodLabelKey, analyticsPeriods, type AnalyticsPeriod } from '../analytics'
import { heatmapCalendarBuckets } from '../overview-heatmap'
import {
  bucketMinutes,
  changeOf,
  costCaption,
  DEFAULT_OVERVIEW_LAYOUT,
  previousWindow,
  quotaBoard,
  rankGroups,
  rankReceiptLines,
  RECEIPT_KEY_LIMIT,
  RECEIPT_MODEL_LIMIT,
  readOverviewPrefs,
  tokenDetail,
  trendPoints,
  windowMinutes,
  writeOverviewPrefs,
  type OverviewLayout,
  type OverviewPrefs,
  type OverviewWidgetId,
} from '../overview-dashboard'
import {
  cacheReadRate,
  type KeyUsageRow,
  type KeyUsageResponse,
  type UsageGroup,
  type UsageMeasures,
  type UsageResponse,
  type UsageSeriesResponse,
  type UsageSeriesRow,
} from '../usage'
import type { Page } from '../nav'

// The receipt reads nothing until it is opened; its chunk is paid for then.
const OverviewReceipt = lazy(() =>
  import('../components/OverviewReceipt').then((module) => ({ default: module.OverviewReceipt })),
)

/**
 * The receipt is a lazy chunk. When it cannot be loaded — a deploy replaced the
 * files under the open page — say so instead of leaving a click that shows
 * nothing; React keeps the failed import, so the page needs a reload.
 */
class ReceiptBoundary extends Component<
  { message: string; onClose: () => void; onNotify: (message: string) => void; children?: ReactNode },
  { failed: boolean }
> {
  state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  componentDidCatch() {
    this.props.onNotify(this.props.message)
    this.props.onClose()
  }

  render() {
    return this.state.failed ? null : this.props.children
  }
}

/** The token activity grid is a year of days, one column per Monday-first week. */
const ACTIVITY_WEEKS = 53
/** The year-long day series changes at most once per request, so it is re-read at most this often. */
const ACTIVITY_TTL_MS = 5 * 60_000
/** Event bursts and period changes collapse into one read of the window. */
const RELOAD_DEBOUNCE_MS = 400

const NO_TRAFFIC: UsageMeasures = {
  requests: 0,
  successful: 0,
  input_tokens: 0,
  output_tokens: 0,
  cached_tokens: 0,
  reasoning_tokens: 0,
  cost_micros: 0,
}

const sum = (lines: ReceiptItem[], pick: (line: ReceiptItem) => number) => lines.reduce((total, line) => total + pick(line), 0)

export function OverviewView({
  providers,
  navigate,
  onAdd,
  onNotify,
}: {
  providers: Provider[]
  navigate: (page: Page) => void
  onAdd: () => void
  onNotify: (message: string) => void
}) {
  const { analytics, clientKeys, requests, refresh, settings } = useWorkspace()
  const t = useTranslation()
  const endpoint = gatewayUrl(settings)

  // ── the board's own preferences ──
  const [prefs, setPrefs] = useState<OverviewPrefs>(() => readOverviewPrefs())
  useEffect(() => {
    writeOverviewPrefs(prefs)
  }, [prefs])
  const updatePrefs = useCallback((patch: Partial<OverviewPrefs>) => setPrefs((current) => ({ ...current, ...patch })), [])
  const { period, compare } = prefs
  // While arranging, the board shows the draft; nothing is kept until Done.
  const [draftLayout, setDraftLayout] = useState<OverviewLayout | null>(null)
  const arranging = draftLayout !== null
  const layout = draftLayout ?? prefs.layout
  const [keyFilter, setKeyFilter] = useState<number | null>(null)
  // The lens is not stored: the page opens on models, the cards' primary reading.
  const [lens, setLens] = useState<ModelLens>('models')
  const [receiptOpen, setReceiptOpen] = useState(false)
  const [refreshing, setRefreshing] = useState(false)

  // ── the window's reads ──
  // The page reads its own window: every figure on the board belongs to one
  // period, so none of them may come from a workspace snapshot loaded for
  // another page's period.
  const [stats, setStats] = useState<ApiAnalytics | null>(null)
  const [usage, setUsage] = useState<UsageResponse | null>(null)
  const [keySeries, setKeySeries] = useState<UsageSeriesRow[]>([])
  const [rankings, setRankings] = useState<Partial<Record<ModelLens, UsageGroup[]>>>({})
  const [rankSeries, setRankSeries] = useState<Partial<Record<ModelLens, UsageSeriesRow[]>>>({})
  const [failures, setFailures] = useState({ stats: false, usage: false, ranking: false, lens: null as ModelLens | null })
  const [activity, setActivity] = useState<{ time: string; requests: number; tokens: number }[]>([])
  const activityAt = useRef(0)
  const [keyUsage, setKeyUsage] = useState<Record<number, KeyUsageRow> | null>(null)
  const [keyUsageFailed, setKeyUsageFailed] = useState(false)
  const [reloadTick, setReloadTick] = useState(0)
  const sequence = useRef(0)
  const readPeriod = useRef<AnalyticsPeriod | null>(null)
  const reload = useCallback(() => setReloadTick((tick) => tick + 1), [])

  useEffect(() => {
    const current = ++sequence.current
    // A new window starts with an empty board: figures read for the period before must not
    // linger under the new period's label while the new read is in flight or after it fails.
    if (readPeriod.current !== period) {
      readPeriod.current = period
      setStats(null)
      setUsage(null)
      setKeySeries([])
      setRankings({})
      setRankSeries({})
    }
    const timer = window.setTimeout(() => {
      const query = `period=${encodeURIComponent(period)}`
      const readActivity = Date.now() - activityAt.current > ACTIVITY_TTL_MS
      void Promise.allSettled([
        api<ApiAnalytics>(`/api/v1/analytics?${query}`),
        api<UsageResponse>(`/api/v1/usage?${query}&group_by=key`),
        api<UsageSeriesResponse>(`/api/v1/usage/series?${query}&group_by=key`),
        api<UsageResponse>(`/api/v1/usage?${query}&group_by=model`),
        api<UsageSeriesResponse>(`/api/v1/usage/series?${query}&group_by=${lens === 'clients' ? 'client' : 'model'}`),
        // The client ranking is only read under the client lens.
        lens === 'clients' ? api<UsageResponse>(`/api/v1/usage?${query}&group_by=client`) : Promise.resolve(null),
        readActivity ? api<ApiAnalytics>('/api/v1/analytics?period=all') : Promise.resolve(null),
      ] as const).then((results) => {
        if (current !== sequence.current) return
        const value = <Value,>(result: PromiseSettledResult<Value>): Value | null =>
          result.status === 'fulfilled' ? result.value : null
        const statsRead = value(results[0])
        const usageRead = value(results[1])
        const keySeriesRead = value(results[2])
        const modelRanking = value(results[3])
        const lensTrend = value(results[4])
        const clientRanking = value(results[5])
        const activityRead = value(results[6])
        // A failed refresh keeps the last good figures on screen; only a first read that fails has nothing to show.
        if (statsRead) setStats(statsRead)
        if (usageRead) setUsage(usageRead)
        if (keySeriesRead) setKeySeries(keySeriesRead.series)
        if (modelRanking) setRankings((held) => ({ ...held, models: modelRanking.groups }))
        if (clientRanking) setRankings((held) => ({ ...held, clients: clientRanking.groups }))
        if (lensTrend) setRankSeries((held) => ({ ...held, [lens]: lensTrend.series }))
        if (activityRead) {
          setActivity((activityRead.series ?? []).map((point) => ({ time: point.time, requests: point.requests, tokens: point.tokens })))
          activityAt.current = Date.now()
        }
        setFailures({
          stats: !statsRead,
          usage: !usageRead || !keySeriesRead,
          ranking: lens === 'clients' ? !clientRanking || !lensTrend : !modelRanking || !lensTrend,
          lens,
        })
      })
    }, RELOAD_DEBOUNCE_MS)
    return () => window.clearTimeout(timer)
    // `analytics` is the workspace's own signal: the gateway's event stream bumps it on every change.
  }, [period, lens, analytics.requests, analytics.successful, analytics.cost_micros, reloadTick])

  // Quota counters are window independent; they follow the key list, a manual
  // reload and the tab coming back, not every request.
  useEffect(() => {
    let cancelled = false
    api<KeyUsageResponse>('/api/v1/keys/usage?period=30%20days')
      .then((response) => {
        if (cancelled) return
        const next: Record<number, KeyUsageRow> = {}
        for (const row of response.keys) next[row.key_id] = row
        setKeyUsage(next)
        setKeyUsageFailed(false)
      })
      .catch(() => {
        if (!cancelled) setKeyUsageFailed(true)
      })
    return () => {
      cancelled = true
    }
  }, [clientKeys.length, reloadTick])

  // A tab that comes back reads the window again: events may have been missed while it was hidden.
  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState === 'visible') reload()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => document.removeEventListener('visibilitychange', onVisibility)
  }, [reload])

  // A remembered key filter holds only while that key still exists.
  useEffect(() => {
    if (keyFilter !== null && !clientKeys.some((key) => key.id === keyFilter)) setKeyFilter(null)
  }, [keyFilter, clientKeys])

  // ── the readings ──
  // Unfiltered, the request count and cost are the analytics totals (cancelled
  // requests included); with a key selected every figure is that key's own.
  const measures = useMemo<UsageMeasures | null>(() => {
    if (!usage) return null
    if (keyFilter === null) return usage.totals
    return usage.groups.find((group) => group.client_key_id === keyFilter) ?? NO_TRAFFIC
  }, [usage, keyFilter])

  const totals = useMemo(() => {
    if (!stats) return null
    const own = keyFilter === null ? stats : measures ?? NO_TRAFFIC
    return {
      requests: own.requests,
      successful: own.successful,
      costMicros: own.cost_micros,
      tokens: measures ? tokenDetail(measures) : null,
      cacheRate: measures ? cacheReadRate(measures) : null,
    }
  }, [stats, measures, keyFilter])

  const minutes = windowMinutes(period)
  const now = useMemo(() => new Date(), [stats])
  const points = useMemo(
    () => trendPoints({ period, now, analyticsSeries: stats?.series, usageSeries: keySeries, keyId: keyFilter }),
    [period, now, stats, keySeries, keyFilter],
  )

  const tileData = useMemo<TileData>(() => {
    const tokens = totals?.tokens ?? null
    const previous = keyFilter === null && stats?.previous_totals
      ? {
          requests: stats.previous_totals.requests,
          tokens: stats.previous_totals.input_tokens + stats.previous_totals.output_tokens,
          costMicros: stats.previous_totals.cost_micros,
        }
      : null
    const bounds = previousWindow(period, now.getTime())
    return {
      loading: totals === null,
      period,
      requests: totals?.requests ?? 0,
      successful: totals?.successful ?? 0,
      tokens,
      costMicros: totals?.costMicros ?? 0,
      // A rate needs a window length; all time has none, and no rate reads off an empty window.
      rpm: minutes !== null && totals && totals.requests > 0 ? totals.requests / minutes : null,
      tpm: minutes !== null && tokens && tokens.total > 0 ? tokens.total / minutes : null,
      cacheRate: totals?.cacheRate ?? null,
      points,
      bucketMinutes: bucketMinutes(period),
      deltas: compare && previous && stats
        ? {
            requests: changeOf(stats.requests, previous.requests),
            tokens: changeOf(stats.input_tokens + stats.output_tokens, previous.tokens),
            cost: changeOf(stats.cost_micros, previous.costMicros),
          }
        : null,
      previous: previous && bounds ? { ...previous, from: bounds.from, to: bounds.to } : null,
    }
  }, [totals, stats, period, now, points, minutes, compare, keyFilter])

  const isClients = lens === 'clients'
  const ranking = rankings[lens]
  const groups = ranking
    ? rankGroups(ranking, isClients ? 'client' : 'model', {
        folded: t(isClients ? 'dashClientsFolded' : 'dashFolded'),
        unnamed: t(isClients ? 'usageClientUnknown' : 'dashUnnamedModel'),
      })
    : []
  // A ranking failure belongs to the lens it was read for; a lens just switched to is loading, not failed.
  const rankingFailed = failures.ranking && failures.lens === lens
  const panelState = ranking === undefined ? (rankingFailed ? 'error' : 'loading') : 'ready'
  const panelStale = rankingFailed && ranking !== undefined

  const heatDays = useMemo<TokenHeatDay[]>(() => {
    const tokens = new Map(activity.map((day) => [day.time, day.tokens]))
    return heatmapCalendarBuckets(activity, new Date(), ACTIVITY_WEEKS).map((bucket) => ({
      time: bucket.time,
      requests: bucket.requests,
      tokens: tokens.get(bucket.time) ?? 0,
    }))
  }, [activity])

  // Re-evaluated on every render: a key's expiry is a moment in time, not a stored fact.
  const quota = keyUsage ? quotaBoard(clientKeys, keyUsage, Date.now()) : null

  const selectedKey = keyFilter === null ? null : clientKeys.find((key) => key.id === keyFilter) ?? null
  const receipt = useMemo<ReceiptInput | null>(() => {
    if (!totals || !stats) return null
    const keyName = new Map(clientKeys.map((key) => [key.id, key]))
    const keyLines: ReceiptItem[] = (usage?.groups ?? [])
      .filter((group) => (keyFilter === null ? group.client_key_id !== null : group.client_key_id === keyFilter))
      .map((group) => ({
        label: group.key || '—',
        detail: group.client_key_id === null || group.client_key_id === undefined
          ? undefined
          : keyName.get(group.client_key_id)?.token_hint ?? undefined,
        requests: group.requests,
        tokens: group.input_tokens + group.output_tokens,
        costMicros: group.cost_micros,
      }))
    const modelLines: ReceiptItem[] = (rankings.models ?? []).map((group) => ({
      label: group.model || t('dashUnnamedModel'),
      model: group.model,
      requests: group.requests,
      tokens: group.input_tokens + group.output_tokens,
      costMicros: group.cost_micros,
    }))
    // Spend first, then volume; the tail of either list folds into one muted line.
    const fold = (rest: ReceiptItem[], label: string): ReceiptItem[] => (rest.length
      ? [{ label, requests: sum(rest, (line) => line.requests), tokens: sum(rest, (line) => line.tokens), costMicros: sum(rest, (line) => line.costMicros), isMuted: true }]
      : [])
    const keys = rankReceiptLines(keyLines, RECEIPT_KEY_LIMIT)
    const models = rankReceiptLines(modelLines, RECEIPT_MODEL_LIMIT)
    const cost = costCaption(totals.costMicros, totals.requests)
    const costDelta = tileData.deltas?.cost
    return {
      periodLabel: t(analyticsPeriodLabelKey(period)),
      // Every Sepia window runs to the present; all time starts at the first recorded day.
      from: minutes !== null ? now.getTime() - minutes * 60_000 : activity.length ? Date.parse(activity[0].time) : now.getTime(),
      to: null,
      keyLabel: selectedKey ? `${selectedKey.name}${selectedKey.token_hint ? ` (${selectedKey.token_hint})` : ''}` : undefined,
      requests: totals.requests,
      successful: totals.successful,
      failed: Math.max(0, totals.requests - totals.successful),
      costMicros: totals.costMicros,
      costPerRequestMicros: cost.kind === 'per_request' ? cost.perRequestMicros : null,
      latencyMs: keyFilter === null && stats.latency_ms ? stats.latency_ms : null,
      firstByteMs: measures?.avg_first_byte_ms ? measures.avg_first_byte_ms : null,
      costChange: costDelta && costDelta.kind === 'change' ? costDelta.change : null,
      tokens: totals.tokens ?? { total: 0, input: 0, output: 0, reasoning: 0, cacheRead: 0 },
      cacheRate: totals.cacheRate,
      keys: [...keys.top, ...fold(keys.rest, t('dashReceiptOtherKeys', { n: keys.rest.length }))],
      models: [...models.top, ...fold(models.rest, t('dashReceiptOtherModels', { n: models.rest.length }))],
      isItemsUnavailable: !rankings.models,
    }
  }, [totals, stats, usage, rankings.models, clientKeys, keyFilter, selectedKey, period, now, activity, measures, tileData.deltas, t])

  const hasEverTraffic = activity.some((day) => day.requests > 0)
  const quiet = stats !== null && stats.requests === 0 && hasEverTraffic && keyFilter === null
  const emptyEver = stats !== null && stats.requests === 0 && !hasEverTraffic && keyFilter === null

  // ── actions ──
  async function refreshData() {
    setRefreshing(true)
    try {
      await refresh(period, ['providers', 'routes', 'requests', 'analytics'])
      activityAt.current = 0
      reload()
      onNotify(t('metricsRefreshed'))
    } catch (cause) {
      onNotify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setRefreshing(false)
    }
  }

  function finishArranging() {
    const next = draftLayout ?? prefs.layout
    setDraftLayout(null)
    if (next === prefs.layout) return
    updatePrefs({ layout: next })
    onNotify(t('dashArrangeSaved'))
  }

  const keyOptions: DropdownOption[] = [
    { value: 'all', label: t('dashAllKeys') },
    ...clientKeys.map((key) => ({ value: String(key.id), label: key.token_hint ? `${key.name} (${key.token_hint})` : key.name })),
  ]
  const costHidden = layout.some((item) => item.id === 'cost' && item.hidden)
  const toolbar = (
    <div className="ov-toolbar">
      <Dropdown
        label={t('analyticsPeriod')}
        variant="compact"
        className="filter-select ov-toolbar-range"
        icon={<Clock size={15} />}
        value={period}
        options={analyticsPeriods.map((item) => ({ value: item, label: t(analyticsPeriodLabelKey(item)) }))}
        onChange={(value) => updatePrefs({ period: value as AnalyticsPeriod })}
      />
      {clientKeys.length > 0 && (
        <Dropdown
          label={t('dashFilterByKeys')}
          variant="compact"
          className="filter-select ov-toolbar-keys"
          icon={<KeyRound size={15} />}
          value={keyFilter === null ? 'all' : String(keyFilter)}
          options={keyOptions}
          onChange={(value) => setKeyFilter(value === 'all' ? null : Number(value))}
        />
      )}
      {/* All time has no window before it to compare against. */}
      <button
        type="button"
        className={`icon-button ov-tool${compare ? ' is-active' : ''}`}
        aria-pressed={compare}
        aria-label={t(compare ? 'dashCompareOff' : 'dashCompareOn')}
        title={t(compare ? 'dashCompareOff' : 'dashCompareOn')}
        disabled={period === 'all'}
        onClick={() => updatePrefs({ compare: !compare })}
      >
        <ArrowLeftRight size={16} />
      </button>
      {/* With the cost tile hidden, its receipt link moves to the toolbar. */}
      {costHidden && (
        <button type="button" className="icon-button ov-tool" aria-label={t('dashReceiptOpen')} title={t('dashReceiptOpen')} disabled={!stats} onClick={() => setReceiptOpen(true)}>
          <Receipt size={16} />
        </button>
      )}
      <button type="button" className="icon-button ov-tool" aria-label={t('requests')} title={t('requests')} onClick={() => navigate('Requests')}>
        <History size={16} />
      </button>
      <button type="button" className="icon-button ov-tool" aria-label={t('ranking')} title={t('ranking')} onClick={() => navigate('Ranking')}>
        <Trophy size={16} />
      </button>
      <button type="button" className="icon-button ov-tool" aria-label={t('dashArrange')} title={t('dashArrange')} onClick={() => setDraftLayout(layout)}>
        <LayoutGrid size={16} />
      </button>
      <button type="button" className="icon-button ov-tool" aria-label={t('refresh')} title={t('refresh')} disabled={refreshing} onClick={refreshData}>
        <RefreshCw size={15} className={refreshing ? 'spin' : ''} />
      </button>
      <button type="button" className="button primary" onClick={onAdd}>
        <Plus size={15} />
        {t('addProvider')}
      </button>
    </div>
  )
  const arrangeActions = (
    <div className="ov-toolbar">
      <button type="button" className="button secondary" onClick={() => setDraftLayout(DEFAULT_OVERVIEW_LAYOUT)}>
        {t('dashArrangeReset')}
      </button>
      <button type="button" className="button secondary" onClick={() => setDraftLayout(null)}>
        {t('cancel')}
      </button>
      <button type="button" className="button primary" onClick={finishArranging}>
        {t('done')}
      </button>
    </div>
  )

  const hidden = (id: OverviewWidgetId) => layout.some((item) => item.id === id && item.hidden)
  const renderWidget = (id: OverviewWidgetId): ReactNode => {
    switch (id) {
      case 'requests':
      case 'tokens':
      case 'rpm':
      case 'tpm':
      case 'cache_rate':
      case 'cost':
        return <OverviewTile id={id as TileId} data={tileData} onOpenRequests={() => navigate('Requests')} onOpenReceipt={() => setReceiptOpen(true)} />
      case 'model_trend':
        return <OverviewModelTrend hasLensTabs={hidden('model_usage')} />
      case 'model_usage':
        return <OverviewModelUsage hasViewToggle={hidden('model_trend')} onOpenPricing={() => navigate('Pricing')} />
      case 'routing':
        return <OverviewRouting requests={requests} onNavigate={navigate} />
      case 'token_activity':
        return <OverviewTokenHeatmap days={heatDays} />
      case 'credential_quota':
        return (
          <OverviewKeyQuotas
            board={quota}
            hasKeys={clientKeys.length > 0}
            failed={keyUsageFailed}
            onReload={reload}
            onManage={() => navigate('Keys')}
          />
        )
      case 'providers':
        return <OverviewProvidersList providers={providers} stats={stats} period={period} onOpen={() => navigate('Providers')} onAdd={onAdd} />
    }
  }

  const enabledProviders = providers.filter((provider) => provider.enabled).length
  const latency = stats?.latency_ms ? `${Math.round(stats.latency_ms)} ms` : '—'
  const firstByte = measures?.avg_first_byte_ms ? `${Math.round(measures.avg_first_byte_ms)} ms` : '—'

  return (
    <>
      <SectionHeading
        eyebrow={t('overview')}
        title={t('overview')}
        description={t('overviewSubtitle')}
        action={arranging ? arrangeActions : toolbar}
      />
      {arranging && <p className="ov-arrange-hint">{t('dashArrangeHint')}</p>}
      {quiet && (
        <div className="ov-notice" role="status">
          <span>{t('dashQuiet')}</span>
          {period !== '24 hours' && (
            <button type="button" className="button secondary" onClick={() => updatePrefs({ period: '24 hours' })}>
              {t('24h')}
            </button>
          )}
        </div>
      )}
      {stats !== null && (failures.stats || failures.usage) && (
        <div className="ov-notice" role="status">
          <span>{t('dashStale')}</span>
          <button type="button" className="button secondary" onClick={reload}>
            {t('retry')}
          </button>
        </div>
      )}
      {stats === null && failures.stats ? (
        <div className="ov-tile ov-panel-state is-page" role="alert">
          <p>{t('dashErrorTitle')}</p>
          <button type="button" className="button secondary" onClick={reload}>
            {t('retry')}
          </button>
        </div>
      ) : (
        <OverviewModelsProvider
          lens={lens}
          onLensChange={setLens}
          groups={groups}
          rows={rankSeries[lens]}
          points={points}
          state={panelState}
          stale={panelStale}
          reload={reload}
        >
          <OverviewBoard layout={layout} arranging={arranging} renderWidget={renderWidget} onPatch={setDraftLayout} />
        </OverviewModelsProvider>
      )}
      {emptyEver && (
        <div className="ov-tile ov-panel-empty is-page">
          <p>{t('dashEmptyTitle')}</p>
          <span>{t('dashEmptyDesc')}</span>
        </div>
      )}
      <footer className="ov-footnote">
        <span className="ov-footnote-status">
          <StatusDot />
          {t('gatewayOperational')}
          <span aria-hidden="true">·</span>
          {enabledProviders} {t('providersEnabledShort')}
          <span aria-hidden="true">·</span>
          <code className="mono">{endpoint}</code>
          <CopyButton value={endpoint} onCopy={() => onNotify(t('endpointCopied'))} />
        </span>
        <span className="ov-footnote-figures">
          <span>{t('dashWindowMinutes', { n: bucketMinutes(period) })}</span>
          <span>{t('avgLatencyShort')} {latency}</span>
          <span>{t('avgFirstByte')} {firstByte}</span>
        </span>
        {keyFilter !== null && <span className="ov-footnote-note">{t('dashKeyFilteredNote')}</span>}
      </footer>
      {receiptOpen && receipt && (
        <ReceiptBoundary message={t('dashReceiptLoadFailed')} onNotify={onNotify} onClose={() => setReceiptOpen(false)}>
          <Suspense fallback={null}>
            <OverviewReceipt input={receipt} onClose={() => setReceiptOpen(false)} onNotify={onNotify} />
          </Suspense>
        </ReceiptBoundary>
      )}
    </>
  )
}
