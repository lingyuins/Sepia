import { useCallback, useEffect, useMemo, useState } from 'react'
import {
  ArrowUpRight,
  AudioLines,
  Boxes,
  ChevronLeft,
  ChevronRight,
  Film,
  Image as ImageIcon,
  LayoutGrid,
  List,
  MessageSquareText,
  Music2,
  RefreshCw,
  Search,
  ShieldCheck,
  Sparkles,
  Wand2,
  X,
} from 'lucide-react'
import { useWorkspace, useLocale, useTranslation } from '../workspace'
import { api } from '../api'
import { CopyButton, ProviderMark } from '../components/Provider'
import { Modal, SectionHeading, StatusText, Toggle, useIsDarkSurface } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { PlazaReference } from '../components/PlazaReference'
import { PlazaPriceEditor, type PriceTarget } from '../components/PlazaPriceEditor'
import { ModelFingerprintDialog, type ModelFingerprintTarget } from '../components/ModelFingerprintDialog'
import {
  catalogTimestamp,
  channelPriceRange,
  priceFields,
  referenceVariant,
  familyRoutable,
  filterFamilies,
  formatContext,
  formatPrice,
  formatReferencePrice,
  groupFamilies,
  mapCatalog,
  modelKind,
  paginateFamilies,
  readChannelPriceTarget,
  routeForModel,
  type CatalogResponse,
  type PlazaChannel,
  type PlazaFamily,
  type PlazaFilters,
  type PlazaKind,
} from '../model-plaza'
import { compileNormalizeRules } from '../model-normalize'
import { strategyLabelKey } from '../route-strategy'
import { getModelBrand, ModelAvatar } from '../model-brand'
import { formatRequestDateTime } from '../analytics'

const kindIcons: Record<PlazaKind, typeof MessageSquareText> = {
  chat: MessageSquareText,
  image: ImageIcon,
  audio: AudioLines,
  video: Film,
  embedding: Boxes,
  rerank: List,
  moderation: ShieldCheck,
  music: Music2,
  other: Sparkles,
}

const kindKeys: Record<
  PlazaKind,
  | 'kindChat'
  | 'kindImage'
  | 'kindAudio'
  | 'kindVideo'
  | 'kindEmbedding'
  | 'kindRerank'
  | 'kindModeration'
  | 'kindMusic'
  | 'kindOther'
> = {
  chat: 'kindChat',
  image: 'kindImage',
  audio: 'kindAudio',
  video: 'kindVideo',
  embedding: 'kindEmbedding',
  rerank: 'kindRerank',
  moderation: 'kindModeration',
  music: 'kindMusic',
  other: 'kindOther',
}

function ModelFamilyAvatar({
  model,
  kind,
  isDark,
}: {
  model: string
  kind: PlazaKind
  isDark: boolean
}) {
  if (getModelBrand(model).label !== 'Model') {
    return <ModelAvatar model={model} size={38} isDark={isDark} />
  }
  const KindIcon = kindIcons[kind]
  return (
    <span className={`plaza-category-avatar kind-${kind}`} aria-hidden="true">
      <KindIcon size={18} />
    </span>
  )
}

function channelStatus(channel: PlazaChannel) {
  return channel.enabled && channel.keyCount > 0
}

function FamilyCard({ family, isDark, list, onOpen }: {
  family: PlazaFamily
  isDark: boolean
  list: boolean
  onOpen: () => void
}) {
  const { routes, notify } = useWorkspace()
  const t = useTranslation()
  const { channels, metadata } = family
  const kind = modelKind(family.base)
  const routable = familyRoutable(routes, family)
  const providers = new Map(channels.map((channel) => [channel.providerId, channel.provider]))
  const providerNames = [...providers.values()].join(', ')
  const groups = new Set(channels.map((channel) => channel.groupId))
  const prices = priceFields.map((field) => ({
    ...field,
    range: channelPriceRange(channels, field.channel),
    referencePrice: formatReferencePrice(metadata?.[field.reference] ?? null),
  }))
  const priced = prices.some((price) => price.range !== '—')
  const hasReference = prices.some((price) => price.referencePrice !== '—')
  return (
    <article className={list ? 'plaza-card plaza-row glass-panel' : 'plaza-card glass-panel'}>
      <div className="plaza-card-head">
        <ModelFamilyAvatar model={family.base} kind={kind} isDark={isDark} />
        <div className="plaza-card-name">
          <button
            type="button"
            className="plaza-card-open"
            onClick={onOpen}
            title={family.displayName}
            aria-label={t('plazaOpenDetails', { model: family.displayName })}
          >
            {family.displayName}
          </button>
        </div>
        <CopyButton value={referenceVariant(family.base, family.variants).model} onCopy={() => notify(t('copied'))} />
      </div>
      <div className="plaza-card-meta">
        <span>{t(kindKeys[kind])}</span>
        {metadata && metadata.contextLength > 0 && <span>{t('plazaContext')} {formatContext(metadata.contextLength)}</span>}
        {family.variants.length > 1 && <span>{t('plazaVariantCount', { count: family.variants.length })}</span>}
        <StatusText tone={routable ? 'positive' : 'neutral'}>
          {t(routable ? 'plazaRoutable' : 'plazaNotRoutable')}
        </StatusText>
        {!channels.some(channelStatus) && <StatusText tone="danger">{t('plazaUnavailable')}</StatusText>}
      </div>
      {(priced || hasReference) && (
        <table className="plaza-prices tabular">
          <thead>
            <tr>
              <th>USD {t('plazaPriceUnit')}</th>
              <th>{t('plazaChannelPrice')}</th>
              <th>{t('plazaReferencePrice')}</th>
            </tr>
          </thead>
          <tbody>
            {prices.map((price) => {
              if (price.key !== 'input' && price.key !== 'output' && price.range === '—' && price.referencePrice === '—') return null
              return (
                <tr key={price.key}>
                  <th scope="row">{t(price.label)}</th>
                  <td>{price.range}</td>
                  <td>{price.referencePrice}</td>
                </tr>
              )
            })}
          </tbody>
        </table>
      )}
      {!priced && <span className="plaza-price-unset">{t('plazaPriceUnset')}</span>}
      <div className="plaza-card-foot">
        <span>
          {t('plazaChannelCount', { count: providers.size })}
          {groups.size > 1 && ' · ' + t('plazaGroupCount', { count: groups.size })}
        </span>
        <span className="plaza-provider-names" title={providerNames}>{providerNames}</span>
        <ChevronRight size={16} aria-hidden="true" />
      </div>
    </article>
  )
}

export function PlazaView() {
  const { providers, providersRevision, routes, channelGroups, settings, notify, refresh, session } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const isDark = useIsDarkSurface()
  const [tab, setTab] = useState<'models' | 'providers'>('models')
  const [catalog, setCatalog] = useState<CatalogResponse | null>(null)
  const [loadError, setLoadError] = useState('')
  const [syncing, setSyncing] = useState(false)
  const [syncWarnings, setSyncWarnings] = useState<string[]>([])
  const [query, setQuery] = useState('')
  const [kind, setKind] = useState<'all' | PlazaKind>('all')
  const [groupId, setGroupId] = useState('all')
  const [providerId, setProviderId] = useState('all')
  const [availableOnly, setAvailableOnly] = useState(true)
  const [routableOnly, setRoutableOnly] = useState(false)
  const [layout, setLayout] = useState<'grid' | 'list'>('grid')
  const [groupBy, setGroupBy] = useState<'family' | 'vendor'>('family')
  const [page, setPage] = useState(1)
  const [reloadKey, setReloadKey] = useState(0)
  const [loading, setLoading] = useState(true)
  const [priceTarget, setPriceTarget] = useState<PriceTarget | null>(null)
  const [fingerprintTarget, setFingerprintTarget] = useState<ModelFingerprintTarget | null>(null)
  const [selectedModel, setSelectedModel] = useState<string | null>(null)
  const [selectedBase, setSelectedBase] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    const load = async () => {
      setLoading(true)
      setLoadError('')
      try {
        const response = await api<CatalogResponse>('/api/v1/models/catalog')
        if (!cancelled) {
          setCatalog(response)
          setLoadError('')
        }
      } catch (cause) {
        if (!cancelled) setLoadError(cause instanceof Error ? cause.message : String(cause))
      } finally {
        if (!cancelled) setLoading(false)
      }
    }
    void load()
    return () => {
      cancelled = true
    }
  }, [
    reloadKey, providersRevision, routes,
    settings.normalizePrefixes, settings.normalizeSuffixes, settings.normalizeMappings,
  ])

  const syncMetadata = async () => {
    setSyncing(true)
    setSyncWarnings([])
    try {
      const result = await api<{
        count: number
        prices_filled: number
        warnings?: string[]
      }>('/api/v1/models/metadata/sync', { method: 'POST' })
      const warnings = result.warnings ?? []
      setSyncWarnings(warnings)
      const summary =
        result.prices_filled > 0
          ? `${t('plazaSyncDone', { count: result.count })} ${t('plazaSyncPricesFilled', {
              count: result.prices_filled,
            })}`
          : t('plazaSyncDone', { count: result.count })
      notify(
        warnings.length > 0
          ? `${summary} · ${t('plazaSyncDegraded', { count: warnings.length })}`
          : summary,
      )
      await refresh(undefined, ['providers', 'routes'])
    } catch (cause) {
      notify(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setSyncing(false)
    }
  }

  const groupLabel = (id: string) =>
    id === 'official'
      ? t('officialChannels')
      : id === 'free'
        ? t('freeChannels')
        : id === 'team'
          ? t('teamChannels')
          : channelGroups.find((item) => item.id === id)?.name || t('noGroup')

  const filters: PlazaFilters = { query, kind, groupId, providerId, routableOnly, availableOnly }
  const models = useMemo(() => (catalog ? mapCatalog(catalog.models) : []), [catalog])
  const normalizeRules = useMemo(
    () =>
      compileNormalizeRules({
        routerPrefixes: settings.normalizePrefixes,
        functionalSuffixes: settings.normalizeSuffixes,
        explicitMappings: settings.normalizeMappings,
      }),
    [settings.normalizePrefixes, settings.normalizeSuffixes, settings.normalizeMappings],
  )
  const families = useMemo(() => groupFamilies(models, normalizeRules), [models, normalizeRules])
  const visible = useMemo(
    () => filterFamilies(families, routes, filters),
    [families, routes, query, kind, groupId, providerId, routableOnly, availableOnly],
  )
  const pageSize = layout === 'grid' ? 48 : 60
  const modelPage = paginateFamilies(visible, page, pageSize)
  // Vendor mode keeps the family pagination and only inserts one heading per
  // vendor in front of that vendor's families, so page size stays stable.
  const gridItems = useMemo(() => {
    if (groupBy !== 'vendor') return modelPage.items
    const byVendor = new Map<string, PlazaFamily[]>()
    for (const family of modelPage.items) {
      const brand = getModelBrand(family.base)
      const vendor = brand.label === 'Model' ? t('otherVendors') : brand.label
      const bucket = byVendor.get(vendor)
      if (bucket) bucket.push(family)
      else byVendor.set(vendor, [family])
    }
    const sections: (PlazaFamily | { vendor: string; count: number })[] = []
    for (const [vendor, families] of [...byVendor].sort((a, b) => b[1].length - a[1].length)) {
      sections.push({ vendor, count: families.length })
      sections.push(...families)
    }
    return sections
  }, [modelPage.items, groupBy, t])
  const selectedFamily = selectedBase === null
    ? undefined
    : visible.find((family) => family.base === selectedBase)
  const variant = selectedFamily?.variants.find((item) => item.model === selectedModel)
  useEffect(() => {
    if (selectedBase !== null && !selectedFamily) {
      setPriceTarget(null)
      setSelectedBase(null)
    }
  }, [selectedBase, selectedFamily])
  const matchedRoute = variant && routeForModel(routes, variant.model)
  const currentChannel = readChannelPriceTarget(variant?.channels ?? [], priceTarget?.channel ?? null)
  const visibleDetailChannels = variant?.channels ?? []
  const hasCustomFilters = Boolean(
    query || kind !== 'all' || groupId !== 'all' || providerId !== 'all'
      || routableOnly || availableOnly,
  )
  const resetPage = useCallback(<Value,>(setter: (value: Value) => void) => (value: Value) => {
    setter(value)
    setPage(1)
  }, [])

  const providerOptions = useMemo(() => {
    const seen = new Map<number, string>()
    for (const model of models) {
      for (const channel of model.channels) seen.set(channel.providerId, channel.provider)
    }
    return [...seen.entries()].sort((a, b) => a[1].localeCompare(b[1]))
  }, [models])

  const groupOptions = useMemo(() => {
    const seen = new Set<string>()
    for (const model of models) {
      for (const channel of model.channels) if (channel.groupId) seen.add(channel.groupId)
    }
    return [...seen].sort()
  }, [models])

  const kindLabel = (value: PlazaKind) => t(kindKeys[value])

  const resetFilters = (nextProviderId = 'all') => {
    setQuery('')
    setKind('all')
    setGroupId('all')
    setProviderId(nextProviderId)
    setAvailableOnly(false)
    setRoutableOnly(false)
    setPage(1)
  }

  const syncInfo = catalog?.fetched_at
    ? t('plazaSyncedAt', { date: formatRequestDateTime(catalogTimestamp(catalog.fetched_at), locale) })
    : ''

  return (
    <>
      <SectionHeading
        title={t('plaza')}
        description={t('plazaSubtitle')}
        action={tab === 'models' && session?.can_edit && (
          <button type="button" className="button secondary plaza-sync" onClick={syncMetadata} disabled={syncing}>
            <RefreshCw size={15} className={syncing ? 'spin' : ''} />
            {t('plazaSyncMetadata')}
          </button>
        )}
      />

      <div className="plaza-status-line">
        {syncInfo && <span>{syncInfo}</span>}
        {syncInfo && catalog?.source && <span aria-hidden="true">·</span>}
        {catalog?.source && <span>{catalog.source}</span>}
      </div>

      <div className="plaza-tab-row">
        <div className="filter-tabs plaza-tabs">
          {(['models', 'providers'] as const).map((item) => (
            <button
              type="button"
              key={item}
              className={tab === item ? 'active' : ''}
              aria-pressed={tab === item}
              onClick={() => setTab(item)}
            >
              {item === 'models' ? t('modelsColumn') : t('plazaProvidersTab')}
              <span className="tabular">
                {item === 'models' ? (catalog ? families.length : '—') : providers.length}
              </span>
            </button>
          ))}
        </div>
        {tab === 'models' ? (
          <div className="segmented plaza-layout">
            {(['grid', 'list'] as const).map((mode) => (
              <button
                key={mode}
                type="button"
                aria-pressed={layout === mode}
                className={layout === mode ? 'active' : ''}
                onClick={() => {
                  setLayout(mode)
                  setPage(1)
                }}
                aria-label={t(mode === 'grid' ? 'plazaGridView' : 'plazaListView')}
              >
                {mode === 'grid' ? <LayoutGrid size={16} /> : <List size={16} />}
              </button>
            ))}
          </div>
        ) : (
          <a className="button secondary" href="#Providers">
            {t('plazaManageProviders')} <ArrowUpRight size={14} />
          </a>
        )}
      </div>

      {tab === 'models' && (
        <>
          <div className="plaza-toolbar-panel glass-panel">
            <div className="plaza-toolbar plaza-search-row">
              <div className="plaza-search-wrap">
                <div className="search-field">
                  <Search size={15} />
                  <input
                    aria-label={t('plazaSearchModels')}
                    placeholder={t('plazaSearchModels')}
                    value={query}
                    onChange={(event) => {
                      setQuery(event.target.value)
                      setPage(1)
                    }}
                  />
                  {query && (
                    <button
                      type="button"
                      className="icon-button"
                      aria-label={t('clearSearch')}
                      onClick={() => {
                        setQuery('')
                        setPage(1)
                      }}
                    >
                      <X size={14} />
                    </button>
                  )}
                </div>
              </div>

              <Dropdown
                className="filter-select"
                variant="compact"
                label={t('plazaModelKind')}
                value={kind}
                options={[
                  { value: 'all', label: t('plazaAllKinds') },
                  ...(Object.keys(kindKeys) as PlazaKind[]).map((value) => ({
                    value,
                    label: kindLabel(value),
                  })),
                ]}
                onChange={resetPage((value: string) => setKind(value as 'all' | PlazaKind))}
              />

              <Dropdown
                className="filter-select"
                variant="compact"
                label={t('plazaAllProviders')}
                value={providerId}
                options={[
                  { value: 'all', label: t('plazaAllProviders') },
                  ...providerOptions.map(([id, name]) => ({ value: String(id), label: name })),
                ]}
                onChange={resetPage(setProviderId)}
              />

              <Dropdown
                className="filter-select"
                variant="compact"
                label={t('allGroups')}
                value={groupId}
                options={[
                  { value: 'all', label: t('allGroups') },
                  ...groupOptions.map((id) => ({ value: id, label: groupLabel(id) })),
                ]}
                onChange={resetPage(setGroupId)}
              />
              <Dropdown
                className="filter-select plaza-group-by"
                variant="compact"
                label={t('plazaGroupBy')}
                value={groupBy}
                options={[
                  { value: 'family', label: t('groupByFamily') },
                  { value: 'vendor', label: t('groupByVendor') },
                ]}
                onChange={resetPage((value: string) => setGroupBy(value as 'family' | 'vendor'))}
              />
            </div>
            <div className="plaza-toolbar plaza-filter-row">
              <label className="plaza-switch">
                <Toggle
                  checked={availableOnly}
                  onChange={() => {
                    setAvailableOnly(!availableOnly)
                    setPage(1)
                  }}
                  label={t('plazaAvailableOnly')}
                />
                {t('plazaAvailableOnly')}
              </label>

              <label className="plaza-switch">
                <Toggle
                  checked={routableOnly}
                  onChange={() => {
                    setRoutableOnly(!routableOnly)
                    setPage(1)
                  }}
                  label={t('plazaRoutableOnly')}
                />
                {t('plazaRoutableOnly')}
              </label>

              {hasCustomFilters && (
                <button type="button" className="button text-button plaza-clear-filters" onClick={() => resetFilters()}>
                  <X size={14} />
                  {t('clearFilters')}
                </button>
              )}

              {catalog && visible.length !== families.length && (
                <span className="plaza-count tabular">{t('plazaModelCount', { count: visible.length })}</span>
              )}
            </div>
          </div>

          {syncWarnings.length > 0 && (
            <div className="plaza-sync-note plaza-sync-warnings" role="status">
              <strong>{t('plazaSyncDegraded', { count: syncWarnings.length })}</strong>
              <ul>
                {syncWarnings.map((warning) => (
                  <li key={warning}>{warning}</li>
                ))}
              </ul>
            </div>
          )}

          {loadError && (
            <div className="empty-state glass-panel plaza-load-error" role="alert">
              <strong>{t('plazaLoadFailed')}</strong>
              <p>{loadError}</p>
              {loadError.includes('502') && <p>{t('plazaProxyError')}</p>}
              <button
                type="button"
                className="button secondary"
                disabled={loading}
                onClick={() => setReloadKey((current) => current + 1)}
              >
                <RefreshCw size={14} className={loading ? 'spin' : ''} />
                {t('plazaRetry')}
              </button>
            </div>
          )}

          {loading && !catalog && (
            <div className="empty-state glass-panel">
              <p>{t('plazaLoading')}</p>
            </div>
          )}

          {!loadError && catalog && !visible.length && (
            <div className="empty-state glass-panel">
              <Wand2 size={22} />
              <strong>{t(models.length ? 'plazaEmpty' : 'noProvidersYet')}</strong>
              <p>{t(models.length ? 'plazaEmptyFilteredHint' : 'plazaNoChannelModels')}</p>
              {models.length > 0 && hasCustomFilters && (
                <button type="button" className="button secondary" onClick={() => resetFilters()}>
                  <X size={14} />
                  {t('clearFilters')}
                </button>
              )}
            </div>
          )}

          {catalog && modelPage.items.length > 0 && (
            <>
              <div className={layout === 'grid' ? 'plaza-grid' : 'plaza-list'}>
                {gridItems.map((item) => {
                  if ('vendor' in item) {
                    return (
                      <div className="plaza-vendor-head" key={`vendor-${item.vendor}`}>
                        <strong>{item.vendor}</strong>
                        <span className="muted tabular">{item.count}</span>
                      </div>
                    )
                  }
                  return (
                    <FamilyCard
                      key={item.base}
                      family={item}
                      isDark={isDark}
                      list={layout === 'list'}
                      onOpen={() => {
                        setSelectedBase(item.base)
                        setSelectedModel(referenceVariant(item.base, item.variants).model)
                        setPriceTarget(null)
                      }}
                    />
                  )
                })}
              </div>
              {modelPage.pages > 1 && (
                <div className="table-pagination plaza-pagination tabular">
                  <span>
                    {t('plazaPageRange', {
                      start: (modelPage.page - 1) * pageSize + 1,
                      end: Math.min(modelPage.page * pageSize, modelPage.total),
                      total: modelPage.total,
                    })}
                  </span>
                  <div>
                    <button
                      type="button"
                      className="icon-button"
                      disabled={modelPage.page === 1}
                      onClick={() => setPage(modelPage.page - 1)}
                      aria-label={t('previousPage')}
                    >
                      <ChevronLeft size={15} />
                    </button>
                    <span>{t('plazaPageNumber', { page: modelPage.page, pages: modelPage.pages })}</span>
                    <button
                      type="button"
                      className="icon-button"
                      disabled={modelPage.page === modelPage.pages}
                      onClick={() => setPage(modelPage.page + 1)}
                      aria-label={t('nextPage')}
                    >
                      <ChevronRight size={15} />
                    </button>
                  </div>
                </div>
              )}
            </>
          )}
        </>
      )}

      {tab === 'providers' && (
        <div className="plaza-provider-list">
          {providers.length ? (
            providers.map((provider) => (
                <div className="plaza-provider-row glass-panel" key={provider.id}>
                  <ProviderMark {...provider} />
                <div className="plaza-provider-info">
                  <strong>{provider.name}</strong>
                  <span>
                    {groupLabel(provider.group)} · {t('plazaProviderModels', { count: provider.modelsList.length })}
                  </span>
                </div>
                <StatusText tone={provider.enabled ? 'positive' : 'neutral'}>
                  {t(provider.enabled ? 'operational' : 'paused')}
                </StatusText>
                <div className="plaza-provider-models mono">
                  {provider.modelsList.slice(0, 4).map((model) => (
                    <span className="meta-token" key={model} title={model}>{model}</span>
                  ))}
                  {provider.modelsList.length > 4 && <span>+{provider.modelsList.length - 4}</span>}
                </div>
                {provider.modelsList.length === 0 && (
                  <span className="plaza-provider-empty" aria-label={t('plazaNoProviderDescription')}>
                    {t('plazaNoProviderModels')}
                  </span>
                )}
                <button
                  type="button"
                  className="button text-button"
                  disabled={!provider.modelsList.length}
                  onClick={() => {
                    resetFilters(String(provider.id))
                    setTab('models')
                  }}
                >
                  {t('plazaViewModels')} <ChevronRight size={15} />
                </button>
              </div>
            ))
          ) : (
            <div className="empty-state glass-panel">
              <strong>{t('noProvidersYet')}</strong>
              <p>{t('plazaEmptyHint')}</p>
            </div>
          )}
        </div>
      )}

      <Modal
        open={Boolean(selectedBase && selectedFamily && variant)}
        onClose={() => {
          setPriceTarget(null)
          setFingerprintTarget(null)
          setSelectedModel(null)
          setSelectedBase(null)
        }}
        title={selectedFamily?.displayName || ''}
        description={t('plazaDetailSubtitle')}
        descriptionTip
        size="route-dialog plaza-dialog"
      >
        {selectedFamily && variant && (
          <div className="plaza-detail">
            <div className="plaza-detail-layout">
              <nav className="plaza-variant-nav" aria-label={t('plazaReferenceVariant')}>
                <strong>{t('plazaReferenceVariant')}</strong>
                <div className="plaza-variant-nav-list">
                  {selectedFamily.variants.map((item) => (
                    <button
                      type="button"
                      key={item.model}
                      className={item.model === variant.model ? 'active' : ''}
                      onClick={() => {
                        setSelectedModel(item.model)
                        setPriceTarget(null)
                      }}
                      title={item.model}
                    >
                      <span className="mono">{item.model}</span>
                      {item.model === variant.model && <span aria-hidden="true">›</span>}
                    </button>
                  ))}
                </div>
              </nav>
              <div className="plaza-detail-main">
                <PlazaReference
              key={selectedFamily.base}
              variant={variant}
              metadataSyncedAt={catalog?.fetched_at ?? null}
              canEdit={Boolean(session?.can_edit)}
              onAdopt={(channel, quote) => setPriceTarget({ channel, quote })}
              onEdit={(channel) => setPriceTarget({ channel })}
            />
            {visibleDetailChannels.length > 1 && (
              <div className="plaza-channel-compare-note">{t('plazaChannelCompareHint')}</div>
            )}
            <div className="plaza-variant-head">
              <strong className="mono">{variant.model}</strong>
              <CopyButton value={variant.model} onCopy={() => notify(t('copied'))} />
              <span>{kindLabel(modelKind(variant.model))}</span>
              <StatusText tone={matchedRoute ? 'positive' : 'neutral'}>
                {t(matchedRoute ? 'plazaRoutable' : 'plazaNotRoutable')}
              </StatusText>
              {matchedRoute && (
                <span>
                  {t('plazaRoutesLabel')} · {matchedRoute.name || matchedRoute.slug} · {t(strategyLabelKey(matchedRoute.strategy))}
                </span>
              )}
            </div>
            {visibleDetailChannels.map((channel) => {
              const provider = providers.find((item) => item.id === channel.providerId)
              const available = channelStatus(channel)
              const isPriceTarget = currentChannel === channel
              return (
                <section className={`plaza-channel${isPriceTarget ? ' selected' : ''}`} key={channel.providerId}>
                  <div className="plaza-channel-head">
                    {provider && <ProviderMark {...provider} small />}
                    <strong>{channel.provider}</strong>
                    <span>{groupLabel(channel.groupId)}</span>
                    <span>{t('plazaKeysServe', { count: channel.keyCount })}</span>
                    <StatusText tone={available ? 'positive' : 'neutral'}>
                      {t(available ? 'plazaAvailable' : 'plazaUnavailable')}
                    </StatusText>
                    {session?.can_edit && (
                      <button
                        type="button"
                        className="button secondary plaza-fingerprint-button"
                        onClick={() => setFingerprintTarget({ providerId: channel.providerId, provider: channel.provider, model: variant.model })}
                        title={t('plazaFingerprintHint')}
                      >
                        <Sparkles size={15} aria-hidden="true" />
                        {t('plazaFingerprint')}
                      </button>
                    )}
                    {session?.can_edit && (
                      <button
                        type="button"
                        className="button secondary plaza-edit-channel-price"
                        onClick={() => setPriceTarget({ channel })}
                      >
                        {t('plazaEditPrice')}
                      </button>
                    )}
                  </div>
                  <dl className="plaza-channel-prices tabular">
                    {priceFields.map((field) => (
                      <div key={field.key}>
                        <dt>{t(field.label)}</dt>
                        <dd>{formatPrice(channel[field.channel])}</dd>
                      </div>
                    ))}
                  </dl>
                  <div className="plaza-channel-routes">
                    {channel.routes.length ? channel.routes.map((route) => (
                      <span className="accent-ink" key={route.slug}>
                        {route.name || route.slug} ({t(strategyLabelKey(route.strategy))})
                      </span>
                    )) : t('plazaNoRoutes')}
                  </div>
                </section>
              )
            })}
              </div>
            </div>
          </div>
        )}
        {priceTarget && session?.can_edit && (
          <PlazaPriceEditor
            target={priceTarget}
            current={currentChannel ?? undefined}
            onClose={() => setPriceTarget((current) => current === priceTarget ? null : current)}
          />
        )}
        {/* Nested inside the detail dialog on purpose, and mounted only while
            open. Headless UI treats a dialog as stacked only when it is rendered
            within the parent Dialog: rendered beside it, the detail dialog
            treated every touch inside this one as an outside tap on phones and
            closed them both. Mounted while closed, it would instead keep the
            detail dialog from closing on an outside tap or Escape. */}
        {fingerprintTarget && (
          <ModelFingerprintDialog
            target={fingerprintTarget}
            onClose={() => setFingerprintTarget(null)}
          />
        )}
      </Modal>
    </>
  )
}
