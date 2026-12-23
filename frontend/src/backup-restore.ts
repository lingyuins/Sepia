import type { TranslationKey } from './i18n'

// Restoring a backup from the console. The upload is chunked so an archive of
// any size passes the gateway's request-body cap, and progress is read from a
// record that survives the restart the restore ends with.

export type RestoreState = {
  id: string
  phase: 'draining' | 'importing' | 'starting' | 'complete' | 'failed' | string
  message: string
  backup_id: string
  started_at: number
  updated_at: number
  tables_done: number
  tables_total: number
}

export const UPLOAD_CHUNK_BYTES = 4 * 1024 * 1024
// The gateway's request-body cap can be configured below one chunk; the same
// range is then resent in pieces no smaller than this.
export const MIN_UPLOAD_CHUNK_BYTES = 256 * 1024
export const MAX_UPLOAD_BYTES = 64 * 1024 ** 3
export const RESTORE_TIMEOUT_MS = 180_000

// Chunks are raw archive bytes, so a recovery upload (no administrator yet)
// carries its bootstrap token in this header; its JSON requests carry the
// token as a field.
export const BOOTSTRAP_TOKEN_HEADER = 'x-sepia-bootstrap-token'

export const restoreStatusPath = (restoreId: string) => `/api/v1/backups/restore/${encodeURIComponent(restoreId)}`
export const restoreStartPath = (backupId: string) => `/api/v1/backups/${encodeURIComponent(backupId)}/restore`

function number(value: unknown, key: string): number {
  const field = value !== null && typeof value === 'object' ? (value as Record<string, unknown>)[key] : undefined
  return typeof field === 'number' && Number.isFinite(field) ? field : 0
}

export function parseRestoreState(raw: unknown): RestoreState | null {
  if (raw === null || typeof raw !== 'object') return null
  const record = raw as Record<string, unknown>
  const id = typeof record.id === 'string' ? record.id : ''
  const phase = typeof record.phase === 'string' ? record.phase : ''
  if (id.length !== 32 || !phase) return null
  return {
    id,
    phase,
    message: typeof record.message === 'string' ? record.message : '',
    backup_id: typeof record.backup_id === 'string' ? record.backup_id : '',
    started_at: number(record, 'started_at'),
    updated_at: number(record, 'updated_at'),
    tables_done: number(record, 'tables_done'),
    tables_total: number(record, 'tables_total'),
  }
}

export const restorePhaseKeys: Record<string, TranslationKey> = {
  draining: 'backupRestoreDraining',
  importing: 'backupRestoreImporting',
  starting: 'backupRestoreStarting',
  complete: 'backupRestoreComplete',
  failed: 'backupRestoreFailedPhase',
}

export function restorePhaseKey(phase: string): TranslationKey {
  return restorePhaseKeys[phase] ?? 'backupRestoreWaiting'
}

// How long to wait before reading the restore record again.
export function restorePollDelay(phase: string): number {
  return phase === 'draining' || phase === 'importing' ? 1000 : 1500
}

/** Slices `file` into gateway-sized chunks and uploads them in order. */
export function uploadArchive(
  file: { size: number; slice(start?: number, end?: number): Blob },
  send: (path: string, init: RequestInit) => Promise<unknown>,
  onProgress?: (done: number, total: number) => void,
): Promise<string> {
  const begun = send('/api/v1/backups/import/begin', { method: 'POST', body: JSON.stringify({ total_bytes: file.size }) })
  return begun.then(async (raw) => {
    const uploadId = (raw as { upload_id?: unknown }).upload_id
    if (typeof uploadId !== 'string' || uploadId.length !== 32) throw new Error('gateway did not start the upload')
    let offset = 0
    let chunkBytes = UPLOAD_CHUNK_BYTES
    while (offset < file.size) {
      const end = Math.min(file.size, offset + chunkBytes)
      let response: { bytes?: unknown }
      try {
        response = (await send(
          `/api/v1/backups/import/chunk?upload_id=${encodeURIComponent(uploadId)}&offset=${offset}`,
          { method: 'POST', headers: { 'content-type': 'application/octet-stream' }, body: file.slice(offset, end) },
        )) as { bytes?: unknown }
      } catch (cause) {
        const tooLarge = cause instanceof Error && 'status' in cause && cause.status === 413
        if (tooLarge && chunkBytes > MIN_UPLOAD_CHUNK_BYTES) {
          chunkBytes = Math.max(MIN_UPLOAD_CHUNK_BYTES, chunkBytes / 2)
          continue
        }
        throw cause
      }
      if (response.bytes !== end) throw new Error('backup upload offset mismatch')
      offset = end
      onProgress?.(offset, file.size)
    }
    return uploadId
  })
}

/**
 * Adds the caller of a recovery upload to one import request; see `BOOTSTRAP_TOKEN_HEADER`.
 * The headers stay a plain object: the API client merges them by spreading.
 */
export function withBootstrapToken(init: RequestInit, token: string): RequestInit {
  if (init.body instanceof Blob) {
    return {
      ...init,
      headers: { ...Object.fromEntries(new Headers(init.headers)), [BOOTSTRAP_TOKEN_HEADER]: token },
    }
  }
  return { ...init, body: JSON.stringify({ ...JSON.parse(String(init.body)), token }) }
}

