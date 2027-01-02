import assert from 'node:assert/strict'
import test from 'node:test'

import { act, component } from './component-test.js'

// RouteCards needs its two brand/drag helpers stubbed; everything else renders.
const mount = component('./components/RouteCards.tsx', 'RouteCards')
const modules = {
  '../model-brand': { ModelAvatar: () => null },
  '../use-route-candidate-drag': { useRouteCandidateDrag: () => ({ props: {} }) },
}
const route = { id: 1, name: 'A', slug: 'A', active: true, patterns: ['A'], candidates: [{ provider_id: 1, model: 'm', result: null }] }
const props = (overrides = {}) => ({
  routes: [route], isDark: true, canEdit: true,
  onToggle: () => {}, onEdit: () => {}, onDelete: () => {}, onTest: () => {}, onCopy: () => {}, onPersist: () => {},
  ...overrides,
})

test('keyboard use of the test button never toggles the card (#615)', async t => {
  let tests = 0
  const view = await mount(t, { props: props({ onTest: () => { tests += 1 } }), modules })
  const head = view.all('div').find(node => node.className === 'route-card-head')
  const testButton = view.all('button').find(node => node['aria-label'] === 'testRoute')
  assert.ok(head && testButton)
  // A real keyboard press runs the button's activation from a keydown that
  // bubbles to the header. The button must swallow it: the header's Enter/
  // Space handler reads a bubbled keydown as "expand" (#615).
  await act(() => testButton.onKeyDown({ key: 'Enter', preventDefault: () => {}, stopPropagation: () => {} }))
  await act(() => testButton.onKeyDown({ key: ' ', preventDefault: () => {}, stopPropagation: () => {} }))
  assert.equal(view.all('div').some(node => node.className === 'route-card-body'), false)
  // The click itself still tests the route without expanding the card.
  await act(() => testButton.onClick({ stopPropagation: () => {} }))
  assert.equal(tests, 1)
  assert.equal(view.all('div').some(node => node.className === 'route-card-body'), false)
  // The header itself still toggles on its own keydown.
  await act(() => head.onKeyDown({ key: 'Enter', preventDefault: () => {} }))
  assert.equal(view.all('div').some(node => node.className === 'route-card-body'), true)
})

test('the header keeps its keyboard expand/collapse behaviour', async t => {
  const view = await mount(t, { props: props(), modules })
  const head = view.all('div').find(node => node.className === 'route-card-head')
  const body = () => view.all('div').some(node => node.className === 'route-card-body')
  await act(() => head.onKeyDown({ key: 'Enter', preventDefault: () => {} }))
  assert.equal(body(), true)
  await act(() => head.onKeyDown({ key: 'Enter', preventDefault: () => {} }))
  assert.equal(body(), false)
  await act(() => head.onKeyDown({ key: ' ', preventDefault: () => {} }))
  assert.equal(body(), true)
})
