/**
 * Stale-while-revalidate cache for the console's GET reads.
 *
 * A read that was answered before shows its previous answer at once and
 * refreshes in the background. Aggregate answers (analytics, usage, key usage,
 * the activity grid) are also kept in IndexedDB, so a reloaded console opens
 * on them; request rows, keys and everything else stay in memory for the life
 * of the tab. Nothing here is ever shown as current: the network answer always
 * replaces the cached one, and the store is emptied when the session ends.
 */
export interface CacheEntry<Value = unknown> {
  url: string
  value: Value
  at: number
}

export interface CacheStorage {
  get<Value>(url: string): Promise<CacheEntry<Value> | undefined>
  put<Value>(entry: CacheEntry<Value>): Promise<void>
  clear(): Promise<void>
  /** Removes the oldest entries until at most `max` remain. */
  trim(max: number): Promise<void>
}

export const READ_CACHE_DATABASE = 'sepia-read-cache'
export const READ_CACHE_VERSION = 1
export const READ_CACHE_STORE = 'reads'
/** The persisted store keeps the newest 200 aggregate answers. */
export const READ_CACHE_MAX_ENTRIES = 200
/** An answer larger than this (as JSON) is cached in memory only. */
export const READ_CACHE_MAX_BYTES = 512 * 1024
/** Answers held in memory for the tab's lifetime (request details, log pages); the oldest are dropped beyond it. */
export const READ_CACHE_MAX_MEMORY = 500

const PERSISTED_PATHS = [
  '/api/v1/analytics',
  '/api/v1/analytics/activity',
  '/api/v1/usage',
  '/api/v1/usage/series',
  '/api/v1/keys/usage',
  '/api/v1/traffic',
]

/** The aggregate reads that may persist; request rows, keys and the live lanes never do. */
export function persistsAggregate(url: string): boolean {
  return PERSISTED_PATHS.includes(url.split('?')[0] ?? '')
}

/** In-memory storage for browsers without IndexedDB (private modes). */
export function memoryStorage(): CacheStorage {
  const entries = new Map<string, CacheEntry>()
  return {
    async get<Value>(url: string) {
      return entries.get(url) as CacheEntry<Value> | undefined
    },
    async put(entry) {
      entries.set(entry.url, entry)
    },
    async clear() {
      entries.clear()
    },
    async trim(max) {
      if (entries.size <= max) return
      const oldest = [...entries.values()]
        .sort((a, b) => a.at - b.at)
        .slice(0, entries.size - max)
      for (const entry of oldest) entries.delete(entry.url)
    },
  }
}

type StoreRunner = (store: IDBObjectStore) => IDBRequest

/**
 * The IndexedDB-backed store, or null when the browser has no IndexedDB.
 * A database that cannot be opened makes every operation fail quietly, so the
 * cache degrades to memory instead of breaking the reads it serves.
 */
export function indexedDbStorage(factory: IDBFactory | undefined = globalThis.indexedDB): CacheStorage | null {
  if (!factory) return null
  const database = new Promise<IDBDatabase>((resolve, reject) => {
    const request = factory.open(READ_CACHE_DATABASE, READ_CACHE_VERSION)
    request.onupgradeneeded = () => {
      request.result.createObjectStore(READ_CACHE_STORE, { keyPath: 'url' }).createIndex('at', 'at')
    }
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => reject(request.error ?? new Error('read cache unavailable'))
    request.onblocked = () => reject(new Error('read cache blocked'))
  }).catch(() => null)
  const run = async (mode: IDBTransactionMode, body: StoreRunner): Promise<unknown> => {
    const db = await database
    if (!db) throw new Error('read cache unavailable')
    return new Promise((resolve, reject) => {
      const transaction = db.transaction(READ_CACHE_STORE, mode)
      const request = body(transaction.objectStore(READ_CACHE_STORE))
      transaction.oncomplete = () => resolve(request.result)
      transaction.onerror = () => reject(transaction.error ?? new Error('read cache write failed'))
      transaction.onabort = () => reject(transaction.error ?? new Error('read cache write aborted'))
    })
  }
  return {
    async get<Value>(url: string) {
      return (await run('readonly', (store) => store.get(url))) as CacheEntry<Value> | undefined
    },
    async put(entry) {
      await run('readwrite', (store) => store.put(entry))
    },
    async clear() {
      await run('readwrite', (store) => store.clear())
    },
    async trim(max) {
      const count = (await run('readonly', (store) => store.count())) as number
      if (count <= max) return
      let excess = count - max
      const oldest: IDBValidKey[] = []
      await run('readonly', (store) => {
        const request = store.index('at').openCursor()
        request.onsuccess = () => {
          const cursor = request.result
          if (cursor && excess > 0) {
            oldest.push(cursor.primaryKey)
            excess -= 1
            cursor.continue()
          }
        }
        return request
      })
      await run('readwrite', (store) => {
        for (const key of oldest) store.delete(key)
        return store.count()
      })
    },
  }
}

export class ReadCache {
  private readonly memory = new Map<string, CacheEntry>()
  private readonly latest = new Map<string, number>()
  private readonly lookups = new Map<string, Promise<unknown>>()
  private sequence = 0
  private generation = 0
  private clearing = false
  private readonly storage: CacheStorage
  private readonly now: () => number

  constructor(storage: CacheStorage, now: () => number = Date.now) {
    this.storage = storage
    this.now = now
  }

  /** The answer served earlier in this tab. */
  peek<Value>(url: string): CacheEntry<Value> | undefined {
    return this.memory.get(url) as CacheEntry<Value> | undefined
  }

  /** Capture request order before awaiting either the cache or the network. */
  beginRequest(url: string) {
    const generation = this.generation
    const id = ++this.sequence
    this.latest.set(url, id)
    const current = () => generation === this.generation && this.latest.get(url) === id
    return {
      current,
      remember: (value: unknown, persist = false) => {
        if (current()) this.remember(url, value, persist)
      },
      finish: () => {
        if (current()) this.latest.delete(url)
      },
    }
  }

  /** Memory first, then the persisted store. */
  async get<Value>(url: string, accept?: (value: Value) => boolean): Promise<CacheEntry<Value> | undefined> {
    const held = this.peek<Value>(url)
    if (held) return accept?.(held.value) === false ? undefined : held
    // Nothing may be promoted from the persisted store while a clear() runs.
    if (this.clearing) return undefined
    const lookup = this.storage.get<Value>(url).catch(() => undefined)
    this.lookups.set(url, lookup)
    const stored = await lookup
    // A newer lookup, a fresh answer, or clear() invalidates this read.
    if (this.lookups.get(url) !== lookup) return
    this.lookups.delete(url)
    // A superseded read must not promote an old persisted answer over fresh data.
    if (stored && accept?.(stored.value) === false) return undefined
    if (stored) this.memory.set(url, stored as CacheEntry)
    return stored
  }

  /** Keeps one answer; `persist` also stores it durably when it is an aggregate. */
  remember<Value>(url: string, value: Value, persist = false): void {
    this.lookups.delete(url)
    const entry: CacheEntry<Value> = { url, value, at: this.now() }
    this.memory.delete(url)
    this.memory.set(url, entry as CacheEntry)
    while (this.memory.size > READ_CACHE_MAX_MEMORY) {
      const oldest = this.memory.keys().next()
      if (oldest.done) break
      this.memory.delete(oldest.value)
    }
    if (!persist || !fitsBudget(value)) return
    void this.storage
      .put(entry)
      .then(() => this.storage.trim(READ_CACHE_MAX_ENTRIES))
      .catch(() => {})
  }

  async clear(): Promise<void> {
    const generation = ++this.generation
    this.latest.clear()
    this.lookups.clear()
    this.memory.clear()
    this.clearing = true
    await this.storage.clear().catch(() => {})
    if (generation === this.generation) this.clearing = false
  }
}

function fitsBudget(value: unknown): boolean {
  try {
    return JSON.stringify(value).length <= READ_CACHE_MAX_BYTES
  } catch {
    return false
  }
}

export const readCache = new ReadCache(indexedDbStorage() ?? memoryStorage())
