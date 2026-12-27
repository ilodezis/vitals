import { useMemo, useState } from 'react'
import { useMutation, useQueryClient, useSuspenseQuery } from '@tanstack/react-query'
import { api } from '@/api/client'
import { Disclosure } from '@/components/controls/Disclosure'
import { DomainAlerts } from '@/components/controls/DomainAlerts'
import { Badge, TextButton } from '@/components/controls/Marks'
import { FigureBody, Section } from '@/components/controls/Section'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { hasDetail, lapTime, ZONE_COLOR } from '@/features/recovery/activity'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { longDate, parseIsoDate, shortDate } from '@/lib/dates'
import { clockTime, formatCompact, formatInt, formatNumber, formatSigned } from '@/lib/format'
import { compareWithPreviousSameProgram } from './compare'
import { isWorkoutGapLong, mergeWorkoutLog, workingWeightOf, type ActivityItem } from './unified'
import { workoutsQuery } from './workoutsQuery'
import './workouts.css'

function ActivityDetail({ a }: { a: ActivityItem }) {
  const { t, lang } = useT()
  const chips: { label: string; value: string }[] = []
  if (a.training_effect_aerobic != null) chips.push({ label: t('app.activity.te_aerobic'), value: formatNumber(a.training_effect_aerobic, lang, 1) })
  if (a.training_effect_anaerobic != null) chips.push({ label: t('app.activity.te_anaerobic'), value: formatNumber(a.training_effect_anaerobic, lang, 1) })
  if (a.elevation_gain_meters != null) chips.push({ label: t('app.activity.elevation'), value: `${formatInt(a.elevation_gain_meters, lang)} ${t('app.unit.m')}` })
  if (a.avg_power != null) chips.push({ label: t('app.activity.power'), value: `${formatInt(a.avg_power, lang)} ${t('app.unit.w')}` })
  const zoneMax = Math.max(1, ...a.hr_zones.map((z) => z.seconds))

  return (
    <div className="act-d">
      {chips.length > 0 && (
        <div className="act-chips">
          {chips.map((c) => (
            <span key={c.label}>
              {c.label} <b className="num">{c.value}</b>
            </span>
          ))}
        </div>
      )}
      {a.hr_zones.length > 0 && (
        <div className="act-block">
          <div className="act-cap">{t('app.activity.hr_zones')}</div>
          {a.hr_zones.map((z) => (
            <div key={z.zone} className="zone-row">
              <span className="m num">{t('app.activity.zone', { n: z.zone })}</span>
              <div className="zbar">
                <i style={{ width: `${Math.round((z.seconds / zoneMax) * 100)}%`, background: ZONE_COLOR[z.zone - 1] ?? 'var(--muted)' }} />
              </div>
              <span className="m num zone-min">{t('app.duration.min', { m: Math.round(z.seconds / 60) })}</span>
            </div>
          ))}
        </div>
      )}
      {a.splits.length > 1 && (
        <div className="act-block spl">
          <div className="act-cap">{t('app.activity.splits')}</div>
          <div className="spl-r spl-h">
            <span>#</span>
            <span>{t('app.activity.split_distance')}</span>
            <span>{t('app.activity.split_time')}</span>
            <span>{t('app.activity.split_hr')}</span>
          </div>
          {a.splits.map((sp) => (
            <div key={sp.index} className="spl-r num">
              <span>{sp.index}</span>
              <span>{sp.distance_meters ? `${formatNumber(sp.distance_meters / 1000, lang, 2)} ${t('app.unit.km')}` : '—'}</span>
              <span>{sp.duration_seconds ? lapTime(sp.duration_seconds) : '—'}</span>
              <span>{sp.avg_hr ?? '—'}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}

export default function WorkoutsScreen() {
  const { t, tOr, lang } = useT()
  const queryClient = useQueryClient()

  const { data: view } = useSuspenseQuery(workoutsQuery)

  const [openLogKey, setOpenLogKey] = useState<string | null>(null)
  const [selectedTemplateId, setSelectedTemplateId] = useState<string | null>(null)

  const syncMutation = useMutation({
    mutationFn: async () => {
      const res = await api.POST('/api/v1/workouts/sync')
      if (!res.data?.ok) throw new Error('Workout sync failed')
      return res.data
    },
    onSuccess: (data) => {
      void queryClient.invalidateQueries({ queryKey: ['workouts'] })
      void queryClient.invalidateQueries({ queryKey: ['session'] })
      toast(t('app.workouts.synced', { count: data.synced }))
    },
    onError: () => toast(t('hevy.sync_error'), { icon: 'warn' }),
  })

  const workouts = view.workouts ?? []
  const activities = view.activities ?? []
  const catalog = view.catalog ?? []
  const logEntries = useMemo(() => mergeWorkoutLog(workouts, activities), [workouts, activities])
  const latestSession = workouts[0]
  const longGap = isWorkoutGapLong(view.days_since_last_workout)
  const sameProgramComparison = compareWithPreviousSameProgram(workouts)
  const comparisonParts: string[] = []
  if (sameProgramComparison !== null) {
    if (sameProgramComparison.durationDeltaMin != null) {
      comparisonParts.push(
        t('app.workouts.delta_min', { val: formatSigned(sameProgramComparison.durationDeltaMin, lang, 0) }),
      )
    }
    if (sameProgramComparison.exerciseCountDelta !== 0) {
      comparisonParts.push(
        t('app.workouts.delta_ex', { val: formatSigned(sameProgramComparison.exerciseCountDelta, lang, 0) }),
      )
    }
  }
  const activeExId = selectedTemplateId || (catalog[0]?.exercise_template_id ?? null)
  const selectedEx = catalog.find((c) => c.exercise_template_id === activeExId)

  const dirGlyph = (dir: 'up' | 'down' | 'flat' | 'none') => {
    if (dir === 'up') return `↑ ${t('app.workouts.dir_up')}`
    if (dir === 'down') return `↓ ${t('app.workouts.dir_down')}`
    if (dir === 'flat') return `→ ${t('app.workouts.dir_flat')}`
    return ''
  }

  return (
    <>
      <TopBar
        title={t('nav.hevy')}
        right={
          <button
            type="button"
            className={cx('ibtn', syncMutation.isPending && 'spin')}
            onClick={() => !syncMutation.isPending && syncMutation.mutate()}
            aria-label={t('app.sync')}
          >
            <Icon name="sync" />
          </button>
        }
      />
      <Mast
        screen="workouts"
        actions={
          <TextButton
            icon="sync"
            onClick={() => syncMutation.mutate()}
            disabled={syncMutation.isPending}
          >
            {syncMutation.isPending ? t('app.syncing') : t('app.sync')}
          </TextButton>
        }
      />
      <Headline title={t('nav.hevy')}>
        <div className="figs inline n3">
          <div className="f">
            <FigureBody
              value={view.last_workout_date ? shortDate(parseIsoDate(view.last_workout_date), lang) : '—'}
              label={t('app.workouts.latest_session')}
              sub={
                longGap && view.days_since_last_workout != null
                  ? t('app.workouts.gap_notice', { n: view.days_since_last_workout })
                  : latestSession?.title || undefined
              }
              tone={longGap ? 'bad' : undefined}
            />
          </div>
          <div className="f">
            <FigureBody value={view.workout_count} label={t('app.workouts.total')} />
          </div>
          <div className="f">
            <FigureBody value={view.exercise_count} label={t('app.workouts.in_catalog')} />
          </div>
        </div>
      </Headline>
      <DomainAlerts domain="workouts" />

      {/* Split layout: exercises list left, selected chart + technique right */}
      <div className="grid wk-split">
        <div className="c5">
          <Section title={t('app.workouts.exercises')}>
            <div className="rows wk-catalog">
              {catalog.length === 0 && (
                <div className="row"><span className="m">{t('app.empty')}</span></div>
              )}
              {catalog.map((c) => {
                const isSel = c.exercise_template_id === activeExId
                const ww = workingWeightOf(c)
                const dirText = dirGlyph(ww.direction)
                return (
                  <button
                    key={c.exercise_template_id}
                    type="button"
                    className={cx('pick', isSel && 'sel')}
                    aria-pressed={isSel}
                    onClick={() => setSelectedTemplateId(c.exercise_template_id)}
                  >
                    <div className="pick-main">
                      <div className="t">{c.title}</div>
                      <div className="m num">{t('app.workouts.sessions_count', { count: c.sessions_count })}</div>
                    </div>
                    <div className="pick-right">
                      <span className="pick-wt num">
                        {ww.lastKg != null ? t('app.unit.kg_value', { value: formatCompact(ww.lastKg, lang, 2) }) : '—'}
                      </span>
                      {dirText !== '' && (
                        <span className={cx('pick-dir', ww.direction)}>{dirText}</span>
                      )}
                    </div>
                  </button>
                )
              })}
            </div>
          </Section>
        </div>

        <div className="c7">
          {selectedEx && (
            <div className="sticky">
              <Section
                title={t('app.workouts.working_weight', { title: selectedEx.title })}
                meta={
                  selectedEx.progression_verdict === 'advance' ? (
                    <Badge tone="good">{t('app.workouts.verdict_advance')}</Badge>
                  ) : selectedEx.progression_verdict === 'hold' ? (
                    <Badge tone="violet">{t('app.workouts.verdict_hold')}</Badge>
                  ) : selectedEx.progression_verdict === 'deload' ? (
                    <Badge tone="bad">{t('app.workouts.verdict_deload')}</Badge>
                  ) : undefined
                }
              >
                <div className="panel wk-chart">
                  {selectedEx.working_weight_series.length > 0 ? (() => {
                    const pts = selectedEx.working_weight_series
                    const weights = pts.map((p) => p.weight_kg)
                    const minW = Math.min(...weights)
                    const maxW = Math.max(...weights)
                    const midW = (minW + maxW) / 2
                    const rangeW = maxW - minW || 1
                    const path = pts
                      .map((p, idx) => {
                        const x = (idx / (pts.length - 1 || 1)) * 400
                        const y = 140 - ((p.weight_kg - minW) / rangeW) * 120
                        return `${idx === 0 ? 'M' : 'L'} ${x.toFixed(1)} ${y.toFixed(1)}`
                      })
                      .join(' ')
                    const firstPt = pts[0]
                    const lastPt = pts[pts.length - 1]
                    return (
                      <div>
                        <div className="wk-plot">
                          <div className="wk-y num">
                            <span>{formatCompact(maxW, lang)}</span>
                            <span>{formatCompact(midW, lang)}</span>
                            <span>{formatCompact(minW, lang)}</span>
                          </div>
                          <div className="wk-svg">
                            <svg width="100%" height="100%" viewBox="0 0 400 160" preserveAspectRatio="none">
                              <line x1="0" y1="80" x2="400" y2="80" stroke="var(--line)" strokeDasharray="3 3" />
                              <path
                                d={path}
                                fill="none"
                                stroke="var(--violet)"
                                strokeWidth="2.5"
                                strokeLinecap="round"
                                strokeLinejoin="round"
                              />
                            </svg>
                          </div>
                        </div>
                        <div className="wk-x">
                          <span className="m num">{firstPt?.date ? shortDate(parseIsoDate(firstPt.date), lang) : ''}</span>
                          <span className="m num">
                            {lastPt?.date ? shortDate(parseIsoDate(lastPt.date), lang) : ''}
                            {lastPt?.weight_kg != null ? ` · ${t('app.unit.kg_value', { value: formatCompact(lastPt.weight_kg, lang, 2) })}` : ''}
                          </span>
                        </div>
                      </div>
                    )
                  })() : (
                    <p className="sub wk-none">{t('app.workouts.no_data')}</p>
                  )}

                  {selectedEx.latest_notes && (
                    <div className="tech">
                      <b>{t('app.workouts.technique')}</b>
                      {selectedEx.latest_notes}
                    </div>
                  )}
                </div>
              </Section>
            </div>
          )}
        </div>
      </div>

      {/* Unified workout & activity log below */}
      <Section
        title={t('app.workouts.log_title')}
        meta={
          sameProgramComparison !== null && comparisonParts.length > 0
            ? t('app.workouts.prev_same_program', {
                date: shortDate(parseIsoDate(sameProgramComparison.previousDate), lang),
                program: sameProgramComparison.program,
                delta: comparisonParts.join(', '),
              })
            : undefined
        }
      >
        <div className="wk-log">
          {logEntries.length === 0 && (
            <div className="row"><span className="m">{t('app.empty')}</span></div>
          )}
          {logEntries.map((entry) => {
            if (entry.kind === 'hevy') {
              const w = entry.workout
              const key = `h:${w.id}`
              const isOpen = openLogKey === key
              const hrLabel =
                w.avg_hr != null
                  ? w.max_hr != null
                    ? t('app.workouts.hr_range', { avg: formatInt(w.avg_hr, lang), max: formatInt(w.max_hr, lang) })
                    : t('app.workouts.hr_short', { avg: formatInt(w.avg_hr, lang) })
                  : null
              const kcalLabel = w.calories != null ? t('app.unit.kcal_value', { value: formatInt(w.calories, lang) }) : null
              return (
                <Disclosure
                  key={key}
                  open={isOpen}
                  onToggle={() => setOpenLogKey(isOpen ? null : key)}
                  title={w.title}
                  sub={[
                    w.program ? t('app.workouts.program', { program: w.program }) : null,
                    longDate(parseIsoDate(w.date), lang),
                    hrLabel,
                    kcalLabel,
                  ].filter(Boolean).join(' · ')}
                  count={w.duration_min ? t('app.duration.min', { m: w.duration_min }) : undefined}
                >
                  <div className="disc-body">
                    {(hrLabel || kcalLabel) && (
                      <div className="wk-hevy-stats">
                        {hrLabel && <span>{t('app.activity.hr_avg_max')}: <b className="num">{hrLabel}</b></span>}
                        {kcalLabel && <span>{t('app.activity.calories')}: <b className="num">{kcalLabel}</b></span>}
                      </div>
                    )}
                    {w.exercises.map((ex, eIdx) => (
                      <div key={eIdx} className="ex">
                        <button
                          type="button"
                          className="ex-t"
                          onClick={() => setSelectedTemplateId(ex.exercise_template_id ?? null)}
                        >
                          {ex.title}
                        </button>
                        <div className="sets">
                          {ex.sets.map((s, sIdx) => (
                            <span key={sIdx} className="set num">
                              {s.set_type === 'warmup' && <i>W</i>}
                              {s.weight_kg != null ? t('app.unit.kg_value', { value: formatCompact(s.weight_kg, lang, 2) }) : ''}
                              {s.reps != null ? ` × ${s.reps}` : ''}
                            </span>
                          ))}
                        </div>
                      </div>
                    ))}
                  </div>
                </Disclosure>
              )
            }

            const a = entry.activity
            const key = `g:${a.id}`
            const mins = Math.round(a.duration_seconds / 60)
            const dist = a.distance_meters ? `${formatNumber(a.distance_meters / 1000, lang, 2)} ${t('app.unit.km')}` : '—'
            return (
              <div key={key} className="panel act">
                <div className="act-h">
                  <div>
                    <div className="act-t">{a.name}</div>
                    {a.activity_type && tOr(`garmin.activity.${a.activity_type}`, a.activity_type) !== a.name && (
                      <div className="m">{tOr(`garmin.activity.${a.activity_type}`, a.activity_type)}</div>
                    )}
                  </div>
                  <span className="m num">
                    {shortDate(parseIsoDate(a.start_time), lang)} {clockTime(a.start_time.slice(11))}
                  </span>
                </div>
                <div className="act-s">
                  <div>
                    <b className="num">{t('app.duration.min', { m: mins })}</b>
                    <small>{t('app.activity.duration')}</small>
                  </div>
                  <div>
                    <b className="num">{dist}</b>
                    <small>{t('app.activity.distance')}</small>
                  </div>
                  <div>
                    <b className="num">{a.calories != null ? t('app.unit.kcal_value', { value: formatInt(a.calories, lang) }) : '—'}</b>
                    <small>{t('app.activity.calories')}</small>
                  </div>
                  <div>
                    <b className="num">{a.avg_hr ?? '—'}{a.max_hr ? ` / ${a.max_hr}` : ''}</b>
                    <small>{t('app.activity.hr_avg_max')}</small>
                  </div>
                </div>
                {hasDetail(a) && (
                  <Disclosure
                    open={openLogKey === key}
                    onToggle={() => setOpenLogKey(openLogKey === key ? null : key)}
                    title={t('app.activity.details')}
                    className="act-more"
                  >
                    <ActivityDetail a={a} />
                  </Disclosure>
                )}
              </div>
            )
          })}
        </div>
      </Section>
    </>
  )
}
