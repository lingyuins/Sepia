import { useEffect, useRef, useState } from 'react'
import { CheckCircle2, LoaderCircle, RefreshCw, TriangleAlert } from 'lucide-react'
import { api } from '../api'
import { useTranslation } from '../workspace'
import {
  applyTransitionPoll,
  databaseTransitionPath,
  forgetTransition,
  parseTransitionStatus,
  readTransitionId,
  retryTransitionTracking,
  shouldReload,
  startTransitionTracking,
  transitionEventName,
  transitionOutcome,
  transitionPhaseLabels,
  transitionPollDelay,
  type TransitionObservation,
  type TransitionTracker,
} from '../db-settings'

const requestTimeoutMs = 15000

function errorText(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause)
}

export function DatabaseTransition() {
  const t = useTranslation()
  const [transitionId, setTransitionId] = useState<string | null>(() => readTransitionId(sessionStorage))
  const [tracker, setTracker] = useState<TransitionTracker | null>(null)
  const [retryToken, setRetryToken] = useState(0)
  const reloaded = useRef(false)

  // The tab that requested the switch publishes the id; a reload (or a new
  // mount during the restart) rehydrates it from sessionStorage.
  useEffect(() => {
    const sync = () => setTransitionId(readTransitionId(sessionStorage))
    window.addEventListener(transitionEventName, sync)
    return () => window.removeEventListener(transitionEventName, sync)
  }, [])

  useEffect(() => {
    if (!transitionId) {
      setTracker(null)
      return
    }
    let cancelled = false
    let current = startTransitionTracking(transitionId, Date.now())
    let attempt = 0
    let timer: number | undefined
    const aborters = new Set<AbortController>()
    reloaded.current = false
    setTracker(current)

    const request = async (): Promise<TransitionObservation> => {
      const controller = new AbortController()
      aborters.add(controller)
      const timeout = window.setTimeout(() => controller.abort(), requestTimeoutMs)
      try {
        const raw = await api<unknown>(databaseTransitionPath(transitionId), {
          signal: controller.signal,
          cache: 'no-store',
        })
        return { status: parseTransitionStatus(raw) }
      } catch (cause) {
        return { status: null, error: errorText(cause) }
      } finally {
        window.clearTimeout(timeout)
        aborters.delete(controller)
      }
    }

    const poll = async (): Promise<void> => {
      const observation = await request()
      if (cancelled) return
      current = applyTransitionPoll(current, observation)
      setTracker(current)
      const outcome = transitionOutcome(current, Date.now())
      if (outcome !== 'active') {
        // Only a confirmed terminal state may restart the console. A timeout,
        // an unrecognized phase or a stopped gateway is shown as-is.
        if (shouldReload(outcome)) {
          if (reloaded.current) return
          reloaded.current = true
          forgetTransition(sessionStorage)
          window.location.reload()
        }
        return
      }
      timer = window.setTimeout(() => {
        timer = undefined
        void poll()
      }, transitionPollDelay(attempt))
      attempt += 1
    }

    void poll()
    return () => {
      cancelled = true
      if (timer !== undefined) window.clearTimeout(timer)
      for (const controller of aborters) controller.abort()
      aborters.clear()
    }
  }, [transitionId, retryToken])

  if (!transitionId || !tracker) return null

  const outcome = transitionOutcome(tracker, Date.now())
  const phaseLabel = tracker.status
    ? t(transitionPhaseLabels[tracker.status.phase])
    : t('databaseTransitionContacting')
  const title =
    outcome === 'complete'
      ? t('databaseTransitionCompleteTitle')
      : outcome === 'rolled-back'
        ? t('databaseTransitionRolledBackTitle')
        : outcome === 'stopped'
          ? t('databaseTransitionStoppedTitle')
          : outcome === 'unknown'
            ? t('databaseTransitionUnknownTitle')
            : outcome === 'timeout'
              ? t('databaseTransitionTimeoutTitle')
              : t('databaseTransitionTitle')
  const hint =
    outcome === 'complete'
      ? t('databaseTransitionReloading')
      : outcome === 'rolled-back'
        ? t('databaseTransitionRolledBack')
        : outcome === 'stopped'
          ? t('databaseTransitionStopped')
          : outcome === 'unknown'
            ? t('databaseTransitionUnknown')
            : outcome === 'timeout'
              ? t('databaseTransitionTimeout')
              : tracker.status?.phase === 'draining'
                ? t('databaseTransitionDraining')
                : t('databaseTransitionReconnecting')
  const retryable = outcome === 'timeout' || outcome === 'stopped' || outcome === 'unknown'
  const icon =
    outcome === 'complete' || outcome === 'rolled-back' ? (
      <CheckCircle2 size={24} />
    ) : outcome === 'timeout' || outcome === 'stopped' || outcome === 'unknown' ? (
      <TriangleAlert size={24} />
    ) : (
      <LoaderCircle className="spin" size={24} />
    )

  return (
    <div className="database-transition-overlay">
      <div
        className={`database-transition-card glass-panel database-transition-${outcome}`}
        role="dialog"
        aria-modal="true"
        aria-labelledby="database-transition-title"
      >
        <span className="database-transition-icon" aria-hidden="true">{icon}</span>
        <h2 id="database-transition-title">{title}</h2>
        <p className="database-transition-phase" role="status" aria-live="polite">
          {phaseLabel}
        </p>
        {tracker.status?.message && <p className="database-transition-message">{tracker.status.message}</p>}
        <p className="database-transition-hint">{hint}</p>
        {tracker.error && retryable && <p className="database-transition-error">{tracker.error}</p>}
        {retryable && (
          <button
            type="button"
            className="button secondary"
            onClick={() => {
              setTracker(retryTransitionTracking(tracker, Date.now()))
              setRetryToken((value) => value + 1)
            }}
          >
            <RefreshCw size={14} />
            {t('databaseCheckAgain')}
          </button>
        )}
      </div>
    </div>
  )
}
