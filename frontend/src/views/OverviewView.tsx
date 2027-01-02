// The Overview page: Sepia's port of the Oh-My-CPA dashboard
// (apps/web/src/features/dashboard/DashboardPage.tsx) — its six KPI tiles,
// the model cards, the live routing map, the token activity grid, key quotas
// and the provider list, on one arrangeable board.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { Component, lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { ArrowLeftRight, Clock, History, KeyRound, LayoutGrid, Plus, Receipt, RefreshCw, Trophy } from 'lucide-react'
import { useLiveRead } from '../use-live-read'
import { useTranslation, useWorkspace, type Provider } from '../workspace'
import { gatewayUrl } from '../gateway'
import { api, type ApiActivityResponse, type ApiOverviewAnalytics } from '../api'
import { readCache } from '../read-cache.ts'
import { createKeyTrendTracker, loadOverviewTiers, overviewWindowRequests, sameWindow, updateKeyTrend, utcDay, type KeyTrendState, type OverviewTier, type SettledRead } from '../overview-tiers.ts'
import { CopyButton } from '../components/Provider'
import { SectionHeading, StatusDot } from '../components/UI'
import { Dropdown, type DropdownOption } from '../components/Dropdown'
import { OverviewBoard } from '../components/OverviewBoard'
import { OverviewTile, type TileData, type TileId } from '../components/OverviewTiles'
import { OverviewModelTrend, OverviewModelUsage, OverviewModelsProvider, type ModelLens, type ModelNaming } from '../components/OverviewModels'
import { OverviewKeyQuotas } from '../components/OverviewKeyQuotas'
import { OverviewProvidersList } from '../components/OverviewProvidersList'
import { OverviewRouting } from '../components/OverviewRouting'
import { OverviewTokenHeatmap, type TokenHeatDay } from '../components/OverviewTokenHeatmap'
import type { ReceiptInput, ReceiptItem } from '../components/OverviewReceipt'
import { customRangeError, overviewPeriodGroupKey, overviewPeriodLabelKey, overviewPeriods, periodQuery, type CustomRange, type OverviewPeriod } from '../analytics'
import { heatmapCalendarBuckets } from '../overview-heatmap'
import {
  bucketMinutes,
  changeOf,
  costCaption,
  DEFAULT_OVERVIEW_LAYOUT,
  failedRequests,
  overviewWindowsMatch,
  previousWindow,
  quotaBoard,
  rankGroups,
  rankReceiptLines,
  RECEIPT_KEY_LIMIT,
  RECEIPT_MODEL_LIMIT,
  readOverviewPrefs,
  receiptCostChange,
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
  receiptKeyGroups,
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
/** Event-triggered re-reads start at most this often; manual refresh, window and lens changes start right away. */
const EVENT_RELOAD_FLOOR_MS = 5_000

const sum = (lines: ReceiptItem[], pick: (line: ReceiptItem) => number) => lines.reduce((total, line) => total + pick(line), 0)

export function OverviewView({
  providers,
  navigate,
  onAdd,
  onNotify,
}: {
  providers: Provider[]
  navigate: (page: Page, query?: string) => void
  onAdd: () => void
  onNotify: (message: string) => void
}) {
  const { analytics, analyticsPeriod, clientKeys, requests, refresh, settings, session } = useWorkspace()
  const t = useTranslation()
  const endpoint = gatewayUrl(settings)

  // ── the board's own preferences ──
  const [prefs, setPrefs] = useState<OverviewPrefs>(() => readOverviewPrefs())
  useEffect(() => {
    writeOverviewPrefs(prefs)
  }, [prefs])
  const updatePrefs = useCallback((patch: Partial<OverviewPrefs>) => setPrefs((current) => ({ ...current, ...patch })), [])
  const { period, compare, range } = prefs
  // While arranging, the board shows the draft; nothing is kept until Done.
  const [draftLayout, setDraftLayout] = useState<OverviewLayout | null>(null)
  const arranging = draftLayout !== null
  const layout = draftLayout ?? prefs.layout
  const [keyFilter, setKeyFilter] = useState<number | null>(null)
  // The lens is not stored: the page opens on models, the cards' primary reading.
  const [lens, setLens] = useState<ModelLens>('models')
  // Which name the model lens groups by; likewise not stored.
  const [naming, setNaming] = useState<ModelNaming>('call')
  // The paper is a snapshot of the moment it was opened: later reads (an event
  // refresh, a 15s poll) must neither add charges to an issued receipt nor
  // re-date it, so the opened input is frozen until the modal is closed (#577).
  // Written late (the memo below runs after this point) and read at click time.
  const receiptRef = useRef<ReceiptInput | null>(null)
  const [receiptSnapshot, setReceiptSnapshot] = useState<ReceiptInput | null>(null)
  const openReceipt = useCallback(() => setReceiptSnapshot(receiptRef.current), [])
  const closeReceipt = useCallback(() => setReceiptSnapshot(null), [])
  const [refreshing, setRefreshing] = useState(false)
  // The custom-range form's draft, seeded from the stored range when opened.
  const [rangeDraft, setRangeDraft] = useState<{ from: string; to: string } | null>(null)
  const [rangeError, setRangeError] = useState(false)

  // ── the window's reads ──
  // The page reads its own window: every figure on the board belongs to one
  // period, so none of them may come from a workspace snapshot loaded for
  // another page's period.
  const [reading, setReading] = useState<{
    stats: ApiOverviewAnalytics
    usage: UsageResponse | null
  } | null>(null)
  const stats = reading?.stats ?? null
  const usage = reading?.usage ?? null
  // The key trend reads in its own lane, so it is kept apart from the summary.
  const [keyTrend, setKeyTrend] = useState<KeyTrendState>({ failed: false })
  const [rankings, setRankings] = useState<Partial<Record<'model' | 'upstream_model' | 'client', UsageGroup[]>>>({})
  const [rankSeries, setRankSeries] = useState<Partial<Record<'model' | 'upstream_model' | 'client', UsageSeriesRow[]>>>({})
  const [failures, setFailures] = useState({ stats: false, usage: false, ranking: false, dimension: null as string | null })
  // The workspace snapshot already reads the window's analytics for the
  // sliding period it was last loaded with (the provider table and Trends
  // read it). While the board shows exactly that window and no key filter,
  // its totals come from that read and the board issues no second one.
  // The workspace answer a read refused to reuse: its window had moved on.
  const [staleSnapshot, setStaleSnapshot] = useState<ApiOverviewAnalytics | null>(null)
  const reuseStats = keyFilter === null && analyticsPeriod === period && analytics !== staleSnapshot
  // Only a key trend read for the summary's window belongs on the board.
  const trendMatches = sameWindow(period, stats?.window, keyTrend.window)
  const keySeries = trendMatches ? keyTrend.series : undefined
  const [activity, setActivity] = useState<{ time: string; requests: number; tokens: number }[] | null>(null)
  const activityAt = useRef(0)
  const [activityFailed, setActivityFailed] = useState(false)
  const [reloadTick, setReloadTick] = useState(0)
  const sequence = useRef(0)
  const readWindow = useRef<string | null>(null)
  // The reload tick and lens the previous effect run saw: a run that changed
  // neither was triggered by a workspace event, not by the operator.
  const lastDirect = useRef({ reloadTick: -1, dimension: '' })
  const inFlight = useRef(0)
  const rerun = useRef(false)
  const lastStart = useRef(0)
  const trailingTimer = useRef<number | undefined>(undefined)
  const trends = useMemo(createKeyTrendTracker, [])
  const reload = useCallback(() => {
    trends.invalidate()
    setReloadTick((tick) => tick + 1)
  }, [trends])
  const dimension = lens === 'clients' ? 'client' : naming === 'upstream' ? 'upstream_model' : 'model'

  useEffect(() => {
    // For calendar periods the previous interval ends at this one's UTC start.
    const start = previousWindow(period, Date.now())?.to
    // A rolling workspace snapshot advances on each event. Only a UTC day
    // or bucket change should bypass the event floor for the same selection.
    const bounds = reuseStats ? analytics.window : undefined
    const windowKey = [period, start, range?.from, range?.to, keyFilter, utcDay(bounds?.from), utcDay(bounds?.to), bounds?.bucket_seconds].join('|')
    const windowChanged = readWindow.current !== windowKey
    // A run is event-triggered when neither the window, the lens nor an explicit reload asked for it.
    const eventTriggered =
      !windowChanged &&
      reloadTick === lastDirect.current.reloadTick &&
      dimension === lastDirect.current.dimension
    lastDirect.current = { reloadTick, dimension }
    if (windowChanged) {
      // A new window starts with an empty board: figures read for the period before must not
      // linger under the new period's label while the new read is in flight or after it fails.
      // Invalidate immediately, including a quick switch back before the debounce fires.
      sequence.current += 1
      trends.invalidate()
      readWindow.current = windowKey
      setReading(null)
      // The open receipt belongs to the window that was just cleared. Without
      // this it stayed `open` in state only, and reappeared by itself over the
      // new window as soon as its totals landed — with "details unavailable"
      // and zeroed tokens when the new usage read had failed. The receipt
      // opens only through its gated entry points (#582), so it closes here.
      setReceiptSnapshot(null)
      setKeyTrend({ failed: false })
      setRankings({})
      setRankSeries({})
      // The previous window's failures belong to that window: a new read in
      // flight is loading, not the old error panel.
      setFailures({ stats: false, usage: false, ranking: false, dimension: null })
      setActivityFailed(false)
    }
    const delay = eventTriggered
      ? Math.max(RELOAD_DEBOUNCE_MS, lastStart.current + EVENT_RELOAD_FLOOR_MS - Date.now())
      : RELOAD_DEBOUNCE_MS
    const timer = window.setTimeout(() => {
      // One event-triggered batch at a time: events that arrive while it is read are answered by one more read afterwards.
      if (eventTriggered && inFlight.current > 0) {
        rerun.current = true
        return
      }
      // A batch the window or the operator asked for reads fresh data, so it supersedes any event still waiting for a re-read.
      if (!eventTriggered) rerun.current = false
      const current = ++sequence.current
      lastStart.current = Date.now()
      inFlight.current += 1
      const scope = keyFilter === null ? '' : `&key_id=${keyFilter}`
      const query = `${periodQuery(period, range)}${scope}`
      const readActivity = Date.now() - activityAt.current > ACTIVITY_TTL_MS
      const requestPlan = overviewWindowRequests({ query, dimension, reuseStats, readActivity })
      const trendUrl = requestPlan.requests[2]!
      const trend = trends.begin(period, keyFilter, () => api<UsageSeriesResponse>(trendUrl))
      let summaryWindow: UsageSeriesResponse['window']
      const apply = (tier: OverviewTier, results: readonly SettledRead<unknown>[], fromCache: boolean) => {
        const value = <Value,>(result: SettledRead<unknown>): Value | null =>
          result?.status === 'fulfilled' ? (result.value as Value) : null
        // A failed refresh keeps the last good figures on screen; only a first read that fails has nothing to show.
        if (tier === 'critical') {
          const statsRead = reuseStats ? analytics : value<ApiOverviewAnalytics>(results[0])
          const usageRead = value<UsageResponse>(results[1])
          // Keep totals and details together, including during cache replay and UTC rollovers.
          const aligned = overviewWindowsMatch(period, statsRead?.window, usageRead?.window)
          if (statsRead && aligned) {
            const next = { stats: statsRead, usage: usageRead }
            // Cached or partial answers may fill an empty board, but cannot roll it back.
            setReading((held) => !fromCache && usageRead ? next : held ?? next)
          }
          if (!fromCache) {
            // The key trend is released once the summary's window is known; a trend
            // read for another window is never shown (see `trendMatches`).
            summaryWindow = (reuseStats ? analytics : statsRead)?.window ?? usageRead?.window
            trend.align(summaryWindow)
            if (!aligned && reuseStats) setStaleSnapshot(analytics)
            setFailures((held) => ({ ...held, stats: !statsRead || !aligned, usage: !usageRead }))
          }
          return
        }
        if (tier === 'keyTrend') {
          setKeyTrend((held) => ({
            ...updateKeyTrend(sameWindow(period, held.window, summaryWindow) ? held : { failed: false }, results[2], fromCache),
            window: summaryWindow,
          }))
          return
        }
        if (tier === 'cards') {
          const modelRanking = value<UsageResponse>(results[3])
          const lensTrend = value<UsageSeriesResponse>(results[4])
          const lensRanking = dimension === 'model' ? modelRanking : value<UsageResponse>(results[5])
          if (modelRanking) setRankings((held) => ({ ...held, model: modelRanking.groups }))
          if (lensRanking) setRankings((held) => ({ ...held, [dimension]: lensRanking.groups }))
          if (lensTrend) setRankSeries((held) => ({ ...held, [dimension]: lensTrend.series }))
          if (!fromCache) setFailures((held) => ({ ...held, ranking: !lensRanking || !lensTrend, dimension }))
          return
        }
        if (!readActivity) return
        const activityRead = value<ApiActivityResponse>(results[6])
        if (activityRead) {
          setActivity(activityRead.series.map((point) => ({ time: point.time, requests: point.requests, tokens: point.tokens })))
          // Only a fresh answer keeps the grid from being re-read for a while.
          if (!fromCache) activityAt.current = Date.now()
          setActivityFailed(false)
        } else if (!fromCache) {
          setActivityFailed(true)
        }
      }
      // Answers served earlier (in this tab, or persisted for the aggregate
      // reads) fill each region at once; the network answers then replace
      // them region by region, as each region's own requests settle.
      const requests = new Map(requestPlan.requests.filter((url) => url !== null).map((url) => [url, readCache.beginRequest(url)]))
      loadOverviewTiers<unknown>({
        ...requestPlan,
        isCurrent: (tier) => tier === 'keyTrend'
          ? trend.isCurrent()
          : current === sequence.current && readWindow.current === windowKey,
        cached: (url) => url === trendUrl ? trend.cached((accept) => readCache.get(url, accept)) : readCache.get(url),
        read: (url) => url === trendUrl ? trend.read() : api(url),
        remember: (url, value) => requests.get(url)?.remember(value, true),
        apply,
        tierSettled: (tier) => {
          if (tier !== 'keyTrend') return
          trend.finish()
          // The trend lane is not counted by `settled`, so its request order is released here.
          requests.get(trendUrl)?.finish()
        },
        settled: () => {
          for (const [url, request] of requests) if (url !== trendUrl) request.finish()
          inFlight.current = Math.max(0, inFlight.current - 1)
          if (rerun.current && inFlight.current === 0) {
            rerun.current = false
            window.clearTimeout(trailingTimer.current)
            trailingTimer.current = window.setTimeout(
              () => setReloadTick((tick) => tick + 1),
              Math.max(0, lastStart.current + EVENT_RELOAD_FLOOR_MS - Date.now()),
            )
          }
        },
      })
    }, delay)
    return () => window.clearTimeout(timer)
    // `analytics` is the workspace's own signal: the gateway's event stream bumps it on every change.
  }, [period, range, keyFilter, dimension, analytics, analyticsPeriod, reuseStats, reloadTick, trends])

  useEffect(() => () => {
    trends.invalidate()
    window.clearTimeout(trailingTimer.current)
  }, [trends])

  const quotaRevision = useMemo(() => ({ clientKeys, requests, reloadTick }), [clientKeys, requests, reloadTick])
  const { data: quotas, failed: keyUsageFailed } = useLiveRead<KeyUsageResponse>(
    '/api/v1/keys/usage?period=30%20days', quotaRevision,
  )
  const keyUsage = useMemo(() => {
    if (!quotas) return null
    const next: Record<number, KeyUsageRow> = {}
    for (const row of quotas.keys) next[row.key_id] = row
    return next
  }, [quotas])

  // A tab that comes back reads the window again: events may have been missed while it was hidden.
  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState !== 'visible') return
      // The board keeps its figures: the workspace itself re-reads on
      // visibility and the batch below follows that answer, so a tab that
      // comes back never blanks before the first fresh read lands.
      reload()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => document.removeEventListener('visibilitychange', onVisibility)
  }, [analytics, reload])

  // A remembered key filter holds only while that key still exists.
  useEffect(() => {
    if (keyFilter !== null && !clientKeys.some((key) => key.id === keyFilter)) setKeyFilter(null)
  }, [keyFilter, clientKeys])

  // ── the readings ──
  // Every window figure is the analytics totals' own (cancelled and in-flight
  // arrivals included in requests, with terminal failures broken out excluding
  // them; key filter applied server-side); the usage read adds the token
  // detail and first-byte timing the analytics totals do not carry.
  const measures = useMemo<UsageMeasures | null>(() => usage?.totals ?? null, [usage])

  const totals = useMemo(() => {
    if (!stats) return null
    return {
      requests: stats.requests,
      successful: stats.successful,
      failed: failedRequests(stats),
      costMicros: stats.cost_micros,
      pricedRequests: stats.priced_requests ?? null,
      tokens: measures ? tokenDetail(measures) : null,
      cacheRate: measures ? cacheReadRate(measures) : null,
    }
  }, [stats, measures])

  const now = useMemo(() => new Date(), [stats])
  const windowEcho = stats?.window ?? null
  const minutes = windowMinutes(windowEcho, now.getTime(), stats?.coverage?.first_request_at)
  const points = useMemo(
    () => trendPoints({ period, now, analyticsSeries: stats?.series, usageSeries: keySeries, keyId: keyFilter, window: windowEcho }),
    [period, now, stats, keySeries, keyFilter, windowEcho],
  )

  const tileData = useMemo<TileData>(() => {
    const tokens = totals?.tokens ?? null
    const previous = stats?.previous_totals
      ? {
          requests: stats.previous_totals.requests,
          tokens: stats.previous_totals.input_tokens + stats.previous_totals.output_tokens,
          costMicros: stats.previous_totals.cost_micros,
        }
      : null
    const bounds = previousWindow(period, now.getTime(), windowEcho)
    return {
      loading: totals === null,
      period,
      bucketSeconds: windowEcho?.bucket_seconds,
      requests: totals?.requests ?? 0,
      successful: totals?.successful ?? 0,
      failed: totals?.failed ?? 0,
      tokens,
      costMicros: totals?.costMicros ?? 0,
      pricedRequests: totals?.pricedRequests ?? null,
      // A rate needs a window length; all time spans from the first recorded
      // request (coverage), and no rate reads off an empty window.
      rpm: minutes !== null && totals && totals.requests > 0 ? totals.requests / minutes : null,
      tpm: minutes !== null && tokens && tokens.total > 0 ? tokens.total / minutes : null,
      cacheRate: totals?.cacheRate ?? null,
      points,
      // Leave usage sparklines blank until a series arrives. Request counts
      // and the model ranking already have their own data and time grid.
      usagePoints: keySeries ? points : [],
      bucketMinutes: bucketMinutes(windowEcho),
      deltas: compare && previous && stats
        ? {
            requests: changeOf(stats.requests, previous.requests),
            tokens: changeOf(stats.input_tokens + stats.output_tokens, previous.tokens),
            cost: changeOf(stats.cost_micros, previous.costMicros),
          }
        : null,
      previous: previous && bounds ? { ...previous, from: bounds.from, to: bounds.to } : null,
    }
  }, [totals, stats, period, now, points, keySeries, minutes, compare, windowEcho])

  const isClients = lens === 'clients'
  const ranking = rankings[dimension]
  const groups = ranking
    ? rankGroups(ranking, dimension, {
        folded: t(isClients ? 'dashClientsFolded' : 'dashFolded'),
        unnamed: t(isClients ? 'usageClientUnknown' : 'dashUnnamedModel'),
      })
    : []
  // A ranking failure belongs to the dimension it was read for; one just switched to is loading, not failed.
  const rankingFailed = failures.ranking && failures.dimension === dimension
  const panelState = ranking === undefined ? (rankingFailed ? 'error' : 'loading') : 'ready'
  const panelStale = rankingFailed && ranking !== undefined

  const heatDays = useMemo<TokenHeatDay[]>(() => {
    // Before the first all-time read lands the grid shows its loading state,
    // not a fabricated year of zero days.
    if (activity === null) return []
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
    // Each key line nests its called-model breakdown (the gateway's `models`
    // sub-array); the tail of either list folds into one muted line.
    const fold = (rest: ReceiptItem[], label: string): ReceiptItem[] => (rest.length
      ? [{ label, requests: sum(rest, (line) => line.requests), tokens: sum(rest, (line) => line.tokens), costMicros: sum(rest, (line) => line.costMicros), isMuted: true }]
      : [])
    const keyLines: ReceiptItem[] = receiptKeyGroups(usage?.groups, keyFilter)
      .map((group) => {
        const models = (group.models ?? []).map((entry) => ({
          label: entry.model || t('dashUnnamedModel'),
          model: entry.model,
          requests: entry.requests,
          tokens: entry.input_tokens + entry.output_tokens,
          costMicros: entry.cost_micros,
        }))
        const ranked = rankReceiptLines(models, RECEIPT_MODEL_LIMIT)
        return {
          label: group.client_key_id === null ? t('dashReceiptDeletedKeys') : group.key || '—',
          detail: group.client_key_id === null || group.client_key_id === undefined
            ? undefined
            : keyName.get(group.client_key_id)?.token_hint ?? undefined,
          requests: group.requests,
          tokens: group.input_tokens + group.output_tokens,
          costMicros: group.cost_micros,
          models: [...ranked.top, ...fold(ranked.rest, t('dashReceiptOtherModels', { n: ranked.rest.length }))],
        }
      })
    // Spend first, then volume.
    const keys = rankReceiptLines(keyLines, RECEIPT_KEY_LIMIT)
    const cost = costCaption(totals.costMicros, totals.requests, totals.pricedRequests)
    const costDelta = tileData.deltas?.cost
    const windowFrom = windowEcho?.from
      ? Date.parse(windowEcho.from)
      : stats.coverage?.first_request_at
        ? Date.parse(stats.coverage.first_request_at)
        : now.getTime()
    // A closed calendar/custom window ends at its own bound; open windows run to the present.
    const closed = period === 'custom' || period === 'yesterday' || period === 'last week' || period === 'last month'
    return {
      periodLabel: t(overviewPeriodLabelKey(period)),
      from: windowFrom,
      to: closed && windowEcho?.to ? Date.parse(windowEcho.to) : null,
      keyLabel: selectedKey ? `${selectedKey.name}${selectedKey.token_hint ? ` (${selectedKey.token_hint})` : ''}` : undefined,
      requests: totals.requests,
      successful: totals.successful,
      failed: totals.failed,
      costMicros: totals.costMicros,
      costPerRequestMicros: cost.kind === 'per_request' ? cost.perRequestMicros : null,
      pricedRequests: totals.pricedRequests,
      latencyMs: stats.latency_ms ? stats.latency_ms : null,
      firstByteMs: measures?.avg_first_byte_ms ? measures.avg_first_byte_ms : null,
      // The tile's delta carries three states; the receipt row hides only the
      // "nothing to compare" one. A `new` window (previous cost $0) prints
      // 「新增」, exactly like the tile — it must not collapse to null.
      costChange: receiptCostChange(costDelta),
      tokens: totals.tokens ?? { total: 0, input: 0, output: 0, reasoning: 0, cacheRead: 0 },
      cacheRate: totals.cacheRate,
      keys: [...keys.top, ...fold(keys.rest, t('dashReceiptOtherKeys', { n: keys.rest.length }))],
      isItemsUnavailable: !usage,
    }
  }, [totals, stats, usage, clientKeys, keyFilter, selectedKey, period, now, measures, tileData.deltas, windowEcho, t])
  receiptRef.current = receipt

  const hasEverTraffic = stats?.coverage ? stats.coverage.has_usage : (activity ?? []).some((day) => day.requests > 0)
  const quiet = stats !== null && stats.requests === 0 && hasEverTraffic && keyFilter === null
  const emptyEver = stats !== null && stats.requests === 0 && !hasEverTraffic && keyFilter === null

  // ── actions ──
  async function refreshData() {
    trends.invalidate()
    setRefreshing(true)
    try {
      // The workspace snapshot only knows the sliding periods; a calendar or
      // custom window keeps its last base period there and the board reads its
      // own window above.
      const base = period === 'custom' || !['24 hours', '7 days', '30 days', '90 days', 'all'].includes(period) ? '30 days' : period
      await refresh(base, ['providers', 'routes', 'requests', 'analytics'])
      setActivityFailed(false)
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
        options={overviewPeriods.map((item) => {
          const group = overviewPeriodGroupKey(item)
          return {
            value: item,
            label: t(overviewPeriodLabelKey(item)),
            heading: group ? t(group) : undefined,
            title: item === 'today' || item === 'this week' || item === 'this month' || item === 'custom' ? t('dashCustomHint') : undefined,
          }
        })}
        onChange={(value) => {
          if (value === 'custom') {
            // Opening the form only seeds it with the stored bounds. The period
            // changes when the form is applied, so cancelling keeps the current
            // period even when an earlier custom range was saved.
            // datetime-local cannot carry the stored ISO instant's zone/seconds:
            // seed the UTC wall-clock prefix (toIso reads it back as UTC).
            setRangeDraft({ from: range?.from.slice(0, 16) ?? '', to: range?.to.slice(0, 16) ?? '' })
            setRangeError(false)
            return
          }
          setRangeDraft(null)
          updatePrefs({ period: value as OverviewPeriod })
        }}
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
        <button type="button" className="icon-button ov-tool" aria-label={t('dashReceiptOpen')} title={t('dashReceiptOpen')} disabled={!stats || !usage} onClick={openReceipt}>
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
      <button type="button" className="button primary" disabled={!session?.can_edit} onClick={onAdd}>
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
        return <OverviewTile id={id as TileId} data={tileData} receiptReady={usage !== null} onOpenRequests={() => navigate('Requests')} onOpenReceipt={openReceipt} />
      case 'model_trend':
        return <OverviewModelTrend hasLensTabs={hidden('model_usage')} />
      case 'model_usage':
        return <OverviewModelUsage hasViewToggle={hidden('model_trend')} onOpenPlaza={() => navigate('Plaza')} />
      case 'routing':
        return (
          <OverviewRouting
            onNavigate={(page) => navigate(page === 'Insights?group=client' ? 'Insights' : page, page === 'Insights?group=client' ? 'group=client' : undefined)}
          />
        )
      case 'token_activity':
        return (
          <OverviewTokenHeatmap
            days={heatDays}
            failed={activityFailed}
            onRetry={() => {
              setActivityFailed(false)
              activityAt.current = 0
              reload()
            }}
          />
        )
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
        return <OverviewProvidersList providers={providers} stats={stats} period={period} onOpen={() => navigate('Providers')} onAdd={session?.can_edit ? onAdd : undefined} />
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
      {rangeDraft !== null && (
        <form
          className="ov-range-form"
          onSubmit={(event) => {
            event.preventDefault()
            // datetime-local carries no zone; the board's calendar is UTC.
            const toIso = (value: string) => {
              if (!value) return ''
              const ms = Date.parse(`${value.length === 16 ? `${value}:00` : value}Z`)
              return Number.isFinite(ms) ? new Date(ms).toISOString() : ''
            }
            const candidate: CustomRange = { from: toIso(rangeDraft.from), to: toIso(rangeDraft.to) }
            if (customRangeError(candidate) !== null) {
              setRangeError(true)
              return
            }
            setRangeError(false)
            setRangeDraft(null)
            updatePrefs({ period: 'custom', range: candidate })
          }}
        >
          <label className="ov-range-field">
            <span>{t('dashCustomFrom')}</span>
            <input
              type="datetime-local"
              value={rangeDraft.from}
              onChange={(event) => setRangeDraft((draft) => draft && { ...draft, from: event.target.value })}
            />
          </label>
          <label className="ov-range-field">
            <span>{t('dashCustomTo')}</span>
            <input
              type="datetime-local"
              value={rangeDraft.to}
              onChange={(event) => setRangeDraft((draft) => draft && { ...draft, to: event.target.value })}
            />
          </label>
          <button type="submit" className="button primary">{t('dashCustomApply')}</button>
          <button type="button" className="button secondary" onClick={() => { setRangeDraft(null); setRangeError(false) }}>{t('cancel')}</button>
          <span className="ov-range-hint">{t('dashCustomHint')}</span>
          {rangeError && <span className="ov-range-error" role="alert">{t('dashCustomInvalid')}</span>}
        </form>
      )}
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
      {trendMatches && keyTrend.failed && (
        <div className="ov-notice" role="status">
          <span>{t('dashKeyTrendError')}</span>
          <button type="button" className="button secondary" onClick={reuseStats ? refreshData : reload}>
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
          naming={naming}
          onNamingChange={setNaming}
          groups={groups}
          rows={rankSeries[dimension]}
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
          <span>{t('dashWindowMinutes', { n: bucketMinutes(windowEcho) })}</span>
          <span>{t('avgLatencyShort')} {latency}</span>
          <span>{t('avgFirstByte')} {firstByte}</span>
        </span>
        {keyFilter !== null && <span className="ov-footnote-note">{t('dashKeyFilteredNote')}</span>}
        {stats?.coverage?.details_pruned_through && (
          <span className="ov-footnote-note">{t('detailsPrunedNote')}</span>
        )}
      </footer>
      {receiptSnapshot && (
        <ReceiptBoundary message={t('dashReceiptLoadFailed')} onNotify={onNotify} onClose={closeReceipt}>
          <Suspense fallback={null}>
            <OverviewReceipt input={receiptSnapshot} onClose={closeReceipt} onNotify={onNotify} />
          </Suspense>
        </ReceiptBoundary>
      )}
    </>
  )
}
