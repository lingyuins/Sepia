import assert from 'node:assert/strict'
import test from 'node:test'
import { defaultSettings, mergeSettingsDraft } from './settings.ts'

test('external settings replace untouched fields without manufacturing a dirty draft', () => {
  const baseline = { ...defaultSettings }
  const latest = { ...baseline, workspace: 'Other window', retries: '7' }
  assert.deepEqual(mergeSettingsDraft(baseline, baseline, latest), latest)
})

test('external settings merge alongside local preference and normalization edits', () => {
  const baseline = { ...defaultSettings, normalizePrefixes: ['router-'] }
  const local = { ...baseline, theme: 'Light', normalizePrefixes: ['local-'] }
  const latest = { ...baseline, workspace: 'Other window', retries: '7', normalizePrefixes: ['remote-'] }
  const merged = mergeSettingsDraft(local, baseline, latest)
  assert.equal(merged.theme, 'Light')
  assert.deepEqual(merged.normalizePrefixes, ['local-'])
  assert.equal(merged.workspace, 'Other window')
  assert.equal(merged.retries, '7')
})
