import { useEffect, useRef, useState } from 'react'
import {
  Bot,
  Check,
  Cloud,
  Copy,
  Database,
  Download,
  EyeOff,
  HardDrive,
  Monitor,
  Moon,
  Network,
  RotateCcw,
  Save,
  Settings2,
  ShieldCheck,
  SlidersHorizontal,
  Sun,
  Trash2,
} from 'lucide-react'
import { downloadFile, useLocale, useWorkspace, useTranslation, type Settings } from '../workspace'
import { api } from '../api'
import { gatewayPreviewUrl, gatewayUrl } from '../gateway'
import { changedServerSettings, mergeSettingsDraft, parseProviderMonitorStatusCodes, serverSettingKeys } from '../settings'
import { formatRequestDateTime } from '../analytics'
import { formatVersion } from '../self-update'
import { DialogActions, Field, InfoTip, Modal, Toggle, SectionHeading } from '../components/UI'
import { Dropdown } from './Dropdown'
import ModelNormalizeEditor from './ModelNormalizeEditor'
import { validateNormalizeRules } from '../model-normalize'
import type { TranslationKey } from '../i18n'
import { defaultNavPrefs, lockedPages, movePageInGroup, navGroups, navPages, orderedGroupPages, readNavPrefs, setNavLayout, setPageHidden, setSidebarWidth, sidebarWidths, toggleGroupFolded, writeNavPrefs, type NavLayout, type NavPrefs } from '../nav'
import { ArrowDown, ArrowUp, ChevronDown, PanelLeft } from 'lucide-react'
import { PasskeySection, TotpSection, UserManagementSection } from './UserSecurity'
import { AiPoolSection } from './AiPoolSection'
import { ProxyPoolSection, TunnelStatusCard } from './ProxyPoolSection'
import { DatabaseSection } from './DatabaseSection'
import { BackupSection } from './BackupSection'
import { PrivacySection } from './PrivacySection'
import { themeSkins, type ThemeModeChoice, type ThemeSkin } from '../theme'

/** Preview swatch of one theme under the selected colour mode. */
function themePreview(skin: ThemeSkin, mode: ThemeModeChoice): string {
  if (mode === 'system') {
    return skin === 'octopus' ? 'octopus-system-preview' : 'system-preview'
  }
  return `${skin === 'octopus' ? 'octopus-' : ''}${mode}-preview`
}

type SettingsTab =
  | 'General'
  | 'Gateway'
  | 'Routing'
  | 'AI'
  | 'Proxy'
  | 'Appearance'
  | 'Security'
  | 'Navigation'
  | 'Privacy'
  | 'Database'

const tabs = [
  { name: 'General', icon: Settings2, key: 'general', description: 'generalDescription' },
  { name: 'Gateway', icon: Network, key: 'gateway', description: 'gatewayDescription' },
  {
    name: 'Routing',
    icon: SlidersHorizontal,
    key: 'routing',
    description: 'routingDefaultsDescription',
  },
  { name: 'AI', icon: Bot, key: 'ai', description: 'aiDescription' },
  { name: 'Proxy', icon: Network, key: 'proxy', description: 'proxyDescription' },
  { name: 'Appearance', icon: Sun, key: 'appearance', description: 'appearanceDescription' },
  { name: 'Security', icon: ShieldCheck, key: 'security', description: 'securityDescription' },
  { name: 'Privacy', icon: EyeOff, key: 'privacy', description: 'privacyTabDescription' },
  { name: 'Navigation', icon: PanelLeft, key: 'navCustomize', description: 'navCustomizeDescription' },
  // The ninth destination is the approved admin-only database exception.
  { name: 'Database', icon: Database, key: 'database', description: 'databaseDescription' },
] as const


function SettingRow({
  title,
  description,
  descriptionTip = false,
  children,
}: {
  title: string
  description: string
  descriptionTip?: boolean
  children: React.ReactNode
}) {
  return (
    <div className="setting-row">
      <div>
        <h4>{title}{descriptionTip && <InfoTip text={description} />}</h4>
        {!descriptionTip && <p>{description}</p>}
      </div>
      <div className="setting-control">{children}</div>
    </div>
  )
}

function SettingsField({
  label,
  value,
  onChange,
  type = 'text',
  hint,
  required = true,
  disabled = false,
}: {
  label: string
  value: string
  onChange: (value: string) => void
  type?: string
  hint?: string
  required?: boolean
  disabled?: boolean
}) {
  return (
    <label className="settings-field">
      <span>{label}{hint && <InfoTip text={hint} />}</span>
      <input
        className="field"
        type={type}
        value={value}
        required={required}
        onChange={(e) => onChange(e.target.value)}
        disabled={disabled}
      />
    </label>
  )
}

function SelectField({
  label,
  value,
  options,
  onChange,
  optionLabels = {},
}: {
  label: string
  value: string
  options: string[]
  onChange: (value: string) => void
  optionLabels?: Record<string, string>
}) {
  return (
    <Dropdown
      label={label}
      value={value}
      options={options.map((option) => ({ value: option, label: optionLabels[option] || option }))}
      onChange={onChange}
    />
  )
}

export default function SettingsView() {
  const {
    settings,
    setSettings,
    notify,
    requests,
    providers,
    routes,
    plugins,
    run,
    version,
    session,
  } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const [tab, setTab] = useState<SettingsTab>('General')
  const isAdmin = session?.role === 'admin' && session.can_edit
  const [localDraft, setDraft] = useState(settings)
  const baseline = useRef(settings)
  const draft = baseline.current === settings ? localDraft : mergeSettingsDraft(localDraft, baseline.current, settings)
  const endpointPreview = gatewayPreviewUrl(draft)
  const [endpointCopied, setEndpointCopied] = useState(false)
  const [aiPoolBusy, setAiPoolBusy] = useState(false)
  const [mcpBusy, setMcpBusy] = useState(false)
  const [proxyBusy, setProxyBusy] = useState(false)
  const [deleteAllRoutesOpen, setDeleteAllRoutesOpen] = useState(false)
  const [clearHistoryOpen, setClearHistoryOpen] = useState(false)
  const [navPrefs, setNavPrefs] = useState<NavPrefs>(() => readNavPrefs())
  const persistNav = (next: NavPrefs) => {
    setNavPrefs(next)
    writeNavPrefs(next)
    window.dispatchEvent(new Event('sepia-nav-prefs'))
  }
  useEffect(() => {
    const sync = () => setNavPrefs(readNavPrefs())
    window.addEventListener('sepia-nav-prefs', sync)
    return () => window.removeEventListener('sepia-nav-prefs', sync)
  }, [])

  const dirty = JSON.stringify(draft) !== JSON.stringify(settings)
  const update = <K extends keyof Settings>(key: K, value: Settings[K]) =>
    setDraft({ ...draft, [key]: value })

  useEffect(() => {
    const previous = baseline.current
    setDraft((current) => mergeSettingsDraft(current, previous, settings))
    baseline.current = settings
  }, [settings])

  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    const nextSettings =
      draft.deployment === 'local'
        ? { ...draft, protocol: 'http' as const }
        : draft.deployment === 'cloud' && draft.protocol === 'https'
          ? { ...draft, port: draft.port.trim() || '5000' }
          : draft

    if (!nextSettings.host.trim()) {
      notify(t('gatewayValidation'))
      return
    }
    const requiresPort = nextSettings.deployment === 'local' || nextSettings.protocol === 'http'
    const port = Number(nextSettings.port)
    if (requiresPort && (!Number.isInteger(port) || port < 1 || port > 65535)) {
      notify(t('gatewayValidation'))
      return
    }
    try {
      gatewayUrl(nextSettings)
    } catch {
      notify(t('gatewayValidation'))
      return
    }
    const numericRanges: [keyof Settings, number][] = [
      ['connectTimeout', 60],
      ['firstByteTimeout', 600],
      ['streamIdleTimeout', 600],
      ['retryAfterCap', 60],
    ]
    // Attempts allow 0 (unlimited retries); the other budgets start at 1.
    const retries = Number(nextSettings.retries)
    if (
      !Number.isInteger(retries) || retries < 0 || retries > 64 ||
      numericRanges.some(([key, max]) => {
        const value = Number(nextSettings[key])
        return !Number.isInteger(value) || value < 1 || value > max
      })
    ) {
      notify(t('timeoutValidation'))
      return
    }
    const retentionDays = Number(nextSettings.bodyRetentionDays)
    if (!Number.isInteger(retentionDays) || retentionDays < 0 || retentionDays > 3650) {
      notify(t('bodyRetentionValidation'))
      return
    }
    const monitorInterval = Number(nextSettings.providerMonitorInterval)
    const monitorTimeout = Number(nextSettings.providerMonitorTimeout)
    const monitorFailureThreshold = Number(nextSettings.providerMonitorFailureThreshold)
    const monitorRecoveryThreshold = Number(nextSettings.providerMonitorRecoveryThreshold)
    if (
      !Number.isInteger(monitorInterval) || monitorInterval < 5 || monitorInterval > 86400 ||
      !Number.isInteger(monitorTimeout) || monitorTimeout < 1 || monitorTimeout > 120 ||
      !Number.isInteger(monitorFailureThreshold) || monitorFailureThreshold < 1 || monitorFailureThreshold > 10 ||
      !Number.isInteger(monitorRecoveryThreshold) || monitorRecoveryThreshold < 1 || monitorRecoveryThreshold > 10 ||
      parseProviderMonitorStatusCodes(nextSettings.providerMonitorExemptStatusCodes) === null
    ) {
      notify(t('providerMonitorSettingsValidation'))
      return
    }
    const ruleError = validateNormalizeRules({
      routerPrefixes: nextSettings.normalizePrefixes,
      functionalSuffixes: nextSettings.normalizeSuffixes,
      explicitMappings: nextSettings.normalizeMappings,
    })
    if (ruleError) {
      notify(t(ruleError.key as TranslationKey, ruleError.params))
      return
    }

    const normalized = { ...nextSettings, workspace: nextSettings.workspace.trim(), host: nextSettings.host.trim(), port: nextSettings.port.trim() }
    const serverPatch = changedServerSettings(normalized, settings)
    const persisted: Settings = isAdmin
      ? normalized
      : serverSettingKeys.reduce<Settings>(
          (merged, key) => ({ ...merged, [key]: settings[key] }),
          normalized,
        )

    try {
      if (isAdmin && Object.keys(serverPatch).length) {
        await run(() =>
          api('/api/v1/settings', {
            method: 'POST',
            body: JSON.stringify(serverPatch),
          }), ['settings'],
        )
      }
      setSettings(persisted)
      setDraft(persisted)
      notify(t('settingsSaved'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    }
  }

  // The pool switch persists immediately (like the per-service toggles below),
  // so the gateway state can never silently diverge from the shown switch.
  const toggleAiPool = async () => {
    const next = !draft.aiPoolEnabled
    setAiPoolBusy(true)
    try {
      await run(() =>
        api('/api/v1/settings', {
          method: 'POST',
          body: JSON.stringify({ ai_pool_enabled: next }),
        }), ['settings'],
      )
      setDraft((current) => ({ ...current, aiPoolEnabled: next }))
      notify(t('settingsSaved'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setAiPoolBusy(false)
    }
  }

  // The MCP switch persists immediately for the same reason as the AI pool
  // switch: the shown state must never diverge from the gateway's.
  const toggleMcpServer = async () => {
    const next = !draft.mcpServerEnabled
    setMcpBusy(true)
    try {
      await run(() =>
        api('/api/v1/settings', {
          method: 'POST',
          body: JSON.stringify({ mcp_server_enabled: next }),
        }), ['settings'],
      )
      setDraft((current) => ({ ...current, mcpServerEnabled: next }))
      notify(t('settingsSaved'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setMcpBusy(false)
    }
  }

  // The proxy switch persists immediately for the same reason as the AI pool
  // switch: the shown state must never diverge from the gateway's.
  const toggleProxyPool = async () => {
    const next = !draft.proxyPoolEnabled
    setProxyBusy(true)
    try {
      await run(() =>
        api('/api/v1/settings', {
          method: 'POST',
          body: JSON.stringify({ proxy_pool_enabled: next }),
        }), ['settings'],
      )
      setDraft((current) => ({ ...current, proxyPoolEnabled: next }))
      notify(t('settingsSaved'))
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setProxyBusy(false)
    }
  }

  const copyEndpoint = async () => {
    if (!endpointPreview) return
    try {
      await navigator.clipboard.writeText(endpointPreview)
      setEndpointCopied(true)
      setTimeout(() => setEndpointCopied(false), 1500)
      notify(t('endpointCopied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const [mcpEndpointCopied, setMcpEndpointCopied] = useState(false)
  const copyMcpEndpoint = async () => {
    try {
      // The console is served by the gateway itself, so its own origin is the
      // endpoint an MCP client must reach — not the stored inference address,
      // which may point at a different port or a reverse-proxied host.
      await navigator.clipboard.writeText(`${window.location.origin}/mcp`)
      setMcpEndpointCopied(true)
      setTimeout(() => setMcpEndpointCopied(false), 1500)
      notify(t('endpointCopied'))
    } catch {
      notify(t('clipboardUnavailable'))
    }
  }

  const changeDeployment = (deployment: Settings['deployment']) =>
    setDraft({ ...draft, deployment, protocol: deployment === 'local' ? 'http' : 'https' })

  const exportWorkspace = () => {
    downloadFile(
      'sepia-workspace.json',
      JSON.stringify(
        { settings, providers, routes, plugins, requests, exportedAt: new Date().toISOString() },
        null,
        2,
      ),
    )
    notify(t('workspaceExported'))
  }

  // Request-log export lives here (the Requests page is a pure log view): the
  // gateway returns the latest 200 records, exported in full — the settings
  // page has no request filters.
  const exportRequests = (format: 'json' | 'csv') => {
    const exported = requests.map((row) => ({
      ...row,
      time: formatRequestDateTime(row.createdAt, locale),
      tokens: Number(row.tokens.split(',').join('')).toLocaleString(locale),
    }))
    if (format === 'json') {
      downloadFile('sepia-requests.json', JSON.stringify({
        scope: t('requestExportScope'),
        exported_at: new Date().toISOString(),
        count: requests.length,
        requests: exported,
      }, null, 2))
    } else {
      const header =
        'id,time,model,route,provider,tokens,input_tokens,output_tokens,cached_tokens,cache_write_tokens,reasoning_tokens,reasoning_effort,latency_ms,first_byte_ms,client_ip,user_agent,status,key,cost\n'
      // Quote-doubling alone does not stop Excel/LibreOffice evaluating a
      // cell that starts with =, +, -, @ or a tab as a formula; client-sent
      // fields (user_agent, model) are attacker-controlled, so neutralize the
      // prefix with an apostrophe before quoting.
      const escape = (value: string | number) => {
        const text = String(value)
        const safe = /^[=+\-@\t]/.test(text) ? `'${text}` : text
        return `"${safe.replace(/"/g, '""')}"`
      }
      downloadFile(
        'sepia-requests.csv',
        `# ${t('requestExportScope')}\n` + header +
          exported
            .map((row) =>
              [
                row.id,
                row.time,
                row.model,
                row.route,
                row.provider,
                row.tokens,
                row.inputTokens,
                row.outputTokens,
                row.cachedTokens,
                row.cacheWriteTokens,
                row.reasoningTokens,
                row.reasoningEffort ?? '',
                row.latencyMs,
                row.firstByteMs ?? '',
                row.clientIp ?? '',
                row.userAgent ?? '',
                row.status,
                row.key,
                row.cost,
              ]
                .map(escape)
                .join(','),
            )
            .join('\n'),
        'text/csv',
      )
    }
    notify(`${requests.length} ${t('requestRecordsExported')} · ${format.toUpperCase()}`)
  }

  const activeTabMeta = tabs.find((item) => item.name === tab)!

  return (
    <div className="settings-view">
      <SectionHeading
        eyebrow={t('settings')}
        title={t('settings')}
        description={t('settingsSubtitle')}
        action={
          dirty ? (
            <button
              className="button primary"
              type="submit"
              form="settings-form"
            >
              <Save size={15} />
              {t('saveChanges')}
            </button>
          ) : (
            <span className="settings-saved">
              <Check size={15} />
              {t('allSaved')}
            </span>
          )
        }
      />

      <div className="settings-layout">
        <nav className="settings-nav glass-panel" aria-label={t('settings')}>
          {tabs.filter((item) => item.name !== 'Database' || isAdmin).map(({ name, icon: Icon, key }) => (
            <button
              type="button"
              key={name}
              className={tab === name ? 'active' : ''}
              aria-pressed={tab === name}
              onClick={(event) => {
                const item = event.currentTarget
                const nav = item.parentElement
                if (nav && nav.scrollWidth > nav.clientWidth) {
                  nav.scrollLeft = item.offsetLeft - (nav.clientWidth - item.offsetWidth) / 2
                }
                setTab(name)
              }}
            >
              <Icon size={16} />
              <span>{t(key)}</span>
            </button>
          ))}
          <div className="settings-local-note">
            <ShieldCheck size={17} />
            <strong>{t('browserStorage')}</strong>
            <p>{t('browserStorageDescription')}</p>
          </div>
        </nav>

        <form id="settings-form" className="settings-content" onSubmit={save}>
          <div className="settings-section-heading">
            <h2>{t(activeTabMeta.key)}</h2>
            <p>{t(activeTabMeta.description)}</p>
          </div>

          {tab === 'General' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('workspaceSection')}</h3>
                <div className="settings-fields">
                  <SettingsField
                    label={t('workspaceName')}
                    value={draft.workspace}
                    onChange={(v) => update('workspace', v)}
                    disabled={!isAdmin}
                  />
                  <SelectField
                    label={t('language')}
                    value={draft.language}
                    options={['English', '简体中文', '日本語']}
                    onChange={(v) => {
                      update('language', v)
                      setSettings({ ...settings, language: v })
                    }}
                  />
                </div>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('preferences')}</h3>
                <SettingRow
                  title={t('reduceMotion')}
                  description={t('reduceMotionDescription')}
                >
                  <Toggle
                    label={t('reduceMotion')}
                    checked={draft.reducedMotion}
                    onChange={() => update('reducedMotion', !draft.reducedMotion)}
                  />
                </SettingRow>
                <SettingRow
                  title={t('compactTables')}
                  description={t('compactTablesDescription')}
                >
                  <Toggle
                    label={t('compactTables')}
                    checked={draft.compact}
                    onChange={() => update('compact', !draft.compact)}
                  />
                </SettingRow>
                <div className="settings-version">
                  <span>{t('frontendVersion')}</span>
                  <span className="mono">
                    {formatVersion(version)} · {t('browserWorkspace')}
                  </span>
                </div>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('loggingSection')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin}>
                  <SettingRow
                    title={t('logBodies')}
                    description={t('logBodiesDescription')}
                  >
                    <Toggle
                      checked={draft.logBodies}
                      onChange={() => update('logBodies', !draft.logBodies)}
                      label={t('logBodies')}
                    />
                  </SettingRow>
                  <SettingRow
                    title={t('bodyRetentionDays')}
                    description={t('bodyRetentionDaysDescription')}
                  >
                    <input
                      className="field"
                      type="number"
                      min={0}
                      max={3650}
                      value={draft.bodyRetentionDays}
                      onChange={(e) => update('bodyRetentionDays', e.target.value)}
                      aria-label={t('bodyRetentionDays')}
                    />
                  </SettingRow>
                </fieldset>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
                <p className="setting-note">{t('logBodiesRetentionNote')}</p>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('yourData')}</h3>
                <SettingRow
                  title={t('exportWorkspace')}
                  description={t('exportWorkspaceDescription')}
                >
                  <button
                    type="button"
                    className="button secondary"
                    onClick={exportWorkspace}
                  >
                    <Download size={14} />
                    {t('export')}
                  </button>
                </SettingRow>
                <SettingRow
                  title={t('exportRequests')}
                  description={t('exportRequestsDescription')}
                >
                  <div className="settings-export-buttons">
                    <button
                      type="button"
                      className="button secondary"
                      disabled={requests.length === 0}
                      onClick={() => exportRequests('csv')}
                    >
                      <Download size={14} />
                      CSV
                    </button>
                    <button
                      type="button"
                      className="button secondary"
                      disabled={requests.length === 0}
                      onClick={() => exportRequests('json')}
                    >
                      <Download size={14} />
                      JSON
                    </button>
                  </div>
                </SettingRow>
              </section>

              {isAdmin && (
                <section className="settings-card glass-panel">
                  <div className="settings-card-title">
                    <div>
                      <h3>{t('clearHistory')}</h3>
                      <p>{t('clearHistoryCardDescription')}</p>
                    </div>
                    <button
                      type="button"
                      className="button danger-solid"
                      disabled={requests.length === 0}
                      onClick={() => setClearHistoryOpen(true)}
                    >
                      <Trash2 size={14} />
                      {t('clearHistory')}
                    </button>
                  </div>
                  {requests.length === 0 && (
                    <div className="empty-state">{t('noRequestsToClear')}</div>
                  )}
                </section>
              )}
            </>
          )}

          {tab === 'Gateway' && (
            <section className="settings-card glass-panel gateway-network">
              <div className="settings-card-title gateway-network-title">
                <div>
                  <h3>{t('network')}</h3>
                  <p>{t('gatewayDescription')}</p>
                </div>
                <Network size={18} />
              </div>
              <fieldset className="settings-readonly-group" disabled={!isAdmin}>
              <div
                className="gateway-deployment-options"
                role="group"
                aria-label={t('deployment')}
              >
                <button
                  type="button"
                  className={draft.deployment === 'local' ? 'selected' : ''}
                  aria-pressed={draft.deployment === 'local'}
                  onClick={() => changeDeployment('local')}
                >
                  <span className="gateway-deployment-icon">
                    <HardDrive size={19} />
                  </span>
                  <span>
                    <strong>{t('local')}</strong>
                    <small>
                      {t('localDeploymentHint')}
                    </small>
                  </span>
                  {draft.deployment === 'local' && <Check size={15} />}
                </button>
                <button
                  type="button"
                  className={draft.deployment === 'cloud' ? 'selected' : ''}
                  aria-pressed={draft.deployment === 'cloud'}
                  onClick={() => changeDeployment('cloud')}
                >
                  <span className="gateway-deployment-icon">
                    <Cloud size={19} />
                  </span>
                  <span>
                    <strong>{t('cloud')}</strong>
                    <small>
                      {t('cloudDeploymentHint')}
                    </small>
                  </span>
                  {draft.deployment === 'cloud' && <Check size={15} />}
                </button>
              </div>

              <div className="gateway-endpoint">
                <div>
                  <span>{t('gatewayEndpoint')}</span>
                  <code className="mono">{endpointPreview ?? t('gatewayValidation')}</code>
                  <small>
                    {t('gatewayEndpointHint')}
                  </small>
                </div>
                <button type="button" className="button secondary" onClick={copyEndpoint} disabled={!endpointPreview}>
                  {endpointCopied ? <Check size={14} /> : <Copy size={14} />}
                  {endpointCopied ? t('copied') : t('copyClipboard')}
                </button>
              </div>

              <div className="settings-fields gateway-fields">
                <label className="settings-field">
                  <span>{t('channelProtocol')}</span>
                  {draft.deployment === 'local' ? (
                    <div className="gateway-protocol-static">
                      <ShieldCheck size={14} />
                      HTTP
                      <small>
                        {t('localProtocolHint')}
                      </small>
                    </div>
                  ) : (
                    <div
                      className="gateway-protocol-options"
                      role="group"
                      aria-label={t('channelProtocol')}
                    >
                      <button
                        type="button"
                        className={draft.protocol === 'http' ? 'active' : ''}
                        aria-pressed={draft.protocol === 'http'}
                        onClick={() => update('protocol', 'http')}
                      >
                        HTTP
                      </button>
                      <button
                        type="button"
                        className={draft.protocol === 'https' ? 'active' : ''}
                        aria-pressed={draft.protocol === 'https'}
                        onClick={() => update('protocol', 'https')}
                      >
                        HTTPS
                      </button>
                    </div>
                  )}
                </label>

                <div
                  className={`gateway-address-fields ${
                    draft.deployment === 'cloud' && draft.protocol === 'https'
                      ? 'https-display'
                      : ''
                  }`}
                >
                  <SettingsField
                    label={t('host')}
                    value={draft.host}
                    onChange={(v) => update('host', v)}
                    hint={draft.deployment === 'cloud' ? t('cloudHostHint') : undefined}
                  />
                  <SettingsField
                    label={t('port')}
                    type="number"
                    value={draft.port}
                    onChange={(v) => update('port', v)}
                    required={!(draft.deployment === 'cloud' && draft.protocol === 'https')}
                    hint={
                      draft.deployment === 'cloud' && draft.protocol === 'https'
                        ? t('httpsPortHint')
                        : undefined
                    }
                  />
                </div>
              </div>
              </fieldset>
              {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
            </section>
          )}

          {tab === 'Routing' && (
            <>
              <fieldset className="settings-readonly-group" disabled={!isAdmin}>
                <section className="settings-card glass-panel">
                  <h3>{t('reliability')}</h3>
                  <div className="settings-fields">
                    <SelectField
                      label={t('maximumAttempts')}
                      value={draft.retries}
                      options={['0', ...Array.from({ length: 64 }, (_, index) => String(index + 1))]}
                      optionLabels={{ '0': t('unlimitedAttempts') }}
                      onChange={(v) => update('retries', v)}
                    />
                    <SettingsField
                      label={t('connectTimeout')}
                      type="number"
                      value={draft.connectTimeout}
                      onChange={(v) => update('connectTimeout', v)}
                      hint={t('connectTimeoutHint')}
                    />
                    <SettingsField
                      label={t('firstByteTimeout')}
                      type="number"
                      value={draft.firstByteTimeout}
                      onChange={(v) => update('firstByteTimeout', v)}
                      hint={t('firstByteTimeoutHint')}
                    />
                    <SettingsField
                      label={t('streamIdleTimeout')}
                      type="number"
                      value={draft.streamIdleTimeout}
                      onChange={(v) => update('streamIdleTimeout', v)}
                      hint={t('streamIdleTimeoutHint')}
                    />
                    <SettingsField
                      label={t('retryAfterCap')}
                      type="number"
                      value={draft.retryAfterCap}
                      onChange={(v) => update('retryAfterCap', v)}
                      hint={t('retryAfterCapHint')}
                    />
                  </div>
                </section>
                <section className="settings-card glass-panel">
                  <h3>{t('providerHealthSettings')}</h3>
                  <div className="settings-fields">
                    <SettingsField
                      label={t('providerHealthInterval')}
                      type="number"
                      value={draft.providerMonitorInterval}
                      onChange={(value) => update('providerMonitorInterval', value)}
                      hint={t('providerHealthIntervalHint')}
                    />
                    <SettingsField
                      label={t('providerHealthTimeout')}
                      type="number"
                      value={draft.providerMonitorTimeout}
                      onChange={(value) => update('providerMonitorTimeout', value)}
                      hint={t('providerHealthTimeoutHint')}
                    />
                    <SettingsField
                      label={t('providerHealthFailureThreshold')}
                      type="number"
                      value={draft.providerMonitorFailureThreshold}
                      onChange={(value) => update('providerMonitorFailureThreshold', value)}
                      hint={t('providerHealthFailureThresholdHint')}
                    />
                    <SettingsField
                      label={t('providerHealthRecoveryThreshold')}
                      type="number"
                      value={draft.providerMonitorRecoveryThreshold}
                      onChange={(value) => update('providerMonitorRecoveryThreshold', value)}
                      hint={t('providerHealthRecoveryThresholdHint')}
                    />
                    <SettingsField
                      label={t('providerHealthExemptStatusCodes')}
                      value={draft.providerMonitorExemptStatusCodes}
                      onChange={(value) => update('providerMonitorExemptStatusCodes', value)}
                      hint={t('providerHealthExemptStatusCodesHint')}
                      required={false}
                    />
                  </div>
                </section>
                <ModelNormalizeEditor
                  prefixes={draft.normalizePrefixes}
                  suffixes={draft.normalizeSuffixes}
                  mappings={draft.normalizeMappings}
                  onChange={({ prefixes, suffixes, mappings }) =>
                    setDraft({
                      ...draft,
                      normalizePrefixes: prefixes,
                      normalizeSuffixes: suffixes,
                      normalizeMappings: mappings,
                    })
                  }
                />
              </fieldset>
              {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
            </>
          )}

          {tab === 'AI' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('aiPoolTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || aiPoolBusy}>
                  <SettingRow
                    title={t('aiPoolEnable')}
                    description={t('aiPoolEnableDescription')}
                  >
                    <Toggle
                      checked={draft.aiPoolEnabled}
                      onChange={() => void toggleAiPool()}
                      label={t('aiPoolEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <p className="setting-note">{t('aiPoolDispatchNote')}</p>
              </section>
              {isAdmin && <AiPoolSection />}
              {!isAdmin && <p className="setting-note">{t('aiPoolAdminOnly')}</p>}
            </>
          )}

          {tab === 'Proxy' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('proxyPoolTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || proxyBusy}>
                  <SettingRow
                    title={t('proxyPoolEnable')}
                    description={t('proxyPoolEnableDescription')}
                  >
                    <Toggle
                      checked={draft.proxyPoolEnabled}
                      onChange={() => void toggleProxyPool()}
                      label={t('proxyPoolEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <p className="setting-note">{t('proxyPoolScopeNote')}</p>
              </section>
              <section className="settings-card glass-panel">
                <h3>{t('tunnelTitle')}</h3>
                <p className="setting-note">{t('tunnelDescription')}</p>
                <TunnelStatusCard />
                <fieldset className="settings-readonly-group" disabled={!isAdmin}>
                  <Field
                    label={t('singBoxPath')}
                    value={draft.singBoxPath}
                    onChange={(value) => update('singBoxPath', value)}
                    placeholder={t('singBoxPathPlaceholder')}
                    hint={t('singBoxPathHint')}
                  />
                </fieldset>
              </section>
              {isAdmin && <ProxyPoolSection />}
              {!isAdmin && <p className="setting-note">{t('proxyPoolAdminOnly')}</p>}
            </>
          )}

          {tab === 'Appearance' && (
            <>
              <section className="settings-card glass-panel">
                <h3>{t('theme')}</h3>
                <div className="theme-options">
                  {themeSkins.map((skin) => (
                    <button
                      type="button"
                      key={skin}
                      className={`theme-option ${draft.themeSkin === skin ? 'selected' : ''}`}
                      onClick={() => {
                        // The log style follows the chosen theme until the
                        // user picks a style of their own below. Both change
                        // in one state update: `update` closes over the same
                        // draft, so two calls would drop the first change.
                        setDraft({ ...draft, themeSkin: skin, logStyle: skin })
                      }}
                    >
                      <div className={`theme-preview ${themePreview(skin, draft.themeMode)}`}>
                        <i />
                        <span />
                        <span />
                      </div>
                      <span>
                        {t(skin === 'sepia' ? 'sepiaTheme' : 'octopusTheme')}
                        {draft.themeSkin === skin && <Check size={14} />}
                      </span>
                    </button>
                  ))}
                </div>
                <SettingRow title={t('themeMode')} description={t('themeModeDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('themeMode')}>
                    {(
                      [
                        ['dark', Moon, 'darkTheme'],
                        ['light', Sun, 'lightTheme'],
                        ['system', Monitor, 'followBrowser'],
                      ] as const satisfies readonly (readonly [ThemeModeChoice, typeof Moon, TranslationKey])[]
                    ).map(([mode, Icon, labelKey]) => (
                      <button
                        key={mode}
                        type="button"
                        className={draft.themeMode === mode ? 'active' : ''}
                        aria-pressed={draft.themeMode === mode}
                        onClick={() => update('themeMode', mode)}
                      >
                        <Icon size={14} aria-hidden="true" />
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <SettingRow title={t('logStyle')} description={t('logStyleDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('logStyle')}>
                    {(
                      [
                        ['sepia', 'logStyleSepia'],
                        ['octopus', 'logStyleOctopus'],
                      ] as const satisfies readonly (readonly ['sepia' | 'octopus', TranslationKey])[]
                    ).map(([style, labelKey]) => (
                      <button
                        key={style}
                        type="button"
                        className={draft.logStyle === style ? 'active' : ''}
                        aria-pressed={draft.logStyle === style}
                        onClick={() => update('logStyle', style)}
                      >
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <p className="setting-note octopus-skin-note">{t('octopusSkinNote')}</p>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('navLayout')}</h3>
                <SettingRow title={t('navLayout')} description={t('navLayoutDescription')} descriptionTip>
                  <div className="segmented" role="group" aria-label={t('navLayout')}>
                    {(
                      [
                        ['sepia', 'navLayoutSepia'],
                        ['octopus', 'navLayoutOctopus'],
                      ] as const satisfies readonly (readonly [NavLayout, TranslationKey])[]
                    ).map(([layout, labelKey]) => (
                      <button
                        key={layout}
                        type="button"
                        className={navPrefs.layout === layout ? 'active' : ''}
                        aria-pressed={navPrefs.layout === layout}
                        onClick={() => persistNav(setNavLayout(navPrefs, layout))}
                      >
                        {t(labelKey)}
                      </button>
                    ))}
                  </div>
                </SettingRow>
                <SettingRow title={t('navWidth')} description={t('navWidthDescription')} descriptionTip>
                  <SelectField
                    label={t('navWidth')}
                    value={String(navPrefs.width)}
                    options={sidebarWidths.map((width) => String(width))}
                    onChange={(value) => persistNav(setSidebarWidth(navPrefs, Number(value)))}
                  />
                </SettingRow>
              </section>

              <section className="settings-card glass-panel">
                <h3>{t('accentColor')}</h3>
                <div className="accent-options">
                  {[
                    ['Sage', '#c4eaaa'],
                    ['Sky', '#a5cfe5'],
                    ['Lavender', '#c3b3e5'],
                    ['Sand', '#dfc49f'],
                  ].map(([name, color]) => (
                    <button
                      type="button"
                      key={name}
                      className={draft.accent === name ? 'selected' : ''}
                      onClick={() => update('accent', name)}
                    >
                      <i style={{ background: color }} />
                      {name === 'Sage'
                        ? t('sage')
                        : name === 'Sky'
                          ? t('sky')
                          : name === 'Lavender'
                            ? t('lavender')
                            : t('sand')}
                      {draft.accent === name && <Check size={13} />}
                    </button>
                  ))}
                </div>
              </section>
            </>
          )}

          {tab === 'Navigation' && (
            <section className="settings-card glass-panel">
              <h3>{t('navCustomize')}</h3>
              {navGroups.map((group) => {
                const folded = navPrefs.folded.includes(group.id)
                const pages = orderedGroupPages(navPrefs, group.id)
                return (
                  <div className="nav-editor-group" key={group.id}>
                    <div className="nav-editor-head">
                      <strong>{t(group.labelKey)}</strong>
                      <button
                        className="icon-button"
                        type="button"
                        disabled={navPrefs.layout === 'octopus'}
                        aria-expanded={!folded}
                        aria-label={folded ? t('navShow') : t('navFolded')}
                        onClick={() => persistNav(toggleGroupFolded(navPrefs, group.id))}
                      >
                        <ChevronDown size={14} />
                      </button>
                    </div>
                    {pages.map((page, index) => {
                      const hidden = navPrefs.hidden.includes(page)
                      const locked = lockedPages.includes(page)
                      return (
                        <div className="nav-editor-row" key={page}>
                          <span>{t(navPages[page].labelKey)}</span>
                          <div className="row-actions">
                            <button
                              className="icon-button"
                              type="button"
                              disabled={index === 0}
                              aria-label={t('navMoveUp')}
                              onClick={() => persistNav(movePageInGroup(navPrefs, page, -1))}
                            >
                              <ArrowUp size={14} />
                            </button>
                            <button
                              className="icon-button"
                              type="button"
                              disabled={index === pages.length - 1}
                              aria-label={t('navMoveDown')}
                              onClick={() => persistNav(movePageInGroup(navPrefs, page, 1))}
                            >
                              <ArrowDown size={14} />
                            </button>
                            {locked ? (
                              <span className="nav-editor-locked">{t('navShow')}</span>
                            ) : (
                              <Toggle
                                label={hidden ? t('navHidden') : t('navShow')}
                                checked={!hidden}
                                onChange={() => persistNav(setPageHidden(navPrefs, page, !hidden))}
                              />
                            )}
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )
              })}
              <button
                className="text-button"
                type="button"
                onClick={() => persistNav(defaultNavPrefs)}
              >
                {t('navReset')}
              </button>
            </section>
          )}

          {tab === 'Database' && (
            isAdmin
              ? (
                <>
                  <DatabaseSection />
                  <BackupSection />
                </>
              )
              : <p className="setting-note">{t('settingsAdminOnly')}</p>
          )}

          {tab === 'Privacy' && <PrivacySection isAdmin={isAdmin} />}

          {tab === 'Security' && (
            <>
              {isAdmin && <TotpSection />}
              {isAdmin && <UserManagementSection />}
              <PasskeySection />
              <section className="settings-card glass-panel">
                <h3>{t('mcpServerTitle')}</h3>
                <fieldset className="settings-readonly-group" disabled={!isAdmin || mcpBusy}>
                  <SettingRow title={t('mcpServerEnable')} description={t('mcpServerEnableDescription')}>
                    <Toggle
                      checked={draft.mcpServerEnabled}
                      onChange={() => void toggleMcpServer()}
                      label={t('mcpServerEnable')}
                    />
                  </SettingRow>
                </fieldset>
                <div className="settings-fields">
                  <label className="settings-field">
                    <span>{t('mcpEndpoint')}</span>
                    <code className="mono">{`${window.location.origin}/mcp`}</code>
                    <small>{t('mcpEndpointHint')}</small>
                  </label>
                </div>
                <button type="button" className="button secondary" onClick={copyMcpEndpoint}>
                  {mcpEndpointCopied ? <Check size={14} /> : <Copy size={14} />}
                  {mcpEndpointCopied ? t('copied') : t('copyClipboard')}
                </button>
                <p className="setting-note">{t('mcpServerNote')}</p>
                {!isAdmin && <p className="setting-note">{t('settingsAdminOnly')}</p>}
              </section>
              <section className="settings-card glass-panel">
                <h3>{t('privacy')}</h3>
                <SettingRow
                  title={t('redaction')}
                  description={t('redactionDescription')}
                >
                  <span className="always-on">
                    <Check size={13} />
                    {t('alwaysOn')}
                  </span>
                </SettingRow>
                <SettingRow
                  title={t('credentialHandling')}
                  description={t('credentialHandlingDescription')}
                >
                  <span className="always-on">
                    <Check size={13} />
                    {t('protected')}
                  </span>
                </SettingRow>
              </section>

              {isAdmin && (
                <section className="settings-card glass-panel">
                  <div className="settings-card-title">
                    <div>
                      <h3>{t('removeAllRoutes')}</h3>
                      <p>{t('removeAllRoutesCardDescription')}</p>
                    </div>
                    <button
                      type="button"
                      className="button danger-solid"
                      disabled={routes.length === 0}
                      onClick={() => setDeleteAllRoutesOpen(true)}
                    >
                      <Trash2 size={14} />
                      {t('removeAllRoutes')}
                    </button>
                  </div>
                  {routes.length === 0 && (
                    <div className="empty-state">{t('noRoutesToDelete')}</div>
                  )}
                </section>
              )}
            </>
          )}

          <div className="settings-bottom">
            <span>{dirty ? t('unsavedChanges') : t('savedInBrowser')}</span>
            <button
              type="button"
              className="button text-button"
              disabled={!dirty}
              onClick={() => {
                setDraft(settings)
                notify(t('changesDiscarded'))
              }}
            >
              <RotateCcw size={13} />
              {t('discardChanges')}
            </button>
          </div>
        </form>
      </div>

      <Modal
        open={deleteAllRoutesOpen}
        onClose={() => setDeleteAllRoutesOpen(false)}
        title={t('removeAllRoutesTitle')}
        description={t('removeAllRoutesDescription', { count: routes.length })}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            setDeleteAllRoutesOpen(false)
            run(() => api('/api/v1/routes', { method: 'DELETE' }), ['routes'])
              .then(() => notify(t('allRoutesRemoved')))
              .catch((cause) => notify(cause instanceof Error ? cause.message : String(cause)))
          }}
        >
          <DialogActions
            onClose={() => setDeleteAllRoutesOpen(false)}
            label={t('removeAllRoutesConfirm', { count: routes.length })}
            danger
          />
        </form>
      </Modal>

      <Modal
        open={clearHistoryOpen}
        onClose={() => setClearHistoryOpen(false)}
        title={t('clearHistoryTitle')}
        description={t('clearHistoryDescription', { count: requests.length })}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault()
            setClearHistoryOpen(false)
            run(() => api('/api/v1/requests', { method: 'DELETE' }), ['requests', 'analytics'])
              .then(() => notify(t('historyCleared')))
              .catch((cause) => notify(cause instanceof Error ? cause.message : String(cause)))
          }}
        >
          <DialogActions
            onClose={() => setClearHistoryOpen(false)}
            label={t('clearHistoryConfirmAction')}
            danger
          />
        </form>
      </Modal>

    </div>
  )
}
