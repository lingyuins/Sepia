import test from 'node:test'
import assert from 'node:assert/strict'
import {
  allPages,
  clampSidebarWidth,
  defaultNavPrefs,
  groupOf,
  lockedPages,
  movePageInGroup,
  navGroups,
  navPrefsKey,
  orderedGroupPages,
  readNavPrefs,
  resolveHashPage,
  sanitizeNavPrefs,
  setPageHidden,
  setSidebarWidth,
  toggleGroupFolded,
  visibleNav,
  writeNavPrefs,
} from './nav.ts'

test('every page belongs to exactly one group and the six groups keep their order', () => {
  assert.deepEqual(navGroups.map((group) => group.id), [
    'operate',
    'gateway',
    'records',
    'analytics',
    'plugins',
    'control',
  ])
  const grouped = navGroups.flatMap((group) => [...group.pages])
  assert.deepEqual([...new Set(grouped)].sort(), [...allPages].sort())
  assert.equal(allPages.length, 14)
  for (const group of navGroups) {
    for (const page of group.pages) assert.equal(groupOf(page), group.id)
  }
})

test('the default sidebar shows all fourteen destinations in group order', () => {
  assert.deepEqual(
    visibleNav(defaultNavPrefs).map((group) => group.pages),
    navGroups.map((group) => [...group.pages]),
  )
})

test('hiding a page drops it and removes a group that becomes empty', () => {
  const hidden = setPageHidden(defaultNavPrefs, 'Plugins', true)
  assert.deepEqual(visibleNav(hidden).map((group) => group.id), [
    'operate',
    'gateway',
    'records',
    'analytics',
    'control',
  ])
  const restored = setPageHidden(hidden, 'Plugins', false)
  assert.deepEqual(visibleNav(restored).map((group) => group.id), navGroups.map((group) => group.id))
})

test('the locked page can never be hidden', () => {
  assert.deepEqual(lockedPages, ['Settings'])
  const prefs = setPageHidden(defaultNavPrefs, 'Settings', true)
  assert.deepEqual(prefs.hidden, [])
  assert.deepEqual(sanitizeNavPrefs({ hidden: ['Settings', 'Keys'] }).hidden, ['Keys'])
})

test('a stored order is applied and pages added later keep their default slot', () => {
  const prefs = sanitizeNavPrefs({ order: { analytics: ['Pricing', 'Insights'] } })
  assert.deepEqual(orderedGroupPages(prefs, 'analytics'), [
    'Pricing',
    'Insights',
    'Trends',
    'Ranking',
  ])
  assert.deepEqual(visibleNav(prefs)[3].pages, ['Pricing', 'Insights', 'Trends', 'Ranking'])
})

test('a stale order with foreign, unknown or duplicate pages is repaired', () => {
  const prefs = sanitizeNavPrefs({
    order: { analytics: ['Overview', 'Nope', 'Trends', 'Trends'], operate: 'nonsense' },
  })
  assert.deepEqual(orderedGroupPages(prefs, 'analytics'), ['Trends', 'Insights', 'Ranking', 'Pricing'])
  assert.deepEqual(orderedGroupPages(prefs, 'operate'), ['Overview', 'Routing'])
})

test('moving a page swaps inside its own group only and stops at the edges', () => {
  const moved = movePageInGroup(defaultNavPrefs, 'Ranking', -1)
  assert.deepEqual(orderedGroupPages(moved, 'analytics'), ['Insights', 'Ranking', 'Trends', 'Pricing'])
  assert.deepEqual(orderedGroupPages(moved, 'gateway'), ['Providers', 'Keys', 'Plaza'])
  assert.equal(movePageInGroup(defaultNavPrefs, 'Overview', -1), defaultNavPrefs)
  assert.equal(movePageInGroup(defaultNavPrefs, 'System', 1), defaultNavPrefs)
})

test('folding a group toggles without touching visibility', () => {
  const folded = toggleGroupFolded(defaultNavPrefs, 'records')
  assert.deepEqual(folded.folded, ['records'])
  assert.deepEqual(visibleNav(folded)[2].pages, ['Requests', 'Audit'])
  assert.deepEqual(toggleGroupFolded(folded, 'records').folded, [])
})

test('garbage preferences fall back to the defaults', () => {
  for (const raw of [null, 42, 'x', [], {}, { hidden: 'Keys', folded: {}, order: 7, width: 'wide' }]) {
    assert.deepEqual(sanitizeNavPrefs(raw), { ...defaultNavPrefs })
  }
  assert.equal(clampSidebarWidth(10), 200)
  assert.equal(clampSidebarWidth(9999), 320)
  assert.equal(clampSidebarWidth(264.4), 264)
  assert.equal(setSidebarWidth(defaultNavPrefs, 288).width, 288)
})

test('preferences round-trip through storage and a broken entry is ignored', () => {
  const store = new Map()
  const storage = {
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => store.set(key, value),
  }
  const prefs = setSidebarWidth(
    toggleGroupFolded(movePageInGroup(setPageHidden(defaultNavPrefs, 'Audit', true), 'Keys', -1), 'plugins'),
    264,
  )
  writeNavPrefs(prefs, storage)
  assert.deepEqual(readNavPrefs(storage), prefs)
  store.set(navPrefsKey, '{not json')
  assert.deepEqual(readNavPrefs(storage), { ...defaultNavPrefs })
})

test('a hash resolves to its page, the legacy Analytics alias to trends, anything unknown to the overview', () => {
  assert.equal(resolveHashPage('#Insights'), 'Insights')
  assert.equal(resolveHashPage('System'), 'System')
  assert.equal(resolveHashPage('#Analytics'), 'Trends')
  assert.equal(resolveHashPage(''), 'Overview')
})
