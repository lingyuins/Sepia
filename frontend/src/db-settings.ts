import type { TranslationKey } from './i18n'

// Database switching lives outside the workspace snapshot: the connection URL
// is write-only (never echoed by the gateway), and only the opaque transition
// id is kept in sessionStorage so a reload can resume observing a restart.

export type DatabaseKind = 'sqlite' | 'postgres' | 'mysql'
export type DatabaseMode = 'connect' | 'migrate'
export type DraftIssue =
  | 'databaseUrlRequired'
  | 'databaseUrlMalformed'
  | 'databaseUrlScheme'
  | 'databaseSqliteFilenameInvalid'
  | 'databaseMigrationUnavailable'
  | 'databaseReadOnly'
  | 'databaseTransitionBusy'

export const databaseKinds: readonly DatabaseKind[] = ['sqlite', 'postgres', 'mysql']
export const databaseKindLabels: Record<DatabaseKind, TranslationKey> = {
  sqlite: 'databaseKindSqlite',
  postgres: 'databaseKindPostgres',
  mysql: 'databaseKindMysql',
}

export const transitionPhases = [
  'prepared',
  'draining',
  'migrating',
  'restarting',
  'starting',
  'complete',
  'failed',
  'failed_stopped',
] as const
export type TransitionPhase = (typeof transitionPhases)[number]
export type ObservedPhase = TransitionPhase | 'unknown'
export const transitionPhaseLabels: Record<ObservedPhase, TranslationKey> = {
  unknown: 'databasePhaseUnknown',
  prepared: 'databasePhasePrepared',
  draining: 'databasePhaseDraining',
  migrating: 'databasePhaseMigrating',
  restarting: 'databasePhaseRestarting',
  starting: 'databasePhaseStarting',
  complete: 'databasePhaseComplete',
  failed: 'databasePhaseFailed',
  failed_stopped: 'databasePhaseFailedStopped',
}

export type DatabaseStatus = {
  kind: DatabaseKind
  configured: boolean
  environmentOverridden: boolean
  writable: boolean
  transitionActive: boolean
  transition: TransitionStatus | null
  // Where the effective connection came from; `null` when the gateway only
  // reports configured/environment_overridden.
  source: 'configured' | 'environment' | 'default' | null
}

export type DatabasePreflight = {
  kind: DatabaseKind
  targetId: string
  empty: boolean
  initialized: boolean
  needsBootstrap: boolean
  // Gate results are not request errors: a 200 preflight can still be
  // unready. `null` means the older response omitted the verdict entirely.
  ready: boolean | null
  blockers: string[]
}

export type DatabasePrepare = {
  transitionId: string
  target: string
  mode: DatabaseMode | null
  bootstrapToken: string | null
  // Prepare repeats the read-only preflight. They stay optional so a partial
  // response can fall back to the result of the explicit test call.
  kind: DatabaseKind | null
  targetId: string | null
  empty: boolean | null
  initialized: boolean | null
  needsBootstrap: boolean | null
  ready: boolean | null
  blockers: string[]
}

export type TransitionStatus = {
  id: string
  phase: ObservedPhase
  rawPhase: string
  message: string
  rollbackAttempted: boolean
  attempt: number
  updatedAt: number | null
}

// One property accessor for every API payload: the gateway is the only source
// of these shapes, and each parser below reads the exact fields it consumes.
function readField(value: unknown, key: string): unknown {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return undefined
  return (value as Record<string, unknown>)[key]
}

function readString(value: unknown, key: string): string | null {
  const field = readField(value, key)
  return typeof field === 'string' ? field : null
}

function readBoolean(value: unknown, key: string): boolean | null {
  const field = readField(value, key)
  return typeof field === 'boolean' ? field : null
}

function readNumber(value: unknown, key: string): number | null {
  const field = readField(value, key)
  return typeof field === 'number' && Number.isFinite(field) ? field : null
}

export function isDatabaseKind(value: unknown): value is DatabaseKind {
  return typeof value === 'string' && (databaseKinds as readonly string[]).includes(value)
}

function readSource(value: unknown): DatabaseStatus['source'] {
  const source = readString(value, 'source')
  return source === 'configured' || source === 'environment' || source === 'default' ? source : null
}

export function isTransitionPhase(value: unknown): value is TransitionPhase {
  return typeof value === 'string' && (transitionPhases as readonly string[]).includes(value)
}

export function parseDatabaseStatus(value: unknown): DatabaseStatus | null {
  const kind = readField(value, 'kind')
  if (!isDatabaseKind(kind)) return null
  const configured = readBoolean(value, 'configured')
  const environmentOverridden = readBoolean(value, 'environment_overridden')
  const writable = readBoolean(value, 'writable')
  const transitionActive = readBoolean(value, 'transition_active')
  if (configured === null || environmentOverridden === null || writable === null || transitionActive === null) {
    return null
  }
  return {
    kind,
    configured,
    environmentOverridden,
    writable,
    transitionActive,
    transition: parseTransitionStatus(readField(value, 'transition')),
    source: readSource(value),
  }
}

export function parseDatabasePreflight(value: unknown): DatabasePreflight | null {
  const kind = readField(value, 'kind')
  if (!isDatabaseKind(kind)) return null
  const targetId = readString(value, 'target_id')
  const empty = readBoolean(value, 'empty')
  const initialized = readBoolean(value, 'initialized')
  const needsBootstrap = readBoolean(value, 'needs_bootstrap')
  const ready = readBoolean(value, 'ready')
  // An unreachable target still answers 200 with ready:false and sanitized
  // blockers; its state fields may be absent. Only a non-ready response may
  // omit them.
  if (ready !== false && (targetId === null || empty === null || initialized === null || needsBootstrap === null)) {
    return null
  }
  const blockers = readField(value, 'blockers')
  return {
    kind,
    targetId: targetId ?? '',
    empty: empty ?? false,
    initialized: initialized ?? false,
    needsBootstrap: needsBootstrap ?? false,
    ready,
    blockers: Array.isArray(blockers) ? blockers.filter((item): item is string => typeof item === 'string') : [],
  }
}

export function parseDatabasePrepare(value: unknown): DatabasePrepare | null {
  const transitionId = readString(value, 'transition_id')
  const target = readString(value, 'target')
  const token = readField(value, 'bootstrap_token')
  const kind = readField(value, 'kind')
  const rawMode = readString(value, 'mode')
  const rawBlockers = readField(value, 'blockers')
  if (!transitionId || !target || (token !== undefined && token !== null && typeof token !== 'string')) {
    return null
  }
  return {
    transitionId,
    target,
    mode: rawMode === 'connect' || rawMode === 'migrate' ? rawMode : null,
    bootstrapToken: typeof token === 'string' && token ? token : null,
    kind: isDatabaseKind(kind) ? kind : null,
    targetId: readString(value, 'target_id'),
    empty: readBoolean(value, 'empty'),
    initialized: readBoolean(value, 'initialized'),
    needsBootstrap: readBoolean(value, 'needs_bootstrap'),
    ready: readBoolean(value, 'ready'),
    blockers: Array.isArray(rawBlockers)
      ? rawBlockers.filter((item): item is string => typeof item === 'string')
      : [],
  }
}

export function parseTransitionStatus(value: unknown): TransitionStatus | null {
  const id = readString(value, 'id')
  const rawPhase = readString(value, 'phase')
  if (!id || !rawPhase) return null
  return {
    id,
    phase: isTransitionPhase(rawPhase) ? rawPhase : 'unknown',
    rawPhase,
    message: readString(value, 'message') ?? '',
    rollbackAttempted: readBoolean(value, 'rollback_attempted') ?? false,
    attempt: readNumber(value, 'attempt') ?? 0,
    updatedAt: readNumber(value, 'updated_at'),
  }
}

// SQLite URLs name a single file inside the gateway data directory, so the
// form asks for the filename only; absolute paths and traversal are rejected
// before the write-only value is sent.
export function sqliteFilename(value: string): string | null {
  const raw = value.startsWith('sqlite://') ? value.slice('sqlite://'.length) : value
  if (!raw || raw.trim() !== raw) return null
  if (raw === '.' || raw === '..' || raw.includes('..')) return null
  if (!/^[A-Za-z0-9._-]+$/.test(raw)) return null
  return raw
}

export function databaseUrlFor(kind: DatabaseKind, value: string): { url: string } | { issue: DraftIssue } {
  if (!value.trim()) return { issue: 'databaseUrlRequired' }
  if (value.trim() !== value || /[\u0000-\u001f\u007f]/.test(value) || /\s/.test(value)) {
    return { issue: 'databaseUrlMalformed' }
  }
  if (kind === 'sqlite') {
    const filename = sqliteFilename(value)
    return filename ? { url: `sqlite://${filename}` } : { issue: 'databaseSqliteFilenameInvalid' }
  }
  let parsed: URL
  try {
    parsed = new URL(value)
  } catch {
    return { issue: 'databaseUrlMalformed' }
  }
  const accepted = kind === 'postgres' ? ['postgres:', 'postgresql:'] : ['mysql:']
  if (!accepted.includes(parsed.protocol)) return { issue: 'databaseUrlScheme' }
  if (!parsed.hostname) return { issue: 'databaseUrlMalformed' }
  return { url: value }
}

export function migrationSelectable(source: DatabaseKind, target: DatabaseKind): boolean {
  return source === 'sqlite' && target === 'postgres'
}

export function selectableModes(source: DatabaseKind, target: DatabaseKind): DatabaseMode[] {
  return migrationSelectable(source, target) ? ['connect', 'migrate'] : ['connect']
}

export type TargetDraft = { kind: DatabaseKind; mode: DatabaseMode; value: string }
export type TargetValidation =
  | { ok: true; url: string; mode: DatabaseMode }
  | { ok: false; issue: DraftIssue }

export function validateDatabaseTarget(status: DatabaseStatus, draft: TargetDraft): TargetValidation {
  if (status.transitionActive) return { ok: false, issue: 'databaseTransitionBusy' }
  if (!status.writable) return { ok: false, issue: 'databaseReadOnly' }
  const url = databaseUrlFor(draft.kind, draft.value)
  if ('issue' in url) return { ok: false, issue: url.issue }
  if (draft.mode === 'migrate' && !migrationSelectable(status.kind, draft.kind)) {
    return { ok: false, issue: 'databaseMigrationUnavailable' }
  }
  return { ok: true, url: url.url, mode: draft.mode }
}

export function databaseTargetRequest(kind: DatabaseKind, url: string, mode: DatabaseMode) {
  return { kind, url, mode }
}

export function databaseSwitchRequest(transitionId: string, bootstrapSaved: boolean) {
  return { transition_id: transitionId, confirm: true as const, bootstrap_saved: bootstrapSaved }
}

export const transitionPolling = {
  initialDelayMs: 1000,
  maxDelayMs: 8000,
  timeoutMs: 5 * 60 * 1000,
} as const

export function transitionPollDelay(attempt: number): number {
  const exponent = Math.max(0, Math.min(attempt, 6))
  return Math.min(transitionPolling.initialDelayMs * 2 ** exponent, transitionPolling.maxDelayMs)
}

export type TransitionOutcome = 'active' | 'complete' | 'rolled-back' | 'stopped' | 'unknown' | 'timeout'

export function isTerminalPhase(phase: ObservedPhase): boolean {
  return phase === 'complete' || phase === 'failed' || phase === 'failed_stopped' || phase === 'unknown'
}

export function phaseOutcome(phase: ObservedPhase): TransitionOutcome {
  // Only the exact success phase is a success; an unknown or wrong phase can
  // never be read as completion by accident.
  if (phase === 'complete') return 'complete'
  if (phase === 'failed') return 'rolled-back'
  if (phase === 'failed_stopped') return 'stopped'
  if (phase === 'unknown') return 'unknown'
  return 'active'
}

export type TransitionTracker = {
  id: string
  status: TransitionStatus | null
  failures: number
  error: string
  startedAt: number
}

export function startTransitionTracking(id: string, now: number): TransitionTracker {
  return { id, status: null, failures: 0, error: '', startedAt: now }
}

export type TransitionObservation = { status: TransitionStatus | null; error?: string }

export function applyTransitionPoll(
  tracker: TransitionTracker,
  observation: TransitionObservation,
): TransitionTracker {
  const status = observation.status
  if (status) {
    // A response for another transition is stale: never let it report our
    // switch as complete or failed.
    if (status.id !== tracker.id) return tracker
    return { ...tracker, status, failures: 0, error: '' }
  }
  return {
    ...tracker,
    failures: tracker.failures + 1,
    error: observation.error ?? '',
  }
}

// A hard reload is allowed only when the gateway confirmed a terminal state
// that is safe to serve from; a timeout or stopped gateway must stay visible.
export function shouldReload(outcome: TransitionOutcome): boolean {
  return outcome === 'complete' || outcome === 'rolled-back'
}

export function transitionOutcome(tracker: TransitionTracker, now: number): TransitionOutcome {
  const phase = tracker.status?.phase
  if (phase) {
    const outcome = phaseOutcome(phase)
    if (outcome !== 'active') return outcome
  }
  // A timeout is an unconfirmed state, never an assumed success; terminal
  // backend phases are handled above without any time bound.
  return now - tracker.startedAt >= transitionPolling.timeoutMs ? 'timeout' : 'active'
}

export function retryTransitionTracking(tracker: TransitionTracker, now: number): TransitionTracker {
  return { ...tracker, failures: 0, error: '', startedAt: now }
}

export function transitionStillRunning(tracker: TransitionTracker, now: number): boolean {
  return transitionOutcome(tracker, now) === 'active'
}

export const transitionStorageKey = 'sepia.database-transition.v1'
export const transitionEventName = 'sepia-db-transition'

export function readTransitionId(storage: Pick<Storage, 'getItem'>): string | null {
  try {
    const id = storage.getItem(transitionStorageKey)
    return id ? id.trim() || null : null
  } catch {
    return null
  }
}

export function rememberTransition(storage: Pick<Storage, 'setItem'>, id: string): void {
  const trimmed = id.trim()
  if (!trimmed) return
  try {
    storage.setItem(transitionStorageKey, trimmed)
  } catch {
    // Storage can be unavailable; observation still works for this tab.
  }
}

export function forgetTransition(storage: Pick<Storage, 'removeItem'>): void {
  try {
    storage.removeItem(transitionStorageKey)
  } catch {}
}

export function databaseStatusPath() {
  return '/api/v1/database'
}

export function databaseTestPath() {
  return '/api/v1/database/test'
}

export function databasePreparePath() {
  return '/api/v1/database/prepare'
}

export function databaseSwitchPath() {
  return '/api/v1/database'
}

export function databaseTransitionPath(id: string) {
  return `/api/v1/database-transition/${encodeURIComponent(id)}`
}

export function parseSwitchAccepted(value: unknown, fallbackId: string): { transitionId: string; phase: TransitionPhase | null } {
  const id = readString(value, 'transition_id')
  const rawPhase = readString(value, 'phase')
  return {
    transitionId: id || fallbackId,
    phase: rawPhase && isTransitionPhase(rawPhase) ? rawPhase : null,
  }
}
