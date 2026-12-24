/** One detection category of the privacy policy, in the console's display order. */
export const privacyKinds = [
  { id: 'email', labelKey: 'privacyKindEmail' },
  { id: 'phone', labelKey: 'privacyKindPhone' },
  { id: 'cn_mobile', labelKey: 'privacyKindCnMobile' },
  { id: 'id_card', labelKey: 'privacyKindIdCard' },
  { id: 'account', labelKey: 'privacyKindAccount' },
  { id: 'payment_card', labelKey: 'privacyKindPaymentCard' },
  { id: 'ip_address', labelKey: 'privacyKindIpAddress' },
  { id: 'url', labelKey: 'privacyKindUrl' },
  { id: 'common_secret', labelKey: 'privacyKindCommonSecret' },
] as const

export type PrivacyKind = (typeof privacyKinds)[number]['id']

export const privacyActions = [
  { value: 'redact', labelKey: 'privacyActionRedact' },
  { value: 'block', labelKey: 'privacyActionBlock' },
  { value: 'warn', labelKey: 'privacyActionWarn' },
] as const

export type PrivacyAction = (typeof privacyActions)[number]['value']

export type PrivacyRule = { kind: PrivacyKind; pattern: string }

/** The console's view of the `privacy_*` workspace settings. */
export type PrivacyPolicy = {
  enabled: boolean
  action: PrivacyAction
  restore: boolean
  /** Enabled categories; empty means every category. */
  kinds: PrivacyKind[]
  allowlist: string[]
  customRules: PrivacyRule[]
}

export const privacySettingKeys = [
  'privacy_enabled',
  'privacy_action',
  'privacy_restore',
  'privacy_kinds',
  'privacy_allowlist',
  'privacy_custom_rules',
] as const

export function defaultPrivacyPolicy(): PrivacyPolicy {
  return { enabled: false, action: 'redact', restore: true, kinds: [], allowlist: [], customRules: [] }
}

function isPrivacyKind(value: unknown): value is PrivacyKind {
  return typeof value === 'string' && privacyKinds.some((kind) => kind.id === value)
}

/**
 * Reads the policy out of workspace settings. The gateway validates what it
 * stores, so unknown values here only come from an older or edited database
 * and fall back to their default.
 */
export function parsePrivacyPolicy(settings: Record<string, unknown> | null | undefined): PrivacyPolicy {
  const policy = defaultPrivacyPolicy()
  if (!settings) return policy
  if (settings.privacy_enabled === true) policy.enabled = true
  const action = settings.privacy_action
  if (action === 'warn' || action === 'block' || action === 'redact') policy.action = action
  if (settings.privacy_restore === false) policy.restore = false
  if (Array.isArray(settings.privacy_kinds)) {
    policy.kinds = [...new Set(settings.privacy_kinds.filter(isPrivacyKind))]
  }
  if (Array.isArray(settings.privacy_allowlist)) {
    policy.allowlist = settings.privacy_allowlist.filter((entry): entry is string => typeof entry === 'string')
  }
  if (Array.isArray(settings.privacy_custom_rules)) {
    policy.customRules = settings.privacy_custom_rules.flatMap((rule) => {
      if (!rule || typeof rule !== 'object') return []
      const { kind, pattern } = rule as Record<string, unknown>
      return isPrivacyKind(kind) && typeof pattern === 'string' ? [{ kind, pattern }] : []
    })
  }
  return policy
}

/** A category is detected when the list is empty (every category) or names it. */
export function privacyKindEnabled(policy: PrivacyPolicy, kind: PrivacyKind): boolean {
  return policy.kinds.length === 0 || policy.kinds.includes(kind)
}

/** Toggles one category; a list that covers every category goes back to empty. */
export function togglePrivacyKind(policy: PrivacyPolicy, kind: PrivacyKind): PrivacyKind[] {
  const enabled = privacyKinds.map((item) => item.id).filter((id) => (id === kind ? !privacyKindEnabled(policy, id) : privacyKindEnabled(policy, id)))
  return enabled.length === privacyKinds.length ? [] : enabled
}

/** The request body for POST /api/v1/settings: only the privacy keys. */
export function privacyPolicyInput(policy: PrivacyPolicy): Record<string, unknown> {
  return {
    privacy_enabled: policy.enabled,
    privacy_action: policy.action,
    privacy_restore: policy.restore,
    privacy_kinds: policy.kinds,
    privacy_allowlist: policy.allowlist,
    privacy_custom_rules: policy.customRules,
  }
}

/** One allowlist entry per line; blank lines and surrounding spaces are dropped. */
export function parseAllowlist(text: string): string[] {
  return [...new Set(text.split(/\r?\n/).map((line) => line.trim()).filter(Boolean))]
}

export function formatAllowlist(entries: string[]): string {
  return entries.join('\n')
}

/** The outcome recorded on a request: what the policy decided and how many
 * spans of each category it accepted. */
export type RequestPrivacy = { decision: string; findings: Record<string, number> }

/** The request record's privacy column, or null when the policy did nothing. */
export function requestPrivacy(value: unknown): RequestPrivacy | null {
  if (!value || typeof value !== 'object') return null
  const { decision, findings } = value as Record<string, unknown>
  if (typeof decision !== 'string' || !findings || typeof findings !== 'object') return null
  const counts: Record<string, number> = {}
  for (const [kind, count] of Object.entries(findings as Record<string, unknown>)) {
    if (isPrivacyKind(kind) && typeof count === 'number' && count > 0) counts[kind] = count
  }
  return { decision, findings: counts }
}

/** Recorded findings as `category × count` rows in the console's category order. */
export function privacyFindingRows(findings: Record<string, number>): { kind: PrivacyKind; count: number }[] {
  return privacyKinds.flatMap(({ id }) => (findings[id] ? [{ kind: id, count: findings[id] }] : []))
}

export type PrivacyDryRunFinding = { kind: PrivacyKind; start: number; end: number; placeholder: string }

export type PrivacyDryRun = { enabled: boolean; action: PrivacyAction | null; findings: PrivacyDryRunFinding[] }

/** The dry-run response; findings with an unknown category or bad range are dropped. */
export function parsePrivacyDryRun(value: unknown): PrivacyDryRun {
  const enabled = !!value && typeof value === 'object' && (value as Record<string, unknown>).enabled === true
  const raw = value && typeof value === 'object' ? (value as Record<string, unknown>).findings : null
  const findings = Array.isArray(raw)
    ? raw.flatMap((finding) => {
        if (!finding || typeof finding !== 'object') return []
        const { kind, start, end, placeholder } = finding as Record<string, unknown>
        return isPrivacyKind(kind) && typeof start === 'number' && typeof end === 'number' && end > start && typeof placeholder === 'string'
          ? [{ kind, start, end, placeholder }]
          : []
      })
    : []
  const action = value && typeof value === 'object' ? (value as Record<string, unknown>).action : null
  return { enabled, action: action === 'warn' || action === 'block' || action === 'redact' ? action : null, findings }
}

/** Splits text into the dry-run preview: plain text and the spans the policy would act on. */
export function privacyDryRunSegments(text: string, findings: PrivacyDryRunFinding[]): { hit: boolean; text: string; kind: PrivacyKind }[] {
  const segments: { hit: boolean; text: string; kind: PrivacyKind }[] = []
  let cursor = 0
  for (const finding of [...findings].sort((left, right) => left.start - right.start)) {
    if (finding.start < cursor || finding.end > text.length) continue
    if (finding.start > cursor) segments.push({ hit: false, text: text.slice(cursor, finding.start), kind: finding.kind })
    segments.push({ hit: true, text: text.slice(finding.start, finding.end), kind: finding.kind })
    cursor = finding.end
  }
  if (cursor < text.length) segments.push({ hit: false, text: text.slice(cursor), kind: 'email' })
  return segments
}
