import { useMemo, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, ok, failText } from '@/api/client'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { TextButton } from '@/components/controls/Marks'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { useT } from '@/i18n/useT'
import { parseIsoDate, shortDate } from '@/lib/dates'
import { cx } from '@/lib/cx'
import { formatNumber } from '@/lib/format'
import { emptySeries, MAX_SERIES, metricOf, metricOptionLabel, metricsOf, needsParam, pickDomain, pickMetric, readCatalog, rowReady, seriesBody, type SeriesDraft } from './catalog'
import { buildPlot, type PlotModel, type PlotPanel } from './plot'
import { useChartsView } from './useChartsView'
import './charts.css'

export default function ChartsScreen() {
  const { t, lang } = useT()
  const view = useChartsView()
  const queryClient = useQueryClient()

  const [formOpen, setFormOpen] = useState(false)
  const [chartName, setChartName] = useState('')
  const [normalize, setNormalize] = useState(false)
  const domains = useMemo(() => readCatalog(view.catalog), [view.catalog])
  const [seriesRows, setSeriesRows] = useState<SeriesDraft[]>([emptySeries()])
  const [isSubmitting, setIsSubmitting] = useState(false)
  const [modeOverrides, setModeOverrides] = useState<Record<string, boolean>>({})

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: ['charts'] })
  }

  const addSeriesRow = () => {
    if (seriesRows.length >= MAX_SERIES) {
      toast(t('app.charts.max_8_series'), { icon: 'warn' })
      return
    }
    setSeriesRows([...seriesRows, emptySeries()])
  }

  const removeSeriesRow = (index: number) => {
    if (seriesRows.length <= 1) return
    setSeriesRows(seriesRows.filter((_, i) => i !== index))
  }

  const updateSeriesRow = (index: number, change: (row: SeriesDraft) => SeriesDraft) => {
    setSeriesRows((prev) => prev.map((row, i) => (i === index ? change(row) : row)))
  }

  const handleSaveChart = async (): Promise<boolean> => {
    if (!chartName.trim()) {
      toast(t('app.charts.enter_name'), { icon: 'warn' })
      return false
    }
    if (!seriesRows.every((r) => rowReady(domains, r))) {
      toast(t('app.charts.pick_all'), { icon: 'warn' })
      return false
    }
    setIsSubmitting(true)
    try {
      await ok(api.POST('/api/v1/charts', {
        body: {
          name: chartName.trim(),
          normalize,
          series: seriesRows.map((r) => seriesBody(domains, r)),
        },
      }))
      toast(t('app.charts.chart_saved'))
      setFormOpen(false)
      setChartName('')
      setSeriesRows([emptySeries()])
      refresh()
      return true
    } catch (err) {
      toast(failText(err, t('app.charts.save_failed')), { icon: 'warn' })
      return false
    } finally {
      setIsSubmitting(false)
    }
  }

  const handleDeleteChart = async (id: string) => {
    try {
      await ok(api.DELETE('/api/v1/charts/{chart_id}', {
        params: { path: { chart_id: id } },
      }))
      toast(t('common.deleted'))
      refresh()
    } catch (err) {
      toast(failText(err, t('app.charts.delete_failed')), { icon: 'warn' })
    }
  }

  const formatTick = (v: number) => formatNumber(v, lang, Math.abs(v) >= 100 ? 0 : 1)

  const renderPanelSvg = (plot: PlotModel, panel: PlotPanel, showXAxis: boolean) => {
    const w = 480
    const h = showXAxis ? 164 : 138
    const padLeft = 44
    const padRight = 16
    const padTop = 14
    const padBottom = showXAxis ? 26 : 10

    const plotW = w - padLeft - padRight
    const plotH = h - padTop - padBottom
    const yRange = panel.yMax - panel.yMin || 1
    const yAt = (v: number) => padTop + plotH - ((v - panel.yMin) / yRange) * plotH
    const xAt = (xFrac: number) => padLeft + xFrac * plotW

    const firstDate = plot.minDate ? shortDate(parseIsoDate(plot.minDate), lang) : ''
    const lastDate = plot.maxDate ? shortDate(parseIsoDate(plot.maxDate), lang) : ''
    const showIndex100 = plot.mode === 'index' && 100 >= panel.yMin && 100 <= panel.yMax

    return (
      <svg viewBox={`0 0 ${w} ${h}`} className="chart-svg">
        <line x1={padLeft} y1={padTop} x2={w - padRight} y2={padTop} stroke="var(--line)" strokeWidth="1" />
        <line
          x1={padLeft}
          y1={padTop + plotH / 2}
          x2={w - padRight}
          y2={padTop + plotH / 2}
          stroke="var(--line)"
          strokeWidth="1"
          strokeDasharray="2,2"
        />
        <line x1={padLeft} y1={padTop + plotH} x2={w - padRight} y2={padTop + plotH} stroke="var(--line)" strokeWidth="1" />

        {showIndex100 && (
          <line
            x1={padLeft}
            y1={yAt(100)}
            x2={w - padRight}
            y2={yAt(100)}
            stroke="var(--muted)"
            strokeWidth="1"
            strokeDasharray="4,3"
            opacity="0.6"
          />
        )}

        <text x={padLeft - 6} y={padTop + 4} textAnchor="end" fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
          {formatTick(panel.yMax)}
        </text>
        <text x={padLeft - 6} y={padTop + plotH / 2 + 4} textAnchor="end" fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
          {formatTick(panel.yMid)}
        </text>
        <text x={padLeft - 6} y={padTop + plotH + 4} textAnchor="end" fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
          {formatTick(panel.yMin)}
        </text>

        {showXAxis &&
          (plot.singleDay ? (
            firstDate && (
              <text x={padLeft + plotW / 2} y={h - 6} textAnchor="middle" fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
                {firstDate}
              </text>
            )
          ) : (
            <>
              {firstDate && (
                <text x={padLeft} y={h - 6} fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
                  {firstDate}
                </text>
              )}
              {lastDate && (
                <text x={w - padRight} y={h - 6} textAnchor="end" fill="var(--muted)" fontSize="11" fontFamily="var(--f-text)">
                  {lastDate}
                </text>
              )}
            </>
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
      </svg>
    )
  }

  const renderChartBody = (plot: PlotModel) => {
    if (plot.empty) {
      return <div className="chart-empty">{t('app.charts.no_data_period')}</div>
    }

    const multiPanel = plot.panels.length > 1
    return (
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
              {renderPanelSvg(plot, panel, isLast)}
            </div>
          )
        })}
      </div>
    )
  }

  return (
    <>
      <TopBar
        title={t('nav.charts')}
        right={
          <button
            type="button"
            className="ibtn"
            onClick={() => setFormOpen(true)}
            aria-label={t('app.charts.new_chart')}
          >
            <Icon name="plus" />
          </button>
        }
      />
      <Mast
        screen="charts"
        actions={
          <button type="button" className="ghost" onClick={() => setFormOpen(true)}>
            <Icon name="plus" />
            <span>{t('app.charts.new_chart')}</span>
          </button>
        }
      />
      <Headline title={t('nav.charts')}>
        <div className="figs inline">
          <div className="f">
            <div className="f-v">{view.count || view.charts.length}</div>
            <div className="f-l">{t('app.charts.charts_count')}</div>
          </div>
        </div>
      </Headline>

      {/* New Chart Constructor Form Modal */}
      {formOpen && (
        <div className="panel fpanel">
          <div className="panel-h">
            <h3>{t('app.charts.new_chart')}</h3>
            <button type="button" className="ibtn" onClick={() => setFormOpen(false)}>
              <Icon name="x" />
            </button>
          </div>
          <div className="form">
            <label className="field">
              <span className="flabel">{t('app.charts.chart_name')}</span>
              <input
                className="input"
                placeholder={t('app.charts.name_placeholder')}
                value={chartName}
                onChange={(e) => setChartName(e.target.value)}
              />
            </label>

            {/* Series rows */}
            <div className="srows">
              {seriesRows.map((r, i) => (
                <div key={i} className="srow">
                  <span className="flabel">{t('app.charts.row_n', { n: i + 1 })}</span>
                  <div className="srow-f">
                    <select
                      className="input"
                      aria-label={t('app.charts.domain')}
                      value={r.domain}
                      onChange={(e) => updateSeriesRow(i, (row) => pickDomain(row, e.target.value))}
                    >
                      <option value="" disabled>
                        {t('app.charts.pick_domain')}
                      </option>
                      {domains.map((d) => (
                        <option key={d.key} value={d.key}>
                          {d.label}
                        </option>
                      ))}
                    </select>
                    <select
                      className="input"
                      aria-label={t('app.charts.metric')}
                      value={r.metricKey}
                      disabled={r.domain === ''}
                      onChange={(e) => updateSeriesRow(i, (row) => pickMetric(row, e.target.value))}
                    >
                      <option value="" disabled>
                        {t('app.charts.pick_metric')}
                      </option>
                      {metricsOf(domains, r.domain).map((m) => (
                        <option key={m.key} value={m.key}>
                          {metricOptionLabel(m)}
                        </option>
                      ))}
                    </select>
                    {needsParam(metricOf(domains, r.domain, r.metricKey)) && (
                      <select
                        className="input"
                        aria-label={t('app.charts.param')}
                        value={r.param}
                        onChange={(e) => updateSeriesRow(i, (row) => ({ ...row, param: e.target.value }))}
                      >
                        <option value="" disabled>
                          {(metricOf(domains, r.domain, r.metricKey)?.params.length ?? 0) > 0 ? t('app.charts.pick_param') : t('app.charts.no_params')}
                        </option>
                        {metricOf(domains, r.domain, r.metricKey)?.params.map((p) => (
                          <option key={p.value} value={p.value}>
                            {p.label}
                          </option>
                        ))}
                      </select>
                    )}
                  </div>
                  {seriesRows.length > 1 && (
                    <button
                      type="button"
                      className="ibtn"
                      onClick={() => removeSeriesRow(i)}
                      aria-label={t('common.delete')}
                    >
                      <Icon name="x" />
                    </button>
                  )}
                </div>
              ))}
            </div>

            {seriesRows.length < MAX_SERIES && (
              <button type="button" className="ghost" onClick={addSeriesRow}>
                <Icon name="plus" />
                <span>{t('app.charts.add_metric')}</span>
              </button>
            )}

            <button type="button" className={cx('tgl', normalize && 'on')} aria-pressed={normalize} onClick={() => setNormalize(!normalize)}>
              <i />
              {t('app.charts.normalize_label')}
            </button>

            <div className="form-acts">
              <PrimaryButton
                className="btn grow"
                onPress={handleSaveChart}
                disabled={isSubmitting}
              >
                {t('app.charts.save_chart')}
              </PrimaryButton>
              <button
                type="button"
                className="ghost"
                onClick={() => setFormOpen(false)}
              >
                {t('common.cancel')}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Charts Gallery */}
      {view.charts.length > 0 ? (
        <div className="cgal">
          {view.charts.map((c) => {
            const override = modeOverrides[c.id]
            const plot = buildPlot(c, { normalizeOverride: override })
            const canToggleMode = !plot.empty && (c.normalize || plot.series.length > 1)
            const inIndexMode = plot.mode === 'index'
            return (
              <section key={c.id} className="sec cg" data-item>
                <div className="sec-h">
                  <h2>{c.name}</h2>
                  <span className="acts">
                    <ConfirmButton
                      key={c.id}
                      text
                      label={t('common.delete')}
                      confirmLabel={t('app.confirm_delete_named', { name: c.name })}
                      onConfirm={() => handleDeleteChart(c.id)}
                    />
                  </span>
                </div>
                {(inIndexMode || plot.unavailableReason !== null || override !== undefined) && (
                  <div className="cg-bar">
                    <span className="meta cg-note">
                      {inIndexMode && plot.baseDate
                        ? [
                            t('app.charts.index_base', { date: shortDate(parseIsoDate(plot.baseDate), lang) }),
                            plot.earlierPointsCount > 0 ? t('app.charts.index_earlier_hint') : null,
                          ]
                            .filter(Boolean)
                            .join(' · ')
                        : plot.unavailableReason === 'no_common_date'
                          ? t('app.charts.index_unavailable_common')
                          : plot.unavailableReason === 'zero_base'
                            ? t('app.charts.index_unavailable_zero')
                            : null}
                    </span>
                    {canToggleMode && plot.unavailableReason === null && (
                      <TextButton
                        onClick={() =>
                          setModeOverrides((prev) => ({
                            ...prev,
                            [c.id]: !inIndexMode,
                          }))
                        }
                      >
                        {inIndexMode ? t('app.charts.mode_raw') : t('app.charts.mode_index')}
                      </TextButton>
                    )}
                  </div>
                )}
                <div className="panel bare">
                  <div className="chart">{renderChartBody(plot)}</div>
                  <div className="legend">
                    {c.series.map((s, idx) => {
                      const ps = plot.series[idx]
                      const color = ps?.color ?? ''
                      return (
                        <span key={idx}>
                          <i style={{ background: color }} />
                          {s.label}
                          {s.unit && !inIndexMode ? ` (${s.unit})` : ''}
                        </span>
                      )
                    })}
                    {c.overlays?.length > 0 && (
                      <span>
                        <i className="band" />
                        {t('app.charts.timeline_events')}
                      </span>
                    )}
                    <span>
                      <i className="now" />
                      {t('app.now')}
                    </span>
                  </div>
                </div>
              </section>
            )
          })}
        </div>
      ) : (
        <div className="empty charts-empty">
          <Icon name="chart" />
          <p>{t('app.charts.empty_title')}</p>
          <small>{t('app.charts.empty_desc')}</small>
        </div>
      )}
    </>
  )
}
