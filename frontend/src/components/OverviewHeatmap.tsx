import { useLocale, useTranslation } from '../workspace'
import {
  heatmapBucketLabel,
  heatmapColumns,
  type HeatmapBucket,
} from '../overview-heatmap'

const WEEKDAY_KEYS = [
  'weekdayMon',
  'weekdayTue',
  'weekdayWed',
  'weekdayThu',
  'weekdayFri',
  'weekdaySat',
  'weekdaySun',
] as const

export function OverviewHeatmap({ buckets }: { buckets: HeatmapBucket[] }) {
  const t = useTranslation()
  const locale = useLocale()
  const columns = heatmapColumns(buckets)
  return (
    <div className="heat-body">
      <div className="heat-labels" aria-hidden="true">
        {WEEKDAY_KEYS.map((key) => (
          <span key={key}>{t(key)}</span>
        ))}
      </div>
      <div
        className="heat-grid"
        role="group"
        aria-label={t('heatmapAria', { count: buckets.length })}
      >
        {columns.map((column, index) =>
          column.map((cell, row) =>
            cell ? (
              <i
                key={cell.time}
                className={`heat-cell l${cell.level}`}
                role="img"
                aria-label={`${heatmapBucketLabel(cell.time, locale)} · ${cell.requests} ${t('requestsShort')}`}
                title={`${heatmapBucketLabel(cell.time, locale)} · ${cell.requests} ${t('requestsShort')}`}
              />
            ) : (
              <i key={`${index}-${row}`} className="heat-cell pad" aria-hidden="true" />
            ),
          ),
        )}
      </div>
    </div>
  )
}
