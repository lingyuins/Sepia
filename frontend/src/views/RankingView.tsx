import { useCallback, useEffect, useMemo, useState } from 'react'
import { RefreshCw } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { api } from '../api'
import { analyticsPeriodLabelKey, analyticsPeriods } from '../analytics'
import type { TranslationKey } from '../i18n'
import {
  clientFamily,
  formatCostMicros,
  formatCount,
  formatShare,
  rankUsageGroups,
  shareOf,
  usageDimensions,
  usageLabel,
  usageMetricValue,
  type UsageDimension,
  type UsageGroup,
  type UsageMetric,
  type UsageResponse,
} from '../usage'
import { SectionHeading } from '../components/UI'

const TOP = 10

const dimensionKeys: Record<UsageDimension, TranslationKey> = {
  key: 'usageKey',
  model: 'usageModel',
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

function metricText(group: UsageGroup, metric: UsageMetric, locale: string): string {
  if (metric === 'cost') return formatCostMicros(group.cost_micros)
  return formatCount(usageMetricValue(group, metric), locale)
}

// Ranking is the leaderboard slice of the same usage projection: the top
// entries of one dimension by one measure, each with its share of the period.
export function RankingView() {
  const t = useTranslation()
  const locale = useLocale()
  const [dimension, setDimension] = useState<UsageDimension>('model')
  const [period, setPeriod] = useState('30 days')
  const [metric, setMetric] = useState<UsageMetric>('cost')
  const [showAll, setShowAll] = useState(false)
  const [data, setData] = useState<UsageResponse | null>(null)
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')

  const load = useCallback(async () => {
    setState('loading')
    try {
      setData(
        await api<UsageResponse>(
          `/api/v1/usage?period=${encodeURIComponent(period)}&group_by=${dimension}`,
        ),
      )
      setState('ready')
    } catch {
      setState('error')
    }
  }, [dimension, period])

  useEffect(() => {
    void load()
  }, [load])

  const ranked = useMemo(() => (data ? rankUsageGroups(data.groups, metric) : []), [data, metric])
  const total = useMemo(
    () => ranked.reduce((sum, group) => sum + usageMetricValue(group, metric), 0),
    [ranked, metric],
  )
  const visible = showAll ? ranked : ranked.slice(0, TOP)

  return (
    <>
      <SectionHeading
        eyebrow={t('ranking')}
        title={t('ranking')}
        description={t('rankingSubtitle')}
        action={
          <button type="button" className="button" onClick={() => void load()}>
            <RefreshCw size={15} />
            {t('refresh')}
          </button>
        }
      />

      <div className="toolbar-row glass-panel">
        <label className="field-select">
          <span>{t('usagePeriod')}</span>
          <select value={period} onChange={(event) => setPeriod(event.target.value)}>
            {analyticsPeriods.map((item) => (
              <option key={item} value={item}>
                {t(analyticsPeriodLabelKey(item))}
              </option>
            ))}
          </select>
        </label>
        <label className="field-select">
          <span>{t('dimension')}</span>
          <select
            value={dimension}
            onChange={(event) => setDimension(event.target.value as UsageDimension)}
          >
            {usageDimensions.map((item) => (
              <option key={item} value={item}>
                {t(dimensionKeys[item])}
              </option>
            ))}
          </select>
        </label>
        <label className="field-select">
          <span>{t('rankingMetric')}</span>
          <select value={metric} onChange={(event) => setMetric(event.target.value as UsageMetric)}>
            {(Object.keys(metricKeys) as UsageMetric[]).map((item) => (
              <option key={item} value={item}>
                {t(metricKeys[item])}
              </option>
            ))}
          </select>
        </label>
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
          <ol className="ranking-list">
            {visible.map((group, index) => {
              const value = usageMetricValue(group, metric)
              const share = shareOf(value, total) ?? 0
              return (
                <li key={`${usageLabel(group, dimension)}-${index}`} className="ranking-row">
                  <span className="ranking-rank tabular">{index + 1}</span>
                  <div className="ranking-main">
                    <div className="ranking-head">
                      {dimension === 'client' ? (
                        <code
                          className="mono"
                          title={usageLabel(group, dimension) || undefined}
                        >
                          {clientFamily(usageLabel(group, dimension)) || t('usageClientUnknown')}
                        </code>
                      ) : (
                        <code className="mono">{usageLabel(group, dimension) || '—'}</code>
                      )}
                      <span className="tabular">{metricText(group, metric, locale)}</span>
                    </div>
                    <div className="ranking-bar">
                      <i style={{ width: `${Math.max(share * 100, share > 0 ? 2 : 0)}%` }} />
                    </div>
                  </div>
                  <span className="ranking-share tabular">{formatShare(share)}</span>
                </li>
              )
            })}
          </ol>
        )}
        {state === 'ready' && ranked.length === 0 && <div className="empty-state">{t('rankingEmpty')}</div>}
        {state === 'loading' && <div className="empty-state compact-empty">{t('loading')}</div>}
        {/* The toggle belongs to a loaded list: after a failed load the rows
            above are stale, so offering "show all" would act on nothing. */}
        {state === 'ready' && ranked.length > TOP && (
          <div className="provider-table-foot">
            <button type="button" className="text-button" onClick={() => setShowAll(!showAll)}>
              {showAll ? t('collapseRoutes') : t('rankingShowAll', { count: ranked.length })}
            </button>
          </div>
        )}
        <p className="setting-note">{t('rankingNote')}</p>
      </section>
    </>
  )
}
