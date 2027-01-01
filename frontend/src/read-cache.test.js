import assert from 'node:assert/strict'
import test from 'node:test'
import {
  READ_CACHE_MAX_BYTES,
  READ_CACHE_MAX_ENTRIES,
  READ_CACHE_MAX_MEMORY,
  ReadCache,
  indexedDbStorage,
  memoryStorage,
  persistsAggregate,
  readCache,
} from './read-cache.ts'

const tick = () => new Promise((resolve) => setTimeout(resolve, 0))

test('only the aggregate reads persist', () => {
  assert.equal(persistsAggregate('/api/v1/analytics?period=24%20hours&fields=totals'), true)
  assert.equal(persistsAggregate('/api/v1/analytics/activity'), true)
  assert.equal(persistsAggregate('/api/v1/usage?period=7%20days&group_by=key'), true)
  assert.equal(persistsAggregate('/api/v1/usage/series?period=all&group_by=model'), true)
  assert.equal(persistsAggregate('/api/v1/keys/usage?period=30%20days'), true)
  assert.equal(persistsAggregate('/api/v1/traffic?period=24%20hours&scope=business'), true)
  assert.equal(persistsAggregate('/api/v1/traffic/live'), false)
  assert.equal(persistsAggregate('/api/v1/usage/live?window=60'), false)
  assert.equal(persistsAggregate('/api/v1/usage/routing?window=60'), false)
  assert.equal(persistsAggregate('/api/v1/requests'), false)
  assert.equal(persistsAggregate('/api/v1/keys'), false)
  assert.equal(persistsAggregate('/api/v1/analytics/other'), false)
})

test('a remembered answer is served from memory and, when persisted, from the store', async () => {
  const storage = memoryStorage()
  const cache = new ReadCache(storage, () => 42)
  cache.remember('/api/v1/usage?period=all', { requests: 3 }, true)
  cache.remember('/api/v1/requests', [{ id: 'r1' }])
  assert.deepEqual(cache.peek('/api/v1/usage?period=all'), { url: '/api/v1/usage?period=all', value: { requests: 3 }, at: 42 })
  // A new cache over the same store sees only the persisted answer.
  const reloaded = new ReadCache(storage)
  assert.equal(await reloaded.get('/api/v1/requests'), undefined)
  assert.deepEqual(await reloaded.get('/api/v1/usage?period=all'), { url: '/api/v1/usage?period=all', value: { requests: 3 }, at: 42 })
  assert.deepEqual(cache.peek('/api/v1/requests'), { url: '/api/v1/requests', value: [{ id: 'r1' }], at: 42 })
})

test('a slower storage read cannot replace a newer answer or refill a cleared cache', async () => {
  const url = '/api/v1/usage'
  for (const clear of [false, true]) {
    const pending = Promise.withResolvers()
    const storage = memoryStorage()
    const cache = new ReadCache({ ...storage, get: () => pending.promise })
    const read = cache.get(url)
    if (clear) await cache.clear()
    else cache.remember(url, 31, true)
    pending.resolve({ url, value: 8, at: 1 })
    assert.equal(await read, undefined)
    assert.equal(cache.peek(url)?.value, clear ? undefined : 31)
    assert.equal((await storage.get(url))?.value, clear ? undefined : 31)
  }
})

test('reads started during clear cannot see the previous store contents', async () => {
  const url = '/api/v1/usage'
  const gate = Promise.withResolvers()
  const storage = memoryStorage()
  await storage.put({ url, value: 8, at: 1 })
  const cache = new ReadCache({ ...storage, clear: async () => {
    await gate.promise
    await storage.clear()
  } })
  const pending = cache.clear()
  assert.equal(await cache.get(url), undefined)
  gate.resolve()
  await pending
  assert.equal(cache.peek(url), undefined)
  await storage.put({ url, value: 31, at: 2 })
  assert.equal((await cache.get(url)).value, 31)
})

test('cached API responses only populate the latest request for each URL', async (t) => {
  const requests = []
  t.mock.method(globalThis, 'fetch', () => {
    const pending = Promise.withResolvers()
    requests.push((value) => pending.resolve(Response.json(value)))
    return pending.promise
  })
  // The API client captures fetch at module initialization.
  const { cachedApi } = await import('./api.ts?ordered')
  t.after(() => readCache.clear())
  const url = '/api/v1/usage?group_by=model'
  const other = '/api/v1/usage?group_by=key'
  const a = cachedApi(url)
  await tick()
  const b = cachedApi(url)
  const independent = cachedApi(other)
  await tick()
  requests[1](31)
  requests[2](12)
  assert.equal(await b, 31)
  assert.equal(await independent, 12)
  requests[0](8)
  assert.equal(await a, 8)
  assert.equal(readCache.peek(other).value, 12)
  const shown = []
  const c = cachedApi(url, (value) => shown.push(value))
  await tick()
  assert.deepEqual(shown, [31])
  await readCache.clear()
  requests[3](42)
  assert.equal(await c, 42)
  assert.equal(await readCache.get(url), undefined)
})

test('clear and superseding requests suppress already queued cached callbacks', async (t) => {
  t.mock.method(globalThis, 'fetch', async () => Response.json(31))
  const { cachedApi } = await import('./api.ts?queued')
  t.after(() => readCache.clear())
  const url = '/api/v1/usage'
  const shown = []
  readCache.remember(url, 8)
  const first = cachedApi(url, () => shown.push('first'))
  const second = cachedApi(url, () => shown.push('second'))
  await Promise.all([first, second])
  assert.deepEqual(shown, ['second'])
  const last = cachedApi(url, () => shown.push('last'))
  await readCache.clear()
  await last
  assert.deepEqual(shown, ['second'])
  assert.equal(await readCache.get(url), undefined)
})

test('an oversized answer stays in memory only and clear empties both layers', async () => {
  const storage = memoryStorage()
  const cache = new ReadCache(storage)
  const large = 'x'.repeat(READ_CACHE_MAX_BYTES + 1)
  cache.remember('/api/v1/usage', large, true)
  assert.equal(await storage.get('/api/v1/usage'), undefined)
  assert.equal(cache.peek('/api/v1/usage').value, large)
  cache.remember('/api/v1/analytics', { ok: true }, true)
  assert.ok(await storage.get('/api/v1/analytics'))
  await cache.clear()
  assert.equal(cache.peek('/api/v1/usage'), undefined)
  assert.equal(await storage.get('/api/v1/analytics'), undefined)
})

test('the persisted store keeps only the newest answers within the entry cap', async () => {
  const storage = memoryStorage()
  let clock = 0
  const cache = new ReadCache(storage, () => (clock += 1))
  const total = READ_CACHE_MAX_ENTRIES + 5
  for (let index = 0; index < total; index += 1) {
    cache.remember(`/api/v1/analytics?period=${index}`, index, true)
  }
  await tick()
  await tick()
  for (let index = 0; index < total; index += 1) {
    const kept = await storage.get(`/api/v1/analytics?period=${index}`)
    assert.equal(kept !== undefined, index >= 5, `entry ${index} should${index >= 5 ? '' : ' not'} be kept`)
  }
  // Memory keeps every answer of the tab, persisted or not.
  assert.equal(cache.peek(`/api/v1/analytics?period=0`).value, 0)
})

test('memory keeps a bounded number of answers, dropping the oldest', () => {
  const cache = new ReadCache(memoryStorage())
  for (let index = 0; index < READ_CACHE_MAX_MEMORY + 5; index += 1) {
    cache.remember(`/api/v1/requests/${index}`, index)
  }
  assert.equal(cache.peek('/api/v1/requests/0'), undefined)
  assert.equal(cache.peek(`/api/v1/requests/${READ_CACHE_MAX_MEMORY + 4}`).value, READ_CACHE_MAX_MEMORY + 4)
})

test('a failing store degrades to memory instead of breaking reads', async () => {
  const failing = {
    async get() { throw new Error('closed') },
    async put() { throw new Error('closed') },
    async clear() { throw new Error('closed') },
    async trim() { throw new Error('closed') },
  }
  const cache = new ReadCache(failing)
  assert.equal(await cache.get('/api/v1/usage'), undefined)
  cache.remember('/api/v1/usage', { requests: 1 }, true)
  assert.deepEqual(cache.peek('/api/v1/usage').value, { requests: 1 })
  await cache.clear()
  assert.equal(cache.peek('/api/v1/usage'), undefined)
})

/** The IndexedDB surface the storage adapter uses, with records kept in a Map. */
function fakeIdb() {
  const databases = new Map()
  const db = (records) => ({
    transaction: (_name) => {
      const tx = {}
      // A real transaction completes once no request is pending: every
      // request (and every cursor step) defers the completion by a tick.
      let finishTimer
      const defer = () => {
        clearTimeout(finishTimer)
        finishTimer = setTimeout(() => tx.oncomplete?.(), 0)
      }
      const request = (run) => {
        const req = {}
        queueMicrotask(() => {
          run(req)
          req.result = req._result
          req.onsuccess?.()
          defer()
        })
        return req
      }
      const objectStore = {
        get: (key) => request((req) => { req._result = records.get(key) }),
        put: (entry) => request(() => { records.set(entry.url, structuredClone(entry)) }),
        clear: () => request(() => { records.clear() }),
        count: () => request((req) => { req._result = records.size }),
        delete: (key) => request(() => { records.delete(key) }),
        index: () => ({
          openCursor: () => {
            const req = {}
            queueMicrotask(() => {
              const sorted = [...records.values()].sort((a, b) => a.at - b.at)
              let position = 0
              const step = () => {
                req.result = position < sorted.length ? {
                  primaryKey: sorted[position].url,
                  continue: () => queueMicrotask(() => {
                    position += 1
                    step()
                  }),
                } : null
                req.onsuccess?.()
                defer()
              }
              step()
            })
            return req
          },
        }),
      }
      tx.objectStore = () => objectStore
      return tx
    },
    createObjectStore: (_name, { keyPath }) => {
      // Records are keyed by `url` like the real store; nothing else to set up.
      assert.equal(keyPath, 'url')
    },
  })
  return {
    databases,
    open(name) {
      const req = {}
      queueMicrotask(() => {
        let records = databases.get(name)
        if (!records) {
          records = new Map()
          databases.set(name, records)
          const database = db(records)
          database.createObjectStore = (storeName) => ({
            createIndex: (indexName, keyPath) => {
              assert.equal(indexName, 'at')
              assert.equal(keyPath, 'at')
            },
          })
          req.result = database
          req.onupgradeneeded?.()
        }
        req.result = db(records)
        req.onsuccess?.()
      })
      return req
    },
  }
}

test('the IndexedDB adapter stores, reads back, trims the oldest and clears', async () => {
  const factory = fakeIdb()
  const storage = indexedDbStorage(factory)
  assert.ok(storage)
  await storage.put({ url: '/api/v1/usage?period=a', value: { n: 1 }, at: 10 })
  await storage.put({ url: '/api/v1/usage?period=b', value: { n: 2 }, at: 5 })
  await storage.put({ url: '/api/v1/usage?period=c', value: { n: 3 }, at: 20 })
  assert.deepEqual(await storage.get('/api/v1/usage?period=b'), { url: '/api/v1/usage?period=b', value: { n: 2 }, at: 5 })
  assert.equal(await storage.get('/api/v1/usage?period=missing'), undefined)
  await storage.trim(2)
  assert.equal(await storage.get('/api/v1/usage?period=b'), undefined, 'the oldest entry is evicted first')
  assert.ok(await storage.get('/api/v1/usage?period=a'))
  assert.ok(await storage.get('/api/v1/usage?period=c'))
  await storage.clear()
  assert.equal(await storage.get('/api/v1/usage?period=a'), undefined)
})

test('without IndexedDB the console cache is memory only', async () => {
  assert.equal(indexedDbStorage(undefined), null)
  assert.ok(memoryStorage())
  await tick()
  assert.ok(readCache instanceof ReadCache)
})
