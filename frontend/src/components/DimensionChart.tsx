import {
  Area,
  AreaChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts'

// Stacked per-dimension trend: one series per dimension label, keyed by a safe
// identifier so a model or route name containing dots or brackets cannot break
// recharts' `dataKey` lookup.
export type DimensionSeries = { key: string; name: string; color: string }
export type DimensionPoint = { time: string } & Record<string, number | string>

export default function DimensionChart({
  data,
  series,
  interval,
  margin,
  allowDecimals = false,
  stacked = true,
  formatValue,
}: {
  data: DimensionPoint[]
  series: DimensionSeries[]
  interval?: number
  margin: { top: number; right: number; left: number; bottom?: number }
  allowDecimals?: boolean
  /** Overlapping (unstacked) areas for series that must not be summed, e.g. traffic directions. */
  stacked?: boolean
  /** Formats axis ticks and tooltip values (bytes, currency…); raw numbers without it. */
  formatValue?: (value: number) => string
}) {
  return (
    <ResponsiveContainer width="100%" height="100%">
      <AreaChart data={data} margin={margin}>
        <CartesianGrid vertical={false} stroke="var(--chart-grid)" />
        <XAxis
          dataKey="time"
          axisLine={false}
          tickLine={false}
          tick={{ fill: 'var(--chart-text)', fontSize: 11 }}
          interval={interval}
          dy={interval === undefined ? undefined : 10}
        />
        <YAxis
          axisLine={false}
          tickLine={false}
          tick={{ fill: 'var(--chart-text)', fontSize: 11 }}
          allowDecimals={allowDecimals}
          width={60}
          tickFormatter={formatValue}
        />
        <Tooltip
          contentStyle={{
            background: 'var(--panel-solid)',
            border: '1px solid var(--border-strong)',
            borderRadius: 10,
            color: 'var(--text)',
            fontSize: 12,
          }}
          formatter={formatValue ? (value) => formatValue(Number(value)) : undefined}
        />
        {series.map((item) => (
          <Area
            key={item.key}
            type="monotone"
            dataKey={item.key}
            name={item.name}
            stackId={stacked ? 'dimension' : undefined}
            stroke={item.color}
            strokeWidth={1.5}
            fill={item.color}
            fillOpacity={stacked ? 0.2 : 0.08}
            isAnimationActive={false}
          />
        ))}
      </AreaChart>
    </ResponsiveContainer>
  )
}
