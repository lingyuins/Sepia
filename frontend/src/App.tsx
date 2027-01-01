import { useEffect, useLayoutEffect, useState } from 'react'
import { useWorkspace, useTranslation, type RequestRecord } from './workspace'
import { api, mapRequest, providerInput, type ApiRequest } from './api'
import { useProviderEditor } from './use-provider-editor'
import { useLiveRead } from './use-live-read'
import { isActiveStatus } from './status'
import { ProviderDialog } from './components/Provider'
import { Modal } from './components/UI'
import { CommandPalette, Logo, Sidebar, Topbar } from './components/AppShell'
import { resolveHashPage as resolvePage, type Page } from './nav'
import { formatVersion } from './self-update'
import { OverviewView } from './views/OverviewView'
import { ProvidersView } from './views/ProvidersView'
import { PlazaView } from './views/PlazaView'
import { RoutingView } from './views/RoutingView'
import { PluginsView } from './views/PluginsView'
import { RequestsView } from './views/RequestsView'
import { InsightsView } from './views/InsightsView'
import { TrendsView } from './views/TrendsView'
import { RankingView } from './views/RankingView'
import { TrafficView } from './views/TrafficView'
import { KeysView } from './views/KeysView'
import { AuditView } from './views/AuditView'
import { SystemView } from './views/SystemView'
import SettingsView, { type ThemeSwitch } from './components/SettingsView'
import { HelpDialog, WorkspaceDialog } from './components/ShellDialogs'
import { RequestDetails } from './components/RequestDetails'

const resolveHashPage = (): Page => resolvePage(window.location.hash)

function App() {
  const { settings, providers, requests, notify, run, version, session } = useWorkspace()
  const t = useTranslation()

  const [page, setPage] = useState<Page>(resolveHashPage)
  const [mobileNav, setMobileNav] = useState(false)
  const canEdit = Boolean(session?.can_edit)
  const addProvider = useProviderEditor(canEdit, async ({ provider, keys }, isCurrent) => {
    await run(() =>
      api('/api/v1/providers', {
        method: 'POST',
        body: JSON.stringify(providerInput(provider, keys)),
      }), ['providers'], isCurrent,
    )
    return t('providerConnected', { name: provider.name })
  })
  const [searchOpen, setSearchOpen] = useState(false)
  const [helpOpen, setHelpOpen] = useState(false)
  const [workspaceOpen, setWorkspaceOpen] = useState(false)
  const [themeSwitch, setThemeSwitch] = useState<ThemeSwitch>()
  useLayoutEffect(() => setThemeSwitch(undefined), [session])
  const [selectedRequest, setSelectedRequest] = useState<RequestRecord | null>(null)
  const activeId = selectedRequest && isActiveStatus(selectedRequest.status) ? selectedRequest.id : null
  const latest = activeId ? requests.find((row) => row.id === activeId) : undefined
  const { data: historical } = useLiveRead<ApiRequest>(
    activeId && !latest ? '/api/v1/requests/' + encodeURIComponent(activeId) : null, requests,
  )
  useEffect(() => {
    const row = latest ?? (historical && mapRequest(historical))
    if (row) setSelectedRequest((current) => current?.id === row.id && isActiveStatus(current.status) ? row : current)
  }, [latest, historical])

  // `query` seeds a destination view (`#Insights?group=client` from the routing
  // map's client cards); every other navigation writes the bare page hash.
  const navigate = (next: Page, query?: string) => {
    setPage(next)
    window.location.hash = query ? `${next}?${query}` : next
    setMobileNav(false)
    window.scrollTo({ top: 0, behavior: settings.reducedMotion ? 'auto' : 'smooth' })
  }

  useEffect(() => {
    const onHashChange = () => setPage(resolveHashPage())
    window.addEventListener('hashchange', onHashChange)
    return () => window.removeEventListener('hashchange', onHashChange)
  }, [])

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault()
        setSearchOpen(true)
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [])

  return (
    <div className="app-shell">
      <Sidebar
        page={page}
        mobileOpen={mobileNav}
        onCloseMobile={() => setMobileNav(false)}
        onNavigate={navigate}
        onOpenHelp={() => setHelpOpen(true)}
      />

      <main className="main-content">
        <Topbar
          page={page}
          themeSwitchPending={!!themeSwitch}
          onOpenMobile={() => setMobileNav(true)}
          onOpenSearch={() => setSearchOpen(true)}
          onOpenWorkspace={() => setWorkspaceOpen(true)}
          onOpenSystem={() => navigate('System')}
        />

        <div className="page-content">
          {page === 'Overview' && (
            <OverviewView
              providers={providers}
              navigate={navigate}
              onAdd={() => addProvider.open()}
              onNotify={notify}
            />
          )}
          {page === 'Providers' && <ProvidersView />}
          {page === 'Plaza' && <PlazaView />}
          {page === 'Routing' && <RoutingView />}
          {page === 'Plugins' && <PluginsView />}
          {page === 'Requests' && <RequestsView onSelect={setSelectedRequest} />}
          {page === 'Insights' && <InsightsView />}
          {page === 'Trends' && <TrendsView />}
          {page === 'Ranking' && <RankingView />}
          {page === 'Traffic' && <TrafficView />}
          {page === 'Keys' && <KeysView />}
          {page === 'Audit' && <AuditView />}
          {page === 'System' && <SystemView />}
          {page === 'Settings' && <SettingsView themeSwitch={themeSwitch} setThemeSwitch={setThemeSwitch} />}

          <footer className="page-footer">
            <span>
              <Logo compact />
              {t('footer')}
            </span>
            <span className="mono">Sepia {formatVersion(version)}</span>
          </footer>
        </div>
      </main>

      <ProviderDialog
        key={addProvider.editor?.id}
        open={canEdit && !!addProvider.editor}
        saving={!!addProvider.editor?.saving}
        onClose={addProvider.close}
        onSave={addProvider.save}
      />

      <CommandPalette
        open={searchOpen}
        onClose={() => setSearchOpen(false)}
        onNavigate={navigate}
      />

      <Modal
        open={!!selectedRequest}
        onClose={() => setSelectedRequest(null)}
        title={t('requestDetails')}
        description={t('requestDetailsSubtitle')}
        size="request-details-dialog"
      >
        {selectedRequest && <RequestDetails request={selectedRequest} />}
      </Modal>

      <HelpDialog open={helpOpen} onClose={() => setHelpOpen(false)} />
      <WorkspaceDialog
        open={workspaceOpen}
        onClose={() => setWorkspaceOpen(false)}
        onSettings={() => navigate('Settings')}
      />
    </div>
  )
}

export default App
