import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import {
  Activity,
  ArrowUpRight,
  Blocks,
  ChevronDown,
  ChevronRight,
  CircleHelp,
  CircleArrowUp,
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
import { api } from '../api'
import { StatusDot } from './UI'
import { gatewayDisplayHost } from '../gateway'
import { formatVersion, updateHintAvailable } from '../self-update'
import { useUpdateHint } from '../use-update-hint'
import { resolveThemeMode, systemPrefersLight } from '../theme'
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
  Traffic: Activity,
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
  const navRef = useRef<HTMLElement | null>(null)
  const activeRef = useRef<HTMLButtonElement | null>(null)

  // Bring the active destination into view by scrolling the strip itself —
  // never the page. Centring it keeps both neighbours tappable.
  useLayoutEffect(() => {
    const nav = navRef.current
    const element = activeRef.current
    if (!nav || !element) return
    const observer = new ResizeObserver(() => {
      if (!window.matchMedia('(max-width: 767px)').matches) return
      nav.scrollTo({
        left: element.offsetLeft - (nav.clientWidth - element.offsetWidth) / 2,
        behavior: settings.reducedMotion ? 'auto' : 'smooth',
      })
    })
    observer.observe(nav)
    observer.observe(element)
    return () => observer.disconnect()
  }, [page, pages, settings.language, settings.reducedMotion])

  return (
    <nav ref={navRef} className="nav-octopus" aria-label={t('navPrimaryLabel')}>
      {pages.map((item) => {
        const Icon = pageIcons[item]
        const active = page === item
        return (
          <button
            type="button"
            key={item}
            ref={active ? activeRef : undefined}
            className={`nav-octopus-item${active ? ' active' : ''}`}
            aria-label={t(navPages[item].labelKey)}
            aria-current={active ? 'page' : undefined}
            onClick={() => onNavigate(item)}
          >
            <Icon size={18} strokeWidth={1.5} aria-hidden="true" />
            <span className="nav-octopus-text">{t(navPages[item].labelKey)}</span>
          </button>
        )
      })}
    </nav>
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
  // While the gateway shares a theme its navigation style and width replace
  // this browser's own; the pages, their order and folding stay this browser's.
  const shown = settings.sharedThemeEnabled
    ? { ...prefs, layout: settings.navLayout, width: settings.sidebarWidth }
    : prefs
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
    document.documentElement.style.setProperty('--sidebar-width', `${shown.width}px`)
    document.documentElement.dataset.navigation = shown.layout
  }, [shown.layout, shown.width])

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

  if (shown.layout === 'octopus') {
    return <OctopusNav page={page} prefs={shown} onNavigate={onNavigate} />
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
  themeSwitchPending,
  onOpenMobile,
  onOpenSearch,
  onOpenWorkspace,
  onOpenSystem,
}: {
  page: Page
  themeSwitchPending: boolean
  onOpenMobile: () => void
  onOpenSearch: () => void
  onOpenWorkspace: () => void
  onOpenSystem: () => void
}) {
  const { settings, setSettings, session, run, notify } = useWorkspace()
  const t = useTranslation()
  const { hint: updateHint, ignoredVersion, ignore: ignoreUpdate } = useUpdateHint()
  const updateVersion = updateHintAvailable(updateHint, ignoredVersion) ? updateHint!.latest_version : null
  const isLight = resolveThemeMode(settings.themeMode, systemPrefersLight()) === 'light'
  // A shared theme belongs to the gateway: only an administrator of a primary
  // gateway may switch its color mode.
  const themeEditable = !themeSwitchPending && (
    !settings.sharedThemeEnabled ||
    (session?.role === 'admin' && session.can_edit && session.site_role !== 'replica')
  )
  const themeLabel = isLight ? t('darkTheme') : t('lightTheme')

  const toggleTheme = async () => {
    if (!themeEditable) return
    const themeMode = isLight ? 'dark' : 'light'
    if (!settings.sharedThemeEnabled) {
      setSettings((current) => current.sharedThemeEnabled ? current : { ...current, themeMode })
      return
    }
    // The settings refresh owns the shared mode and may also change ownership.
    try {
      await run(() =>
        api('/api/v1/settings', {
          method: 'POST',
          body: JSON.stringify({ shared_theme_mode: themeMode }),
        }), ['settings'],
      )
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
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
        {session?.site_role === 'replica' && (
          <span className="site-replica-chip" title={t('siteBadgeReplicaTitle')}>{t('siteRoleReplica')}</span>
        )}
        {updateVersion && (
          <span className="top-update-group">
            <button
              type="button"
              className="icon-button top-update-hint"
              onClick={onOpenSystem}
              aria-label={t('updateHintTitle', { version: formatVersion(updateVersion) })}
              title={`${t('updateHintTitle', { version: formatVersion(updateVersion) })} · ${t('system')}`}
            >
              <CircleArrowUp size={18} aria-hidden="true" />
              <span className="top-update-dot" aria-hidden="true" />
            </button>
            <button
              type="button"
              className="icon-button top-update-dismiss"
              onClick={() => ignoreUpdate(updateVersion)}
              aria-label={t('updateHintIgnore', { version: formatVersion(updateVersion) })}
              title={t('updateHintIgnore', { version: formatVersion(updateVersion) })}
            >
              <X size={13} aria-hidden="true" />
            </button>
          </span>
        )}
        {ignoredVersion && !updateVersion && (
          <button
            type="button"
            className="icon-button top-update-hint is-ignored"
            onClick={onOpenSystem}
            aria-label={t('updateHintIgnored', { version: formatVersion(ignoredVersion) })}
            title={t('updateHintIgnored', { version: formatVersion(ignoredVersion) })}
          >
            <CircleArrowUp size={18} aria-hidden="true" />
          </button>
        )}
        <button type="button" className="top-search" onClick={onOpenSearch} aria-label={t('searchAnything')}>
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
          disabled={!themeEditable}
          aria-label={themeLabel}
          title={themeSwitchPending ? `${t('settings')} · ${t('sharedTheme')}` : themeEditable ? themeLabel : t('sharedThemeReadOnly')}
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
