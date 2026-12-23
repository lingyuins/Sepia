import assert from 'node:assert/strict'
import { test } from 'node:test'

const {
  backupConfigRequest,
  canDeleteBackup,
  formatBackupSize,
  parseBackupStatus,
  recoveryPhraseIssue,
  remoteRequest,
  remoteStateKey,
  scheduleDraft,
  validateRemoteDraft,
} = await import('./backup.ts')

const draft = (overrides = {}) => ({
  enabled: true,
  dailyTime: '02:00',
  includeBodies: false,
  keepDaily: '7',
  keepWeekly: '4',
  keepMonthly: '12',
  capGiB: '10',
  ...overrides,
})

test('schedule draft serializes to the gateway wire shape', () => {
  const parsed = parseBackupStatus({
    config: { enabled: true, daily_time: '03:30', include_bodies: true, keep_daily: 14, keep_weekly: 8, keep_monthly: 24, max_bytes: 5 * 1024 ** 3 },
  })
  assert.deepEqual(scheduleDraft(parsed.config), {
    enabled: true,
    dailyTime: '03:30',
    includeBodies: true,
    keepDaily: '14',
    keepWeekly: '8',
    keepMonthly: '24',
    capGiB: '5',
  })
  assert.deepEqual(backupConfigRequest(draft({ dailyTime: ' 02:00 ' })), {
    request: { enabled: true, daily_time: '02:00', include_bodies: false, keep_daily: 7, keep_weekly: 4, keep_monthly: 12, max_bytes: 10 * 1024 ** 3 },
  })
})

test('schedule draft rejects impossible time, retention and capacity', () => {
  assert.deepEqual(backupConfigRequest(draft({ dailyTime: '24:00' })), { issue: 'backupTimeInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ dailyTime: '2:00' })), { issue: 'backupTimeInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ keepDaily: '367' })), { issue: 'backupRetentionInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ keepWeekly: '105' })), { issue: 'backupRetentionInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ keepMonthly: '121' })), { issue: 'backupRetentionInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ capGiB: '0' })), { issue: 'backupCapInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ capGiB: '1.5' })), { issue: 'backupCapInvalid' })
  assert.deepEqual(backupConfigRequest(draft({ capGiB: '' })), { issue: 'backupCapInvalid' })
  // A blank, negative or non-numeric count is reported here, never sent as
  // a value the gateway can only reject.
  for (const field of ['keepDaily', 'keepWeekly', 'keepMonthly']) {
    for (const value of ['', ' ', '-1', 'abc']) {
      assert.deepEqual(
        backupConfigRequest(draft({ [field]: value })),
        { issue: 'backupRetentionInvalid' },
        `${field} = ${JSON.stringify(value)}`,
      )
    }
  }
})

test('status parsing tolerates missing fields and sorts newest first', () => {
  const empty = parseBackupStatus({})
  assert.equal(empty.configured, false)
  assert.equal(empty.config.daily_time, '02:00')
  assert.equal(empty.config.include_bodies, true)
  assert.deepEqual(empty.backups, [])
  assert.deepEqual(empty.schedule, { last_success_date: '', last_attempt_date: '', attempts: 0, last_error: '' })
  assert.deepEqual(empty.remote, { configured: false, endpoint: '', bucket: '', region: '', prefix: '' })

  const parsed = parseBackupStatus({
    configured: true,
    config: 'not-an-object',
    schedule: { last_success_date: '2026-12-22', attempts: 3 },
    remote: { configured: true, endpoint: 'https://objects.example.com', bucket: 'sepia', region: 'us-east-1', prefix: '' },
    backups: [
      { id: 'older', created_at: '2026-12-21T02:00:00+00:00', bytes: 1, remote: 'uploaded' },
      { id: 'newer', created_at: '2026-12-22T02:00:00+00:00', bytes: 2, include_bodies: true, verified: true },
      { created_at: 'no id' },
    ],
  })
  assert.deepEqual(parsed.backups.map((item) => item.id), ['newer', 'older'])
  assert.equal(parsed.backups[1].include_bodies, false)
  assert.equal(parsed.backups[1].remote_attempts, 0)
  assert.equal(parsed.schedule.last_success_date, '2026-12-22')
  assert.equal(parsed.remote.bucket, 'sepia')
})

test('remote destination requires an HTTPS origin and complete credentials', () => {
  const valid = { endpoint: 'https://objects.example.com/', bucket: 'sepia', region: 'us-east-1', accessKey: 'key', secretKey: 'secret', prefix: 'backups' }
  assert.equal(validateRemoteDraft(valid, false), null)
  // A configured destination keeps a stored credential when its field is
  // blank; a new one needs both.
  assert.equal(validateRemoteDraft({ ...valid, secretKey: '' }, true), null)
  assert.equal(validateRemoteDraft({ ...valid, accessKey: '' }, true), null)
  assert.equal(validateRemoteDraft({ ...valid, secretKey: '' }, false), 'backupRemoteInvalid')
  assert.equal(validateRemoteDraft({ ...valid, accessKey: '' }, false), 'backupRemoteInvalid')
  assert.deepEqual(remoteRequest({ ...valid, accessKey: ' ', secretKey: '' }), {
    endpoint: 'https://objects.example.com/',
    bucket: 'sepia',
    region: 'us-east-1',
    access_key: '',
    secret_key: '',
    prefix: 'backups',
  })
  assert.equal(remoteRequest({ ...valid }).access_key, 'key')
  // Loopback HTTP is the only plain-HTTP exception.
  assert.equal(validateRemoteDraft({ ...valid, endpoint: 'http://127.0.0.1:9000' }, false), null)
  assert.equal(validateRemoteDraft({ ...valid, endpoint: 'http://objects.example.com' }, false), 'backupRemoteInvalid')
  assert.equal(validateRemoteDraft({ ...valid, endpoint: 'https://user:pw@objects.example.com' }, false), 'backupRemoteInvalid')
  assert.equal(validateRemoteDraft({ ...valid, endpoint: 'https://objects.example.com/path' }, false), 'backupRemoteInvalid')
  assert.equal(validateRemoteDraft({ ...valid, endpoint: 'not a url' }, false), 'backupRemoteInvalid')
  assert.equal(validateRemoteDraft({ ...valid, prefix: 'a/../b' }, false), 'backupRemoteInvalid')
})

test('recovery phrase must be long enough and confirmed', () => {
  assert.equal(recoveryPhraseIssue('a-long-phrase', 'a-long-phrase'), null)
  assert.equal(recoveryPhraseIssue('short', 'short'), 'backupRecoveryTooShort')
  assert.equal(recoveryPhraseIssue('a-long-phrase', 'a-long-phrase2'), 'backupRecoveryMismatch')
})

test('deletion stops once only two verified backups remain', () => {
  const verified = (id) => ({
    id, created_at: '', bytes: 0, sha256: '', include_bodies: true, verified: true, remote: 'not_configured', remote_attempts: 0, error: '',
  })
  const records = [verified('a'), verified('b'), { ...verified('c'), verified: false }]
  assert.equal(canDeleteBackup(records[0], records), false)
  assert.equal(canDeleteBackup(records[1], records), false)
  assert.equal(canDeleteBackup(records[2], records), true)
  assert.equal(canDeleteBackup(verified('a'), [verified('a'), verified('b'), verified('c')]), true)
})

test('remote state and size labels follow the gateway record', () => {
  const state = (remote) => remoteStateKey({ id: '', created_at: '', bytes: 0, sha256: '', include_bodies: true, verified: true, remote, remote_attempts: 0, error: '' })
  assert.equal(state('not_configured'), 'backupRemoteLocal')
  assert.equal(state('pending'), 'backupRemotePending')
  assert.equal(state('uploaded'), 'backupRemoteUploaded')
  assert.equal(state('failed'), 'backupRemoteFailed')
  assert.equal(state('something-else'), 'backupRemoteLocal')
  assert.equal(formatBackupSize(0, 'en-US'), '0 B')
  assert.equal(formatBackupSize(1024, 'en-US'), '1 KB')
  assert.equal(formatBackupSize(1536, 'en-US'), '1.5 KB')
  assert.equal(formatBackupSize(10 * 1024 ** 3 + 512 * 1024 ** 2, 'en-US'), '10.5 GB')
})
