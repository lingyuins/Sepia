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

export function OverviewHeatmap({
  buckets,
  hourly,
}: {
  buckets: HeatmapBucket[]
  hourly: boolean
}) {
  const t = useTranslation()
  const locale = useLocale()
  const columns = heatmapColumns(buckets)
  if (!columns.length) {
    return <div className="empty-state compact-empty">{t('noTrafficInPeriod')}</div>
  }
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
        aria-label={t('heatmapAria', { count: columns.length })}
      >
        {columns.map((column, index) =>
          column.map((cell, row) =>
            cell ? (
              <i
                key={cell.time}
                className={`heat-cell l${cell.level}`}
                role="img"
                aria-label={`${heatmapBucketLabel(cell.time, hourly, locale)} · ${cell.requests} ${t('requestsShort')}`}
                title={`${heatmapBucketLabel(cell.time, hourly, locale)} · ${cell.requests} ${t('requestsShort')}`}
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
