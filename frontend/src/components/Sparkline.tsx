// The Overview's KPI trend chart: a monotone-curve sparkline with a readout
// that follows the pointer, the keys or a finger. Ported from Oh-My-CPA
// apps/web/src/shared/charts/DashboardTrendChart.tsx.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import { useWorkspace } from '../workspace'
import {
  buildMonotoneSparkline,
  clampSparklineTooltipX,
  fitSparklineDomain,
  resolveSparklineIndex,
  sparklineViewBoxToHostX,
  type SparklineFit,
} from '../overview-sparkline'
import { Readout } from './ChartReadout'

/** One bucket: `value` null when the bucket has no reading (a ratio over an idle bucket). */
export type SparkSample = { t: number; value: number | null; weight?: number }

export type SparkTone = 'accent' | 'success' | 'warn' | 'danger' | 'neutral'

const LOGICAL_WIDTH = 240
const TOOLTIP_FALLBACK_WIDTH = 136
const PLAIN_NUMBER_FORMAT = new Intl.NumberFormat('en')
const TONE_VARIABLE: Record<SparkTone, string> = {
  accent: 'var(--ov-accent)',
  success: 'var(--ov-success)',
  warn: 'var(--ov-warning)',
  danger: 'var(--ov-danger)',
  neutral: 'var(--ov-muted)',
}

type Hover = { index: number; hostWidth: number }
type TouchGesture = { x: number; y: number; wasVisible: boolean; index: number | null; moved: boolean }

export type SparklineProps = {
  samples: SparkSample[]
  ariaLabel: string
  tone?: SparkTone
  /** Logical height in px; the tile may stretch the slot taller. */
  height?: number
  /** Plots a ratio against its own range, each bucket weighted by its volume, instead of from zero. */
  fit?: SparklineFit
  label?: (timeMs: number) => string
  format?: (value: number) => string
}

// Pure logical coordinate geometry (`viewBox="0 0 240 H"` + `preserveAspectRatio="none"` +
// `vectorEffect="non-scaling-stroke"`): no layout reads on mount, the SVG simply fills its slot.
export function Sparkline({ samples, ariaLabel, tone = 'accent', height = 46, fit, label, format }: SparklineProps) {
  const { settings } = useWorkspace()
  const gradientId = `ov-spark-${useId().replace(/:/g, '')}`
  const geometry = useMemo(
    () => buildMonotoneSparkline(samples, LOGICAL_WIDTH, height, undefined, fit ? fitSparklineDomain(samples, fit) : undefined),
    [samples, height, fit],
  )

  const hostRef = useRef<HTMLDivElement | null>(null)
  const tooltipRef = useRef<HTMLDivElement | null>(null)
  const [hover, setHover] = useState<Hover | null>(null)
  const [isTouch, setIsTouch] = useState(false)
  const [tooltipWidth, setTooltipWidth] = useState(TOOLTIP_FALLBACK_WIDTH)
  const gesture = useRef<TouchGesture | null>(null)

  const dismiss = useCallback(() => {
    setHover(null)
    setIsTouch(false)
  }, [])

  // A finger's reading stays until the reader taps elsewhere, scrolls, leaves or presses Escape.
  useEffect(() => {
    if (!isTouch) return undefined
    const onOutside = (event: PointerEvent) => {
      if (event.target instanceof Node && !hostRef.current?.contains(event.target)) dismiss()
    }
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') dismiss()
    }
    document.addEventListener('pointerdown', onOutside, true)
    document.addEventListener('scroll', dismiss, { capture: true, passive: true })
    document.addEventListener('visibilitychange', dismiss)
    window.addEventListener('blur', dismiss)
    document.addEventListener('keydown', onKey, true)
    return () => {
      document.removeEventListener('pointerdown', onOutside, true)
      document.removeEventListener('scroll', dismiss, true)
      document.removeEventListener('visibilitychange', dismiss)
      window.removeEventListener('blur', dismiss)
      document.removeEventListener('keydown', onKey, true)
    }
  }, [isTouch, dismiss])

  const count = geometry.points.length
  const index = hover !== null && hover.index >= 0 && hover.index < count ? hover.index : null
  const active = index === null ? null : geometry.points[index]
  const formatHeading = label ?? ((at: number) => new Date(at).toLocaleString())
  const heading = active ? formatHeading(active.t) : ''
  const valueText = active ? (active.value === null ? '—' : (format?.(active.value) ?? PLAIN_NUMBER_FORMAT.format(active.value))) : ''

  useLayoutEffect(() => {
    if (index === null) return
    const width = Math.round(tooltipRef.current?.offsetWidth ?? 0)
    if (width > 0 && width !== tooltipWidth) setTooltipWidth(width)
  }, [index, heading, valueText, tooltipWidth])

  if (samples.length === 0) {
    return <div className="ov-chart-placeholder" style={{ height }} aria-hidden="true" />
  }

  const readHostWidth = (): number => hostRef.current?.getBoundingClientRect().width || LOGICAL_WIDTH

  const pick = (clientX: number): Hover | null => {
    const rect = hostRef.current?.getBoundingClientRect()
    if (!rect) return null
    const hostWidth = rect.width > 0 ? rect.width : LOGICAL_WIDTH
    const at = resolveSparklineIndex(clientX - rect.left, hostWidth, count)
    return at === null ? null : { index: at, hostWidth }
  }

  const show = (next: Hover | null) => setHover((prev) => (prev && next && prev.index === next.index && Math.abs(prev.hostWidth - next.hostWidth) < 1 ? prev : next))

  const hostWidth = hover?.hostWidth ?? LOGICAL_WIDTH
  const cursorX = active ? sparklineViewBoxToHostX(active.x, hostWidth, LOGICAL_WIDTH) : hostWidth / 2
  const left = active ? `${(active.x / LOGICAL_WIDTH) * 100}%` : '50%'
  const top = active && active.y !== null ? `${(active.y / height) * 100}%` : '50%'
  const tooltipX = active ? clampSparklineTooltipX(cursorX, hostWidth, tooltipWidth) : 0
  const { singlePoint } = geometry

  return (
    <div className="ov-chart-slot" style={{ minHeight: height }}>
      <div
        ref={hostRef}
        className="ov-spark"
        style={{ '--spark': TONE_VARIABLE[tone] } as CSSProperties}
        role="img"
        aria-label={ariaLabel}
        tabIndex={count > 0 ? 0 : undefined}
        onFocus={(event) => {
          if (hover !== null || count === 0) return
          // Keyboard focus reveals the latest bucket; a mouse focus rings nothing.
          if (typeof event.target.matches === 'function' && !event.target.matches(':focus-visible')) return
          setHover({ index: count - 1, hostWidth: readHostWidth() })
        }}
        onBlur={() => {
          if (!isTouch) setHover(null)
        }}
        onKeyDown={(event: ReactKeyboardEvent<HTMLDivElement>) => {
          if (count === 0) return
          if (event.key === 'Escape') {
            if (hover !== null) {
              event.preventDefault()
              setHover(null)
            }
            return
          }
          let next: number | null = null
          if (event.key === 'ArrowLeft') next = index === null ? count - 1 : Math.max(0, index - 1)
          else if (event.key === 'ArrowRight') next = index === null ? 0 : Math.min(count - 1, index + 1)
          else if (event.key === 'Home') next = 0
          else if (event.key === 'End') next = count - 1
          if (next !== null) {
            event.preventDefault()
            setHover({ index: next, hostWidth: readHostWidth() })
          }
        }}
        onPointerDown={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType === 'touch') {
            gesture.current = { x: event.clientX, y: event.clientY, wasVisible: isTouch && index !== null, index, moved: false }
            setIsTouch(true)
            setHover(pick(event.clientX))
          } else {
            gesture.current = null
          }
        }}
        onPointerMove={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType === 'touch') {
            const held = gesture.current
            if (!held) return
            const dx = Math.abs(event.clientX - held.x)
            const dy = Math.abs(event.clientY - held.y)
            if (dx > 6 || dy > 6) held.moved = true
            // A vertical drag is the page's scroll, not a reading.
            if (dy > 10 && dy > dx) {
              gesture.current = null
              dismiss()
              return
            }
            show(pick(event.clientX))
            return
          }
          show(pick(event.clientX))
        }}
        onPointerUp={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType !== 'touch' || !gesture.current) return
          const held = gesture.current
          gesture.current = null
          // A second tap on the same bucket closes the reading.
          if (!held.moved && held.wasVisible && held.index !== null && held.index === index) dismiss()
        }}
        onPointerLeave={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType !== 'touch') setHover(null)
        }}
      >
        <svg width="100%" height="100%" viewBox={`0 0 ${LOGICAL_WIDTH} ${height}`} preserveAspectRatio="none" aria-hidden="true">
          <defs>
            <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
              <stop className="ov-spark-stop" offset="0%" stopOpacity={0.2} />
              <stop className="ov-spark-stop" offset="100%" stopOpacity={0} />
            </linearGradient>
          </defs>
          {(geometry.linePath === '' || !geometry.hasPositiveValue) && (
            <line className="ov-spark-floor" x1={geometry.x0} x2={geometry.x1} y1={geometry.yBottom} y2={geometry.yBottom} vectorEffect="non-scaling-stroke" />
          )}
          {singlePoint && geometry.hasPositiveValue && (
            <line className="ov-spark-single" x1={singlePoint.x} x2={singlePoint.x} y1={geometry.yTop} y2={geometry.yBottom} vectorEffect="non-scaling-stroke" />
          )}
          {geometry.linePath !== '' && geometry.hasPositiveValue && <path d={geometry.areaPath} fill={`url(#${gradientId})`} />}
          {geometry.linePath !== '' && (
            <path className={`ov-spark-line${geometry.hasPositiveValue ? '' : ' is-idle'}`} d={geometry.linePath} vectorEffect="non-scaling-stroke" />
          )}
          {active && <line className="ov-spark-cursor" x1={active.x} x2={active.x} y1={geometry.yTop} y2={geometry.yBottom} vectorEffect="non-scaling-stroke" />}
        </svg>
        {singlePoint && (
          <span
            className={`ov-spark-dot${geometry.hasPositiveValue ? '' : ' is-idle'}`}
            aria-hidden="true"
            style={{
              left: `${(singlePoint.x / LOGICAL_WIDTH) * 100}%`,
              top: `${(singlePoint.y / height) * 100}%`,
              width: geometry.hasPositiveValue ? 7 : 5,
              height: geometry.hasPositiveValue ? 7 : 5,
            }}
          />
        )}
        {active && active.y !== null && <span className="ov-spark-dot is-active" aria-hidden="true" style={{ left, top }} />}
        <span className="sr-only" aria-live="polite" aria-atomic="true">
          {active ? `${heading}: ${valueText}` : ''}
        </span>
        {active && (
          <div
            ref={tooltipRef}
            className="ov-spark-tip"
            style={{ transform: `translate3d(${tooltipX}px, 0, 0)`, transition: settings.reducedMotion ? 'none' : undefined }}
          >
            <div className="ov-float">
              <Readout heading={heading} rows={[{ color: active.value !== null ? 'var(--spark)' : undefined, value: valueText }]} />
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
