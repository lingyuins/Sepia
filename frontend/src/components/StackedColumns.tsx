// The Overview's stacked column chart: one column per bucket, read by
// running along it. Ported from Oh-My-CPA apps/web/src/shared/charts/
// StackedColumns.tsx (+ StackedColumns.module.css), without its motion library:
// the eased growth runs on CSS transitions and the readout on a plain transform.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import { useWorkspace } from '../workspace'
import {
  DOCKED_PLOT_PX,
  SLIVER_PX,
  columnAt,
  dockedReadoutLeft,
  fitTicks,
  flatLayouts,
  layoutColumns,
  readoutLeft,
  segmentAt,
  stepColumn,
  stepSegment,
} from '../overview-columns'
import { Readout, type ReadoutContent } from './ChartReadout'

export type StackedSeries = { id: string; color: string }

export type StackedColumnsProps = {
  /** Stack order, foot first. */
  series: readonly StackedSeries[]
  /** One row per column, one value per series in `series` order. */
  values: ReadonlyArray<ReadonlyArray<number | null>>
  /** The chart's accessible name. */
  label: string
  /** The columns worth a time label; a narrow plot shows every so many of them. */
  tickIndices: readonly number[]
  tickLabel: (index: number) => string
  /** The readout for a column. */
  readout: (index: number) => ReadoutContent | null
  /** A series the reader chose: it stays lit in every column, the others step back while nothing is read. */
  focusedId?: string | null
  onPickSeries?: (id: string) => void
  onClear?: () => void
  /** Pixels; without it the chart fills its parent. */
  height?: number
  className?: string
}

/** Past this many segments an eased redraw costs more than a frame, so the drawing lands. */
const EASED_SEGMENT_LIMIT = 900
/** How far above a column's drawing a cursor still reads it, in pixels; higher is empty plot. */
const REACH_PX = 8
/** The air between a docked readout and the plot it reads. */
const DOCK_GAP_PX = 8

/**
 * What is being read: a column, and the series in it when the pointer or the keys are on one.
 * A finger's reading is pinned: it stays when the finger lifts, so the readout can be read and
 * its rows chosen, until a tap elsewhere or a scroll lets it go.
 */
interface Reading {
  at: number
  id: string | null
  isPinned?: boolean
}

export function StackedColumns({
  series,
  values,
  label,
  tickIndices,
  tickLabel,
  readout,
  focusedId = null,
  onPickSeries,
  onClear,
  height,
  className = '',
}: StackedColumnsProps) {
  const { settings } = useWorkspace()
  const count = values.length
  const maxTotal = useMemo(
    () => values.reduce((max, column) => Math.max(max, column.reduce<number>((sum, value) => sum + Math.max(0, value ?? 0), 0)), 0),
    [values],
  )
  const axisMax = maxTotal > 0 ? maxTotal : 1

  const plotRef = useRef<HTMLDivElement | null>(null)
  const readoutRef = useRef<HTMLDivElement | null>(null)

  // The plot's height decides which shares are too thin to draw; its width decides where the readout stands.
  const [plotSize, setPlotSize] = useState({ width: 0, height: 0 })
  useEffect(() => {
    const plot = plotRef.current
    if (!plot || typeof ResizeObserver === 'undefined') return undefined
    const observer = new ResizeObserver(([entry]) => {
      const size = { width: Math.round(entry.contentRect.width), height: Math.round(entry.contentRect.height) }
      setPlotSize((current) => (current.width === size.width && current.height === size.height ? current : size))
    })
    observer.observe(plot)
    return () => observer.disconnect()
  }, [])

  const minShare = plotSize.height > 0 ? SLIVER_PX / plotSize.height : 0
  const layouts = useMemo(() => layoutColumns(values, axisMax, minShare), [values, axisMax, minShare])

  // Grow out of the baseline once, the first time the chart is on screen.
  const [isGrown, setIsGrown] = useState(() => settings.reducedMotion || typeof IntersectionObserver === 'undefined')
  useEffect(() => {
    const plot = plotRef.current
    if (isGrown || !plot || typeof IntersectionObserver === 'undefined') return undefined
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          setIsGrown(true)
          observer.disconnect()
        }
      },
      { threshold: 0.2 },
    )
    observer.observe(plot)
    return () => observer.disconnect()
  }, [isGrown])
  const shownLayouts = useMemo(() => (isGrown ? layouts : flatLayouts(layouts)), [isGrown, layouts])

  const [reading, setReading] = useState<Reading | null>(null)
  const at = reading !== null && reading.at < count ? reading.at : null
  const readRank = at === null || !reading?.id ? -1 : series.findIndex((item) => item.id === reading.id)
  // A series no longer drawn in the column — gone from the stack or too thin — is not read.
  const rank = at !== null && readRank >= 0 && (shownLayouts[at]?.segments[readRank]?.h ?? 0) > 0 ? readRank : null
  const pickedId = rank === null ? null : series[rank]?.id ?? null
  const isPinned = at !== null && reading?.isPinned === true
  const idAt = (index: number | null) => (index === null ? null : series[index]?.id ?? null)

  const read = useCallback(
    (next: Reading | null) =>
      setReading((current) =>
        current?.at === next?.at && current?.id === next?.id && current?.isPinned === next?.isPinned ? current : next,
      ),
    [],
  )
  const clearReading = useCallback(() => setReading(null), [])
  const isDocked = plotSize.width > 0 && plotSize.width < DOCKED_PLOT_PX

  // The readout's size is read after each reading so its place beside the column is exact.
  const [readoutSize, setReadoutSize] = useState({ width: 0, height: 0 })
  useLayoutEffect(() => {
    const box = readoutRef.current
    if (at === null || !box) return
    const size = { width: box.offsetWidth, height: box.offsetHeight }
    setReadoutSize((current) => (current.width === size.width && current.height === size.height ? current : size))
  })

  // A docked readout takes its side when a reading starts, where there is more room.
  const [dockSide, setDockSide] = useState<'above' | 'below'>('above')
  useLayoutEffect(() => {
    const plot = plotRef.current
    if (at === null || !isDocked || !plot) return
    const box = plot.getBoundingClientRect()
    const roomAbove = box.top - DOCK_GAP_PX
    const roomBelow = window.innerHeight - box.bottom - DOCK_GAP_PX
    const next = roomAbove >= readoutSize.height || roomAbove >= roomBelow ? 'above' : 'below'
    setDockSide((current) => (current === next ? current : next))
  })

  // A pinned reading stays until the reader taps elsewhere or scrolls, so a phone can read it.
  useEffect(() => {
    if (!isPinned) return undefined
    const onOutside = (event: PointerEvent) => {
      if (!(event.target instanceof Node) || !plotRef.current?.contains(event.target)) clearReading()
    }
    document.addEventListener('pointerdown', onOutside, true)
    document.addEventListener('scroll', clearReading, { capture: true, passive: true })
    return () => {
      document.removeEventListener('pointerdown', onOutside, true)
      document.removeEventListener('scroll', clearReading, true)
    }
  }, [clearReading, isPinned])

  const columnAtClient = (clientX: number) => {
    const plot = plotRef.current
    if (!plot) return null
    const box = plot.getBoundingClientRect()
    return columnAt(clientX - box.left, box.width, count)
  }
  const isInReadout = (target: EventTarget) => target instanceof Node && readoutRef.current?.contains(target) === true

  // A cursor reads the segment it is on, the column whole just above its drawing, and nothing in the
  // empty plot higher up.
  const readingAtPoint = (target: EventTarget, clientX: number, clientY: number): Reading | null => {
    const plot = plotRef.current
    if (!plot) return null
    const box = plot.getBoundingClientRect()
    if (clientX < box.left || clientX > box.right || clientY > box.bottom) return null
    const index = columnAt(clientX - box.left, box.width, count)
    if (index === null || box.height <= 0) return null
    const hit = target instanceof HTMLElement && target.dataset.rank !== undefined ? target : null
    if (hit) {
      const column = Array.prototype.indexOf.call(columnsRef.current?.children ?? [], hit.parentElement)
      if (column >= 0) return { at: column, id: idAt(Number(hit.dataset.rank)) }
    }
    const layout = shownLayouts[index]
    const share = (box.bottom - clientY) / box.height
    if (!layout || share > layout.top + REACH_PX / box.height) return null
    return { at: index, id: idAt(segmentAt(layout, share)) }
  }

  // A finger is wider than a column's segments and hides what it touches, so it reads the whole
  // column under it at any height, pinned; the readout's rows are where it chooses a series.
  const touchReadingAt = (clientX: number): Reading | null => {
    const index = columnAtClient(clientX)
    return index === null ? null : { at: index, id: null, isPinned: true }
  }

  // The last pointer pressed on the chart: a tap reads, so the click that follows it chooses nothing.
  const pressTypeRef = useRef('')
  const columnsRef = useRef<HTMLDivElement | null>(null)

  const onKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    // A key pressed on a pinned readout's row belongs to that button; Escape lets the reading go
    // and hands focus back to the plot first.
    if (isInReadout(event.target)) {
      if (event.key === 'Escape') {
        plotRef.current?.focus()
        clearReading()
      }
      return
    }
    if (event.key === 'Escape') {
      clearReading()
      return
    }
    if ((event.key === 'Enter' || event.key === ' ') && pickedId !== null && onPickSeries) {
      event.preventDefault()
      onPickSeries(pickedId)
      return
    }
    if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
      if (at === null) return
      event.preventDefault()
      read({ at, id: idAt(stepSegment(shownLayouts[at], rank, event.key)) })
      return
    }
    const next = stepColumn(at, event.key, count)
    if (next === null) return
    event.preventDefault()
    read({ at: next, id: null })
  }

  const current = at === null ? null : readout(at)
  const isEased = count * Math.max(1, series.length) <= EASED_SEGMENT_LIMIT
  // A click chooses the series under it; anywhere else it clears the choice. It reads the point
  // itself: the move that brought the cursor there may not have rendered its reading yet.
  const pick = isPinned && onPickSeries ? { pressedKey: focusedId, onPick: onPickSeries } : undefined
  const readoutX = at === null
    ? 0
    : isDocked
      ? dockedReadoutLeft(at, count, plotSize.width, readoutSize.width)
      : readoutLeft(at, count, plotSize.width, readoutSize.width)

  return (
    <div className={`ov-col-chart${className ? ` ${className}` : ''}`} style={{ height, '--n': Math.max(1, count) } as CSSProperties}>
      <div
        ref={plotRef}
        className="ov-col-plot"
        role="group"
        tabIndex={0}
        aria-label={label}
        data-reading={at !== null ? '' : undefined}
        data-picking={rank !== null ? '' : undefined}
        data-choosing={focusedId !== null ? '' : undefined}
        data-eased={isEased ? '' : undefined}
        onPointerDownCapture={(event) => {
          pressTypeRef.current = event.pointerType
        }}
        onClick={(event: ReactMouseEvent<HTMLDivElement>) => {
          if (isInReadout(event.target)) return
          if (pressTypeRef.current === 'touch' && event.target instanceof Node && plotRef.current?.contains(event.target)) return
          const id = readingAtPoint(event.target, event.clientX, event.clientY)?.id ?? null
          if (id !== null && onPickSeries) onPickSeries(id)
          else onClear?.()
        }}
        onPointerDown={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (isInReadout(event.target)) return
          const index = columnAtClient(event.clientX)
          if (index === null) return
          if (event.pointerType === 'touch') read(touchReadingAt(event.clientX))
        }}
        onPointerMove={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (isInReadout(event.target)) return
          if (event.pointerType === 'touch') {
            // A finger held down runs along the columns; one that started on the readout is choosing a row.
            if (isPinned) read(touchReadingAt(event.clientX))
            return
          }
          read(readingAtPoint(event.target, event.clientX, event.clientY))
        }}
        onPointerCancel={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType === 'touch') clearReading()
        }}
        onPointerLeave={(event: ReactPointerEvent<HTMLDivElement>) => {
          if (event.pointerType !== 'touch') clearReading()
        }}
        onKeyDown={onKeyDown}
        onBlur={(event) => {
          if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) clearReading()
        }}
      >
        <span className="ov-col-baseline" aria-hidden="true" />
        <span
          className="ov-col-plate"
          aria-hidden="true"
          style={{ '--at': at ?? 0, '--top': at === null ? 0 : shownLayouts[at]?.top ?? 0 } as CSSProperties}
        />
        <div ref={columnsRef} className="ov-col-columns">
          {shownLayouts.map((layout, index) => (
            <div key={index} className="ov-col-column" data-on={index === at ? '' : undefined} style={{ '--i': index } as CSSProperties}>
              {layout.segments.map((segment, r) => {
                const item = series[r]
                if (!item) return null
                return (
                  <span
                    key={item.id}
                    className="ov-col-segment"
                    data-rank={r}
                    data-cap={segment.isCap ? '' : undefined}
                    data-empty={segment.h > 0 ? undefined : ''}
                    data-picked={index === at && r === rank ? '' : undefined}
                    data-chosen={focusedId === item.id ? '' : undefined}
                    style={
                      {
                        '--c': item.color,
                        bottom: `${segment.y * 100}%`,
                        height: `calc(${segment.h * 100}% - var(--ov-col-gap))`,
                      } as CSSProperties
                    }
                  />
                )
              })}
            </div>
          ))}
        </div>
        {current && (
          <div
            ref={readoutRef}
            className="ov-col-readout"
            data-dock={isDocked ? dockSide : undefined}
            data-pick={pick ? '' : undefined}
            style={{ transform: `translate3d(${readoutX}px, 0, 0)`, transition: settings.reducedMotion ? 'none' : undefined }}
            aria-live="polite"
          >
            <div className="ov-float">
              <Readout heading={current.heading} rows={current.rows} notes={current.notes} pick={pick} />
            </div>
          </div>
        )}
      </div>
      <div className="ov-col-time" aria-hidden="true">
        {fitTicks(tickIndices, plotSize.width).map((index) => (
          <span
            key={index}
            className="ov-col-tick"
            data-edge={count > 1 ? (index === 0 ? 'start' : index === count - 1 ? 'end' : undefined) : undefined}
            style={{ '--i': index } as CSSProperties}
          >
            {tickLabel(index)}
          </span>
        ))}
      </div>
    </div>
  )
}
