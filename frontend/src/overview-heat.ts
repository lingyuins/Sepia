/**
 * Ported from Oh-My-CPA's shared/types/tokenHeatmap.ts and
 * shared/theme/heatmapRamp.ts.
 *
 * Pure math for Sepia's Overview "Token activity" grid: the Monday-first contribution
 * grid, the month axis, the square-root colour ramp, roving focus and the cell fitting
 * rules. The isometric geometry of the lazily loaded 3D view lives in
 * `overview-heat-iso.ts`, so none of it reaches the main bundle. No React, no DOM.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.

export type TokenHeatDay = {
  /** Gateway bucket key such as '2026-12-04T00:00:00Z', i.e. that UTC day. */
  time: string
  requests: number
  tokens: number
}

export type HeatCell = {
  /** Calendar day, `YYYY-MM-DD`. */
  day: string
  /** Column, oldest week first. */
  column: number
  /** Row, 0 = Monday through 6 = Sunday. */
  row: number
}

/** Sepia has no "unrecorded" day state: every provided day is a measured bucket. */
export type HeatCellState = 'empty' | 'measured'

export type HeatViewportHint = {
  startColumn: number
  endColumn: number
  totalColumns: number
  isPinnedToNewest: boolean
}

export type HeatFlatGeometry = {
  originX: number
  originY: number
  colPitch: number
  rowPitch: number
  cell: number
  radius: number
  clipLeft: number
  monthTop: number | null
}

const DAY_MS = 86_400_000

/** The calendar day key a gateway bucket belongs to. */
export function heatDayKey(time: string): string {
  return time.slice(0, 10)
}

function dayStart(day: string): number {
  const [year, month, date] = day.split('-').map(Number)
  return Date.UTC(year ?? 1970, (month ?? 1) - 1, date ?? 1)
}

function utcWeekday(ms: number): number {
  return new Date(ms).getUTCDay()
}

/**
 * Places days into the contribution-graph shape: one row per weekday, one column per week.
 * The row is each day's own weekday read in UTC on the date key, and the column is the
 * whole-week offset from the span's first Monday, so a span that did not begin on Monday
 * would still align its rows.
 */
export function buildHeatGrid(days: readonly TokenHeatDay[]): HeatCell[] {
  if (days.length === 0) return []
  const first = dayStart(heatDayKey(days[0].time))
  const firstWeekStart = first - ((utcWeekday(first) + 6) % 7) * DAY_MS
  return days.map((entry) => {
    const day = heatDayKey(entry.time)
    const at = dayStart(day)
    const row = (utcWeekday(at) + 6) % 7
    const column = Math.floor((at - row * DAY_MS - firstWeekStart) / (7 * DAY_MS))
    return { day, column, row }
  })
}

export function heatColumnCount(cells: readonly HeatCell[]): number {
  return cells.length === 0 ? 0 : cells[cells.length - 1].column + 1
}

/**
 * Names the month each column starts, for the axis above the grid. A label is emitted for the
 * first column whose week contains the first of a month, and only when it does not crowd the
 * previous one: two labels within two columns would overlap at the cell size the grid uses.
 */
export function heatMonthLabels(
  cells: readonly HeatCell[],
  columns: number,
  format: (day: string) => string,
): Array<{ column: number; label: string }> {
  const labels: Array<{ column: number; label: string }> = []
  let lastMonth = ''
  let lastColumn = Number.NEGATIVE_INFINITY
  for (const cell of cells) {
    if (cell.row !== 0) continue
    const month = cell.day.slice(0, 7)
    if (month === lastMonth) continue
    lastMonth = month
    if (cell.column - lastColumn < 3) continue
    lastColumn = cell.column
    labels.push({ column: cell.column, label: format(cell.day) })
  }
  if (columns > 0 && labels.length > 0 && labels[labels.length - 1].column >= columns) labels.pop()
  return labels
}

/** The busiest day in the window, which the ramp is scaled against. */
export function heatRampMax(values: readonly number[]): number {
  let max = 0
  for (const value of values) {
    if (Number.isFinite(value) && value > max) max = value
  }
  return max
}

/**
 * Maps a day's token volume onto the ramp. The square root lifts the low end enough for
 * day-to-day differences to be visible while the busiest day still reads as the busiest.
 */
export function heatRampPosition(tokens: number, max: number): number {
  if (!Number.isFinite(tokens) || !Number.isFinite(max) || tokens <= 0 || max <= 0) return 0
  const normalised = Math.sqrt(Math.min(tokens, max) / max)
  return Math.min(1, Math.max(0, normalised))
}

/** Steps of the measured ramp; the stylesheet carries one `ov-heat-q*` rule per step. */
export const HEAT_RAMP_STEPS = 20

/** Quiet-stop weights of the legend's swatches, from an empty day to the window's busiest. */
export const HEAT_LEGEND_STEPS = [20, 15, 10, 5, 0] as const

/**
 * The quiet stop's weight for a cell, quantised to the ramp's twenty-one steps. 20 is an
 * empty day (100% quiet), 0 is the window's busiest (0% quiet).
 */
export function heatQuietStep(tokens: number, max: number): number {
  return Math.round((1 - heatRampPosition(tokens, max)) * HEAT_RAMP_STEPS)
}

/**
 * Decides which day owns the grid's single tab stop. A remembered day that has fallen out
 * of the grid falls back to the last cell, which is today.
 */
export function heatFocusDay(cells: readonly HeatCell[], remembered: string | null): string | null {
  if (cells.length === 0) return null
  if (remembered && cells.some((cell) => cell.day === remembered)) return remembered
  return cells[cells.length - 1].day
}

/**
 * Resolves an arrow key against the grid. Up/down move a weekday, left/right move a week,
 * Home/End jump to the ends of the span. Movement never wraps.
 */
export function heatMoveFocus(
  cells: readonly HeatCell[],
  current: string,
  key: 'ArrowUp' | 'ArrowDown' | 'ArrowLeft' | 'ArrowRight' | 'Home' | 'End',
): string | null {
  const index = cells.findIndex((cell) => cell.day === current)
  if (index < 0) return null
  if (key === 'Home') return cells[0].day
  if (key === 'End') return cells[cells.length - 1].day
  const cell = cells[index]
  let targetRow = cell.row
  let targetColumn = cell.column
  if (key === 'ArrowUp') targetRow -= 1
  if (key === 'ArrowDown') targetRow += 1
  if (key === 'ArrowLeft') targetColumn -= 1
  if (key === 'ArrowRight') targetColumn += 1
  if (targetRow < 0 || targetRow > 6 || targetColumn < 0) return null
  return cells.find((candidate) => candidate.row === targetRow && candidate.column === targetColumn)?.day ?? null
}

/**
 * Sizes the cell so a whole number of weeks spans the field exactly. `null` means every week
 * fits, where the stylesheet's fractional tracks divide the panel without a rounding seam.
 */
export function fitHeatCell(fieldWidth: number, columns: number, targetCell: number, gap: number): number | null {
  if (!(fieldWidth > 0) || !(targetCell > 0) || columns <= 0) return null
  const visibleColumns = Math.floor((fieldWidth + gap) / (targetCell + gap))
  if (visibleColumns >= columns) return null
  const fitted = Math.max(visibleColumns, 1)
  return Math.floor(((fieldWidth - (fitted - 1) * gap) / fitted) * 100) / 100
}

export type HeatFieldFit = { cell: number; columnGap: number }

/**
 * Sizes the field to the panel's height as well as its width. When the height allows squares
 * larger than the comfortable size, the seven weekday rows take it exactly and the width left
 * over after the whole weeks that fit goes into the gaps between weeks, so the squares stay
 * square and both sides still meet the panel's edges.
 */
export function fitHeatField(
  fieldWidth: number,
  fieldHeight: number,
  columns: number,
  targetCell: number,
  gap: number,
  maxCell: number,
): HeatFieldFit | null {
  if (!(fieldWidth > 0) || !(targetCell > 0) || columns <= 0) return null
  const widthCell = fitHeatCell(fieldWidth, columns, targetCell, gap)
  if (widthCell === null) return null
  const rows = 7
  const fromHeight = fieldHeight > 0
    ? Math.min(Math.floor(((fieldHeight - (rows - 1) * gap) / rows) * 100) / 100, maxCell)
    : 0
  if (fromHeight > targetCell) {
    const visibleColumns = Math.floor((fieldWidth + gap) / (fromHeight + gap))
    if (visibleColumns < columns) {
      const fitted = Math.max(visibleColumns, 1)
      const columnGap = fitted > 1
        ? Math.floor(((fieldWidth - fitted * fromHeight) / (fitted - 1)) * 100) / 100
        : gap
      return { cell: fromHeight, columnGap }
    }
  }
  return { cell: widthCell, columnGap: gap }
}
