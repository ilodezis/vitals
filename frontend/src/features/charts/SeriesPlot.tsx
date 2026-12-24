import { useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react'
import { useT } from '@/i18n/useT'
import { parseIsoDate, shortDate, weekdayDate } from '@/lib/dates'
import { formatNumber } from '@/lib/format'
import { useElementWidth } from '@/lib/useElementWidth'
import {
  cursorDays,
  dayToIso,
  nearestCursorDay,
  readCursorAtDay,
  roundIndex,
  xTickDays,
  type PlotModel,
  type PlotPanel,
} from './plot'

interface SeriesPlotProps {
  chartName: string
  plot: PlotModel
}

/** Responsive multi-panel custom chart with overlays, now marker, and synchronized date cursor. */
export function SeriesPlot({ chartName, plot }: SeriesPlotProps) {
  const { t, lang } = useT()
  const boxRef = useRef<HTMLDivElement>(null)
  const measuredWidth = useElementWidth(boxRef)
  const svgWidth = Math.max(measuredWidth || 480, 260)

  const [cursorDay, setCursorDay] = useState<number | null>(null)
  const availableDays = useMemo(() => cursorDays(plot), [plot])
  const effectiveCursorDay = cursorDay !== null && availableDays.includes(cursorDay) ? cursorDay : null
  const snapshot = useMemo(
    () => (effectiveCursorDay === null ? null : readCursorAtDay(plot, effectiveCursorDay)),
    [plot, effectiveCursorDay],
  )

  if (plot.empty) {
    return <div className="chart-empty">{t('app.charts.no_data_period')}</div>
  }

  const padLeft = svgWidth < 380 ? 40 : 46
  const padRight = 14
  const plotW = Math.max(svgWidth - padLeft - padRight, 80)
  const ticks = xTickDays(plot.minDay, plot.maxDay, svgWidth)
  const formatTick = (v: number) => formatNumber(v, lang, Math.abs(v) >= 100 ? 0 : 1)

  const pickAtClientX = (clientX: number) => {
    const el = boxRef.current
    if (!el || availableDays.length === 0) return
    const rect = el.getBoundingClientRect()
    const frac = (clientX - rect.left - padLeft) / plotW
    const nearest = nearestCursorDay(plot, frac)
    if (nearest !== null) setCursorDay(nearest)
  }

  const handlePointerDown = (e: PointerEvent<HTMLDivElement>) => {
    pickAtClientX(e.clientX)
  }

  const handlePointerMove = (e: PointerEvent<HTMLDivElement>) => {
    if (e.pointerType === 'mouse' || e.buttons > 0) {
      pickAtClientX(e.clientX)
    }
  }

  const handlePointerLeave = () => setCursorDay(null)

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (availableDays.length === 0) return
    const currentIdx = effectiveCursorDay === null ? availableDays.length - 1 : availableDays.indexOf(effectiveCursorDay)
    if (e.key === 'ArrowLeft') {
      e.preventDefault()
      const next = Math.max(0, (effectiveCursorDay === null ? availableDays.length - 1 : currentIdx - 1))
      setCursorDay(availableDays[next] ?? null)
    } else if (e.key === 'ArrowRight') {
      e.preventDefault()
      const next = effectiveCursorDay === null ? 0 : Math.min(availableDays.length - 1, currentIdx + 1)
      setCursorDay(availableDays[next] ?? null)
    } else if (e.key === 'Home') {
      e.preventDefault()
      setCursorDay(availableDays[0] ?? null)
    } else if (e.key === 'End') {
      e.preventDefault()
      setCursorDay(availableDays[availableDays.length - 1] ?? null)
    } else if (e.key === 'Escape') {
      setCursorDay(null)
    }
  }

  const renderPanelSvg = (panel: PlotPanel, showXAxis: boolean) => {
    const padTop = 14
    const padBottom = showXAxis ? 28 : 10
    const plotH = showXAxis ? 124 : 112
    const svgHeight = padTop + plotH + padBottom
    const yRange = panel.yMax - panel.yMin || 1
    const yAt = (v: number) => padTop + plotH - ((v - panel.yMin) / yRange) * plotH
    const xAt = (xFrac: number) => padLeft + xFrac * plotW
    const showIndex100 = plot.mode === 'index' && 100 >= panel.yMin && 100 <= panel.yMax

    return (
      <svg width={svgWidth} height={svgHeight} viewBox={`0 0 ${svgWidth} ${svgHeight}`} className="chart-svg">
        {plot.overlays.map((o, idx) => {
          const x1 = xAt(o.startFrac)
          const x2 = xAt(o.endFrac)
          if (o.isRange) {
            return (
              <g key={`ov-${idx}`}>
                <rect
                  x={x1}
                  y={padTop}
                  width={Math.max(x2 - x1, 2)}
                  height={plotH}
                  fill="var(--accent)"
                  fillOpacity="0.08"
                />
                <line
                  x1={x1}
                  x2={x1}
                  y1={padTop}
                  y2={padTop + plotH}
                  stroke="var(--accent)"
                  strokeOpacity="0.35"
                  strokeDasharray="2,3"
                />
              </g>
            )
          }
          return (
            <g key={`ov-${idx}`}>
              <line
                x1={x1}
                x2={x1}
                y1={padTop}
                y2={padTop + plotH}
                stroke="var(--accent)"
                strokeOpacity="0.55"
                strokeDasharray="3,3"
              />
              <circle cx={x1} cy={padTop + 4} r="2.5" fill="var(--accent)" />
            </g>
          )
        })}

        <line x1={padLeft} y1={padTop} x2={svgWidth - padRight} y2={padTop} stroke="var(--line)" strokeWidth="1" />
        <line
          x1={padLeft}
          y1={padTop + plotH / 2}
          x2={svgWidth - padRight}
          y2={padTop + plotH / 2}
          stroke="var(--line)"
          strokeWidth="1"
          strokeDasharray="2,2"
        />
        <line x1={padLeft} y1={padTop + plotH} x2={svgWidth - padRight} y2={padTop + plotH} stroke="var(--line)" strokeWidth="1" />

        {showIndex100 && (
          <line
            x1={padLeft}
            y1={yAt(100)}
            x2={svgWidth - padRight}
            y2={yAt(100)}
            stroke="var(--muted)"
            strokeWidth="1"
            strokeDasharray="4,3"
            opacity="0.6"
          />
        )}

        {plot.nowFrac !== null && (
          <line
            x1={xAt(plot.nowFrac)}
            x2={xAt(plot.nowFrac)}
            y1={padTop}
            y2={padTop + plotH}
            stroke="var(--accent)"
            strokeWidth="1.5"
            strokeDasharray="3,2"
          />
        )}

        <text x={padLeft - 6} y={padTop + 4} textAnchor="end" fill="var(--muted)" fontSize="12" fontFamily="var(--f-text)">
          {formatTick(panel.yMax)}
        </text>
        <text x={padLeft - 6} y={padTop + plotH / 2 + 4} textAnchor="end" fill="var(--muted)" fontSize="12" fontFamily="var(--f-text)">
          {formatTick(panel.yMid)}
        </text>
        <text x={padLeft - 6} y={padTop + plotH + 4} textAnchor="end" fill="var(--muted)" fontSize="12" fontFamily="var(--f-text)">
          {formatTick(panel.yMin)}
        </text>

        {showXAxis &&
          (plot.singleDay && plot.minDate ? (
            <text x={padLeft + plotW / 2} y={svgHeight - 6} textAnchor="middle" fill="var(--muted)" fontSize="12" fontFamily="var(--f-text)">
              {shortDate(parseIsoDate(plot.minDate), lang)}
            </text>
          ) : (
            ticks.map((day, i) => {
              const frac = (day - plot.minDay) / Math.max(plot.maxDay - plot.minDay, 1)
              const anchor = i === 0 ? 'start' : i === ticks.length - 1 ? 'end' : 'middle'
              return (
                <text
                  key={day}
                  x={xAt(frac)}
                  y={svgHeight - 6}
                  textAnchor={anchor}
                  fill="var(--muted)"
                  fontSize="12"
                  fontFamily="var(--f-text)"
                >
                  {shortDate(parseIsoDate(dayToIso(day)), lang)}
                </text>
              )
            })
          ))}

        {panel.series.map((s) => (
          <g key={s.index}>
            {s.gapBridges.map(([a, b], idx) => (
              <line
                key={`gap-${idx}`}
                x1={xAt(a.xFrac).toFixed(1)}
                y1={yAt(a.displayValue).toFixed(1)}
                x2={xAt(b.xFrac).toFixed(1)}
                y2={yAt(b.displayValue).toFixed(1)}
                stroke={s.color}
                strokeWidth="1.5"
                strokeDasharray="3,3"
                opacity="0.45"
              />
            ))}
            {s.segments.map((seg, segIdx) => {
              if (seg.length <= 1) return null
              const pts = seg.map((p) => `${xAt(p.xFrac).toFixed(1)},${yAt(p.displayValue).toFixed(1)}`).join(' ')
              return (
                <polyline
                  key={`seg-${segIdx}`}
                  fill="none"
                  stroke={s.color}
                  strokeWidth="2"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  points={pts}
                />
              )
            })}
            {(s.sparse
              ? s.points
              : s.segments.filter((seg) => seg.length === 1).flatMap((seg) => seg)
            ).map((p) => (
              <circle
                key={p.day}
                cx={xAt(p.xFrac).toFixed(1)}
                cy={yAt(p.displayValue).toFixed(1)}
                r="3"
                fill={s.color}
              />
            ))}
          </g>
        ))}

        {snapshot !== null && (
          <g>
            <line
              x1={xAt(snapshot.xFrac)}
              x2={xAt(snapshot.xFrac)}
              y1={padTop}
              y2={padTop + plotH}
              stroke="var(--fg)"
              strokeOpacity="0.45"
              strokeWidth="1"
            />
            {panel.series.map((s) => {
              const pt = s.points.find((p) => p.day === snapshot.day)
              if (!pt) return null
              return (
                <circle
                  key={`cur-${s.index}`}
                  cx={xAt(pt.xFrac)}
                  cy={yAt(pt.displayValue)}
                  r="4"
                  fill={s.color}
                  stroke="var(--bg)"
                  strokeWidth="1.5"
                />
              )
            })}
          </g>
        )}
      </svg>
    )
  }

  const multiPanel = plot.panels.length > 1

  return (
    <div
      ref={boxRef}
      className="cg-plot-wrap"
      tabIndex={0}
      role="group"
      aria-label={t('app.charts.interactive_label', { name: chartName })}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerLeave={handlePointerLeave}
      onPointerUp={handlePointerLeave}
      onPointerCancel={handlePointerLeave}
      onKeyDown={handleKeyDown}
    >
      {snapshot !== null && (
        <div className="cg-cursor-bar" aria-live="polite">
          <span className="cg-cursor-date num">{weekdayDate(parseIsoDate(snapshot.date), lang)}</span>
          <div className="cg-cursor-items">
            {snapshot.items.map((item) => (
              <span key={item.index} className="cg-cursor-item">
                <i style={{ background: item.color }} />
                <span>{item.label}:</span>
                <b className="num">
                  {item.rawValue === null
                    ? '—'
                    : `${formatNumber(item.rawValue, lang, Math.abs(item.rawValue) >= 100 ? 0 : 1)}${item.unit ? ` ${item.unit}` : ''}`}
                  {plot.mode === 'index' && item.displayValue !== null ? ` (${formatNumber(roundIndex(item.displayValue), lang, 1)})` : ''}
                </b>
              </span>
            ))}
          </div>
          {snapshot.overlays.length > 0 && (
            <div className="cg-cursor-ovs">
              {snapshot.overlays.map((o, idx) => (
                <span key={idx} className="cg-cursor-ov">
                  {o.label}
                </span>
              ))}
            </div>
          )}
        </div>
      )}

      <div className="cg-stack">
        {plot.panels.map((panel, idx) => {
          const isLast = idx === plot.panels.length - 1
          return (
            <div key={panel.id} className="cg-panel">
              {multiPanel && (
                <div className="cg-panel-head">
                  <span className="cg-panel-title">
                    <i style={{ background: panel.series[0]?.color }} />
                    {panel.title}
                  </span>
                  {panel.unit && <span className="meta">{panel.unit}</span>}
                </div>
              )}
              {renderPanelSvg(panel, isLast)}
            </div>
          )
        })}
      </div>
    </div>
  )
}
