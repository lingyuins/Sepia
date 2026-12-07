/**
 * The Overview "Live routing" panel's pure logic: a port of Oh-My-CPA's
 * apps/web/src/features/dashboard/components/routing/routingLayout.ts and the
 * pure parts of shared/types/usageRouting.ts and routingPackets.ts.
 *
 * The gateway's `GET /api/v1/usage/routing` records one row per request with
 * its full attempt chain; `routingRecordsOf` adapts that wire shape into the
 * map's records, keeping every hop so a failover draws each provider it tried.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

import { clientFamily, type LiveUsageGroup, type RoutingRecordWire } from './usage.ts'
import { isActiveStatus, isKnownStatus } from './status.ts'

export type RoutingAttempt = {
  /** The provider's display name; empty when the hop named none. */
  provider: string
  providerId: number | null
  providerKeyId: number | null
  status: string
  latencyMs: number
}

export type RoutingRecord = {
  id: string
  createdAt: string
  model: string
  requestedModel: string
  provider: string
  route: string
  status: string
  latencyMs: number
  key: string
  /** The client program's display family (Claude Code, Codex…); empty when the row carries no User-Agent. */
  client: string
  /** The raw User-Agent, kept for the card's tooltip. */
  userAgent: string
  /** Every upstream hop, in order; the last successful one is `provider`. */
  attempts: RoutingAttempt[]
}

/** Adapts the wire records: provider ids resolve to names through the workspace list. */
export function routingRecordsOf(
  wire: readonly RoutingRecordWire[],
  providerName: (id: number) => string,
): RoutingRecord[] {
  return wire.map((record) => {
    const attempts = record.attempts.map((attempt) => ({
      provider: attempt.provider_id !== null ? providerName(attempt.provider_id) : '',
      providerId: attempt.provider_id,
      providerKeyId: attempt.provider_key_id,
      status: attempt.status,
      latencyMs: attempt.latency_ms,
    }))
    const served = [...attempts].reverse().find((attempt) => attempt.status === 'success' || attempt.status === 'streaming')
    return {
      id: record.request_id,
      createdAt: record.created_at,
      model: record.model,
      requestedModel: record.model,
      provider: served?.provider ?? '',
      route: record.route ?? '',
      status: record.status,
      latencyMs: record.latency_ms,
      key: record.key_name,
      client: clientFamily(record.user_agent),
      userAgent: record.user_agent ?? '',
      attempts,
    }
  })
}

/** The rolling minute the map draws: a row belongs to the minute it finished in. */
export const ROUTING_WINDOW_MS = 60_000
/** A caller with no recognisable agent and no named key is one anonymous client. */
export const UNKNOWN_CLIENT = '—'
/** The one target that stands for failures no provider answered. */
export const FAILED_TARGET_ID = 'target:failed'

export function isRoutingFailure(status: string): boolean {
  return isKnownStatus(status) && status !== 'success' && !isActiveStatus(status)
}

/** `createdAt` plus its own latency: the moment the row is done, whenever it started. */
export function finishedAt(record: Pick<RoutingRecord, 'createdAt' | 'latencyMs'>): number {
  const started = Date.parse(record.createdAt)
  if (!Number.isFinite(started)) return Number.NaN
  return started + Math.max(0, record.latencyMs || 0)
}

/** The rows still inside the window at `nowMs`, in the order given. */
export function liveRoutingRecords(
  records: readonly RoutingRecord[],
  nowMs: number,
): RoutingRecord[] {
  const from = nowMs - ROUTING_WINDOW_MS
  return records.filter((record) => {
    const finished = finishedAt(record)
    return Number.isFinite(finished) && finished >= from
  })
}

/**
 * The delay until the earliest record leaves the window; `null` when nothing is
 * waiting to expire. Close expirations are coalesced into 250ms buckets so a
 * burst ages out together instead of re-rendering once per row.
 */
export function nextRoutingExpiryDelayMs(
  records: readonly RoutingRecord[],
  nowMs: number,
): number | null {
  let earliest = Infinity
  for (const record of records) {
    const finished = finishedAt(record)
    if (!Number.isFinite(finished)) continue
    const expiresAt = finished + ROUTING_WINDOW_MS
    if (expiresAt > nowMs && expiresAt < earliest) earliest = expiresAt
  }
  if (!Number.isFinite(earliest)) return null
  return Math.max(250, Math.ceil(earliest - nowMs) + 25)
}

export type RoutingStage = 'client' | 'model' | 'target'

export type RoutingNode = {
  id: string
  stage: RoutingStage
  /** The card's title: a client agent (or key name), a called model, a provider — or nothing for the failed node. */
  name: string
  /** A model's route slug, a client's raw User-Agent; empty elsewhere. */
  meta: string
  /** Requests that finished in the window (one row is one request). */
  count: number
  /** Unsuccessful terminal requests on this node. */
  failures: number
  lastAtMs: number
  /** The failed target that stands for failures without a provider (its label is i18n). */
  isFailedTarget?: boolean
}

/** A link between two drawn nodes of neighbouring stages and the traffic it carried. */
export type RoutingEdge = {
  id: string
  from: string
  to: string
  count: number
  /** Unsuccessful terminal requests on this link. */
  failures: number
}

export type RoutingTopology = {
  clients: RoutingNode[]
  models: RoutingNode[]
  targets: RoutingNode[]
  edges: RoutingEdge[]
  requests: number
  attempts: number
  /** Nodes past the drawn limit, per stage. */
  hidden: Record<RoutingStage, number>
}

/** Four nodes a column: the plane is sized for the tallest arrangement of four. */
export const MAX_DRAWN_PER_STAGE = 4

/** A link's key; the endpoints are JSON-encoded together so the key never splits them. */
export function edgeIdOf(from: string, to: string): string {
  return JSON.stringify([from, to])
}

/**
 * The client column groups by AGENT (OMCP parity): every key a coding agent
 * called through folds into one card. A row without a recognisable User-Agent
 * falls back to its key name, so pre-migration traffic still reads.
 */
export function clientLabelOf(record: Pick<RoutingRecord, 'client' | 'key'>): string {
  return record.client?.trim() || record.key?.trim() || UNKNOWN_CLIENT
}

export function clientNodeId(record: Pick<RoutingRecord, 'client' | 'key'>): string {
  return `client:${clientLabelOf(record)}`
}

/** The model a caller named: the requested alias, else the model that answered. */
export function callModelOf(record: Pick<RoutingRecord, 'model' | 'requestedModel'>): string {
  return record.requestedModel?.trim() || record.model?.trim() || UNKNOWN_CLIENT
}

export function modelNodeId(record: Pick<RoutingRecord, 'model' | 'requestedModel'>): string {
  return `model:${callModelOf(record)}`
}

/** The provider a row named, or the single failed node for a failure no provider answered. */
export function targetNodeId(
  record: Pick<RoutingRecord, 'provider' | 'status'>,
): string | undefined {
  if (record.provider) return `provider:${record.provider}`
  return isRoutingFailure(record.status) ? FAILED_TARGET_ID : undefined
}

function nameOf(node: RoutingNode): string {
  return `${node.name}\u0000${node.id}`
}

/**
 * Orders the three columns so links cross as little as they can: the barycentre
 * heuristic over unweighted links, down the map and back up, twice, then one
 * last downward pass. Ties keep name order, so the result is stable.
 */
export function orderColumns(
  columns: RoutingNode[][],
  edges: readonly RoutingEdge[],
): RoutingNode[][] {
  const neighbours = new Map<string, string[]>()
  const link = (id: string, other: string) => {
    const list = neighbours.get(id)
    if (list) list.push(other)
    else neighbours.set(id, [other])
  }
  for (const edge of edges) {
    link(edge.from, edge.to)
    link(edge.to, edge.from)
  }
  const ordered = columns.map((column) =>
    [...column].sort((left, right) => nameOf(left).localeCompare(nameOf(right))),
  )
  const sortBy = (column: RoutingNode[], reference: RoutingNode[]) => {
    const position = new Map(reference.map((node, index) => [node.id, index]))
    const current = new Map(column.map((node, index) => [node.id, index]))
    const centre = (node: RoutingNode) => {
      const linked = (neighbours.get(node.id) ?? []).filter((id) => position.has(id))
      if (linked.length === 0) return current.get(node.id)!
      return linked.reduce((sum, id) => sum + position.get(id)!, 0) / linked.length
    }
    const centres = new Map(column.map((node) => [node.id, centre(node)]))
    column.sort(
      (left, right) =>
        centres.get(left.id)! - centres.get(right.id)! ||
        current.get(left.id)! - current.get(right.id)!,
    )
  }
  for (let sweep = 0; sweep < 2; sweep++) {
    for (let index = 1; index < ordered.length; index++) sortBy(ordered[index], ordered[index - 1])
    for (let index = ordered.length - 2; index >= 0; index--) sortBy(ordered[index], ordered[index + 1])
  }
  for (let index = 1; index < ordered.length; index++) sortBy(ordered[index], ordered[index - 1])
  return ordered
}

/** One request's hops as the map draws them: every tried provider, else the single failed node. */
export function recordHops(record: RoutingRecord): { targetId: string; name: string; failed: boolean; latencyMs: number }[] {
  if (record.attempts.length > 0) {
    return record.attempts.map((attempt) => ({
      targetId: attempt.provider ? `provider:${attempt.provider}` : FAILED_TARGET_ID,
      name: attempt.provider,
      failed: attempt.status !== 'success' && attempt.status !== 'streaming',
      latencyMs: attempt.latencyMs,
    }))
  }
  const targetId = targetNodeId(record)
  if (!targetId) return []
  return [{ targetId, name: record.provider, failed: isRoutingFailure(record.status), latencyMs: record.latencyMs }]
}

/**
 * Builds the map from the window's rows: who called, what they named, and
 * every provider each request's attempt chain reached. Volume decides only
 * which nodes are drawn when a column holds more than four; a link is drawn
 * between drawn nodes only.
 */
export function buildRoutingTopology(records: readonly RoutingRecord[]): RoutingTopology {
  const clients = new Map<string, RoutingNode>()
  const models = new Map<string, RoutingNode>()
  const targets = new Map<string, RoutingNode>()
  const edgeCounts = new Map<string, RoutingEdge>()

  const tally = (
    nodes: Map<string, RoutingNode>,
    id: string,
    stage: RoutingStage,
    record: RoutingRecord,
    name: string,
    meta: string,
    failed: boolean,
  ) => {
    const finished = finishedAt(record)
    const node = nodes.get(id)
    if (!node) {
      nodes.set(id, {
        id,
        stage,
        name,
        meta,
        count: 1,
        failures: failed ? 1 : 0,
        lastAtMs: finished,
      })
      return
    }
    node.count += 1
    node.failures += failed ? 1 : 0
    // The newest row names the node, as OMCP's newest sample does.
    if (finished > node.lastAtMs) {
      node.name = name
      node.meta = meta
    }
    node.lastAtMs = Math.max(node.lastAtMs, finished)
  }
  const bump = (from: string, to: string, failed: boolean) => {
    const id = edgeIdOf(from, to)
    const edge = edgeCounts.get(id)
    if (edge) {
      edge.count += 1
      edge.failures += failed ? 1 : 0
      return
    }
    edgeCounts.set(id, { id, from, to, count: 1, failures: failed ? 1 : 0 })
  }

  let attempts = 0
  for (const record of records) {
    const failed = isRoutingFailure(record.status)
    const clientId = clientNodeId(record)
    const modelId = modelNodeId(record)
    tally(clients, clientId, 'client', record, clientLabelOf(record), record.userAgent || '', failed)
    tally(models, modelId, 'model', record, callModelOf(record), record.route || '', failed)
    bump(clientId, modelId, failed)
    const hops = recordHops(record)
    attempts += hops.length
    for (const hop of hops) {
      const target = targets.get(hop.targetId)
      if (target && hop.targetId === FAILED_TARGET_ID) target.isFailedTarget = true
      tally(targets, hop.targetId, 'target', record, hop.name, '', hop.failed)
      bump(modelId, hop.targetId, hop.failed)
    }
  }
  const failedNode = targets.get(FAILED_TARGET_ID)
  if (failedNode) failedNode.isFailedTarget = true

  const busiest = (left: RoutingNode, right: RoutingNode) =>
    right.count - left.count || right.lastAtMs - left.lastAtMs
  const drawn = (nodes: Map<string, RoutingNode>) =>
    [...nodes.values()].sort(busiest).slice(0, MAX_DRAWN_PER_STAGE)
  const drawnClients = drawn(clients)
  const drawnModels = drawn(models)
  const drawnTargets = drawn(targets)

  const isDrawn = new Set(
    [...drawnClients, ...drawnModels, ...drawnTargets].map((node) => node.id),
  )
  const edges = [...edgeCounts.values()].filter(
    (edge) => isDrawn.has(edge.from) && isDrawn.has(edge.to),
  )
  const [orderedClients, orderedModels, orderedTargets] = orderColumns(
    [drawnClients, drawnModels, drawnTargets],
    edges,
  )

  return {
    clients: orderedClients,
    models: orderedModels,
    targets: orderedTargets,
    edges,
    requests: records.length,
    attempts,
    hidden: {
      client: clients.size - drawnClients.length,
      model: models.size - drawnModels.length,
      target: targets.size - drawnTargets.length,
    },
  }
}

/* ---- Layout (routingLayout.ts) ---- */

export type RoutingColumn = 'client' | 'model' | 'target'

/** Four cards a column; the plane is sized for the tallest arrangement of four. */
export const MAX_ROUTING_ROWS = 4
/** Below this width the map is a phone's: each card is its mark alone. */
export const COMPACT_MAP_WIDTH = 480

const MAX_CARD_WIDTH = 248
/** The breath above and below the cards, which also holds the outer cards' drift. */
const PAD_Y = 16
/** The clients gather toward the models' centre; the providers spread away from it. */
const CLIENT_FAN = 0.85
const TARGET_FAN = 1.5
/** How far an outer card leans off the model it links to, in rows, before spacing is resolved. */
const CLIENT_LEAN = 0.35
const TARGET_LEAN = 0.45
/** A lane whose ends sit closer than this share of a row reads as a straight rail. */
const MIN_BEND_ROWS = 0.3
/**
 * The outer columns' span, in rows beyond one card. A column of four needs
 * three; the row beyond it lets a full outer column stand off a full stack.
 */
const OUTER_SPAN_ROWS = 4

export function planeInsetFor(width: number): number {
  return width < COMPACT_MAP_WIDTH ? 8 : width < 760 ? 16 : 28
}

export type RoutingMetrics = {
  isCompact: boolean
  cardWidth: number
  cardHeight: number
  /** The mark tile inside a card, inset 4px so its corner is concentric with the card's. */
  tile: number
  /** One row of the lattice: a card and the gap under it. */
  pitch: number
  planeHeight: number
  /** Each column's left edge. */
  columnX: Record<RoutingColumn, number>
}

export function routingMetrics(width: number): RoutingMetrics {
  const isCompact = width < COMPACT_MAP_WIDTH
  const cardHeight = isCompact ? 40 : 48
  const tile = cardHeight - 8
  const pitch = cardHeight + (isCompact ? 10 : 12)
  const inset = planeInsetFor(width)
  const usable = Math.max(0, width - 2 * inset)
  // The lanes need a run between columns to bend in; the cards give way to it first.
  const minRun = width < 760 ? 52 : 88
  const cardWidth = isCompact
    ? cardHeight
    : Math.max(0, Math.min(MAX_CARD_WIDTH, (usable - 2 * minRun) / 3))
  const step = (usable - cardWidth) / 2
  const planeHeight = Math.round(OUTER_SPAN_ROWS * pitch + cardHeight + 2 * PAD_Y)
  return {
    isCompact,
    cardWidth,
    cardHeight,
    tile,
    pitch,
    planeHeight,
    columnX: {
      client: inset,
      model: inset + Math.max(0, step),
      target: inset + Math.max(0, 2 * step),
    },
  }
}

export type RoutingLayoutInput = {
  width: number
  /** Node ids per column, top to bottom; a leaving card holds its place while it fades. */
  columns: Record<RoutingColumn, readonly string[]>
  links: ReadonlyArray<readonly [string, string]>
}

/** Each card's top-left corner inside the plane. */
export type RoutingLayout = Map<string, { x: number; y: number }>

/**
 * Places centres as close to `desired` as they can stand, in the given order,
 * at least `gap` apart and inside [`low`, `high`]: the least-squares answer,
 * found by pooling adjacent violators in gap-adjusted space. A column that
 * cannot fit at `gap` is spread evenly across the bounds.
 */
export function spreadColumn(
  desired: readonly number[],
  gap: number,
  low: number,
  high: number,
): number[] {
  const count = desired.length
  if (count === 0) return []
  if (count > 1 && (count - 1) * gap > high - low) {
    return desired.map((_, index) => low + (index * (high - low)) / (count - 1))
  }
  const top = high - (count - 1) * gap
  const blocks: Array<{ sum: number; size: number }> = []
  desired.forEach((value, index) => {
    blocks.push({ sum: value - index * gap, size: 1 })
    while (blocks.length > 1) {
      const last = blocks[blocks.length - 1]
      const previous = blocks[blocks.length - 2]
      if (previous.sum / previous.size <= last.sum / last.size) break
      previous.sum += last.sum
      previous.size += last.size
      blocks.pop()
    }
  })
  const placed: number[] = []
  for (const block of blocks) {
    const mean = Math.min(top, Math.max(low, block.sum / block.size))
    for (let index = 0; index < block.size; index++) placed.push(mean + placed.length * gap)
  }
  return placed
}

export function computeRoutingLayout({
  width,
  columns,
  links,
}: RoutingLayoutInput): RoutingLayout {
  const metrics = routingMetrics(width)
  const { cardHeight, pitch, planeHeight, columnX } = metrics
  const centre = planeHeight / 2
  const low = PAD_Y + cardHeight / 2
  const high = planeHeight - PAD_Y - cardHeight / 2

  // The fixed centre: the models' compact stack.
  const y = new Map<string, number>()
  columns.model.forEach((id, index) => {
    y.set(id, centre + (index - (columns.model.length - 1) / 2) * pitch)
  })

  const linked = new Map<string, number[]>()
  for (const [from, to] of links) {
    const model = y.has(from) ? from : y.has(to) ? to : undefined
    const other = model === from ? to : from
    if (model === undefined || other === model) continue
    (linked.get(other) ?? linked.set(other, []).get(other)!).push(y.get(model)!)
  }

  const minBend = MIN_BEND_ROWS * pitch
  const place = (ids: readonly string[], fan: number, lean: number, quietSide: 1 | -1) => {
    const anchors = ids.map((id, index) => {
      const ys = linked.get(id)
      return ys && ys.length > 0
        ? ys.reduce((sum, value) => sum + value, 0) / ys.length
        : centre + (index - (ids.length - 1) / 2) * pitch
    })
    const desired = ids.map((_, index) => {
      const anchor = anchors[index]
      const group = anchors
        .map((other, otherIndex) => [other, otherIndex] as const)
        .filter(([other]) => Math.abs(other - anchor) < 0.5)
      const rank = group.findIndex(([, otherIndex]) => otherIndex === index)
      const offset = anchor - centre
      const side = Math.abs(offset) > 0.5 ? Math.sign(offset) : quietSide
      const straddle = (rank - (group.length - 1) / 2) * pitch
      const leanBy = group.length % 2 === 1 ? side * lean * pitch : 0
      return centre + offset * fan + straddle + leanBy
    })
    // A card level with a model it links to would draw a rail: ask for a bend's
    // distance off it, then solve the column again so neighbours make room.
    const closest = (index: number, value: number) =>
      (linked.get(ids[index]) ?? []).reduce(
        (best, model) => (Math.abs(model - value) < Math.abs(best - value) ? model : best),
        Infinity,
      )
    let placed = spreadColumn(desired, pitch, low, high)
    for (let pass = 0; pass < 6; pass++) {
      let isStraight = false
      placed.forEach((value, index) => {
        const nearest = closest(index, value)
        if (!Number.isFinite(nearest) || Math.abs(nearest - value) >= minBend - 0.5) return
        isStraight = true
        const roomAbove = index === 0 ? value - low : value - placed[index - 1] - pitch
        const roomBelow =
          index === placed.length - 1 ? high - value : placed[index + 1] - value - pitch
        const leaning =
          Math.abs(value - nearest) > 0.5
            ? Math.sign(value - nearest)
            : Math.sign(desired[index] - nearest) || quietSide
        const roomOf = (direction: number) => (direction < 0 ? roomAbove : roomBelow)
        const side =
          roomOf(leaning) >= minBend || roomOf(leaning) >= roomOf(-leaning) ? leaning : -leaning
        desired[index] = nearest + side * minBend * 1.3
      })
      if (!isStraight) break
      placed = spreadColumn(desired, pitch, low, high)
    }
    // A packed column cannot make room card by card: shift it whole, within the
    // plane, to wherever its straightest lane bends the most.
    const leastBend = (values: number[]) =>
      values.reduce(
        (least, value, index) => Math.min(least, Math.abs(closest(index, value) - value)),
        Infinity,
      )
    if (leastBend(placed) < minBend - 0.5) {
      let best = placed
      for (let step = 1; step <= 12; step++) {
        for (const direction of [quietSide, -quietSide]) {
          const shift = (direction * step * pitch) / 12
          if (placed[0] + shift < low - 0.5 || placed[placed.length - 1] + shift > high + 0.5) {
            continue
          }
          const shifted = placed.map((value) => value + shift)
          if (leastBend(shifted) > leastBend(best) + 0.5) best = shifted
        }
      }
      placed = best
    }
    ids.forEach((id, index) => y.set(id, placed[index]))
  }
  // With nothing to lean toward, the clients rise and the providers fall, so a
  // single chain reads as one diagonal sweep rather than a mirrored pair.
  place(columns.client, CLIENT_FAN, CLIENT_LEAN, -1)
  place(columns.target, TARGET_FAN, TARGET_LEAN, 1)

  const layout: RoutingLayout = new Map()
  for (const column of ['client', 'model', 'target'] as const) {
    for (const id of columns[column]) {
      // Whole pixels at rest, so a card's text is never resampled between pixels.
      layout.set(id, {
        x: Math.round(columnX[column]),
        y: Math.round((y.get(id) ?? centre) - cardHeight / 2),
      })
    }
  }
  return layout
}

export type RoutingPoint = { x: number; y: number }

/** A horizontal-tangent S-curve, the old map's lane. */
export function linkCurve(from: RoutingPoint, to: RoutingPoint): string {
  const dx = (to.x - from.x) * 0.5
  return `M ${from.x.toFixed(1)} ${from.y.toFixed(1)} C ${(from.x + dx).toFixed(1)} ${from.y.toFixed(1)}, ${(to.x - dx).toFixed(1)} ${to.y.toFixed(1)}, ${to.x.toFixed(1)} ${to.y.toFixed(1)}`
}

/** The lane from one card's right edge to the next card's left edge, both at mid-height. */
export function laneBetween(
  from: RoutingPoint,
  to: RoutingPoint,
  metrics: Pick<RoutingMetrics, 'cardWidth' | 'cardHeight'>,
): string {
  const half = metrics.cardHeight / 2
  return linkCurve(
    { x: from.x + metrics.cardWidth, y: from.y + half },
    { x: to.x, y: to.y + half },
  )
}

/** The glide's curve: MOTION_ROUTE_PRESENCE.easing in OMCP. */
export const ROUTE_GLIDE_EASING = 'cubic-bezier(0.2, 0, 0, 1)'
/** MOTION_ROUTE_PRESENCE.duration and MOTION_ROUTE_EXIT.duration. */
export const ROUTE_GLIDE_MS = 300
export const ROUTE_EXIT_MS = 200

/** A `cubic-bezier(...)` motion token as a function of progress. */
export function easingOf(easing: string): (progress: number) => number {
  const values = easing.match(/-?\d*\.?\d+/g)?.map(Number)
  if (!values || values.length !== 4) return (progress) => progress
  const [x1, y1, x2, y2] = values
  const at = (a: number, b: number, t: number) =>
    3 * a * t * (1 - t) ** 2 + 3 * b * t ** 2 * (1 - t) + t ** 3
  return (progress) => {
    if (progress <= 0) return 0
    if (progress >= 1) return 1
    // Bisection on t: x(t) rises monotonically for any CSS curve, and twenty
    // halvings land well inside a pixel.
    let low = 0
    let high = 1
    let t = progress
    for (let step = 0; step < 20; step++) {
      t = (low + high) / 2
      if (at(x1, x2, t) < progress) low = t
      else high = t
    }
    return at(y1, y2, t)
  }
}

/* ---- Packets (routingPackets.ts) ---- */

/** At most this many requests replay from one read; the rest are already counted on the cards. */
export const MAX_REPLAYED_ROUTES = 8
/** Requests on the map at once. A burst past it is skipped, never queued. */
export const MAX_LIVE_PACKETS = 16
/** The gap between two requests of one read, so a burst reads as a sequence. */
export const ROUTE_STAGGER_MS = 70
/** A hop between neighbouring columns (MOTION_ROUTE.duration in OMCP). */
export const ROUTE_HOP_MS = 460
export const CLIENT_HOP_MS = Math.round(ROUTE_HOP_MS * 0.85)
/** A refused request returns to the model quicker: nothing is carried back. */
export const REFUSAL_HOP_MS = Math.round(ROUTE_HOP_MS * 0.75)
/** How long a refusal shows at the provider before the request moves on. */
export const REFUSAL_PAUSE_MS = 180

export function holdFor(latencyMs: number): number {
  return Math.round(Math.min(480, Math.max(120, (latencyMs || 0) / 20)))
}

/** What a replay reads of a request. */
export type PacketRoute = {
  key: string
  clientId: string
  modelId: string
  attempts: ReadonlyArray<{ targetId: string; failed: boolean; latencyMs: number }>
}

export type PacketTone = 'request' | 'success' | 'failure'

export type PacketStep =
  | { kind: 'dock'; nodeId: string; tone: PacketTone; wash: boolean }
  | { kind: 'hop'; laneKey: string; backward: boolean; tone: PacketTone; durationMs: number }
  | { kind: 'wait'; durationMs: number }

/**
 * The route's trip as an ordered list: out along the lanes, a hold while the
 * provider answers, and back with the verdict. A refusal returns to the model
 * and sets out again for the next provider on the same row's chain.
 */
export function packetSteps(route: PacketRoute): PacketStep[] {
  const steps: PacketStep[] = []
  const home = edgeIdOf(route.clientId, route.modelId)
  steps.push({ kind: 'dock', nodeId: route.clientId, tone: 'request', wash: true })
  steps.push({ kind: 'hop', laneKey: home, backward: false, tone: 'request', durationMs: CLIENT_HOP_MS })
  steps.push({ kind: 'dock', nodeId: route.modelId, tone: 'request', wash: true })
  for (let index = 0; index < route.attempts.length; index++) {
    const attempt = route.attempts[index]
    const edge = edgeIdOf(route.modelId, attempt.targetId)
    steps.push({ kind: 'hop', laneKey: edge, backward: false, tone: 'request', durationMs: ROUTE_HOP_MS })
    steps.push({ kind: 'dock', nodeId: attempt.targetId, tone: 'request', wash: false })
    steps.push({ kind: 'wait', durationMs: holdFor(attempt.latencyMs) })
    const isLast = index === route.attempts.length - 1
    if (attempt.failed) {
      steps.push({ kind: 'dock', nodeId: attempt.targetId, tone: 'failure', wash: true })
      steps.push({ kind: 'wait', durationMs: REFUSAL_PAUSE_MS })
      if (!isLast) {
        steps.push({ kind: 'hop', laneKey: edge, backward: true, tone: 'failure', durationMs: REFUSAL_HOP_MS })
        steps.push({ kind: 'dock', nodeId: route.modelId, tone: 'request', wash: true })
        continue
      }
      steps.push({ kind: 'hop', laneKey: edge, backward: true, tone: 'failure', durationMs: ROUTE_HOP_MS })
      steps.push({ kind: 'dock', nodeId: route.modelId, tone: 'request', wash: true })
      steps.push({ kind: 'hop', laneKey: home, backward: true, tone: 'failure', durationMs: CLIENT_HOP_MS })
      steps.push({ kind: 'dock', nodeId: route.clientId, tone: 'request', wash: true })
      break
    }
    steps.push({ kind: 'dock', nodeId: attempt.targetId, tone: 'success', wash: true })
    steps.push({ kind: 'hop', laneKey: edge, backward: true, tone: 'success', durationMs: ROUTE_HOP_MS })
    steps.push({ kind: 'dock', nodeId: route.modelId, tone: 'request', wash: true })
    steps.push({ kind: 'hop', laneKey: home, backward: true, tone: 'success', durationMs: CLIENT_HOP_MS })
    steps.push({ kind: 'dock', nodeId: route.clientId, tone: 'request', wash: true })
    break
  }
  return steps
}

/**
 * The rows this read brought that the reader saw finish while the panel was
 * shown, oldest first: each replays along its lanes. A row that finished while
 * the page was hidden is already counted on the cards, never replayed late.
 */
export function freshPacketRoutes(
  records: readonly RoutingRecord[],
  previousIds: ReadonlySet<string>,
  finishedSinceMs: number,
): PacketRoute[] {
  const fresh = records
    .filter((record) => !previousIds.has(record.id))
    .map((record) => ({ record, finished: finishedAt(record) }))
    .filter((entry) => Number.isFinite(entry.finished) && entry.finished >= finishedSinceMs)
    .sort((left, right) => left.finished - right.finished)
    .slice(-MAX_REPLAYED_ROUTES)
  return fresh.map(({ record }) => ({
    key: record.id,
    clientId: clientNodeId(record),
    modelId: modelNodeId(record),
    attempts: recordHops(record).map((hop) => ({ targetId: hop.targetId, failed: hop.failed, latencyMs: hop.latencyMs })),
  }))
}

const CUBIC_PATH =
  /^M\s*(-?[\d.]+)[\s,]+(-?[\d.]+)\s*C\s*(-?[\d.]+)[\s,]+(-?[\d.]+)[\s,]+(-?[\d.]+)[\s,]+(-?[\d.]+)[\s,]+(-?[\d.]+)[\s,]+(-?[\d.]+)\s*$/
// Five-point Gauss-Legendre nodes and weights on [0, 1].
const GAUSS_T = [0.046910077, 0.2307653449, 0.5, 0.7692346551, 0.953089923]
const GAUSS_W = [0.1184634425, 0.2393143352, 0.2844444444, 0.2393143352, 0.1184634425]

/**
 * The length of a lane drawn as one cubic Bezier ("M x y C x1 y1 x2 y2 x y"),
 * by quadrature; any other shape returns undefined and is measured by the
 * browser. A lane that bends with a gliding card changes every frame, and
 * `getTotalLength` is far too slow to call that often.
 */
export function cubicLengthOf(d: string): number | undefined {
  const match = CUBIC_PATH.exec(d)
  if (!match) return undefined
  const [x0, y0, x1, y1, x2, y2, x3, y3] = match.slice(1).map(Number)
  let length = 0
  for (let index = 0; index < GAUSS_T.length; index++) {
    const t = GAUSS_T[index]
    const u = 1 - t
    const dx = 3 * u * u * (x1 - x0) + 6 * u * t * (x2 - x1) + 3 * t * t * (x3 - x2)
    const dy = 3 * u * u * (y1 - y0) + 6 * u * t * (y2 - y1) + 3 * t * t * (y3 - y2)
    length += GAUSS_W[index] * Math.hypot(dx, dy)
  }
  return length
}

/* ---- Presence (usePresence.ts) ---- */

export type PresencePhase = 'entering' | 'present' | 'exiting'

export type Presence<T> = {
  key: string
  item: T
  phase: PresencePhase
}

/**
 * Reconciles what is on screen with what should be, so a node or a link can
 * animate out before it is removed. A key that is new enters; one still wanted
 * stays (and takes the newest item); one no longer wanted keeps its last item
 * and exits in the place it was. A key that returns while exiting is present.
 */
export function reconcilePresence<T>(
  previous: readonly Presence<T>[],
  next: readonly T[],
  keyOf: (item: T) => string,
): Presence<T>[] {
  const wanted = new Set(next.map(keyOf))
  const previousKeys = new Set(previous.map((entry) => entry.key))
  const result: Presence<T>[] = next.map((item) => {
    const key = keyOf(item)
    return { key, item, phase: previousKeys.has(key) ? 'present' : 'entering' }
  })
  // An exiting entry goes right after the nearest entry that preceded it and is
  // still on screen, so it leaves from the place the reader saw it.
  previous.forEach((entry, index) => {
    if (wanted.has(entry.key)) return
    let position = 0
    for (let cursor = index - 1; cursor >= 0; cursor--) {
      const found = result.findIndex((other) => other.key === previous[cursor].key)
      if (found >= 0) {
        position = found + 1
        break
      }
    }
    result.splice(position, 0, { key: entry.key, item: entry.item, phase: 'exiting' })
  })
  return result
}

/* ---- Pulse readout ---- */

export type LivePulseGroup = Pick<LiveUsageGroup, 'requests' | 'tokens' | 'tps' | 'input_tokens' | 'cached_tokens'>

export type LivePulse = {
  requests: number
  tokens: number
  tps: number
  /** Total cached input / total input (0..1); null without input. */
  cache: number | null
}

/** The live window's figures, summed; cache hits share the input-only denominator. */
export function routingPulseOf(groups: readonly LivePulseGroup[]): LivePulse {
  let requests = 0
  let tokens = 0
  let tps = 0
  let input = 0
  let cached = 0
  for (const group of groups) {
    requests += group.requests
    tokens += group.tokens
    tps += group.tps
    input += group.input_tokens
    cached += group.cached_tokens
  }
  return { requests, tokens, tps, cache: input > 0 ? cached / input : null }
}
