import assert from 'node:assert/strict'
import test from 'node:test'

import {
  legacyThemePreference,
  resolveThemeMode,
  themeModeChoices,
  themeSkins,
  themeTokens,
} from './theme.ts'

test('uses the existing accent colors in dark mode', () => {
  assert.deepEqual(themeTokens('dark', 'Sage'), { accent: '#c4eaaa', accentText: '#1a2a1a', connection: '#c4eaaa', focus: '#c4eaaa' })
  assert.deepEqual(themeTokens('dark', 'Sky'), { accent: '#a5cfe5', accentText: '#152a34', connection: '#a5cfe5', focus: '#a5cfe5' })
})

test('uses readable accent variants for every light theme preference', () => {
  assert.deepEqual(themeTokens('light', 'Sage'), { accent: '#426b31', accentText: '#ffffff', connection: '#426b31', focus: '#426b31' })
  assert.deepEqual(themeTokens('light', 'Sky'), { accent: '#2d6078', accentText: '#ffffff', connection: '#2d6078', focus: '#2d6078' })
  assert.deepEqual(themeTokens('light', 'Lavender'), { accent: '#65548e', accentText: '#ffffff', connection: '#65548e', focus: '#65548e' })
  assert.deepEqual(themeTokens('light', 'Sand'), { accent: '#78552b', accentText: '#ffffff', connection: '#78552b', focus: '#78552b' })
})

test('falls back to Sage for an unknown accent preference', () => {
  assert.deepEqual(themeTokens('light', 'unknown'), themeTokens('light', 'Sage'))
})

test('the Octopus skin pins its Scandi mint palette regardless of accent', () => {
  assert.deepEqual(themeTokens('dark', 'Sky', 'octopus'), { accent: '#6ba887', accentText: '#151107', connection: '#6ba887', focus: '#6ba887' })
  assert.deepEqual(themeTokens('light', 'Sand', 'octopus'), { accent: '#599576', accentText: '#f9f8f5', connection: '#599576', focus: '#599576' })
})

test('the colour mode resolves on its own for either theme', () => {
  assert.equal(resolveThemeMode('dark', true), 'dark')
  assert.equal(resolveThemeMode('light', false), 'light')
  assert.equal(resolveThemeMode('system', true), 'light')
  assert.equal(resolveThemeMode('system', false), 'dark')
  assert.deepEqual(themeSkins, ['sepia', 'octopus'])
  assert.deepEqual(themeModeChoices, ['dark', 'light', 'system'])
})

test('a theme saved before skins and modes split keeps its look and log style', () => {
  assert.deepEqual(legacyThemePreference('Sepia dark'), { themeSkin: 'sepia', themeMode: 'dark', logStyle: 'sepia' })
  assert.deepEqual(legacyThemePreference('Light'), { themeSkin: 'sepia', themeMode: 'light', logStyle: 'sepia' })
  assert.deepEqual(legacyThemePreference('System'), { themeSkin: 'sepia', themeMode: 'system', logStyle: 'sepia' })
  assert.deepEqual(legacyThemePreference('Octopus dark'), { themeSkin: 'octopus', themeMode: 'dark', logStyle: 'octopus' })
  assert.deepEqual(legacyThemePreference('Octopus light'), { themeSkin: 'octopus', themeMode: 'light', logStyle: 'octopus' })
})
