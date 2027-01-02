import { ApiError } from './api.ts'
import type { WindowEcho } from './analytics.ts'
import { heatmapBuckets } from './overview-heatmap.ts'

/** The key-login panel of one client key (`GET /api/v1/auth/key`): that key's own limits, its all-time usage and the quota counters its limits are checked against. */
export type KeyPanelData = {
  key: {
    id: number
    name: string
    expires_at: string | null
    models: string[]
    token_limit: number
    max_amount_micros: number
    rpm: number
    tpm: number
  }
  usage: {
    requests: number
    successful: number
    input_tokens: number
    output_tokens: number
    cost_micros: number
    avg_first_byte_ms: number | null
    last_active: string | null
    /** Days of request history the gateway keeps; 0 keeps it forever. The figures above cover that history. */
    retention_days: number
  }
  quota: { token_limit_used: number; amount_used_today_micros: number; rpm_used: number; tpm_used: number }
  /** The per-model limits of the key's policy the key may call, each with its current-minute counters. A gateway without them sends an empty list or nothing. */
  model_quotas?: { model: string; rpm: number; tpm: number; rpm_used: number; tpm_used: number }[]
}

export const KEY_PANEL_PATH = '/api/v1/auth/key'
export const KEY_REQUESTS_PATH = '/api/v1/auth/key/requests'
export const KEY_SERIES_PATH = '/api/v1/auth/key/series'

/** Reads recent requests and the trend independently so one response cannot discard the other. */
export async function readKeyPanelExtras(
  api: <T>(path: string, request: RequestInit) => Promise<T>,
  key: string,
  period: KeySeriesPeriod,
  recentLimit = 20,
): Promise<{ requests?: KeyRecentRequest[]; usage?: KeyUsageSeriesResponse; errors: unknown[] }> {
  const request = keyPanelRequest(key)
  const [requests, usage] = await Promise.allSettled([
    api<KeyRecentRequestsResponse>(`${KEY_REQUESTS_PATH}?limit=${recentLimit}`, request),
    api<KeyUsageSeriesResponse>(`${KEY_SERIES_PATH}?period=${encodeURIComponent(period)}`, request),
  ])
  return {
    requests: requests.status === 'fulfilled' ? requests.value.requests : undefined,
    usage: usage.status === 'fulfilled' ? usage.value : undefined,
    errors: [requests, usage].flatMap((result) => result.status === 'rejected' ? [result.reason] : []),
  }
}

/** One row of the key's recent-requests list (`GET /api/v1/auth/key/requests`): the key holder's own traffic — time, model, status, latency, tokens and cost, never upstream or client details. */
export type KeyRecentRequest = {
  id: string
  created_at: string
  model: string
  status: string
  latency_ms: number
  input_tokens: number
  output_tokens: number
  cost_micros: number
}

export type KeyRecentRequestsResponse = { requests: KeyRecentRequest[] }

/** The trend windows the key panel offers. */
export const keySeriesPeriods = ['24 hours', '7 days', '30 days'] as const
export type KeySeriesPeriod = (typeof keySeriesPeriods)[number]

/** One usage bucket of the key's own trend (`GET /api/v1/auth/key/series`). Buckets without traffic are omitted — the console zero-fills them. */
export type KeyUsageSeriesRow = {
  time: string
  requests: number
  input_tokens: number
  output_tokens: number
  cost_micros: number
}

export type KeyUsageSeriesResponse = {
  period: string
  window: WindowEcho
  series: KeyUsageSeriesRow[]
}

/** One contiguous trend bucket: tokens are input + output; a quiet bucket is zero. */
export type KeyUsageBucket = { time: string; requests: number; tokens: number; cost_micros: number }

/** The key's trend on the gateway's own contiguous grid (the response's `window` echo bounds it; missing buckets are zero). Rows outside the window are not drawn. Without a response the legacy sliding 24-hour grid answers all zeros. */
export function keySeriesBuckets(
  response: KeyUsageSeriesResponse | null | undefined,
  now: Date,
): KeyUsageBucket[] {
  const rows = response?.series ?? []
  const points = rows.map((row) => ({ time: row.time, requests: row.requests }))
  const byTime = new Map(rows.map((row) => [row.time, row]))
  return heatmapBuckets(response?.period ?? '24 hours', points, now, undefined, response?.window).map((bucket) => {
    const row = byTime.get(bucket.time)
    return {
      time: bucket.time,
      requests: bucket.requests,
      tokens: row ? row.input_tokens + row.output_tokens : 0,
      cost_micros: row?.cost_micros ?? 0,
    }
  })
}

/** Where the tab keeps the client key it signed in with: session storage, so the key leaves when the tab closes. */
const STORAGE_KEY = 'sepia.key-login.v1'

type KeyStorage = Pick<Storage, 'getItem' | 'setItem' | 'removeItem'>

function sessionStore(): KeyStorage | undefined {
  try {
    return typeof sessionStorage === 'undefined' ? undefined : sessionStorage
  } catch {
    return undefined
  }
}

export function readStoredKey(storage: KeyStorage | undefined = sessionStore()): string {
  try {
    return storage?.getItem(STORAGE_KEY) ?? ''
  } catch {
    return ''
  }
}

export function storeKey(key: string, storage: KeyStorage | undefined = sessionStore()): void {
  try {
    storage?.setItem(STORAGE_KEY, key)
  } catch {}
}

export function clearStoredKey(storage: KeyStorage | undefined = sessionStore()): void {
  try {
    storage?.removeItem(STORAGE_KEY)
  } catch {}
}

export type KeyRestoreNotice = 'keyLoginBlocked' | 'keyPanelRestoreFailed'

/** Only a rejected key is forgotten. Other failures offer a retry without exposing the response. */
export function handleKeyRestoreError(cause: unknown, storage?: KeyStorage): KeyRestoreNotice | null {
  if (cause instanceof ApiError) {
    if (cause.status === 401 || cause.status === 403) {
      clearStoredKey(storage)
      return null
    }
    if (cause.status === 429) return 'keyLoginBlocked'
  }
  return 'keyPanelRestoreFailed'
}

/** The request that reads the panel of `key`: the key itself is the credential, as in an inference call. */
export function keyPanelRequest(key: string): RequestInit {
  return { headers: { authorization: `Bearer ${key.trim()}` } }
}

export type KeyExpiry = { at: Date | null; daysLeft: number | null; expired: boolean }

/** When a key expires, counted in whole days from `now`; a key without an expiry has neither a date nor days left. */
export function keyExpiry(expiresAt: string | null, now: number): KeyExpiry {
  const at = expiresAt ? new Date(expiresAt) : null
  if (!at || Number.isNaN(at.getTime())) return { at: null, daysLeft: null, expired: false }
  return {
    at,
    expired: at.getTime() <= now,
    daysLeft: Math.ceil((at.getTime() - now) / 86_400_000),
  }
}

/** Share of a limit that is used, 0–100; `null` while the limit is off (0). */
export function limitProgress(used: number, limit: number): number | null {
  if (!(limit > 0)) return null
  return Math.min(100, Math.max(0, (used / limit) * 100))
}
