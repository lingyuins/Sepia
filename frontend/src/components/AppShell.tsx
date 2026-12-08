import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import {
  ArrowUpRight,
  Blocks,
  ChevronDown,
  ChevronRight,
  CircleHelp,
  Command,
  ExternalLink,
  GitBranch,
  Inbox,
  KeyRound,
  Layers3,
  LayoutDashboard,
  Lightbulb,
  Menu as MenuIcon,
  Moon,
  ScrollText,
  Search,
  Server,
  Settings,
  Store,
  Sun,
  TrendingUp,
  Trophy,
  X,
  type LucideIcon,
} from 'lucide-react'
import { Dialog } from '@headlessui/react'
import { useTranslation, useWorkspace } from '../workspace'
import { StatusDot } from './UI'
import { gatewayDisplayHost } from '../gateway'
import {
  allPages,
  flatNavPages,
  groupOf,
  navGroups,
  navPages,
  readNavPrefs,
  toggleGroupFolded,
  visibleNav,
  writeNavPrefs,
  type NavPrefs,
  type Page,
} from '../nav'

export type { Page }

const pageIcons: Record<Page, LucideIcon> = {
  Overview: LayoutDashboard,
  Routing: GitBranch,
  Providers: Layers3,
  Keys: KeyRound,
  Plaza: Store,
  Requests: Inbox,
  Audit: ScrollText,
  Insights: Lightbulb,
  Trends: TrendingUp,
  Ranking: Trophy,
  Plugins: Blocks,
  Settings: Settings,
  System: Server,
}

export function Logo({ compact = false }: { compact?: boolean }) {
  return (
    <div className="brand">
      <span className="brand-symbol" aria-hidden="true">
        <i />
        <i />
        <i />
      </span>
      {!compact && (
        <span>
          sepia<span className="brand-dot">.</span>
        </span>
      )}
    </div>
  )
}

// Octopus navigation layout: a floating rounded rail with text labels on wide
// screens and a floating horizontal icon strip on phones. Labels are rendered
// OUTSIDE the scrolling strip (fixed, anchored to each button's viewport rect)
// because a non-visible overflow on one axis also clips the other — the same
// constraint the reference console solved with fixed label layers.
function OctopusNav({
  page,
  prefs,
  onNavigate,
}: {
  page: Page
  prefs: NavPrefs
  onNavigate: (page: Page) => void
}) {
  const { settings } = useWorkspace()
  const t = useTranslation()
  const pages = useMemo(() => flatNavPages(prefs), [prefs])
  const [isMobile, setIsMobile] = useState(
    () =>
      typeof window !== 'undefined' &&
      window.matchMedia('(max-width: 767px)').matches,
  )
  const [pressed, setPressed] = useState<Page | null>(null)
  const [anchors, setAnchors] = useState<Partial<Record<Page, { x: number; y: number }>>>({})
  const navRef = useRef<HTMLElement | null>(null)
  const buttonRefs = useRef(new Map<Page, HTMLButtonElement>())

  useEffect(() => {
    const query = window.matchMedia('(max-width: 767px)')
    const sync = () => setIsMobile(query.matches)
    sync()
    query.addEventListener('change', sync)
    return () => query.removeEventListener('change', sync)
  }, [])

  const labelIds = useMemo(() => {
    if (!isMobile) return [] as Page[]
    const ids = new Set<Page>()
    ids.add(page)
    if (pressed) ids.add(pressed)
    return [...ids]
  }, [isMobile, page, pressed])

  const updateAnchors = useCallback(() => {
    if (!isMobile || labelIds.length === 0) {
      setAnchors((prev) => (Object.keys(prev).length === 0 ? prev : {}))
      return
    }
    const next: Partial<Record<Page, { x: number; y: number }>> = {}
    for (const id of labelIds) {
      const element = buttonRefs.current.get(id)
      if (!element) continue
      const rect = element.getBoundingClientRect()
      next[id] = { x: rect.left + rect.width / 2, y: rect.top }
    }
    setAnchors(next)
  }, [isMobile, labelIds])

  useLayoutEffect(() => {
    updateAnchors()
  }, [updateAnchors, pages])

  useEffect(() => {
    if (!isMobile) return
    const nav = navRef.current
    const onScrollOrResize = () => updateAnchors()
    window.addEventListener('resize', onScrollOrResize)
    // capture catches scrolling from the strip and from any page scroller
    window.addEventListener('scroll', onScrollOrResize, true)
    nav?.addEventListener('scroll', onScrollOrResize)
    return () => {
      window.removeEventListener('resize', onScrollOrResize)
      window.removeEventListener('scroll', onScrollOrResize, true)
      nav?.removeEventListener('scroll', onScrollOrResize)
    }
  }, [isMobile, updateAnchors])

  // Bring the active destination into view by scrolling the strip itself —
  // never the page. Centring it keeps both neighbours tappable.
  useEffect(() => {
    if (!isMobile) return
    const nav = navRef.current
    const element = buttonRefs.current.get(page)
    if (!nav || !element) return
    const centered = element.offsetLeft - (nav.clientWidth - element.offsetWidth) / 2
    const max = nav.scrollWidth - nav.clientWidth
    nav.scrollTo({
      left: Math.max(0, Math.min(max, centered)),
      behavior: settings.reducedMotion ? 'auto' : 'smooth',
    })
  }, [isMobile, page, pages, settings.reducedMotion])

  return (
    <>
      <nav ref={navRef} className="nav-octopus" aria-label={t('navPrimaryLabel')}>
        {pages.map((item) => {
          const Icon = pageIcons[item]
          const active = page === item
          return (
            <button
              type="button"
              key={item}
              ref={(node) => {
                if (node) buttonRefs.current.set(item, node)
                else buttonRefs.current.delete(item)
              }}
              className={`nav-octopus-item${active ? ' active' : ''}`}
              aria-label={t(navPages[item].labelKey)}
              aria-current={active ? 'page' : undefined}
              onClick={() => onNavigate(item)}
              onPointerDown={() => {
                if (isMobile) setPressed(item)
              }}
              onPointerUp={() => setPressed(null)}
              onPointerLeave={() => setPressed(null)}
              onPointerCancel={() => setPressed(null)}
            >
              <Icon size={18} strokeWidth={1.5} aria-hidden="true" />
              <span className="nav-octopus-text">{t(navPages[item].labelKey)}</span>
            </button>
          )
        })}
      </nav>
      {isMobile &&
        labelIds.map((id) => {
          const anchor = anchors[id]
          if (!anchor) return null
          return (
            <span
              key={`nav-octopus-label-${id}`}
              className="nav-octopus-label"
              style={{ left: anchor.x, top: anchor.y }}
              aria-hidden="true"
            >
              {t(navPages[id].labelKey)}
            </span>
          )
        })}
    </>
  )
}

export function Sidebar({
  page,
  mobileOpen,
  onCloseMobile,
  onNavigate,
  onOpenHelp,
}: {
  page: Page
  mobileOpen: boolean
  onCloseMobile: () => void
  onNavigate: (page: Page) => void
  onOpenHelp: () => void
}) {
  const { settings, providers, plugins, clientKeys } = useWorkspace()
  const t = useTranslation()
  const enabledCount = providers.filter((provider) => provider.enabled).length
  const [prefs, setPrefs] = useState<NavPrefs>(() => readNavPrefs())
  const groups = useMemo(() => visibleNav(prefs), [prefs])

  useEffect(() => {
    writeNavPrefs(prefs)
  }, [prefs])

  // The main column offsets itself by the same width, so the variable lives on
  // the document element instead of being threaded through every layout. Both
  // attributes are applied before paint so switching the style never flashes
  // the other navigation chrome. CSS and the topbar's mobile menu button key
  // off the layout: the Octopus navigation has no drawer, so the menu trigger
  // must not appear there.
  useLayoutEffect(() => {
    document.documentElement.style.setProperty('--sidebar-width', `${prefs.width}px`)
    document.documentElement.dataset.navigation = prefs.layout
  }, [prefs.layout, prefs.width])

  // The navigation editor lives in Settings and writes the same localStorage
  // key, so the sidebar re-reads it whenever that editor publishes a change.
  useEffect(() => {
    const sync = () => setPrefs(readNavPrefs())
    window.addEventListener('sepia-nav-prefs', sync)
    return () => window.removeEventListener('sepia-nav-prefs', sync)
  }, [])

  const counts: Partial<Record<Page, number>> = {
    Providers: providers.length,
    Keys: clientKeys.length,
    Plugins: plugins.length,
  }

  if (prefs.layout === 'octopus') {
    return <OctopusNav page={page} prefs={prefs} onNavigate={onNavigate} />
  }

  return (
    <>
      {mobileOpen && (
        <button
          type="button"
          className="mobile-overlay"
          onClick={onCloseMobile}
          aria-label={t('closeNavigation')}
        />
      )}
      <aside className={`sidebar ${mobileOpen ? 'mobile-open' : ''}`}>
        <div className="sidebar-top">
          <Logo />
          <button
            type="button"
            className="mobile-close icon-button"
            onClick={onCloseMobile}
            aria-label={t('closeNavigation')}
          >
            <X size={18} />
          </button>
        </div>

        <div className="sidebar-workspace">
          <span className="sidebar-workspace-mark" aria-hidden="true">
            {settings.workspace.charAt(0).toUpperCase()}
          </span>
          <div className="sidebar-workspace-copy">
            <strong>{settings.workspace}</strong>
            <span>{t('browserWorkspace')}</span>
          </div>
        </div>

        <nav className="sidebar-nav" aria-label={t('workspace')}>
          {groups.map((group) => {
            const folded = prefs.folded.includes(group.id)
            return (
              <div className="nav-group" key={group.id}>
                <button
                  type="button"
                  className={`nav-label nav-group-toggle${folded ? ' folded' : ''}`}
                  aria-expanded={!folded}
                  onClick={() => setPrefs((current) => toggleGroupFolded(current, group.id))}
                >
                  <span>{t(group.labelKey)}</span>
                  <ChevronDown size={13} />
                </button>
                {!folded &&
                  group.pages.map((item) => {
                    const Icon = pageIcons[item]
                    const count = counts[item]
                    return (
                      <button
                        type="button"
                        key={item}
                        className={`nav-item ${page === item ? 'active' : ''}`}
                        aria-current={page === item ? 'page' : undefined}
                        onClick={() => onNavigate(item)}
                      >
                        <Icon size={17} />
                        <span>{t(navPages[item].labelKey)}</span>
                        {count !== undefined && count > 0 && (
                          <span className="nav-count tabular">{count}</span>
                        )}
                      </button>
                    )
                  })}
              </div>
            )
          })}
        </nav>

        <div className="sidebar-bottom">
          <button type="button" className="nav-item" onClick={onOpenHelp}>
            <CircleHelp size={17} />
            <span>{t('helpDocs')}</span>
            <ExternalLink size={12} className="nav-trailing-icon" />
          </button>

          <div className="gateway-card">
            <span className="gateway-live-row">
              <StatusDot />
              <span>{t('gatewayOperational')}</span>
            </span>
            <code className="mono">{gatewayDisplayHost(settings)}</code>
            <small className="tabular">
              {enabledCount} / {providers.length} {t('providersEnabledShort')}
            </small>
          </div>
        </div>
      </aside>
    </>
  )
}

export function Topbar({
  page,
  onOpenMobile,
  onOpenSearch,
  onOpenWorkspace,
}: {
  page: Page
  onOpenMobile: () => void
  onOpenSearch: () => void
  onOpenWorkspace: () => void
}) {
  const { settings, setSettings, session } = useWorkspace()
  const t = useTranslation()
  const octopus = settings.theme.startsWith('Octopus')
  const isLight =
    settings.theme === 'Light' ||
    settings.theme === 'Octopus light' ||
    (settings.theme === 'System' &&
      typeof window !== 'undefined' &&
      window.matchMedia('(prefers-color-scheme: light)').matches)

  const toggleTheme = () => {
    setSettings({
      ...settings,
      theme: octopus
        ? isLight ? 'Octopus dark' : 'Octopus light'
        : isLight ? 'Sepia dark' : 'Light',
    })
  }

  return (
    <header className="topbar">
      <div className="topbar-left">
        <button
          type="button"
          className="mobile-menu icon-button"
          onClick={onOpenMobile}
          aria-label={t('openNavigation')}
        >
          <MenuIcon size={20} />
        </button>
        <nav className="breadcrumb" aria-label={t('breadcrumb')}>
          <span>{t('workspace')}</span>
          <ChevronRight size={13} aria-hidden="true" />
          <span>{t(navGroups.find((group) => group.id === groupOf(page))!.labelKey)}</span>
          <ChevronRight size={13} aria-hidden="true" />
          <strong>{t(navPages[page].labelKey)}</strong>
        </nav>
      </div>

      <div className="topbar-actions">
        <button type="button" className="top-search" onClick={onOpenSearch}>
          <Search size={15} />
          <span>{t('searchAnything')}</span>
          <kbd>
            <Command size={11} /> K
          </kbd>
        </button>
        <button
          type="button"
          className="icon-button top-theme-toggle"
          onClick={toggleTheme}
          aria-label={isLight ? t('darkTheme') : t('lightTheme')}
          title={isLight ? t('darkTheme') : t('lightTheme')}
        >
          {isLight ? <Moon size={16} /> : <Sun size={16} />}
        </button>
        <button
          type="button"
          className="top-avatar"
          onClick={onOpenWorkspace}
          aria-label={t('workspaceProfile')}
        >
          {(session?.username || settings.workspace).charAt(0).toUpperCase()}
        </button>
      </div>
    </header>
  )
}

export function CommandPalette({
  open,
  onClose,
  onNavigate,
}: {
  open: boolean
  onClose: () => void
  onNavigate: (page: Page) => void
}) {
  const { providers, plugins, routes, requests } = useWorkspace()
  const t = useTranslation()
  const [query, setQuery] = useState('')
  const [activeIndex, setActiveIndex] = useState(0)

  // Every destination stays searchable even when it is hidden from the
  // sidebar, so the palette is always a way back to a hidden page.
  const pageItems: { label: string; page: Page; type: string; icon: LucideIcon }[] = useMemo(
    () =>
      allPages.map((page) => ({
        label: t(navPages[page].labelKey),
        page,
        type: t('page'),
        icon: pageIcons[page],
      })),
    [t],
  )

  const entityItems = useMemo(
    () => [
      ...providers.map((item) => ({
        label: item.name,
        type: t('provider'),
        page: 'Providers' as Page,
        icon: Layers3,
      })),
      ...routes.map((item) => ({
        label: item.name || item.slug,
        type: t('route'),
        page: 'Routing' as Page,
        icon: GitBranch,
      })),
      ...plugins.map((item) => ({
        label: item.name,
        type: t('plugins'),
        page: 'Plugins' as Page,
        icon: Blocks,
      })),
      ...requests.slice(0, 20).map((item) => ({
        label: item.model,
        type: t('requests'),
        page: 'Requests' as Page,
        icon: Inbox,
      })),
    ],
    [providers, routes, plugins, requests, t],
  )

  const results = useMemo(() => {
    const needle = query.trim().toLowerCase()
    const combined = [...pageItems, ...entityItems]
    if (!needle) return combined.slice(0, 10)
    return combined
      .filter((item) => `${item.label} ${item.type}`.toLowerCase().includes(needle))
      .slice(0, 12)
  }, [pageItems, entityItems, query])

  useEffect(() => {
    setActiveIndex(0)
  }, [query, open])

  const selectResult = (target: Page) => {
    onNavigate(target)
    onClose()
    setQuery('')
  }

  const handleKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (!results.length) return
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      setActiveIndex((current) => (current + 1) % results.length)
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      setActiveIndex((current) => (current - 1 + results.length) % results.length)
    } else if (event.key === 'Enter') {
      event.preventDefault()
      const chosen = results[activeIndex] || results[0]
      if (chosen) selectResult(chosen.page)
    }
  }

  return (
    <Dialog open={open} onClose={onClose} className="dialog-root">
      <div className="dialog-backdrop" aria-hidden="true" />
      <div className="dialog-position search-position">
        <Dialog.Panel className="dialog-panel search-dialog glass-panel">
          <div className="search-dialog-input">
            <Search size={18} />
            <input
              autoFocus
              placeholder={t('searchPlaceholder')}
              aria-label={t('searchWorkspace')}
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              onKeyDown={handleKeyDown}
            />
            <button
              type="button"
              className="icon-button"
              onClick={onClose}
              aria-label={t('close')}
            >
              <X size={16} />
            </button>
          </div>
          <div className="search-results" role="listbox">
            <span className="nav-label">{t('page')}</span>
            {results.map(({ label, icon: Icon, type, page: target }, index) => (
              <button
                type="button"
                role="option"
                aria-selected={index === activeIndex}
                className={index === activeIndex ? 'is-focused' : ''}
                key={`${type}-${label}-${index}`}
                onMouseEnter={() => setActiveIndex(index)}
                onClick={() => selectResult(target)}
              >
                <Icon size={16} />
                <span>{label}</span>
                <small>{type}</small>
                <ArrowUpRight size={14} />
              </button>
            ))}
            {!results.length && <p>{t('searchEmpty')}</p>}
          </div>
          <div className="search-footer">
            <span>
              <kbd>↵</kbd> {t('toSelect')}
            </span>
            <span>
              <kbd>esc</kbd> {t('toClose')}
            </span>
          </div>
        </Dialog.Panel>
      </div>
    </Dialog>
  )
}
