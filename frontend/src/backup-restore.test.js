import assert from 'node:assert/strict'
import { test } from 'node:test'

const { parseRestoreState, restorePhaseKey, restorePollDelay, uploadArchive, UPLOAD_CHUNK_BYTES } = await import('./backup-restore.ts')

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
