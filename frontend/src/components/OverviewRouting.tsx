/**
 * The Overview "Live routing" tile: a port of Oh-My-CPA's dashboard routing
 * panel (apps/web/src/features/dashboard/components/routing/RoutingPanel.tsx,
 * RoutingMap.tsx, routingPackets.ts and usePresence.ts).
 *
 * Three columns stand on one plane: the client keys that called, the models
 * they named and the providers that answered. Every request recorded while the
 * reader watches travels its lanes as a short stroke of light and comes back
 * with its verdict. The plane keeps one height whatever the traffic.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import type { CSSProperties, RefObject } from 'react'
import { AlertTriangle, Code, Globe, KeyRound } from 'lucide-react'
import { api } from '../api'
import type { TranslationKey } from '../i18n'
import { ModelAvatar } from '../model-brand'
import { getClientGlyph } from '../client-brand'
import type { LiveUsageResponse, UsageRoutingResponse } from '../usage'
import {
  useLocale,
  useTranslation,
  useWorkspace,
  type Provider,
} from '../workspace'
import {
  MAX_LIVE_PACKETS,
  ROUTE_EXIT_MS,
  ROUTE_GLIDE_EASING,
  ROUTE_GLIDE_MS,
  ROUTE_STAGGER_MS,
  buildRoutingTopology,
  computeRoutingLayout,
  cubicLengthOf,
  easingOf,
  edgeIdOf,
  freshPacketRoutes,
  laneBetween,
  liveRoutingRecords,
  nextRoutingExpiryDelayMs,
  packetSteps,
  reconcilePresence,
  routingMetrics,
  routingPulseOf,
  routingRecordsOf,
  type LivePulse,
  type PacketRoute,
  type PacketTone,
  type Presence,
  type PresencePhase,
  type RoutingEdge,
  type RoutingLayout,
  type RoutingNode,
  type RoutingRecord,
} from '../overview-routing'
import { ProviderMark } from './Provider'
import './overview-routing.css'

const GLIDE_EASE = easingOf(ROUTE_GLIDE_EASING)
/** MOTION_ROUTE_ENTER / MOTION_ROUTE_EXIT. */
const ENTER_MS = 300
const ENTER_EASING = 'cubic-bezier(0.2, 0, 0, 1)'
const EXIT_EASING = 'cubic-bezier(0.4, 0, 1, 1)'
/** A lane arrives once its cards are mostly in. */
const LANE_DELAY_MS = Math.round(ENTER_MS * 0.6)
/** The bright head of a travelling request and the fainter tail behind it, in pixels. */
const PACKET_HEAD_PX = 18
const PACKET_TAIL_PX = 56
const PACKET_LAYER_NS = 'http://www.w3.org/2000/svg'
/** A card catching the light of a docking request, then settling back (MOTION_ROUTE_GLOW). */
const GLOW_MS = 1200
/** A request reaching an outer card lifts it for a breath; models never move. */
const BREATH_LIFT_PX = 2
const BREATH_RISE_MS = 160
const BREATH_MS = 920
const LIVE_POLL_MS = 15_000
const COMPACT_TOKENS = new Intl.NumberFormat('en-US', {
  notation: 'compact',
  maximumFractionDigits: 1,
})

const LABELS: ReadonlyArray<{ key: string; label: TranslationKey }> = [
  { key: 'requests', label: 'dashRoutingPulseRequests' },
  { key: 'tokens', label: 'dashRoutingPulseTokens' },
  { key: 'tps', label: 'dashRoutingPulseTps' },
  { key: 'cache', label: 'dashRoutingPulseCache' },
]

const nodeKey = (node: RoutingNode) => node.id
const edgeKey = (edge: RoutingEdge) => edge.id

export function OverviewRouting(props: {
  /** Card activation: client cards → Insights (client grouping), model cards → 'Routing', provider cards → 'Providers'. */
  onNavigate: (page: 'Routing' | 'Providers' | 'Insights?group=client') => void
}) {
  const { onNavigate } = props
  const t = useTranslation()
  const locale = useLocale()
  const { providers, settings, analytics } = useWorkspace()

  /* ---- The rolling minute's records: the gateway's per-attempt read, polled ---- */

  const [records, setRecords] = useState<RoutingRecord[]>([])
  const [recordsFailed, setRecordsFailed] = useState(false)
  const [cooldowns, setCooldowns] = useState<Map<number, number>>(new Map())
  const providerNames = useMemo(() => new Map(providers.map((provider) => [provider.id, provider.name])), [providers])
  // One retry nonce for BOTH reads: the shared alert's Retry must re-read a
  // failed records lane too, not only the pulse figures.
  const [retryNonce, setRetryNonce] = useState(0)

  useEffect(() => {
    let cancelled = false
    const load = () => {
      if (document.visibilityState !== 'visible') return
      api<UsageRoutingResponse>('/api/v1/usage/routing?window=60')
        .then((response) => {
          if (cancelled) return
          setRecords(routingRecordsOf(response.records, (id) => providerNames.get(id) ?? `#${id}`))
          setCooldowns(new Map(response.cooldowns.map((entry) => [entry.provider_key_id, Date.parse(entry.until)])))
          setRecordsFailed(false)
        })
        .catch(() => {
          if (!cancelled) setRecordsFailed(true)
        })
    }
    load()
    const timer = window.setInterval(load, LIVE_POLL_MS)
    const onVisibility = () => {
      if (document.visibilityState === 'visible') load()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      cancelled = true
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisibility)
    }
    // The gateway's event stream bumps analytics on every finished request: a
    // burst refreshes the map at once instead of waiting for the next poll.
  }, [providerNames, analytics.requests, analytics.successful, retryNonce])

  /* ---- The rolling minute: an exact-expiry clock, nothing while hidden ---- */

  const [nowMs, setNowMs] = useState(() => Date.now())

  useEffect(() => {
    setNowMs(Date.now())
    let timer: number | undefined
    const schedule = () => {
      if (document.visibilityState === 'hidden') return
      const delay = nextRoutingExpiryDelayMs(records, Date.now())
      if (delay === null) return
      timer = window.setTimeout(() => {
        timer = undefined
        setNowMs(Date.now())
        schedule()
      }, delay)
    }
    const onVisibility = () => {
      if (timer !== undefined) window.clearTimeout(timer)
      timer = undefined
      if (document.visibilityState === 'visible') {
        setNowMs(Date.now())
        schedule()
      }
    }
    schedule()
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      if (timer !== undefined) window.clearTimeout(timer)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [records])

  const live = useMemo(() => liveRoutingRecords(records, nowMs), [records, nowMs])
  const topology = useMemo(() => buildRoutingTopology(live), [live])
  const isEmpty = topology.requests === 0

  // A provider card reads as cooling while ANY of the credentials the window's
  // attempts used on it is still inside its cooldown.
  const coolingProviders = useMemo(() => {
    const names = new Set<string>()
    for (const record of live) {
      for (const attempt of record.attempts) {
        if (attempt.providerKeyId === null || !attempt.provider) continue
        const until = cooldowns.get(attempt.providerKeyId)
        if (until !== undefined && until > nowMs) names.add(attempt.provider)
      }
    }
    return names
  }, [live, cooldowns, nowMs])
  const isTargetCooling = (name: string) => coolingProviders.has(name)

  /* ---- The minute's figures (server window, polled) ---- */

  const [pulse, setPulse] = useState<LivePulse | null>(null)
  const [pulseFailed, setPulseFailed] = useState(false)

  useEffect(() => {
    let cancelled = false
    const load = () => {
      // A hidden tab would only burn requests; the next visible tick catches up.
      if (document.visibilityState !== 'visible') return
      api<LiveUsageResponse>('/api/v1/usage/live?window=60')
        .then((response) => {
          if (cancelled) return
          setPulse(routingPulseOf(response.groups))
          setPulseFailed(false)
        })
        .catch(() => {
          if (!cancelled) setPulseFailed(true)
        })
    }
    load()
    const timer = window.setInterval(load, LIVE_POLL_MS)
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [retryNonce])

  const figures = pulse
    ? [
        pulse.requests.toLocaleString(locale),
        COMPACT_TOKENS.format(pulse.tokens),
        pulse.tps.toFixed(1),
        pulse.cache === null ? '—' : `${(pulse.cache * 100).toFixed(1)}%`,
      ]
    : ['—', '—', '—', '—']

  /* ---- Presence: a leaving card or lane fades before it is removed ---- */

  const reducedMotion = settings.reducedMotion
  const exitMs = reducedMotion ? 0 : ROUTE_EXIT_MS
  const clients = usePresence(topology.clients, nodeKey, exitMs)
  const models = usePresence(topology.models, nodeKey, exitMs)
  const targets = usePresence(topology.targets, nodeKey, exitMs)
  const edges = usePresence(topology.edges, edgeKey, exitMs)

  /* ---- Plane measurement and layout ---- */

  const planeRef = useRef<HTMLDivElement>(null)
  const [width, setWidth] = useState(0)

  useLayoutEffect(() => {
    const plane = planeRef.current
    if (!plane) return
    // Measured before the first paint, so a wide plane never paints a phone's height.
    const update = () => setWidth(Math.round(plane.getBoundingClientRect().width))
    update()
    const observer = new ResizeObserver(update)
    observer.observe(plane)
    return () => observer.disconnect()
  }, [])

  const metrics = routingMetrics(width)

  // Only present nodes are laid out; a card fading out holds the place it was seen.
  const layout = useMemo<RoutingLayout>(
    () =>
      computeRoutingLayout({
        width,
        columns: {
          client: presentEntries(clients).map((entry) => entry.key),
          model: presentEntries(models).map((entry) => entry.key),
          target: presentEntries(targets).map((entry) => entry.key),
        },
        links: presentEntries(edges).map((entry) => [entry.item.from, entry.item.to] as const),
      }),
    [width, clients, models, targets, edges],
  )

  /* ---- Elements by key, with stable ref callbacks ---- */

  const cards = useMemo(() => createRegistry<HTMLDivElement>(), [])
  const lanes = useMemo(() => createRegistry<SVGPathElement>(), [])
  const washes = useMemo(() => createRegistry<HTMLElement>(), [])
  const halos = useMemo(() => createRegistry<HTMLElement>(), [])
  const packetLayerRef = useRef<SVGGElement>(null)

  const metricsRef = useRef(metrics)
  metricsRef.current = metrics

  const laneEndsRef = useRef(new Map<string, readonly [string, string]>())
  laneEndsRef.current = new Map(
    edges.map((entry): [string, readonly [string, string]] => [
      entry.key,
      [entry.item.from, entry.item.to],
    ]),
  )

  const exitingIdsRef = useRef(new Set<string>())
  exitingIdsRef.current = new Set(
    [...clients, ...models, ...targets]
      .filter((entry) => entry.phase === 'exiting')
      .map((entry) => entry.key),
  )

  const heldRef = useRef<RoutingLayout>(new Map())
  const resolvePositions = useCallback((base: RoutingLayout): RoutingLayout => {
    const result = new Map(base)
    for (const id of exitingIdsRef.current) {
      if (result.has(id)) continue
      const point = heldRef.current.get(id)
      if (point) result.set(id, point)
    }
    return result
  }, [])

  // Cards and lanes are painted from the same numbers in the same frame, so a
  // card gliding to a new place and the lanes that end on it move together.
  const paint = useCallback(
    (positions: RoutingLayout, base: RoutingLayout) => {
      const shape = metricsRef.current
      for (const [id, element] of cards.entries()) {
        const point = positions.get(id)
        if (!point) continue
        const transform = `translate3d(${point.x.toFixed(2)}px, ${point.y.toFixed(2)}px, 0)`
        if (element.style.transform !== transform) element.style.transform = transform
        // A leaving card whose place a present card now takes goes at once; a
        // fade there would show two cards in one slot.
        const covered =
          !base.has(id) &&
          [...base.values()].some(
            (at) =>
              Math.abs(at.x - point.x) < shape.cardWidth &&
              Math.abs(at.y - point.y) < shape.cardHeight,
          )
        const visibility = covered ? 'hidden' : ''
        if (element.style.visibility !== visibility) element.style.visibility = visibility
      }
      for (const [key, path] of lanes.entries()) {
        const ends = laneEndsRef.current.get(key)
        const from = ends && positions.get(ends[0])
        const to = ends && positions.get(ends[1])
        const d = from && to ? laneBetween(from, to, shape) : ''
        if (path.getAttribute('d') !== d) path.setAttribute('d', d)
      }
    },
    [cards, lanes],
  )

  const layoutRef = useRef<RoutingLayout>(new Map())
  const shownRef = useRef<RoutingLayout>(new Map())
  const frameRef = useRef(0)
  const glideRef = useRef<{ from: RoutingLayout; startedAt: number } | undefined>(undefined)

  const tick = useCallback(() => {
    frameRef.current = 0
    const glide = glideRef.current
    if (!glide) return
    const progress = GLIDE_EASE(
      Math.min(1, (performance.now() - glide.startedAt) / ROUTE_GLIDE_MS),
    )
    const base: RoutingLayout = new Map()
    for (const [id, point] of layoutRef.current) {
      const start = glide.from.get(id) ?? point
      base.set(id, {
        x: start.x + (point.x - start.x) * progress,
        y: start.y + (point.y - start.y) * progress,
      })
    }
    const positions = resolvePositions(base)
    shownRef.current = positions
    paint(positions, layoutRef.current)
    if (progress >= 1) glideRef.current = undefined
    if (glideRef.current) frameRef.current = requestAnimationFrame(tick)
  }, [paint, resolvePositions])

  const kick = useCallback(() => {
    if (!frameRef.current) frameRef.current = requestAnimationFrame(tick)
  }, [tick])

  useLayoutEffect(() => {
    if (!(width > 0)) return
    layoutRef.current = layout
    const from = shownRef.current
    let isMoving = false
    for (const [id, point] of layout) {
      const was = from.get(id)
      if (was && (Math.abs(was.x - point.x) > 0.5 || Math.abs(was.y - point.y) > 0.5)) {
        isMoving = true
        break
      }
    }
    if (isMoving && !reducedMotion) {
      const start: RoutingLayout = new Map()
      for (const [id, point] of layout) start.set(id, from.get(id) ?? point)
      glideRef.current = { from: start, startedAt: performance.now() }
      shownRef.current = resolvePositions(start)
      paint(shownRef.current, layout)
      kick()
    } else {
      glideRef.current = undefined
      shownRef.current = resolvePositions(layout)
      paint(shownRef.current, layout)
    }
    const alive = new Set([...clients, ...models, ...targets].map((entry) => entry.key))
    for (const id of [...heldRef.current.keys()]) if (!alive.has(id)) heldRef.current.delete(id)
    for (const [id, point] of layout) heldRef.current.set(id, point)
  }, [layout, width, reducedMotion, paint, resolvePositions, kick, clients, models, targets])

  // Hidden or with motion reduced, anything still moving lands where it rests.
  useEffect(() => {
    if (!reducedMotion) return
    cancelAnimationFrame(frameRef.current)
    frameRef.current = 0
    glideRef.current = undefined
    if (layoutRef.current.size > 0) paint(layoutRef.current, layoutRef.current)
  }, [reducedMotion, paint])

  useEffect(
    () => () => {
      cancelAnimationFrame(frameRef.current)
      frameRef.current = 0
    },
    [],
  )

  /* ---- A card breathes when a request docks on it ---- */

  const reducedMotionRef = useRef(reducedMotion)
  reducedMotionRef.current = reducedMotion
  const modelIdsRef = useRef(new Set<string>())
  modelIdsRef.current = new Set(topology.models.map((node) => node.id))
  const breathsRef = useRef(new Map<string, Animation>())

  const breathe = useCallback(
    (nodeId: string) => {
      if (reducedMotionRef.current || modelIdsRef.current.has(nodeId)) return
      const element = cards.get(nodeId)
      if (!element || typeof element.animate !== 'function') return
      const breaths = breathsRef.current
      if (breaths.has(nodeId)) return
      const animation = element.animate(
        [
          { translate: '0 0', easing: 'cubic-bezier(0, 0, 0.4, 1)' },
          {
            translate: `0 ${-BREATH_LIFT_PX}px`,
            offset: BREATH_RISE_MS / BREATH_MS,
            easing: 'cubic-bezier(0.2, 0, 0, 1)',
          },
          { translate: '0 0' },
        ],
        { duration: BREATH_MS, composite: 'add' },
      )
      breaths.set(nodeId, animation)
      const settle = () => {
        if (breaths.get(nodeId) === animation) breaths.delete(nodeId)
      }
      animation.finished.then(settle, settle)
    },
    [cards],
  )

  useEffect(
    () => () => {
      for (const animation of breathsRef.current.values()) animation.cancel()
      breathsRef.current.clear()
    },
    [],
  )

  /* ---- Travelling requests ---- */

  const playerRef = useRef<PacketPlayer | undefined>(undefined)

  useEffect(() => {
    const player = createPacketPlayer({
      layer: () => packetLayerRef.current,
      path: lanes.get,
      wash: washes.get,
      halo: halos.get,
      onDock: breathe,
      isReducedMotion: () => reducedMotionRef.current,
    })
    playerRef.current = player
    return () => {
      player.dispose()
      playerRef.current = undefined
    }
  }, [lanes, washes, halos, breathe])

  const previousIdsRef = useRef<Set<string> | null>(null)
  if (previousIdsRef.current === null) {
    previousIdsRef.current = new Set(records.map((record) => record.id))
  }
  const shownSinceRef = useRef<number>(
    typeof document !== 'undefined' && document.visibilityState === 'visible'
      ? Date.now()
      : Infinity,
  )

  useEffect(() => {
    const onChange = () => {
      shownSinceRef.current = document.visibilityState === 'visible' ? Date.now() : Infinity
    }
    document.addEventListener('visibilitychange', onChange)
    return () => document.removeEventListener('visibilitychange', onChange)
  }, [])

  useEffect(() => {
    const previousIds = previousIdsRef.current ?? new Set<string>()
    previousIdsRef.current = new Set(records.map((record) => record.id))
    if (document.visibilityState !== 'visible' || reducedMotionRef.current) return
    const routes = freshPacketRoutes(records, previousIds, shownSinceRef.current)
    if (routes.length > 0) playerRef.current?.play(routes)
  }, [records])

  /* ---- Render ---- */

  const isDark = document.documentElement.dataset.theme !== 'light'
  const columns = [
    { stage: 'client' as const, key: 'clients' as const, label: 'dashRoutingClients' as const, entries: clients },
    { stage: 'model' as const, key: 'models' as const, label: 'dashRoutingModels' as const, entries: models },
    { stage: 'target' as const, key: 'targets' as const, label: 'dashRoutingTargets' as const, entries: targets },
  ]

  return (
    <section className="ov-route" aria-label={t('liveRouting')}>
      <div className="ov-route-head">
        <span className="ov-route-title">
          <span className="ov-route-label">{t('liveRouting')}</span>
          <span className="ov-route-live" title={t('dashRoutingLiveTip')}>
            <span className="ov-route-live-dot" aria-hidden="true" />
            {t('dashRoutingLive')}
          </span>
        </span>
        <dl className="ov-route-pulse" aria-label={t('dashRoutingPulseWindow')}>
          {LABELS.map((stat, index) => (
            <div key={stat.key} className="ov-route-pulse-stat">
              <dt className="ov-route-pulse-label">{t(stat.label)}</dt>
              <dd className="ov-route-figure">{figures[index]}</dd>
            </div>
          ))}
        </dl>
      </div>

      {pulseFailed || recordsFailed ? (
        <div className="ov-route-alert" role="status">
          <AlertTriangle size={14} className="ov-route-alert-icon" aria-hidden="true" />
          <span>{t('dashRoutingLoadError')}</span>
          <button
            type="button"
            className="button secondary ov-route-retry"
            onClick={() => setRetryNonce((value) => value + 1)}
          >
            {t('retry')}
          </button>
        </div>
      ) : null}

      <div
        ref={planeRef}
        className="ov-route-plane"
        data-compact={metrics.isCompact ? '' : undefined}
        style={
          {
            height: metrics.planeHeight,
            '--ov-route-tile': `${metrics.tile}px`,
            '--ov-route-card-w': `${metrics.cardWidth}px`,
            '--ov-route-card-h': `${metrics.cardHeight}px`,
          } as CSSProperties
        }
      >
        {isEmpty ? (
          <div className="ov-route-empty">
            <div className="empty-state compact-empty">
              <strong>{t('dashRoutingEmpty')}</strong>
              <p>{t('dashRoutingEmptyHint')}</p>
            </div>
          </div>
        ) : null}

        {!isEmpty ? (
          <svg className="ov-route-lanes" aria-hidden="true">
            {edges.map(({ key, item, phase }) => (
              <Lane
                key={key}
                phase={phase}
                failed={item.failures > 0}
                reducedMotion={reducedMotion}
                pathRef={lanes.ref(key)}
              />
            ))}
            <g ref={packetLayerRef} />
          </svg>
        ) : null}

        {width > 0 &&
          !isEmpty &&
          columns.map((column) => (
            <div
              key={column.stage}
              role="list"
              aria-label={t(column.label, {
                count: topology[column.key].length + topology.hidden[column.stage],
              })}
            >
              {column.entries.map(({ key, item, phase }) => (
                <RoutingCard
                  key={key}
                  node={item}
                  phase={phase}
                  isCompact={metrics.isCompact}
                  tile={metrics.tile}
                  providers={providers}
                  isDark={isDark}
                  locale={locale}
                  reducedMotion={reducedMotion}
                  cooling={item.stage === 'target' && isTargetCooling(item.name)}
                  onNavigate={onNavigate}
                  cardRef={cards.ref(key)}
                  washRef={washes.ref(key)}
                  haloRef={halos.ref(key)}
                />
              ))}
            </div>
          ))}
      </div>
    </section>
  )
}

/** The opacity an element rests at, from its stylesheet; a fade runs to and from it. */
function restingOpacityOf(element: Element): number {
  const value = Number(getComputedStyle(element).opacity)
  return Number.isFinite(value) ? value : 1
}

/**
 * Fades an element in on mount (after `delayMs`, drifting from `away`) and out
 * when it leaves. The visible end is its own resting opacity, read once when
 * the fade starts, so neither end of the fade snaps. A later policy change
 * stops motion without replaying the entrance.
 */
function usePresenceMotion(
  ref: RefObject<Element | null>,
  phase: PresencePhase,
  delayMs: number,
  away: string,
  reducedMotion: boolean,
) {
  const entranceRef = useRef<Animation | undefined>(undefined)
  useLayoutEffect(() => {
    const element = ref.current
    if (!element || phase !== 'entering' || reducedMotion || typeof element.animate !== 'function') {
      return undefined
    }
    const rest = restingOpacityOf(element)
    entranceRef.current = element.animate(
      [{ opacity: 0, translate: away }, { opacity: rest, translate: '0' }],
      { duration: ENTER_MS, easing: ENTER_EASING, delay: delayMs, fill: 'backwards' },
    )
    return () => entranceRef.current?.cancel()
    // Only a mount enters; a later read that flips the phase never replays it.
  }, [])
  useLayoutEffect(() => {
    if (reducedMotion) entranceRef.current?.cancel()
  }, [reducedMotion])
  useLayoutEffect(() => {
    const element = ref.current
    if (!element || phase !== 'exiting' || reducedMotion || typeof element.animate !== 'function') {
      return undefined
    }
    const animation = element.animate(
      [{ opacity: restingOpacityOf(element), translate: '0' }, { opacity: 0, translate: away }],
      { duration: ROUTE_EXIT_MS, easing: EXIT_EASING, fill: 'forwards' },
    )
    return () => animation.cancel()
  }, [phase, away, reducedMotion, ref])
}

/** One lane of the map; a lane arriving waits until its cards are mostly in. */
function Lane({
  phase,
  failed,
  reducedMotion,
  pathRef,
}: {
  phase: PresencePhase
  failed: boolean
  reducedMotion: boolean
  pathRef: (element: SVGPathElement | null) => void
}) {
  const ref = useRef<SVGPathElement | null>(null)
  const setRef = useCallback(
    (element: SVGPathElement | null) => {
      ref.current = element
      pathRef(element)
    },
    [pathRef],
  )
  usePresenceMotion(ref, phase, LANE_DELAY_MS, '0', reducedMotion)
  return (
    <path
      ref={setRef}
      className="ov-route-lane"
      data-phase={phase}
      data-failed={failed ? '' : undefined}
    />
  )
}

function presentEntries<T>(entries: readonly Presence<T>[]): Presence<T>[] {
  return entries.filter((entry) => entry.phase !== 'exiting')
}

type Registry<T extends Element> = {
  entries: () => IterableIterator<[string, T]>
  get: (key: string) => T | null
  ref: (key: string) => (element: T | null) => void
}

/** Elements registered by key, with ref callbacks that keep their identity across renders. */
function createRegistry<T extends Element>(): Registry<T> {
  const elements = new Map<string, T>()
  const callbacks = new Map<string, (element: T | null) => void>()
  return {
    entries: () => elements.entries(),
    get: (key: string) => elements.get(key) ?? null,
    ref(key: string) {
      let callback = callbacks.get(key)
      if (!callback) {
        callback = (element: T | null) => {
          if (element) {
            elements.set(key, element)
            return
          }
          // A detached card or lane leaves no lookup and no callback behind.
          elements.delete(key)
          callbacks.delete(key)
        }
        callbacks.set(key, callback)
      }
      return callback
    },
  }
}

/**
 * Keeps an item on screen for `exitMs` after it left `items`, marked 'exiting',
 * so it can animate out from the place the reader saw it. Items present when
 * the panel opens paint immediately; only later arrivals and departures animate.
 */
function usePresence<T>(
  items: readonly T[],
  keyOf: (item: T) => string,
  exitMs: number,
): Presence<T>[] {
  const [list, setList] = useState<Presence<T>[]>(() =>
    items.map((item) => ({ key: keyOf(item), item, phase: 'present' })),
  )
  const keyOfRef = useRef(keyOf)
  keyOfRef.current = keyOf
  const isFirstRef = useRef(true)
  useLayoutEffect(() => {
    if (isFirstRef.current) {
      isFirstRef.current = false
      return
    }
    setList((previous) => {
      const next = reconcilePresence(previous, items, keyOfRef.current)
      const isSame =
        next.length === previous.length &&
        next.every(
          (entry, index) =>
            entry.key === previous[index].key &&
            entry.phase === previous[index].phase &&
            entry.item === previous[index].item,
        )
      return isSame ? previous : next
    })
  }, [items])

  const timers = useRef(new Map<string, ReturnType<typeof setTimeout>>()).current
  useEffect(() => {
    if (exitMs === 0) {
      for (const timer of timers.values()) clearTimeout(timer)
      timers.clear()
      setList((previous) =>
        previous.some((entry) => entry.phase === 'exiting')
          ? previous.filter((entry) => entry.phase !== 'exiting')
          : previous,
      )
      return
    }
    const exiting = new Set(
      list.filter((entry) => entry.phase === 'exiting').map((entry) => entry.key),
    )
    for (const key of exiting) {
      if (timers.has(key)) continue
      timers.set(
        key,
        setTimeout(() => {
          timers.delete(key)
          setList((previous) =>
            previous.filter((entry) => entry.key !== key || entry.phase !== 'exiting'),
          )
        }, exitMs),
      )
    }
    // An item that came back before its timer ran is staying.
    for (const [key, timer] of timers) {
      if (exiting.has(key)) continue
      clearTimeout(timer)
      timers.delete(key)
    }
  }, [list, exitMs, timers])
  useEffect(
    () => () => {
      for (const timer of timers.values()) clearTimeout(timer)
      timers.clear()
    },
    [timers],
  )
  return list
}

/* ---- Cards ---- */

function RoutingCard({
  node,
  phase,
  isCompact,
  tile,
  providers,
  isDark,
  locale,
  reducedMotion,
  cooling,
  onNavigate,
  cardRef,
  washRef,
  haloRef,
}: {
  node: RoutingNode
  phase: PresencePhase
  isCompact: boolean
  tile: number
  providers: Provider[]
  isDark: boolean
  locale: string
  reducedMotion: boolean
  /** A credential this provider served with is inside its cooldown. */
  cooling: boolean
  onNavigate: (page: 'Routing' | 'Providers' | 'Insights?group=client') => void
  cardRef: (element: HTMLDivElement | null) => void
  washRef: (element: HTMLElement | null) => void
  haloRef: (element: HTMLElement | null) => void
}) {
  const t = useTranslation()
  const slotRef = useRef<HTMLDivElement | null>(null)
  const setSlotRef = useCallback(
    (element: HTMLDivElement | null) => {
      slotRef.current = element
      cardRef(element)
    },
    [cardRef],
  )
  usePresenceMotion(slotRef, phase, 0, '0 4px', reducedMotion)
  const provider =
    node.stage === 'target' && !node.isFailedTarget
      ? providers.find((item) => item.name === node.name)
      : undefined
  const name = node.isFailedTarget ? t('dashRoutingFailed') : node.name
  const rate = t('dashRoutingRate', { count: node.count.toLocaleString(locale) })
  const failures =
    node.failures > 0
      ? t('dashRoutingFailedCount', { count: node.failures.toLocaleString(locale) })
      : ''
  // Client cards read the agent's traffic on Insights (client dimension);
  // the failed node has no provider page: failures read on the routing board.
  const page = node.stage === 'client' ? 'Insights?group=client' : node.stage === 'model' ? 'Routing' : node.isFailedTarget ? 'Routing' : 'Providers'
  const clientGlyph = node.stage === 'client' ? getClientGlyph(node.name) : undefined

  return (
    <div className="ov-route-slot" role="listitem" data-phase={phase} data-node={node.id} ref={setSlotRef}>
      <button
        type="button"
        className={`ov-route-card${node.isFailedTarget ? ' ov-route-card-danger' : ''}${cooling ? ' is-cooling' : ''}`}
        onClick={() => onNavigate(page)}
        title={
          cooling
            ? t('dashRoutingCooling')
            : node.stage === 'client' && node.meta
              ? node.meta
              : isCompact
                ? `${name} · ${rate}`
                : undefined
        }
      >
        <span ref={haloRef} className="ov-route-halo" aria-hidden="true" />
        <span ref={washRef} className="ov-route-wash" aria-hidden="true" />
        <span className="ov-route-tile" aria-hidden="true">
          {node.stage === 'client' ? (
            clientGlyph ? (
              <svg
                width={Math.round(tile * clientGlyph.scale)}
                height={Math.round(tile * clientGlyph.scale)}
                viewBox="0 0 24 24"
                fill="currentColor"
              >
                {clientGlyph.paths.map((d, index) => (
                  <path key={index} d={d} fillRule="evenodd" clipRule="evenodd" />
                ))}
              </svg>
            ) : node.name === 'Browser' ? (
              <Globe size={Math.round(tile * 0.46)} strokeWidth={1.9} />
            ) : node.name === '—' || node.meta === '' ? (
              <KeyRound size={Math.round(tile * 0.46)} strokeWidth={1.9} />
            ) : (
              <Code size={Math.round(tile * 0.46)} strokeWidth={1.9} />
            )
          ) : node.stage === 'model' ? (
            <ModelAvatar model={node.name} size={tile} isDark={isDark} />
          ) : provider ? (
            <ProviderMark name={provider.name} short={provider.short} color={provider.color} />
          ) : node.isFailedTarget ? (
            <AlertTriangle size={Math.round(tile * 0.42)} strokeWidth={1.9} />
          ) : (
            <span className="ov-route-letter">{node.name.charAt(0).toUpperCase() || '?'}</span>
          )}
        </span>
        <span className="ov-route-text">
          <span className="ov-route-name">{name}</span>
          <span className="ov-route-meta">
            {node.stage === 'model' && node.meta ? (
              <span className="ov-route-tag">{node.meta}</span>
            ) : null}
            <span className="ov-route-meta-text">{rate}</span>
            {failures ? <span className="ov-route-failures">{failures}</span> : null}
            {cooling ? <span className="ov-route-cooling">{t('dashRoutingCooling')}</span> : null}
          </span>
        </span>
      </button>
    </div>
  )
}

/* ---- Travelling requests (routingPackets.ts) ---- */

function easeInOutQuad(progress: number): number {
  return progress < 0.5 ? 2 * progress ** 2 : 1 - (-2 * progress + 2) ** 2 / 2
}

type PacketStage = {
  layer: () => SVGGElement | null
  path: (key: string) => SVGPathElement | null
  wash: (key: string) => HTMLElement | null
  halo: (key: string) => HTMLElement | null
  onDock: (nodeId: string) => void
  isReducedMotion: () => boolean
}

type Flight = {
  strokes: [SVGPathElement, SVGPathElement]
  laneKey: string
  backward: boolean
  startedAt: number
  durationMs: number
  /** The lane `d` the strokes currently carry, and its length. */
  applied: string
  length: number
  resolve: (arrived: boolean) => void
}

type PacketShape = { holder: SVGGElement; strokes: [SVGPathElement, SVGPathElement] }

type PacketPlayer = {
  play: (routes: readonly PacketRoute[]) => void
  dispose: () => void
}

/**
 * The map's travelling requests: a stroke of light leaves the client, reaches
 * the model, travels on to the provider, waits while it answers, and comes back
 * the way it went. What comes back carries the verdict's colour.
 */
function createPacketPlayer(stage: PacketStage): PacketPlayer {
  const flights = new Set<Flight>()
  const timers = new Set<number>()
  const waits = new Map<number, () => void>()
  const holders = new Set<SVGGElement>()
  const animations = new Set<Animation>()
  let frame = 0
  let inFlight = 0
  let disposed = false
  let generation = 0

  const isCurrent = (trip: number) => !disposed && trip === generation
  const isHidden = () =>
    typeof document !== 'undefined' && document.visibilityState === 'hidden'
  const isStill = () => isHidden() || stage.isReducedMotion()

  const animate = (element: HTMLElement, peak: number, easing: string) => {
    if (typeof element.animate !== 'function') return
    const animation = element.animate(
      [{ opacity: 0 }, { opacity: peak, offset: 1 / 6 }, { opacity: 0 }],
      { duration: GLOW_MS, easing },
    )
    animations.add(animation)
    const settle = () => animations.delete(animation)
    animation.finished.then(settle, settle)
  }

  const acknowledge = (nodeId: string, tone: PacketTone, wash: boolean) => {
    stage.onDock(nodeId)
    const halo = stage.halo(nodeId)
    if (halo) animate(halo, 0.85, 'cubic-bezier(0.3, 0, 0.2, 1)')
    if (!wash) return
    const element = stage.wash(nodeId)
    if (!element) return
    element.dataset.tone = tone
    animate(element, 1, 'cubic-bezier(0.3, 0, 0.2, 1)')
  }

  const wait = (ms: number) =>
    new Promise<void>((resolve) => {
      const timer = window.setTimeout(() => {
        waits.delete(timer)
        resolve()
      }, ms)
      waits.set(timer, resolve)
    })

  const tick = () => {
    frame = 0
    const now = performance.now()
    for (const flight of flights) {
      const path = stage.path(flight.laneKey)
      const d = path?.getAttribute('d') ?? ''
      if (!d) {
        flights.delete(flight)
        flight.resolve(false)
        continue
      }
      // The lane only changes while the map glides, so geometry is measured on change.
      if (flight.applied !== d) {
        const length =
          cubicLengthOf(d) ??
          (path && typeof path.getTotalLength === 'function' ? path.getTotalLength() : 0)
        if (!(length > 0)) {
          flights.delete(flight)
          flight.resolve(false)
          continue
        }
        const gap = (length + 2 * PACKET_TAIL_PX).toFixed(1)
        flight.length = length
        flight.strokes[0].setAttribute('d', d)
        flight.strokes[1].setAttribute('d', d)
        flight.strokes[0].style.strokeDasharray = `${PACKET_HEAD_PX} ${gap}`
        flight.strokes[1].style.strokeDasharray = `${PACKET_TAIL_PX} ${gap}`
        flight.applied = d
      }
      const progress = Math.min(1, Math.max(0, (now - flight.startedAt) / flight.durationMs))
      const travelled = easeInOutQuad(progress) * (flight.length + PACKET_TAIL_PX)
      for (let index = 0; index < flight.strokes.length; index++) {
        const dash = index === 0 ? PACKET_HEAD_PX : PACKET_TAIL_PX
        const offset = flight.backward ? travelled - flight.length : dash - travelled
        flight.strokes[index].style.strokeDashoffset = offset.toFixed(1)
      }
      if (progress >= 1) {
        flights.delete(flight)
        flight.resolve(true)
      }
    }
    if (flights.size > 0 && !disposed) frame = requestAnimationFrame(tick)
  }

  const fly = (
    trip: number,
    packet: PacketShape,
    laneKey: string,
    color: string,
    backward: boolean,
    durationMs: number,
  ): Promise<boolean> => {
    if (!isCurrent(trip) || !stage.path(laneKey)) return Promise.resolve(false)
    packet.holder.style.setProperty('--ov-route-packet-color', color)
    return new Promise<boolean>((resolve) => {
      flights.add({
        strokes: packet.strokes,
        laneKey,
        backward,
        startedAt: performance.now(),
        durationMs,
        applied: '',
        length: 0,
        resolve,
      })
      if (!frame) frame = requestAnimationFrame(tick)
    })
  }

  const launch = (): PacketShape | null => {
    const layer = stage.layer()
    if (!layer) return null
    const holder = document.createElementNS(PACKET_LAYER_NS, 'g') as SVGGElement
    holder.setAttribute('class', 'ov-route-packet')
    const head = document.createElementNS(PACKET_LAYER_NS, 'path') as SVGPathElement
    head.setAttribute('class', 'ov-route-packet-head')
    const tail = document.createElementNS(PACKET_LAYER_NS, 'path') as SVGPathElement
    tail.setAttribute('class', 'ov-route-packet-tail')
    holder.append(tail, head)
    layer.appendChild(holder)
    holders.add(holder)
    return { holder, strokes: [head, tail] }
  }

  const replay = async (route: PacketRoute) => {
    const trip = generation
    const packet = launch()
    if (!packet) return
    inFlight++
    try {
      for (const step of packetSteps(route)) {
        if (!isCurrent(trip) || isStill()) return
        if (step.kind === 'dock') {
          acknowledge(step.nodeId, step.tone, step.wash)
        } else if (step.kind === 'wait') {
          await wait(step.durationMs)
        } else {
          const color =
            step.tone === 'success'
              ? 'var(--ov-success)'
              : step.tone === 'failure'
                ? 'var(--ov-danger)'
                : 'var(--ov-route-map-light)'
          const arrived = await fly(
            trip,
            packet,
            step.laneKey,
            color,
            step.backward,
            step.durationMs,
          )
          if (!arrived) return
        }
      }
    } finally {
      inFlight--
      packet.holder.remove()
      holders.delete(packet.holder)
    }
  }

  const halt = () => {
    generation++
    if (frame) cancelAnimationFrame(frame)
    frame = 0
    for (const flight of flights) flight.resolve(false)
    flights.clear()
    for (const timer of timers) window.clearTimeout(timer)
    timers.clear()
    for (const [timer, resolve] of waits) {
      window.clearTimeout(timer)
      resolve()
    }
    waits.clear()
    for (const animation of animations) animation.cancel()
    animations.clear()
    for (const holder of holders) holder.remove()
    holders.clear()
  }

  const onVisibilityChange = () => {
    if (isHidden()) halt()
  }
  if (typeof document !== 'undefined') {
    document.addEventListener('visibilitychange', onVisibilityChange)
  }

  return {
    play(routes: readonly PacketRoute[]) {
      if (disposed || isStill()) return
      // Only a request whose every lane is drawn can make its trip.
      const playable = routes.filter(
        (route) =>
          stage.path(edgeIdOf(route.clientId, route.modelId)) &&
          route.attempts.every((attempt) => stage.path(edgeIdOf(route.modelId, attempt.targetId))),
      )
      playable.forEach((route, index) => {
        const timer = window.setTimeout(() => {
          timers.delete(timer)
          if (disposed || isStill() || inFlight >= MAX_LIVE_PACKETS) return
          void replay(route)
        }, index * ROUTE_STAGGER_MS)
        timers.add(timer)
      })
    },
    dispose() {
      disposed = true
      if (typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', onVisibilityChange)
      }
      halt()
    },
  }
}
