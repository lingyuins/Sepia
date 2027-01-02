export type ModelQuota = { rpm: number; tpm: number }
export type KeyPolicy = {
  name: string
  customValue: string
  maxAmount: number | null
  tokenLimit: number | null
  rpm: number
  tpm: number
  modelQuotas: Record<string, ModelQuota>
  ipWhitelist: string[]
  expiresAt: string | null
  models: string[]
  allowedGroups: string[]
  modelGroups: number[]
  excludedProviders: number[]
  enabled: boolean
  // MCP is a separate management surface: read access is required for write
  // access, and neither is implied by the inference model scope.
  mcpEnabled: boolean
  mcpWrite: boolean
}
export type KeyPolicyDraft = Omit<KeyPolicy, 'models' | 'maxAmount' | 'tokenLimit' | 'rpm' | 'tpm' | 'modelQuotas' | 'ipWhitelist' | 'expiresAt'> & {
  // Route slugs and provider models are edited as two independent selections;
  // parseKeyPolicy merges them back into the single wire `models` list.
  routeModels: string[]
  providerModels: string[]
  maxAmount: string
  tokenLimit: string
  rpm: string
  tpm: string
  modelQuotas: string
  ipWhitelist: string
  expiresAt: string
  /**
   * Number inputs whose text the browser could not parse (a lone `.`, a lone
   * `-`): `value` reads as '' but `validity.badInput` is true. Kept apart from
   * the string so a collapsed section, which unmounts the input and its native
   * check, still tells "not finished typing" from "cleared on purpose" (#598).
   */
  badInput?: ReadonlySet<'maxAmount' | 'rpm' | 'tpm'>
}

// Provider names are display-only: exclusion policy uses stable numeric IDs,
// and IDs whose provider was deleted remain visible as stale entries until
// the operator saves the key again.
export function splitExcludedProviders(
  excluded: readonly number[],
  providers: readonly { id: number }[],
): { valid: number[]; missing: number[] } {
  const known = new Set(providers.map((provider) => provider.id))
  const valid: number[] = []
  const missing: number[] = []
  const seen = new Set<number>()
  for (const id of excluded) {
    if (seen.has(id)) continue
    seen.add(id)
    if (known.has(id)) valid.push(id)
    else missing.push(id)
  }
  return { valid, missing }
}

function roundsToUnlimited(value: string, rounded: number) {
  // Zero means unlimited. Check the digits before any exponent because
  // Number() can already have rounded a positive value like 1e-400 to zero.
  return rounded === 0 && /[1-9]/.test(value.split(/[eE]/, 1)[0])
}

export function parseTokenLimit(value: string) {
  const normalized = value.trim().toLowerCase().replace('億', '亿')
  if (!normalized) return null
  // Commas are accepted only as thousand separators (groups of exactly three
  // digits) and must be verified before being stripped: stripping first turned
  // a lone `,` into "no limit" and spliced `1,,2` into `12` (#605).
  if (normalized.includes(',') && !/^(\d{1,3}(,\d{3})*)(\.\d+)?(w|万|亿)?$/.test(normalized)) {
    throw new Error('Invalid Token limit')
  }
  const match = normalized.replace(/,/g, '').match(/^(\d+(?:\.\d+)?)(w|万|亿)?$/)
  if (!match) throw new Error('Invalid Token limit')
  const tokens = Math.round(Number(match[1]) * (match[2] === '亿' ? 100000000 : match[2] ? 10000 : 1))
  if (roundsToUnlimited(match[1], tokens)) throw new Error('Invalid Token limit')
  return tokens
}

function nonNegative(value: string, label: string) {
  const parsed = Number(value)
  if (value.trim() === '' || !Number.isFinite(parsed) || parsed < 0) throw new Error(`Invalid ${label}`)
  return parsed
}

function validNetwork(value: string) {
  const [address, prefix, extra] = value.split('/')
  let version = 0
  if (/^\d{1,3}(\.\d{1,3}){3}$/.test(address)) {
    version = address.split('.').every((part) => Number(part) <= 255) ? 4 : 0
  } else if (address.includes(':') && /^[\da-f:]+$/i.test(address)) {
    try {
      const hostname = new URL(`http://[${address}]/`).hostname
      version = hostname.startsWith('[') && hostname.endsWith(']') ? 6 : 0
    } catch { version = 0 }
  }
  if (!version || extra !== undefined) return false
  if (prefix === undefined) return true
  return /^\d+$/.test(prefix) && Number(prefix) <= (version === 4 ? 32 : 128)
}

// A custom client secret must be a complete bearer token the operator can hand
// to a client as-is: 16–256 characters from the RFC 6750 token charset, plus
// an optional trailing base64 padding '=' (counted in the gateway's total).
// Blank means "let the gateway generate one", so it is valid here.
const customKeyPattern = /^[A-Za-z0-9._~+\/-]+=?$/
function validCustomKey(value: string) {
  return value === '' || (value.length >= 16 && value.length <= 256 && customKeyPattern.test(value))
}
export function parseKeyPolicy(draft: KeyPolicyDraft): KeyPolicy {
  const { routeModels, providerModels, ...rest } = draft
  const quotas = draft.modelQuotas.trim() ? JSON.parse(draft.modelQuotas) : {}
  if (!quotas || typeof quotas !== 'object' || Array.isArray(quotas)) throw new Error('Invalid model quota JSON')
  for (const quota of Object.values(quotas) as ModelQuota[]) {
    if (!quota || typeof quota !== 'object' || !Number.isFinite(quota.rpm) || !Number.isFinite(quota.tpm) || quota.rpm < 0 || quota.tpm < 0) throw new Error('Invalid model quota JSON')
  }
  const ipWhitelist = draft.ipWhitelist.split(',').map((entry) => entry.trim()).filter(Boolean)
  if (ipWhitelist.some((entry) => !validNetwork(entry))) throw new Error('Invalid IP whitelist')
  const customValue = draft.customValue.trim()
  if (!validCustomKey(customValue)) throw new Error('Invalid custom key')
  if (draft.expiresAt && !Number.isFinite(Date.parse(draft.expiresAt))) throw new Error('Invalid expiration date')
  // An unfinished number is not a blank: blank means unlimited, this means
  // the browser could not read what was typed (#598).
  if (draft.badInput?.size) throw new Error('Invalid number input')
  const maxAmount = draft.maxAmount.trim() ? nonNegative(draft.maxAmount, 'maximum amount') : null
  if (maxAmount !== null && roundsToUnlimited(draft.maxAmount, Math.round(maxAmount * 1000000))) throw new Error('Invalid maximum amount')
  const mcpEnabled = draft.mcpEnabled === true
  const { badInput: _unfinished, ...fields } = rest
  return {
    ...fields,
    models: [...new Set([...routeModels, ...providerModels])],
    name: draft.name.trim(),
    customValue,
    maxAmount,
    tokenLimit: parseTokenLimit(draft.tokenLimit),
    rpm: nonNegative(draft.rpm, 'RPM'),
    tpm: nonNegative(draft.tpm, 'TPM'),
    modelQuotas: quotas,
    ipWhitelist,
    expiresAt: draft.expiresAt || null,
    mcpEnabled,
    // Write without read can never reach the gateway.
    mcpWrite: mcpEnabled && draft.mcpWrite === true,
  }
}
