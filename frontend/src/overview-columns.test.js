// The column geometry of the Overview's token trend, checked against the Oh-My-CPA port
// (apps/web/src/shared/charts/stackedColumns.ts).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import assert from 'node:assert/strict'
import test from 'node:test'

import {
  DOCKED_PLOT_PX,
  columnAt,
  columnBox,
  dockedReadoutLeft,
  evenTickIndices,
  fitTicks,
  flatLayouts,
  layoutColumns,
  niceAxis,
  readoutLeft,
  segmentAt,
  stepColumn,
  stepSegment,
} from './overview-columns.ts'

const round = (value) => Math.round(value * 1e6) / 1e6

test('columns stack foot first and keep a zero-height slot for a series with nothing there', () => {
  const [full, second, first] = layoutColumns([[10, 20], [0, 5], [30, 0]], 30)
  assert.deepEqual(full.segments.map((segment) => [round(segment.y), round(segment.h), segment.isCap]), [[0, round(1 / 3), false], [round(1 / 3), round(2 / 3), true]])
  assert.deepEqual(second.segments.map((segment) => [round(segment.h), segment.isCap]), [[0, false], [round(1 / 6), true]])
  assert.deepEqual(first.segments.map((segment) => [segment.h, segment.isCap]), [[1, true], [0, false]])
})

test('slivers merge into the neighbour beneath them so a column never ends short of its total', () => {
  const [merged] = layoutColumns([[99, 1, 0.5]], 100.5, 0.1)
  assert.equal(round(merged.segments[0].h), 1)
  assert.equal(merged.segments[1].h, 0)
  assert.equal(merged.segments[0].isCap, true)
  // A column made only of slivers still draws its largest.
  const [slivers] = layoutColumns([[0.4, 0.9]], 100, 0.1)
  assert.deepEqual(slivers.segments.map((segment) => round(segment.h)), [0, 0.013])
  const [empty] = layoutColumns([[0, 0]], 100)
  assert.equal(empty.top, 0)
})

test('a drawing grows from flat columns', () => {
  const flat = flatLayouts(layoutColumns([[10]], 10))
  assert.deepEqual(flat, [{ segments: [{ y: 0, h: 0, isCap: true }], top: 0 }])
})

test('the value axis ends on a round step', () => {
  assert.deepEqual(niceAxis(37), { max: 40, ticks: [0, 10, 20, 30, 40] })
  assert.deepEqual(niceAxis(2500), { max: 3000, ticks: [0, 1000, 2000, 3000] })
  assert.deepEqual(niceAxis(0), { max: 1, ticks: [0] })
})

test('time labels fall on a regular rhythm and the last column is always labelled', () => {
  assert.deepEqual(evenTickIndices(25, 4), [0, 8, 16, 24])
  assert.deepEqual(evenTickIndices(11, 4), [0, 4, 10])
  assert.deepEqual(evenTickIndices(1, 4), [0])
  assert.deepEqual(evenTickIndices(0, 4), [])
})

test('labels thin to what the plot can hold apart', () => {
  assert.deepEqual(fitTicks([0, 1, 2, 3, 4, 5, 6, 7], 256), [0, 2, 4, 6])
  assert.deepEqual(fitTicks([0, 3, 6], 0), [0, 3, 6])
})

test('a column band centres its bar and caps it so few buckets never fill the card', () => {
  assert.deepEqual(columnBox(0, 2, 400), { left: 86, width: 28 })
  assert.deepEqual(columnBox(0, 100, 400), { left: 0.8, width: 2.4 })
  assert.equal(columnAt(0, 400, 2), 0)
  assert.equal(columnAt(200, 400, 2), 1)
  assert.equal(columnAt(10, 0, 4), null)
})

test('the readout stands on the side of the column where it fits, and docks on a narrow plot', () => {
  assert.equal(readoutLeft(0, 2, 400, 100), 122)
  assert.equal(readoutLeft(1, 2, 400, 100), 178)
  assert.equal(dockedReadoutLeft(0, 2, 400, 100), 50)
  assert.ok(DOCKED_PLOT_PX < 700)
})

test('a point on a column resolves to the segment under it, the nearest one across a gap, or nothing above the column', () => {
  const [layout] = layoutColumns([[10, 20]], 30)
  assert.equal(segmentAt(layout, 0.1), 0)
  assert.equal(segmentAt(layout, 0.5), 1)
  assert.equal(segmentAt(layout, 0.2), 0)
  assert.equal(segmentAt(layout, 1.5), null)
})

test('the reading keys move among drawn segments and across columns without wrapping', () => {
  const [layout] = layoutColumns([[10, 0, 20]], 30)
  assert.equal(stepSegment(layout, null, 'ArrowUp'), 0)
  assert.equal(stepSegment(layout, null, 'ArrowDown'), 2)
  assert.equal(stepSegment(layout, 2, 'ArrowDown'), 0)
  assert.equal(stepSegment(layout, 1, 'ArrowUp'), 0)
  assert.equal(stepSegment({ segments: [], top: 0 }, null, 'ArrowUp'), null)
  assert.equal(stepColumn(null, 'ArrowLeft', 5), 4)
  assert.equal(stepColumn(2, 'ArrowRight', 5), 3)
  assert.equal(stepColumn(4, 'ArrowRight', 5), 4)
  assert.equal(stepColumn(2, 'Home', 5), 0)
  assert.equal(stepColumn(2, 'Enter', 5), null)
})
