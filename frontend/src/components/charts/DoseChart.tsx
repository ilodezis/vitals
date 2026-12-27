import { useId, useMemo, useRef } from 'react'
import { useLayout } from '@/components/shell/layout'
import { drugName } from '@/features/glp1/doseLabel'
import { useT } from '@/i18n/useT'
import { monthShort } from '@/lib/dates'
import { formatNumber } from '@/lib/format'
import { useElementWidth } from '@/lib/useElementWidth'
import { ChartFrame } from './ChartFrame'
import { doseGeometry, type DosePhaseInput } from './geometry'

interface DoseChartProps {
  phases: readonly DosePhaseInput[]
  trend: readonly { date: Date; kg: number }[]
  start: Date
  end: Date
}

const READING = { font: '600 12px var(--f-display)', fontVariantNumeric: 'tabular-nums' } as const

/** The dose as steps (violet) over the weight trend: partitioned by drug with a continuous weight line. */
export function DoseChart({ phases, trend, start, end }: DoseChartProps) {
  const { t, tOr, lang } = useT()
  const { desktop } = useLayout()
  const box = useRef<HTMLDivElement>(null)
  const width = useElementWidth(box)
  const clipId = useId()
  const g = useMemo(
    () => doseGeometry({ width, phone: !desktop, phases, trend, start, end }),
    [width, desktop, phases, trend, start, end],
  )
  const kg = (v: number) => t('app.unit.kg_value', { value: formatNumber(v, lang) })
  const multiDrug = g.segments.length > 1

  return (
    <ChartFrame boxRef={box}>
      {width > 0 && (
        <svg width={width} height={g.height} role="img" aria-label={t('app.chart.dose')}>
          <defs>
            <clipPath id={clipId}>
              <rect x={0} y={0} width={width} height={g.height} />
            </clipPath>
          </defs>

          {/* Dose grid rules and labels */}
          {multiDrug
            ? g.segments.map((seg, si) => {
                const isLast = si === g.segments.length - 1
                const labelX = isLast ? width : Math.max(seg.fromX + 26, seg.toX - 4)
                return (
                  <g key={`seg-l-${si}`}>
                    {seg.levels.map((l) => (
                      <g key={l.dose}>
                        <line className="grid" x1={seg.fromX} x2={seg.toX} y1={l.y} y2={l.y} />
                        <text className="ax" x={labelX} y={l.y - 3} textAnchor="end" style={{ fill: 'var(--violet)' }}>
                          {formatNumber(l.dose, lang, 2)}
                        </text>
                      </g>
                    ))}
                    {seg.drug && (
                      <text className="ax" x={seg.fromX + 4} y={12} textAnchor="start" style={{ fill: 'var(--muted)' }}>
                        {drugName(seg.drug, tOr)}
                      </text>
                    )}
                  </g>
                )
              })
            : g.levels.map((l) => (
                <g key={l.dose}>
                  <line className="grid" x1={2} x2={width - 38 + 4} y1={l.y} y2={l.y} />
                  <text className="ax" x={width} y={l.y + 4} textAnchor="end" style={{ fill: 'var(--violet)' }}>
                    {formatNumber(l.dose, lang, 2)}
                  </text>
                </g>
              ))}

          <line className="grid" x1={2} x2={width - 38 + 4} y1={g.bottom} y2={g.bottom} />

          {/* Vertical drug-switch dividers */}
          {g.dividers.map((div) => (
            <line
              key={`div-${div.x}`}
              x1={div.x}
              x2={div.x}
              y1={4}
              y2={g.bottom}
              stroke="var(--line-2)"
              strokeDasharray="3 3"
              strokeWidth={1}
            />
          ))}

          <g clipPath={`url(#${clipId})`}>
            {g.segments.map((seg, i) => (
              <path
                key={`step-${i}`}
                className="draw"
                pathLength={1}
                d={seg.path}
                fill="none"
                stroke="#BCA4DC"
                strokeWidth={2}
                strokeLinejoin="round"
              />
            ))}
            <path className="draw" pathLength={1} d={g.weightPath} fill="none" stroke="#F4F0F6" strokeOpacity=".75" strokeWidth={1.75} />
          </g>
          {g.last !== null && g.first !== null && (
            <g className="late">
              <text x={g.last.x - 4} y={Math.min(g.bottom - 4, Math.max(16, g.last.y + 22))} textAnchor="end" style={{ ...READING, fill: 'var(--fg-2)' }}>
                {kg(g.last.kg)}
              </text>
              <text x={g.first.x + 4} y={Math.min(g.bottom - 4, Math.max(16, g.first.y - 10))} style={{ ...READING, fill: 'var(--muted)' }}>
                {kg(g.first.kg)}
              </text>
              <circle className="now-ring" cx={g.last.x} cy={g.last.y} r={4} fill="#F5A623" />
              <circle cx={g.last.x} cy={g.last.y} r={4.5} fill="#F5A623" stroke="#221E27" strokeWidth={2} />
            </g>
          )}
          {g.months.map((m) => (
            <text key={m.date.getTime()} className="ax" x={m.x} y={g.height - 5} textAnchor="middle">
              {monthShort(m.date, lang)}
            </text>
          ))}
        </svg>
      )}
    </ChartFrame>
  )
}
