import { useState } from 'react'
import {
  Activity,
  ArrowDown,
  ArrowUp,
  ChevronDown,
  Copy,
  GripVertical,
  Pencil,
  Trash2,
  X,
} from 'lucide-react'
import { useTranslation, type RouteRule } from '../workspace'
import { InfoTip, StatusText, Toggle } from './UI'
import { Dropdown } from './Dropdown'
import { routeDisplayCandidates } from '../route-display'
import {
  ROUTE_STRATEGY_IDS,
  strategyDescriptionKey,
  strategyLabelKey,
  strategyUsesWeights,
  clampWeight,
  attemptBudgetValue,
  parseAttemptBudget,
} from '../route-strategy'
import { ModelAvatar } from '../model-brand'
import type { RouteEdit } from '../route-persist'

// Octopus-style collapsible route cards: collapsed header shows the first
// candidate's brand avatar, strategy and member count; expanding reveals the
// strategy switcher and the ordered candidate list. Every edit persists
// immediately through the normal route API (same as the Octopus group card).
export function RouteCards({
  routes,
  isDark,
  canEdit,
  onToggle,
  onEdit,
  onDelete,
  onTest,
  onCopy,
  onPersist,
}: {
  routes: RouteRule[]
  isDark: boolean
  canEdit: boolean
  onToggle: (route: RouteRule, enabled: boolean) => void
  onEdit: (route: RouteRule) => void
  onDelete: (route: RouteRule) => void
  onTest: (route: RouteRule) => void
  onCopy: (route: RouteRule) => void
  onPersist: (route: RouteRule, edit: RouteEdit) => void
}) {
  const t = useTranslation()
  // Each card expands independently — opening one never collapses another
  // (same as the Octopus group cards).
  const [expandedIds, setExpandedIds] = useState<Set<number>>(() => new Set())

  return (
    <div className="route-cards">
      {routes.map((route) => {
        const candidates = routeDisplayCandidates(route)
        const expanded = expandedIds.has(route.id)
        const toggleExpanded = () =>
          setExpandedIds((current) => {
            const next = new Set(current)
            if (next.has(route.id)) next.delete(route.id)
            else next.add(route.id)
            return next
          })
        const firstModel = candidates[0]?.model || route.slug || route.name
        const strategyName = t(strategyLabelKey(route.strategy))
        const move = (candidateId: string, direction: -1 | 1) => {
          onPersist(route, (latest) => {
            const list = latest.candidates ?? []
            const index = list.findIndex((item) => item.id === candidateId)
            const target = index + direction
            if (index < 0 || target < 0 || target >= list.length) return {}
            const next = [...list]
            const [candidate] = next.splice(index, 1)
            next.splice(target, 0, candidate)
            return { candidates: next }
          })
        }
        return (
          <article key={route.id} className={`route-card ${route.active ? '' : 'route-card-paused'}`}>
            <div
              className="route-card-head"
              role="button"
              tabIndex={0}
              aria-expanded={expanded}
              onClick={toggleExpanded}
              onKeyDown={(event) => {
                if (event.key === 'Enter' || event.key === ' ') {
                  event.preventDefault()
                  toggleExpanded()
                }
              }}
            >
              <ModelAvatar model={firstModel} size={36} isDark={isDark} />
              <div className="route-card-title">
                <strong title={route.name}>{route.name}</strong>
                <span className="route-card-sub">
                  {strategyName} · <span className="mono">{firstModel}</span> ·{' '}
                  {t('candidatesCount', { count: candidates.length })}
                </span>
              </div>
              <StatusText tone={route.active ? 'positive' : 'neutral'}>
                {route.active ? t('routeActive') : t('routePaused')}
              </StatusText>
              <button
                type="button"
                className="icon-button"
                disabled={!canEdit}
                aria-label={t('testRoute')}
                title={t('testRoute')}
                onClick={(event) => {
                  event.stopPropagation()
                  onTest(route)
                }}
              >
                <Activity size={15} />
              </button>
              <ChevronDown size={16} className={`route-card-chevron ${expanded ? 'open' : ''}`} aria-hidden="true" />
            </div>
            {expanded && (
              <div className="route-card-body">
                <div className="route-card-strategies" role="group" aria-label={t('routingStrategy')}>
                  {ROUTE_STRATEGY_IDS.map((id) => {
                    const label = t(strategyLabelKey(id))
                    return (
                      <button
                        key={id}
                        type="button"
                        disabled={!canEdit}
                        title={t(strategyDescriptionKey(id))}
                        className={route.strategy === id ? 'selected' : ''}
                        onClick={() => {
                          if (route.strategy !== id) onPersist(route, { strategy: id })
                        }}
                      >
                        {label}
                      </button>
                    )
                  })}
                </div>
                {strategyUsesWeights(route.strategy) && (
                  <p className="route-card-hint-row"><InfoTip size={12} text={t('strategyWeightHint')} /></p>
                )}
                <div className="route-card-budget">
                  <span>{t('routeMaxAttempts')}<InfoTip size={12} text={t('routeMaxAttemptsHint')} /></span>
                  <Dropdown
                    variant="compact"
                    disabled={!canEdit}
                    label={t('routeMaxAttempts')}
                    value={attemptBudgetValue(route.maxAttempts)}
                    options={[
                      { value: 'inherit', label: t('routeMaxAttemptsInherit') },
                      { value: '0', label: t('unlimitedAttempts') },
                      ...Array.from({ length: 64 }, (_, index) => ({ value: String(index + 1), label: String(index + 1) })),
                    ]}
                    onChange={(value) => {
                      const next = parseAttemptBudget(value)
                      if (next !== (route.maxAttempts ?? null)) onPersist(route, { maxAttempts: next })
                    }}
                  />
                </div>
                <ol className="route-card-candidates">
                  {candidates.map((candidate, index) => (
                    <li
                      key={candidate.id}
                      onDragOver={(event) => event.preventDefault()}
                      onDrop={(event) => {
                        event.preventDefault()
                        if (!canEdit) return
                        const sourceId = event.dataTransfer.getData('text/plain')
                        if (!sourceId || sourceId === candidate.id) return
                        onPersist(route, (latest) => {
                          const list = latest.candidates ?? []
                          const source = list.findIndex((item) => item.id === sourceId)
                          const target = list.findIndex((item) => item.id === candidate.id)
                          if (source < 0 || target < 0 || source === target) return {}
                          const next = [...list]
                          const [moved] = next.splice(source, 1)
                          next.splice(target, 0, moved)
                          return { candidates: next }
                        })
                      }}
                    >
                      <span className="route-card-index tabular">{index + 1}</span>
                      <span
                        className="route-card-grip"
                        draggable={canEdit}
                        onDragStart={(event) => event.dataTransfer.setData('text/plain', candidate.id)}
                        aria-hidden="true"
                      >
                        <GripVertical size={14} />
                      </span>
                      <ModelAvatar model={candidate.model} size={22} isDark={isDark} />
                      <span className="route-card-model mono" title={candidate.model}>{candidate.model}</span>
                      <span className="route-card-provider" title={candidate.provider}>{candidate.provider}</span>
                      {strategyUsesWeights(route.strategy) && (
                        <input
                          key={`${candidate.id}-${candidate.weight}`}
                          type="number"
                          min={1}
                          max={100}
                          defaultValue={candidate.weight}
                          className="route-card-weight tabular"
                          disabled={!canEdit}
                          aria-label={t('candidateWeightNamed', { name: candidate.model })}
                          onBlur={(event) => {
                            const weight = clampWeight(Number(event.target.value) || 1)
                            onPersist(route, (latest) => {
                              const list = latest.candidates ?? []
                              const item = list.find((entry) => entry.id === candidate.id)
                              if (!item || item.weight === weight) return {}
                              return {
                                candidates: list.map((entry) =>
                                  entry.id === candidate.id ? { ...entry, weight } : entry,
                                ),
                              }
                            })
                          }}
                        />
                      )}
                      <span className="route-card-row-actions">
                        <button
                          type="button"
                          className="icon-button"
                          disabled={!canEdit || index === 0}
                          title={t('moveCandidateUp', { name: candidate.model })}
                          aria-label={t('moveCandidateUp', { name: candidate.model })}
                          onClick={() => move(candidate.id, -1)}
                        >
                          <ArrowUp size={13} />
                        </button>
                        <button
                          type="button"
                          className="icon-button"
                          disabled={!canEdit || index === candidates.length - 1}
                          title={t('moveCandidateDown', { name: candidate.model })}
                          aria-label={t('moveCandidateDown', { name: candidate.model })}
                          onClick={() => move(candidate.id, 1)}
                        >
                          <ArrowDown size={13} />
                        </button>
                        <button
                          type="button"
                          className="icon-button"
                          title={t('removeCandidate', { name: candidate.model })}
                          disabled={!canEdit}
                          aria-label={t('removeCandidate', { name: candidate.model })}
                          onClick={() =>
                            onPersist(route, (latest) => ({
                              candidates: (latest.candidates ?? []).filter((item) => item.id !== candidate.id),
                            }))
                          }
                        >
                          <X size={13} />
                        </button>
                      </span>
                    </li>
                  ))}
                </ol>
                {candidates.length === 0 && (
                  <p className="route-card-empty">{t('routeNeedsModel')}</p>
                )}
                <div className="route-card-foot">
                  <Toggle
                    disabled={!canEdit}
                    checked={route.active}
                    onChange={() => onToggle(route, !route.active)}
                    label={t('toggleNamed', { name: route.name })}
                  />
                  <span className="route-card-foot-actions">
                    <button
                      type="button"
                      className="icon-button"
                      disabled={!canEdit}
                      aria-label={t('editNamed', { name: route.name })}
                      onClick={() => onEdit(route)}
                    >
                      <Pencil size={15} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      aria-label={t('copyRouteName')}
                      onClick={() => onCopy(route)}
                    >
                      <Copy size={15} />
                    </button>
                    <button
                      type="button"
                      className="icon-button danger-icon"
                      disabled={!canEdit}
                      aria-label={t('deleteNamed', { name: route.name })}
                      onClick={() => onDelete(route)}
                    >
                      <Trash2 size={15} />
                    </button>
                  </span>
                </div>
              </div>
            )}
          </article>
        )
      })}
    </div>
  )
}
