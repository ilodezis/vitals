import { RangeBar } from '@/components/controls/Meters'
import { Section } from '@/components/controls/Section'
import { Icon } from '@/components/icons/Icon'
import { ScreenLink } from '@/components/shell/navigation'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { formatNumber, formatSigned, precisionForRange } from '@/lib/format'
import { durationText } from '@/lib/units'
import { corridorStatus, metricBarTone } from './derive'
import type { TodayFigure } from './types'

const METRIC_ORDER: readonly TodayFigure['key'][] = [
  'sleep_score',
  'hrv_avg',
  'resting_hr',
  'body_battery_high',
  'avg_stress',
  'steps',
]

const METRIC_UNIT: Partial<Record<TodayFigure['key'], string>> = {
  hrv_avg: 'app.unit.ms',
  resting_hr: 'app.unit.bpm',
}

/** Up to 14 daily bars scaled across the readings and 60-day corridor. */
function SparkBars({ figure }: { figure: TodayFigure }) {
  const pts = figure.series.slice(-14)
  if (pts.length === 0) return null
  const vals = pts.map((p) => p.value).filter((v): v is number => v !== null)
  if (vals.length === 0) return null

  const lo = figure.corridor?.lo ?? Math.min(...vals)
  const hi = figure.corridor?.hi ?? Math.max(...vals)
  const minVal = Math.min(...vals, lo)
  const maxVal = Math.max(...vals, hi)
  const span = Math.max(maxVal - minVal, 1)
  const h = 28
  const w = 112
  const slot = w / 14
  const bw = Math.max(3, slot - 2.5)
  const pad = 14 - pts.length
  const yOf = (v: number) => h - 2 - ((v - minVal) / span) * (h - 4)
  const bandTop = figure.corridor ? yOf(figure.corridor.hi) : 0
  const bandH = figure.corridor ? Math.max(2, yOf(figure.corridor.lo) - bandTop) : 0

  return (
    <svg className="tm-bars" viewBox={`0 0 ${w} ${h}`} aria-hidden="true">
      {figure.corridor !== null && (
        <rect className="tm-band" x="0" y={bandTop} width={w} height={bandH} rx="2" />
      )}
      {pts.map((pt, i) => {
        const x = (pad + i) * slot + (slot - bw) / 2
        if (pt.value === null) {
          return <rect key={pt.date} className="tm-bar empty" x={x} y={h - 4} width={bw} height={2} rx="1" />
        }
        const y = yOf(pt.value)
        const barH = Math.max(3, h - y)
        const tone = metricBarTone(figure.key, pt.value, figure.corridor)
        return (
          <rect
            key={pt.date}
            className={cx('tm-bar', tone)}
            x={x}
            y={h - barH}
            width={bw}
            height={barH}
            rx="1.5"
          />
        )
      })}
    </svg>
  )
}

/** "Relative to yourself": 6 recovery/activity rows with 60-day corridor and 14-day bars, plus nutrition row. */
export function TodayMetrics({
  figures,
  className,
}: {
  figures: readonly TodayFigure[]
  className?: string
}) {
  const { t, lang } = useT()
  const byKey = new Map(figures.map((f) => [f.key, f]))
  const rows = METRIC_ORDER.map((k) => byKey.get(k)).filter((f): f is TodayFigure => f !== undefined)
  const calories = byKey.get('calories')

  if (rows.length === 0 && calories === undefined) return null

  return (
    <Section
      className={className}
      title={t('app.today.metrics_title')}
      meta={t('app.today.metrics_sub')}
    >
      {rows.length > 0 && (
        <div className="rows tm-list">
          {rows.map((f) => {
            const unitKey = METRIC_UNIT[f.key]
            const digits = f.corridor !== null ? precisionForRange(f.value, f.corridor.lo, f.corridor.hi, 0) : 0
            const tone = metricBarTone(f.key, f.value, f.corridor)
            const status = corridorStatus(f.value, f.corridor)
            const rangeText =
              f.corridor === null
                ? null
                : `${formatNumber(f.corridor.lo, lang, digits)}–${formatNumber(f.corridor.hi, lang, digits)}`
            const extra =
              f.key === 'sleep_score' && f.sleep_seconds !== null
                ? durationText(f.sleep_seconds / 60, t)
                : f.key === 'body_battery_high' && f.gained !== null
                  ? t('app.today.bb_gained', { value: formatSigned(f.gained, lang, 0) })
                  : null
            return (
              <ScreenLink key={f.key} screen="recovery" className="row tm-row">
                <div className="tm-label">
                  <span className="t">{t(`today.metric_${f.key}`)}</span>
                  <span className="m num">
                    {[
                      rangeText !== null ? t('app.recovery.norm', { range: rangeText }) : null,
                      extra,
                      status === 'in' && rangeText === null ? t('app.today.in_norm') : null,
                    ]
                      .filter(Boolean)
                      .join(' · ') || '—'}
                  </span>
                </div>
                <SparkBars figure={f} />
                <div className={cx('v num', tone === 'bad' && 'bad', tone === 'good' && 'good')}>
                  {f.value === null ? '—' : formatNumber(f.value, lang, digits)}
                  {f.value !== null && unitKey !== undefined && <span className="u">{t(unitKey)}</span>}
                </div>
              </ScreenLink>
            )
          })}
        </div>
      )}

      {calories !== undefined && (
        <ScreenLink screen="nutrition" className="tm-nutr">
          <div className="tm-nutr-h">
            <span className="t">{t('today.metric_calories')}</span>
            <span className="v num">
              {calories.value === null
                ? '—'
                : `${formatNumber(calories.value, lang, calories.corridor ? precisionForRange(calories.value, calories.corridor.lo, calories.corridor.hi, 0) : 0)} ${t('app.unit.kcal')}`}
              {calories.corridor !== null && (
                <span className="m">
                  {' / '}
                  {formatNumber(calories.corridor.lo, lang, precisionForRange(calories.value, calories.corridor.lo, calories.corridor.hi, 0))}
                  –
                  {formatNumber(calories.corridor.hi, lang, precisionForRange(calories.value, calories.corridor.lo, calories.corridor.hi, 0))}
                </span>
              )}
            </span>
            <Icon name="chevR" className="go" />
          </div>
          {calories.value !== null && calories.corridor !== null && (
            <RangeBar
              value={calories.value}
              lo={calories.corridor.lo}
              hi={calories.corridor.hi}
              min={0}
              max={Math.max(calories.corridor.hi * 1.25, calories.value * 1.1, 100)}
              tone={calories.value > calories.corridor.hi ? 'bad' : ''}
            />
          )}
        </ScreenLink>
      )}
    </Section>
  )
}
