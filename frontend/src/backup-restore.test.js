import assert from 'node:assert/strict'
import { test } from 'node:test'

const { ApiError } = await import('./api.ts')
const {
  BOOTSTRAP_TOKEN_HEADER,
  MIN_UPLOAD_CHUNK_BYTES,
  parseRestoreState,
  restorePhaseKey,
  restorePollDelay,
  uploadArchive,
  UPLOAD_CHUNK_BYTES,
  withBootstrapToken,
} = await import('./backup-restore.ts')

test('restore state parsing accepts the gateway record and rejects anything else', () => {
  const id = 'a'.repeat(32)
  const state = parseRestoreState({ id, phase: 'importing', message: 'copying', backup_id: 'b', started_at: 1, updated_at: 2, tables_done: 3, tables_total: 40 })
  assert.deepEqual(state, { id, phase: 'importing', message: 'copying', backup_id: 'b', started_at: 1, updated_at: 2, tables_done: 3, tables_total: 40 })
  assert.equal(parseRestoreState({ id, phase: 'draining' })?.tables_total, 0)
  assert.equal(parseRestoreState({ id: 'short', phase: 'draining' }), null)
  assert.equal(parseRestoreState({ id }), null)
  assert.equal(parseRestoreState('draining'), null)
  assert.equal(parseRestoreState(null), null)
})

test('every restore phase has a label and a poll delay', () => {
  assert.equal(restorePhaseKey('draining'), 'backupRestoreDraining')
  assert.equal(restorePhaseKey('importing'), 'backupRestoreImporting')
  assert.equal(restorePhaseKey('starting'), 'backupRestoreStarting')
  assert.equal(restorePhaseKey('complete'), 'backupRestoreComplete')
  assert.equal(restorePhaseKey('failed'), 'backupRestoreFailedPhase')
  assert.equal(restorePhaseKey('unknown-phase'), 'backupRestoreWaiting')
  assert.equal(restorePollDelay('importing'), 1000)
  assert.equal(restorePollDelay('starting'), 1500)
})

test('an archive is uploaded in order, in gateway-sized chunks, at the running offset', async () => {
  const total = UPLOAD_CHUNK_BYTES * 2 + 1024
  const file = new Blob([new Uint8Array(total)])
  const calls = []
  const send = async (path, init) => {
    if (path.endsWith('/import/begin')) {
      calls.push({ path, offset: -1, bytes: JSON.parse(String(init.body)).total_bytes, type: undefined })
      return { upload_id: 'u'.repeat(32) }
    }
    const offset = Number(new URL(path, 'http://gateway').searchParams.get('offset'))
    const body = init.body
    calls.push({ path, offset, bytes: body.size, type: init.headers['content-type'] })
    return { bytes: offset + body.size }
  }
  const progress = []
  const uploadId = await uploadArchive(file, send, (done, size) => progress.push([done, size]))
  assert.equal(uploadId, 'u'.repeat(32))
  assert.deepEqual(
    calls.map((call) => [call.offset, call.bytes, call.type]),
    [
      [-1, total, undefined],
      [0, UPLOAD_CHUNK_BYTES, 'application/octet-stream'],
      [UPLOAD_CHUNK_BYTES, UPLOAD_CHUNK_BYTES, 'application/octet-stream'],
      [UPLOAD_CHUNK_BYTES * 2, 1024, 'application/octet-stream'],
    ],
  )
  assert.deepEqual(progress, [
    [UPLOAD_CHUNK_BYTES, total],
    [UPLOAD_CHUNK_BYTES * 2, total],
    [total, total],
  ])
})

test('an upload that loses its offset stops instead of corrupting the archive', async () => {
  const file = new Blob([new Uint8Array(UPLOAD_CHUNK_BYTES + 10)])
  const send = async (path) => (path.endsWith('/import/begin') ? { upload_id: 'u'.repeat(32) } : { bytes: 7 })
  await assert.rejects(() => uploadArchive(file, send), /offset mismatch/)
  const refusing = async () => ({ message: 'administrator role required' })
  await assert.rejects(() => uploadArchive(file, refusing), /did not start/)
})

test('a recovery upload carries the bootstrap token on every import request', () => {
  const chunk = withBootstrapToken(
    { method: 'POST', headers: { 'content-type': 'application/octet-stream' }, body: new Blob([new Uint8Array(3)]) },
    'sepia_bootstrap_token',
  )
  // Raw chunk bytes keep their content type and gain the token as a header.
  // The API client merges headers by spreading, so they must survive that.
  assert.ok(chunk.body instanceof Blob)
  assert.deepEqual({ ...chunk.headers }, {
    'content-type': 'application/octet-stream',
    [BOOTSTRAP_TOKEN_HEADER]: 'sepia_bootstrap_token',
  })
  const tokenFirst = withBootstrapToken(
    { method: 'POST', headers: new Headers({ 'x-other': 'kept' }), body: new Blob([new Uint8Array(1)]) },
    'sepia_bootstrap_token',
  )
  assert.deepEqual({ ...tokenFirst.headers }, { 'x-other': 'kept', [BOOTSTRAP_TOKEN_HEADER]: 'sepia_bootstrap_token' })
  // A JSON request keeps the token beside its other fields.
  const begun = withBootstrapToken({ method: 'POST', body: JSON.stringify({ total_bytes: 3 }) }, 'sepia_bootstrap_token')
  assert.deepEqual(JSON.parse(String(begun.body)), { total_bytes: 3, token: 'sepia_bootstrap_token' })
})

test('a chunk larger than the gateway accepts is resent in smaller pieces', async () => {
  const file = new Blob([new Uint8Array(UPLOAD_CHUNK_BYTES + 1024)])
  const sizes = []
  const send = async (path, init) => {
    if (path.endsWith('/import/begin')) return { upload_id: 'u'.repeat(32) }
    const offset = Number(new URL(path, 'http://gateway').searchParams.get('offset'))
    sizes.push(init.body.size)
    if (init.body.size > 1024 * 1024) throw new ApiError('Request failed (413)', 413)
    return { bytes: offset + init.body.size }
  }
  assert.equal(await uploadArchive(file, send), 'u'.repeat(32))
  assert.deepEqual(sizes, [
    UPLOAD_CHUNK_BYTES,
    2 * 1024 * 1024,
    1024 * 1024,
    1024 * 1024,
    1024 * 1024,
    1024 * 1024,
    1024,
  ])

  // A gateway that refuses even the smallest piece is reported, not retried forever.
  const attempts = []
  const refusing = async (path, init) => {
    if (path.endsWith('/import/begin')) return { upload_id: 'u'.repeat(32) }
    attempts.push(init.body.size)
    throw new ApiError('Request failed (413)', 413)
  }
  await assert.rejects(() => uploadArchive(file, refusing), /413/)
  assert.equal(Math.min(...attempts), MIN_UPLOAD_CHUNK_BYTES)
})
