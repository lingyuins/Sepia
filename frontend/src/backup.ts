import type { TranslationKey } from './i18n'

// Backup and remote-replication state lives outside the workspace snapshot:
// the recovery phrase and the S3 secret are never echoed by the gateway.

export type BackupIssue =
  | 'backupTimeInvalid'
  | 'backupRetentionInvalid'
  | 'backupCapInvalid'
  | 'backupRecoveryTooShort'
  | 'backupRecoveryMismatch'
  | 'backupRemoteInvalid'

export type BackupConfig = {
  enabled: boolean
  daily_time: string
  include_bodies: boolean
  keep_daily: number
  keep_weekly: number
  keep_monthly: number
  max_bytes: number
}

export type BackupRecord = {
  id: string
  created_at: string
  bytes: number
  sha256: string
  include_bodies: boolean
  verified: boolean
  remote: 'not_configured' | 'pending' | 'uploaded' | 'failed' | string
  remote_attempts: number
  error: string
}

export type BackupSchedule = { last_success_date: string; last_attempt_date: string; attempts: number; last_error: string }
export type BackupRemote = { configured: boolean; endpoint: string; bucket: string; region: string; prefix: string }
export type BackupStatus = {
  configured: boolean
  config: BackupConfig
  schedule: BackupSchedule
  remote: BackupRemote
  backups: BackupRecord[]
}

export type BackupScheduleDraft = {
  enabled: boolean
  dailyTime: string
  includeBodies: boolean
  keepDaily: string
  keepWeekly: string
  keepMonthly: string
  capGiB: string
}

export type RemoteDraft = { endpoint: string; bucket: string; region: string; accessKey: string; secretKey: string; prefix: string }

export const backupPath = () => '/api/v1/backups'
export const backupDownloadPath = (id: string) => `${backupPath()}/${encodeURIComponent(id)}/download`
export const backupActionPath = (id: string, action: 'verify' | 'restore-check') => `${backupPath()}/${encodeURIComponent(id)}/${action}`

const GIB = 1024 * 1024 * 1024

// Every wire field is read through one object guard: an unparseable or missing
// object yields the caller's default instead of a fabricated shape.
function fields(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {}
}
function record(value: unknown, key: string, fallback: number): number {
  const field = fields(value)[key]
  return typeof field === 'number' && Number.isFinite(field) ? field : fallback
}
function text(value: unknown, key: string): string {
  const field = fields(value)[key]
  return typeof field === 'string' ? field : ''
}
function flag(value: unknown, key: string, fallback = false): boolean {
  const field = fields(value)[key]
  return typeof field === 'boolean' ? field : fallback
}

export function parseBackupConfig(raw: unknown): BackupConfig {
  return {
    enabled: flag(raw, 'enabled'),
    daily_time: text(raw, 'daily_time') || '02:00',
    include_bodies: flag(raw, 'include_bodies', true),
    keep_daily: record(raw, 'keep_daily', 7),
    keep_weekly: record(raw, 'keep_weekly', 4),
    keep_monthly: record(raw, 'keep_monthly', 12),
    max_bytes: record(raw, 'max_bytes', 10 * GIB),
  }
}

export function parseBackupRecord(raw: unknown): BackupRecord | null {
  const id = text(raw, 'id')
  if (!id) return null
  return {
    id,
    created_at: text(raw, 'created_at'),
    bytes: record(raw, 'bytes', 0),
    sha256: text(raw, 'sha256'),
    include_bodies: flag(raw, 'include_bodies'),
    verified: flag(raw, 'verified'),
    remote: text(raw, 'remote') || 'not_configured',
    remote_attempts: record(raw, 'remote_attempts', 0),
    error: text(raw, 'error'),
  }
}

export function parseBackupStatus(raw: unknown): BackupStatus {
  const schedule = fields(fields(raw).schedule)
  const remote = fields(fields(raw).remote)
  const listed = fields(raw).backups
  const backups: BackupRecord[] = []
  if (Array.isArray(listed)) {
    for (const item of listed) {
      const parsed = parseBackupRecord(item)
      if (parsed) backups.push(parsed)
    }
  }
  backups.sort((a, b) => b.created_at.localeCompare(a.created_at))
  return {
    configured: flag(raw, 'configured'),
    config: parseBackupConfig(fields(raw).config),
    schedule: {
      last_success_date: text(schedule, 'last_success_date'),
      last_attempt_date: text(schedule, 'last_attempt_date'),
      attempts: record(schedule, 'attempts', 0),
      last_error: text(schedule, 'last_error'),
    },
    remote: {
      configured: flag(remote, 'configured'),
      endpoint: text(remote, 'endpoint'),
      bucket: text(remote, 'bucket'),
      region: text(remote, 'region'),
      prefix: text(remote, 'prefix'),
    },
    backups,
  }
}

export function scheduleDraft(config: BackupConfig): BackupScheduleDraft {
  return {
    enabled: config.enabled,
    dailyTime: config.daily_time,
    includeBodies: config.include_bodies,
    keepDaily: String(config.keep_daily),
    keepWeekly: String(config.keep_weekly),
    keepMonthly: String(config.keep_monthly),
    capGiB: String(Math.max(1, Math.round(config.max_bytes / GIB))),
  }
}

// `null` for anything but a whole number: a blank or negative field must be
// reported here, never sent as a value the gateway can only reject.
const wholeNumber = (value: string) => /^\d+$/.test(value.trim()) ? Number(value.trim()) : null

export function backupConfigRequest(
  draft: BackupScheduleDraft,
): { request: BackupConfig } | { issue: BackupIssue } {
  const time = draft.dailyTime.trim()
  if (!/^([01]\d|2[0-3]):[0-5]\d$/.test(time)) return { issue: 'backupTimeInvalid' }
  const keepDaily = wholeNumber(draft.keepDaily)
  const keepWeekly = wholeNumber(draft.keepWeekly)
  const keepMonthly = wholeNumber(draft.keepMonthly)
  if (
    keepDaily === null || keepDaily > 366 ||
    keepWeekly === null || keepWeekly > 104 ||
    keepMonthly === null || keepMonthly > 120
  ) {
    return { issue: 'backupRetentionInvalid' }
  }
  const capGiB = wholeNumber(draft.capGiB)
  if (capGiB === null || capGiB < 1 || capGiB > 1024) return { issue: 'backupCapInvalid' }
  return {
    request: {
      enabled: draft.enabled,
      daily_time: time,
      include_bodies: draft.includeBodies,
      keep_daily: keepDaily,
      keep_weekly: keepWeekly,
      keep_monthly: keepMonthly,
      max_bytes: capGiB * GIB,
    },
  }
}

export function remoteDraft(remote: BackupRemote): RemoteDraft {
  return {
    endpoint: remote.configured ? remote.endpoint : '',
    bucket: remote.configured ? remote.bucket : '',
    region: remote.configured ? remote.region : '',
    accessKey: '',
    secretKey: '',
    prefix: remote.configured ? remote.prefix : '',
  }
}

// The gateway never echoes either credential, so on a configured destination
// a blank access key or secret keeps the stored one; on a new destination
// every field is required.
export function validateRemoteDraft(draft: RemoteDraft, configured: boolean): BackupIssue | null {
  let origin: URL | null = null
  try {
    origin = draft.endpoint.trim() ? new URL(draft.endpoint.trim()) : null
  } catch {
    origin = null
  }
  const loopback = (host: string) => host === 'localhost' || host === '127.0.0.1' || host === '[::1]'
  if (
    !origin ||
    !(origin.protocol === 'https:' || (origin.protocol === 'http:' && loopback(origin.hostname))) ||
    !(origin.pathname === '/' || origin.pathname === '') ||
    origin.username ||
    origin.password ||
    origin.search ||
    origin.hash
  ) {
    return 'backupRemoteInvalid'
  }
  if (
    !draft.bucket.trim() ||
    !draft.region.trim() ||
    (!draft.accessKey.trim() && !configured) ||
    (!draft.secretKey.trim() && !configured) ||
    draft.prefix.split('/').some((part) => part === '..' || part === '.')
  ) {
    return 'backupRemoteInvalid'
  }
  return null
}

export function remoteRequest(draft: RemoteDraft) {
  const secretKey = draft.secretKey.trim()
  return {
    endpoint: draft.endpoint.trim(),
    bucket: draft.bucket.trim(),
    region: draft.region.trim(),
    access_key: draft.accessKey.trim(),
    // The gateway treats an empty credential as "keep the stored one".
    secret_key: secretKey,
    prefix: draft.prefix.trim(),
  }
}

export const remoteStateKeys: Record<string, TranslationKey> = {
  not_configured: 'backupRemoteLocal',
  pending: 'backupRemotePending',
  uploaded: 'backupRemoteUploaded',
  failed: 'backupRemoteFailed',
}

export function remoteStateKey(record: BackupRecord): TranslationKey {
  return remoteStateKeys[record.remote] ?? 'backupRemoteLocal'
}

export function canDeleteBackup(record: BackupRecord, records: BackupRecord[]): boolean {
  const verified = records.filter((item) => item.verified)
  return !(record.verified && verified.length <= 2)
}

export function formatBackupSize(bytes: number, locale: string): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  const index = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)))
  const value = bytes / 1024 ** index
  return `${value.toLocaleString(locale, { maximumFractionDigits: index === 0 ? 0 : 1 })} ${units[index]}`
}

export function recoveryPhraseIssue(phrase: string, confirmation: string): BackupIssue | null {
  if (phrase.length < 12) return 'backupRecoveryTooShort'
  if (phrase !== confirmation) return 'backupRecoveryMismatch'
  return null
}
