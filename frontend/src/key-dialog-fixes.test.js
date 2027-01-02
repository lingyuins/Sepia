import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import test from 'node:test'
import { compileFunction } from 'node:vm'
import ts from 'typescript'
import * as api from './api.ts'
import { translations } from './i18n.ts'

const act = async (step) => await step()
import { completeWorkspaceMutation } from './workspace-data.ts'

// Shallow-render the TSX functions in the Node suite. Keep React elements
// (including keys) and event handlers, without a browser or a live workspace.
const require = createRequire(import.meta.url)
function component(path) {
  const source = readFileSync(new URL(path, import.meta.url), 'utf8')
  const { outputText } = ts.transpileModule(source, {
    fileName: path,
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.ReactJSX },
  })
  return compileFunction(outputText, ['exports', 'require', 'document', 'window', 'navigator', 'ClipboardItem'])
}
const view = component('./views/KeysView.tsx')
const dialog = component('./components/KeyPolicyDialog.tsx')
const copyDialog = component('./components/KeyCopyDialog.tsx')

function mount(load, workspace, clipboard) {
  const state = []
  let index
  const hooks = {
    useState(initial) {
      const slot = index++
      if (!(slot in state)) state[slot] = typeof initial === 'function' ? initial() : initial
      return [state[slot], (next) => { state[slot] = typeof next === 'function' ? next(state[slot]) : next }]
    },
    useRef: (current) => hooks.useState({ current })[0],
    useMemo: (compute) => compute(),
    useCallback: (callback) => callback,
    useEffect: (effect) => effect(),
    useLayoutEffect: (effect) => effect(),
  }
  const ui = { Modal: 'Modal', DialogActions: 'DialogActions', InfoTip: 'InfoTip', Toggle: 'Toggle', SectionHeading: 'SectionHeading', StatusText: 'StatusText' }
  const modules = {
    react: hooks,
    '../workspace': { useWorkspace: () => workspace, useTranslation: () => (id, args) => args?.name ?? id, useLocale: () => 'en' },
    '../api': { ...api, api: (...args) => workspace.save(...args) },
    '../components/UI': ui, './UI': ui,
    '../components/KeyPolicyDialog': { default: 'KeyPolicyDialog' },
    '../components/KeyCopyDialog': { default: 'KeyCopyDialog' },
  }
  const exports = {}
  load(exports, (id) => modules[id] ?? require(id.startsWith('../') ? id.slice(1) + '.ts' : id),
    { hidden: true, addEventListener() {} }, { setInterval() {} }, { clipboard },
    class ClipboardItem { constructor(data) { this.data = data['text/plain'] } })
  return (props) => {
    index = 0
    return (exports.KeysView ?? exports.default)(props)
  }
}

function findAll(node, type) {
  if (Array.isArray(node)) return node.flatMap((child) => findAll(child, type))
  if (!node?.props) return []
  return [...((node.type === type || node.type.name === type) ? [node] : []), ...findAll(node.props.children, type)]
}
const first = (node, type) => findAll(node, type)[0]
const submit = (form) => first(form, 'form').props.onSubmit({ preventDefault() {} })
const nameField = (form) => first(form, 'KeyField').props
const bulk = (form, label) => findAll(form, 'button').filter((button) => button.props.children === label)
const primary = { role: 'admin', can_edit: true, site_role: 'primary' }

function fixture() {
  const requests = []
  const workspace = {
    session: primary, providers: [], routes: [], channelGroups: [], modelGroups: [],
    clientKeys: ['A', 'B'].map((name, id) => ({ id, name, models: ['hidden'], enabled: true, rpm: 0, tpm: 0 })),
    notify() {},
    save: async (url, options) => { requests.push({ url, body: JSON.parse(options.body) }) },
    run: (operation) => completeWorkspaceMutation(operation, async () => {}, assert.fail),
  }
  const render = mount(view, workspace)
  const editor = () => first(render(), 'KeyPolicyDialog')
  const create = () => first(render(), 'SectionHeading').props.action.props.onClick()
  const edit = (name) => findAll(render(), 'button').find((button) => button.props['aria-label'] === name).props.onClick()
  const form = () => {
    const instance = editor().key
    const renderDialog = mount(dialog, workspace)
    return () => {
      const current = editor()
      assert.equal(current.key, instance)
      return renderDialog(current.props)
    }
  }
  return { workspace, requests, render, editor, create, edit, form }
}

test('create seeds both catalogs on open after shrink or growth and retains in-progress edits', async () => {
  for (const action of ['clear', 'selectAll', 'default']) {
    const { workspace, requests, editor, create, form } = fixture()
    const catalog = (values) => {
      workspace.routes = values.map((slug, id) => ({ id, slug, active: true }))
      workspace.providers = [{ id: 1, modelsList: values.map((value) => 'p-' + value) }]
    }
    catalog(action === 'default' ? ['a'] : ['a', 'old'])
    assert.equal(editor(), undefined)
    catalog(action === 'default' ? ['a', 'b'] : ['a'])
    create()
    const render = form()
    nameField(render()).onChange('◇')
    if (action !== 'default') {
      const buttons = bulk(render(), action)
      assert.equal(buttons.length, 2)
      for (const button of buttons) button.props.onClick()
    }
    catalog(['later'])
    await submit(render())
    assert.equal(editor(), undefined)
    assert.equal(requests[0].body.name, '◇')
    assert.deepEqual(requests[0].body.models, {
      clear: [], selectAll: ['a', 'p-a'], default: ['a', 'b', 'p-a', 'p-b'],
    }[action])
  }
})

test('renaming an open key cannot undo a remote disable, with or without a list refresh', async () => {
  for (const refresh of [false, true]) {
    const { workspace, requests, edit, form } = fixture()
    edit('A')
    const render = form()
    const name = nameField(render())
    const disabled = { ...workspace.clientKeys[0], enabled: false }
    if (refresh) workspace.clientKeys = [disabled]
    name.onChange('renamed')
    await submit(render())
    const [{ url, body }] = requests
    assert.equal(url, '/api/v1/keys/0')
    assert.equal(body.name, 'renamed')
    assert.equal('enabled' in body, false)
    assert.equal({ ...disabled, ...body }.enabled, false)
  }
})

test('edits during the in-flight save are locked out of the form (#592)', async () => {
  const { workspace, edit, form } = fixture()
  edit('A')
  const render = form()
  const gate = Promise.withResolvers()
  const saving = []
  workspace.run = (operation) => completeWorkspaceMutation(
    async () => { await gate.promise },
    async () => {},
    assert.fail,
  )
  nameField(render())
  const pending = submit(render())
  // While the save is in flight the whole form body is disabled: new edits
  // cannot be typed that would silently never reach any request.
  const dialog = render()
  assert.equal(first(dialog, 'fieldset').props.disabled, true)
  assert.equal(first(dialog, 'DialogActions').props.disabled, true)
  await act(() => gate.resolve())
  await pending
})

test('a reopened editor of the same key submits the refreshed record (#595)', async () => {
  const { workspace, requests, render, editor, edit, form } = fixture()
  edit('A')
  const oldForm = form()
  nameField(oldForm())
  const gate = Promise.withResolvers()
  const saved = Promise.withResolvers()
  workspace.run = (operation) => completeWorkspaceMutation(operation, async () => { saved.resolve() }, assert.fail)
  // First save: amount 5 -> 10, response delayed.
  const initial = JSON.parse(JSON.stringify(workspace.clientKeys[0]))
  const pending = submit(oldForm())
  // Cancel, then try to reopen while the save is still in flight: refused
  // (#595) — the dialog would seed a stale draft no later submit can merge.
  first(oldForm(), 'DialogActions').props.onClose()
  render()
  edit('A')
  assert.equal(editor(), undefined)
  // The save commits and the list refreshes to 10 µ-dollars.
  workspace.clientKeys = [{ ...initial, max_amount_micros: 10000000 }]
  await act(() => saved.promise)
  await act(() => gate.resolve())
  await pending
  // Now the key can be reopened, and the fresh editor carries the committed
  // record: with the limits section still collapsed, only the name changes,
  // but the submit must carry the refreshed amount, not the pre-save dollars.
  edit('A')
  const reopened = form()
  nameField(reopened()).onChange('renamed')
  await submit(reopened())
  const body = requests.at(-1).body
  assert.equal(body.name, 'renamed')
  assert.equal(body.max_amount_micros, 10000000)
})

test('explicit key toggles save in either direction, alone or with a rename', async () => {
  for (const enabled of [false, true]) {
    for (const rename of [false, true]) {
      const { workspace, requests, edit, form } = fixture()
      workspace.clientKeys[0].enabled = enabled
      edit('A')
      const render = form()
      const toggle = findAll(render(), 'Toggle').find(({ props }) => props.label === 'keyEnabled')
      assert.equal(toggle.props.checked, enabled)
      toggle.props.onChange()
      if (rename) nameField(render()).onChange('renamed')
      await submit(render())
      assert.equal(requests.length, 1)
      assert.equal(requests[0].body.enabled, !enabled)
      assert.equal(requests[0].body.name, rename ? 'renamed' : 'A')
    }
  }
})

test('refreshing an edit preserves the draft and grants outside both catalogs', async () => {
  const { workspace, requests, editor, edit, form } = fixture()
  edit('A')
  const render = form()
  nameField(render()).onChange('◇')
  workspace.routes = [{ id: 1, slug: 'added', active: true }]
  workspace.clientKeys = workspace.clientKeys.map((key) => ({ ...key, name: 'updated' }))
  for (const button of bulk(render(), 'clear')) button.props.onClick()
  await submit(render())
  assert.equal(editor(), undefined)
  assert.equal(requests[0].body.name, '◇')
  assert.deepEqual(requests[0].body.models, ['hidden'])
})

for (const phase of ['save', 'refresh', 'failed save']) {
  test(`a delayed ${phase} only affects the submitting instance`, async () => {
    for (const scenario of ['switch', 'same', 'create', 'replica', 'demotion', 'removal', 'create replica', 'create demotion']) {
      const { workspace, requests, editor, create, edit, form } = fixture()
      const gate = Promise.withResolvers()
      const refreshing = Promise.withResolvers()
      let refreshes = 0
      workspace.run = (operation, domains) => {
        assert.deepEqual(domains, ['keys'])
        return completeWorkspaceMutation(async () => {
          await operation()
          if (phase !== 'refresh') await gate.promise
        }, async () => {
          refreshes++
          refreshing.resolve()
          if (phase === 'refresh') await gate.promise
        }, assert.fail)
      }

      const creating = scenario.startsWith('create')
      if (creating) create()
      else edit('A')
      const previous = editor().key
      const oldForm = form()
      nameField(oldForm()).onChange('◇')
      const saving = submit(oldForm())
      if (phase === 'refresh') await refreshing.promise
      assert.equal(first(oldForm(), 'DialogActions').props.disabled, true)

      const keys = workspace.clientKeys
      if (scenario.endsWith('replica')) workspace.session = { ...primary, site_role: 'replica' }
      else if (scenario.endsWith('demotion')) workspace.session = { ...primary, can_edit: false }
      else if (scenario === 'removal') workspace.clientKeys = keys.slice(1)
      else first(oldForm(), 'DialogActions').props.onClose()
      assert.equal(editor(), undefined, scenario)
      workspace.session = primary
      workspace.clientKeys = keys
      assert.equal(editor(), undefined, scenario)

      if (creating) create()
      else if (scenario === 'same') {
        // The same key cannot be reopened while its save is in flight (#595):
        // the dialog would seed a stale draft no later submit can safely merge.
        edit('A')
        assert.equal(editor(), undefined, scenario)
        if (phase === 'failed save') gate.reject(new Error('◇'))
        else gate.resolve()
        await saving
        edit('A')
      }
      else edit('B')
      const current = editor().key
      assert.notEqual(current, previous, scenario)
      const newForm = form()
      assert.equal(first(newForm(), 'DialogActions').props.disabled, false)
      nameField(newForm()).onChange('△')
      if (scenario !== 'same') {
        if (phase === 'failed save') gate.reject(new Error('◇'))
        else gate.resolve()
      }
      await saving

      assert.equal(editor()?.key, current, scenario)
      assert.equal(nameField(newForm()).value, '△')
      assert.equal(findAll(newForm(), 'p').some(({ props }) => props.role === 'alert'), false)
      assert.deepEqual(requests.map(({ url }) => url), [creating ? '/api/v1/keys' : '/api/v1/keys/0'])
      assert.equal(refreshes, phase === 'failed save' ? 0 : 1)
    }
  })
}

function copyForm(fetcher, clipboard, onCopied) {
  const render = mount(copyDialog, {
    settings: { requireTotpForKeyCopy: false },
    save: api.apiClient(fetcher),
  }, clipboard)
  return () => render({ keyId: 1, keyName: '◇', onCopied })
}

test('invalid copy responses fail the read before delivering any clipboard or manual value', async () => {
  const invalid = [undefined, {}, { other: '◇' }, null, [], '◇',
    ...[null, '', ' \t\n', 0, false, {}, []].map((secret) => ({ secret }))]
  for (const body of invalid) {
    for (const mode of ['item', 'denied item', 'text', 'unavailable']) {
      const read = Promise.withResolvers()
      const events = []
      let item
      const clipboard = {
        writeText: async () => events.push('text'),
      }
      if (mode.endsWith('item')) clipboard.write = async ([entry]) => {
        item = entry.data
        if (mode === 'denied item') throw new Error()
      }
      const render = copyForm(() => read.promise, mode === 'unavailable' ? undefined : clipboard, () => events.push('copied'))
      const copying = submit(render())
      assert.equal(item instanceof Promise, mode.endsWith('item'))
      await Promise.resolve()
      read.resolve(body === undefined ? new Response(null, { status: 204 }) : Response.json(body))
      await copying
      // Leave the rejected data promise unconsumed for a turn, like a denied write.
      if (mode === 'denied item') await new Promise((resolve) => setImmediate(resolve))
      if (item) await assert.rejects(item)
      assert.deepEqual(events, [])
      const form = render()
      assert.equal(findAll(form, 'input').length, 0)
      assert.equal(findAll(form, 'p').find(({ props }) => props.role === 'alert').props.children, 'copyKeyReadFailed')
      assert.equal(first(form, 'DialogActions').props.label, 'copyKeyConfirm')
    }
  }
})

test('manual retry uses the validated value without a second read', async () => {
  let reads = 0
  let copied = 0
  const clipboard = {}
  const render = copyForm(async () => {
    reads++
    return Response.json({ secret: '◇' })
  }, clipboard, () => copied++)
  await submit(render())
  assert.equal(first(render(), 'input').props.value, '◇')
  let delivered
  clipboard.writeText = async (value) => { delivered = value }
  await submit(render())
  assert.equal(delivered, '◇')
  assert.equal(copied, 1)
  assert.equal(reads, 1)
})

test('copy instructions in all three languages describe fallback without promising display or pointing below', () => {
  for (const [index, automatic, manual, misleading] of [
    [0, /automatically/, /manually/, /appears|displayed|below/i],
    [1, /自动复制/, /手动复制/, /显示完整|下方/],
    [2, /自動コピー/, /手動でコピー/, /表示され|下の/],
  ]) {
    assert.match(translations.copyKeyNote[index], automatic)
    for (const text of [translations.copyKeyNote[index], translations.copyKeyClipboardUnavailable[index]]) {
      assert.match(text, manual)
      assert.doesNotMatch(text, misleading)
    }
    assert.ok(translations.copyKeyReadFailed[index].trim())
  }
})

test('unnamed groups lock unique route and provider rows without changing explicit grants', async () => {
  for (const models of [['hidden'], ['hidden', '1', 'p']]) {
    const { workspace, requests, edit, form } = fixture()
    workspace.routes = [
      { id: 1, slug: '', name: 'first', active: true },
      { id: 2, slug: '1', name: 'duplicate', active: true },
    ]
    workspace.providers = [{ id: 1, modelsList: ['p', 'p'] }]
    workspace.modelGroups = [{ id: 7, name: '', members: ['1', 'p'] }]
    workspace.clientKeys[0] = { ...workspace.clientKeys[0], model_groups: [7], models }
    edit('A')
    const render = form()
    for (const action of ['selectAll', 'clear']) {
      for (const tab of ['routeGroups', 'keyModels']) {
        const tree = render()
        const field = findAll(tree, 'fieldset').find((node) => first(node, 'legend').props.children === tab)
        const rows = findAll(field, 'input')
        assert.equal(rows.length, 1)
        assert.equal(rows[0].props.checked, true)
        assert.equal(rows[0].props.disabled, true)
        if (tab === 'routeGroups') assert.equal(first(first(field, 'label'), 'span').props.children[0], 'first')
        assert.equal(first(field, 'small').props.children, 'modelGroups')
        assert.equal(first(field, 'span').props.children.join(''), '1 / 1')
        const button = findAll(tree, 'button').find(({ props }) => props.role === 'tab' && props.children[0] === tab)
        assert.equal(first(button, 'span').props.children, 1)
        bulk(field, action)[0].props.onClick()
      }
    }
    await submit(render())
    assert.deepEqual(new Set(requests[0].body.models), new Set(models))
    assert.deepEqual(requests[0].body.policy.model_groups, [7])
  }
})

test('a lone decimal point in the amount is refused even after the limits are collapsed', async () => {
  // Issue #598: the native number check only ran while the input was mounted;
  // collapsing the section unmounted it and the save read the draft as a blank,
  // turning an unfinished amount into "no limit".
  const { workspace, requests, edit, form } = fixture()
  workspace.clientKeys[0] = { ...workspace.clientKeys[0], max_amount_micros: 5_000_000 }
  edit('A')
  // One mount instance keeps the dialog's state across renders.
  const render = form()
  const limits = () => findAll(render(), 'button').find((button) => typeof button.props['aria-expanded'] === 'boolean')
  const amount = () => findAll(render(), 'KeyField').find((field) => field.props.type === 'number').props
  assert.equal(limits().props['aria-expanded'], false)
  // Open the limits, then type `.` over the 5: value '' but badInput.
  limits().props.onClick()
  assert.equal(limits().props['aria-expanded'], true)
  amount().onChange('', true)
  // Collapse the limits again (the input unmounts) and save.
  limits().props.onClick()
  assert.equal(limits().props['aria-expanded'], false)
  assert.equal(findAll(render(), 'KeyField').some((field) => field.props.type === 'number'), false)
  await submit(render())
  assert.equal(requests.length, 0, 'an unfinished amount must not be submitted')
  // The dialog reopens the limits so the error is visible, and nothing saved.
  assert.equal(limits().props['aria-expanded'], true)
  // Clearing on purpose is still unlimited.
  amount().onChange('', false)
  await submit(render())
  assert.equal(requests.length, 1)
  assert.equal(requests[0].body.max_amount_micros, 0)
})
