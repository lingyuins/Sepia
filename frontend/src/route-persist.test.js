import assert from 'node:assert/strict'
import test from 'node:test'
import { RouteUpdateQueue } from './route-persist.ts'

const route = {
  id: 7,
  slug: 'smart',
  name: 'Smart',
  description: '',
  match: '*',
  strategy: 'weighted',
  active: true,
  maxAttempts: null,
  requests: '12',
  patterns: ['*'],
  listMembers: false,
  isDefault: false,
  headers: [],
  paramReplace: [],
  promptReplace: [],
  paramDefaults: [],
  candidates: [
    { id: '7-0', provider: 'Alpha', model: 'model-a', enabled: true, weight: 1 },
    { id: '7-1', provider: 'Beta', model: 'model-b', enabled: true, weight: 2 },
  ],
}

function deferred() {
  let resolve
  let reject
  const promise = new Promise((settle, fail) => {
    resolve = settle
    reject = fail
  })
  return { promise, resolve, reject }
}

const silentError = () => {}

test('serializes and coalesces same-route edits from the latest pending state', async () => {
  const firstSave = deferred()
  let firstStarted
  const started = new Promise((resolve) => { firstStarted = resolve })
  const saves = []
  const reloads = []
  const overlays = []
  const queue = new RouteUpdateQueue({
    save: async (next) => {
      saves.push(next)
      if (saves.length === 1) {
        firstStarted()
        await firstSave.promise
      }
    },
    reload: async () => { reloads.push(true) },
    onChange: (next) => { overlays.push(next) },
    onError: silentError,
  })

  // Blur on the weight input.
  queue.enqueue(route, (latest) => ({
    candidates: latest.candidates.map((candidate) =>
      candidate.id === '7-0' ? { ...candidate, weight: 5 } : candidate,
    ),
  }))
  await started
  assert.equal(saves.length, 1)
  assert.equal(saves[0].candidates[0].weight, 5)

  // Move candidate while the first PUT is still pending; the move builds from
  // the pending weight edit, not the old route object from render.
  queue.enqueue(route, (latest) => {
    const list = latest.candidates
    assert.equal(list[0].weight, 5)
    const next = [...list]
    const [moved] = next.splice(1, 1)
    next.unshift(moved)
    return { candidates: next }
  })
  // A third edit while pending coalesces into the same follow-up save.
  queue.enqueue(route, { maxAttempts: 2 })
  assert.equal(saves.length, 1)

  const pending = queue.peek(route)
  assert.equal(pending.candidates[0].id, '7-1')
  assert.equal(pending.candidates[1].weight, 5)
  assert.equal(pending.maxAttempts, 2)

  firstSave.resolve()
  await queue.whenIdle()

  assert.equal(saves.length, 2)
  assert.equal(saves[0].candidates[0].id, '7-0')
  assert.equal(saves[0].candidates[0].weight, 5)
  assert.equal(saves[1].candidates[0].id, '7-1')
  assert.equal(saves[1].candidates[1].weight, 5)
  assert.equal(saves[1].maxAttempts, 2)
  assert.equal(reloads.length, 1)
  assert.equal(queue.overlays().size, 0)
  assert.equal(overlays.at(-1).size, 0)
})

test('reverting an edit while its first save refreshes keeps the final choice', async () => {
  const first = deferred()
  const saved = []
  const queue = new RouteUpdateQueue({
    save: async (next) => {
      saved.push(next.active)
      if (saved.length === 1) await first.promise
    },
    reload: async () => {},
  })
  queue.enqueue(route, { active: false })
  queue.enqueue(route, { active: true })
  queue.sync([{ ...route, active: false }])
  first.resolve()
  await queue.whenIdle()
  assert.deepEqual(saved, [false, true])
})
test('server refresh rebases pending edits without losing them or newer server fields', async () => {
  const firstSave = deferred()
  const saves = []
  let reloads = 0
  const queue = new RouteUpdateQueue({
    save: async (next) => {
      saves.push(next)
      if (saves.length === 1) await firstSave.promise
    },
    reload: async () => { reloads++ },
    onError: silentError,
  })

  queue.enqueue(route, {
    candidates: route.candidates.map((candidate) =>
      candidate.id === '7-0' ? { ...candidate, weight: 6 } : candidate,
    ),
  })
  assert.equal(saves.length, 1)

  // An unrelated server refresh (rename/description) lands while the first PUT
  // is pending. Pending candidate edits must survive the rebase.
  const synced = queue.sync([{ ...route, name: 'Renamed remotely', description: 'server note' }])
  assert.equal(synced.get(7).name, 'Renamed remotely')
  assert.equal(synced.get(7).description, 'server note')
  assert.equal(synced.get(7).candidates[0].weight, 6)

  // A later edit applies on top of the rebased pending state.
  queue.enqueue(route, (latest) => {
    assert.equal(latest.name, 'Renamed remotely')
    return { candidates: [...latest.candidates].reverse() }
  })

  firstSave.resolve()
  await queue.whenIdle()
  assert.equal(saves.length, 2)
  assert.equal(saves[1].name, 'Renamed remotely')
  assert.equal(saves[1].description, 'server note')
  assert.equal(saves[1].candidates[0].id, '7-1')
  assert.equal(saves[1].candidates[1].weight, 6)
  assert.equal(reloads, 1)
  assert.equal(queue.overlays().size, 0)
})

test('a failed route save drops optimistic edits and re-reads the authoritative route', async () => {
  let error
  let overlays = new Map()
  let reloads = 0
  const saves = []
  const queue = new RouteUpdateQueue({
    save: async (next) => {
      saves.push(next)
      if (saves.length === 1) throw new Error('route rejected')
    },
    reload: async () => { reloads++ },
    onChange: (next) => { overlays = next },
    onError: (cause) => { error = cause },
  })

  queue.enqueue(route, {
    candidates: route.candidates.map((candidate) =>
      candidate.id === '7-0' ? { ...candidate, weight: 9 } : candidate,
    ),
  })
  assert.equal(overlays.get(7).candidates[0].weight, 9)
  await queue.whenIdle()

  assert.equal(error.message, 'route rejected')
  assert.equal(reloads, 1)
  assert.equal(overlays.size, 0)
  assert.equal(queue.peek(route).candidates[0].weight, 1)

  // After the reload, the next edit starts from the authoritative route rather
  // than resurrecting the failed optimistic weight.
  const reloaded = { ...route, name: 'Reloaded' }
  queue.enqueue(reloaded, (latest) => {
    assert.equal(latest.name, 'Reloaded')
    return {
      candidates: latest.candidates.map((candidate) =>
        candidate.id === '7-1' ? { ...candidate, weight: 4 } : candidate,
      ),
    }
  })
  await queue.whenIdle()
  assert.equal(saves.length, 2)
  assert.equal(saves[1].name, 'Reloaded')
  assert.equal(saves[1].candidates[0].weight, 1)
  assert.equal(saves[1].candidates[1].weight, 4)
  assert.equal(reloads, 2)
  assert.equal(overlays.size, 0)
})

test('no-op edits do not schedule a route save or leave an overlay behind', async () => {
  let saves = 0
  const queue = new RouteUpdateQueue({
    save: async () => { saves++ },
    reload: async () => {},
    onError: silentError,
  })
  queue.enqueue(route, { name: route.name })
  queue.enqueue(route, (latest) => ({
    candidates: latest.candidates.map((candidate) => ({ ...candidate })),
  }))
  await queue.whenIdle()
  assert.equal(saves, 0)
  assert.equal(queue.overlays().size, 0)
  assert.equal(queue.peek(route), route)
})
