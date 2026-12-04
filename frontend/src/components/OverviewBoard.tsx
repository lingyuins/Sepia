// The Overview board: every widget one cell of a four-column CSS grid, in the
// operator's saved order. Ported from Oh-My-CPA apps/web/src/features/dashboard/
// components/DashboardBoard.tsx; its drag-and-resize editor is reduced to the
// button-driven arrangement editor Sepia ships.
// MIT License, Copyright (c) 2026 JUNZE — see frontend/THIRD_PARTY_NOTICES.md.
import { ArrowDown, ArrowUp, Eye, EyeOff } from 'lucide-react'
import type { CSSProperties, ReactNode } from 'react'
import { useTranslation } from '../workspace'
import { moveOverviewWidget, overviewWidgetSpec, setOverviewWidgetHidden, type OverviewLayout, type OverviewWidgetId } from '../overview-dashboard'

export function OverviewBoard({
  layout,
  arranging,
  renderWidget,
  onPatch,
}: {
  /** Every widget in reading order; while arranging this is the draft. */
  layout: OverviewLayout
  /** True while the operator arranges the board: hidden widgets show dimmed, each with its controls. */
  arranging: boolean
  /** Draws one widget, or nothing when it has nothing to show yet. */
  renderWidget: (id: OverviewWidgetId) => ReactNode
  onPatch: (next: OverviewLayout) => void
}) {
  const t = useTranslation()
  return (
    <div className="ov-board" data-testid="overview-board">
      {layout.map((item, position) => {
        const spec = overviewWidgetSpec(item.id)
        const content = renderWidget(item.id)
        const isEmpty = content === null || content === undefined || content === false
        // Off the board a hidden widget is not drawn at all; while arranging it shows dimmed with its controls.
        if ((item.hidden || isEmpty) && !arranging) return null
        return (
          <div
            key={item.id}
            className={`ov-cell${item.hidden ? ' is-hidden' : ''}${arranging ? ' is-arranging' : ''}`}
            style={{ '--rows': spec.rows } as CSSProperties}
            data-widget={item.id}
            data-kind={spec.kind}
            data-span={spec.span}
            data-rows={spec.rows}
          >
            {arranging && (
              <div className="ov-arrange-bar" role="toolbar" aria-label={t(spec.labelKey)}>
                <span className="ov-arrange-name">{t(spec.labelKey)}</span>
                <button
                  type="button"
                  className="icon-button"
                  disabled={position === 0}
                  aria-label={t('dashArrangeMoveEarlier')}
                  title={t('dashArrangeMoveEarlier')}
                  onClick={() => onPatch(moveOverviewWidget(layout, item.id, -1, true))}
                >
                  <ArrowUp size={14} />
                </button>
                <button
                  type="button"
                  className="icon-button"
                  disabled={position === layout.length - 1}
                  aria-label={t('dashArrangeMoveLater')}
                  title={t('dashArrangeMoveLater')}
                  onClick={() => onPatch(moveOverviewWidget(layout, item.id, 1, true))}
                >
                  <ArrowDown size={14} />
                </button>
                <button
                  type="button"
                  className="icon-button"
                  aria-label={item.hidden ? t('navShow') : t('dashHide')}
                  title={item.hidden ? t('navShow') : t('dashHide')}
                  onClick={() => onPatch(setOverviewWidgetHidden(layout, item.id, !item.hidden))}
                >
                  {item.hidden ? <Eye size={14} /> : <EyeOff size={14} />}
                </button>
              </div>
            )}
            {isEmpty ? <div className="ov-arrange-empty" aria-hidden="true" /> : content}
          </div>
        )
      })}
    </div>
  )
}
