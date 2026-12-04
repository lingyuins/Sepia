/**
 * Covers the pure helpers ported from Oh-My-CPA's shared/types/tokenHeatmap.ts and
 * shared/theme/heatmapRamp.ts.
 */
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import assert from 'node:assert/strict'
import test from 'node:test'

import {
  buildHeatGrid,
  fitHeatCell,
  fitHeatField,
  heatColumnCount,
  heatFocusDay,
  heatMonthLabels,
  heatMoveFocus,
  heatQuietStep,
  heatRampMax,
  heatRampPosition,
} from './overview-heat.ts'

function days(from, count) {
  const start = Date.parse(`${from}T00:00:00Z`)
  return Array.from({ length: count }, (_, index) => ({
    time: new Date(start + index * 86_400_000).toISOString().replace('.000Z', 'Z'),
    requests: index,
    tokens: index * 100,
  }))
}

test('builds one column per week with Monday-first rows', () => {
  // 2026-11-30 is a Monday; ten days run from Monday through the next Wednesday.
  const cells = buildHeatGrid(days('2026-11-30', 10))
  assert.equal(cells.length, 10)
  assert.deepEqual(cells.slice(0, 7).map((cell) => cell.row), [0, 1, 2, 3, 4, 5, 6])
  assert.deepEqual(cells.slice(0, 7).map((cell) => cell.column), [0, 0, 0, 0, 0, 0, 0])
  assert.deepEqual(cells.slice(7).map((cell) => cell.row), [0, 1, 2])
  assert.deepEqual(cells.slice(7).map((cell) => cell.column), [1, 1, 1])
  assert.equal(heatColumnCount(cells), 2)
})

test('a span that does not start on Monday still keeps its rows aligned', () => {
  // 2026-12-02 is a Wednesday.
  const cells = buildHeatGrid(days('2026-12-02', 3))
  assert.deepEqual(cells.map((cell) => cell.row), [2, 3, 4])
  assert.deepEqual(cells.map((cell) => cell.column), [0, 0, 0])
})

test('labels a month at the first Monday column and skips crowded labels', () => {
  const cells = [
    { day: '2026-01-05', column: 0, row: 0 },
    { day: '2026-02-02', column: 1, row: 0 },
    { day: '2026-03-02', column: 4, row: 0 },
    { day: '2026-04-06', column: 5, row: 1 },
  ]
  const labels = heatMonthLabels(cells, 6, (day) => day.slice(5, 7))
  assert.deepEqual(labels, [
    { column: 0, label: '01' },
    { column: 4, label: '03' },
  ])
})

test('drops a month label that would sit past the last column', () => {
  const cells = [
    { day: '2026-01-05', column: 0, row: 0 },
    { day: '2026-02-02', column: 4, row: 0 },
  ]
  assert.deepEqual(heatMonthLabels(cells, 4, (day) => day.slice(5, 7)), [
    { column: 0, label: '01' },
  ])
})

test('maps token volume to twenty-one square-root ramp steps', () => {
  assert.equal(heatRampMax([]), 0)
  assert.equal(heatRampMax([0, -4, Number.NaN, 120, 80]), 120)
  assert.equal(heatRampPosition(0, 10_000), 0)
  assert.equal(heatRampPosition(2_500, 10_000), 0.5)
  assert.equal(heatRampPosition(20_000, 10_000), 1)
  assert.equal(heatRampPosition(10, 0), 0)
  assert.equal(heatQuietStep(0, 10_000), 20)
  assert.equal(heatQuietStep(2_500, 10_000), 10)
  assert.equal(heatQuietStep(10_000, 10_000), 0)
  assert.equal(heatQuietStep(20_000, 10_000), 0)
})

test('fits whole weeks into the field at the target cell size', () => {
  // 400px field, 18px target and 4px gap: 18 weeks fit, each 18.44px wide.
  assert.equal(fitHeatCell(400, 52, 18, 4), 18.44)
  assert.equal(fitHeatCell(400, 18, 18, 4), null)
  assert.equal(fitHeatCell(0, 52, 18, 4), null)
  // A field narrower than one week still keeps one column.
  assert.equal(fitHeatCell(10, 52, 18, 4), 10)
})

test('uses the panel height for larger squares when there is room', () => {
  assert.deepEqual(fitHeatField(400, 200, 52, 18, 4, 22), { cell: 22, columnGap: 5 })
  // The whole year fits, so the width rule wins and no pixel size is written.
  assert.equal(fitHeatField(400, 200, 12, 18, 4, 22), null)
})

test('roving focus starts on today and never wraps', () => {
  const cells = buildHeatGrid(days('2026-11-30', 10))
  assert.equal(heatFocusDay(cells, null), '2026-12-09')
  assert.equal(heatFocusDay(cells, '2026-12-02'), '2026-12-02')
  assert.equal(heatFocusDay(cells, '2025-01-01'), '2026-12-09')
  assert.equal(heatFocusDay([], null), null)
  assert.equal(heatMoveFocus(cells, '2026-11-30', 'ArrowUp'), null)
  assert.equal(heatMoveFocus(cells, '2026-11-30', 'ArrowLeft'), null)
  assert.equal(heatMoveFocus(cells, '2026-11-30', 'ArrowRight'), '2026-12-07')
  assert.equal(heatMoveFocus(cells, '2026-11-30', 'ArrowDown'), '2026-12-01')
  assert.equal(heatMoveFocus(cells, '2026-12-09', 'Home'), '2026-11-30')
  assert.equal(heatMoveFocus(cells, '2026-11-30', 'End'), '2026-12-09')
})
