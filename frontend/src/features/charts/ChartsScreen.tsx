import { useMemo, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, ok, failText } from '@/api/client'
import { useTodayIso } from '@/app/session'
import { ActionMenu, ConfirmButton } from '@/components/controls/ConfirmButton'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { TextButton } from '@/components/controls/Marks'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { useT } from '@/i18n/useT'
import { parseIsoDate, shortDate } from '@/lib/dates'
import { cx } from '@/lib/cx'
import { emptySeries, MAX_SERIES, metricOf, metricOptionLabel, metricsOf, needsParam, pickDomain, pickMetric, readCatalog, rowReady, seriesBody, type SeriesDraft } from './catalog'
import { buildPlot } from './plot'
import { SeriesPlot } from './SeriesPlot'
import { useChartsView } from './useChartsView'
import './charts.css'

export default function ChartsScreen() {
  const { t, lang } = useT()
  const todayIso = useTodayIso()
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

  const handleDeleteChart = async (id: string): Promise<boolean> => {
    try {
      await ok(api.DELETE('/api/v1/charts/{chart_id}', {
        params: { path: { chart_id: id } },
      }))
      toast(t('common.deleted'))
      refresh()
      return true
    } catch (err) {
      toast(failText(err, t('app.charts.delete_failed')), { icon: 'warn' })
      return false
    }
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
            <button type="button" className="ibtn" onClick={() => setFormOpen(false)} aria-label={t('common.close')}>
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
            const plot = buildPlot(c, { normalizeOverride: override, todayIso })
            const canToggleMode = !plot.empty && (c.normalize || plot.series.length > 1)
            const inIndexMode = plot.mode === 'index'
            const visibleSeries = plot.series.filter((s) => s.points.length > 0)
            return (
              <section key={c.id} className="sec cg" data-item>
                <div className="sec-h">
                  <h2>{c.name}</h2>
                  <span className="acts">
                    <ActionMenu label={t('app.actions_for', { name: c.name })}>
                      {(close) => (
                        <ConfirmButton
                          key={c.id}
                          text
                          label={t('common.delete')}
                          confirmLabel={t('app.confirm_delete_named', { name: c.name })}
                          onConfirm={async () => {
                            const okDel = await handleDeleteChart(c.id)
                            if (okDel) close()
                          }}
                        />
                      )}
                    </ActionMenu>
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
                  <div className="chart">
                    <SeriesPlot chartName={c.name} plot={plot} />
                  </div>
                  <div className="legend">
                    {visibleSeries.map((s) => (
                      <span key={s.index}>
                        <i style={{ background: s.color }} />
                        {s.label}
                        {s.unit && !inIndexMode ? ` (${s.unit})` : ''}
                      </span>
                    ))}
                    {plot.overlays.length > 0 && (
                      <span>
                        <i className="band" />
                        {t('app.charts.timeline_events')}
                      </span>
                    )}
                    {plot.nowFrac !== null && (
                      <span>
                        <i className="now" />
                        {t('app.now')}
                      </span>
                    )}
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
