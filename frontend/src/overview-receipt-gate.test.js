import assert from 'node:assert/strict'
import test from 'node:test'
import * as React from 'react'
import * as analytics from './analytics.ts'
import * as api from './api.ts'
import * as displayFormat from './display-format.ts'
import * as overviewDashboard from './overview-dashboard.ts'
import * as overviewHeatmap from './overview-heatmap.ts'
import * as overviewTiers from './overview-tiers.ts'
import * as readCache from './read-cache.ts'
import * as usage from './usage.ts'
import { jsxRuntime, loadModule, mountProbe, nodes } from './react-probe.js'

const byName = new Proxy({}, { get: (_, name) => String(name) })

// A closed UTC window; the analytics answer and the per-key usage answer of one
// read carry the same echo, which is what lets the page pair them.
const windowOf = (from, to) => ({ from, to, bucket_seconds: 86_400 })
const FIRST = windowOf('2026-12-25T00:00:00+00:00', '2027-01-01T00:00:00+00:00')
const SECOND = windowOf('2026-12-26T00:00:00+00:00', '2027-01-02T00:00:00+00:00')
const statsAnswer = window => ({
  window,
  requests: 3,
  successful: 3,
  failed: 0,
  cancelled: 0,
  in_flight: 0,
  input_tokens: 120,
  output_tokens: 60,
  cost_micros: 1_000_000,
  series: [],
  coverage: { has_usage: true, first_request_at: window.from, latest_request_at: window.to },
})
// The second read's totals carry the request that landed while the modal was
// open: 4 requests, $4.
const grownStats = window => ({ ...statsAnswer(window), requests: 4, successful: 4, cost_micros: 4_000_000 })
const usageAnswer = window => ({
  window,
  totals: {
    requests: 3,
    successful: 3,
    input_tokens: 120,
    output_tokens: 60,
    cached_tokens: 0,
    cache_write_tokens: 0,
    reasoning_tokens: 0,
    cost_micros: 1_000_000,
  },
  groups: [],
})

// One usage line so the receipt's itemised section has a key to print; the
// requests/cost grow between the two reads like a request landing at 10:05.
const lineUsage = (window, requests, costMicros) => ({
  window,
  totals: {
    requests,
    successful: requests,
    input_tokens: 120,
    output_tokens: 60,
    cached_tokens: 0,
    cache_write_tokens: 0,
    reasoning_tokens: 0,
    cost_micros: costMicros,
  },
  groups: [{
    key: 'production', client_key_id: 1, requests, input_tokens: 120, output_tokens: 60,
    cost_micros: costMicros, cached_tokens: 0, cache_write_tokens: 0, reasoning_tokens: 0,
    models: [{ model: 'gpt-test', requests, input_tokens: 120, output_tokens: 60, cost_micros: costMicros }],
  }],
})

// The real page with its analytics and per-key usage reads under the test's
// control; every other region stays parked. The page's own timers are held so
// the test fires the reload debounce itself.
async function setup(t) {
  const store = new Map()
  const localStorage = {
    getItem: key => store.get(key) ?? null,
    setItem: (key, value) => { store.set(key, value) },
  }
  const timers = []
  const statsReads = []
  const usageReads = []
  // The batch's cards and activity lanes read other groupings of the same
  // window; their answers never matter to these tests, but the batch only
  // releases the next event-triggered read once every lane has settled.
  const otherReads = []
  const read = url => {
    if (url.startsWith('/api/v1/analytics?')) {
      statsReads.push(Promise.withResolvers())
      return statsReads.at(-1).promise
    }
    if (url.startsWith('/api/v1/usage?') && url.includes('group_by=key')) {
      usageReads.push(Promise.withResolvers())
      return usageReads.at(-1).promise
    }
    const pending = Promise.withResolvers()
    otherReads.push(pending)
    return pending.promise.then(() => (
      // Shape per lane: rankings are usage answers, lens trends are series
      // answers, the activity grid is its own.
      url.startsWith('/api/v1/usage/series')
        ? { series: [], window: null }
        : url.startsWith('/api/v1/analytics/activity')
          ? { series: [] }
          : { groups: [] }
    ))
  }
  // The workspace's event stream swaps its analytics snapshot on every change;
  // the page's read effect re-runs off that new object. Kept mutable so a test
  // can play one more event the way the gateway's stream does.
  let eventAnalytics = {}
  const exports = loadModule('./views/OverviewView.tsx', {
    'react/jsx-runtime': jsxRuntime,
    'lucide-react': byName,
    '../use-live-read': { useLiveRead: () => ({ data: undefined, failed: false, loading: true, stale: false }) },
    '../workspace': {
      useWorkspace: () => ({
        // The shared snapshot belongs to a period this test never selects, so
        // the board always reads its own window.
        analytics: eventAnalytics, analyticsPeriod: '24 hours', clientKeys: [], requests: [], refresh: async () => true,
        settings: { deployment: 'local', host: 'localhost', port: '3000', protocol: 'http' }, session: {},
      }),
      useTranslation: () => key => key,
    },
    '../gateway': { gatewayUrl: () => 'http://localhost:3000' },
    '../api': { ...api, api: read },
    '../read-cache.ts': readCache,
    '../overview-tiers.ts': overviewTiers,
    '../display-format.ts': displayFormat,
    '../analytics': analytics,
    '../overview-dashboard': overviewDashboard,
    '../overview-heatmap': overviewHeatmap,
    '../usage': usage,
    '../components/Provider': { CopyButton: 'CopyButton' },
    '../components/UI': { SectionHeading: 'SectionHeading', StatusDot: 'StatusDot' },
    '../components/Dropdown': { Dropdown: 'Dropdown' },
    '../components/OverviewBoard': { OverviewBoard: 'OverviewBoard' },
    '../components/OverviewTiles': { OverviewTile: 'OverviewTile' },
    '../components/OverviewModels': {
      OverviewModelTrend: 'OverviewModelTrend', OverviewModelUsage: 'OverviewModelUsage', OverviewModelsProvider: 'OverviewModelsProvider',
    },
    '../components/OverviewKeyQuotas': { OverviewKeyQuotas: 'OverviewKeyQuotas' },
    '../components/OverviewProvidersList': { OverviewProvidersList: 'OverviewProvidersList' },
    '../components/OverviewRouting': { OverviewRouting: 'OverviewRouting' },
    '../components/OverviewTokenHeatmap': { OverviewTokenHeatmap: 'OverviewTokenHeatmap' },
    '../components/OverviewReceipt': { OverviewReceipt: 'OverviewReceipt' },
  }, {
    window: { setTimeout: fn => { timers.push(fn); return timers.length }, clearTimeout() {}, localStorage, Date },
    document: { visibilityState: 'visible', addEventListener() {}, removeEventListener() {} },
  })
  const probe = await mountProbe(t, () => exports.OverviewView({ providers: [], navigate() {}, onAdd() {}, onNotify() {} }))
  globalThis.window.localStorage = localStorage
  await probe.render()
  const find = (type, match = () => true) => nodes(probe.current()).find(node => node.type === type && match(node.props))
  // Runs `run` inside a synchronous act, then lets the page's read results
  // travel their promise turns OUTSIDE the act (they reach its state from
  // there) and reads the committed tree again. Awaiting timers inside an
  // async act left React ignoring the page's later state updates here.
  const rerender = async (run, turns = 0) => {
    await React.act(() => { run() })
    for (let turn = 0; turn <= turns; turn++) await new Promise(resolve => setTimeout(resolve, 2))
    await probe.render()
  }
  const costTile = () => find('OverviewBoard').props.renderWidget('cost')
  const receipt = () => nodes(probe.current()).find(node => node.props?.input && typeof node.props.input === 'object' && 'tokens' in node.props.input)
  return {
    statsReads,
    usageReads,
    costTile,
    receipt,
    // Runs the reload debounce of the mount effect. StrictMode runs the effect
    // twice; only the first run's timer reads, the second would only ask for a
    // trailing re-read, so it is dropped.
    fireMountRead: () => rerender(() => { timers.splice(0)[0]?.() }),
    // A settled read reaches the page's state a few promise turns later.
    settle: (...actions) => rerender(() => { actions.forEach(action => action()) }, 4),
    // Selecting a period queues the read of the new window. Timers still held
    // from the previous window would read it again, so they are dropped first.
    selectPeriod: async value => {
      timers.splice(0)
      await rerender(() => find('Dropdown', props => props.label === 'analyticsPeriod').props.onChange(value))
      return rerender(() => { timers.splice(0).forEach(fn => fn()) })
    },
    openReceipt: () => rerender(() => costTile().props.onOpenReceipt()),
    // Bumps the reload tick the way the workspace's event stream does, so the
    // effect reads the same window again. Timers still held from the previous
    // read are dropped first.
    // Plays one workspace event: the analytics snapshot object is swapped (the
    // gateway's stream does this on every change), the page's read effect
    // re-runs off it, and the debounce timers its runs queued are fired. The
    // cards/activity lanes of any earlier batch are released first so that
    // batch settles and the event-triggered read is not held by `inFlight`.
    eventReload: async () => {
      await rerender(() => { otherReads.splice(0).forEach(pending => pending.resolve({})) })
      await rerender(() => { eventAnalytics = {} })
      return rerender(() => { timers.splice(0).forEach(fn => fn()) })
    },
  }
}

test('a receipt that was open does not come back when the next window has no usage detail', async t => {
  const view = await setup(t)
  view.fireMountRead()
  assert.equal(view.statsReads.length, 1)
  assert.equal(view.usageReads.length, 1)
  await view.settle(
    () => view.statsReads[0].resolve(statsAnswer(FIRST)),
    () => view.usageReads[0].resolve(usageAnswer(FIRST)),
  )
  assert.equal(view.costTile().props.receiptReady, true)

  // The operator opens the receipt of this window.
  await view.openReceipt()
  assert.equal(view.receipt()?.props.input.isItemsUnavailable, false)

  // The window changes (a new period here; a UTC day rollover reads the same
  // way) and the new read gets its totals but not its usage detail.
  await view.selectPeriod('7 days')
  assert.equal(view.statsReads.length, 2)
  assert.equal(view.usageReads.length, 2)
  await view.settle(
    () => view.statsReads[1].resolve(statsAnswer(SECOND)),
    () => view.usageReads[1].reject(new Error('gateway down')),
  )

  // The receipt cannot be opened without the detail, so the one that was open
  // for the previous window must not reappear over this one with zero tokens.
  assert.equal(view.costTile().props.receiptReady, false)
  assert.equal(view.receipt(), undefined)
})

test('an open receipt keeps the figures of the read it was opened from', async t => {
  const view = await setup(t)
  view.fireMountRead()
  await view.settle(
    () => view.statsReads[0].resolve(statsAnswer(FIRST)),
    () => view.usageReads[0].resolve(lineUsage(FIRST, 3, 1_000_000)),
  )

  // The operator opens the receipt; the paper is a snapshot of this read.
  await view.openReceipt()
  const opened = view.receipt()
  assert.equal(opened?.props.input.requests, 3)
  assert.equal(opened?.props.input.costMicros, 1_000_000)
  assert.equal(opened?.props.input.keys[0].label, 'production')
  assert.equal(opened?.props.input.keys[0].requests, 3)

  // A later read lands while the modal is still open: 4 requests, $4. The
  // batch's other lanes (cards, activity) never settle here — their answers
  // stay parked, which is fine: the receipt's figures come from the critical
  // tier.
  await view.eventReload()
  assert.equal(view.statsReads.length, 2)
  assert.equal(view.usageReads.length, 2)
  await view.settle(
    () => view.statsReads[1].resolve(grownStats(FIRST)),
    () => view.usageReads[1].resolve(lineUsage(FIRST, 4, 4_000_000)),
  )

  // The mounted receipt keeps the opened figures — charges after the issue
  // time do not join an issued receipt (#577) — and stays mounted, because a
  // later read in the same window is not a window change. The modal's probe
  // node identity is not stable across renders, so the figures are compared.
  const stillOpen = view.receipt()
  assert.ok(stillOpen, 'the receipt stays mounted while its window re-reads')
  assert.equal(stillOpen?.props.input.requests, 3)
  assert.equal(stillOpen?.props.input.costMicros, 1_000_000)
  assert.equal(stillOpen?.props.input.keys[0].requests, 3)

  // Closing and reopening prints the newer read: the next paper is fresh.
  await view.settle(() => stillOpen.props.onClose())
  assert.equal(view.receipt(), undefined)
  await view.settle(() => view.costTile().props.onOpenReceipt())
  const reopened = view.receipt()
  assert.ok(reopened, 'the receipt reopens after a close')
  assert.equal(reopened?.props.input.requests, 4)
  assert.equal(reopened?.props.input.costMicros, 4_000_000)
  assert.equal(reopened?.props.input.keys[0].requests, 4)
})
