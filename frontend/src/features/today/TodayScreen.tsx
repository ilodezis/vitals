import { Fragment, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { normalizeDayEnd, useSession } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { alertIdOf, alertsQuery, useHideAlerts } from '@/components/controls/alerts'
import { Dot, TextButton } from '@/components/controls/Marks'
import { Meter, RangeBar } from '@/components/controls/Meters'
import { Odometer } from '@/components/controls/Odometer'
import { Section } from '@/components/controls/Section'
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
import { formatCompact, formatNumber, formatPercent } from '@/lib/format'
import { prefersReducedMotion, useReducedMotion } from '@/lib/motion'
import { useClock } from '@/lib/useClock'
import { forecastPhrase, goalProgress, groupAttention, isEmptyToday, LABS_OUT_ALERT_KEY, partitionAttention, todayHeadline, type AttentionGroup } from './derive'
import { feedLine } from './feedLine'
import { TodayMetrics } from './TodayMetrics'
import { TodayTodo } from './TodayTodo'
import type { AttentionItem, TodayPhase, TodayView } from './types'
import { useTodayView } from './useTodayView'
import './today.css'

/** The words of a sentence, one by one, for the entrance. */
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

export default function TodayScreen() {
  const { t, lang, plural } = useT()
  const view = useTodayView()
  const go = useGo()
  const { enabled_modules: modules, day_end: dayEnd } = useSession()
  const { firstVisit } = useScreen()
  const [intro] = useState(() => firstVisit && !prefersReducedMotion())
  const [hadWeighIn] = useState(() => view.feed.some((row) => row.kind === 'weight'))
  const [digestExpanded, setDigestExpanded] = useState(false)
  const [infoExpanded, setInfoExpanded] = useState(false)
  const [openGroups, setOpenGroups] = useState<Record<string, boolean>>({})
  const alerts = useQuery(alertsQuery('today')).data ?? []
  const { hide: hideAlert } = useHideAlerts('today')

  const today = parseIsoDate(view.date)
  const syncLabels = { today: t('app.today_word_lower'), yesterday: t('app.yesterday_word').toLowerCase() }
  const headline = todayHeadline(view)
  const emptyFirstRun = isEmptyToday(view)
  const attention = partitionAttention(view.attention)
  const weight = view.figures.find((f) => f.key === 'weight')
  const latestWeighIn = useLatestWeight().date
  const weightAgeDays = latestWeighIn === null ? 0 : daysBetween(parseIsoDate(latestWeighIn), today)
  const phase = view.phase
  const entries = view.feed.length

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

  const renderAttentionGroup = (group: AttentionGroup) => {
    if (group.items.length === 1) return renderAttentionItem(group.items[0]!, 0)
    const expanded = openGroups[group.key] === true
    const screen = group.domain === null ? undefined : MODULE_SCREEN[group.domain]?.screen
    const n = group.items.length
    const summary =
      group.alertKey === LABS_OUT_ALERT_KEY
        ? plural(
            n,
            t('app.today.group_labs_out.one', { n }),
            t('app.today.group_labs_out.few', { n }),
            t('app.today.group_labs_out.many', { n }),
          )
        : plural(
            n,
            t('app.today.group_items.one', { n }),
            t('app.today.group_items.few', { n }),
            t('app.today.group_items.many', { n }),
          )
    return (
      <div key={group.key} className="alert-group">
        <div className="alert-group-row">
          <Alert tone={group.severity}>
            {screen === undefined ? (
              <span>{summary}</span>
            ) : (
              <ScreenLink screen={screen} className="alert-link">
                {summary}
              </ScreenLink>
            )}
          </Alert>
          <TextButton
            className="alert-group-toggle"
            onClick={() => setOpenGroups((prev) => ({ ...prev, [group.key]: !expanded }))}
          >
            {expanded ? t('app.today.digest_less') : t('app.today.attention_more', { count: n })}
          </TextButton>
        </div>
        {expanded && <div className="alert-group-items">{group.items.map(renderAttentionItem)}</div>}
      </div>
    )
  }

  let headlineText = emptyFirstRun ? t('app.today.empty_title') : ''
  let headlineSub = ''
  if (headline.kind === 'digest') {
    headlineText = headline.lead
    headlineSub = headline.note
  } else if (headline.kind === 'computed') {
    headlineText = headline.text
  }

  const blockGroups = groupAttention(attention.blocks)
  const warnGroups = groupAttention(attention.warns)
  const infoGroups = groupAttention(attention.info)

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
              const when = relativeDay(parseIsoDate(s.date), today, lang, syncLabels)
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

      {headlineText !== '' && (
        <h1 className={cx('narr', intro && headlineText.length <= 100 && 'intro', headlineText.length > 100 && 'is-long')}>
          {intro && headlineText.length <= 100 ? <Words text={headlineText} from={0} step={12} /> : headlineText}
        </h1>
      )}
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
                {blockGroups.map(renderAttentionGroup)}
                {warnGroups.map(renderAttentionGroup)}
                {infoExpanded && infoGroups.map(renderAttentionGroup)}
                {attention.info.length > 0 && (
                  <button type="button" className="ghost today-more-btn" onClick={() => setInfoExpanded((v) => !v)}>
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
        <div className="today-grid">
          <div className="today-col today-col-main">
            <TodayMetrics className="today-sec-metrics" figures={view.figures} />
            <Section
              className="today-sec-feed"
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

          <div className="today-col today-col-todo">
            <TodayTodo className="today-sec-todo" todo={view.todo} steps={view.steps} today={view.date} />
          </div>

          <div className="today-col today-col-weight">
            <div className="panel today-log today-sec-weight">
              <div className="panel-h">
                <h3>{t('app.today.weight_today')}</h3>
                {weight?.value != null && (
                  <ScreenLink screen="weight" sharedFigure className="today-wt-link">
                    <span className="num today-wt-val" data-fig="weight">
                      <Odometer value={formatNumber(weight.value, lang)} />
                    </span>
                    <span className="u">{t('app.unit.kg')}</span>
                  </ScreenLink>
                )}
              </div>
              {weightAgeDays > 0 && (
                <p className={cx('sub today-wt-age', weightAgeDays >= 3 && 'stale')}>
                  {weightAgeDays === 1 ? t('app.yesterday_word').toLowerCase() : t('app.rail.days_ago', { n: weightAgeDays })}
                </p>
              )}
              <WeightForm />
              <div className="qchips">
                {modules.nutrition === true && <Chip icon="bowl" tab="meal" label={t('app.log.tab.meal')} />}
                {modules.glp1 === true && <Chip icon="syringe" tab="dose" label={t('app.log.tab.dose')} />}
                <Chip icon="ruler" tab="measure" label={t('app.log.tab.measure')} />
                {modules.timeline === true && <EventChip label={t('app.today.event_chip')} />}
              </div>
            </div>

            {phase !== null ? (
              <Section
                className="today-sec-goal"
                title={t('app.today.hold_title')}
                meta={t('app.today.hold_meta', { min: formatCompact(phase.min_kg, lang), max: formatCompact(phase.max_kg, lang) })}
              >
                <HoldCard phase={phase} />
              </Section>
            ) : (
              <Section
                className="today-sec-goal"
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

            <Section className="today-sec-attn" title={t('app.today.attention_title')} meta={String(view.attention.length)}>
              {view.attention.length === 0 ? (
                <p className="sub empty-line">{t('today.attention_empty')}</p>
              ) : (
                <div className="alerts">
                  {blockGroups.map(renderAttentionGroup)}
                  {warnGroups.map(renderAttentionGroup)}
                  {infoExpanded && infoGroups.map(renderAttentionGroup)}
                  {attention.info.length > 0 && (
                    <button type="button" className="ghost today-more-btn" onClick={() => setInfoExpanded((v) => !v)}>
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
          </div>
        </div>
      )}
    </>
  )
}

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

function Chip({ icon, tab, label }: { icon: 'bowl' | 'syringe' | 'ruler'; tab: 'meal' | 'dose' | 'measure'; label: string }) {
  return (
    <button type="button" className="qchip" onClick={() => openLogSheet(tab)}>
      <Icon name={icon} />
      {label}
    </button>
  )
}
