/**
 * Ported from Oh-My-CPA's features/dashboard/components/TokenHeatmap3D.tsx.
 *
 * The lazily loaded isometric renderer for the Overview token-activity heatmap. It occupies
 * the exact rectangle of the 2D grid, starts and ends its tip-over on the grid's own squares
 * (measured from the DOM by the parent), and draws rounded-square prisms with the same
 * square-root ramp as the grid. Theme colours are read back from Sepia's CSS variables when
 * the theme changes, never baked from OMCP's palette.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { createPortal } from 'react-dom'
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { Minus, Plus, RotateCcw } from 'lucide-react'
import { useTranslation } from '../workspace'
import {
  ISO,
  ISO_GROUND_TEXT,
  ISO_LEGEND,
  ISO_RAMP_STEPS,
  ISO_STAGE_PAD,
  ISO_WAVE_MAX_MS,
  buildIsoPrismFrame,
  buildIsoThemeColors,
  clamp,
  clampIsoPan,
  computeIsoCameraForViewport,
  computeIsoNewestCamera,
  computeIsoVisibleWindow,
  createIsoAffine,
  createIsoScreenTransform,
  easeInOutCubic,
  easeOutQuart,
  estimate2dViewportHint,
  invertEaseInOutCubic,
  isoAffineBoxInside,
  isoBarHeight,
  isoCameraEdge,
  isoFlatEndpointFromCamera,
  isoFlatEndpointFromGeometry,
  isoGroundTextMatrix,
  isoPaintOrder,
  isoPickBar,
  isoSettledTransform,
  isoStripPan,
  isoWaveDelay,
  isoWheelZoomFactor,
  lerp,
  projectIsoField,
  resolveIsoMorph,
  rgbaString,
  shadeIsoPrism,
  shadeIsoTile,
  smoothstep,
  zoomIsoAtPoint,
} from '../overview-heat-iso'
import { heatFocusDay, heatMoveFocus, heatRampPosition } from '../overview-heat'
import type { HeatCell, HeatCellState, HeatFlatGeometry, HeatViewportHint, TokenHeatDay } from '../overview-heat'
import type {
  IsoAffine,
  IsoBarGeometry,
  IsoCamera,
  IsoExtent,
  IsoFlatEndpoint,
  IsoPrismColors,
  IsoPrismFrame,
  IsoScreenTransform,
  IsoThemeColors,
  IsoTileColors,
  Rgb255,
} from '../overview-heat-iso'

export type Heat3DTransitionMode = 'entering' | 'idle' | 'exiting'

export type Heat3DActiveAnchor = {
  day: string
  /** CSS pixel coordinates relative to the canvas's top-left corner. */
  x: number
  y: number
  /** True when clicked, tapped, or activated via keyboard to show interactive controls. */
  pinned: boolean
  canvas: HTMLCanvasElement
}

export type OverviewHeatmap3DProps = {
  cells: readonly HeatCell[]
  columns: number
  entries: ReadonlyMap<string, TokenHeatDay>
  rampMax: number
  monthLabels: ReadonlyArray<{ column: number; label: string }>
  formatAriaLabel: (day: string) => string
  canvasLabel: string
  pinnedDay: string | null
  initialViewport: HeatViewportHint | null
  transitionMode: Heat3DTransitionMode
  getFlatGeometry: () => HeatFlatGeometry | null
  reducedMotion: boolean
  onExitComplete?: () => void
  onViewportSync?: (viewport: HeatViewportHint) => void
  onWheelPassThrough?: () => void
  legendHost?: HTMLElement | null
  onUnavailable?: () => void
  onActiveChange: (active: Heat3DActiveAnchor | null) => void
}

const TOUCH_PICK_PADDING_PX = 12
const KEY_TURN_STEP_DEG = 8
const STAGE_EDGE_FADE_PX = 12
const DRAG_SLOP_PX = 5
const CAPTION_PX = 12

interface DragState {
  pointerId: number
  mode: 'pan' | 'rotate'
  lastX: number
  lastY: number
  startX: number
  startY: number
  moved: boolean
  lastAt: number
  pointerType: string
  isRightButton: boolean
}

interface PinchState {
  startDist: number
  startZoom: number
  lastMidX: number
  lastMidY: number
}

interface GradientCache {
  themeRef: IsoThemeColors | null
  prismKey: string
  dimKey: number
  litKey: number
  measured: Array<{ colors: IsoPrismColors; sideGrad: CanvasGradient }>
  empty: { colors: IsoTileColors; sideGrad: CanvasGradient }
}

interface MeasuredMonth {
  column: number
  label: string
  width: number
}

interface FramePaths {
  key: string
  topPath: Path2D
  rimPath: Path2D
  focusPath: Path2D
}

interface LegendLayer {
  ctx: CanvasRenderingContext2D
  width: number
  height: number
  dpr: number
  centers: number[]
  centerY: number
  size: number
  radius: number
  settledTheme: IsoThemeColors | null
}

interface ZoomBounds {
  canZoomIn: boolean
  canZoomOut: boolean
}

interface IsoEngine {
  bars: IsoBarGeometry[]
  barIndexByDay: Map<string, number>
  order: number[]
  columns: number
  extent: IsoExtent | null
  projectedAzimuth: number | null
  projectedTilt: number | null
  restExtent: IsoExtent | null
  flatExtent: IsoExtent | null
  lastPrism: IsoPrismFrame | null
  framePaths: FramePaths | null
  view: IsoScreenTransform
  settledScratch: IsoScreenTransform
  cameraScratch: IsoCamera
  flatEndpoint: IsoFlatEndpoint | null
  flatEndpointSource: HeatFlatGeometry | null
  flatEndpointKey: string
  width: number
  height: number
  dpr: number
  font: string
  months: ReadonlyArray<{ column: number; label: string }>
  measuredMonths: MeasuredMonth[]
  measuredMonthsFont: string
  measuredMonthsSource: ReadonlyArray<{ column: number; label: string }> | null
  fontAscent: number
  fontDescent: number
  textMatrix: IsoAffine
  legend: LegendLayer | null
  themeColors: IsoThemeColors | null
  gradCache: GradientCache
  visible: boolean
  docHidden: boolean
  dirty: boolean
  frame: number
  lastNow: number
  transitionMode: Heat3DTransitionMode
  enterStart: number | null
  enterSpan: number
  enterPending: boolean
  pendingEnterTip: boolean
  hasEnteredOnce: boolean
  tiltMorph: number
  extrudeLevel: number
  exitStart: number | null
  exitFromTilt: number
  exitFromExtrude: number
  extrudeFloor: number
  exitFromTurn: number
  exitFromCamera: IsoCamera
  exitFlatCamera: IsoCamera
  exitReported: boolean
  waveAnchor: number
  waveHalfSpan: number
  zoom: number
  targetZoom: number
  panU: number
  panV: number
  targetPanU: number
  targetPanV: number
  panVelU: number
  panVelV: number
  flatCamera: IsoCamera
  newestCamera: IsoCamera
  hasCameraInitialized: boolean
  hasUserAdjustedCamera: boolean
  initialViewport: HeatViewportHint | null
  cameraHint: HeatViewportHint | null
  active: number
  pinned: number
  source: 'pointer' | 'touch' | 'key' | null
  emittedX: number
  emittedY: number
  dim: number
  turn: number
  velocity: number
  resetting: boolean
  drag: DragState | null
  activePointers: Map<number, { x: number; y: number }>
  pinch: PinchState | null
  gestureStartZoom: number | null
  suppressNextContextMenu: boolean
  canResetReported: boolean
  zoomBoundsReported: ZoomBounds
}

function nowMs(): number {
  return typeof performance !== 'undefined' ? performance.now() : Date.now()
}

function createEmptyEngine(
  initialViewport: HeatViewportHint | null,
  transitionMode: Heat3DTransitionMode,
  reducedMotion: boolean,
): IsoEngine {
  const animateEnter = transitionMode === 'entering' && typeof requestAnimationFrame === 'function' && !reducedMotion
  return {
    bars: [],
    barIndexByDay: new Map(),
    order: [],
    columns: 1,
    extent: null,
    projectedAzimuth: null,
    projectedTilt: null,
    restExtent: null,
    flatExtent: null,
    lastPrism: null,
    framePaths: null,
    view: createIsoScreenTransform(),
    settledScratch: createIsoScreenTransform(),
    cameraScratch: { zoom: ISO.minZoom, panU: 0, panV: 0 },
    flatEndpoint: null,
    flatEndpointSource: null,
    flatEndpointKey: '',
    width: 0,
    height: 0,
    dpr: 1,
    font: `${CAPTION_PX}px sans-serif`,
    months: [],
    measuredMonths: [],
    measuredMonthsFont: '',
    measuredMonthsSource: null,
    fontAscent: CAPTION_PX * 0.8,
    fontDescent: CAPTION_PX * 0.2,
    textMatrix: createIsoAffine(),
    legend: null,
    themeColors: null,
    gradCache: {
      themeRef: null,
      prismKey: '',
      dimKey: -1,
      litKey: -1,
      measured: [],
      empty: { colors: { top: '', left: '', right: '' }, sideGrad: null as unknown as CanvasGradient },
    },
    visible: true,
    docHidden: typeof document !== 'undefined' ? document.visibilityState === 'hidden' : false,
    dirty: false,
    frame: 0,
    lastNow: 0,
    transitionMode,
    enterStart: null,
    enterSpan: ISO.extrudeStartMs + ISO_WAVE_MAX_MS + ISO.growMs,
    enterPending: false,
    pendingEnterTip: animateEnter,
    hasEnteredOnce: animateEnter,
    tiltMorph: animateEnter ? 0 : 1,
    extrudeLevel: animateEnter ? 0 : 1,
    exitStart: null,
    exitFromTilt: 1,
    exitFromExtrude: 1,
    extrudeFloor: 0,
    exitFromTurn: 0,
    exitFromCamera: { zoom: ISO.minZoom, panU: 0, panV: 0 },
    exitFlatCamera: { zoom: ISO.minZoom, panU: 0, panV: 0 },
    exitReported: false,
    waveAnchor: 0,
    waveHalfSpan: 26,
    zoom: ISO.minZoom,
    targetZoom: ISO.minZoom,
    panU: 0,
    panV: 0,
    targetPanU: 0,
    targetPanV: 0,
    panVelU: 0,
    panVelV: 0,
    flatCamera: { zoom: ISO.minZoom, panU: 0, panV: 0 },
    newestCamera: { zoom: ISO.minZoom, panU: 0, panV: 0 },
    hasCameraInitialized: false,
    hasUserAdjustedCamera: false,
    initialViewport,
    cameraHint: null,
    active: -1,
    pinned: -1,
    source: null,
    emittedX: Number.NaN,
    emittedY: Number.NaN,
    dim: 0,
    turn: 0,
    velocity: 0,
    resetting: false,
    drag: null,
    activePointers: new Map(),
    pinch: null,
    gestureStartZoom: null,
    suppressNextContextMenu: false,
    canResetReported: false,
    zoomBoundsReported: { canZoomIn: true, canZoomOut: false },
  }
}

function buildRoundedQuadPath(p: IsoPrismFrame, expand = 1): Path2D {
  const path = new Path2D()
  const s = expand
  path.moveTo(p.b0.x * s, p.b0.y * s)
  path.lineTo(p.a1.x * s, p.a1.y * s)
  path.quadraticCurveTo(p.p1.x * s, p.p1.y * s, p.b1.x * s, p.b1.y * s)
  path.lineTo(p.a2.x * s, p.a2.y * s)
  path.quadraticCurveTo(p.p2.x * s, p.p2.y * s, p.b2.x * s, p.b2.y * s)
  path.lineTo(p.a3.x * s, p.a3.y * s)
  path.quadraticCurveTo(p.p3.x * s, p.p3.y * s, p.b3.x * s, p.b3.y * s)
  path.lineTo(p.a0.x * s, p.a0.y * s)
  path.quadraticCurveTo(p.p0.x * s, p.p0.y * s, p.b0.x * s, p.b0.y * s)
  path.closePath()
  return path
}

function ensureFramePaths(engine: IsoEngine, p: IsoPrismFrame, key: string): FramePaths {
  if (engine.framePaths && engine.framePaths.key === key) return engine.framePaths
  const topPath = buildRoundedQuadPath(p, 1)
  const rimPath = new Path2D()
  rimPath.moveTo(p.b3.x, p.b3.y)
  rimPath.lineTo(p.a0.x, p.a0.y)
  rimPath.quadraticCurveTo(p.p0.x, p.p0.y, p.b0.x, p.b0.y)
  rimPath.lineTo(p.a1.x, p.a1.y)
  const halfExtent = Math.max(Math.abs(p.leftX), Math.abs(p.rightX), 4)
  const focusPath = buildRoundedQuadPath(p, 1 + 2 / halfExtent)
  const next: FramePaths = { key, topPath, rimPath, focusPath }
  engine.framePaths = next
  return next
}

function createBevelGradient(
  ctx: CanvasRenderingContext2D,
  p: IsoPrismFrame,
  left: string,
  mid: string,
  right: string,
): CanvasGradient {
  const grad = ctx.createLinearGradient(p.leftX, 0, p.rightX, 0)
  grad.addColorStop(0, left)
  grad.addColorStop(p.uLeftBevel, left)
  grad.addColorStop(p.uFrontMid, mid)
  grad.addColorStop(p.uRightBevel, right)
  grad.addColorStop(1, right)
  return grad
}

function ensureGradientCache(
  ctx: CanvasRenderingContext2D,
  cache: GradientCache,
  theme: IsoThemeColors,
  p: IsoPrismFrame,
  prismKey: string,
  dim: number,
  lit: number,
): GradientCache {
  const dimKey = Math.round(clamp(dim, 0, 1) * 100)
  const litKey = Math.round(clamp(lit, 0, 1) * 50)
  if (cache.themeRef === theme && cache.prismKey === prismKey && cache.dimKey === dimKey && cache.litKey === litKey) {
    return cache
  }
  const effectiveDim = dimKey / 100
  const effectiveLit = litKey / 50
  const measured: Array<{ colors: IsoPrismColors; sideGrad: CanvasGradient }> = new Array(ISO_RAMP_STEPS + 1)
  for (let step = 0; step <= ISO_RAMP_STEPS; step += 1) {
    const colors = shadeIsoPrism(theme.rampBases[step], theme, effectiveDim, 0, effectiveLit)
    measured[step] = { colors, sideGrad: createBevelGradient(ctx, p, colors.left, colors.mid, colors.right) }
  }
  const emptyColors = shadeIsoTile(theme.emptyBase, theme, effectiveDim, 0)
  cache.themeRef = theme
  cache.prismKey = prismKey
  cache.dimKey = dimKey
  cache.litKey = litKey
  cache.measured = measured
  cache.empty = {
    colors: emptyColors,
    sideGrad: createBevelGradient(ctx, p, emptyColors.left, emptyColors.left, emptyColors.right),
  }
  return cache
}

function drawRoundedShaftLocal(
  ctx: CanvasRenderingContext2D,
  p: IsoPrismFrame,
  heightPx: number,
  fillStyle: string | CanvasGradient,
): void {
  ctx.beginPath()
  ctx.moveTo(p.leftPt.x, p.leftPt.y)
  ctx.lineTo(p.leftPt.x, heightPx + p.leftPt.y)
  ctx.quadraticCurveTo(p.leftCtrl.x, heightPx + p.leftCtrl.y, p.a3.x, heightPx + p.a3.y)
  ctx.lineTo(p.b2.x, heightPx + p.b2.y)
  ctx.quadraticCurveTo(p.p2.x, heightPx + p.p2.y, p.a2.x, heightPx + p.a2.y)
  ctx.lineTo(p.b1.x, heightPx + p.b1.y)
  ctx.quadraticCurveTo(p.rightCtrl.x, heightPx + p.rightCtrl.y, p.rightPt.x, heightPx + p.rightPt.y)
  ctx.lineTo(p.rightPt.x, p.rightPt.y)
  ctx.closePath()
  ctx.fillStyle = fillStyle
  ctx.fill()
}

function stageBox(engine: IsoEngine) {
  const availW = Math.max(1, engine.width - ISO_STAGE_PAD.x * 2)
  const availH = Math.max(1, engine.height - ISO_STAGE_PAD.top - ISO_STAGE_PAD.bottom)
  return { availW, availH, centerX: engine.width / 2, centerY: ISO_STAGE_PAD.top + availH / 2 }
}

function parseCssColor(value: string): Rgb255 | null {
  const rgb = value.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)/i)
  if (rgb) return [Number(rgb[1]), Number(rgb[2]), Number(rgb[3])]
  const srgb = value.match(/color\(srgb\s+([\d.]+)\s+([\d.]+)\s+([\d.]+)/i)
  if (srgb) return [Number(srgb[1]) * 255, Number(srgb[2]) * 255, Number(srgb[3]) * 255]
  const hex = value.match(/^#([0-9a-f]{6})$/i)
  if (hex) {
    const n = Number.parseInt(hex[1], 16)
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255]
  }
  return null
}

/**
 * Resolves Sepia's live CSS variables into the RGB palette the canvas shades with. The
 * variables are applied to a probe element so the browser resolves `var()` and `color-mix()`
 * for us; no OMCP hex value is baked into the component.
 */
function readHeatTheme(): IsoThemeColors {
  const fallbackDark = typeof document !== 'undefined' && document.documentElement.dataset.theme !== 'light'
  const fallback = {
    bg: (fallbackDark ? [15, 21, 24] : [245, 247, 246]) as Rgb255,
    fg: (fallbackDark ? [237, 241, 241] : [20, 31, 34]) as Rgb255,
    fg2: (fallbackDark ? [149, 165, 169] : [70, 90, 94]) as Rgb255,
  }
  if (typeof document === 'undefined') {
    return buildIsoThemeColors({
      isDark: true,
      bg: fallback.bg,
      fg: fallback.fg,
      fg2: fallback.fg2,
      muted: 'rgb(149, 165, 169)',
      shade: [0, 0, 0],
      emptyBase: fallback.bg,
      ramp: Array.from({ length: ISO_RAMP_STEPS + 1 }, () => fallback.fg),
    })
  }
  const root = document.documentElement
  const isDark = root.dataset.theme !== 'light'
  const probe = document.createElement('span')
  probe.style.display = 'none'
  root.appendChild(probe)
  // `color-mix(in oklch, …)` comes back from the browser as `oklch(…)`, which the parser does not
  // read; mixing the result once more in sRGB hands back a plain `color(srgb …)` or `rgb(…)`.
  const read = (value: string, backup: Rgb255): Rgb255 => {
    probe.style.color = `color-mix(in srgb, ${value} 100%, black)`
    return parseCssColor(getComputedStyle(probe).color) ?? backup
  }
  try {
    const bg = read('var(--bg)', fallback.bg)
    const fg = read('var(--ov-ink)', fallback.fg)
    const fg2 = read('var(--ov-ink-2)', fallback.fg2)
    probe.style.color = 'var(--ov-muted)'
    const muted = getComputedStyle(probe).color || 'rgb(149, 165, 169)'
    const shade = isDark ? ([0, 0, 0] as Rgb255) : fg
    const emptyBase = read('var(--ov-heat-zero-recorded)', bg)
    const ramp: Rgb255[] = []
    for (let step = 0; step <= ISO_RAMP_STEPS; step += 1) {
      const quietShare = ((ISO_RAMP_STEPS - step) / ISO_RAMP_STEPS) * 100
      ramp.push(read(`color-mix(in oklch, var(--ov-heat-quiet) ${quietShare}%, var(--ov-heat-busy))`, fg))
    }
    return buildIsoThemeColors({ isDark, bg, fg, fg2, muted, shade, emptyBase, ramp })
  } finally {
    probe.remove()
  }
}

/**
 * Lightweight 2D-canvas isometric view of the token-activity heatmap: rounded-square prisms,
 * the same camera, ramp and month labels as the 2D grid, with keyboard, pointer, wheel and
 * pinch input. Renders only while the document is visible and the stage is on screen.
 */
export default function OverviewHeatmap3D({
  cells,
  columns,
  entries,
  rampMax,
  monthLabels,
  formatAriaLabel,
  canvasLabel,
  pinnedDay,
  initialViewport,
  transitionMode,
  getFlatGeometry,
  reducedMotion,
  onExitComplete,
  onViewportSync,
  onWheelPassThrough,
  legendHost = null,
  onUnavailable,
  onActiveChange,
}: OverviewHeatmap3DProps) {
  const t = useTranslation()
  const stageRef = useRef<HTMLDivElement | null>(null)
  const canvasRef = useRef<HTMLCanvasElement | null>(null)
  const ctxRef = useRef<CanvasRenderingContext2D | null>(null)
  const engineRef = useRef<IsoEngine | null>(null)
  if (engineRef.current === null) {
    engineRef.current = createEmptyEngine(initialViewport, transitionMode, reducedMotion)
  }

  const [canReset, setCanReset] = useState(false)
  const [zoomBounds, setZoomBounds] = useState<ZoomBounds>(() => engineRef.current!.zoomBoundsReported)
  const [liveAnnouncement, setLiveAnnouncement] = useState('')
  const [themeTick, setThemeTick] = useState(0)

  useEffect(() => {
    const observer = new MutationObserver(() => setThemeTick((tick) => tick + 1))
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme', 'data-skin', 'data-accent', 'class'] })
    return () => observer.disconnect()
  }, [])

  const themeColors = useMemo(() => readHeatTheme(), [themeTick])

  const callbacksRef = useRef({
    onActiveChange,
    onExitComplete,
    onUnavailable,
    onViewportSync,
    onWheelPassThrough,
    getFlatGeometry,
    formatAriaLabel,
    cells,
  })
  callbacksRef.current = {
    onActiveChange,
    onExitComplete,
    onUnavailable,
    onViewportSync,
    onWheelPassThrough,
    getFlatGeometry,
    formatAriaLabel,
    cells,
  }

  const canAnimate = useCallback(
    () => typeof requestAnimationFrame === 'function' && !reducedMotion,
    [reducedMotion],
  )

  const cancelPendingFrame = useCallback(() => {
    const engine = engineRef.current!
    if (engine.frame) {
      cancelAnimationFrame(engine.frame)
      engine.frame = 0
      engine.dirty = true
    }
  }, [])

  const isInteractive = useCallback(() => {
    const engine = engineRef.current!
    return engine.transitionMode !== 'exiting'
      && engine.tiltMorph >= 0.999
      && engine.bars.length > 0
      && engine.width > 0
      && engine.height > 0
  }, [])

  const assignWaveDelays = useCallback((engine: IsoEngine, anchor: number, halfSpan: number) => {
    engine.waveAnchor = anchor
    engine.waveHalfSpan = halfSpan
    for (const bar of engine.bars) bar.delay = isoWaveDelay(bar.column, bar.row, anchor, halfSpan)
  }, [])

  const syncCameras = useCallback((engine: IsoEngine) => {
    if (!(engine.width > 0) || !(engine.height > 0) || !engine.restExtent || !engine.flatExtent) return
    const isNarrow = typeof window !== 'undefined' && window.innerWidth <= 900
    const newestCam = computeIsoNewestCamera(
      engine.bars,
      engine.columns,
      engine.width,
      engine.height,
      engine.restExtent,
      isNarrow,
    )
    engine.newestCamera = newestCam

    const hint = engine.initialViewport
    const targetCam = hint && !hint.isPinnedToNewest
      ? computeIsoCameraForViewport(engine.bars, engine.columns, engine.width, engine.height, engine.restExtent, hint)
      : newestCam

    const flatHint = hint ?? estimate2dViewportHint(engine.width, engine.columns, isNarrow)
    engine.flatCamera = computeIsoCameraForViewport(
      engine.bars,
      engine.columns,
      engine.width,
      engine.height,
      engine.flatExtent,
      flatHint,
      ISO.flatAzimuth,
      ISO.flatTilt,
      0,
    )

    if (!engine.hasCameraInitialized) {
      engine.zoom = targetCam.zoom
      engine.targetZoom = targetCam.zoom
      engine.panU = targetCam.panU
      engine.panV = targetCam.panV
      engine.targetPanU = targetCam.panU
      engine.targetPanV = targetCam.panV
      engine.hasCameraInitialized = true
      engine.hasUserAdjustedCamera = Boolean(hint && !hint.isPinnedToNewest)
      engine.cameraHint = hint && !hint.isPinnedToNewest ? hint : null
      const waveHint = hint && !hint.isPinnedToNewest ? hint : flatHint
      assignWaveDelays(
        engine,
        (waveHint.startColumn + waveHint.endColumn) / 2,
        Math.max(2, (waveHint.endColumn - waveHint.startColumn + 1) / 2),
      )
    } else if (engine.cameraHint) {
      engine.zoom = targetCam.zoom
      engine.targetZoom = targetCam.zoom
      engine.panU = targetCam.panU
      engine.panV = targetCam.panV
      engine.targetPanU = targetCam.panU
      engine.targetPanV = targetCam.panV
    } else if (!engine.hasUserAdjustedCamera) {
      engine.zoom = newestCam.zoom
      engine.targetZoom = newestCam.zoom
      engine.panU = newestCam.panU
      engine.panV = newestCam.panV
      engine.targetPanU = newestCam.panU
      engine.targetPanV = newestCam.panV
    }
  }, [assignWaveDelays])

  const resolveFlatEndpoint = useCallback((engine: IsoEngine): { flat: IsoFlatEndpoint; isMeasured: boolean } | null => {
    const geometry = callbacksRef.current.getFlatGeometry()
    if (geometry) {
      const key = `${engine.columns}:${engine.width}`
      if (engine.flatEndpointSource !== geometry || engine.flatEndpointKey !== key) {
        engine.flatEndpointSource = geometry
        engine.flatEndpointKey = key
        engine.flatEndpoint = isoFlatEndpointFromGeometry(geometry, engine.columns, engine.width)
      }
      if (engine.flatEndpoint) return { flat: engine.flatEndpoint, isMeasured: true }
    }
    if (!engine.flatExtent) return null
    const camera = engine.transitionMode === 'exiting' ? engine.exitFlatCamera : engine.flatCamera
    return {
      flat: isoFlatEndpointFromCamera(camera, engine.flatExtent, engine.width, engine.height, engine.columns),
      isMeasured: false,
    }
  }, [])

  const emitActive = useCallback((index: number, pinned: boolean) => {
    const engine = engineRef.current!
    const canvas = canvasRef.current
    const bar = index >= 0 ? engine.bars[index] : undefined
    if (!canvas || !bar) {
      engine.emittedX = Number.NaN
      engine.emittedY = Number.NaN
      callbacksRef.current.onActiveChange(null)
      return
    }
    engine.emittedX = bar.sx
    engine.emittedY = bar.targetTopY
    callbacksRef.current.onActiveChange({
      day: bar.day,
      x: clamp(bar.sx, 8, Math.max(8, engine.width - 8)),
      y: clamp(bar.targetTopY, 4, Math.max(4, engine.height - 4)),
      pinned,
      canvas,
    })
  }, [])

  const drawLegend = useCallback((now: number, tiltT: number, isExiting: boolean) => {
    const engine = engineRef.current!
    const layer = engine.legend
    const colors = engine.themeColors
    if (!layer || !colors) return
    const enterStart = engine.enterStart
    const isHeld = engine.enterPending || engine.pendingEnterTip
    const isSettledLegend = tiltT >= 0.999 && !isExiting && enterStart === null && !isHeld && engine.extrudeLevel >= 0.999
    if (isSettledLegend && layer.settledTheme === colors) return
    layer.settledTheme = isSettledLegend ? colors : null

    const { ctx, dpr } = layer
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
    ctx.clearRect(0, 0, layer.width, layer.height)
    const half = lerp(layer.size / 2, ISO_LEGEND.half, tiltT)
    const flatCorner = layer.size > 0 ? layer.radius / layer.size : ISO.cornerFrac
    const prism = buildIsoPrismFrame(
      lerp(ISO.flatAzimuth, ISO.azimuth, tiltT),
      lerp(ISO.flatTilt, ISO.tilt, tiltT),
      1,
      half,
      lerp(flatCorner, ISO.cornerFrac, tiltT),
    )
    const topPath = buildRoundedQuadPath(prism)
    const rimPath = new Path2D()
    rimPath.moveTo(prism.b3.x, prism.b3.y)
    rimPath.lineTo(prism.a0.x, prism.a0.y)
    rimPath.quadraticCurveTo(prism.p0.x, prism.p0.y, prism.b0.x, prism.b0.y)
    rimPath.lineTo(prism.a1.x, prism.a1.y)
    const groundY = layer.centerY + 2 * tiltT
    const plate = 1.2 * tiltT

    if (tiltT > 0.15) {
      ctx.fillStyle = colors.shadowFill
      ctx.globalAlpha = tiltT
      for (let i = 0; i < layer.centers.length; i += 1) {
        ctx.setTransform(dpr, 0, 0, dpr, (layer.centers[i] + 1.2) * dpr, (groundY + 1) * dpr)
        ctx.fill(topPath)
      }
      ctx.globalAlpha = 1
    }

    for (let i = 0; i < layer.centers.length; i += 1) {
      let grow: number
      if (isExiting) {
        grow = engine.extrudeLevel
      } else if (enterStart !== null) {
        const elapsed = now - enterStart - ISO.extrudeStartMs - i * ISO_LEGEND.staggerMs
        grow = lerp(engine.extrudeFloor, 1, elapsed <= 0 ? 0 : easeOutQuart(elapsed / ISO.growMs))
      } else {
        grow = isHeld ? 0 : engine.extrudeLevel
      }
      const heightPx = Math.max(ISO_LEGEND.heights[i] * grow, plate)
      const shade = shadeIsoPrism(colors.rampBases[ISO_LEGEND.rampSteps[i]], colors, 0, 0, tiltT)
      ctx.setTransform(dpr, 0, 0, dpr, layer.centers[i] * dpr, (groundY - heightPx) * dpr)
      if (heightPx > 0.35) {
        drawRoundedShaftLocal(ctx, prism, heightPx, createBevelGradient(ctx, prism, shade.left, shade.mid, shade.right))
      }
      ctx.fillStyle = shade.top
      ctx.fill(topPath)
      if (heightPx > 1.2) {
        ctx.lineWidth = 0.75
        ctx.strokeStyle = shade.rim
        ctx.stroke(rimPath)
      }
    }
  }, [])

  const drawField = useCallback((now: number) => {
    const engine = engineRef.current!
    const ctx = ctxRef.current
    const colors = engine.themeColors
    if (!ctx || !colors || !(engine.width > 0) || !(engine.height > 0) || !engine.restExtent) return
    engine.dirty = false

    const tiltT = clamp(engine.tiltMorph, 0, 1)
    const isExiting = engine.transitionMode === 'exiting'
    const isSettled = tiltT >= 0.999 && !isExiting
    const view = engine.view
    const viewW = engine.width
    const viewH = engine.height
    let canvasAlpha = 1
    let morphFlat: IsoFlatEndpoint | null = null
    let morphGeometry: HeatFlatGeometry | null = null

    if (isSettled) {
      const azimuth = ISO.azimuth + engine.turn
      if (engine.projectedAzimuth !== azimuth || engine.projectedTilt !== ISO.tilt || !engine.extent) {
        engine.extent = projectIsoField(engine.bars, engine.columns, azimuth, ISO.tilt, 1)
        engine.order = isoPaintOrder(engine.bars, engine.order)
        engine.projectedAzimuth = azimuth
        engine.projectedTilt = ISO.tilt
      }
      const camera = engine.cameraScratch
      camera.zoom = engine.zoom
      camera.panU = engine.panU
      camera.panV = engine.panV
      const clamped = isoSettledTransform(camera, engine.extent, viewW, viewH, engine.columns, azimuth, view)
      engine.panU = clamped.panU
      engine.panV = clamped.panV
    } else {
      const azimuth3 = ISO.azimuth + engine.turn
      const camera = engine.cameraScratch
      if (isExiting) {
        camera.zoom = engine.exitFromCamera.zoom
        camera.panU = engine.exitFromCamera.panU
        camera.panV = engine.exitFromCamera.panV
      } else {
        camera.zoom = engine.zoom
        camera.panU = engine.panU
        camera.panV = engine.panV
      }
      const fit3 = Math.abs(engine.turn) < 1e-3
        ? engine.restExtent
        : projectIsoField(engine.bars, engine.columns, azimuth3, ISO.tilt, 1, false)
      isoSettledTransform(camera, fit3, viewW, viewH, engine.columns, azimuth3, engine.settledScratch)
      const endpoint = resolveFlatEndpoint(engine)
      if (!endpoint) return
      if (!endpoint.isMeasured && isExiting) canvasAlpha = clamp(tiltT / 0.3, 0, 1)
      if (endpoint.isMeasured) {
        morphFlat = endpoint.flat
        morphGeometry = callbacksRef.current.getFlatGeometry()
      }
      resolveIsoMorph(endpoint.flat, engine.settledScratch, engine.columns, tiltT, view)
      if (engine.projectedAzimuth !== view.azimuth || engine.projectedTilt !== view.tilt || !engine.extent) {
        engine.extent = projectIsoField(engine.bars, engine.columns, view.azimuth, view.tilt, tiltT)
        engine.order = isoPaintOrder(engine.bars, engine.order)
        engine.projectedAzimuth = view.azimuth
        engine.projectedTilt = view.tilt
      }
    }

    const { scale, tilt, ox, oy } = view
    const liftPx = Math.max(4, scale * 0.22)
    const tileDepth = ISO.disc * tiltT
    const prism = buildIsoPrismFrame(view.azimuth, tilt, scale, view.halfRatio, view.cornerFrac, view.halfRatioY)
    engine.lastPrism = prism

    const enterStart = engine.enterStart
    const isHeld = engine.enterPending || engine.pendingEnterTip
    const extrudeScalar = engine.extrudeLevel
    const dpr = engine.dpr
    const isFlatFrame = tiltT === 0
    const snapHalfX = view.halfRatio * scale
    const snapHalfY = view.halfRatioY * scale * tilt

    for (const bar of engine.bars) {
      bar.sx = ox + bar.u * scale
      bar.sy = oy + bar.v * tilt * scale
      if (isFlatFrame) {
        bar.sx = Math.round((bar.sx - snapHalfX) * dpr) / dpr + snapHalfX
        bar.sy = Math.round((bar.sy - snapHalfY) * dpr) / dpr + snapHalfY
      }
      let h: number = tileDepth
      if (bar.height > 0) {
        let g: number
        if (isExiting) {
          g = extrudeScalar
        } else if (enterStart !== null) {
          const barElapsed = now - enterStart - ISO.extrudeStartMs - bar.delay
          g = lerp(engine.extrudeFloor, 1, barElapsed <= 0 ? 0 : easeOutQuart(barElapsed / ISO.growMs))
        } else {
          g = isHeld ? 0 : extrudeScalar
        }
        h = Math.max(bar.height * g, tileDepth)
      }
      bar.st = bar.sy - h * ISO.lift * scale - bar.lift * liftPx
      bar.targetTopY = bar.sy - Math.max(bar.height, ISO.disc) * ISO.lift * scale - liftPx - prism.halfHeightY - 2
    }

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
    ctx.clearRect(0, 0, viewW, viewH)
    if (canvasAlpha <= 0.005) return

    const prismKey = `${Math.round(view.azimuth * 10)}:${Math.round(tilt * 1000)}:${Math.round(scale * 10)}:${Math.round(view.halfRatio * 1000)}:${Math.round(view.halfRatioY * 1000)}:${Math.round(view.cornerFrac * 1000)}`
    const paths = ensureFramePaths(engine, prism, prismKey)
    const cache = ensureGradientCache(ctx, engine.gradCache, colors, prism, prismKey, engine.dim, tiltT)

    const padX = Math.max(Math.abs(prism.leftX), Math.abs(prism.rightX)) * 1.4 + 4
    const padY = prism.halfHeightY * 1.4 + 4
    const isClipped = view.clipLeft > 0.5
    if (isClipped) {
      ctx.save()
      ctx.beginPath()
      ctx.rect(view.clipLeft, 0, viewW - view.clipLeft, viewH)
      ctx.clip()
    }

    if (tiltT > 0.15) {
      ctx.fillStyle = colors.shadowFill
      const shadowShiftX = Math.max(1.5, scale * 0.14)
      const shadowShiftY = Math.max(1.0, scale * 0.12 * tilt)
      for (const bar of engine.bars) {
        if (bar.height <= 0) continue
        const heightPx = bar.sy - bar.st
        const rise = clamp((heightPx - tileDepth * ISO.lift * scale) / (scale * 2.2), 0, 1)
        if (rise < 0.04) continue
        if (bar.sx + padX < 0 || bar.sx - padX > viewW || bar.sy + padY < 0 || bar.sy - padY > viewH) continue
        ctx.globalAlpha = canvasAlpha * tiltT * rise * (1 - engine.dim * 0.5)
        ctx.setTransform(dpr, 0, 0, dpr, (bar.sx + shadowShiftX) * dpr, (bar.sy + shadowShiftY) * dpr)
        ctx.fill(paths.topPath)
      }
    }
    ctx.globalAlpha = canvasAlpha

    for (let k = 0; k < engine.order.length; k += 1) {
      const idx = engine.order[k]
      const bar = engine.bars[idx]
      if (bar.sx + padX < 0 || bar.sx - padX > viewW || bar.sy + padY < 0 || bar.st - padY > viewH) continue

      const isFocused = idx === engine.active || bar.lift > 0.001
      const heightPx = bar.sy - bar.st
      ctx.setTransform(dpr, 0, 0, dpr, bar.sx * dpr, bar.st * dpr)

      if (bar.state !== 'measured') {
        if (isFocused) {
          const tileColors = shadeIsoTile(colors.emptyBase, colors, engine.dim * (1 - bar.lift), bar.lift)
          if (heightPx > 0.35) {
            drawRoundedShaftLocal(
              ctx,
              prism,
              heightPx,
              createBevelGradient(ctx, prism, tileColors.left, tileColors.left, tileColors.right),
            )
          }
          ctx.fillStyle = tileColors.top
          ctx.fill(paths.topPath)
        } else {
          const cachedTile = cache.empty
          if (heightPx > 0.35) drawRoundedShaftLocal(ctx, prism, heightPx, cachedTile.sideGrad)
          ctx.fillStyle = cachedTile.colors.top
          ctx.fill(paths.topPath)
        }

        if (bar.lift > 0.01) {
          ctx.lineWidth = 1.25
          ctx.strokeStyle = rgbaString(colors.fg, 0.8 * bar.lift)
          ctx.stroke(paths.focusPath)
        }
        continue
      }

      if (isFocused) {
        const focusColors = shadeIsoPrism(
          colors.rampBases[bar.rampStep],
          colors,
          engine.dim * (1 - bar.lift),
          bar.lift,
          tiltT,
        )
        if (heightPx > 0.35) {
          drawRoundedShaftLocal(
            ctx,
            prism,
            heightPx,
            createBevelGradient(ctx, prism, focusColors.left, focusColors.mid, focusColors.right),
          )
        }
        ctx.fillStyle = focusColors.top
        ctx.fill(paths.topPath)
        if (heightPx > 1.2) {
          ctx.lineWidth = 1
          ctx.strokeStyle = focusColors.rim
          ctx.stroke(paths.rimPath)
        }
      } else {
        const cached = cache.measured[bar.rampStep]
        if (heightPx > 0.35) drawRoundedShaftLocal(ctx, prism, heightPx, cached.sideGrad)
        ctx.fillStyle = cached.colors.top
        ctx.fill(paths.topPath)
        if (heightPx > 1.2) {
          ctx.lineWidth = 1
          ctx.strokeStyle = cached.colors.rim
          ctx.stroke(paths.rimPath)
        }
      }

      if (bar.lift > 0.01) {
        ctx.lineWidth = 1.25
        ctx.strokeStyle = rgbaString(colors.fg, 0.85 * bar.lift)
        ctx.stroke(paths.focusPath)
      }
    }

    const applyEdgeFade = () => {
      const edgeFade = clamp((tiltT - 0.5) / 0.5, 0, 1)
      if (edgeFade <= 0.01) return
      ctx.save()
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
      ctx.globalCompositeOperation = 'destination-out'
      const top = ctx.createLinearGradient(0, 0, 0, STAGE_EDGE_FADE_PX)
      top.addColorStop(0, `rgba(0, 0, 0, ${edgeFade})`)
      top.addColorStop(1, 'rgba(0, 0, 0, 0)')
      ctx.fillStyle = top
      ctx.fillRect(0, 0, viewW, STAGE_EDGE_FADE_PX)
      const left = ctx.createLinearGradient(0, 0, STAGE_EDGE_FADE_PX, 0)
      left.addColorStop(0, `rgba(0, 0, 0, ${edgeFade})`)
      left.addColorStop(1, 'rgba(0, 0, 0, 0)')
      ctx.fillStyle = left
      ctx.fillRect(0, 0, STAGE_EDGE_FADE_PX, viewH)
      ctx.restore()
    }

    if (engine.months.length > 0) {
      ctx.font = engine.font
      if (engine.measuredMonthsSource !== engine.months || engine.measuredMonthsFont !== engine.font) {
        engine.measuredMonthsSource = engine.months
        engine.measuredMonthsFont = engine.font
        const canMeasure = typeof ctx.measureText === 'function'
        engine.measuredMonths = engine.months.map((item) => ({
          column: item.column,
          label: item.label,
          width: canMeasure ? ctx.measureText(item.label).width : 24,
        }))
        const metrics = canMeasure ? ctx.measureText('Mg') : null
        engine.fontAscent = metrics?.fontBoundingBoxAscent || CAPTION_PX * 0.8
        engine.fontDescent = metrics?.fontBoundingBoxDescent || CAPTION_PX * 0.2
      }
      const matrix = engine.textMatrix
      const fontPx = CAPTION_PX

      const backAlpha = morphFlat && morphGeometry && morphGeometry.monthTop !== null
        ? 1 - smoothstep(0.12, 0.42, tiltT)
        : 0
      if (backAlpha > 0.005 && morphFlat && morphGeometry && morphGeometry.monthTop !== null) {
        const baselineY = morphGeometry.monthTop + (fontPx - (engine.fontAscent + engine.fontDescent)) / 2 + engine.fontAscent
        const textScale = view.scale / morphFlat.scale
        const depthScale = 1 / morphFlat.tilt
        ctx.globalAlpha = canvasAlpha * backAlpha
        ctx.fillStyle = colors.muted
        ctx.textBaseline = 'alphabetic'
        for (const month of engine.measuredMonths) {
          const isLast = month.column === engine.columns - 1
          const x = morphGeometry.originX + month.column * morphGeometry.colPitch + (isLast ? morphGeometry.cell : 0)
          const gx = (x - morphFlat.ox) / morphFlat.scale
          const gy = (baselineY - morphFlat.oy) / (morphFlat.scale * morphFlat.tilt)
          isoGroundTextMatrix(view, gx, gy, textScale, depthScale, matrix)
          if (isFlatFrame) matrix.f = Math.round(matrix.f * dpr) / dpr
          ctx.textAlign = isLast ? 'right' : 'left'
          ctx.setTransform(dpr * matrix.a, dpr * matrix.b, dpr * matrix.c, dpr * matrix.d, dpr * matrix.e, dpr * matrix.f)
          ctx.fillText(month.label, 0, 0)
        }
      }
      if (isClipped) ctx.restore()
      applyEdgeFade()

      const frontAlpha = smoothstep(0.62, 0.95, tiltT)
      if (frontAlpha > 0.005) {
        const textScale = ISO_GROUND_TEXT.scale
        const depthScale = ISO_GROUND_TEXT.depth
        const halfColumns = engine.columns / 2
        const gy = 3 + ISO.half + 0.36
        ctx.textAlign = 'left'
        ctx.textBaseline = 'top'
        let lastGx = Number.NEGATIVE_INFINITY
        let lastWidth = 0
        for (const month of engine.measuredMonths) {
          const gx = month.column + 0.5 - halfColumns - ISO.half
          if ((gx - lastGx) * view.scale < (lastWidth + 10) * textScale) continue
          isoGroundTextMatrix(view, gx, gy, textScale, depthScale, matrix)
          if (!isoAffineBoxInside(matrix, month.width, fontPx, viewW, viewH)) continue
          lastGx = gx
          lastWidth = month.width
          ctx.globalAlpha = canvasAlpha * frontAlpha
          ctx.fillStyle = colors.labelShade
          ctx.setTransform(dpr * matrix.a, dpr * matrix.b, dpr * matrix.c, dpr * matrix.d, dpr * matrix.e, dpr * (matrix.f + 1))
          ctx.fillText(month.label, 0, 0)
          ctx.fillStyle = colors.labelInk
          ctx.setTransform(dpr * matrix.a, dpr * matrix.b, dpr * matrix.c, dpr * matrix.d, dpr * matrix.e, dpr * matrix.f)
          ctx.fillText(month.label, 0, 0)
        }
      }
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0)
    } else {
      if (isClipped) ctx.restore()
      applyEdgeFade()
    }
    ctx.globalAlpha = 1

    drawLegend(now, tiltT, isExiting)

    if (isSettled && engine.enterStart === null && !engine.pendingEnterTip && engine.extent) {
      const edge = isoCameraEdge(engine.cameraScratch, engine.extent, viewW, viewH, engine.columns, view.azimuth)
      const visible = engine.cameraHint
        ?? computeIsoVisibleWindow(engine.bars, engine.columns, viewW, viewH, engine.zoom, edge)
      if (!engine.canResetReported && !engine.cameraHint) visible.isPinnedToNewest = true
      callbacksRef.current.onViewportSync?.(visible)
    }
  }, [drawLegend, resolveFlatEndpoint])

  const requestDrawRef = useRef<() => void>(() => undefined)

  const stepAndDraw = useCallback((now: number) => {
    const engine = engineRef.current!
    engine.frame = 0
    if (!engine.visible || engine.docHidden) {
      engine.dirty = true
      return
    }

    const dt = Math.min((now - (engine.lastNow || now)) / 1000, 0.05)
    engine.lastNow = now
    const motion = canAnimate()
    const ease = (rate: number) => (motion ? 1 - Math.exp(-dt * rate) : 1)
    let busy = false
    let isCameraMoving = false

    if (engine.pendingEnterTip && engine.transitionMode !== 'exiting' && engine.width > 0 && engine.height > 0) {
      engine.pendingEnterTip = false
      if (!motion) {
        engine.tiltMorph = 1
        engine.extrudeLevel = 1
        engine.enterStart = null
      } else {
        const endpoint = resolveFlatEndpoint(engine)
        if (endpoint) assignWaveDelays(engine, endpoint.flat.anchorColumn, endpoint.flat.halfSpan)
        engine.enterStart = now
        engine.tiltMorph = 0
        engine.extrudeLevel = 0
        busy = true
      }
    }

    if (engine.enterStart !== null && engine.transitionMode !== 'exiting') {
      if (!motion) {
        engine.tiltMorph = 1
        engine.extrudeLevel = 1
        engine.enterStart = null
      } else {
        const elapsed = now - engine.enterStart
        engine.tiltMorph = easeInOutCubic(elapsed / ISO.tipDurationMs)
        engine.extrudeLevel = clamp((elapsed - ISO.extrudeStartMs) / ISO.growMs, 0, 1)
        if (elapsed >= engine.enterSpan && engine.tiltMorph >= 0.999) {
          engine.tiltMorph = 1
          engine.extrudeLevel = 1
          engine.extrudeFloor = 0
          engine.enterStart = null
        } else {
          busy = true
        }
      }
    }

    if (engine.transitionMode === 'exiting' && engine.exitStart !== null) {
      if (!motion) {
        engine.extrudeLevel = 0
        engine.tiltMorph = 0
        engine.turn = 0
        engine.exitStart = null
      } else {
        const elapsed = now - engine.exitStart
        const retractShare = clamp(engine.exitFromExtrude / 0.25, 0, 1)
        const retractMs = ISO.retractMs * retractShare
        const retractP = retractMs > 0 ? easeInOutCubic(elapsed / retractMs) : 1
        engine.extrudeLevel = engine.exitFromExtrude * (1 - retractP)
        engine.turn = lerp(engine.exitFromTurn, 0, retractP)
        const standDurationMs = ISO.standDurationMs * Math.max(0.35, engine.exitFromTilt)
        const standP = easeInOutCubic((elapsed - ISO.standStartMs * retractShare) / standDurationMs)
        engine.tiltMorph = engine.exitFromTilt * (1 - standP)
        if (standP >= 1 && retractP >= 1) {
          engine.extrudeLevel = 0
          engine.tiltMorph = 0
          engine.turn = 0
          engine.exitStart = null
        } else {
          busy = true
        }
      }
    }

    if (engine.transitionMode !== 'exiting') {
      if (Math.abs(engine.targetZoom - engine.zoom) > 0.001) {
        engine.zoom += (engine.targetZoom - engine.zoom) * ease(18)
        if (Math.abs(engine.targetZoom - engine.zoom) <= 0.001) engine.zoom = engine.targetZoom
        else isCameraMoving = true
      } else {
        engine.zoom = engine.targetZoom
      }

      if (!engine.drag && !engine.pinch && (Math.abs(engine.panVelU) > 0.02 || Math.abs(engine.panVelV) > 0.02) && motion) {
        engine.targetPanU += engine.panVelU * dt
        engine.targetPanV += engine.panVelV * dt
        const decay = Math.exp(-dt * 6.5)
        engine.panVelU *= decay
        engine.panVelV *= decay
        if (Math.abs(engine.panVelU) <= 0.02) engine.panVelU = 0
        if (Math.abs(engine.panVelV) <= 0.02) engine.panVelV = 0
        isCameraMoving = true
      } else if (!engine.drag && !engine.pinch) {
        engine.panVelU = 0
        engine.panVelV = 0
      }

      if (engine.extent && engine.width > 0 && engine.height > 0 && engine.tiltMorph >= 0.99) {
        const { availW, availH } = stageBox(engine)
        const fit = engine.restExtent && Math.abs(engine.turn) < 1e-3 ? engine.restExtent : engine.extent
        const targetScale = Math.min(availW / fit.w, availH / fit.h) * engine.targetZoom
        const clampedTarget = clampIsoPan(
          engine.targetPanU,
          engine.targetPanV,
          fit,
          availW,
          availH,
          targetScale,
          engine.columns,
          ISO.azimuth + engine.turn,
          ISO.tilt,
        )
        if (clampedTarget.panU !== engine.targetPanU) engine.panVelU = 0
        if (clampedTarget.panV !== engine.targetPanV) engine.panVelV = 0
        engine.targetPanU = clampedTarget.panU
        engine.targetPanV = clampedTarget.panV
      }

      const panEase = engine.drag?.mode === 'pan' || engine.pinch ? 1 : ease(18)
      if (Math.abs(engine.targetPanU - engine.panU) > 0.002 || Math.abs(engine.targetPanV - engine.panV) > 0.002) {
        engine.panU += (engine.targetPanU - engine.panU) * panEase
        engine.panV += (engine.targetPanV - engine.panV) * panEase
        if (Math.abs(engine.targetPanU - engine.panU) <= 0.002) engine.panU = engine.targetPanU
        else isCameraMoving = true
        if (Math.abs(engine.targetPanV - engine.panV) <= 0.002) engine.panV = engine.targetPanV
        else isCameraMoving = true
      } else {
        engine.panU = engine.targetPanU
        engine.panV = engine.targetPanV
      }

      if (engine.resetting) {
        engine.turn += -engine.turn * ease(10)
        if (
          Math.abs(engine.turn) < 0.05
          && Math.abs(engine.zoom - engine.newestCamera.zoom) < 0.005
          && Math.abs(engine.panU - engine.newestCamera.panU) < 0.01
          && Math.abs(engine.panV - engine.newestCamera.panV) < 0.01
        ) {
          engine.turn = 0
          engine.resetting = false
        } else {
          isCameraMoving = true
        }
      } else if (!engine.drag && Math.abs(engine.velocity) > 0.5 && motion) {
        engine.turn = clamp(engine.turn + engine.velocity * dt, -ISO.maxTurn, ISO.maxTurn)
        engine.velocity *= Math.exp(-dt * 5.5)
        if (Math.abs(engine.turn) === ISO.maxTurn) engine.velocity = 0
        isCameraMoving = true
      } else {
        engine.velocity = 0
      }
    }
    if (isCameraMoving) busy = true

    const dimTarget = engine.active >= 0 ? 1 : 0
    engine.dim += (dimTarget - engine.dim) * ease(12)
    if (Math.abs(dimTarget - engine.dim) < 0.004) engine.dim = dimTarget
    else busy = true

    for (let i = 0; i < engine.bars.length; i += 1) {
      const bar = engine.bars[i]
      const target = i === engine.active ? 1 : 0
      if (bar.lift === target) continue
      bar.lift += (target - bar.lift) * ease(16)
      if (Math.abs(target - bar.lift) < 0.004) bar.lift = target
      else busy = true
    }

    if (engine.transitionMode !== 'exiting') {
      const isOffset = !engine.resetting && (
        Math.abs(engine.turn) >= 0.5
        || Math.abs(engine.targetZoom - engine.newestCamera.zoom) >= 0.08
        || Math.hypot(engine.targetPanU - engine.newestCamera.panU, engine.targetPanV - engine.newestCamera.panV) >= 0.8
      )
      if (isOffset !== engine.canResetReported) {
        engine.canResetReported = isOffset
        setCanReset(isOffset)
      }
      const canZoomIn = engine.targetZoom < ISO.maxZoom - 1e-3
      const canZoomOut = engine.targetZoom > ISO.minZoom + 1e-3
      const reported = engine.zoomBoundsReported
      if (reported.canZoomIn !== canZoomIn || reported.canZoomOut !== canZoomOut) {
        engine.zoomBoundsReported = { canZoomIn, canZoomOut }
        setZoomBounds(engine.zoomBoundsReported)
      }
    }

    drawField(now)

    if (!isCameraMoving && engine.active >= 0 && engine.transitionMode !== 'exiting') {
      const bar = engine.bars[engine.active]
      if (bar && (Math.abs(bar.sx - engine.emittedX) > 0.5 || Math.abs(bar.targetTopY - engine.emittedY) > 0.5)) {
        emitActive(engine.active, engine.pinned === engine.active)
      }
    }

    if (engine.transitionMode === 'exiting' && engine.tiltMorph <= 0.01 && engine.extrudeLevel <= 0.01 && !engine.exitReported) {
      engine.exitReported = true
      callbacksRef.current.onExitComplete?.()
      return
    }

    if (busy) requestDrawRef.current()
  }, [assignWaveDelays, canAnimate, drawField, emitActive, resolveFlatEndpoint])

  const requestDraw = useCallback(() => {
    const engine = engineRef.current!
    if (!ctxRef.current || engine.frame) return
    if (!engine.visible || engine.docHidden) {
      engine.dirty = true
      return
    }
    if (typeof requestAnimationFrame !== 'function') {
      drawField(nowMs())
      return
    }
    engine.lastNow = nowMs()
    engine.frame = requestAnimationFrame(stepAndDraw)
  }, [drawField, stepAndDraw])
  requestDrawRef.current = requestDraw

  const ensureBarInView = useCallback((bar: IsoBarGeometry) => {
    const engine = engineRef.current!
    const fit = engine.extent
    if (!fit || !(engine.width > 0) || !(engine.height > 0) || engine.targetZoom <= ISO.minZoom + 0.02) return
    const { availW, availH } = stageBox(engine)
    const scale = Math.min(availW / fit.w, availH / fit.h) * engine.targetZoom
    const fitCx = (fit.minX + fit.maxX) / 2
    const fitCy = (fit.minY + fit.maxY) / 2
    const halfViewU = availW / (2 * scale) - ISO.half * 2
    const halfViewV = availH / (2 * scale) - ISO.half * 2

    const relU = bar.u - fitCx
    const relV = bar.v * ISO.tilt - fitCy
    let nextPanU = engine.targetPanU
    let nextPanV = engine.targetPanV
    if (relU - nextPanU > halfViewU) nextPanU = relU - halfViewU
    else if (relU - nextPanU < -halfViewU) nextPanU = relU + halfViewU
    if (relV - nextPanV > halfViewV) nextPanV = relV - halfViewV
    else if (relV - nextPanV < -halfViewV) nextPanV = relV + halfViewV

    const clamped = clampIsoPan(
      nextPanU,
      nextPanV,
      fit,
      availW,
      availH,
      scale,
      engine.columns,
      ISO.azimuth + engine.turn,
      ISO.tilt,
    )
    if (clamped.panU !== engine.targetPanU || clamped.panV !== engine.targetPanV) {
      engine.cameraHint = null
      engine.targetPanU = clamped.panU
      engine.targetPanV = clamped.panV
    }
  }, [])

  const setActiveBar = useCallback(
    (index: number, source: 'pointer' | 'touch' | 'key' | null, pinned: boolean) => {
      const engine = engineRef.current!
      const prevActive = engine.active
      const prevPinned = engine.pinned
      engine.active = index
      engine.pinned = pinned && index >= 0 ? index : -1
      engine.source = index >= 0 ? source : null
      if (source === 'key' && index >= 0 && engine.bars[index]) ensureBarInView(engine.bars[index])
      if (index !== prevActive || engine.pinned !== prevPinned) {
        emitActive(index, pinned && index >= 0)
        if (source === 'key' && index >= 0 && engine.bars[index]) {
          setLiveAnnouncement(callbacksRef.current.formatAriaLabel(engine.bars[index].day))
        } else if (index < 0) {
          setLiveAnnouncement('')
        }
      }
      requestDraw()
    },
    [emitActive, ensureBarInView, requestDraw],
  )

  const zoomAt = useCallback((nextZoomRaw: number, px: number, py: number) => {
    const engine = engineRef.current!
    const fit = engine.extent ?? engine.restExtent
    if (!fit || !(engine.width > 0) || !(engine.height > 0)) return
    const { availW, availH } = stageBox(engine)
    const baseScale = Math.min(availW / fit.w, availH / fit.h)
    const nextCam = zoomIsoAtPoint(
      { zoom: engine.targetZoom, panU: engine.targetPanU, panV: engine.targetPanV },
      nextZoomRaw,
      px,
      py,
      engine.width,
      engine.height,
      fit,
      baseScale,
      engine.columns,
      ISO.azimuth + engine.turn,
      ISO.tilt,
    )
    if (
      nextCam.zoom === engine.targetZoom
      && nextCam.panU === engine.targetPanU
      && nextCam.panV === engine.targetPanV
    ) return
    engine.targetZoom = nextCam.zoom
    engine.targetPanU = nextCam.panU
    engine.targetPanV = nextCam.panV
    engine.panVelU = 0
    engine.panVelV = 0
    engine.resetting = false
    engine.hasUserAdjustedCamera = true
    engine.cameraHint = null
    if (engine.active >= 0 && engine.source !== 'key') setActiveBar(-1, null, false)
    requestDraw()
  }, [requestDraw, setActiveBar])

  const zoomByStep = useCallback((direction: 1 | -1) => {
    const engine = engineRef.current!
    if (!isInteractive()) return
    const bar = engine.active >= 0 ? engine.bars[engine.active] : undefined
    const { centerX, centerY } = stageBox(engine)
    const factor = direction > 0 ? ISO.zoomStep : 1 / ISO.zoomStep
    zoomAt(engine.targetZoom * factor, bar ? bar.sx : centerX, bar ? (bar.sy + bar.st) / 2 : centerY)
  }, [isInteractive, zoomAt])

  useEffect(() => {
    const engine = engineRef.current!
    engine.transitionMode = transitionMode

    if (transitionMode === 'exiting') {
      engine.exitReported = false
      engine.enterStart = null
      engine.enterPending = false
      engine.pendingEnterTip = false
      engine.active = -1
      engine.pinned = -1
      engine.source = null
      engine.drag = null
      engine.pinch = null
      engine.activePointers.clear()
      stageRef.current?.classList.remove('ov-heat-3d-turning')
      callbacksRef.current.onActiveChange(null)

      const exitFit = engine.extent ?? engine.restExtent
      const edge = exitFit
        ? isoCameraEdge(
          { zoom: engine.zoom, panU: engine.panU, panV: engine.panV },
          exitFit,
          engine.width,
          engine.height,
          engine.columns,
          ISO.azimuth + engine.turn,
        )
        : null
      const visibleWin = engine.cameraHint
        ?? computeIsoVisibleWindow(engine.bars, engine.columns, engine.width, engine.height, engine.zoom, edge)
      if (!engine.canResetReported && !engine.cameraHint) visibleWin.isPinnedToNewest = true
      callbacksRef.current.onViewportSync?.(visibleWin)

      if (!canAnimate() || !ctxRef.current) {
        engine.extrudeLevel = 0
        engine.tiltMorph = 0
        engine.turn = 0
        engine.exitStart = null
        engine.exitReported = true
        callbacksRef.current.onExitComplete?.()
        return
      }

      engine.exitFromTilt = engine.tiltMorph
      engine.exitFromExtrude = engine.extrudeLevel
      engine.exitFromTurn = engine.turn
      engine.exitFromCamera = { zoom: engine.zoom, panU: engine.panU, panV: engine.panV }
      engine.exitFlatCamera = engine.flatExtent && engine.width > 0 && engine.height > 0
        ? computeIsoCameraForViewport(
          engine.bars,
          engine.columns,
          engine.width,
          engine.height,
          engine.flatExtent,
          visibleWin,
          ISO.flatAzimuth,
          ISO.flatTilt,
          0,
        )
        : engine.flatCamera
      engine.exitStart = nowMs()
      requestDraw()
      return
    }

    if (transitionMode === 'entering') {
      engine.exitStart = null
      engine.exitReported = false
      if (!canAnimate()) {
        engine.tiltMorph = 1
        engine.extrudeLevel = 1
        engine.enterStart = null
        engine.pendingEnterTip = false
        requestDraw()
        return
      }
      if (engine.tiltMorph < 0.01 && engine.enterStart === null) {
        engine.pendingEnterTip = true
        engine.hasEnteredOnce = true
        requestDraw()
      } else if (engine.tiltMorph < 0.99 || engine.extrudeLevel < 0.99) {
        engine.pendingEnterTip = false
        engine.extrudeFloor = clamp(engine.extrudeLevel, 0, 1)
        engine.enterStart = engine.tiltMorph >= 0.999
          ? nowMs() - ISO.extrudeStartMs
          : nowMs() - invertEaseInOutCubic(engine.tiltMorph) * ISO.tipDurationMs
        engine.hasEnteredOnce = true
        requestDraw()
      }
    }
  }, [canAnimate, requestDraw, transitionMode])

  useEffect(() => {
    const engine = engineRef.current!
    if (pinnedDay === null && engine.pinned >= 0) {
      engine.pinned = -1
      engine.active = -1
      engine.source = null
      setLiveAnnouncement('')
      requestDraw()
    }
  }, [pinnedDay, requestDraw])

  useEffect(() => {
    const engine = engineRef.current!
    const onVisibilityChange = () => {
      engine.docHidden = document.visibilityState === 'hidden'
      if (engine.docHidden) {
        cancelPendingFrame()
      } else if (engine.visible) {
        if (engine.enterPending) {
          engine.enterPending = false
          engine.enterStart = nowMs()
          engine.hasEnteredOnce = true
        }
        if (engine.dirty || engine.enterStart !== null || engine.exitStart !== null || engine.pendingEnterTip) {
          requestDraw()
        }
      }
    }
    document.addEventListener('visibilitychange', onVisibilityChange)
    return () => document.removeEventListener('visibilitychange', onVisibilityChange)
  }, [cancelPendingFrame, requestDraw])

  useEffect(() => {
    const engine = engineRef.current!
    if (!reducedMotion) return
    engine.enterStart = null
    engine.enterPending = false
    engine.pendingEnterTip = false
    engine.exitStart = null
    engine.tiltMorph = engine.transitionMode === 'exiting' ? 0 : 1
    engine.extrudeLevel = engine.transitionMode === 'exiting' ? 0 : 1
    engine.velocity = 0
    engine.panVelU = 0
    engine.panVelV = 0
    engine.zoom = engine.targetZoom
    engine.panU = engine.targetPanU
    engine.panV = engine.targetPanV
    if (engine.resetting) {
      engine.turn = 0
      engine.resetting = false
      if (engine.canResetReported) {
        engine.canResetReported = false
        setCanReset(false)
      }
    }
    if (engine.transitionMode === 'exiting' && !engine.exitReported) {
      engine.exitReported = true
      callbacksRef.current.onExitComplete?.()
      return
    }
    requestDraw()
  }, [reducedMotion, requestDraw])

  useLayoutEffect(() => {
    const engine = engineRef.current!
    engine.themeColors = themeColors
    engine.gradCache.themeRef = null
    if (engine.legend) engine.legend.settledTheme = null
    requestDraw()
  }, [requestDraw, themeColors])

  useLayoutEffect(() => {
    const engine = engineRef.current!
    const prevActiveDay = engine.active >= 0 ? engine.bars[engine.active]?.day ?? null : null
    const wasPinned = engine.pinned >= 0 && engine.pinned === engine.active
    const prevLifts = new Map<string, number>()
    for (const bar of engine.bars) {
      if (bar.lift > 0) prevLifts.set(bar.day, bar.lift)
    }

    const safeColumns = Math.max(columns, 1)
    const bars: IsoBarGeometry[] = new Array(cells.length)
    const indexByDay = new Map<string, number>()
    let hasMeasured = false

    for (let i = 0; i < cells.length; i += 1) {
      const cell = cells[i]
      const entry = entries.get(cell.day)
      const state: HeatCellState = entry && (entry.tokens > 0 || entry.requests > 0) ? 'measured' : 'empty'
      const tokens = entry?.tokens ?? 0
      const requests = entry?.requests ?? 0
      const height = isoBarHeight(tokens, rampMax, state)
      if (height > 0) hasMeasured = true
      const rampStep = state === 'measured' ? Math.round(heatRampPosition(tokens, rampMax) * ISO_RAMP_STEPS) : -1
      bars[i] = {
        day: cell.day,
        column: cell.column,
        row: cell.row,
        state,
        tokens,
        requests,
        rampStep,
        height,
        delay: isoWaveDelay(cell.column, cell.row, engine.waveAnchor, engine.waveHalfSpan),
        lift: prevLifts.get(cell.day) ?? 0,
        u: 0,
        v: 0,
        sx: 0,
        sy: 0,
        st: 0,
        targetTopY: 0,
      }
      indexByDay.set(cell.day, i)
    }

    engine.bars = bars
    engine.barIndexByDay = indexByDay
    engine.columns = safeColumns
    engine.months = monthLabels
    engine.order = []
    engine.flatExtent = projectIsoField(bars, safeColumns, ISO.flatAzimuth, ISO.flatTilt, 0)
    engine.restExtent = projectIsoField(bars, safeColumns, ISO.azimuth, ISO.tilt, 1)
    engine.extent = null
    engine.projectedAzimuth = null
    engine.projectedTilt = null
    engine.flatEndpointSource = null

    if (prevActiveDay !== null) {
      const nextIdx = indexByDay.get(prevActiveDay) ?? -1
      engine.active = nextIdx
      engine.pinned = wasPinned ? nextIdx : -1
      if (nextIdx < 0) callbacksRef.current.onActiveChange(null)
    }

    syncCameras(engine)

    if (!engine.hasEnteredOnce && hasMeasured && canAnimate()) {
      engine.tiltMorph = 1
      if (engine.visible && !engine.docHidden) {
        engine.enterStart = nowMs() - ISO.extrudeStartMs
        engine.enterPending = false
        engine.hasEnteredOnce = true
      } else {
        engine.enterPending = true
      }
    } else if (!engine.hasEnteredOnce) {
      engine.hasEnteredOnce = true
    }

    requestDraw()
  }, [canAnimate, cells, columns, entries, monthLabels, rampMax, requestDraw, syncCameras])

  useLayoutEffect(() => {
    const stage = stageRef.current
    const canvas = canvasRef.current
    const engine = engineRef.current!
    if (!stage || !canvas) return undefined

    try {
      ctxRef.current = typeof canvas.getContext === 'function' ? canvas.getContext('2d') : null
    } catch {
      ctxRef.current = null
    }
    if (!ctxRef.current) {
      callbacksRef.current.onUnavailable?.()
      return undefined
    }

    const syncFont = () => {
      const family = getComputedStyle(stage).fontFamily || 'sans-serif'
      const nextFont = `${CAPTION_PX}px ${family}`
      if (nextFont !== engine.font) {
        engine.font = nextFont
        engine.measuredMonthsFont = ''
        requestDraw()
      }
    }
    syncFont()
    let isDisposed = false
    if (typeof document !== 'undefined' && document.fonts?.ready) {
      document.fonts.ready.then(() => {
        if (!isDisposed) syncFont()
      }).catch(() => undefined)
    }

    const applyStageSize = (width: number, height: number) => {
      const roundedW = Math.round(width)
      const roundedH = Math.round(height)
      if (roundedW <= 0 || roundedH <= 0) return false
      const dpr = Math.min(window.devicePixelRatio || 1, 2)
      const sizeChanged = roundedW !== engine.width || roundedH !== engine.height || dpr !== engine.dpr
      if (sizeChanged) {
        engine.width = roundedW
        engine.height = roundedH
        engine.dpr = dpr
        canvas.width = Math.round(roundedW * dpr)
        canvas.height = Math.round(roundedH * dpr)
        syncCameras(engine)
      }
      return sizeChanged
    }

    if (ctxRef.current) {
      const rect = stage.getBoundingClientRect()
      if (applyStageSize(rect.width, rect.height)) drawField(nowMs())
    }

    const canvasPointOf = (clientX: number, clientY: number) => {
      const rect = canvas.getBoundingClientRect()
      return { x: clientX - rect.left, y: clientY - rect.top }
    }

    const handleWheel = (event: WheelEvent) => {
      if (!isInteractive()) return
      if (event.ctrlKey || event.metaKey) {
        event.preventDefault()
        const factor = isoWheelZoomFactor(event)
        if (factor === 1) return
        const point = canvasPointOf(event.clientX, event.clientY)
        zoomAt(engine.targetZoom * factor, point.x, point.y)
        return
      }

      const lineScale = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? engine.width : 1
      const deltaX = event.deltaX * lineScale
      const deltaY = event.deltaY * lineScale
      if (Math.abs(deltaX) > Math.abs(deltaY)) {
        const fit = engine.extent ?? engine.restExtent
        if (!fit) return
        const { availW, availH } = stageBox(engine)
        const scale = Math.min(availW / fit.w, availH / fit.h) * engine.targetZoom
        const azimuth = ISO.azimuth + engine.turn
        const limits = clampIsoPan(engine.targetPanU, engine.targetPanV, fit, availW, availH, scale, engine.columns, azimuth, ISO.tilt)
        if (limits.maxPanU <= 0.05) return
        event.preventDefault()
        const step = isoStripPan(deltaX, scale, azimuth)
        const next = clampIsoPan(
          engine.targetPanU + step.du,
          engine.targetPanV + step.dv,
          fit,
          availW,
          availH,
          scale,
          engine.columns,
          azimuth,
          ISO.tilt,
        )
        if (next.panU === engine.targetPanU && next.panV === engine.targetPanV) return
        engine.targetPanU = next.panU
        engine.targetPanV = next.panV
        engine.panVelU = 0
        engine.panVelV = 0
        engine.resetting = false
        engine.hasUserAdjustedCamera = true
        engine.cameraHint = null
        if (engine.active >= 0 && engine.source !== 'key') setActiveBar(-1, null, false)
        requestDraw()
        return
      }

      if (deltaY !== 0) callbacksRef.current.onWheelPassThrough?.()
    }

    type SafariGestureEvent = Event & { scale: number; clientX: number; clientY: number }
    const handleGestureStart = (event: Event) => {
      event.preventDefault()
      engine.gestureStartZoom = isInteractive() && engine.activePointers.size === 0 ? engine.targetZoom : null
    }
    const handleGestureChange = (event: Event) => {
      event.preventDefault()
      const gesture = event as SafariGestureEvent
      if (engine.gestureStartZoom === null || engine.activePointers.size > 0 || !(gesture.scale > 0)) return
      const point = canvasPointOf(gesture.clientX, gesture.clientY)
      zoomAt(engine.gestureStartZoom * gesture.scale, point.x, point.y)
    }
    const handleGestureEnd = (event: Event) => {
      event.preventDefault()
      engine.gestureStartZoom = null
    }

    const handleTouchStart = (event: TouchEvent) => {
      if (event.touches.length >= 2 && event.cancelable && isInteractive()) event.preventDefault()
    }
    const handleTouchMove = (event: TouchEvent) => {
      if (!event.cancelable) return
      if (engine.pinch || event.touches.length >= 2 || engine.drag?.moved) event.preventDefault()
    }

    canvas.addEventListener('wheel', handleWheel, { passive: false })
    canvas.addEventListener('gesturestart', handleGestureStart)
    canvas.addEventListener('gesturechange', handleGestureChange)
    canvas.addEventListener('gestureend', handleGestureEnd)
    canvas.addEventListener('touchstart', handleTouchStart, { passive: false })
    canvas.addEventListener('touchmove', handleTouchMove, { passive: false })

    const resizeObserver = new ResizeObserver((entries) => {
      const box = entries[entries.length - 1]?.contentRect
      if (!box) return
      applyStageSize(box.width, box.height)
      requestDraw()
    })
    resizeObserver.observe(stage)

    let intersectionObserver: IntersectionObserver | null = null
    if (typeof IntersectionObserver !== 'undefined') {
      intersectionObserver = new IntersectionObserver(
        (observerEntries) => {
          const isIntersecting = observerEntries.some((entry) => entry.isIntersecting)
          engine.visible = isIntersecting
          if (!isIntersecting) {
            cancelPendingFrame()
            return
          }
          if (engine.docHidden) return
          if (engine.enterPending && canAnimate()) {
            engine.enterPending = false
            engine.enterStart = nowMs() - ISO.extrudeStartMs
            engine.hasEnteredOnce = true
            requestDraw()
          } else if (engine.dirty || engine.pendingEnterTip) {
            requestDraw()
          }
        },
        { rootMargin: '80px 0px' },
      )
      intersectionObserver.observe(stage)
    }

    requestDraw()

    return () => {
      isDisposed = true
      canvas.removeEventListener('wheel', handleWheel)
      canvas.removeEventListener('gesturestart', handleGestureStart)
      canvas.removeEventListener('gesturechange', handleGestureChange)
      canvas.removeEventListener('gestureend', handleGestureEnd)
      canvas.removeEventListener('touchstart', handleTouchStart)
      canvas.removeEventListener('touchmove', handleTouchMove)
      resizeObserver.disconnect()
      intersectionObserver?.disconnect()
      cancelPendingFrame()
      const context = ctxRef.current
      if (context) context.clearRect(0, 0, canvas.width, canvas.height)
      canvas.width = 0
      canvas.height = 0
      ctxRef.current = null
    }
  }, [canAnimate, cancelPendingFrame, drawField, isInteractive, requestDraw, setActiveBar, syncCameras, zoomAt])

  const legendCanvasRef = useRef<HTMLCanvasElement | null>(null)
  useLayoutEffect(() => {
    const host = legendHost
    const canvas = legendCanvasRef.current
    const engine = engineRef.current!
    if (!host || !canvas) return undefined
    let ctx: CanvasRenderingContext2D | null = null
    try {
      ctx = typeof canvas.getContext === 'function' ? canvas.getContext('2d') : null
    } catch {
      ctx = null
    }
    if (!ctx) return undefined
    const context = ctx

    const measure = (): boolean => {
      const rect = canvas.getBoundingClientRect()
      const swatches = host.querySelectorAll<HTMLElement>('.ov-heat-legend-swatch')
      if (!(rect.width > 0) || !(rect.height > 0) || swatches.length !== ISO_LEGEND.heights.length) return false
      const dpr = Math.min(window.devicePixelRatio || 1, 2)
      const centers: number[] = []
      let size = 0
      let centerY = 0
      swatches.forEach((swatch) => {
        const box = swatch.getBoundingClientRect()
        centers.push(box.left + box.width / 2 - rect.left)
        size = box.width
        centerY = box.top + box.height / 2 - rect.top
      })
      const radius = Number.parseFloat(getComputedStyle(swatches[0]).borderTopLeftRadius) || 0
      canvas.width = Math.round(rect.width * dpr)
      canvas.height = Math.round(rect.height * dpr)
      engine.legend = { ctx: context, width: rect.width, height: rect.height, dpr, centers, centerY, size, radius, settledTheme: null }
      return true
    }

    if (measure()) {
      drawLegend(nowMs(), clamp(engine.tiltMorph, 0, 1), engine.transitionMode === 'exiting')
      host.classList.add('ov-heat-legend-3d-on')
    }
    const resizeObserver = new ResizeObserver(() => {
      if (!measure()) return
      drawLegend(nowMs(), clamp(engine.tiltMorph, 0, 1), engine.transitionMode === 'exiting')
      host.classList.add('ov-heat-legend-3d-on')
    })
    resizeObserver.observe(host)
    return () => {
      resizeObserver.disconnect()
      host.classList.remove('ov-heat-legend-3d-on')
      engine.legend = null
    }
  }, [drawLegend, legendHost])

  const canvasPoint = useCallback((clientX: number, clientY: number) => {
    const canvas = canvasRef.current
    if (!canvas) return { x: 0, y: 0 }
    const rect = canvas.getBoundingClientRect()
    return { x: clientX - rect.left, y: clientY - rect.top }
  }, [])

  const setTurning = useCallback((isTurning: boolean) => {
    stageRef.current?.classList.toggle('ov-heat-3d-turning', isTurning)
  }, [])

  const handleResetView = useCallback(() => {
    const engine = engineRef.current!
    if (!isInteractive()) return
    engine.velocity = 0
    engine.panVelU = 0
    engine.panVelV = 0
    engine.targetZoom = engine.newestCamera.zoom
    engine.targetPanU = engine.newestCamera.panU
    engine.targetPanV = engine.newestCamera.panV
    engine.hasUserAdjustedCamera = false
    engine.cameraHint = null
    if (canAnimate()) {
      engine.resetting = true
    } else {
      engine.turn = 0
      engine.zoom = engine.newestCamera.zoom
      engine.panU = engine.newestCamera.panU
      engine.panV = engine.newestCamera.panV
      engine.resetting = false
      if (engine.canResetReported) {
        engine.canResetReported = false
        setCanReset(false)
      }
    }
    requestDraw()
  }, [canAnimate, isInteractive, requestDraw])

  const beginPinch = useCallback(() => {
    const engine = engineRef.current!
    const [p1, p2] = [...engine.activePointers.values()]
    if (!p1 || !p2) return
    const a = canvasPoint(p1.x, p1.y)
    const b = canvasPoint(p2.x, p2.y)
    if (engine.drag?.moved) setTurning(false)
    engine.drag = null
    engine.pinch = {
      startDist: Math.max(1, Math.hypot(b.x - a.x, b.y - a.y)),
      startZoom: engine.targetZoom,
      lastMidX: (a.x + b.x) / 2,
      lastMidY: (a.y + b.y) / 2,
    }
    engine.velocity = 0
    engine.panVelU = 0
    engine.panVelV = 0
    engine.resetting = false
    setActiveBar(-1, null, false)
  }, [canvasPoint, setActiveBar, setTurning])

  const handlePointerDown = useCallback((event: React.PointerEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    if (!isInteractive()) return
    const isRightButton = event.pointerType === 'mouse' && event.button === 2
    if (event.pointerType === 'mouse' && event.button !== 0 && !isRightButton) return
    if (event.pointerType === 'mouse') {
      // preventDefault keeps the press from selecting or dragging, and with it the focus a press
      // would give the canvas: hand that focus back, so the keyboard day browsing keeps working.
      event.preventDefault()
      event.currentTarget.focus()
    }

    engine.activePointers.set(event.pointerId, { x: event.clientX, y: event.clientY })
    if (event.pointerType !== 'touch' && typeof event.currentTarget.setPointerCapture === 'function') {
      try {
        event.currentTarget.setPointerCapture(event.pointerId)
      } catch {
        // Synthetic pointer events have no active pointer to capture.
      }
    }

    if (engine.activePointers.size >= 2) {
      if (engine.activePointers.size === 2) beginPinch()
      return
    }

    const fit = engine.extent ?? engine.restExtent
    let canPan = false
    if (fit) {
      const { availW, availH } = stageBox(engine)
      const scale = Math.min(availW / fit.w, availH / fit.h) * engine.zoom
      const limits = clampIsoPan(engine.panU, engine.panV, fit, availW, availH, scale, engine.columns, ISO.azimuth + engine.turn, ISO.tilt)
      canPan = limits.maxPanU > 0.05 || limits.maxPanV > 0.05
    }
    const mode: 'pan' | 'rotate' = (isRightButton || event.shiftKey || !canPan) ? 'rotate' : 'pan'

    engine.drag = {
      pointerId: event.pointerId,
      mode,
      lastX: event.clientX,
      lastY: event.clientY,
      startX: event.clientX,
      startY: event.clientY,
      moved: false,
      lastAt: nowMs(),
      pointerType: event.pointerType,
      isRightButton,
    }
    engine.velocity = 0
    engine.panVelU = 0
    engine.panVelV = 0
    engine.resetting = false
  }, [beginPinch, isInteractive])

  const handlePointerMove = useCallback((event: React.PointerEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    if (engine.transitionMode === 'exiting') return

    if (engine.activePointers.has(event.pointerId)) {
      engine.activePointers.set(event.pointerId, { x: event.clientX, y: event.clientY })
    }

    if (engine.pinch) {
      const [c1, c2] = [...engine.activePointers.values()]
      if (!c1 || !c2) return
      const p1 = canvasPoint(c1.x, c1.y)
      const p2 = canvasPoint(c2.x, c2.y)
      const dist = Math.max(1, Math.hypot(p2.x - p1.x, p2.y - p1.y))
      const midX = (p1.x + p2.x) / 2
      const midY = (p1.y + p2.y) / 2
      const fit = engine.extent ?? engine.restExtent
      if (fit && engine.width > 0 && engine.height > 0) {
        const { availW, availH } = stageBox(engine)
        const baseScale = Math.min(availW / fit.w, availH / fit.h)
        const nextZoom = clamp(engine.pinch.startZoom * (dist / engine.pinch.startDist), ISO.minZoom, ISO.maxZoom)
        const scale = Math.max(1e-4, baseScale * engine.targetZoom)
        const panAdjusted: IsoCamera = {
          zoom: engine.targetZoom,
          panU: engine.targetPanU - (midX - engine.pinch.lastMidX) / scale,
          panV: engine.targetPanV - (midY - engine.pinch.lastMidY) / scale,
        }
        const nextCam = zoomIsoAtPoint(
          panAdjusted,
          nextZoom,
          midX,
          midY,
          engine.width,
          engine.height,
          fit,
          baseScale,
          engine.columns,
          ISO.azimuth + engine.turn,
          ISO.tilt,
        )
        engine.targetZoom = nextCam.zoom
        engine.zoom = nextCam.zoom
        engine.targetPanU = nextCam.panU
        engine.targetPanV = nextCam.panV
        engine.panU = nextCam.panU
        engine.panV = nextCam.panV
        engine.hasUserAdjustedCamera = true
        engine.cameraHint = null
      }
      engine.pinch.lastMidX = midX
      engine.pinch.lastMidY = midY
      requestDraw()
      return
    }

    const { drag } = engine
    if (drag && drag.pointerId === event.pointerId) {
      const distMoved = Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY)
      if (!drag.moved && distMoved < DRAG_SLOP_PX) return
      if (!drag.moved) {
        if (drag.pointerType === 'touch') {
          if (Math.abs(event.clientY - drag.startY) > Math.abs(event.clientX - drag.startX)) {
            engine.drag = null
            return
          }
          if (typeof event.currentTarget.setPointerCapture === 'function') {
            try {
              event.currentTarget.setPointerCapture(event.pointerId)
            } catch {
              // Synthetic pointer events have no active pointer to capture.
            }
          }
        }
        drag.moved = true
        if (drag.isRightButton) engine.suppressNextContextMenu = true
        setTurning(true)
        setActiveBar(-1, null, false)
      }
      const now = nowMs()
      const dt = Math.max((now - drag.lastAt) / 1000, 0.008)
      const dx = event.clientX - drag.lastX
      const dy = event.clientY - drag.lastY

      if (drag.mode === 'rotate') {
        const degrees = dx * 0.22
        engine.turn = clamp(engine.turn + degrees, -ISO.maxTurn, ISO.maxTurn)
        engine.velocity = engine.velocity * 0.6 + (degrees / dt) * 0.4
      } else {
        const fit = engine.extent ?? engine.restExtent
        if (fit && engine.width > 0 && engine.height > 0) {
          const { availW, availH } = stageBox(engine)
          const safeScale = Math.max(1e-4, Math.min(availW / fit.w, availH / fit.h) * engine.zoom)
          const deltaU = -dx / safeScale
          const deltaV = -dy / safeScale
          const clamped = clampIsoPan(
            engine.targetPanU + deltaU,
            engine.targetPanV + deltaV,
            fit,
            availW,
            availH,
            safeScale,
            engine.columns,
            ISO.azimuth + engine.turn,
            ISO.tilt,
          )
          engine.targetPanU = clamped.panU
          engine.targetPanV = clamped.panV
          engine.panU = clamped.panU
          engine.panV = clamped.panV
          engine.panVelU = engine.panVelU * 0.6 + (deltaU / dt) * 0.4
          engine.panVelV = engine.panVelV * 0.6 + (deltaV / dt) * 0.4
          engine.hasUserAdjustedCamera = true
          engine.cameraHint = null
        }
      }

      drag.lastX = event.clientX
      drag.lastY = event.clientY
      drag.lastAt = now
      requestDraw()
      return
    }

    if (event.pointerType === 'touch' || !isInteractive()) return
    if (engine.pinned >= 0 || !engine.lastPrism) return
    const point = canvasPoint(event.clientX, event.clientY)
    const index = isoPickBar(engine.bars, engine.order, engine.lastPrism, point.x, point.y)
    if (index !== engine.active) setActiveBar(index, index >= 0 ? 'pointer' : null, false)
  }, [canvasPoint, isInteractive, requestDraw, setActiveBar, setTurning])

  const finishPointer = useCallback((event: React.PointerEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    engine.activePointers.delete(event.pointerId)

    if (engine.pinch) {
      if (engine.activePointers.size >= 2) return
      engine.pinch = null
      const remaining = engine.activePointers.entries().next()
      if (!remaining.done && event.type !== 'pointercancel') {
        const [pointerId, point] = remaining.value
        engine.drag = {
          pointerId,
          mode: 'pan',
          lastX: point.x,
          lastY: point.y,
          startX: point.x,
          startY: point.y,
          moved: true,
          lastAt: nowMs(),
          pointerType: 'touch',
          isRightButton: false,
        }
      }
      requestDraw()
      return
    }

    const { drag } = engine
    if (!drag || drag.pointerId !== event.pointerId) return
    engine.drag = null
    if (drag.moved) {
      setTurning(false)
      if (nowMs() - drag.lastAt > 80) {
        engine.velocity = 0
        engine.panVelU = 0
        engine.panVelV = 0
      }
      requestDraw()
      return
    }
    if (event.type === 'pointercancel' || drag.isRightButton || !engine.lastPrism) return

    const point = canvasPoint(event.clientX, event.clientY)
    const touchPad = drag.pointerType === 'touch' || drag.pointerType === 'pen' ? TOUCH_PICK_PADDING_PX : 0
    const index = isoPickBar(engine.bars, engine.order, engine.lastPrism, point.x, point.y, touchPad)
    if (index >= 0) {
      if (index === engine.pinned) {
        setActiveBar(drag.pointerType === 'mouse' ? index : -1, drag.pointerType === 'mouse' ? 'pointer' : null, false)
      } else {
        setActiveBar(index, drag.pointerType === 'mouse' ? 'pointer' : 'touch', true)
      }
    } else if (engine.pinned >= 0) {
      setActiveBar(-1, null, false)
    }
  }, [canvasPoint, requestDraw, setActiveBar, setTurning])

  const handleContextMenu = useCallback((event: React.MouseEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    if (engine.suppressNextContextMenu) {
      engine.suppressNextContextMenu = false
      event.preventDefault()
    }
  }, [])

  const handlePointerLeave = useCallback((event: React.PointerEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    if (event.pointerType === 'touch' || engine.drag || engine.pinned >= 0) return
    if (engine.source === 'pointer') setActiveBar(-1, null, false)
  }, [setActiveBar])

  const handleKeyDown = useCallback((event: React.KeyboardEvent<HTMLCanvasElement>) => {
    const engine = engineRef.current!
    if (engine.bars.length === 0 || engine.transitionMode === 'exiting') return
    if (event.ctrlKey || event.metaKey || event.altKey) return

    if (event.key === 'Escape') {
      if (engine.active < 0) return
      event.preventDefault()
      setActiveBar(-1, null, false)
      return
    }

    if (event.key === '+' || event.key === '=' || event.key === '-' || event.key === '_') {
      event.preventDefault()
      zoomByStep(event.key === '+' || event.key === '=' ? 1 : -1)
      return
    }
    if (event.key === '0') {
      event.preventDefault()
      handleResetView()
      return
    }

    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      const targetIdx = engine.active >= 0
        ? engine.active
        : (engine.barIndexByDay.get(heatFocusDay(callbacksRef.current.cells, null) ?? '') ?? engine.bars.length - 1)
      if (targetIdx >= 0) {
        const shouldPin = engine.pinned !== targetIdx
        setActiveBar(targetIdx, 'key', shouldPin)
      }
      return
    }

    if (event.shiftKey && (event.key === 'ArrowLeft' || event.key === 'ArrowRight')) {
      event.preventDefault()
      if (!isInteractive()) return
      const delta = event.key === 'ArrowRight' ? KEY_TURN_STEP_DEG : -KEY_TURN_STEP_DEG
      const nextTurn = clamp(engine.turn + delta, -ISO.maxTurn, ISO.maxTurn)
      if (nextTurn !== engine.turn) {
        engine.turn = nextTurn
        engine.velocity = 0
        engine.resetting = false
        requestDraw()
      }
      return
    }

    const moveKeys = ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End'] as const
    const key = moveKeys.find((candidate) => candidate === event.key)
    if (!key) return
    event.preventDefault()

    const orderedCells = callbacksRef.current.cells
    const currentDay = engine.active >= 0 ? engine.bars[engine.active]?.day ?? null : null
    const nextDay = key === 'Home'
      ? orderedCells[0]?.day ?? null
      : key === 'End'
        ? orderedCells[orderedCells.length - 1]?.day ?? null
        : currentDay === null
          ? heatFocusDay(orderedCells, null)
          : heatMoveFocus(orderedCells, currentDay, key)
    if (!nextDay) return
    const nextIdx = engine.barIndexByDay.get(nextDay)
    if (nextIdx !== undefined) setActiveBar(nextIdx, 'key', false)
  }, [handleResetView, isInteractive, requestDraw, setActiveBar, zoomByStep])

  const handleBlur = useCallback(() => {
    const engine = engineRef.current!
    if (engine.source === 'key' && engine.pinned < 0) setActiveBar(-1, null, false)
  }, [setActiveBar])

  const handleZoomIn = useCallback(() => zoomByStep(1), [zoomByStep])
  const handleZoomOut = useCallback(() => zoomByStep(-1), [zoomByStep])

  return (
    <div
      ref={stageRef}
      className={`ov-heat-3d-stage${transitionMode === 'exiting' ? ' ov-heat-3d-exiting' : ''}`}
    >
      <canvas
        ref={canvasRef}
        className="ov-heat-3d-canvas"
        tabIndex={transitionMode === 'exiting' ? -1 : 0}
        role="img"
        aria-label={canvasLabel}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={finishPointer}
        onPointerCancel={finishPointer}
        onPointerLeave={handlePointerLeave}
        onContextMenu={handleContextMenu}
        onDoubleClick={handleResetView}
        onKeyDown={handleKeyDown}
        onBlur={handleBlur}
      />
      {transitionMode !== 'exiting' && (
        <div className="ov-heat-3d-tools">
          {canReset && (
            <button
              type="button"
              className="icon-button ov-heat-tool"
              aria-label={t('dashHeatResetView')}
              title={t('dashHeatResetView')}
              onClick={handleResetView}
            >
              <RotateCcw size={14} aria-hidden="true" />
            </button>
          )}
          <button
            type="button"
            className="icon-button ov-heat-tool"
            aria-label={t('dashHeatZoomOut')}
            title={t('dashHeatZoomOut')}
            disabled={!zoomBounds.canZoomOut}
            onClick={handleZoomOut}
          >
            <Minus size={14} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="icon-button ov-heat-tool"
            aria-label={t('dashHeatZoomIn')}
            title={t('dashHeatZoomIn')}
            disabled={!zoomBounds.canZoomIn}
            onClick={handleZoomIn}
          >
            <Plus size={14} aria-hidden="true" />
          </button>
        </div>
      )}
      <span className="sr-only" aria-live="polite">{liveAnnouncement}</span>
      {legendHost ? createPortal(<canvas ref={legendCanvasRef} className="ov-heat-legend-3d" aria-hidden="true" />, legendHost) : null}
    </div>
  )
}
