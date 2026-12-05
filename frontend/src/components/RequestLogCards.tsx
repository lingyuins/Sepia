import {
  ArrowDownToLine,
  ArrowRight,
  ArrowUpFromLine,
  Brain,
  ChevronRight,
  Clock,
  Cpu,
  DollarSign,
  Gauge,
  Globe,
  KeyRound,
  Percent,
  Sigma,
  Zap,
} from 'lucide-react'
import { useTranslation, useLocale, type RequestRecord } from '../workspace'
import { formatRequestDateTime } from '../analytics'
import { isActiveStatus, statusMeta } from '../status'
import { cacheHitRate, formatTps } from './RequestDetails'
import { realInputTokens, requestTotalTokens } from '../request-tokens'
import {
  elapsedSeconds,
  formatElapsedSeconds,
  liveCharsPerSecond,
  type LiveRequestProgress,
} from '../request-live'
import { StatusBadge } from './UI'
import { ModelAvatar, getModelBrand, resolveBrandColor } from '../model-brand'

// Octopus-style log card: brand avatar + requested model → endpoint → channel
// chain, then a compact colored metric grid (ported from Octopus LogCard).
// Only recorded values are shown — no invented telemetry.

const endpointMeta: Record<string, { label: 'logEndpointChatFull' | 'logEndpointMessages' | 'logEndpointResponses' | 'logEndpointGemini'; color: string }> = {
  openai: { label: 'logEndpointChatFull', color: '#10a37f' },
  'openai-responses': { label: 'logEndpointResponses', color: '#0ea5e9' },
  anthropic: { label: 'logEndpointMessages', color: '#d7765a' },
  gemini: { label: 'logEndpointGemini', color: '#4285f4' },
}

function formatCost(cost: string): string {
  const value = Number(cost.replace('$', ''))
  if (!Number.isFinite(value)) return cost
  if (value === 0) return '$0.00'
  if (value >= 1) return `$${value.toFixed(2)}`
  return `$${Number(value.toPrecision(2))}`
}

// Octopus formatCount parity with the reference screenshot: the Chinese UI
// shows 万/亿 (the original gates this on chinaMode, which Sepia does not
// carry — zh locale is the stand-in), other locales use compact K/M/B.
function formatCount(value: number, locale: string): string {
  if (locale.startsWith('zh')) {
    if (value >= 100_000_000) return `${(value / 100_000_000).toFixed(2)} 亿`
    if (value >= 10_000) return `${(value / 10_000).toFixed(2)} 万`
    return value.toLocaleString(locale)
  }
  if (value >= 1_000_000_000) return `${(value / 1_000_000_000).toFixed(2)}B`
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(2)}M`
  if (value >= 1_000) return `${(value / 1_000).toFixed(2)}K`
  return value.toLocaleString(locale)
}

export function RequestLogCards({
  rows,
  onSelect,
  isDark,
  live,
  nowMs,
}: {
  rows: RequestRecord[]
  onSelect: (row: RequestRecord) => void
  isDark: boolean
  live?: Map<string, LiveRequestProgress>
  nowMs?: number
}) {
  const t = useTranslation()
  const locale = useLocale()
  const number = (value: number) => formatCount(value, locale)

  if (!rows.length) {
    return <div className="log-cards-empty">{t('noRequestMatch')}</div>
  }

  return (
    <div className="log-cards">
      {rows.map((row) => {
        const brand = getModelBrand(row.requestedModel)
        const brandColor = resolveBrandColor(brand.color, isDark)
        const endpoint = endpointMeta[row.protocol] || endpointMeta.openai
        const failed = statusMeta(row.status).tone === 'danger'
        // The gateway normalizes every protocol so `inputTokens` already
        // includes cache reads and writes — see request-tokens.ts.
        const realInput = realInputTokens(row)
        const totalTokens = requestTotalTokens(row)
        const active = isActiveStatus(row.status)
        const progress = active ? live?.get(row.id) : undefined
        const elapsed = active && nowMs !== undefined ? elapsedSeconds(row.createdAt, nowMs) : null
        const charsPerSecond =
          active && progress && nowMs !== undefined
            ? liveCharsPerSecond(progress, nowMs - Date.parse(row.createdAt), row.firstByteMs)
            : null
        // In-flight cards show real progress only: the locally ticking elapsed
        // time, the gateway's live delta-text count (字, never invented tokens)
        // and whatever usage the upstream has actually reported so far. Cost
        // and total tokens stay hidden until the terminal row bills them.
        const metrics: { icon: typeof Clock; color: string; text: string; title: string; strong?: string }[] = active
          ? [
              { icon: Clock, color: brandColor, text: formatRequestDateTime(row.createdAt, locale), title: t('time') },
              { icon: KeyRound, color: '#f97316', text: row.key, title: t('apiKey') },
              ...(row.clientIp ? [{ icon: Globe, color: '#0ea5e9', text: row.clientIp, title: t('clientIp') }] : []),
              ...(row.firstByteMs !== null ? [{ icon: Zap, color: '#f59e0b', text: `${t('logFirstByte')} ${row.firstByteMs < 1000 ? `${row.firstByteMs}ms` : `${(row.firstByteMs / 1000).toFixed(2)}s`}`, title: t('firstByte') }] : []),
              { icon: Cpu, color: '#3b82f6', text: `${t('logElapsed')} ${elapsed === null ? '—' : formatElapsedSeconds(elapsed)}`, title: t('logElapsed') },
              { icon: ArrowUpFromLine, color: '#a855f7', text: `${t('logOutputChars')} ${number(progress?.outputChars ?? 0)}${t('logOutputCharsUnit')}`, title: t('logOutputChars') },
              ...(charsPerSecond !== null ? [{ icon: Gauge, color: '#84cc16', text: `${charsPerSecond.toFixed(1)} c/s`, title: t('logCharsPerSecond') }] : []),
              ...(progress && progress.inputTokens > 0 ? [{ icon: ArrowDownToLine, color: '#22c55e', text: `${t('logLiveInput')} ${number(progress.inputTokens)}`, title: t('logLiveInput') }] : []),
              ...(progress && progress.cachedTokens > 0 ? [{ icon: ArrowDownToLine, color: '#14b8a6', text: `${t('cachedTokens')} ${number(progress.cachedTokens)}`, title: t('cachedTokens') }] : []),
              ...(progress && progress.outputTokens > 0 ? [{ icon: Sigma, color: '#f43f5e', text: `${t('logOutput')} ${number(progress.outputTokens)}`, title: t('logOutput'), strong: 'log-metric-rose' }] : []),
            ]
          : [
              { icon: Clock, color: brandColor, text: formatRequestDateTime(row.createdAt, locale), title: t('time') },
              { icon: KeyRound, color: '#f97316', text: row.key, title: t('apiKey') },
              ...(row.clientIp ? [{ icon: Globe, color: '#0ea5e9', text: row.clientIp, title: t('clientIp') }] : []),
              ...(row.firstByteMs !== null ? [{ icon: Zap, color: '#f59e0b', text: `${t('logFirstByte')} ${row.firstByteMs < 1000 ? `${row.firstByteMs}ms` : `${(row.firstByteMs / 1000).toFixed(2)}s`}`, title: t('firstByte') }] : []),
              { icon: Cpu, color: '#3b82f6', text: `${t('logTotalTime')} ${row.latencyMs < 1000 ? `${row.latencyMs}ms` : `${(row.latencyMs / 1000).toFixed(2)}s`}`, title: t('latency') },
              { icon: Gauge, color: '#84cc16', text: `${t('logTps')} ${formatTps(row)}`, title: t('tps') },
              ...(row.cachedTokens > 0 ? [{ icon: Percent, color: '#14b8a6', text: `${t('cacheHitRate')} ${cacheHitRate(row)}`, title: t('cacheHitRate') }] : []),
              { icon: ArrowDownToLine, color: '#22c55e', text: `${row.cachedTokens > 0 || row.cacheWriteTokens > 0 ? t('logRealInput') : t('logInput')} ${number(realInput)}`, title: row.cachedTokens > 0 || row.cacheWriteTokens > 0 ? t('logRealInput') : t('logInput') },
              ...(row.cachedTokens > 0 ? [{ icon: ArrowDownToLine, color: '#14b8a6', text: `${t('cachedTokens')} ${number(row.cachedTokens)}`, title: t('cachedTokens') }] : []),
              ...(row.cacheWriteTokens > 0 ? [{ icon: ArrowDownToLine, color: '#0d9488', text: `${t('cacheWriteTokens')} ${number(row.cacheWriteTokens)}`, title: t('cacheWriteTokens') }] : []),
              { icon: ArrowUpFromLine, color: '#a855f7', text: `${t('logOutput')} ${number(row.outputTokens)}`, title: t('logOutput') },
              { icon: Sigma, color: '#f43f5e', text: `${t('totalTokens')} ${number(totalTokens)}`, title: t('totalTokens'), strong: 'log-metric-rose' },
              { icon: DollarSign, color: '#10b981', text: `${t('logCost')} ${formatCost(row.cost)}`, title: t('estimatedCost'), strong: 'log-metric-emerald' },
              ...(row.reasoningTokens > 0 ? [{ icon: Brain, color: '#6366f1', text: `${t('logReasoning')} ${number(row.reasoningTokens)}${t('logReasoningUnit')}`, title: t('reasoningTokens') }] : []),
            ]
        return (
          <article
            key={row.id}
            className={`log-card ${failed ? 'log-card-error' : ''} ${active ? 'log-card-live' : ''}`}
            onClick={() => onSelect(row)}
            onKeyDown={(event) => {
              if (event.key === 'Enter' || event.key === ' ') {
                event.preventDefault()
                onSelect(row)
              }
            }}
            role="button"
            tabIndex={0}
            aria-label={t('requestDetails')}
          >
            <div className="log-card-head">
              <ModelAvatar model={row.requestedModel} size={36} isDark={isDark} />
              <div className="log-card-chain">
                <strong className="mono" title={row.requestedModel}>{row.requestedModel}</strong>
                <ArrowRight size={13} aria-hidden="true" />
                <span className="log-badge" style={{ background: `${endpoint.color}1f`, color: endpoint.color }}>
                  {t(endpoint.label)}
                </span>
                {row.provider && (
                  <>
                    <ArrowRight size={13} aria-hidden="true" />
                    <span className="log-badge" style={{ background: `${brandColor}1f`, color: brandColor }} title={row.provider}>
                      {row.provider}
                    </span>
                  </>
                )}
                {row.model !== row.requestedModel && row.model !== 'unknown' && (
                  <span className="log-card-resolved mono" title={row.model}>{row.model}</span>
                )}
                {row.status !== 'success' && <StatusBadge status={row.status} />}
                <ChevronRight size={15} className="log-card-open" aria-hidden="true" />
              </div>
            </div>
            <div className="log-card-metrics tabular">
              {metrics.map((metric, index) => (
                <span key={index} className={`log-metric ${metric.strong || ''}`} title={metric.title}>
                  <metric.icon size={13} style={{ color: metric.color }} aria-hidden="true" />
                  <span className="log-metric-text">{metric.text}</span>
                </span>
              ))}
            </div>
            {row.errors.length > 0 && (
              <div className="log-card-errors">
                {row.errors.map((error, index) => (
                  <p key={index} className="log-card-error-text mono">{error}</p>
                ))}
              </div>
            )}
          </article>
        )
      })}
    </div>
  )
}