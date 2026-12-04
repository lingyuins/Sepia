// Token arithmetic shared by the request log cards and the request details
// dialog. The gateway normalizes every upstream protocol so `inputTokens`
// already contains the cache reads AND the cache writes (Anthropic's exclusive
// `input_tokens` is folded in), which makes one formula correct everywhere —
// no per-protocol branch may come back.

export type RequestTokenRow = {
  inputTokens: number
  outputTokens: number
  cachedTokens: number
  cacheWriteTokens: number
}

/** Tokens that were actually sent as fresh prompt, i.e. not served from or
 * written to the cache. Clamped at 0 so an upstream that reports more cached
 * than input tokens can never render a negative number. */
export function realInputTokens(row: RequestTokenRow): number {
  return Math.max(0, row.inputTokens - row.cachedTokens - row.cacheWriteTokens)
}

/** Total tokens billed for the request: the whole input (cache reads and
 * writes included) plus the output. */
export function requestTotalTokens(row: RequestTokenRow): number {
  return row.inputTokens + row.outputTokens
}

/** Cache reads over the whole input; null when there is no input at all. */
export function requestCacheHitRate(row: RequestTokenRow): number | null {
  return row.inputTokens > 0 ? row.cachedTokens / row.inputTokens : null
}
