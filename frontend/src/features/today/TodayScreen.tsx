import { Fragment, useState, type CSSProperties } from 'react'
import { useQuery } from '@tanstack/react-query'
import { normalizeDayEnd, useSession } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { alertIdOf, alertsQuery, useHideAlerts } from '@/components/controls/alerts'
import { Dot, Delta, TextButton } from '@/components/controls/Marks'
import { Meter, RangeBar } from '@/components/controls/Meters'
import { Odometer } from '@/components/controls/Odometer'
import { Section, FigureBody } from '@/components/controls/Section'
import { rangeAxis } from '@/components/controls/gauges'
import { Icon } from '@/components/icons/Icon'
import { openLogSheet } from '@/components/sheet/logSheetStore'
import { MODULE_SCREEN } from '@/components/shell/nav'
import { ScreenLink, useGo } from '@/components/shell/navigation'
import { TopBar } from '@/components/shell/PageHead'
import { useScreen } from '@/components/shell/ScreenFrame'
import { requestNewEvent } from '@/features/timeline/newEventIntent'
import { WeightForm } from '@/features/weight/WeightForm'
import { useLatestWeight } from '@/features/weight/weightLog'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { daysBetween, fullDate, longDate, parseIsoDate, relativeDay } from '@/lib/dates'
import { formatCompact, formatInt, formatNumber, formatPercent, formatSigned, precisionForRange } from '@/lib/format'
import { prefersReducedMotion, useReducedMotion } from '@/lib/motion'
import { durationText } from '@/lib/units'
import { useClock } from '@/lib/useClock'
import { corridorStatus, forecastPhrase, goalProgress, isEmptyToday, partitionAttention, pickTodayHeadline, weightTrendTone } from './derive'
import { feedLine } from './feedLine'
import type { AttentionItem, TodayFigure, TodayPhase, TodayView, WeekChange } from './types'
import { PlanSteps } from './PlanSteps'
import { useTodayView } from './useTodayView'
import './today.css'

/** The words of a sentence, one by one, for the entrance: each fades up out of a blur a little
 *  after the one before. */
function Words({ text, from, step }: { text: string; from: number; step: number }) {
  const reduced = useReducedMotion()
  return (
    <>
      {text.split(' ').map((word, i) => (
        <Fragment key={i}>
          <span
            className="w"
            style={reduced ? undefined : { animationDelay: `${60 + (from + i) * step}ms` }}
          >
            {word}
          </span>{' '}
        </Fragment>
      ))}
    </>
  )
}

/** The clock in the kicker; it alone re-renders on the minute. */
function Clock({ dayEnd }: { dayEnd?: string }) {
  const clock = useClock()
  const { t } = useT()
  const cutoff = normalizeDayEnd(dayEnd)
  return (
    <>
      <span className="num">{clock}</span>
      {clock < cutoff && (
        <>
          {' '}
          <span className="sep" /> {t('app.today.day_until', { time: cutoff })}
        </>
      )}
    </>
  )
}

/** What each week-over-week row measures in, and how many decimals its numbers carry. */
const CHANGE_UNIT: Partial<Record<WeekChange['key'], string>> = {
  weight: 'app.unit.kg',
  hrv_avg: 'app.unit.ms',
  calories: 'app.unit.kcal',
}
const CHANGE_DIGITS: Partial<Record<WeekChange['key'], number>> = { calories: 0 }

const figureOf = (view: TodayView, key: TodayFigure['key']): TodayFigure | undefined => view.figures.find((f) => f.key === key)

/** A figure that has no reading yet stays where it is, as a dash. */
function Reading({ value, format }: { value: number | null; format: (n: number) => string }) {
  return value === null ? <span>—</span> : <Odometer value={format(value)} />
}

export default function TodayScreen() {
  const { t, lang, plural } = useT()
  const view = useTodayView()
  const go = useGo()
  const { enabled_modules: modules, day_end: dayEnd } = useSession()
  const { firstVisit } = useScreen()
  const [intro] = useState(() => firstVisit && !prefersReducedMotion())
  // Only a weigh-in that was not there when the screen opened plays the entrance.
  const [hadWeighIn] = useState(() => view.feed.some((row) => row.kind === 'weight'))
  const [digestExpanded, setDigestExpanded] = useState(false)
  const [infoExpanded, setInfoExpanded] = useState(false)
  // The alerts behind the attention list, by id: what the cross on a line hides.
  const alerts = useQuery(alertsQuery('today')).data ?? []
  const { hide: hideAlert } = useHideAlerts('today')

  const today = parseIsoDate(view.date)
  const labels = { today: t('app.today_word'), yesterday: t('app.yesterday_word') }
  const headline = pickTodayHeadline(view)
  const emptyFirstRun = isEmptyToday(view)
  const attention = partitionAttention(view.attention)
  const hasUrgentAlerts = attention.blocks.length > 0 || attention.warns.length > 0

  const weight = figureOf(view, 'weight')
  // The big number is the latest reading, which can be a week old: say so, or the screen
  // hides that the weigh-ins stopped.
  const latestWeighIn = useLatestWeight().date
  const weightAgeDays = latestWeighIn === null ? 0 : daysBetween(parseIsoDate(latestWeighIn), today)
  const sleep = figureOf(view, 'sleep_score')
  const hrv = figureOf(view, 'hrv_avg')
  const battery = figureOf(view, 'body_battery_high')
  const calories = figureOf(view, 'calories')
  const steps = figureOf(view, 'steps')
  // While the weight is held, sleep takes the wide place and the scale steps back among the rest.
  const phase = view.phase
  const trend = weight?.trend ?? null
  const flat = trend === null || Math.abs(trend) < 0.05
  const hrvStatus = corridorStatus(hrv?.value ?? null, hrv?.corridor ?? null)
  const hrvDigits = hrv?.corridor != null ? precisionForRange(hrv.value, hrv.corridor.lo, hrv.corridor.hi, 0) : 1
  const caloriesDigits = calories?.corridor != null ? precisionForRange(calories.value, calories.corridor.lo, calories.corridor.hi, 0) : 0
  const shown = view.figures.length

  const chevron = <Icon name="chevR" className="go" />
  const entries = view.feed.length
  const hasAnyCorridor = view.changes.some((c) => c.lo !== null && c.hi !== null)

  const renderAttentionItem = (item: AttentionItem, idx: number) => {
    const screen = item.domain === null ? undefined : MODULE_SCREEN[item.domain]?.screen
    const body = (
      <>
        {item.severity === 'note' && <span className="obs">{t('today.observation_prefix')}</span>}
        {item.message}
      </>
    )
    const alertId = alertIdOf(item, alerts)
    const key = `${item.severity}:${item.domain ?? 'none'}:${item.message}:${idx}`
    if (alertId !== undefined) {
      return (
        <Alert key={key} tone={item.severity} onDismiss={() => hideAlert(alertId)} dismissLabel={t('alert.hide')}>
          {screen === undefined ? (
            body
          ) : (
            <ScreenLink screen={screen} className="alert-link">
              {body}
            </ScreenLink>
          )}
        </Alert>
      )
    }
    return screen === undefined ? (
      <Alert key={key} tone={item.severity}>
        {body}
      </Alert>
    ) : (
      <Alert key={key} as={ScreenLink} screen={screen} tone={item.severity}>
        {body}
      </Alert>
    )
  }

  let headlineText = t('app.today.headline_neutral')
  let headlineSub = ''
  if (headline.kind === 'digest') {
    headlineText = headline.lead
    headlineSub = headline.note
  } else if (headline.kind === 'change') {
    const digits = CHANGE_DIGITS[headline.key] ?? 1
    const unitKey = CHANGE_UNIT[headline.key]
    const metricLabel = headline.key === 'weight' ? t('app.today.avg7_weight_label') : t(`today.metric_${headline.key}`)
    const deltaVal = formatSigned(headline.delta, lang, digits)
    const deltaText = unitKey ? `${deltaVal} ${t(unitKey)}` : deltaVal
    headlineText = t('app.today.headline_change', { metric: metricLabel, delta: deltaText })
  } else if (emptyFirstRun) {
    headlineText = t('app.today.empty_title')
  }

  return (
    <>
      <TopBar title={t('nav.today')} />
      <div className="today-top">
        <div className="kicker">
          {fullDate(today, lang)} <span className="sep" /> <Clock dayEnd={dayEnd} />
        </div>
        <div className="sync">
          {view.sync.length === 0 ? (
            <span>{t('today.sync_none')}</span>
          ) : (
            view.sync.map((s) => {
              const when = relativeDay(parseIsoDate(s.date), today, lang, labels)
              const label =
                s.source === 'Garmin'
                  ? t('app.today.sync_garmin_data', { when })
                  : s.source === 'Hevy'
                    ? t('app.today.sync_hevy_workout', { when })
                    : t('app.today.sync_source_data', { source: s.source, when })
              return <span key={s.source}>{label}</span>
            })
          )}
        </div>
      </div>

      <h1 className={cx('narr', intro && headlineText.length <= 100 && 'intro', headlineText.length > 100 && 'is-long')}>
        {intro && headlineText.length <= 100 ? <Words text={headlineText} from={0} step={12} /> : headlineText}
      </h1>
      {headlineSub !== '' && (
        <div className="narr-digest">
          {digestExpanded && <p className="narr-digest-body">{headlineSub}</p>}
          <TextButton onClick={() => setDigestExpanded((v) => !v)}>
            {digestExpanded ? t('app.today.digest_less') : t('app.today.digest_more')}
          </TextButton>
        </div>
      )}

      {emptyFirstRun ? (
        <div className="today-empty">
          <div className="panel today-empty-card">
            <p className="sub">{t('app.today.empty_sub')}</p>
            <div className="today-empty-acts">
              <button type="button" className="btn" onClick={() => openLogSheet('weight')}>
                {t('app.today.empty_log_weight')}
              </button>
              <button type="button" className="ghost" onClick={() => go('settings')}>
                {t('app.today.empty_connect')}
              </button>
            </div>
          </div>
          {view.attention.length > 0 && (
            <Section title={t('app.today.attention_title')} meta={String(view.attention.length)}>
              <div className="alerts">
                {attention.blocks.map(renderAttentionItem)}
                {attention.warns.map(renderAttentionItem)}
                {infoExpanded && attention.info.map(renderAttentionItem)}
                {attention.info.length > 0 && (
                  <button type="button" className="ghost more-btn" onClick={() => setInfoExpanded((v) => !v)}>
                    {infoExpanded
                      ? t('app.today.attention_info_hide')
                      : plural(
                          attention.info.length,
                          t('app.today.attention_info_more.one', { count: attention.info.length }),
                          t('app.today.attention_info_more.few', { count: attention.info.length }),
                          t('app.today.attention_info_more.many', { count: attention.info.length }),
                        )}
                  </button>
                )}
              </div>
            </Section>
          )}
        </div>
      ) : (
        <>
          <div className="figs today-figs" style={{ '--figs': Math.max(shown - 1, 1) } as CSSProperties}>
            {phase !== null && sleep !== undefined && (
              <ScreenLink screen="recovery" className="f f-weight">
                <div className="fig-weight">
                  <div className="fw-v">
                    <Reading value={sleep.value} format={(n) => formatInt(n, lang)} />
                  </div>
                </div>
                <div className="f-l">
                  {t('today.metric_sleep_score')}
                  {sleep.sleep_seconds !== null && <span className="f-age">{durationText(sleep.sleep_seconds / 60, t)}</span>}
                </div>
                {chevron}
              </ScreenLink>
            )}
            {phase === null && weight !== undefined && (
              <ScreenLink screen="weight" sharedFigure className="f f-weight">
                <div className="fig-weight">
                  <div className="fw-v" data-fig="weight">
                    <Reading value={weight.value} format={(n) => formatNumber(n, lang)} />
                    <span className="u">{t('app.unit.kg')}</span>
                  </div>
                </div>
                <div className="f-l">
                  {t('app.today.latest_weight_label')}
                  {weightAgeDays > 0 && (
                    <span className={cx('f-age', weightAgeDays >= 3 && 'stale')}>
                      {weightAgeDays === 1 ? t('app.yesterday_word').toLowerCase() : t('app.rail.days_ago', { n: weightAgeDays })}
                    </span>
                  )}
                  {trend !== null && (
                    <>
                      {' '}
                      <Delta
                        tone={weightTrendTone(phase, trend)}
                        icon={flat ? undefined : trend < 0 ? 'down' : 'up'}
                        className="today-delta"
                      >
                        <span title={t('app.today.trend_pace_label')}>
                          {t('app.today.trend_pace_label')}: {t('today.trend_week', { value: formatNumber(Math.abs(trend), lang) })}
                        </span>
                      </Delta>
                    </>
                  )}
                </div>
                {chevron}
              </ScreenLink>
            )}
            {phase === null && sleep !== undefined && (
              <ScreenLink screen="recovery" className="f">
                <FigureBody
                  value={<Reading value={sleep.value} format={(n) => formatInt(n, lang)} />}
                  label={t('today.metric_sleep_score')}
                  sub={sleep.sleep_seconds === null ? undefined : durationText(sleep.sleep_seconds / 60, t)}
                />
                {chevron}
              </ScreenLink>
            )}
            {hrv !== undefined && (
              <ScreenLink screen="recovery" className="f">
                <FigureBody
                  value={<Reading value={hrv.value} format={(n) => formatNumber(n, lang, hrvDigits)} />}
                  unit={t('app.unit.ms')}
                  label={t('today.metric_hrv_avg')}
                  sub={
                    hrvStatus === null || hrv.corridor === null
                      ? undefined
                      : hrvStatus === 'in'
                        ? t('app.today.in_norm')
                        : t(hrvStatus === 'below' ? 'app.today.below_norm' : 'app.today.above_norm', {
                            lo: formatNumber(hrv.corridor.lo, lang, hrvDigits),
                            hi: formatNumber(hrv.corridor.hi, lang, hrvDigits),
                          })
                  }
                  tone={hrvStatus === 'below' ? 'bad' : undefined}
                />
                {chevron}
              </ScreenLink>
            )}
            {battery !== undefined && (
              <ScreenLink screen="recovery" className="f">
                <FigureBody
                  value={<Reading value={battery.value} format={(n) => formatInt(n, lang)} />}
                  label={t('today.metric_body_battery_high')}
                  sub={battery.gained === null ? undefined : t('app.today.bb_gained', { value: formatSigned(battery.gained, lang, 0) })}
                />
                {chevron}
              </ScreenLink>
            )}
            {steps !== undefined && (
              <ScreenLink screen="recovery" className="f">
                <FigureBody
                  value={<Reading value={steps.value} format={(n) => formatInt(n, lang)} />}
                  label={t('today.metric_steps')}
                  sub={steps.baseline === null ? undefined : t('app.today.steps_usual', { value: formatInt(steps.baseline, lang) })}
                />
                {chevron}
              </ScreenLink>
            )}
            {phase !== null && weight !== undefined && (
              <ScreenLink screen="weight" className="f">
                <FigureBody
                  value={<Reading value={weight.value} format={(n) => formatNumber(n, lang)} />}
                  unit={t('app.unit.kg')}
                  label={t('app.today.latest_weight_label')}
                  sub={weightAgeDays === 0 ? undefined : weightAgeDays === 1 ? t('app.yesterday_word').toLowerCase() : t('app.rail.days_ago', { n: weightAgeDays })}
                />
                {chevron}
              </ScreenLink>
            )}
            {calories !== undefined && (
              <ScreenLink screen="nutrition" className="f">
                <FigureBody
                  value={<Reading value={calories.value} format={(n) => formatNumber(n, lang, caloriesDigits)} />}
                  unit={t('app.unit.kcal')}
                  label={t('today.metric_calories')}
                  sub={
                    calories.corridor === null
                      ? undefined
                      : t('today.corridor', {
                          min: formatNumber(calories.corridor.lo, lang, caloriesDigits),
                          max: formatNumber(calories.corridor.hi, lang, caloriesDigits),
                        })
                  }
                />
                {chevron}
              </ScreenLink>
            )}
          </div>

          <div className="grid">
            <div className="c7">
              <Section
                className={cx(hasUrgentAlerts ? 'o2' : 'o1', 'today-week-sec')}
                title={t('app.today.week_title')}
                meta={hasAnyCorridor ? t('app.today.week_meta') : t('app.today.week_meta_plain')}
              >
                {view.changes.length === 0 ? (
                  <p className="sub empty-line">{t('today.changes_empty')}</p>
                ) : (
                  <>
                    <p className="week-dots-legend">{t('app.today.week_dots_legend')}</p>
                    <div className="rows">
                      {view.changes.map((c) => {
                        const digits = precisionForRange(c.after, c.lo, c.hi, CHANGE_DIGITS[c.key] ?? 1)
                        const unit = CHANGE_UNIT[c.key]
                        const corridor = c.lo === null || c.hi === null ? null : { lo: c.lo, hi: c.hi }
                        const axis = rangeAxis([c.before, c.after], corridor)
                        const tone = c.tone === '' ? undefined : c.tone
                        const rowTitle = c.key === 'weight' ? t('app.today.avg7_weight_label') : t(`today.metric_${c.key}`)
                        return (
                          <ScreenLink key={c.key} screen={MODULE_SCREEN[c.domain_key]?.screen ?? 'today'} className="row dumb">
                            <div>
                              <div className="t">{rowTitle}</div>
                              <div className="m num">
                                {formatNumber(c.before, lang, digits)} → {formatNumber(c.after, lang, digits)}
                                {unit !== undefined && ` ${t(unit)}`}
                              </div>
                            </div>
                            <RangeBar value={c.after} prev={c.before} lo={c.lo} hi={c.hi} min={axis.min} max={axis.max} tone={tone} />
                            <div className={cx('v', tone)}>{formatSigned(c.after - c.before, lang, digits)}</div>
                          </ScreenLink>
                        )
                      })}
                    </div>
                  </>
                )}
              </Section>
              <Section
                className="o3"
                title={t('app.today.day_title')}
                meta={plural(entries, t('app.today.entries.one', { n: entries }), t('app.today.entries.few', { n: entries }), t('app.today.entries.many', { n: entries }))}
              >
                {entries === 0 ? (
                  <p className="sub empty-line">{t('today.feed_empty')}</p>
                ) : (
                  <div className="feed">
                    {view.feed.map((row) => {
                      const line = feedLine(row, t, lang)
                      const hasTime = Boolean(row.time && row.time.trim())
                      return (
                        <div
                          key={row.kind === 'weight' ? 'weight' : `${row.kind}:${row.time}:${row.text}`}
                          className={cx('feed-row', !hasTime && 'no-time', row.kind === 'weight' && !hadWeighIn && 'enter')}
                        >
                          {hasTime && <span className="time">{row.time}</span>}
                          <span className="rail-dot">
                            <Dot tone={row.dot === 'amber' ? 'accent' : row.dot} />
                          </span>
                          <div>
                            <div className="tx">{line.text}</div>
                            {line.detail !== '' && <div className="dt">{line.detail}</div>}
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )}
              </Section>
            </div>

            <div className="c5">
              <div className="panel today-log sec o0">
                <div className="panel-h">
                  <h3>{t('app.today.weight_today')}</h3>
                </div>
                <WeightForm />
                <div className="qchips">
                  {modules.nutrition === true && <Chip icon="bowl" tab="meal" label={t('app.log.tab.meal')} />}
                  {modules.glp1 === true && <Chip icon="syringe" tab="dose" label={t('app.log.tab.dose')} />}
                  <Chip icon="ruler" tab="measure" label={t('app.log.tab.measure')} />
                  {modules.timeline === true && <EventChip label={t('app.today.event_chip')} />}
                </div>
              </div>

              <PlanSteps className={hasUrgentAlerts ? 'o2' : 'o1'} steps={view.steps} today={view.date} />

              <Section className={hasUrgentAlerts ? 'o1' : 'o2'} title={t('app.today.attention_title')} meta={String(view.attention.length)}>
                {view.attention.length === 0 ? (
                  <p className="sub empty-line">{t('today.attention_empty')}</p>
                ) : (
                  <div className="alerts">
                    {attention.blocks.map(renderAttentionItem)}
                    {attention.warns.map(renderAttentionItem)}
                    {infoExpanded && attention.info.map(renderAttentionItem)}
                    {attention.info.length > 0 && (
                      <button type="button" className="ghost more-btn" onClick={() => setInfoExpanded((v) => !v)}>
                        {infoExpanded
                          ? t('app.today.attention_info_hide')
                          : plural(
                              attention.info.length,
                              t('app.today.attention_info_more.one', { count: attention.info.length }),
                              t('app.today.attention_info_more.few', { count: attention.info.length }),
                              t('app.today.attention_info_more.many', { count: attention.info.length }),
                            )}
                      </button>
                    )}
                  </div>
                )}
              </Section>

              {phase !== null ? (
                <Section className="o4" title={t('app.today.hold_title')} meta={t('app.today.hold_meta', { min: formatCompact(phase.min_kg, lang), max: formatCompact(phase.max_kg, lang) })}>
                  <HoldCard phase={phase} />
                </Section>
              ) : (
              <Section
                className="o4"
                title={t('app.today.goal_title')}
                meta={
                  view.goal === null
                    ? undefined
                    : view.goal.deadline === null
                      ? t('app.unit.kg_value', { value: formatCompact(view.goal.target_kg, lang) })
                      : t('app.today.goal_meta', { kg: formatCompact(view.goal.target_kg, lang), date: longDate(parseIsoDate(view.goal.deadline), lang) })
                }
              >
                {view.goal === null ? <p className="sub empty-line">{t('today.goal_empty')}</p> : <GoalCard goal={view.goal} />}
              </Section>
              )}
            </div>
          </div>
        </>
      )}
    </>
  )
}

/** The corridor the weight is held in, with the weekly average on it: one reading proves nothing. */
function HoldCard({ phase }: { phase: TodayPhase }) {
  const { t, lang } = useT()
  if (phase.average_kg === null) return <p className="sub empty-line">{t('today.said_nothing')}</p>
  const axis = rangeAxis([phase.average_kg], { lo: phase.min_kg, hi: phase.max_kg })
  return (
    <>
      <div className="goal-top">
        <span className="gv">
          {formatNumber(phase.average_kg, lang)}
          <span className="u">{t('app.unit.kg')}</span>
        </span>
        <span className="sub">{t(`app.today.hold_${phase.status ?? 'in'}`)}</span>
      </div>
      <RangeBar value={phase.average_kg} lo={phase.min_kg} hi={phase.max_kg} min={axis.min} max={axis.max} tone={phase.status === 'in' ? '' : 'bad'} />
    </>
  )
}

/** The goal as distance covered from where he started, and where the present trend lands. */
function GoalCard({ goal }: { goal: NonNullable<TodayView['goal']> }) {
  const { t, lang, plural } = useT()
  const { done, total, pct } = goalProgress(goal)
  const forecast = goal.forecast
  let forecastLine: string | null = null
  if (forecast !== null) {
    const { key, days } = forecastPhrase(forecast)
    forecastLine = t(key, {
      date: longDate(parseIsoDate(forecast.date), lang),
      n: days,
      days: plural(days, t('app.today.days.one'), t('app.today.days.few'), t('app.today.days.many')),
    })
  }
  return (
    <>
      <div className="goal-top">
        <span className="gv">
          {formatNumber(done, lang)}
          <span className="u">{t('app.today.goal_of', { total: formatCompact(total, lang) })}</span>
        </span>
        <span className="sub num">{formatPercent(pct, lang)}</span>
      </div>
      <Meter value={pct} ticks={[25, 50, 75]} />
      <div className="goal-scale">
        <span>{formatCompact(goal.start_kg, lang)}</span>
        <span>{t('app.now_value', { value: formatNumber(goal.current_kg, lang) })}</span>
        <span>{formatCompact(goal.target_kg, lang)}</span>
      </div>
      {forecastLine !== null && <p className="sub goal-forecast">{forecastLine}</p>}
    </>
  )
}

/** A quick way to the timeline's add form. */
function EventChip({ label }: { label: string }) {
  const go = useGo()
  return (
    <button
      type="button"
      className="qchip"
      onClick={() => {
        requestNewEvent()
        go('timeline')
      }}
    >
      <Icon name="timeline" />
      {label}
    </button>
  )
}

/** A quick way into the log sheet, on the tab of the entry it names. */
function Chip({ icon, tab, label }: { icon: 'bowl' | 'syringe' | 'ruler'; tab: 'meal' | 'dose' | 'measure'; label: string }) {
  return (
    <button type="button" className="qchip" onClick={() => openLogSheet(tab)}>
      <Icon name={icon} />
      {label}
    </button>
  )
}
