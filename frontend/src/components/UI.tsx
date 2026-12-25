import { useEffect, useRef, useState, type ReactNode } from 'react'
import { Dialog } from '@headlessui/react'
import { AlertCircle, AlertTriangle, Ban, CheckCircle2, Flag, HelpCircle, Loader2, Lock, RouteOff, X, XCircle, Zap, type LucideIcon } from 'lucide-react'
import { useWorkspace, useTranslation } from '../workspace'
import { ProviderMark } from './Provider'
import { statusMeta, type StatusIcon } from '../status'

export function SectionHeading({
  eyebrow,
  title,
  description,
  action,
}: {
  eyebrow?: string
  title: string
  description: string
  action?: ReactNode
}) {
  return (
    <div className="page-heading">
      <div className="page-heading-copy">
        {eyebrow && <div className="eyebrow">{eyebrow}</div>}
        <h1>{title}</h1>
        <p>{description}</p>
      </div>
      {action && <div className="page-heading-actions">{action}</div>}
    </div>
  )
}

export function StatusDot() {
  return <span className="status-dot" aria-hidden="true" />
}

// Circle-exclamation hint: explanatory copy lives in the native hover title,
// never as an inline paragraph (same mechanism as the normalize editor legends).
export function InfoTip({ text, size = 13 }: { text: string; size?: number }) {
  return (
    <span className="info-tip" title={text}>
      <AlertCircle size={size} aria-label={text} />
    </span>
  )
}

export function StatusText({
  tone = 'neutral',
  children,
}: {
  tone?: 'positive' | 'warning' | 'danger' | 'neutral'
  children: ReactNode
}) {
  return <span className={`status-text tone-${tone}`}>{children}</span>
}

export function ProviderCell({ name }: { name: string }) {
  const { providers } = useWorkspace()
  const provider = providers.find((item) => item.name === name)
  return (
    <span className="provider-cell">
      {provider ? (
        <ProviderMark {...provider} small />
      ) : (
        <span className="provider-mark small">{name.charAt(0)}</span>
      )}
      <span className="provider-cell-name">{name}</span>
    </span>
  )
}

// A touch that moves farther than this is a swipe, not a tap.
const OUTSIDE_SWIPE_SLOP = 10

// Headless UI 1.7 closes a dialog on every `touchend` outside its panel
// without looking at how far the finger moved, so a scroll swipe that began on
// the backdrop dismissed the dialog on phones. `touchend` carries the final
// position: a touch that moved past the slop is a swipe and that one close is
// swallowed. A real tap still closes, in every dialog of the console.
function useOutsideSwipeGuard(open: boolean) {
  const swipe = useRef(false)
  useEffect(() => {
    if (!open) return
    let x = 0
    let y = 0
    const onTouchStart = (event: TouchEvent) => {
      const touch = event.touches[0]
      x = touch?.clientX ?? 0
      y = touch?.clientY ?? 0
    }
    const onTouchEnd = (event: TouchEvent) => {
      const touch = event.changedTouches[0]
      if (!touch || Math.hypot(touch.clientX - x, touch.clientY - y) <= OUTSIDE_SWIPE_SLOP) return
      // Captured on `window`: it runs before Headless UI's own capture
      // listener on `document`, which calls `onClose` during this dispatch.
      swipe.current = true
      setTimeout(() => {
        swipe.current = false
      }, 0)
    }
    window.addEventListener('touchstart', onTouchStart, { capture: true, passive: true })
    window.addEventListener('touchend', onTouchEnd, { capture: true, passive: true })
    return () => {
      window.removeEventListener('touchstart', onTouchStart, true)
      window.removeEventListener('touchend', onTouchEnd, true)
    }
  }, [open])
  return swipe
}

export function Modal({
  open,
  onClose,
  title,
  description,
  descriptionTip = false,
  children,
  size = '',
}: {
  open: boolean
  onClose: () => void
  title: string
  description?: string
  descriptionTip?: boolean
  children: ReactNode
  size?: string
}) {
  const t = useTranslation()
  const swipe = useOutsideSwipeGuard(open)
  return (
    <Dialog
      open={open}
      onClose={() => {
        if (swipe.current) return
        onClose()
      }}
      className="dialog-root"
    >
      <div className="dialog-backdrop" aria-hidden="true" />
      <div className="dialog-position">
        <Dialog.Panel className={`dialog-panel glass-panel ${size}`}>
          <button
            type="button"
            className="icon-button dialog-close"
            onClick={onClose}
            aria-label={t('close')}
          >
            <X size={18} />
          </button>
          <Dialog.Title className={description && descriptionTip ? 'dialog-title-tip' : undefined}>
            {title}
            {description && descriptionTip && <InfoTip text={description} />}
          </Dialog.Title>
          {description && !descriptionTip && <Dialog.Description>{description}</Dialog.Description>}
          {children}
        </Dialog.Panel>
      </div>
    </Dialog>
  )
}

export function Field({
  label,
  value,
  onChange,
  placeholder = '',
  type = 'text',
  step,
  required = false,
  hint,
  minLength,
  autoComplete,
}: {
  label: string
  value: string
  onChange: (value: string) => void
  placeholder?: string
  type?: string
  step?: number
  required?: boolean
  hint?: string
  minLength?: number
  autoComplete?: string
}) {
  return (
    <label className="form-field">
      <span className="field-label">{label}{hint && <InfoTip text={hint} />}</span>
      <input
        className="field"
        value={value}
        type={type}
        step={step}
        required={required}
        minLength={minLength}
        autoComplete={autoComplete}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
      />
    </label>
  )
}

const STATUS_ICONS: Record<StatusIcon, LucideIcon> = {
  success: CheckCircle2,
  failed: XCircle,
  cancelled: Ban,
  noRoute: RouteOff,
  denied: Lock,
  quota: Flag,
  invalid: AlertTriangle,
  pending: Loader2,
  routing: Loader2,
  unknown: HelpCircle,
}

// One badge for every request status: tone, icon and label come from
// statusMeta, so a status the console does not know can never render as a
// success. The description is the hover title.
export function StatusBadge({ status }: { status: string }) {
  const t = useTranslation()
  const meta = statusMeta(status)
  const Icon = STATUS_ICONS[meta.icon]
  return (
    <span className={`status-text tone-${meta.tone}`} title={t(meta.descriptionKey)}>
      <Icon
        size={13}
        className={meta.icon === 'routing' || meta.icon === 'pending' ? 'spin' : undefined}
        aria-hidden="true"
      />
      {meta.icon === 'unknown' ? status : t(meta.labelKey)}
    </span>
  )
}

/** The thinking level the client asked for, shown beside the model of a
 *  request-log row. The level is the recorded request control verbatim
 *  (`low`, `high`, `none` …); rows without one render nothing. */
export function ThinkingBadge({ level }: { level: string }) {
  const t = useTranslation()
  return (
    <span className="thinking-badge" title={t('thinkingLevel')}>
      <Zap size={11} aria-hidden="true" />
      {level}
    </span>
  )
}

export function DialogActions({
  onClose,
  label,
  disabled = false,
  leading,
  danger = false,
}: {
  onClose: () => void
  label: string
  disabled?: boolean
  leading?: ReactNode
  danger?: boolean
}) {
  const t = useTranslation()
  return (
    <div className="dialog-actions">
      {leading}
      <button type="button" className="button secondary" onClick={onClose}>
        {t('cancel')}
      </button>
      <button
        type="submit"
        className={`button ${danger ? 'danger-solid' : 'primary'}`}
        disabled={disabled}
      >
        {label}
      </button>
    </div>
  )
}

export function Toggle({
  checked,
  onChange,
  label,
  disabled = false,
}: {
  checked: boolean
  onChange: () => void
  label: string
  disabled?: boolean
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={onChange}
      className={`toggle ${checked ? 'enabled' : ''}`}
    >
      <span />
    </button>
  )
}

// Whether the page is currently painted dark. `applyTheme` writes the resolved
// mode on <html data-theme> — including what "System" resolves to — so a
// component that must choose a light or dark artwork (brand marks) reads it
// from there and follows theme switches while mounted.
export function useIsDarkSurface() {
  const [isDark, setIsDark] = useState(() => typeof document === 'undefined' || document.documentElement.dataset.theme !== 'light')
  useEffect(() => {
    const root = document.documentElement
    const sync = () => setIsDark(root.dataset.theme !== 'light')
    sync()
    const observer = new MutationObserver(sync)
    observer.observe(root, { attributes: true, attributeFilter: ['data-theme'] })
    return () => observer.disconnect()
  }, [])
  return isDark
}
