import assert from 'node:assert/strict'
import test from 'node:test'

import {
  followUpdate, formatVersion, parseUpdateStatus, restartFinished, resumedUpdatePhase,
  updateActionEnabled, updateButtonLabel, updatePercent,
} from './self-update.ts'

const labels = { check: 'Check for updates', checking: 'Checking…', apply: 'Update now', applying: 'Downloading…', restarting: 'Restarting…' }
const check = (overrides = {}) => ({
  current_version: '0.1.0', latest_version: '0.2.0', update_available: true,
  release_notes: 'notes', published_at: null, release_url: 'https://example.test', platform_supported: true,
  ...overrides,
})
const status = (overrides = {}) => ({
  phase: 'downloading', version: '0.2.0', downloaded_bytes: 0, total_bytes: null, error: null,
  ...overrides,
})

test('formatVersion prefixes a real version and dashes an empty one', () => {
  assert.equal(formatVersion('0.1.0'), 'v0.1.0')
  assert.equal(formatVersion(''), '—')
})

test('updateButtonLabel follows the phase, then the check result', () => {
  assert.equal(updateButtonLabel('checking', check(), labels), 'Checking…')
  assert.equal(updateButtonLabel('applying', check(), labels), 'Downloading…')
  assert.equal(updateButtonLabel('restarting', check(), labels), 'Restarting…')
  assert.equal(updateButtonLabel('idle', check(), labels), 'Update now')
  assert.equal(updateButtonLabel('idle', check({ update_available: false }), labels), 'Check for updates')
  assert.equal(updateButtonLabel('idle', null, labels), 'Check for updates')
})

test('updateActionEnabled allows idle checks, re-checks when up to date, and supported updates only', () => {
  assert.equal(updateActionEnabled('idle', null), true)
  assert.equal(updateActionEnabled('idle', check()), true)
  assert.equal(updateActionEnabled('idle', check({ update_available: false })), true)
  assert.equal(updateActionEnabled('idle', check({ platform_supported: false })), false)
  assert.equal(updateActionEnabled('checking', null), false)
  assert.equal(updateActionEnabled('applying', check()), false)
  assert.equal(updateActionEnabled('restarting', check()), false)
})

test('restartFinished needs two real, different versions', () => {
  assert.equal(restartFinished('0.1.0', '0.2.0'), true)
  assert.equal(restartFinished('0.1.0', '0.1.0'), false)
  assert.equal(restartFinished('', '0.2.0'), false)
  assert.equal(restartFinished('0.1.0', ''), false)
})

test('parseUpdateStatus reads the gateway snapshot and falls back to idle for anything else', () => {
  assert.deepEqual(
    parseUpdateStatus({
      phase: 'downloading', version: '0.2.0', downloaded_bytes: 8_400_000, total_bytes: 20_000_000, error: null,
    }),
    status({ downloaded_bytes: 8_400_000, total_bytes: 20_000_000 }),
  )
  assert.deepEqual(parseUpdateStatus(null), status({ phase: 'idle', version: null }))
  // A phase this console does not know is not followed.
  assert.equal(parseUpdateStatus(status({ phase: 'paused' })).phase, 'idle')
  // A missing size is unknown progress, never a fabricated total.
  assert.equal(parseUpdateStatus({ phase: 'downloading', downloaded_bytes: 12 }).total_bytes, null)
})

test('updatePercent is the whole share of a known size and unknown without one', () => {
  assert.equal(updatePercent(status({ downloaded_bytes: 8_400_000, total_bytes: 20_000_000 })), 42)
  assert.equal(updatePercent(status({ downloaded_bytes: 20_000_000, total_bytes: 20_000_000 })), 100)
  // A chunk reported past the announced size still reads as complete.
  assert.equal(updatePercent(status({ downloaded_bytes: 21_000_000, total_bytes: 20_000_000 })), 100)
  assert.equal(updatePercent(status({ downloaded_bytes: 5, total_bytes: null })), null)
  assert.equal(updatePercent(status({ downloaded_bytes: 5, total_bytes: 0 })), null)
})

test('resumedUpdatePhase keeps following a job the page found already running', () => {
  assert.equal(resumedUpdatePhase(status({ phase: 'downloading' })), 'applying')
  assert.equal(resumedUpdatePhase(status({ phase: 'verifying' })), 'applying')
  assert.equal(resumedUpdatePhase(status({ phase: 'restarting' })), 'restarting')
  assert.equal(resumedUpdatePhase(status({ phase: 'failed', error: 'boom' })), 'idle')
  assert.equal(resumedUpdatePhase(status({ phase: 'idle' })), 'idle')
})

// Drives followUpdate over scripted ticks: each entry is one read of the
// gateway. `null` means the status request failed (gateway unreachable).
function ticks(entries) {
  let clock = 0
  let calls = 0
  const seen = []
  const result = followUpdate('0.1.0', async () => {
    const entry = entries[Math.min(calls, entries.length - 1)]
    calls += 1
    return entry
  }, {
    sleep: async (ms) => { clock += ms },
    now: () => clock,
    intervalMs: 1000,
    restartTimeoutMs: 5000,
    onStatus: (value) => seen.push(value.phase),
  })
  return { result, clock: () => clock, calls: () => calls, seen: () => seen }
}

test('followUpdate waits out a long download, then reports the restarted gateway', async () => {
  const downloading = { status: status(), version: '0.1.0' }
  const run = ticks([
    downloading, downloading, downloading, downloading, downloading, downloading,
    { status: status({ phase: 'restarting', downloaded_bytes: 20_000_000, total_bytes: 20_000_000 }), version: '0.1.0' },
    { status: null, version: '' },
    { status: null, version: '0.2.0' },
  ])
  const outcome = await run.result
  assert.deepEqual(outcome, { kind: 'restarted' })
  // Six downloading ticks already outrun the restart timeout; only the
  // restart itself is bounded.
  assert.ok(run.clock() > 5000)
  // Nine reads: the last scripted one carries the new version.
  assert.equal(run.calls(), 9)
  assert.deepEqual(run.seen(), [
    'downloading', 'downloading', 'downloading', 'downloading', 'downloading', 'downloading', 'restarting',
  ])
})

test('followUpdate reports a failed download at once', async () => {
  const run = ticks([
    { status: status(), version: '0.1.0' },
    { status: status({ phase: 'failed', error: 'update download stalled' }), version: '0.1.0' },
  ])
  assert.deepEqual(await run.result, { kind: 'failed', error: 'update download stalled' })
  assert.equal(run.calls(), 2)
})

test('followUpdate gives up only when the restart or an unreachable gateway exceeds the timeout', async () => {
  const run = ticks([{ status: null, version: '' }])
  assert.deepEqual(await run.result, { kind: 'timeout' })
  assert.ok(run.clock() >= 5000)
})

test('followUpdate tolerates reads that fail while the gateway restarts', async () => {
  const run = ticks([
    { status: status({ phase: 'restarting' }), version: '0.1.0' },
    { status: null, version: '' },
    { status: null, version: '' },
    { status: null, version: '0.2.0' },
  ])
  assert.deepEqual(await run.result, { kind: 'restarted' })
})
