import assert from 'node:assert/strict'
import test from 'node:test'
import { act, component } from './component-test.js'

const mount = component('./views/TrafficView.tsx', 'TrafficView')

const directions = ['from_client', 'to_client', 'from_upstream', 'to_upstream']
const bytes = (from_client, to_client, from_upstream, to_upstream) => ({
  from_client, to_client, from_upstream, to_upstream,
})

function windowResponse(scope, period, empty) {
  return {
    period,
    scope,
    window: { from: '2027-01-01T00:00:00Z', to: '2027-01-01T03:00:00Z', bucket_seconds: 3600 },
    totals: empty ? bytes(0, 0, 0, 0) : bytes(1024, 2048, 4096, 8192),
    rates: bytes(1, 2, 3, 4),
    series: empty ? [] : [{ time: '2027-01-01T01:00:00Z', ...bytes(1024, 2048, 4096, 8192) }],
    keys: scope === 'business' && !empty
      ? [{ key_id: 7, name: 'alpha', bytes: 2048 }, { key_id: null, name: '(deleted key)', bytes: 1024 }]
      : [],
    providers: scope === 'business' && !empty
      ? [{ provider_id: 3, name: 'beta', bytes: 12288 }]
      : [],
  }
}

const liveResponse = bytes(6.7 * 1024 * 1024, 0, 0, 0)

async function setup(t, { empty = false } = {}) {
  const state = { fail: false }
  const reads = []
  const liveReads = []
  const workspace = { settings: { language: 'English' } }
  // The harness provides no DOM; the live lane only needs the visibility gate.
  globalThis.document = { visibilityState: 'visible', addEventListener() {}, removeEventListener() {} }
  const view = await mount(t, {
    workspace,
    modules: {
      '../workspace': {
        useWorkspace: () => workspace,
        useTranslation: () => (key) => key,
        useLocale: () => 'en-US',
      },
      '../api': {
        cachedApi: (url) => {
          reads.push(url)
          if (state.fail) return Promise.reject(new Error('offline'))
          const params = new URL(url, 'http://localhost').searchParams
          return Promise.resolve(windowResponse(params.get('scope'), params.get('period'), empty))
        },
        api: (url, options = {}) => {
          assert.equal(url, '/api/v1/traffic/live')
          const inFlight = options.inFlight
          if (inFlight?.has(url)) return inFlight.get(url)
          const request = Promise.withResolvers()
          liveReads.push(request)
          if (inFlight) {
            inFlight.set(url, request.promise)
            request.promise.finally(() => {
              if (inFlight.get(url) === request.promise) inFlight.delete(url)
            })
          }
          return request.promise
        },
      },
    },
  })
  // After hooks run in registration order: the harness unmounts (clearing the
  // live interval and its visibility listener) before the DOM stub goes away.
  t.after(() => { delete globalThis.document })
  const kpis = () => view.all('section').filter((node) => node.className?.includes('traffic-kpi'))
  // The ranking cards are local child components: the harness keeps them as
  // elements, so their committed props hang off the wrapper's children.
  const rankings = () => {
    const wrap = view.all('div').find((node) => node.className === 'traffic-rankings')
    return wrap ? [wrap.children].flat().map((element) => element.props) : []
  }
  const scopeButton = (label) => view.all('button').find((node) => [node.children].flat().includes(label))
  const rateLabels = () => view.all('b').map((node) => node.children)
  return { ...view, state, reads, liveReads, kpis, rankings, scopeButton, rateLabels }
}

test('business traffic renders four direction KPIs, the direction chart and both rankings', async t => {
  const view = await setup(t)
  assert.ok(view.reads.includes('/api/v1/traffic?period=24%20hours&scope=business'))
  assert.equal(view.kpis().length, 4)
  const sparks = view.all('Sparkline')
  assert.equal(sparks.length, 4)
  // The sparse series is zero-filled onto the window's three hourly buckets.
  assert.deepEqual(sparks[0].samples.map((sample) => sample.value), [0, 1024, 0])
  assert.deepEqual(sparks[3].samples.map((sample) => sample.value), [0, 8192, 0])
  const chart = view.first('LazyDimensionChart')
  assert.equal(chart.stacked, false)
  assert.deepEqual(chart.series.map((item) => item.key), directions)
  assert.equal(chart.data.length, 3)
  assert.equal(chart.data[1].from_upstream, 4096)
  assert.equal(chart.formatValue(1536), '1.5 KB')
  const [keys, providers] = view.rankings()
  assert.equal(keys.title, 'trafficKeyRanking')
  assert.deepEqual(keys.rows.map((row) => row.name), ['alpha', '(deleted key)'])
  assert.equal(providers.title, 'trafficProviderRanking')
  assert.equal(providers.rows[0].bytes, 12288)
  assert.equal(keys.showAll, false)
  await act(() => keys.onToggle())
  assert.equal(view.rankings()[0].showAll, true)
  // Before the live lane lands, the window's own rates label the KPIs.
  assert.deepEqual(view.rateLabels(), ['1 B/s', '2 B/s', '3 B/s', '4 B/s'])
})

test('the live lane replaces the rate labels without re-reading the window', async t => {
  const view = await setup(t)
  const readsBefore = view.reads.length
  const live = view.liveReads.at(-1)
  await act(() => live.resolve({
    business: { rates: liveResponse, totals: bytes(0, 0, 0, 0) },
    system: { rates: bytes(9, 9, 9, 9), totals: bytes(0, 0, 0, 0) },
  }))
  assert.equal(view.rateLabels()[0], '6.7 MB/s')
  assert.equal(view.reads.length, readsBefore)
  // A superseded poll (the strict-mode first mount) can never overwrite it.
  await act(() => view.liveReads[0].resolve({
    business: { rates: bytes(1, 1, 1, 1), totals: bytes(0, 0, 0, 0) },
    system: { rates: bytes(0, 0, 0, 0), totals: bytes(0, 0, 0, 0) },
  }))
  assert.equal(view.rateLabels()[0], '6.7 MB/s')
})

test('system scope hides both rankings and re-reads the window, not the live lane', async t => {
  const view = await setup(t)
  const liveBefore = view.liveReads.length
  await act(() => view.scopeButton('trafficSystem').onClick())
  assert.ok(view.reads.includes('/api/v1/traffic?period=24%20hours&scope=system'))
  assert.equal(view.rankings().length, 0)
  assert.equal(view.kpis().length, 4)
  assert.ok(view.first('LazyDimensionChart'))
  assert.equal(view.liveReads.length, liveBefore)
  await act(() => view.scopeButton('trafficBusiness').onClick())
  assert.equal(view.rankings().length, 2)
})

test('the period picker offers the three sliding windows and re-reads the chosen one', async t => {
  const view = await setup(t)
  const picker = view.first('Dropdown')
  assert.deepEqual(picker.options, [
    { value: '24 hours', label: '24h' },
    { value: '7 days', label: '7d' },
    { value: '30 days', label: '30d' },
  ])
  await act(() => picker.onChange('7 days'))
  assert.ok(view.reads.includes('/api/v1/traffic?period=7%20days&scope=business'))
})

test('a failed read offers retry and recovers; an empty window never fabricates a chart', async t => {
  const view = await setup(t)
  view.state.fail = true
  await act(() => view.scopeButton('trafficSystem').onClick())
  assert.equal(view.all('p').some((node) => node.children === 'trafficLoadFailed'), true)
  assert.equal(view.all('LazyDimensionChart').length, 0)
  const retry = view.all('button').find((node) => [node.children].flat().includes('retry'))
  view.state.fail = false
  await act(() => retry.onClick())
  assert.ok(view.first('LazyDimensionChart'))
  assert.equal(view.all('p').some((node) => node.children === 'trafficLoadFailed'), false)
})

test('an idle window shows the empty state instead of a zero chart', async t => {
  const view = await setup(t, { empty: true })
  assert.equal(view.all('LazyDimensionChart').length, 0)
  assert.equal(view.all('div').some((node) => node.className === 'empty-state' && node.children === 'trafficEmpty'), true)
  assert.equal(view.kpis().length, 4)
})