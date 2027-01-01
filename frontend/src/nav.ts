import type { TranslationKey } from './i18n'

// Navigation model. The console mirrors the six destination groups of the
// reference console (operate / gateway / records / analytics / plugins /
// control); destinations Sepia does not implement are simply absent instead of
// occupying a dead slot. Everything here is pure so the customization rules are
// covered by node:test without a DOM.
export type Page =
  | 'Overview'
  | 'Routing'
  | 'Providers'
  | 'Keys'
  | 'Plaza'
  | 'Requests'
  | 'Audit'
  | 'Insights'
  | 'Trends'
  | 'Ranking'
  | 'Traffic'
  | 'Plugins'
  | 'Settings'
  | 'System'

export type NavGroupId =
  | 'operate'
  | 'gateway'
  | 'records'
  | 'analytics'
  | 'plugins'
  | 'control'

export const navGroups: { id: NavGroupId; labelKey: TranslationKey; pages: readonly Page[] }[] = [
  { id: 'operate', labelKey: 'navOperate', pages: ['Overview', 'Routing'] },
  { id: 'gateway', labelKey: 'navGateway', pages: ['Providers', 'Keys', 'Plaza'] },
  { id: 'records', labelKey: 'navRecords', pages: ['Requests', 'Audit'] },
  { id: 'analytics', labelKey: 'navAnalytics', pages: ['Insights', 'Trends', 'Ranking', 'Traffic'] },
  { id: 'plugins', labelKey: 'navPlugins', pages: ['Plugins'] },
  { id: 'control', labelKey: 'navControl', pages: ['Settings', 'System'] },
]

export const navPages: Record<Page, { labelKey: TranslationKey; group: NavGroupId }> = {
  Overview: { labelKey: 'overview', group: 'operate' },
  Routing: { labelKey: 'routing', group: 'operate' },
  Providers: { labelKey: 'providers', group: 'gateway' },
  Keys: { labelKey: 'keys', group: 'gateway' },
  Plaza: { labelKey: 'plaza', group: 'gateway' },
  Requests: { labelKey: 'requests', group: 'records' },
  Audit: { labelKey: 'audit', group: 'records' },
  Insights: { labelKey: 'insights', group: 'analytics' },
  Trends: { labelKey: 'trends', group: 'analytics' },
  Ranking: { labelKey: 'ranking', group: 'analytics' },
  Traffic: { labelKey: 'traffic', group: 'analytics' },
  Plugins: { labelKey: 'plugins', group: 'plugins' },
  Settings: { labelKey: 'settings', group: 'control' },
  System: { labelKey: 'system', group: 'control' },
}

export const allPages: Page[] = navGroups.flatMap((group) => [...group.pages])

// Settings owns the navigation editor, so hiding it would lock the user out of
// the only place that can restore a hidden page.
export const lockedPages: Page[] = ['Settings']

export const sidebarWidths = [216, 240, 264, 288, 320] as const
export const minSidebarWidth = 200
export const maxSidebarWidth = 320

// The navigation chrome is independent of the colour skin: the default Sepia
// layout is the fixed grouped sidebar, while `octopus` renders the floating
// bottom icon strip (phones) / floating text rail (wide screens) of the
// reference console, without groups.
export type NavLayout = 'sepia' | 'octopus'

export type NavPrefs = {
  hidden: Page[]
  order: Partial<Record<NavGroupId, Page[]>>
  folded: NavGroupId[]
  width: number
  layout: NavLayout
}

export const defaultNavPrefs: NavPrefs = {
  hidden: [],
  order: {},
  folded: [],
  width: 216,
  layout: 'sepia',
}

export const navPrefsKey = 'sepia.nav.v1'

const groupIds = navGroups.map((group) => group.id)

export function isPage(value: unknown): value is Page {
  return typeof value === 'string' && Object.prototype.hasOwnProperty.call(navPages, value)
}

export function isNavGroupId(value: unknown): value is NavGroupId {
  return typeof value === 'string' && groupIds.includes(value as NavGroupId)
}

export function isNavLayout(value: unknown): value is NavLayout {
  return value === 'sepia' || value === 'octopus'
}

export function groupOf(page: Page): NavGroupId {
  return navPages[page].group
}

function uniquePages(values: unknown, group?: NavGroupId): Page[] {
  if (!Array.isArray(values)) return []
  const seen = new Set<Page>()
  const pages: Page[] = []
  for (const value of values) {
    if (!isPage(value) || seen.has(value)) continue
    if (group && navPages[value].group !== group) continue
    seen.add(value)
    pages.push(value)
  }
  return pages
}

export function clampSidebarWidth(value: unknown): number {
  const width = typeof value === 'number' ? value : Number(value)
  if (!Number.isFinite(width)) return defaultNavPrefs.width
  return Math.min(maxSidebarWidth, Math.max(minSidebarWidth, Math.round(width)))
}

// Unknown pages, foreign-group pages and duplicates are dropped instead of
// throwing: a stale localStorage value must never break the shell.
export function sanitizeNavPrefs(raw: unknown): NavPrefs {
  if (typeof raw !== 'object' || raw === null) return { ...defaultNavPrefs }
  const source = raw as Partial<Record<keyof NavPrefs, unknown>>
  const order: Partial<Record<NavGroupId, Page[]>> = {}
  const rawOrder = source.order
  if (typeof rawOrder === 'object' && rawOrder !== null) {
    for (const group of navGroups) {
      const pages = uniquePages((rawOrder as Record<string, unknown>)[group.id], group.id)
      if (pages.length) order[group.id] = pages
    }
  }
  const folded = Array.isArray(source.folded)
    ? groupIds.filter((id) => (source.folded as unknown[]).includes(id))
    : []
  return {
    hidden: uniquePages(source.hidden).filter((page) => !lockedPages.includes(page)),
    order,
    folded,
    width: clampSidebarWidth(source.width),
    // Old preferences (and any corrupt value) keep the Sepia sidebar: the
    // Octopus layout is opt-in, never a silent migration.
    layout: isNavLayout(source.layout) ? source.layout : 'sepia',
  }
}

export function readNavPrefs(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage === 'undefined'
    ? undefined
    : localStorage,
): NavPrefs {
  if (!storage) return { ...defaultNavPrefs }
  try {
    const raw = storage.getItem(navPrefsKey)
    if (!raw) return { ...defaultNavPrefs }
    return sanitizeNavPrefs(JSON.parse(raw))
  } catch {
    return { ...defaultNavPrefs }
  }
}

export function writeNavPrefs(
  prefs: NavPrefs,
  storage: Pick<Storage, 'setItem'> | undefined = typeof localStorage === 'undefined'
    ? undefined
    : localStorage,
): void {
  if (!storage) return
  try {
    storage.setItem(navPrefsKey, JSON.stringify(prefs))
  } catch {
    // A full or blocked storage must not break navigation; the prefs simply
    // stay session-local.
  }
}

// Group order stays fixed (it mirrors the reference console); only the pages
// inside a group are reorderable. A group whose every page is hidden is
// dropped so the sidebar never shows an empty heading.
export function orderedGroupPages(prefs: NavPrefs, group: NavGroupId): Page[] {
  const base = navGroups.find((item) => item.id === group)?.pages ?? []
  const custom = prefs.order[group] ?? []
  const ordered = custom.filter((page) => base.includes(page))
  return [...ordered, ...base.filter((page) => !ordered.includes(page))]
}

export function visibleNav(prefs: NavPrefs): { id: NavGroupId; labelKey: TranslationKey; pages: Page[] }[] {
  return navGroups
    .map((group) => ({
      id: group.id,
      labelKey: group.labelKey,
      pages: orderedGroupPages(prefs, group.id).filter((page) => !prefs.hidden.includes(page)),
    }))
    .filter((group) => group.pages.length > 0)
}

export function setPageHidden(prefs: NavPrefs, page: Page, hidden: boolean): NavPrefs {
  if (lockedPages.includes(page)) return prefs
  const next = hidden
    ? [...prefs.hidden, page]
    : prefs.hidden.filter((item) => item !== page)
  return { ...prefs, hidden: [...new Set(next)] }
}

// The Octopus layout has no group headings and nothing to fold: it flattens
// every visible page in group order (respecting the per-group order).
export function flatNavPages(prefs: NavPrefs): Page[] {
  return visibleNav(prefs).flatMap((group) => group.pages)
}

export function movePageInGroup(prefs: NavPrefs, page: Page, delta: number): NavPrefs {
  const group = groupOf(page)
  const pages = orderedGroupPages(prefs, group)
  const index = pages.indexOf(page)
  const target = index + delta
  if (index < 0 || target < 0 || target >= pages.length) return prefs
  const next = [...pages]
  next.splice(target, 0, next.splice(index, 1)[0])
  return { ...prefs, order: { ...prefs.order, [group]: next } }
}

export function toggleGroupFolded(prefs: NavPrefs, group: NavGroupId): NavPrefs {
  const folded = prefs.folded.includes(group)
    ? prefs.folded.filter((id) => id !== group)
    : [...prefs.folded, group]
  return { ...prefs, folded }
}

export function setSidebarWidth(prefs: NavPrefs, width: number): NavPrefs {
  return { ...prefs, width: clampSidebarWidth(width) }
}

export function setNavLayout(prefs: NavPrefs, layout: NavLayout): NavPrefs {
  return { ...prefs, layout: isNavLayout(layout) ? layout : 'sepia' }
}

// `Analytics` was the single destination before the split into Insights /
// Trends / Ranking, so an old bookmark must keep working: it resolves to the
// trend view instead of silently landing on the overview. `Pricing` was removed
// (the plaza owns channel prices); its bookmarks land on the plaza.
const hashAliases: Record<string, Page> = { Analytics: 'Trends', Pricing: 'Plaza' }

export function resolveHashPage(hash: string): Page {
  // A hash may carry a query (`#Insights?group=client` — the routing map's
  // client cards seed the Insights grouping); only the path names the page.
  const value = hash.replace(/^#/, '').split('?')[0]
  if (isPage(value)) return value
  return hashAliases[value] ?? 'Overview'
}
