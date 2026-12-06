// Live request-log helpers (Issue #10): in-flight rows spin with a locally
// ticking duration, and the gateway's in-memory progress snapshot overlays
// real numbers on them. `outputChars` is accumulated delta TEXT (code points),
// never tokens — OpenAI/Responses upstreams report usage only in the final
// frame — so the console renders 字/c/s while active and swaps in the
// authoritative tokens when the terminal row arrives.

import type { RequestRecord } from './workspace.tsx'
import type { ApiLiveRequest } from './api.ts'
import { isActiveStatus } from './status.ts'

export type LiveRequestProgress = {
  requestId: string
  inputTokens: number
  outputTokens: number
  cachedTokens: number
  cacheWriteTokens: number
  reasoningTokens: number
  outputChars: number
}

export function hasActiveRequests(rows: readonly Pick<RequestRecord, 'status'>[]): boolean {
  return rows.some((row) => isActiveStatus(row.status))
}

export function mapLiveRequest(entry: ApiLiveRequest): LiveRequestProgress {
  return {
    requestId: entry.request_id,
    inputTokens: entry.input_tokens ?? 0,
    outputTokens: entry.output_tokens ?? 0,
    cachedTokens: entry.cached_tokens ?? 0,
    cacheWriteTokens: entry.cache_write_tokens ?? 0,
    reasoningTokens: entry.reasoning_tokens ?? 0,
    outputChars: entry.output_chars ?? 0,
  }
}

export function liveProgressMap(entries: readonly ApiLiveRequest[]): Map<string, LiveRequestProgress> {
  return new Map(entries.map((entry) => [entry.request_id, mapLiveRequest(entry)]))
}

/**
 * Seconds since the request started, floored at 0. An unparseable timestamp
 * yields null so the caller can render a dash instead of a fabricated number;
 * clock skew between browser and gateway never renders a negative duration.
 */
export function elapsedSeconds(createdAt: string, nowMs: number): number | null {
  const started = Date.parse(createdAt)
  if (Number.isNaN(started)) return null
  return Math.max(0, Math.floor((nowMs - started) / 1000))
}

/** Compact duration for the live card: `42s`, then `2m05s` past a minute. */
export function formatElapsedSeconds(seconds: number): string {
  if (seconds < 60) return `${seconds}s`
  const minutes = Math.floor(seconds / 60)
  return `${minutes}m${String(seconds % 60).padStart(2, '0')}s`
}

/**
 * Live text speed in code points per second since the first upstream byte.
 * Null until there is something to measure (no chars yet, or the first-byte
 * time has not elapsed) — never a fabricated rate.
 */
export function liveCharsPerSecond(
  progress: LiveRequestProgress,
  elapsedMs: number,
  firstByteMs: number | null,
): number | null {
  if (progress.outputChars <= 0 || firstByteMs === null || Number.isNaN(elapsedMs)) return null
  const generationMs = elapsedMs - firstByteMs
  if (generationMs <= 0) return null
  return (progress.outputChars / generationMs) * 1000
}