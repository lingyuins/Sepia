/**
 * Ported from Oh-My-CPA's features/dashboard/components/TokenHeatmap.tsx and the heatmap
 * section of features/dashboard/components/dashboard.css.
 *
 * The Overview "Token activity" widget: a Monday-first contribution grid whose squares carry
 * the square-root token ramp, a month axis, a roving tab stop and an anchored readout, plus
 * the lazily loaded 3D view it hands its squares to.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { createPortal } from 'react-dom'
import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import type { Heat3DActiveAnchor } from './OverviewHeatmap3D'
import {
  HEAT_LEGEND_STEPS,
  buildHeatGrid,
  fitHeatField,
  heatColumnCount,
  heatDayKey,
  heatFocusDay,
  heatMonthLabels,
  heatMoveFocus,
  heatQuietStep,
  heatRampMax,
} from '../overview-heat'
import type { HeatCell, HeatFlatGeometry, HeatViewportHint, TokenHeatDay } from '../overview-heat'
import './overview-heat.css'

export type { TokenHeatDay } from '../overview-heat'

const LazyHeatmap3D = lazy(() => import('./OverviewHeatmap3D'))

const WEEKDAY_KEYS = [
  'weekdayMon',
  'weekdayTue',
  'weekdayWed',
  'weekdayThu',
  'weekdayFri',
  'weekdaySat',
  'weekdaySun',
] as const

const TOOLTIP_DAY_OPTIONS: Intl.DateTimeFormatOptions = Object.freeze({ year: 'numeric', month: 'long', day: 'numeric' })
const MONTH_LABEL_OPTIONS: Intl.DateTimeFormatOptions = Object.freeze({ month: 'short' })
const CELL_DAY_OPTIONS: Intl.DateTimeFormatOptions = Object.freeze({ year: 'numeric', month: 'short', day: 'numeric' })

/** Past any width the field can have, clamped by the browser to the newest column. */
const HEAT_SCROLL_END = 1_000_000
const GRID_EXIT_TRANSITION_MS = 140
const ISO_EXIT_FALLBACK_MS = 900
const HINT_CUE_MS = 1400

/** The modifier a wheel needs to zoom, named the way the platform's keyboard prints it. */
const ZOOM_MODIFIER_KEY = typeof navigator !== 'undefined'
  && /Mac|iPhone|iPad|iPod/.test(
    (navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData?.platform || navigator.platform || '',
  )
  ? '⌘'
  : 'Ctrl'

type HeatView = 'grid' | '3d'
type HeatViewPhase = 'idle-grid' | 'to-3d' | 'idle-3d' | 'to-grid'

const dateFormatters = new Map<string, Intl.DateTimeFormat>()
const numberFormatters = new Map<string, Intl.NumberFormat>()

function dateFormatter(locale: string, options: Intl.DateTimeFormatOptions): Intl.DateTimeFormat {
  const key = `${locale}|${JSON.stringify(options)}`
  const cached = dateFormatters.get(key)
  if (cached) return cached
  const next = new Intl.DateTimeFormat(locale, { timeZone: 'UTC', ...options })
  dateFormatters.set(key, next)
  return next
}

function dayDate(day: string): Date {
  const [year, month, date] = day.split('-').map(Number)
  return new Date(Date.UTC(year ?? 1970, (month ?? 1) - 1, date ?? 1))
}

function formatDay(day: string, locale: string, options: Intl.DateTimeFormatOptions): string {
  return dateFormatter(locale, options).format(dayDate(day))
}

function full(value: number, locale: string): string {
  const cached = numberFormatters.get(locale)
  if (cached) return cached.format(value)
  const next = new Intl.NumberFormat(locale)
  numberFormatters.set(locale, next)
  return next.format(value)
}

function compactTokens(value: number, locale: string): string {
  const key = `${locale}|compact`
  const cached = numberFormatters.get(key)
  if (cached) return cached.format(value)
  const next = new Intl.NumberFormat(locale, { notation: 'compact', maximumFractionDigits: 1 })
  numberFormatters.set(key, next)
  return next.format(value)
}

function pixels(value: string): number {
  const parsed = Number.parseFloat(value)
  return Number.isFinite(parsed) ? parsed : 0
}

/**
 * Measures where the grid's squares sit inside the stage, for the 3D tip-over to start or land on.
 * Read from the laid-out DOM rather than re-derived from tokens: the fractional tracks, a
 * stretched week gap and the current scroll offset are all already resolved there.
 */
function measureFlatGeometry(
  stage: HTMLElement | null,
  scroller: HTMLElement | null,
  grid: HTMLElement | null,
  columns: number,
): HeatFlatGeometry | null {
  if (!stage || !scroller || !grid || columns <= 0) return null
  const stageRect = stage.getBoundingClientRect()
  const gridRect = grid.getBoundingClientRect()
  if (!(gridRect.width > 0) || !(gridRect.height > 0)) return null
  const gridStyle = getComputedStyle(grid)
  const columnGap = pixels(gridStyle.columnGap)
  const rowGap = pixels(gridStyle.rowGap)
  const colPitch = (gridRect.width + columnGap) / columns
  const rowPitch = (gridRect.height + rowGap) / 7
  const cell = rowPitch - rowGap
  const firstCell = grid.querySelector<HTMLElement>('.ov-heat-cell')
  const radius = firstCell ? pixels(getComputedStyle(firstCell).borderTopLeftRadius) : 0
  const gutter = scroller.querySelector<HTMLElement>('.ov-heat-weekdays')
  const clipLeft = gutter ? gutter.getBoundingClientRect().right - stageRect.left : 0
  const month = scroller.querySelector<HTMLElement>('.ov-heat-month')
  if (!(cell > 0) || !(colPitch > 0)) return null
  return {
    originX: gridRect.left - stageRect.left,
    originY: gridRect.top - stageRect.top,
    colPitch,
    rowPitch,
    cell,
    radius,
    clipLeft,
    monthTop: month ? month.getBoundingClientRect().top - stageRect.top : null,
  }
}

function HeatReadout({ day, locale }: { day: TokenHeatDay; locale: string }) {
  const t = useTranslation()
  const date = formatDay(heatDayKey(day.time), locale, TOOLTIP_DAY_OPTIONS)
  const exactTokens = full(day.tokens, locale)
  const compact = compactTokens(day.tokens, locale)
  return (
    <div className="ov-heat-tip">
      <div className="ov-heat-tip-heading">{date}</div>
      <dl className="ov-heat-tip-rows">
        <div className="ov-heat-tip-row">
          <dt>{t('dashHeatTipRequests')}</dt>
          <dd className="tabular">{full(day.requests, locale)}</dd>
        </div>
        <div className="ov-heat-tip-row">
          <dt>{t('dashHeatTipTokens')}</dt>
          <dd className="tabular" title={exactTokens}>{compact}</dd>
        </div>
      </dl>
    </div>
  )
}

/**
 * The anchored readout. Sepia has no tooltip primitive, so the small pieces the heatmap needs
 * live here: a fixed portal, a measured placement above the anchor, outside-pointer and Escape
 * dismissal, and an `aria-describedby` link back to the cell or canvas.
 */
function HeatPopup({
  day,
  locale,
  anchorElement,
  anchorRect,
  onClose,
}: {
  day: TokenHeatDay
  locale: string
  anchorElement: HTMLElement
  anchorRect: () => DOMRect
  onClose: () => void
}) {
  const popupRef = useRef<HTMLDivElement | null>(null)
  const [position, setPosition] = useState<{ left: number; top: number } | null>(null)
  const popupId = useRef(`ov-heat-tip-${Math.random().toString(36).slice(2)}`).current

  useLayoutEffect(() => {
    const update = () => {
      const rect = anchorRect()
      const node = popupRef.current
      const width = node?.offsetWidth ?? 200
      const height = node?.offsetHeight ?? 80
      const margin = 8
      const left = Math.min(Math.max(margin, rect.left + rect.width / 2 - width / 2), window.innerWidth - width - margin)
      let top = rect.top - height - 6
      if (top < margin) top = rect.bottom + 6
      setPosition({ left, top })
    }
    update()
    window.addEventListener('resize', update)
    window.addEventListener('scroll', update, true)
    return () => {
      window.removeEventListener('resize', update)
      window.removeEventListener('scroll', update, true)
    }
  }, [anchorRect, day])

  useEffect(() => {
    anchorElement.setAttribute('aria-describedby', popupId)
    anchorElement.setAttribute('data-popup-open', '')
    const dismissOutside = (event: PointerEvent) => {
      const node = event.target
      if (!(node instanceof Node)) return
      if (anchorElement.contains(node) || popupRef.current?.contains(node)) return
      onClose()
    }
    const dismissEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      onClose()
    }
    document.addEventListener('pointerdown', dismissOutside, true)
    document.addEventListener('keydown', dismissEscape)
    return () => {
      anchorElement.removeAttribute('aria-describedby')
      anchorElement.removeAttribute('data-popup-open')
      document.removeEventListener('pointerdown', dismissOutside, true)
      document.removeEventListener('keydown', dismissEscape)
    }
  }, [anchorElement, onClose, popupId])

  return createPortal(
    <div
      ref={popupRef}
      id={popupId}
      className="ov-heat-tip-pop"
      role="tooltip"
      style={position
        ? { '--ov-heat-tip-left': `${position.left}px`, '--ov-heat-tip-top': `${position.top}px` } as React.CSSProperties
        : { '--ov-heat-tip-left': '-9999px', '--ov-heat-tip-top': '-9999px' } as React.CSSProperties}
    >
      <HeatReadout day={day} locale={locale} />
    </div>,
    document.body,
  )
}

type HeatPopupTarget = { day: string; element: HTMLElement }

export function OverviewTokenHeatmap({
  days,
  failed = false,
  onRetry,
}: {
  days: TokenHeatDay[]
  failed?: boolean
  onRetry?: () => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  const { settings } = useWorkspace()
  const reducedMotion = settings.reducedMotion

  const [view, setView] = useState<HeatView>('grid')
  const [phase, setPhase] = useState<HeatViewPhase>('idle-grid')
  const [failure, setFailure] = useState<'load' | 'context' | null>(null)
  const [loading3d, setLoading3d] = useState(false)
  const [retrySeq, setRetrySeq] = useState(0)
  const [focusDay, setFocusDay] = useState<string | null>(null)
  const [popup, setPopup] = useState<HeatPopupTarget | null>(null)
  const [active3d, setActive3d] = useState<Heat3DActiveAnchor | null>(null)
  const [legendHost, setLegendHost] = useState<HTMLSpanElement | null>(null)

  const stageRef = useRef<HTMLDivElement | null>(null)
  const gridRef = useRef<HTMLDivElement | null>(null)
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const hintRef = useRef<HTMLSpanElement | null>(null)
  const hintCueTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const transitionTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const switchSeqRef = useRef(0)
  const phaseRef = useRef<HeatViewPhase>(phase)
  phaseRef.current = phase
  const popupRef = useRef<HeatPopupTarget | null>(popup)
  popupRef.current = popup
  const isPinnedToNewest = useRef(true)
  const gridMetricsRef = useRef({
    isScrollable: false,
    fieldWidth: 0,
    cell: 0,
    columnGap: 0,
    scrollLeft: 0,
    newestOffset: 0,
  })
  const sharedViewportRef = useRef<HeatViewportHint | null>(null)
  const pendingGridViewportRef = useRef<HeatViewportHint | null>(null)
  const flatGeometryRef = useRef<HeatFlatGeometry | null>(null)
  const isFlatMeasurePendingRef = useRef(false)

  const cells = useMemo(() => buildHeatGrid(days), [days])
  const columns = useMemo(() => heatColumnCount(cells), [cells])
  const entries = useMemo(() => {
    const map = new Map<string, TokenHeatDay>()
    for (const entry of days) map.set(heatDayKey(entry.time), entry)
    return map
  }, [days])
  const rampMax = useMemo(() => heatRampMax(days.map((entry) => entry.tokens)), [days])
  const resolvedFocus = heatFocusDay(cells, focusDay)
  const monthLabels = useMemo(
    () => heatMonthLabels(cells, columns, (day) => formatDay(day, locale, MONTH_LABEL_OPTIONS)),
    [cells, columns, locale],
  )

  const clearTransitionTimer = useCallback(() => {
    if (transitionTimerRef.current !== undefined) {
      clearTimeout(transitionTimerRef.current)
      transitionTimerRef.current = undefined
    }
  }, [])

  useEffect(() => () => {
    clearTransitionTimer()
    if (hintCueTimerRef.current !== undefined) clearTimeout(hintCueTimerRef.current)
  }, [clearTransitionTimer])

  const getFlatGeometry = useCallback(() => flatGeometryRef.current, [])

  const measureGridGeometry = useCallback(() => {
    flatGeometryRef.current = measureFlatGeometry(stageRef.current, scrollRef.current, gridRef.current, columns)
  }, [columns])

  const cueZoomHint = useCallback(() => {
    const hint = hintRef.current
    if (!hint) return
    hint.setAttribute('data-cued', '')
    if (hintCueTimerRef.current !== undefined) clearTimeout(hintCueTimerRef.current)
    hintCueTimerRef.current = setTimeout(() => {
      hintCueTimerRef.current = undefined
      hint.removeAttribute('data-cued')
    }, HINT_CUE_MS)
  }, [])

  const captureGridViewportHint = useCallback((): HeatViewportHint => {
    const metrics = gridMetricsRef.current
    const total = Math.max(columns, 1)
    if (!metrics.isScrollable || !(metrics.cell > 0)) {
      return { startColumn: 0, endColumn: total - 1, totalColumns: total, isPinnedToNewest: true }
    }
    const pitch = metrics.cell + metrics.columnGap
    const visibleColumns = Math.max(1, Math.min(total, (metrics.fieldWidth + metrics.columnGap) / pitch))
    const maxStart = Math.max(0, total - visibleColumns)
    const scrollLeft = scrollRef.current ? scrollRef.current.scrollLeft : metrics.scrollLeft
    const pinned = isPinnedToNewest.current || scrollLeft >= metrics.newestOffset - 2
    const startColumn = pinned ? maxStart : Math.min(Math.max(0, scrollLeft / pitch), maxStart)
    const endColumn = Math.min(total - 1, startColumn + visibleColumns - 1)
    return {
      startColumn,
      endColumn,
      totalColumns: total,
      isPinnedToNewest: pinned,
    }
  }, [columns])

  const switchTo3d = useCallback(() => {
    clearTransitionTimer()
    const seq = ++switchSeqRef.current
    setFailure(null)
    setLoading3d(true)
    void import('./OverviewHeatmap3D').then(
      () => {
        setLoading3d(false)
        if (switchSeqRef.current !== seq) return
        if (phaseRef.current === 'idle-3d') return
        if (reducedMotion) {
          setPhase('idle-3d')
          return
        }
        if (phaseRef.current === 'idle-grid') {
          sharedViewportRef.current = captureGridViewportHint()
          measureGridGeometry()
        }
        setPhase('to-3d')
        transitionTimerRef.current = setTimeout(() => {
          transitionTimerRef.current = undefined
          if (switchSeqRef.current === seq) setPhase('idle-3d')
        }, GRID_EXIT_TRANSITION_MS)
      },
      () => {
        setLoading3d(false)
        if (switchSeqRef.current !== seq) return
        clearTransitionTimer()
        setFailure('load')
        setPhase('idle-grid')
      },
    )
  }, [captureGridViewportHint, clearTransitionTimer, measureGridGeometry, reducedMotion])

  const switchToGrid = useCallback(() => {
    clearTransitionTimer()
    setLoading3d(false)
    const seq = ++switchSeqRef.current
    setFailure(null)
    if (phaseRef.current === 'idle-grid') return
    if (reducedMotion) {
      setPhase('idle-grid')
      return
    }
    setPhase('to-grid')
    transitionTimerRef.current = setTimeout(() => {
      transitionTimerRef.current = undefined
      if (switchSeqRef.current === seq) setPhase('idle-grid')
    }, ISO_EXIT_FALLBACK_MS)
  }, [clearTransitionTimer, reducedMotion])

  const handleViewChange = useCallback((next: HeatView) => {
    if (next === view && !(next === '3d' && failure)) return
    if (next === '3d') {
      if (phaseRef.current === 'idle-grid') {
        sharedViewportRef.current = captureGridViewportHint()
        measureGridGeometry()
      }
      pendingGridViewportRef.current = null
      isFlatMeasurePendingRef.current = false
      setPopup(null)
      setActive3d(null)
      setView('3d')
      switchTo3d()
      return
    }
    if (phaseRef.current === 'to-3d' || phaseRef.current === 'idle-grid') {
      pendingGridViewportRef.current = null
      isFlatMeasurePendingRef.current = false
    } else {
      pendingGridViewportRef.current = sharedViewportRef.current
      flatGeometryRef.current = null
      isFlatMeasurePendingRef.current = true
    }
    setPopup(null)
    setActive3d(null)
    setView('grid')
    switchToGrid()
  }, [captureGridViewportHint, failure, measureGridGeometry, switchTo3d, switchToGrid, view])

  const handle3dExitComplete = useCallback(() => {
    clearTransitionTimer()
    setPhase((current) => (current === 'to-grid' ? 'idle-grid' : current))
  }, [clearTransitionTimer])

  const handle3dUnavailable = useCallback(() => {
    clearTransitionTimer()
    setActive3d(null)
    setFailure('context')
    setPhase('idle-grid')
  }, [clearTransitionTimer])

  const handleRetry3d = useCallback(() => {
    setRetrySeq((count) => count + 1)
    switchTo3d()
  }, [switchTo3d])

  const handle3dViewportSync = useCallback((viewport: HeatViewportHint) => {
    sharedViewportRef.current = viewport
    if (pendingGridViewportRef.current) pendingGridViewportRef.current = viewport
  }, [])

  const showGrid = phase === 'idle-grid' || phase === 'to-3d' || phase === 'to-grid'
  const show3d = !failure && (phase === 'idle-3d' || phase === 'to-3d' || phase === 'to-grid')
  const transitionMode3d = phase === 'to-3d' ? 'entering' : phase === 'to-grid' ? 'exiting' : 'idle'

  useEffect(() => {
    if (popup && (!entries.has(popup.day) || !popup.element.isConnected)) setPopup(null)
  }, [entries, popup])

  useEffect(() => {
    if (focusDay === null) return
    const host = gridRef.current
    if (!host || !host.contains(document.activeElement)) return
    const cell = host.querySelector<HTMLElement>(`[data-day="${focusDay}"]`)
    if (cell && document.activeElement !== cell) {
      cell.focus()
      cell.scrollIntoView({ block: 'nearest', inline: 'nearest' })
    }
  }, [focusDay])

  // Sizes the cells to the panel and keeps today in view. The DOM order stays oldest-to-newest,
  // so the newest column is scrolled to instead of being rendered first.
  useEffect(() => {
    if (!showGrid || cells.length === 0) return undefined
    const container = scrollRef.current
    if (!container) return undefined
    const stage = stageRef.current
    let fittedWidth = -1
    let fittedHeight = -1
    let isScrollable = false
    let newestOffset = 0
    let pinFrame: number | undefined
    let measureFrame: number | undefined
    const appliedVars = { fieldMin: '', cell: '', columnGap: '' }

    const measureForExit = () => {
      if (!isFlatMeasurePendingRef.current) return
      if (measureFrame !== undefined) cancelAnimationFrame(measureFrame)
      measureFrame = requestAnimationFrame(() => {
        measureFrame = undefined
        if (!isFlatMeasurePendingRef.current || !container.isConnected) return
        isFlatMeasurePendingRef.current = false
        measureGridGeometry()
      })
    }

    const setVar = (key: keyof typeof appliedVars, name: string, nextValue: string) => {
      if (appliedVars[key] === nextValue) return
      appliedVars[key] = nextValue
      const target = key === 'fieldMin' && stage ? stage : container
      if (nextValue === '') target.style.removeProperty(name)
      else target.style.setProperty(name, nextValue)
    }

    const markOlderWeeks = (hasOlderWeeks: boolean) => {
      if (container.hasAttribute('data-has-older') !== hasOlderWeeks) {
        container.toggleAttribute('data-has-older', hasOlderWeeks)
      }
    }

    let cachedStyleBand: 'narrow' | 'wide' | null = null
    let cachedTokens = { gutter: 0, gap: 0, axis: 0, target: 0, max: 0 }

    const readLayoutTokens = () => {
      const band: 'narrow' | 'wide' = typeof window !== 'undefined' && window.innerWidth <= 900 ? 'narrow' : 'wide'
      if (cachedStyleBand === band) return cachedTokens
      const tokens = getComputedStyle(container)
      const readToken = (name: string) => Number.parseFloat(tokens.getPropertyValue(name)) || 0
      cachedStyleBand = band
      cachedTokens = {
        gutter: readToken('--ov-heat-label') + readToken('--ov-heat-label-gap'),
        gap: readToken('--ov-heat-gap'),
        axis: readToken('--ov-heat-axis'),
        target: readToken('--ov-heat-cell-target'),
        max: readToken('--ov-heat-cell-max'),
      }
      return cachedTokens
    }

    const fitCells = (width: number, height: number): boolean => {
      const { gutter, gap, axis, target, max } = readLayoutTokens()
      const fieldWidth = width - gutter
      const fit = fitHeatField(fieldWidth, height - axis, columns, target, gap, max)
      const cell = fit?.cell ?? (fieldWidth - (columns - 1) * gap) / columns
      setVar('fieldMin', '--ov-heat-field-min', `${axis + 7 * cell + 6 * gap}px`)
      if (fit === null) {
        setVar('cell', '--ov-heat-cell', '')
        setVar('columnGap', '--ov-heat-column-gap', '')
        newestOffset = 0
        gridMetricsRef.current = {
          isScrollable: false,
          fieldWidth,
          cell,
          columnGap: gap,
          scrollLeft: 0,
          newestOffset: 0,
        }
      } else {
        setVar('cell', '--ov-heat-cell', `${fit.cell}px`)
        setVar('columnGap', '--ov-heat-column-gap', `${fit.columnGap}px`)
        newestOffset = Math.max(0, gutter + columns * fit.cell + (columns - 1) * fit.columnGap - width)
        gridMetricsRef.current = {
          isScrollable: true,
          fieldWidth,
          cell: fit.cell,
          columnGap: fit.columnGap,
          scrollLeft: gridMetricsRef.current.scrollLeft,
          newestOffset,
        }
      }
      return fit !== null
    }

    const recordReaderPosition = () => {
      if (phaseRef.current !== 'idle-grid' || pinFrame !== undefined) return
      const offset = container.scrollLeft
      gridMetricsRef.current.scrollLeft = offset
      isPinnedToNewest.current = offset >= newestOffset - 2
      markOlderWeeks(offset > 1)
      sharedViewportRef.current = captureGridViewportHint()
    }

    const observer = new ResizeObserver((observerEntries) => {
      const box = observerEntries[observerEntries.length - 1]?.contentRect
      if (!box) return
      const width = Math.round(box.width)
      const height = Math.round(box.height)
      if (width <= 0) return
      if (width !== fittedWidth || Math.abs(height - fittedHeight) > 1) {
        fittedWidth = width
        fittedHeight = height
        isScrollable = fitCells(width, height)
      }
      if (container.hasAttribute('data-scrollable') !== isScrollable) {
        container.toggleAttribute('data-scrollable', isScrollable)
      }
      if (!isScrollable) {
        pendingGridViewportRef.current = null
        markOlderWeeks(false)
        measureForExit()
        return
      }
      const pendingViewport = pendingGridViewportRef.current
      if (pendingViewport) {
        pendingGridViewportRef.current = null
        const metrics = gridMetricsRef.current
        const pitch = metrics.cell + metrics.columnGap
        const visibleCols = pitch > 0 ? (metrics.fieldWidth + metrics.columnGap) / pitch : columns
        const focusCenter = (pendingViewport.startColumn + pendingViewport.endColumn) / 2
        const targetOffset = pendingViewport.isPinnedToNewest
          ? HEAT_SCROLL_END
          : pendingViewport.startColumn <= 0.5
            ? 0
            : Math.min(newestOffset, Math.max(0, (focusCenter - visibleCols / 2 + 0.5) * pitch))
        isPinnedToNewest.current = pendingViewport.isPinnedToNewest || targetOffset >= newestOffset - 2
        gridMetricsRef.current.scrollLeft = Math.min(targetOffset, newestOffset)
        markOlderWeeks(targetOffset > 1)
        if (pinFrame !== undefined) cancelAnimationFrame(pinFrame)
        pinFrame = requestAnimationFrame(() => {
          pinFrame = undefined
          if (!container.isConnected) return
          container.scrollLeft = targetOffset
        })
        measureForExit()
        return
      }
      if (isPinnedToNewest.current) {
        markOlderWeeks(newestOffset > 1)
        if (pinFrame !== undefined) cancelAnimationFrame(pinFrame)
        pinFrame = requestAnimationFrame(() => {
          pinFrame = undefined
          if (!container.isConnected || !isPinnedToNewest.current) return
          container.scrollLeft = HEAT_SCROLL_END
        })
      }
      measureForExit()
    })
    observer.observe(container)
    container.addEventListener('scroll', recordReaderPosition, { passive: true })
    return () => {
      observer.disconnect()
      if (pinFrame !== undefined) cancelAnimationFrame(pinFrame)
      if (measureFrame !== undefined) cancelAnimationFrame(measureFrame)
      container.removeEventListener('scroll', recordReaderPosition)
    }
  }, [captureGridViewportHint, cells.length, columns, measureGridGeometry, showGrid])

  const handleCellFocus = useCallback((day: string) => {
    setFocusDay((current) => (heatFocusDay(cells, current) === day ? current : day))
  }, [cells])

  const handleGridFocus = useCallback((event: React.FocusEvent<HTMLDivElement>) => {
    if (!(event.target instanceof HTMLElement)) return
    const day = event.target.dataset.day
    if (day) handleCellFocus(day)
  }, [handleCellFocus])

  const closePopup = useCallback(() => {
    const current = popupRef.current
    if (current) current.element.focus({ preventScroll: true })
    setPopup(null)
  }, [])

  const close3dPopup = useCallback(() => {
    setActive3d(null)
  }, [])

  const handleCellClick = useCallback((event: React.MouseEvent<HTMLDivElement>) => {
    if (!(event.target instanceof Element)) return
    const element = event.target.closest<HTMLElement>('[role="gridcell"]')
    const day = element?.dataset.day
    if (!element || !day || !gridRef.current?.contains(element) || !entries.has(day)) return
    setPopup((current) => (current?.element === element ? null : { day, element }))
  }, [entries])

  const handleKeyDown = useCallback((event: React.KeyboardEvent<HTMLDivElement>) => {
    if (!resolvedFocus) return
    if (!(event.target instanceof Element) || !event.target.matches('[role="gridcell"]')) return
    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      const cell = gridRef.current?.querySelector<HTMLElement>(`[data-day="${resolvedFocus}"]`)
      cell?.click()
      return
    }
    const keys = ['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Home', 'End'] as const
    const key = keys.find((candidate) => candidate === event.key)
    if (!key) return
    event.preventDefault()
    const next = heatMoveFocus(cells, resolvedFocus, key)
    if (!next) return
    setFocusDay(next)
  }, [cells, resolvedFocus])

  const cellsByRow = useMemo(() => {
    const rows: HeatCell[][] = Array.from({ length: WEEKDAY_KEYS.length }, () => [])
    for (const cell of cells) rows[cell.row]?.push(cell)
    return rows
  }, [cells])

  const renderCell = useCallback((cell: HeatCell) => {
    const entry = entries.get(cell.day)
    const measured = Boolean(entry && (entry.tokens > 0 || entry.requests > 0))
    const formattedDay = entry ? formatDay(cell.day, locale, CELL_DAY_OPTIONS) : ''
    const label = entry
      ? t('dashHeatCellLabel', {
        day: formattedDay,
        requests: full(entry.requests, locale),
        tokens: full(entry.tokens, locale),
      })
      : undefined
    const quietStep = measured ? heatQuietStep(entry?.tokens ?? 0, rampMax) : null
    return (
      <div
        key={cell.day}
        data-day={cell.day}
        role="gridcell"
        className={`ov-heat-cell ${quietStep === null ? 'ov-heat-cell-empty' : `ov-heat-cell-measured ov-heat-q${quietStep}`}`}
        tabIndex={cell.day === resolvedFocus ? 0 : -1}
        aria-label={label}
      />
    )
  }, [entries, locale, rampMax, resolvedFocus, t])

  const formatAriaLabel = useCallback((day: string) => {
    const entry = entries.get(day)
    if (!entry) return ''
    return t('dashHeatCellLabel', {
      day: formatDay(day, locale, CELL_DAY_OPTIONS),
      requests: full(entry.requests, locale),
      tokens: full(entry.tokens, locale),
    })
  }, [entries, locale, t])

  const cellRows = useMemo(
    () => (!showGrid
      ? null
      : cellsByRow.map((row, index) => (
        <div key={index} className="ov-heat-row" role="row" style={{ '--ov-heat-row': index + 1 } as React.CSSProperties}>
          {row.flatMap((cell, at) => {
            const gap = cell.column - (at === 0 ? 0 : row[at - 1].column + 1)
            return gap > 0
              ? [
                <span
                  key={`gap-${cell.day}`}
                  className="ov-heat-gap"
                  aria-hidden="true"
                  style={{ '--ov-heat-gap-span': gap } as React.CSSProperties}
                />,
                renderCell(cell),
              ]
              : [renderCell(cell)]
          })}
        </div>
      ))),
    [cellsByRow, renderCell, showGrid],
  )

  const popupEntry = popup ? entries.get(popup.day) : undefined
  const active3dEntry = active3d ? entries.get(active3d.day) : undefined

  return (
    <section className="ov-heat-panel" data-reduced-motion={reducedMotion ? 'true' : undefined}>
      <div className="ov-heat-inner">
        <div className="ov-heat-head">
          <span className="ov-heat-title">{t('dashHeatTitle')}</span>
          {days.length > 0 && (
            <div className="segmented" role="group" aria-label={t('dashHeatViewLabel')}>
              <button
                type="button"
                className={view === 'grid' ? 'active' : undefined}
                aria-pressed={view === 'grid'}
                onClick={() => handleViewChange('grid')}
              >
                {t('dashHeatViewGrid')}
              </button>
              <button
                type="button"
                className={view === '3d' ? 'active' : undefined}
                aria-pressed={view === '3d'}
                onClick={() => handleViewChange('3d')}
              >
                {t('dashHeatView3d')}
              </button>
            </div>
          )}
        </div>

        {failed && (
          <div className={days.length ? 'ov-heat-alert' : 'ov-heat-empty'} role="alert">
            <span>{t('dashHeatLoadError')}</span>
            {onRetry && <button type="button" className="button secondary ov-heat-alert-retry" onClick={onRetry}>{t('retry')}</button>}
          </div>
        )}
        {days.length === 0 ? (
          !failed && <div className="ov-heat-empty">{t('loading')}</div>
        ) : (
          <>
            {view === '3d' && failure && (
              <div className="ov-heat-alert" role="status">
                <span>{t(failure === 'context' ? 'dashHeatContext3dError' : 'dashHeatLoad3dError')}</span>
                {failure === 'load' && (
                  <button type="button" className="button secondary ov-heat-alert-retry" onClick={handleRetry3d}>
                    {t('retry')}
                  </button>
                )}
              </div>
            )}

            <div className="ov-heat-stage" ref={stageRef}>
              {showGrid && (
                <div
                  className={`ov-heat-scroll${phase === 'to-3d' ? ' ov-heat-scroll-exiting' : phase === 'to-grid' ? ' ov-heat-scroll-entering' : ''}`}
                  ref={scrollRef}
                  aria-hidden={show3d && view === '3d' ? true : undefined}
                  style={{ '--ov-heat-columns': columns } as React.CSSProperties}
                >
                  <div className="ov-heat-months" aria-hidden="true">
                    <span className="ov-heat-corner" />
                    <div className="ov-heat-month-track">
                      {monthLabels.map((entry) => (
                        <span
                          key={entry.column}
                          className={`ov-heat-month${entry.column === columns - 1 ? ' ov-heat-month-last' : ''}`}
                          style={{ '--ov-heat-column': entry.column + 1 } as React.CSSProperties}
                        >
                          {entry.label}
                        </span>
                      ))}
                    </div>
                  </div>

                  <div className="ov-heat-body">
                    <div className="ov-heat-weekdays" aria-hidden="true">
                      {WEEKDAY_KEYS.map((key, row) => (
                        <span
                          key={key}
                          className="ov-heat-weekday"
                          style={{ '--ov-heat-row': row + 1 } as React.CSSProperties}
                        >
                          {t(key)}
                        </span>
                      ))}
                    </div>

                    <div
                      ref={gridRef}
                      className="ov-heat-grid"
                      role="grid"
                      aria-label={t('dashHeatGridLabel')}
                      aria-readonly="true"
                      onKeyDown={handleKeyDown}
                      onClick={handleCellClick}
                      onFocus={handleGridFocus}
                    >
                      {cellRows}
                    </div>
                  </div>
                </div>
              )}

              {show3d && (
                <Suspense fallback={null}>
                  <LazyHeatmap3D
                    key={retrySeq}
                    cells={cells}
                    columns={columns}
                    entries={entries}
                    rampMax={rampMax}
                    monthLabels={monthLabels}
                    formatAriaLabel={formatAriaLabel}
                    canvasLabel={t('dashHeatCanvasLabel')}
                    pinnedDay={active3d?.pinned ? active3d.day : null}
                    initialViewport={sharedViewportRef.current}
                    transitionMode={transitionMode3d}
                    getFlatGeometry={getFlatGeometry}
                    reducedMotion={reducedMotion}
                    onExitComplete={handle3dExitComplete}
                    onViewportSync={handle3dViewportSync}
                    onWheelPassThrough={cueZoomHint}
                    onUnavailable={handle3dUnavailable}
                    legendHost={legendHost}
                    onActiveChange={setActive3d}
                  />
                </Suspense>
              )}

              {view === '3d' && !failure && active3d && active3dEntry && (
                <HeatPopup
                  key={`${active3d.day}:${active3d.pinned ? 'pin' : 'hover'}`}
                  day={active3dEntry}
                  locale={locale}
                  anchorElement={active3d.canvas}
                  anchorRect={() => {
                    const rect = active3d.canvas.getBoundingClientRect()
                    const left = rect.left + active3d.x
                    const top = rect.top + active3d.y
                    return {
                      x: left,
                      y: top,
                      left,
                      top,
                      right: left,
                      bottom: top,
                      width: 0,
                      height: 0,
                      toJSON: () => ({ x: left, y: top, left, top, right: left, bottom: top, width: 0, height: 0 }),
                    } as DOMRect
                  }}
                  onClose={close3dPopup}
                />
              )}

              {view === 'grid' && popup && popupEntry && (
                <HeatPopup
                  key={popup.day}
                  day={popupEntry}
                  locale={locale}
                  anchorElement={popup.element}
                  anchorRect={() => popup.element.getBoundingClientRect()}
                  onClose={closePopup}
                />
              )}
            </div>

            <div className="ov-heat-foot">
              {view === '3d' && !failure && (
                <span className="ov-heat-hint" ref={hintRef}>
                  <span className="ov-heat-hint-pointer">{t('dashHeatHint3d', { key: ZOOM_MODIFIER_KEY })}</span>
                  <span className="ov-heat-hint-touch">{t('dashHeatHint3dTouch')}</span>
                </span>
              )}
              <div className="ov-heat-legend" aria-hidden="true">
                <span>{t('dashHeatLegendLess')}</span>
                <span className="ov-heat-legend-scale" ref={setLegendHost}>
                  {HEAT_LEGEND_STEPS.map((step) => (
                    <i key={step} className={`ov-heat-legend-swatch ov-heat-q${step}`} />
                  ))}
                </span>
                <span>{t('dashHeatLegendMore')}</span>
              </div>
            </div>
            {loading3d && <span className="ov-heat-progress" aria-hidden="true" />}
          </>
        )}
      </div>
    </section>
  )
}
