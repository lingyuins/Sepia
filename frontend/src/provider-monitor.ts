export type ProviderMonitorTrendCheck = {
  checkedAt: string
  status: string
  latencyMs: number | null
  error: string
}

export function monitorHistoryCells<T>(checks: readonly T[], count: number): (T | null)[] {
  const width = Math.max(0, Math.floor(count))
  if (!width) return []
  const start = Math.max(0, checks.length - width)
  const recent = checks.slice(start)
  return Array.from({ length: width }, (_, index) => recent[index - (width - recent.length)] ?? null)
}

export function monitorCardLayout(index: number, count: number): 'featured' | 'compact' {
  return index < Math.min(2, count) ? 'featured' : 'compact'
}
