import assert from 'node:assert/strict'
import test from 'node:test'

import {
  applyTransitionPoll,
  databaseUrlFor,
  forgetTransition,
  isTerminalPhase,
  migrationSelectable,
  parseDatabasePrepare,
  parseDatabaseStatus,
  parseDatabasePreflight,
  parseSwitchAccepted,
  parseTransitionStatus,
  phaseOutcome,
  rememberTransition,
  retryTransitionTracking,
  shouldReload,
  selectableModes,
  startTransitionTracking,
  transitionOutcome,
  transitionPollDelay,
  transitionPolling,
  transitionStorageKey,
  validateDatabaseTarget,
} from './db-settings.ts'

const status = {
  kind: 'sqlite',
  configured: true,
  environmentOverridden: false,
  writable: true,
  transitionActive: false,
  transition: null,
}

function draft(overrides) {
  return { kind: 'postgres', mode: 'connect', value: 'postgres://user:pass@db:5432/sepia', ...overrides }
}

function memoryStorage() {
  const values = new Map()
  return {
    getItem: (key) => (values.has(key) ? values.get(key) : null),
    setItem: (key, value) => values.set(key, value),
    removeItem: (key) => values.delete(key),
    entries: () => [...values],
  }
}

test('only the exact complete phase is a successful terminal outcome', () => {
  assert.equal(phaseOutcome('complete'), 'complete')
  assert.equal(phaseOutcome('failed'), 'rolled-back')
  assert.equal(phaseOutcome('failed_stopped'), 'stopped')
  assert.equal(phaseOutcome('unknown'), 'unknown')
  for (const phase of ['prepared', 'draining', 'migrating', 'restarting', 'starting']) {
    assert.equal(phaseOutcome(phase), 'active')
    assert.equal(isTerminalPhase(phase), false)
  }
  assert.equal(isTerminalPhase('complete'), true)
  assert.equal(isTerminalPhase('failed_stopped'), true)
})

test('the console reloads only for a confirmed complete or rolled-back terminal', () => {
  assert.deepEqual(
    ['active', 'complete', 'rolled-back', 'stopped', 'unknown', 'timeout'].map(shouldReload),
    [false, true, true, false, false, false],
  )
})

test('an unrecognized phase is terminal but never success', () => {
  const parsed = parseTransitionStatus({ id: 't1', phase: 'succeeded', message: 'override' })
  assert.equal(parsed.phase, 'unknown')
  assert.equal(parsed.rawPhase, 'succeeded')
  assert.equal(isTerminalPhase(parsed.phase), true)
  assert.equal(transitionOutcome(startTransitionTracking('t1', 0), 0), 'active')
  const tracker = applyTransitionPoll(startTransitionTracking('t1', 0), { status: parsed })
  assert.equal(transitionOutcome(tracker, 0), 'unknown')
  assert.equal(parseTransitionStatus({ id: 't1' }), null)
  assert.equal(parseTransitionStatus({ phase: 'complete' }), null)
})

test('a response for another transition id is ignored instead of adopted', () => {
  const tracker = startTransitionTracking('mine', 0)
  const stale = parseTransitionStatus({ id: 'other', phase: 'complete', rollback_attempted: false })
  assert.deepEqual(applyTransitionPoll(tracker, { status: stale }), tracker)

  const active = parseTransitionStatus({ id: 'mine', phase: 'restarting', rollback_attempted: false })
  const adopted = applyTransitionPoll(tracker, { status: active })
  assert.equal(adopted.status.phase, 'restarting')
  assert.equal(transitionOutcome(adopted, 10), 'active')
})

test('a failed poll keeps the last known phase and can only end in a timeout', () => {
  let tracker = startTransitionTracking('t1', 1000)
  tracker = applyTransitionPoll(tracker, {
    status: parseTransitionStatus({ id: 't1', phase: 'restarting', rollback_attempted: false }),
  })
  tracker = applyTransitionPoll(tracker, { status: null, error: 'gateway unreachable' })
  assert.equal(tracker.failures, 1)
  assert.equal(tracker.status.phase, 'restarting')
  assert.notEqual(transitionOutcome(tracker, 2000), 'complete')
  assert.equal(transitionOutcome(tracker, 1000 + transitionPolling.timeoutMs - 1), 'active')
  assert.equal(transitionOutcome(tracker, 1000 + transitionPolling.timeoutMs), 'timeout')
})

test('timeout is measured from the start only, and retry restarts the window', () => {
  const tracker = startTransitionTracking('t1', 5000)
  assert.equal(transitionOutcome(tracker, 5000 + transitionPolling.timeoutMs - 1), 'active')
  assert.equal(transitionOutcome(tracker, 5000 + transitionPolling.timeoutMs), 'timeout')
  const retried = retryTransitionTracking(tracker, 9000)
  assert.equal(retried.startedAt, 9000)
  assert.equal(retried.failures, 0)
  assert.equal(transitionOutcome(retried, 9000 + transitionPolling.timeoutMs - 1), 'active')
})

test('reconnect delays grow exponentially and never exceed the cap', () => {
  const delays = [0, 1, 2, 3, 6, 40].map(transitionPollDelay)
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 8000, 8000])
  assert.equal(transitionPollDelay(-3), transitionPolling.initialDelayMs)
  assert.ok(delays.every((delay) => delay <= transitionPolling.maxDelayMs))
})

test('migration is selectable only from SQLite to PostgreSQL, MySQL stays connect-only', () => {
  assert.equal(migrationSelectable('sqlite', 'postgres'), true)
  for (const [source, target] of [
    ['sqlite', 'mysql'],
    ['postgres', 'postgres'],
    ['postgres', 'sqlite'],
    ['mysql', 'postgres'],
  ]) {
    assert.equal(migrationSelectable(source, target), false)
  }
  assert.deepEqual(selectableModes('sqlite', 'postgres'), ['connect', 'migrate'])
  assert.deepEqual(selectableModes('sqlite', 'mysql'), ['connect'])
  assert.deepEqual(selectableModes('postgres', 'mysql'), ['connect'])
})

test('target validation rejects malformed URLs and impossible migration selections', () => {
  assert.deepEqual(validateDatabaseTarget(status, draft()), {
    ok: true,
    url: 'postgres://user:pass@db:5432/sepia',
    mode: 'connect',
  })
  assert.deepEqual(validateDatabaseTarget(status, draft({ value: ' mysql://h/db' })), {
    ok: false,
    issue: 'databaseUrlMalformed',
  })
  assert.deepEqual(validateDatabaseTarget(status, draft({ value: 'mysql://h/db' })), {
    ok: false,
    issue: 'databaseUrlScheme',
  })
  assert.deepEqual(validateDatabaseTarget(status, draft({ value: '' })), {
    ok: false,
    issue: 'databaseUrlRequired',
  })
  assert.deepEqual(validateDatabaseTarget(status, { ...draft(), mode: 'migrate' }), {
    ok: true,
    url: 'postgres://user:pass@db:5432/sepia',
    mode: 'migrate',
  })
  assert.deepEqual(validateDatabaseTarget({ ...status, kind: 'postgres' }, { ...draft(), mode: 'migrate' }), {
    ok: false,
    issue: 'databaseMigrationUnavailable',
  })
  assert.deepEqual(validateDatabaseTarget(status, { kind: 'mysql', mode: 'connect', value: 'mysql://user:pass@db:3306/sepia' }), {
    ok: true,
    url: 'mysql://user:pass@db:3306/sepia',
    mode: 'connect',
  })
  assert.deepEqual(validateDatabaseTarget({ ...status, writable: false }, draft()), {
    ok: false,
    issue: 'databaseReadOnly',
  })
  assert.deepEqual(validateDatabaseTarget({ ...status, transitionActive: true }, draft()), {
    ok: false,
    issue: 'databaseTransitionBusy',
  })
})

test('SQLite accepts only a filename that stays inside the data directory', () => {
  assert.deepEqual(databaseUrlFor('sqlite', 'sepia.db'), { url: 'sqlite://sepia.db' })
  assert.deepEqual(databaseUrlFor('sqlite', 'sqlite://sepia.db'), { url: 'sqlite://sepia.db' })
  for (const value of ['../sepia.db', 'sub/sepia.db', 'sqlite:///etc/sepia.db', 'C:\\sepia.db', '..']) {
    assert.deepEqual(databaseUrlFor('sqlite', value), { issue: 'databaseSqliteFilenameInvalid' })
  }
  assert.deepEqual(databaseUrlFor('sqlite', 'spa ce.db'), { issue: 'databaseUrlMalformed' })
})

test('status and preflight parsers read only the declared fields', () => {
  const parsed = parseDatabaseStatus({
    kind: 'postgres',
    configured: true,
    environment_overridden: false,
    writable: true,
    transition_active: true,
    source: 'configured',
    url: 'postgres://user:pass@db:5432/sepia',
    transition: { id: 't1', phase: 'draining', message: '', rollback_attempted: false, attempt: 1 },
  })
  assert.equal(parsed.kind, 'postgres')
  assert.equal(parsed.transitionActive, true)
  assert.equal(parsed.transition.phase, 'draining')
  assert.equal('url' in parsed, false)
  assert.equal(parseDatabaseStatus({ kind: 'oracle' }), null)
  assert.equal(parseDatabaseStatus({ ...status, writable: 'yes' }), null)

  const preflight = parseDatabasePreflight({
    kind: 'postgres',
    target_id: '0123456789abcdef',
    empty: false,
    initialized: true,
    needs_bootstrap: false,
    ready: false,
    blockers: ['target is not empty', 7],
  })
  assert.deepEqual(preflight, {
    kind: 'postgres',
    targetId: '0123456789abcdef',
    empty: false,
    initialized: true,
    needsBootstrap: false,
    ready: false,
    blockers: ['target is not empty'],
  })
  assert.equal(parseDatabasePreflight({ kind: 'mysql', target_id: 'x' }), null)
  assert.deepEqual(
    parseDatabasePreflight({ kind: 'mysql', ready: false, blockers: ['target unreachable'] }),
    {
      kind: 'mysql',
      targetId: '',
      empty: false,
      initialized: false,
      needsBootstrap: false,
      ready: false,
      blockers: ['target unreachable'],
    },
  )
})

test('prepare requires an opaque transition id and target label but keeps the token optional', () => {
  const absent = parseDatabasePrepare({
    transition_id: 'a'.repeat(64),
    target: 'postgres 0123456789abcdef',
    kind: 'postgres',
    target_id: '0123456789abcdef',
    empty: true,
    initialized: false,
    needs_bootstrap: true,
    ready: true,
  })
  assert.equal(absent.bootstrapToken, null)
  assert.equal(absent.target, 'postgres 0123456789abcdef')

  const token = parseDatabasePrepare({ transition_id: 't1', target: 'sqlite x', bootstrap_token: 'sepia_bootstrap_once' })
  assert.equal(token.bootstrapToken, 'sepia_bootstrap_once')
  assert.equal(token.empty, null)

  assert.equal(parseDatabasePrepare({ target: 'sqlite x' }), null)
  assert.equal(parseDatabasePrepare({ transition_id: 't1', target: '' }), null)
  assert.equal(parseDatabasePrepare({ transition_id: 't1', target: 'x', bootstrap_token: 42 }), null)
})

test('an accepted switch response can confirm the prepared transition id', () => {
  assert.deepEqual(parseSwitchAccepted({ transition_id: 't2', phase: 'draining' }, 't1'), {
    transitionId: 't2',
    phase: 'draining',
  })
  assert.deepEqual(parseSwitchAccepted({ phase: 'succeeded' }, 't1'), { transitionId: 't1', phase: null })
  assert.deepEqual(parseSwitchAccepted({}, 't1'), { transitionId: 't1', phase: null })
})

test('session storage persists only the transition id, never a connection URL', () => {
  const storage = memoryStorage()
  rememberTransition(storage, '   ')
  assert.deepEqual(storage.entries(), [])
  rememberTransition(storage, ' transition-1 ')
  assert.deepEqual(storage.entries(), [[transitionStorageKey, 'transition-1']])
  assert.equal(storage.getItem(transitionStorageKey), 'transition-1')
  assert.equal(JSON.stringify(storage.entries()).includes('postgres://'), false)
  forgetTransition(storage)
  assert.deepEqual(storage.entries(), [])
})
