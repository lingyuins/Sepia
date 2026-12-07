import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { ArrowUpDown, Calendar, Layers, RefreshCw } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { api } from '../api'
import { analyticsPeriodLabelKey, analyticsPeriods } from '../analytics'
import type { TranslationKey } from '../i18n'
import {
  cacheReadRate,
  clientFamily,
  formatFirstByteMs,
  formatLastActive,
  formatCostMicros,
  formatCount,
  formatShare,
  rankUsageGroups,
  reasoningShare,
  shareOf,
  successRate,
  usageDimensions,
  usageLabel,
  type UsageDimension,
  type UsageGroup,
  type UsageMetric,
  type UsageResponse,
} from '../usage'
import { InfoTip, SectionHeading } from '../components/UI'
import { Dropdown } from '../components/Dropdown'

const dimensionKeys: Record<UsageDimension, TranslationKey> = {
  key: 'usageKey',
  model: 'usageModel',
  upstream_model: 'usageUpstreamModel',
  provider: 'usageProvider',
  route: 'usageRoute',
  client: 'usageClient',
}

const metricKeys: Record<UsageMetric, TranslationKey> = {
  cost: 'cost',
  tokens: 'tokens',
  requests: 'requestCount',
  output: 'outputTokens',
}

// Insights is the multi-dimensional usage table (the reference console lists
// it under Analytics): the same server-side window aggregate the MCP
// `get_usage` tool exposes, grouped by key, model, provider or route.
export function InsightsView() {
  const t = useTranslation()
  const locale = useLocale()
  // The routing map's client cards land here on the client dimension: a
  // `#Insights?group=client` hash seeds the grouping once per navigation.
  const [dimension, setDimension] = useState<UsageDimension>(() =>
    new URLSearchParams(window.location.hash.split('?')[1] ?? '').get('group') === 'client'
      ? 'client'
      : 'key',
  )
  const [period, setPeriod] = useState('30 days')
  const [metric, setMetric] = useState<UsageMetric>('cost')
  const [data, setData] = useState<UsageResponse | null>(null)
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const sequence = useRef(0)

  const load = useCallback(async () => {
    const current = ++sequence.current
    setState('loading')
    try {
      const result = await api<UsageResponse>(
        `/api/v1/usage?period=${encodeURIComponent(period)}&group_by=${dimension}`,
      )
      if (current !== sequence.current) return
      setData(result)
      setState('ready')
    } catch {
      if (current === sequence.current) setState('error')
    }
  }, [dimension, period])

  useEffect(() => {
    setData(null)
    void load()
    return () => { ++sequence.current }
  }, [load])

  const groups = useMemo(() => (data ? rankUsageGroups(data.groups, metric) : []), [data, metric])
  const totals = data?.totals

  return (
    <>
      <SectionHeading
        eyebrow={t('insights')}
        title={t('insights')}
        description={t('insightsSubtitle')}
        action={
          <button type="button" className="button" onClick={() => void load()}>
            <RefreshCw size={15} />
            {t('refresh')}
          </button>
        }
      />

      <div className="toolbar-row glass-panel">
        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<Calendar size={13} />}
          label={t('usagePeriod')}
          value={period}
          options={analyticsPeriods.map((item) => ({
            value: item,
            label: t(analyticsPeriodLabelKey(item)),
          }))}
          onChange={setPeriod}
        />
        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<Layers size={13} />}
          label={t('dimension')}
          value={dimension}
          options={usageDimensions.map((item) => ({
            value: item,
            label: t(dimensionKeys[item]),
          }))}
          onChange={(value) => setDimension(value as UsageDimension)}
        />
        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<ArrowUpDown size={13} />}
          label={t('sortBy')}
          value={metric}
          options={(Object.keys(metricKeys) as UsageMetric[]).map((item) => ({
            value: item,
            label: t(metricKeys[item]),
          }))}
          onChange={(value) => setMetric(value as UsageMetric)}
        />
      </div>

      <section className="settings-card glass-panel">
        {state === 'error' ? (
          <div className="empty-state">
            <p>{t('usageLoadFailed')}</p>
            <button type="button" className="button" onClick={() => void load()}>
              {t('retry')}
            </button>
          </div>
        ) : (
          <div className="table-scroll">
            <table className="requests-table overview-table usage-table">
              <thead>
                <tr>
                  <th>{t(dimensionKeys[dimension])}</th>
                  <th>{t('requestCount')}</th>
                  <th>{t('successRate')}</th>
                  <th>{t('inputTokens')}</th>
                  <th>{t('outputTokens')}</th>
                  <th>{t('cachedTokens')}</th>
                  <th>
                    {t('cacheReadRate')}
                    <InfoTip text={t('insightsCacheNote')} />
                  </th>
                  <th>{t('reasoningTokens')}</th>
                  <th>{t('reasoningShare')}</th>
                  <th>{t('cost')}</th>
                  <th>{t('share')}</th>
                  <th>{t('avgCost')}</th>
                  <th>{t('avgFirstByte')}</th>
                  <th>{t('lastActive')}</th>
                </tr>
              </thead>
              <tbody>
                {groups.map((group: UsageGroup, index: number) => (
                  <tr key={`${usageLabel(group, dimension)}-${index}`}>
                    <td>
                      {dimension === 'client' ? (
                        <code className="mono" title={usageLabel(group, dimension) || undefined}>
                          {clientFamily(usageLabel(group, dimension)) || t('usageClientUnknown')}
                        </code>
                      ) : (
                        <code className="mono">{usageLabel(group, dimension) || '—'}</code>
                      )}
                    </td>
                    <td className="tabular strong">{formatCount(group.requests, locale)}</td>
                    <td className="tabular">{formatShare(successRate(group))}</td>
                    <td className="tabular">{formatCount(group.input_tokens, locale)}</td>
                    <td className="tabular">{formatCount(group.output_tokens, locale)}</td>
                    <td className="tabular">{formatCount(group.cached_tokens, locale)}</td>
                    <td className="tabular">{formatShare(cacheReadRate(group))}</td>
                    <td className="tabular">{formatCount(group.reasoning_tokens, locale)}</td>
                    <td className="tabular">{formatShare(reasoningShare(group))}</td>
                    <td className="tabular">{formatCostMicros(group.cost_micros)}</td>
                    <td className="tabular">
                      {formatShare(shareOf(group.cost_micros, totals?.cost_micros ?? 0))}
                    </td>
                    <td className="tabular">
                      {group.requests > 0
                        ? formatCostMicros(group.cost_micros / group.requests)
                        : '—'}
                    </td>
                    <td className="tabular">{formatFirstByteMs(group.avg_first_byte_ms)}</td>
                    <td className="tabular">{formatLastActive(group.last_active, locale)}</td>
                  </tr>
                ))}
              </tbody>
              {totals && (
                <tfoot>
                  <tr>
                    <th>{t('usageTotals')}</th>
                    <th className="tabular">{formatCount(totals.requests, locale)}</th>
                    <th className="tabular">{formatShare(successRate(totals))}</th>
                    <th className="tabular">{formatCount(totals.input_tokens, locale)}</th>
                    <th className="tabular">{formatCount(totals.output_tokens, locale)}</th>
                    <th className="tabular">{formatCount(totals.cached_tokens, locale)}</th>
                    <th className="tabular">{formatShare(cacheReadRate(totals))}</th>
                    <th className="tabular">{formatCount(totals.reasoning_tokens, locale)}</th>
                    <th className="tabular">{formatShare(reasoningShare(totals))}</th>
                    <th className="tabular">{formatCostMicros(totals.cost_micros)}</th>
                    <th className="tabular">
                      {formatShare(totals.cost_micros > 0 ? 1 : null)}
                    </th>
                    <th className="tabular">
                      {totals.requests > 0
                        ? formatCostMicros(totals.cost_micros / totals.requests)
                        : '—'}
                    </th>
                    <th className="tabular">{formatFirstByteMs(totals.avg_first_byte_ms)}</th>
                    <th className="tabular">{formatLastActive(totals.last_active, locale)}</th>
                  </tr>
                </tfoot>
              )}
            </table>
          </div>
        )}
        {state === 'ready' && groups.length === 0 && <div className="empty-state">{t('usageEmpty')}</div>}
        {/* A refetch keeps the previous rows on screen, so the loading hint is
            only shown when there is nothing to keep — never stacked on top of
            stale rows or of the empty state. */}
        {state === 'loading' && groups.length === 0 && (
          <div className="empty-state compact-empty">{t('loading')}</div>
        )}
        <p className="setting-note">{t('insightsPendingNote')}</p>
      </section>
    </>
  )
}
