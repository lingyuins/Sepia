export type ModelQuota = { rpm: number; tpm: number }
export type KeyPolicy = {
  name: string
  customValue: string
  maxAmount: number | null
  /** Exact µ$ value for the wire request; kept next to the float so the dialog
   *  can show the operator the amount they typed while PUT never re-derives it
   *  from the lossy dollar float (#614). Null mirrors maxAmount (unlimited). */
  maxAmountMicros: number | null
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
export type KeyPolicyDraft = Omit<KeyPolicy, 'models' | 'maxAmount' | 'maxAmountMicros' | 'tokenLimit' | 'rpm' | 'tpm' | 'modelQuotas' | 'ipWhitelist' | 'expiresAt'> & {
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

// Number() silently rounds integers outside the IEEE-754 safe range, so an
// operator typing 9007199254740993 would save a different cap (9007199254740992,
// #616). Reject what the browser cannot represent exactly.
function nonNegativeInteger(value: string, label: string) {
  const parsed = nonNegative(value, label)
  if (!Number.isInteger(parsed) || !Number.isSafeInteger(parsed)) throw new Error(`Invalid ${label}`)
  return parsed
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
  if (roundsToUnlimited(match[1], tokens) || !Number.isSafeInteger(tokens)) throw new Error('Invalid Token limit')
  return tokens
}

function nonNegative(value: string, label: string) {
  const parsed = Number(value)
  if (value.trim() === '' || !Number.isFinite(parsed) || parsed < 0) throw new Error(`Invalid ${label}`)
  return parsed
}

// Decimal text to micro units without a binary float round-trip on the digits
// we keep: a total outside the safe integer range is rejected instead of
// silently saving a neighbouring amount (#614). Fractional micros round half
// up, exactly like the previous Math.round conversion did.
function parseMicros(value: string, label: string) {
  // Plain decimal text is used as-is: routing it through Number() would
  // round 17-significant-digit inputs before the digits are even read.
  // Only exponent notation ('1e-400', '1.23e2') is expanded, digit-wise.
  let text = value
  if (/[eE]/.test(text)) {
    const [mantissa, exponentText] = text.split(/[eE]/)
    if (!/^[+-]?\d*\.?\d+$/.test(mantissa) || !/^[+-]?\d+$/.test(exponentText)) throw new Error(`Invalid ${label}`)
    const exponent = Number(exponentText)
    const mantissaDigits = mantissa.replace('.', '')
    const point = mantissa.indexOf('.')
    const leading = point < 0 ? mantissa.length : point
    if (exponent < 0) {
      // A zero mantissa stays zero however deep the exponent ('0e-400');
      // anything else underflows past µ$ precision and is rejected below.
      text = /^[0.]+$/.test(mantissaDigits) ? '0'
        : '0.' + '0'.repeat(Math.max(0, -exponent - leading)) + mantissaDigits
    } else {
      const zeros = Math.max(0, exponent - (mantissaDigits.length - leading))
      text = mantissaDigits + '0'.repeat(zeros)
    }
  }
  if (!/^\d+(?:\.\d+)?$/.test(text)) throw new Error(`Invalid ${label}`)
  const [whole, fraction = ''] = text.split('.')
  // At most 6 fractional digits are meaningful; the 7th (if any) only decides
  // half-up rounding. Anything past that cannot land on a distinct micro
  // value and is rejected.
  if (fraction.length > 7) throw new Error(`Invalid ${label}`)
  const digits = whole + fraction
  if (/[1-9]/.test(digits.slice(17))) throw new Error(`Invalid ${label}`)
  // BigInt keeps every digit; Number() would round 16+ digit strings (#614).
  // micros = digits × 10^(6 − fraction length); with 7 fractional digits the
  // final digit is the sub-micro remainder that rounds half up. The safe
  // range is checked in BigInt space: converting first would silently round
  // the very values this guard exists to catch.
  const scale = 6 - Math.min(fraction.length, 6)
  const exact = fraction.length === 7
    ? BigInt(digits.slice(0, -1)) + (Number(digits.slice(-1)) >= 5 ? 1n : 0n)
    : BigInt(digits) * 10n ** BigInt(scale)
  // A positive amount that rounds to zero micros would read back as
  // "unlimited" (the zero-rounding guard, kept from the old conversion).
  // Check the mantissa before any exponent, like roundsToUnlimited did:
  // '0e-400' keeps its zero; '1e-400' has a nonzero mantissa and throws.
  if (exact > 9007199254740991n || (exact === 0n && /[1-9]/.test(value.split(/[eE]/, 1)[0]))) throw new Error(`Invalid ${label}`)
  return Number(exact)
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
  // Micro-dollar conversion must stay exact: Number() rounds the dollars and
  // * 1e6 rounds again, so 9007199254.740993 submitted 4 µ$ more than typed
  // (#614). Convert the decimal text digit-by-digit so every representable
  // micro value parses exactly, and reject what exceeds the safe range.
  const maxAmountMicros = maxAmount === null ? 0 : parseMicros(draft.maxAmount.trim(), 'maximum amount')
  const mcpEnabled = draft.mcpEnabled === true
  const { badInput: _unfinished, ...fields } = rest
  return {
    ...fields,
    models: [...new Set([...routeModels, ...providerModels])],
    name: draft.name.trim(),
    customValue,
    maxAmount,
    // The wire converter reads the exact micro value, never a re-derived one.
    maxAmountMicros,
    tokenLimit: parseTokenLimit(draft.tokenLimit),
    rpm: nonNegativeInteger(draft.rpm, 'RPM'),
    tpm: nonNegativeInteger(draft.tpm, 'TPM'),
    modelQuotas: quotas,
    ipWhitelist,
    expiresAt: draft.expiresAt || null,
    mcpEnabled,
    // Write without read can never reach the gateway.
    mcpWrite: mcpEnabled && draft.mcpWrite === true,
  }
}
