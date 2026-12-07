import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { ArrowUpDown, Calendar, Layers, RefreshCw } from 'lucide-react'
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
import { Dropdown } from '../components/Dropdown'

const TOP = 10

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
          label={t('rankingMetric')}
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
          <ol className="ranking-list">
            {visible.map((group, index) => {
              const value = usageMetricValue(group, metric)
              const share = shareOf(value, total)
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
                      <i style={{ width: `${Math.max((share ?? 0) * 100, (share ?? 0) > 0 ? 2 : 0)}%` }} />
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
