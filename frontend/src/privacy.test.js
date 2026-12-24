import test from 'node:test'
import assert from 'node:assert/strict'
import {
  defaultPrivacyPolicy,
  formatAllowlist,
  parseAllowlist,
  parsePrivacyDryRun,
  parsePrivacyPolicy,
  privacyDryRunSegments,
  privacyFindingRows,
  privacyKindEnabled,
  privacyPolicyInput,
  requestPrivacy,
  togglePrivacyKind,
} from './privacy.ts'

test('an unset or disabled policy is off with safe defaults', () => {
  const policy = parsePrivacyPolicy(undefined)
  assert.deepEqual(policy, defaultPrivacyPolicy())
  assert.equal(policy.enabled, false)
  assert.equal(policy.action, 'redact')
  assert.equal(policy.restore, true)
})

test('stored settings round-trip through the settings request', () => {
  const stored = {
    privacy_enabled: true,
    privacy_action: 'block',
    privacy_restore: false,
    privacy_kinds: ['email', 'cn_mobile'],
    privacy_allowlist: ['example.com', '10.0.0.0/8'],
    privacy_custom_rules: [{ kind: 'account', pattern: 'ticket #(\\d+)' }],
  }
  const policy = parsePrivacyPolicy(stored)
  assert.deepEqual(privacyPolicyInput(policy), stored)
})

test('unknown or malformed stored values fall back to defaults', () => {
  const policy = parsePrivacyPolicy({
    privacy_enabled: 'yes',
    privacy_action: 'delete',
    privacy_restore: 'no',
    privacy_kinds: ['passport', 'email', 'email', 3],
    privacy_allowlist: ['example.com', 7, null],
    privacy_custom_rules: [{ kind: 'nope', pattern: 'x' }, { kind: 'url' }, 'rule', { kind: 'url', pattern: 'example\\.com' }],
  })
  assert.equal(policy.enabled, false)
  assert.equal(policy.action, 'redact')
  assert.equal(policy.restore, true)
  assert.deepEqual(policy.kinds, ['email'])
  assert.deepEqual(policy.allowlist, ['example.com'])
  assert.deepEqual(policy.customRules, [{ kind: 'url', pattern: 'example\\.com' }])
})

test('an empty category list means every category and toggles stay exclusive', () => {
  const all = defaultPrivacyPolicy()
  assert.equal(privacyKindEnabled(all, 'email'), true)
  const withoutEmail = { ...all, kinds: togglePrivacyKind(all, 'email') }
  assert.equal(privacyKindEnabled(withoutEmail, 'email'), false)
  assert.equal(privacyKindEnabled(withoutEmail, 'phone'), true)
  assert.equal(withoutEmail.kinds.length, 8)
  // Re-enabling the last disabled category returns to the empty list.
  assert.deepEqual(togglePrivacyKind(withoutEmail, 'email'), [])
  const onlyUrl = { ...all, kinds: ['url'] }
  assert.deepEqual(togglePrivacyKind(onlyUrl, 'url'), [])
  assert.deepEqual(togglePrivacyKind(onlyUrl, 'email'), ['email', 'url'])
})

test('the allowlist is one trimmed entry per line without duplicates', () => {
  assert.deepEqual(parseAllowlist(' example.com \r\n\n10.0.0.0/8\nexample.com\r\n.test.org '), [
    'example.com',
    '10.0.0.0/8',
    '.test.org',
  ])
  assert.equal(formatAllowlist(['example.com', '10.0.0.0/8']), 'example.com\n10.0.0.0/8')
})

test('a request without a privacy outcome reads as null; counts keep known categories only', () => {
  assert.equal(requestPrivacy(null), null)
  assert.equal(requestPrivacy('redact'), null)
  assert.equal(requestPrivacy({ decision: 'redact' }), null)
  assert.deepEqual(
    requestPrivacy({ decision: 'redact', findings: { phone: 2, passport: 5, email: 1, url: 0 } }),
    { decision: 'redact', findings: { phone: 2, email: 1 } },
  )
  assert.deepEqual(privacyFindingRows({ phone: 2, email: 1 }), [
    { kind: 'email', count: 1 },
    { kind: 'phone', count: 2 },
  ])
})

test('dry-run findings drop bad entries and split the text into plain and hit segments', () => {
  const parsed = parsePrivacyDryRun({
    enabled: true,
    action: 'warn',
    findings: [
      { kind: 'email', start: 6, end: 13, placeholder: '<email_0123456789abcdef>' },
      { kind: 'passport', start: 0, end: 3, placeholder: 'x' },
      { kind: 'url', start: 14, end: 2, placeholder: 'x' },
      { kind: 'phone', start: '3', end: 4, placeholder: 'x' },
    ],
  })
  assert.equal(parsed.enabled, true)
  assert.equal(parsed.action, 'warn')
  assert.deepEqual(parsed.findings, [{ kind: 'email', start: 6, end: 13, placeholder: '<email_0123456789abcdef>' }])
  const segments = privacyDryRunSegments('write a@b.com now', parsed.findings)
  assert.deepEqual(segments, [
    { hit: false, text: 'write ', kind: 'email' },
    { hit: true, text: 'a@b.com', kind: 'email' },
    { hit: false, text: ' now', kind: 'email' },
  ])
  assert.deepEqual(parsePrivacyDryRun({ enabled: false, findings: [] }).findings, [])
})
