// The Overview's key quota panel: every enabled client key with the meters its
// limits define. Ported from Oh-My-CPA apps/web/src/features/dashboard/
// components/CredentialQuota.tsx (+ its rules in dashboard.css), on Sepia's
// key quota counters instead of OAuth credential windows.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { AlertTriangle, ArrowRight, KeyRound } from 'lucide-react'
import { useLocale, useTranslation } from '../workspace'
import { formatCostMicros, formatCount } from '../usage'
import type { QuotaBoard, QuotaRow, QuotaSlot } from '../overview-dashboard'

const QUOTA_AMPLE_PERCENT = 70
const QUOTA_LOW_PERCENT = 25

type QuotaMeter = Extract<QuotaSlot, { kind: 'tokens' | 'daily' }>

function quotaTone(remaining: number | null): 'ample' | 'partial' | 'low' | 'unknown' {
  if (remaining === null) return 'unknown'
  if (remaining >= QUOTA_AMPLE_PERCENT) return 'ample'
  if (remaining >= QUOTA_LOW_PERCENT) return 'partial'
  return 'low'
}

function Meter({ slot }: { slot: QuotaMeter }) {
  const t = useTranslation()
  const locale = useLocale()
  const label = slot.kind === 'tokens' ? t('dashQuotaWindowTokens') : t('dashQuotaWindowDaily')
  const read = (value: number) => (slot.kind === 'tokens' ? formatCount(value, locale) : formatCostMicros(value))
  return (
    <span
      className="ov-quota-window"
      title={slot.used === null ? undefined : `${label} · ${t('quotaUsed')} ${read(slot.used)} / ${read(slot.limit)}`}
    >
      <span className="ov-quota-window-label">{label}</span>
      <span className="ov-quota-window-track">
        <span className={`ov-quota-window-fill is-${quotaTone(slot.remaining)}`} style={{ width: `${slot.remaining ?? 0}%` }} />
      </span>
      <span className="ov-quota-window-value">{slot.remaining === null ? '—' : `${slot.remaining}%`}</span>
    </span>
  )
}

function QuotaRowView({ row }: { row: QuotaRow }) {
  const t = useTranslation()
  const locale = useLocale()
  const expiry = row.expiresAt ? new Date(row.expiresAt) : null
  return (
    <li className={`ov-quota-row is-${row.state}`}>
      <span className="ov-quota-icon" aria-hidden="true">
        <KeyRound size={14} />
      </span>
      <span className="ov-quota-name" title={row.name}>
        {row.name}
      </span>
      {row.state === 'unread' || row.state === 'expired' ? (
        <span className="ov-quota-status">
          {t(row.state === 'unread' ? 'dashQuotaStateUnread' : 'dashQuotaStateExpired')}
        </span>
      ) : (
        <span className="ov-quota-windows">
          {row.slots.map((slot) =>
            slot.kind === 'unlimited' ? (
              <span className="ov-quota-window is-missing" key={slot.kind}>
                {t('dashQuotaUnlimited')}
              </span>
            ) : (
              <Meter key={slot.kind} slot={slot} />
            ),
          )}
        </span>
      )}
      <span
        className="ov-quota-when"
        title={expiry ? expiry.toLocaleDateString(locale) : undefined}
      >
        {expiry ? t('expiresOn', { date: expiry.toLocaleDateString(locale, { month: 'numeric', day: 'numeric' }) }) : ''}
      </span>
    </li>
  )
}

export function OverviewKeyQuotas({
  board,
  hasKeys,
  failed,
  onReload,
  onManage,
}: {
  /** The quota board; null until the first read lands. */
  board: QuotaBoard | null
  hasKeys: boolean
  /** The usage read failed: with no board in hand it is an error, over a board already shown a stale warning. */
  failed: boolean
  onReload: () => void
  onManage: () => void
}) {
  const t = useTranslation()
  const warning = (
    <div className="ov-alert" role="status">
      <AlertTriangle size={14} aria-hidden="true" />
      <span>{t(board ? 'dashQuotaStale' : 'dashQuotaError')}</span>
      <button type="button" className="button text-button" onClick={onReload}>
        {t('retry')}
      </button>
    </div>
  )
  const manage = (
    <button type="button" className="ov-tile-link" onClick={onManage}>
      {t('keys')}
      <ArrowRight size={12} aria-hidden="true" />
    </button>
  )

  let body
  if (board === null && failed) {
    body = warning
  } else if (board === null) {
    body = (
      <div className="ov-quota-placeholder" aria-hidden="true">
        <span className="ov-skeleton is-strip" />
        {[46, 46, 46].map((height, index) => (
          <span key={index} className="ov-skeleton is-row" style={{ height: `${height}px` }} />
        ))}
      </div>
    )
  } else if (!hasKeys || board.rows.length === 0) {
    body = (
      <div className="ov-panel-empty">
        <p>{t(hasKeys ? 'dashQuotaAllDisabled' : 'dashQuotaEmpty')}</p>
        {hasKeys ? undefined : manage}
      </div>
    )
  } else {
    body = (
      <>
        <div className="ov-quota-fleet">
          <div className="ov-quota-strip" aria-hidden="true">
            {board.serving > 0 && <span className="ov-quota-segment is-serving" style={{ flexGrow: board.serving }} />}
            {board.blocked > 0 && <span className="ov-quota-segment is-blocked" style={{ flexGrow: board.blocked }} />}
            {board.disabled > 0 && <span className="ov-quota-segment is-disabled" style={{ flexGrow: board.disabled }} />}
          </div>
          <ul className="ov-quota-key" aria-label={t('dashQuotaTitle')}>
            <li>
              <i className="ov-quota-swatch is-serving" />
              {t('dashQuotaSummaryServing')} <b>{board.serving}</b>
            </li>
            <li className={board.blocked > 0 ? 'is-exception' : undefined}>
              <i className="ov-quota-swatch is-blocked" />
              {t('dashQuotaSummaryBlocked')} <b>{board.blocked}</b>
            </li>
            {board.disabled > 0 && (
              <li>
                <i className="ov-quota-swatch is-disabled" />
                {t('dashQuotaSummaryDisabled')} <b>{board.disabled}</b>
              </li>
            )}
          </ul>
        </div>
        <ul className="ov-quota-list">
          {board.rows.map((row) => (
            <QuotaRowView key={row.keyId} row={row} />
          ))}
        </ul>
      </>
    )
  }

  return (
    <section className="ov-tile ov-quota-panel">
      <div className="ov-quota-inner">
        <div className="ov-tile-head">
          <div className="ov-tile-label">{t('dashQuotaTitle')}</div>
          {board !== null && hasKeys && board.rows.length > 0 ? manage : undefined}
        </div>
        {failed && board !== null ? warning : undefined}
        {body}
      </div>
    </section>
  )
}
