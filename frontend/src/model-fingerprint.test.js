import test from 'node:test'
import assert from 'node:assert/strict'
import { fingerprintDecisionInfo, formatFingerprintProbability } from './model-fingerprint.ts'

test('maps SDK decisions to visible tones and labels', () => {
  assert.deepEqual(fingerprintDecisionInfo('scored'), { key: 'plazaFingerprintScored', tone: 'positive' })
  assert.deepEqual(fingerprintDecisionInfo('partial'), { key: 'plazaFingerprintPartial', tone: 'warning' })
  assert.deepEqual(fingerprintDecisionInfo('not_model'), { key: 'plazaFingerprintNotModel', tone: 'warning' })
  assert.deepEqual(fingerprintDecisionInfo('failed'), { key: 'plazaFingerprintFailed', tone: 'danger' })
  assert.deepEqual(fingerprintDecisionInfo('future_decision'), { key: 'plazaFingerprintUnscorable', tone: 'neutral' })
})

test('formats only real SDK confidence values', () => {
  assert.equal(formatFingerprintProbability(0.81234), '81%')
  assert.equal(formatFingerprintProbability(0), '0%')
  assert.equal(formatFingerprintProbability(null), null)
  assert.equal(formatFingerprintProbability(Number.NaN), null)
})
