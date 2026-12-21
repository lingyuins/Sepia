import type { RouteRule } from './workspace'
import { compileNormalizeRules, explicitCanonical, normalizeModelName, type CompiledRules, type NormalizeRulesInput } from './model-normalize.ts'
import { normalizeRouteStrategy } from './route-strategy.ts'

export type PlazaChannel = {
  providerId: number
  provider: string
  model: string
  groupId: string
  protocol: string
  enabled: boolean
  keyCount: number
  inputPriceMicros: number | null
  outputPriceMicros: number | null
  cacheReadPriceMicros: number | null
  cacheWritePriceMicros: number | null
  routes: { slug: string; name: string; strategy: string }[]
}

export type ModelMeta = {
  sourceId: string
  baseModel: string
  displayName: string
  description: string
  contextLength: number
  inputModalities: string[]
  outputModalities: string[]
  capabilities: string[]
  inputPriceNanos: number | null
  outputPriceNanos: number | null
  cacheReadPriceNanos: number | null
  cacheWritePriceNanos: number | null
}

export type PlazaModel = {
  model: string
  baseModel: string
  metadata: ModelMeta | null
  channels: PlazaChannel[]
}

export type PlazaFamily = {
  base: string
  familyKey: string
  displayName: string
  metadata: ModelMeta | null
  variants: PlazaModel[]
  channels: PlazaChannel[]
}

export type ApiCatalogModel = {
  model: string
  base_model: string
  metadata: {
    source_id: string
    base_model: string
    display_name: string
    description: string
    context_length: number
    input_modalities: string[]
    output_modalities: string[]
    capabilities: string[]
    input_price_nanos: number | null
    output_price_nanos: number | null
    cache_read_price_nanos: number | null
    cache_write_price_nanos: number | null
  } | null
  channels: {
    provider_id: number
    provider: string
    group_id: string
    protocol: string
    enabled: boolean
    key_count: number
    input_price_micros: number | null
    output_price_micros: number | null
    cache_read_price_micros: number | null
    cache_write_price_micros: number | null
    routes: { slug: string; name: string; strategy: string }[]
  }[]
}

export type CatalogResponse = {
  source: string | null
  fetched_at: string | null
  models: ApiCatalogModel[]
}

// catalog_meta stores a UTC SQL timestamp without a timezone on all three databases.
export function catalogTimestamp(value: string) {
  const sqlTimestamp = /^(\d{4}-\d\d-\d\d) (\d\d:\d\d:\d\d)$/.exec(value)
  return sqlTimestamp ? `${sqlTimestamp[1]}T${sqlTimestamp[2]}Z` : value
}

export type SourceMetadata = Partial<Record<
  'models_dev' | 'primary' | 'openrouter' | 'litellm',
  ApiCatalogModel['metadata']
>>

export const priceFields = [
  { key: 'input', label: 'plazaInputPrice', channel: 'inputPriceMicros', reference: 'inputPriceNanos', hint: 'plazaPriceHint' },
  { key: 'output', label: 'plazaOutputPrice', channel: 'outputPriceMicros', reference: 'outputPriceNanos', hint: 'plazaPriceHint' },
  { key: 'cacheRead', label: 'plazaCacheReadPrice', channel: 'cacheReadPriceMicros', reference: 'cacheReadPriceNanos', hint: 'plazaCacheReadPriceHint' },
  { key: 'cacheWrite', label: 'plazaCacheWritePrice', channel: 'cacheWritePriceMicros', reference: 'cacheWritePriceNanos', hint: 'plazaCacheWritePriceHint' },
] as const

type PriceKey = typeof priceFields[number]['key']
export type PriceDraft = Record<PriceKey, string>

// A zero cache rate means "bill at input price" in the gateway. Preserve
// the configured rate when the source advertises free caching.
function quotedRate(meta: ModelMeta, field: typeof priceFields[number]) {
  const nanos = meta[field.reference]
  if (nanos === 0 && (field.key === 'cacheRead' || field.key === 'cacheWrite')) return null
  return nanos
}

export function canUseQuote(meta: ModelMeta): boolean {
  return priceFields.some((field) => quotedRate(meta, field) != null)
}

export function channelPriceDraft(channel: PlazaChannel, quote?: ModelMeta): PriceDraft {
  const draft: PriceDraft = { input: '', output: '', cacheRead: '', cacheWrite: '' }
  for (const field of priceFields) {
    const nanos = quote && quotedRate(quote, field)
    const micros = channel[field.channel]
    if (nanos != null) draft[field.key] = String(nanos / 1_000)
    else if (micros != null) draft[field.key] = String(micros / 1_000_000)
  }
  return draft
}

export function channelPriceInput(providerId: number, model: string, draft: PriceDraft) {
  const prices = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }
  for (const { key } of priceFields) {
    const value = Number(draft[key])
    const micros = Math.round(value * 1_000_000)
    if (!Number.isSafeInteger(micros) || value < 0 || (value > 0 && micros === 0)) return null
    if ((key === 'input' || key === 'output') && micros === 0) return null
    prices[key] = micros
  }
  return {
    provider_id: providerId,
    model,
    input_price_micros: prices.input,
    output_price_micros: prices.output,
    cache_read_price_micros: prices.cacheRead,
    cache_write_price_micros: prices.cacheWrite,
  }
}

export function readChannelPriceTarget(
  channels: PlazaChannel[],
  target: Pick<PlazaChannel, 'providerId' | 'model'> | null,
) {
  if (!target) return null
  return channels.find((channel) =>
    channel.providerId === target.providerId && channel.model === target.model,
  ) ?? null
}

export function mapMetadata(meta: ApiCatalogModel['metadata']): ModelMeta | null {
  if (!meta) return null
  return {
    sourceId: meta.source_id,
    baseModel: meta.base_model,
    displayName: meta.display_name,
    description: meta.description,
    contextLength: meta.context_length,
    inputModalities: meta.input_modalities,
    outputModalities: meta.output_modalities,
    capabilities: meta.capabilities,
    inputPriceNanos: meta.input_price_nanos,
    outputPriceNanos: meta.output_price_nanos,
    cacheReadPriceNanos: meta.cache_read_price_nanos,
    cacheWritePriceNanos: meta.cache_write_price_nanos,
  }
}

export function mapCatalog(entries: ApiCatalogModel[]): PlazaModel[] {
  return entries.map((entry) => ({
    model: entry.model,
    baseModel: entry.base_model,
    metadata: mapMetadata(entry.metadata),
    channels: entry.channels.map((channel) => ({
      providerId: channel.provider_id,
      provider: channel.provider,
      model: entry.model,
      groupId: channel.group_id,
      protocol: channel.protocol,
      enabled: channel.enabled,
      keyCount: channel.key_count,
      inputPriceMicros: channel.input_price_micros,
      outputPriceMicros: channel.output_price_micros,
      cacheReadPriceMicros: channel.cache_read_price_micros,
      cacheWritePriceMicros: channel.cache_write_price_micros,
      routes: channel.routes.map((route) => ({ slug: route.slug, name: route.name, strategy: normalizeRouteStrategy(route.strategy) })),
    })),
  }))
}

function validMonthDay(monthText: string, dayText: string): boolean {
  const month = Number(monthText)
  const day = Number(dayText)
  return Number.isInteger(month) && Number.isInteger(day)
    && month >= 1 && month <= 12 && day >= 1 && day <= 31
}

function validCompactDate(value: string): boolean {
  const monthStart = value.length === 4 ? 0 : value.length === 6 ? 2 : 4
  return validMonthDay(value.slice(monthStart, monthStart + 2), value.slice(monthStart + 2, monthStart + 4))
}

// Compact dates in provider IDs commonly use MMDD, YYMMDD or YYYYMMDD.
// Model Plaza treats them as variants while preserving the original ID.
function stripModelDateSuffix(value: string): string {
  const trimmed = value.trim().replace(/\s+/g, ' ')
  const dashed = trimmed.match(/(?:[-\s])(\d{4}-\d{2}-\d{2})$/)
  if (dashed) {
    const parts = dashed[1].split('-')
    if (validMonthDay(parts[1], parts[2])) return trimmed.slice(0, dashed.index).trim()
  }
  const compact = trimmed.match(/(?:[-\s])(\d{8}|\d{6}|\d{4})$/)
  if (compact && validCompactDate(compact[1])) return trimmed.slice(0, compact.index).trim()
  const attached = trimmed.match(/([a-zA-Z][a-zA-Z0-9.:-]*?)(\d{8}|\d{6}|\d{4})$/)
  // An attached date only folds into a versioned trunk: the stem must end in
  // a letter AND carry a digit (version marker). `deepseekv4.1flash1214` →
  // `deepseekv4.1flash`, but `xxx1231` (letter-only stem) and `gpt40431`
  // (digit-ending stem) are product/version numbers and keep their digits.
  if (
    attached && validCompactDate(attached[2])
    && /[a-zA-Z]$/.test(attached[1]) && /\d/.test(attached[1])
  ) {
    return attached[1].trim()
  }
  return trimmed
}

export function referenceVariant(base: string, variants: PlazaModel[]): PlazaModel {
  return variants.find((variant) => variant.model.toLowerCase() === base && variant.metadata)
    ?? variants.find((variant) => variant.metadata)
    ?? variants[0]
}

function makeFamily(base: string, familyKey: string, variants: PlazaModel[]): PlazaFamily {
  const metadata = referenceVariant(base, variants).metadata
  const displayName = stripModelDateSuffix(metadata?.displayName || familyKey) || familyKey
  return {
    base,
    familyKey,
    displayName,
    metadata,
    variants,
    channels: variants.flatMap((variant) => variant.channels),
  }
}

// Normalize original catalog names: backend baseModel is only a metadata lookup
// hint and may already have removed a variant targeted by an explicit rule.
export function groupFamilies(models: PlazaModel[], rules: NormalizeRulesInput | CompiledRules = {}): PlazaFamily[] {
  const compiled = 'explicitFullByKey' in rules ? rules : compileNormalizeRules(rules)
  const byFamilyKey = new Map<string, PlazaModel[]>()
  for (const model of models) {
    // Date merging is per-model: an operator-mapped canonical owns its family
    // verbatim, while every unmapped name still folds dated snapshots into
    // one trunk. One explicit mapping must never disable merging catalog-wide.
    const base = normalizeModelName(model.model, compiled)
    const familyKey = explicitCanonical(model.model, compiled) !== null ? base : stripModelDateSuffix(base)
    const list = byFamilyKey.get(familyKey) ?? []
    list.push(model)
    byFamilyKey.set(familyKey, list)
  }
  const families: PlazaFamily[] = []
  for (const [familyKey, variants] of byFamilyKey) {
    variants.sort((a, b) => a.model.localeCompare(b.model))
    families.push(makeFamily(familyKey, familyKey, variants))
  }
  families.sort((a, b) => a.base.localeCompare(b.base))
  return families
}

export function globMatch(pattern: string, value: string): boolean {
  if (pattern === '*') return true
  let p = 0
  let v = 0
  let star = -1
  let mark = 0
  while (v < value.length) {
    if (p < pattern.length && pattern[p] === '*') {
      star = p
      mark = v
      p += 1
    } else if (p < pattern.length && pattern[p] === value[v]) {
      p += 1
      v += 1
    } else if (star >= 0) {
      p = star + 1
      v = mark + 1
      mark = v
    } else return false
  }
  while (p < pattern.length && pattern[p] === '*') p += 1
  return p === pattern.length
}

export function routeForModel(routes: RouteRule[], model: string): RouteRule | null {
  const enabled = routes.filter((route) => route.active)
  const exact = enabled.find((route) => route.slug === model)
  if (exact) return exact
  const candidate = enabled.find((route) =>
    route.candidates?.some((c) => c.enabled && c.model === model),
  )
  if (candidate) return candidate
  for (const route of enabled) {
    if (route.patterns.some((pattern) => globMatch(pattern, model))) return route
  }
  return enabled.find((route) => route.isDefault) ?? null
}

export function modelRoutable(routes: RouteRule[], model: PlazaModel): boolean {
  return routeForModel(routes, model.model) !== null
}
export function familyRoutable(routes: RouteRule[], family: PlazaFamily): boolean {
  return family.variants.some((v) => modelRoutable(routes, v))
}

export function modelKind(model: string): PlazaKind {
  const id = model.toLowerCase()
  if (/rerank|reranker/.test(id)) return 'rerank'
  if (/embed|embedding|text-embedding/.test(id)) return 'embedding'
  if (/moderation|omni-moderation/.test(id)) return 'moderation'
  if (/suno|music|lyrics/.test(id)) return 'music'
  if (/^dall-e|image|flux|stable-diffusion|midjourney|sd-|sdxl|gpt-image/.test(id)) return 'image'
  if (/^whisper|tts|speech|audio|transcrib/.test(id)) return 'audio'
  if (/^sora|video|kling|runway|gen-|luma|veo/.test(id)) return 'video'
  return 'chat'
}

export type PlazaKind = 'chat' | 'image' | 'audio' | 'video' | 'embedding' | 'rerank' | 'moderation' | 'music' | 'other'

export type PlazaFilters = {
  query: string
  kind: string
  groupId: string
  providerId: string
  routableOnly: boolean
  availableOnly: boolean
}

export function plazaChannelVisible(channel: PlazaChannel, filters: PlazaFilters): boolean {
  if (filters.groupId && filters.groupId !== 'all' && String(channel.groupId ?? '') !== filters.groupId) return false
  if (filters.providerId && filters.providerId !== 'all' && String(channel.providerId) !== filters.providerId) return false
  if (filters.availableOnly && !(channel.enabled && channel.keyCount > 0)) return false
  return true
}

export function filterFamilies(
  families: PlazaFamily[],
  routes: RouteRule[],
  filters: PlazaFilters,
): PlazaFamily[] {
  const query = filters.query.trim().toLowerCase()
  return families
    .map((family) => {
      const variants: PlazaModel[] = []
      for (const variant of family.variants) {
        if (filters.kind && filters.kind !== 'all' && modelKind(variant.model) !== filters.kind) continue
        if (filters.routableOnly && !modelRoutable(routes, variant)) continue
        const channels = variant.channels.filter((c) => plazaChannelVisible(c, filters))
        if (channels.length === 0) continue
        if (query) {
          const names = [
            variant.model, variant.baseModel, variant.metadata?.displayName ?? '',
            family.base, family.displayName, ...channels.map((channel) => channel.provider),
          ]
          if (!names.some((n) => n.toLowerCase().includes(query))) continue
        }
        variants.push({ ...variant, channels })
      }
      if (variants.length === 0) return null
      return makeFamily(family.base, family.familyKey, variants)
    })
    .filter((f): f is PlazaFamily => f !== null)
}

export function channelPriceRange(channels: PlazaChannel[], field: typeof priceFields[number]['channel']) {
  const prices = channels.map((channel) => channel[field]).filter((price) => price != null)
  if (!prices.length) return '—'
  const min = Math.min(...prices)
  const max = Math.max(...prices)
  return min === max ? formatPrice(min) : `${formatPrice(min)}–${formatPrice(max)}`
}

export function paginateFamilies<Item>(items: Item[], requestedPage: number, pageSize: number) {
  const pages = Math.max(1, Math.ceil(items.length / pageSize))
  const page = Math.min(pages, Math.max(1, requestedPage))
  return {
    items: items.slice((page - 1) * pageSize, page * pageSize),
    page,
    pages,
    total: items.length,
  }
}

export function formatPrice(micros: number | null): string {
  if (micros === null) return '—'
  const perMillion = micros / 1_000_000
  if (perMillion >= 1 && perMillion < 100 && micros % 10_000 === 0) {
    return `$${perMillion.toFixed(2)}`
  }
  return `$${perMillion}`
}

// Reference prices from the metadata source are nanos per token (1e9 nanos per
// USD), so per-million USD = nanos / 1000, with up to 3 decimals.
export function formatReferencePrice(nanos: number | null): string {
  return formatPrice(nanos === null ? null : nanos * 1_000)
}

export function formatContext(length: number): string {
  if (length <= 0) return '—'
  if (length >= 1_000_000) return `${(length / 1_000_000).toFixed(1).replace(/\.0$/, '')}M`
  if (length >= 1_000) return `${Math.round(length / 1_000)}K`
  return String(length)
}
