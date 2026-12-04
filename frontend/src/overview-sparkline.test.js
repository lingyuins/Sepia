// The sparkline geometry of the Overview's KPI tiles, checked against the Oh-My-CPA port
// (apps/web/src/shared/charts/monotoneSparkline.ts).
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import assert from 'node:assert/strict'
import test from 'node:test'

import {
  buildMonotoneSparkline,
  clampSparklineTooltipX,
  fitSparklineDomain,
  resolveSparklineIndex,
  sparklineViewBoxToHostX,
} from './overview-sparkline.ts'

const at = (index, value) => ({ t: index * 3_600_000, value })

test('a flat positive series rides the top of the plot', () => {
  const geometry = buildMonotoneSparkline([at(0, 5), at(1, 5), at(2, 5), at(3, 5)], 240, 64)
  assert.equal(geometry.hasPositiveValue, true)
  assert.ok(geometry.points.every((point) => point.y === geometry.yTop))
})

test('a spike never overshoots the baseline or the peak', () => {
  const values = [0, 9, 0, 0, 9, 0]
  const geometry = buildMonotoneSparkline(values.map((value, index) => at(index, value)), 240, 64)
  assert.equal(geometry.points[1].y, geometry.yTop)
  assert.equal(geometry.points[0].y, geometry.yBottom)
  for (const point of geometry.points) {
    assert.ok(point.y >= geometry.yTop && point.y <= geometry.yBottom)
  }
  // The curve starts at the first bucket and ends at the last, closing on the baseline.
  assert.ok(geometry.linePath.startsWith(`M${geometry.x0},${geometry.yBottom}`))
  assert.ok(geometry.linePath.endsWith(`${geometry.x1},${geometry.yBottom}`))
  assert.equal(geometry.areaPath, `${geometry.linePath}L${geometry.x1},${geometry.yBottom}L${geometry.x0},${geometry.yBottom}Z`)
})

test('a null bucket keeps its time slot and the curve runs on through it', () => {
  const geometry = buildMonotoneSparkline([at(0, 1), at(1, null), at(2, 3)], 240, 64)
  assert.equal(geometry.points.length, 3)
  assert.equal(geometry.points[1].y, null)
  assert.equal(geometry.points[1].value, null)
  assert.ok(geometry.linePath.endsWith(`${geometry.x1},${geometry.yTop}`))
})

test('a single measured bucket is drawn as a dot, not a line', () => {
  const geometry = buildMonotoneSparkline([at(0, null), at(1, 4), at(2, null)], 240, 64)
  assert.equal(geometry.linePath, '')
  assert.equal(geometry.areaPath, '')
  assert.equal(geometry.singlePoint.value, 4)
  assert.equal(geometry.singlePoint.x, 120)
})

test('an all-zero series has no positive value to fill under', () => {
  const geometry = buildMonotoneSparkline([at(0, 0), at(1, 0), at(2, 0)], 240, 64)
  assert.equal(geometry.hasPositiveValue, false)
  assert.ok(geometry.points.every((point) => point.y === geometry.yBottom))
})

test('a ratio fits the span its well-fed buckets cover; a light bucket cannot stretch the scale', () => {
  const fit = { minSpan: 10, floor: 0, ceiling: 100 }
  const samples = [50, 50, 1000, 50, 50].map((value, index) => ({ ...at(index, value), weight: value === 1000 ? 1 : 100 }))
  assert.deepEqual(fitSparklineDomain(samples, fit), { min: 45, max: 55 })
  // Near the ceiling the span slides down rather than past it.
  const high = [96, 99, 98].map((value, index) => ({ ...at(index, value), weight: 10 }))
  assert.deepEqual(fitSparklineDomain(high, fit), { min: 90, max: 100 })
  assert.deepEqual(fitSparklineDomain([at(0, null)], fit), { min: 0, max: 100 })
})

test('a pointer position resolves to the nearest bucket and clamps at both ends', () => {
  assert.equal(resolveSparklineIndex(0, 240, 4), 0)
  assert.equal(resolveSparklineIndex(240, 240, 4), 3)
  assert.equal(resolveSparklineIndex(130, 240, 100), 54)
  assert.equal(resolveSparklineIndex(80, 240, 1), 0)
  assert.equal(resolveSparklineIndex(80, 240, 0), null)
})

test('the readout stays inside its container whichever side of the cursor it takes', () => {
  assert.equal(clampSparklineTooltipX(10, 300, 100), 28)
  assert.equal(clampSparklineTooltipX(20, 120, 100), 20)
  assert.equal(clampSparklineTooltipX(100, 120, 100), 0)
  // Neither side fits: the readout hugs the edge with the most room.
  assert.equal(sparklineViewBoxToHostX(120, 480), 240)
})
