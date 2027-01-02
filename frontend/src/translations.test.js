import assert from 'node:assert/strict'
import test from 'node:test'
import { translations } from './i18n.ts'
import { translate } from './translation.ts'

test('every translation has a non-empty value in all three languages', () => {
  for (const [key, values] of Object.entries(translations)) {
    assert.equal(values.length, 3, key)
    for (const value of values) {
      assert.equal(typeof value, 'string', key)
      assert.ok(value.trim(), key)
    }
  }
})

test('translation replaces every occurrence of each placeholder', () => {
  const dictionary = { ...translations, repeat: ['{name} → {name}', '{name} → {name}', '{name} → {name}'] }
  assert.equal(translate(dictionary, 'English', 'repeat', { name: 'Alpha' }), 'Alpha → Alpha')
  assert.equal(translate(dictionary, '简体中文', 'repeat', { name: '测试' }), '测试 → 测试')
})

test('count 1 uses the singular branch of a pluralized message (#612)', () => {
  assert.equal(translate(translations, 'English', 'modelsCount', { count: 1 }), '1 model')
  assert.equal(translate(translations, 'English', 'modelsCount', { count: 2 }), '2 models')
  assert.equal(translate(translations, 'English', 'modelsAddedCount', { count: 1 }), '1 model added to the list')
  assert.equal(translate(translations, 'English', 'modelsAddedCount', { count: 3 }), '3 models added to the list')
  // Chinese and Japanese have no plural: the placeholder still resolves.
  assert.equal(translate(translations, '简体中文', 'modelsCount', { count: 1 }), '1 个模型')
  assert.equal(translate(translations, '日本語', 'modelsAddedCount', { count: 1 }), '1件のモデルをリストに追加しました')
})
