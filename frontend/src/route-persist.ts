import type { RouteRule } from './workspace'

/** A route patch, or a function computing one from the latest committed/pending route. */
export type RouteEdit = Partial<RouteRule> | ((latest: RouteRule) => Partial<RouteRule>)

type Entry = {
  /** Explicitly edited fields stay authoritative through intermediate SSE refreshes. */
  edited: Partial<RouteRule>
  /** Optimistic route: latest committed state plus every pending edit. */
  current: RouteRule
  /** There are edits not yet included in a save call. */
  pending: Partial<RouteRule> | null
  saving: boolean
}

type RouteUpdateQueueOptions = {
  save: (route: RouteRule, changes: Partial<RouteRule>) => Promise<void>
  reload: () => Promise<void>
  onChange?: (overlays: ReadonlyMap<number, RouteRule>) => void
  onError?: (cause: unknown) => void
}

/**
 * Serializes and coalesces full-route PUTs per route. Each save is built from
 * the latest committed or pending route, additional edits during a save merge
 * into one follow-up save, server refreshes rebase pending edits rather than
 * discarding them, and a failed save drops the optimistic state and re-reads.
 */
export class RouteUpdateQueue {
  private entries = new Map<number, Entry>()
  private tasks = new Set<Promise<void>>()
  private options: RouteUpdateQueueOptions

  constructor(options: RouteUpdateQueueOptions) {
    this.options = options
  }

  /** The latest optimistic or committed view known for a route. */
  peek(route: RouteRule): RouteRule {
    return this.entries.get(route.id)?.current ?? route
  }

  /** Current optimistic overlays; empty when every route has settled. */
  overlays(): Map<number, RouteRule> {
    const result = new Map<number, RouteRule>()
    for (const [id, entry] of this.entries) result.set(id, entry.current)
    return result
  }

  /**
   * Apply an edit immediately against the latest route state, expose it as an
   * overlay, and queue a save. Rapid edits on the same route coalesce.
   */
  enqueue(route: RouteRule, edit: RouteEdit): void {
    const id = route.id
    const existing = this.entries.get(id)
    const current = existing?.current ?? route
    const patch = typeof edit === 'function' ? edit(current) : edit
    const next = { ...current, ...patch }
    if (JSON.stringify(next) === JSON.stringify(current)) return
    const entry = existing ?? { edited: {}, current: route, pending: null, saving: false }
    if (!existing) this.entries.set(id, entry)
    entry.current = next
    entry.edited = { ...entry.edited, ...patch }
    entry.pending = { ...entry.pending, ...patch }
    this.publish()
    if (!entry.saving) this.schedule(id)
  }

  /**
   * Rebase pending edits onto refreshed server routes so an unrelated server
   * field change survives while local pending fields remain visible.
   */
  sync(routes: readonly RouteRule[]): Map<number, RouteRule> {
    const byId = new Map(routes.map((route) => [route.id, route]))
    let changed = false
    for (const [id, entry] of this.entries) {
      const server = byId.get(id)
      if (!server) continue
      const next = { ...server, ...entry.edited }
      if (JSON.stringify(next) !== JSON.stringify(entry.current)) {
        entry.current = next
        changed = true
      }
    }
    if (changed) this.publish()
    return this.overlays()
  }

  /** Resolves when every queued save and its reconciliation have finished. */
  async whenIdle(): Promise<void> {
    while (this.tasks.size) await Promise.all([...this.tasks])
  }

  private publish() {
    this.options.onChange?.(this.overlays())
  }

  private schedule(id: number) {
    const task = this.flush(id).finally(() => {
      this.tasks.delete(task)
    })
    this.tasks.add(task)
  }

  private async flush(id: number): Promise<void> {
    const entry = this.entries.get(id)
    if (!entry || entry.saving) return
    entry.saving = true
    try {
      while (this.entries.get(id) === entry) {
        if (entry.pending) {
          const changes = entry.pending
          entry.pending = null
          const target = entry.current
          try {
            await this.options.save(target, changes)
          } catch (cause) {
            // Drop pending edits and re-read the authoritative route.
            if (this.entries.get(id) === entry) this.entries.delete(id)
            this.publish()
            this.options.onError?.(cause)
            try {
              await this.options.reload()
            } catch (reloadCause) {
              this.options.onError?.(reloadCause)
            }
            return
          }
          continue
        }
        // No unsent edits: reconcile the optimistic state with the server once.
        try {
          await this.options.reload()
        } catch (cause) {
          this.options.onError?.(cause)
          if (this.entries.get(id) === entry) this.entries.delete(id)
          this.publish()
          return
        }
        if (!entry.pending) {
          if (this.entries.get(id) === entry) this.entries.delete(id)
          this.publish()
          return
        }
      }
    } finally {
      if (this.entries.get(id) === entry) entry.saving = false
    }
  }
}
