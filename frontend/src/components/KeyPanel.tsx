import { useCallback, useEffect, useMemo, useState } from 'react'
import { KeyRound, LoaderCircle, LogOut, Moon, RefreshCw, Sun } from 'lucide-react'
import { api, ApiError } from '../api'
import { analyticsPeriodLabelKey, chartTimeLabel, formatRequestDateTime } from '../analytics'
import {
  keyExpiry,
  readKeyPanelExtras,
  keySeriesBuckets,
  keySeriesPeriods,
  limitProgress,
  readStoredKey,
  type KeyRecentRequest,
  type KeySeriesPeriod,
  type KeyUsageSeriesResponse,
} from '../key-login'
import { resolveThemeMode, systemPrefersLight } from '../theme'
import { formatCostMicros, formatCount } from '../usage'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { LanguagePicker } from './GatewayGate'
import { Sparkline } from './Sparkline'
import { StatusBadge } from './UI'

/** How often the panel reads the key's usage again while the tab is shown. */
const REFRESH_MS = 60_000
/** Model names shown as chips; the rest are counted. */
const SHOWN_MODELS = 24
/** Recent requests the panel lists (the gateway's default page). */
const RECENT_REQUESTS = 20

function Progress({ share }: { share: number | null }) {
  return <div className="key-panel-progress" aria-hidden="true">{share !== null && <i style={{ width: `${share}%` }} />}</div>
}

export function KeyPanel() {
  const { keySession, settings, setSettings, refreshKeySession, signOutKey } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const [error, setError] = useState('')
  const [refreshing, setRefreshing] = useState(false)
  const [period, setPeriod] = useState<KeySeriesPeriod>('24 hours')
  const [recent, setRecent] = useState<KeyRecentRequest[] | null>(null)
  const [series, setSeries] = useState<KeyUsageSeriesResponse | null>(null)
  const [seriesPeriod, setSeriesPeriod] = useState<KeySeriesPeriod | null>(null)
  const [extrasError, setExtrasError] = useState('')
  const isLight = resolveThemeMode(settings.themeMode, systemPrefersLight()) === 'light'

  const reload = useCallback(async () => {
    setRefreshing(true)
    try {
      await refreshKeySession()
      setError('')
    } catch (cause) {
      // A key that can no longer sign in ends this session. Anything else
      // keeps the figures already shown and says so.
      if (cause instanceof ApiError && (cause.status === 401 || cause.status === 403)) await signOutKey()
      else setError(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setRefreshing(false)
    }
  }, [refreshKeySession, signOutKey])

  useEffect(() => {
    const timer = setInterval(() => {
      if (!document.hidden) void reload()
    }, REFRESH_MS)
    return () => clearInterval(timer)
  }, [reload])

  // Recent requests and trends share the session credential but are independent
  // reads: one panel cannot erase the other merely because one request failed.
  useEffect(() => {
    if (!keySession) return
    let alive = true
    const key = readStoredKey()
    setSeries(null)
    setSeriesPeriod(null)
    setExtrasError('')
    void readKeyPanelExtras(api, key, period, RECENT_REQUESTS).then(async ({ requests, usage, errors }) => {
      if (!alive) return
      if (requests) setRecent(requests)
      if (usage) {
        setSeries(usage)
        setSeriesPeriod(period)
      }
      const authError = errors.find((cause) => cause instanceof ApiError && (cause.status === 401 || cause.status === 403))
      if (authError) {
        await signOutKey()
        return
      }
      if (errors.length) {
        const cause = errors[0]
        setExtrasError(cause instanceof Error ? cause.message : String(cause))
      }
    })
    return () => { alive = false }
  }, [keySession, period, signOutKey])

  const buckets = useMemo(() => keySeriesBuckets(series, new Date()), [series])
  const tokenSamples = useMemo(() => buckets.map((bucket) => ({ t: Date.parse(bucket.time), value: bucket.tokens })), [buckets])
  const costSamples = useMemo(() => buckets.map((bucket) => ({ t: Date.parse(bucket.time), value: bucket.cost_micros })), [buckets])
  const hasUsage = buckets.some((bucket) => bucket.requests > 0)

  if (!keySession) return null
  const { key: info, usage, quota, model_quotas: modelLimits } = keySession
  const count = (value: number) => formatCount(value, locale)
  // A limit of 0 is not a limit; the row then shows the use alone.
  const rate = (used: number, limit: number) => `${count(used)} / ${limit > 0 ? count(limit) : t('keyPanelUnlimited')}`
  const expiry = keyExpiry(info.expires_at, Date.now())
  const everyModel = info.models.includes('*')
  const models = everyModel ? [] : info.models
  const dailyShare = limitProgress(quota.amount_used_today_micros, info.max_amount_micros)
  const tokenShare = limitProgress(quota.token_limit_used, info.token_limit)
  const when = (value: string | null) => (value ? formatRequestDateTime(value, locale) : '—')
  const bucketLabel = (ms: number) => chartTimeLabel(new Date(ms).toISOString(), period, locale, undefined, series?.window.bucket_seconds)
  const trendLoading = seriesPeriod !== period
  // An expiry is read as a date, so it carries its year.
  const day = (value: Date) => value.toLocaleDateString(locale, { year: 'numeric', month: 'numeric', day: 'numeric' })
  const toggleTheme = () => setSettings({ ...settings, themeMode: isLight ? 'dark' : 'light' })

  return <main className="key-panel">
    <header className="key-panel-header">
      <span className="brand"><span className="brand-symbol" aria-hidden="true"><i /><i /><i /></span>Sepia<span className="brand-dot">.</span></span>
      <div className="key-panel-actions">
        <button
          type="button"
          className="icon-button"
          onClick={toggleTheme}
          disabled={settings.sharedThemeEnabled}
          aria-label={isLight ? t('darkTheme') : t('lightTheme')}
          title={settings.sharedThemeEnabled ? t('sharedThemeReadOnly') : (isLight ? t('darkTheme') : t('lightTheme'))}
        >
          {isLight ? <Moon size={16} /> : <Sun size={16} />}
        </button>
        <LanguagePicker />
        <button type="button" className="button secondary key-panel-sign-out" onClick={() => void signOutKey()}>
          <LogOut size={15} />
          {t('keyPanelSignOut')}
        </button>
      </div>
    </header>
    <div className="key-panel-body">
      <section className="glass-panel key-panel-hero">
        <div>
          <span className="key-panel-icon"><KeyRound size={22} /></span>
          <h1>{info.name}</h1>
          <p className="key-panel-fact">
            <span className="key-panel-label">{t('keyPanelExpiry')}</span>
            {expiry.at === null
              ? t('keyPanelNeverExpires')
              : `${day(expiry.at)}${expiry.expired
                ? ` · ${t('keyPanelExpired')}`
                : expiry.daysLeft !== null && expiry.daysLeft <= 30 ? ` · ${t('keyPanelDaysLeft', { days: expiry.daysLeft })}` : ''}`}
          </p>
        </div>
        <div>
          <span className="key-panel-label">{t('keyPanelTotalCost')}</span>
          <strong className="key-panel-total">{formatCostMicros(usage.cost_micros)}</strong>
          <p className="key-panel-limit">
            <span>{t('keyPanelTodayCost')}</span>
            <span>
              {formatCostMicros(quota.amount_used_today_micros)}
              {info.max_amount_micros > 0 && ` / ${formatCostMicros(info.max_amount_micros)}`}
            </span>
          </p>
          {info.max_amount_micros > 0 && <Progress share={dailyShare} />}
        </div>
      </section>
      <section className="key-panel-grid">
        <div className="glass-panel key-panel-stat">
          <h2>{t('keyPanelSuccess')}</h2>
          <p>{count(usage.successful)}</p>
        </div>
        <div className="glass-panel key-panel-stat">
          <h2>{t('keyPanelFailed')}</h2>
          <p>{count(Math.max(0, usage.requests - usage.successful))}</p>
        </div>
        <div className="glass-panel key-panel-stat">
          <h2>{t('keyPanelRequests')}</h2>
          <p>{count(usage.requests)}</p>
        </div>
        <div className="glass-panel key-panel-stat">
          <h2>{t('keyPanelFirstByte')}</h2>
          <p>{usage.avg_first_byte_ms === null ? '—' : `${count(Math.round(usage.avg_first_byte_ms))} ms`}</p>
        </div>
      </section>
      <section className="key-panel-pair">
        <div className="glass-panel key-panel-card">
          <h2>{t('keyPanelTokens')}</h2>
          <div className="key-panel-split">
            <div>
              <h3>{t('keyPanelInputTokens')}</h3>
              <p>{count(usage.input_tokens)}</p>
            </div>
            <div>
              <h3>{t('keyPanelOutputTokens')}</h3>
              <p>{count(usage.output_tokens)}</p>
            </div>
          </div>
          <p className="key-panel-limit">
            <span>{t('keyPanelTokenQuota')}</span>
            <span>
              {count(quota.token_limit_used)}
              {info.token_limit > 0 && ` / ${count(info.token_limit)}`}
            </span>
          </p>
          {info.token_limit > 0 && <Progress share={tokenShare} />}
        </div>
        <div className="glass-panel key-panel-card">
          <h2>{t('keyPanelLimits')}</h2>
          <p className="key-panel-limit">
            <span>{t('keyPanelRpm')}</span>
            <span>{rate(quota.rpm_used, info.rpm)}</span>
          </p>
          <p className="key-panel-limit">
            <span>{t('keyPanelTpm')}</span>
            <span>{rate(quota.tpm_used, info.tpm)}</span>
          </p>
          <p className="key-panel-limit">
            <span>{t('keyPanelLastActive')}</span>
            <span>{when(usage.last_active)}</span>
          </p>
        </div>
      </section>
      <section className="glass-panel key-panel-card">
        <h2>{t('keyPanelModels')}</h2>
        <div className="key-panel-models">
          {everyModel
            ? <code>{t('keyPanelAllModels')}</code>
            : <>
              {models.slice(0, SHOWN_MODELS).map((model) => <code key={model}>{model}</code>)}
              {models.length > SHOWN_MODELS && <code>+{models.length - SHOWN_MODELS}</code>}
            </>}
        </div>
      </section>
      {!!modelLimits?.length && <section className="glass-panel key-panel-card">
        <h2 id="key-model-limits">{t('keyPanelModelLimits')}</h2>
        <div className="table-scroll" style={{ marginTop: 16 }}>
          <table className="overview-table" aria-labelledby="key-model-limits">
            <thead>
              <tr>
                <th>{t('usageModel')}</th>
                <th className="num-col">{t('dashRpm')}</th>
                <th className="num-col">{t('dashTpm')}</th>
              </tr>
            </thead>
            <tbody>
              {modelLimits.map((limit) => (
                <tr key={limit.model}>
                  <td><code>{limit.model}</code></td>
                  <td className="num-col">{rate(limit.rpm_used, limit.rpm)}</td>
                  <td className="num-col">{rate(limit.tpm_used, limit.tpm)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>}
      <section className="glass-panel key-panel-card">
        <div className="key-panel-limit" style={{ marginTop: 0 }}>
          <h2>{t('keyPanelUsageTrend')}</h2>
          <div className="segmented" role="group" aria-label={t('keyPanelUsageTrend')}>
            {keySeriesPeriods.map((item) => (
              <button
                type="button"
                key={item}
                className={period === item ? 'active' : ''}
                aria-pressed={period === item}
                onClick={() => setPeriod(item)}
              >
                {t(analyticsPeriodLabelKey(item))}
              </button>
            ))}
          </div>
        </div>
        {trendLoading
          ? <p className="key-panel-note" style={{ marginTop: 16 }}>{t('loading')}</p>
          : series !== null && (hasUsage
          ? <div className="key-panel-split">
            <div>
              <h3>{t('keyPanelTokens')}</h3>
              <Sparkline
                samples={tokenSamples}
                ariaLabel={t('keyPanelTokens')}
                height={64}
                label={bucketLabel}
                format={(value) => count(Math.round(value))}
              />
            </div>
            <div>
              <h3>{t('cost')}</h3>
              <Sparkline
                samples={costSamples}
                ariaLabel={t('cost')}
                tone="success"
                height={64}
                label={bucketLabel}
                format={(value) => formatCostMicros(Math.round(value))}
              />
            </div>
          </div>
          : <p className="key-panel-note" style={{ marginTop: 16 }}>{t('keyPanelNoUsage')}</p>)}
      </section>
      <section className="glass-panel key-panel-card">
        <h2>{t('keyPanelRecentRequests')}</h2>
        {recent !== null && (recent.length === 0
          ? <p className="key-panel-note" style={{ marginTop: 16 }}>{t('keyPanelNoRequests')}</p>
          : <div className="table-scroll" style={{ marginTop: 16 }}>
            <table className="overview-table">
              <thead>
                <tr>
                  <th>{t('time')}</th>
                  <th>{t('model')}</th>
                  <th>{t('status')}</th>
                  <th className="num-col">{t('latency')}</th>
                  <th className="num-col">{t('tokens')}</th>
                  <th className="num-col">{t('cost')}</th>
                </tr>
              </thead>
              <tbody>
                {recent.map((request) => (
                  <tr key={request.id}>
                    <td>{formatRequestDateTime(request.created_at, locale)}</td>
                    <td>{request.model || '—'}</td>
                    <td><StatusBadge status={request.status} /></td>
                    <td className="num-col">{request.latency_ms > 0 ? `${count(Math.round(request.latency_ms))} ms` : '—'}</td>
                    <td className="num-col" title={`${t('keyPanelInputTokens')}: ${count(request.input_tokens)} · ${t('keyPanelOutputTokens')}: ${count(request.output_tokens)}`}>
                      {count(request.input_tokens + request.output_tokens)}
                    </td>
                    <td className="num-col">{formatCostMicros(request.cost_micros)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>)}
      </section>
      <div className="key-panel-footer">
        <p className="key-panel-note">
          {usage.retention_days > 0
            ? t('keyPanelRetentionNote', { days: usage.retention_days })
            : t('keyPanelNote')}
        </p>
        <button type="button" className="button secondary key-panel-refresh" onClick={() => void reload()} disabled={refreshing}>
          {refreshing ? <LoaderCircle className="gateway-setup-spinner" size={15} /> : <RefreshCw size={15} />}
          {t('keyPanelRefresh')}
        </button>
      </div>
      {error && <p className="key-panel-error" role="alert">{error}</p>}
      {extrasError && <p className="key-panel-error" role="alert">{extrasError}</p>}
    </div>
  </main>
}
