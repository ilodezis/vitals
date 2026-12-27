import { useEffect, useMemo, useRef, useState } from 'react'
import { useSuspenseQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { Section } from '@/components/controls/Section'
import { SectionTabs } from '@/components/controls/SectionTabs'
import { Icon } from '@/components/icons/Icon'
import { type ScreenId } from '@/components/shell/nav'
import { hrefOf, useGo } from '@/components/shell/navigation'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { preloadScreen } from '@/components/shell/screens'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { longDate, parseIsoDate, shortDate } from '@/lib/dates'
import { formatInt, formatSigned } from '@/lib/format'
import { nightsQuery } from './listQueries'
import {
  awakeMinutesOf,
  isScoreBelowNorm,
  pickSelectedNight,
  scoreBarPercent,
  sortNightsChronological,
  stepSelectedNight,
} from './nights'
import './recovery.css'

const GARMIN_TABS: readonly { id: ScreenId; key: string }[] = [
  { id: 'recovery', key: 'app.garmin.tab.overview' },
  { id: 'nights', key: 'app.garmin.tab.sleep' },
  { id: 'activities', key: 'app.garmin.tab.workouts' },
]

const Y_TICKS = [100, 75, 50, 25, 0] as const

export default function NightsListScreen() {
  const { t, lang } = useT()
  const go = useGo()
  const { data } = useSuspenseQuery(nightsQuery)
  const scrollerRef = useRef<HTMLDivElement>(null)

  const ordered = useMemo(() => sortNightsChronological(data.nights), [data.nights])
  const norm = data.sleep_norm ?? null
  const [selectedDate, setSelectedDate] = useState<string | null>(null)
  const active = useMemo(() => pickSelectedNight(ordered, selectedDate), [ordered, selectedDate])

  // On phone, scroll the horizontal chart container to the newest 14 nights on load.
  useEffect(() => {
    const el = scrollerRef.current
    if (el) el.scrollLeft = el.scrollWidth
  }, [ordered.length])

  // Allow ← / → keyboard navigation between nights.
  useEffect(() => {
    if (ordered.length === 0) return
    const onKey = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null
      if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.tagName === 'SELECT' || target.isContentEditable)) {
        return
      }
      if (e.key === 'ArrowLeft') {
        e.preventDefault()
        setSelectedDate((prev) => stepSelectedNight(ordered, prev ?? active?.date ?? null, -1))
      } else if (e.key === 'ArrowRight') {
        e.preventDefault()
        setSelectedDate((prev) => stepSelectedNight(ordered, prev ?? active?.date ?? null, 1))
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [ordered, active?.date])

  const fmtHM = (seconds: number | null | undefined) => {
    if (seconds == null) return '—'
    const mins = Math.round(seconds / 60)
    const h = Math.floor(mins / 60)
    const m = mins % 60
    return h > 0 ? t('app.duration.hm', { h, m }) : t('app.duration.min', { m })
  }

  const awakeMin = awakeMinutesOf(active?.awake_seconds)
  const activeBelow = isScoreBelowNorm(active?.score, norm)
  const bbText = (change: number | null | undefined) => (change == null ? '—' : formatSigned(change, lang, 0))
  const normLo = norm ? Math.max(0, Math.min(100, norm.lo)) : null
  const normHi = norm ? Math.max(0, Math.min(100, norm.hi)) : null

  return (
    <>
      <TopBar title={t('app.title.nights')} />
      <Mast
        screen="nights"
        sub={
          <SectionTabs
            sub
            items={GARMIN_TABS.map((tab) => ({ id: tab.id, label: t(tab.key), href: hrefOf(tab.id) }))}
            active="nights"
            onSelect={(id) => go(id as ScreenId, { mode: 'replace' })}
            onPreload={(id) => void preloadScreen(id as ScreenId)}
          />
        }
      />
      <Headline title={t('app.title.nights')} />

      {ordered.length === 0 ? (
        <Section>
          <div className="panel">
            <p className="m">{t('app.empty')}</p>
          </div>
        </Section>
      ) : (
        <>
          <Section
            title={t('app.sleep.nights_history', { count: ordered.length })}
            meta={norm ? `${Math.round(norm.lo)}–${Math.round(norm.hi)}` : undefined}
          >
            <div className="panel nights-chart-panel">
              <div className="nights-chart" role="group" aria-label={t('app.sleep.score_chart_label')}>
                <div className="nights-yaxis" aria-hidden="true">
                  {Y_TICKS.map((tick) => (
                    <span key={tick}>{tick}</span>
                  ))}
                </div>
                <div className="nights-scroll" ref={scrollerRef}>
                  <div
                    className="nights-bars"
                    style={{ ['--nights-count' as string]: String(ordered.length) }}
                  >
                    {normLo !== null && normHi !== null && (
                      <div
                        className="nights-norm-band"
                        style={{ bottom: `${normLo}%`, height: `${Math.max(0, normHi - normLo)}%` }}
                        aria-hidden="true"
                      />
                    )}
                    {Y_TICKS.map((tick) => (
                      <span
                        key={tick}
                        className="nights-gridline"
                        style={{ bottom: `${tick}%` }}
                        aria-hidden="true"
                      />
                    ))}
                    {ordered.map((n, i) => {
                      const isSelected = active?.date === n.date
                      const below = isScoreBelowNorm(n.score, norm)
                      const pct = scoreBarPercent(n.score)
                      const label = `${shortDate(parseIsoDate(n.date), lang)}: ${n.score ?? '—'}`
                      const showLabel = i === 0 || i === ordered.length - 1 || i === Math.floor(ordered.length / 2) || isSelected
                      return (
                        <button
                          key={n.date}
                          type="button"
                          className={cx('nights-bar-btn', isSelected && 'sel', below && 'below', n.score == null && 'miss')}
                          aria-pressed={isSelected}
                          aria-label={label}
                          title={label}
                          onClick={() => setSelectedDate(n.date)}
                        >
                          <span className="nights-bar-track">
                            <span className="nights-bar-fill" style={{ height: n.score == null ? '2px' : `${pct}%` }} />
                          </span>
                          <span className={cx('nights-bar-dt', showLabel && 'show')}>
                            {parseIsoDate(n.date).getDate()}
                          </span>
                        </button>
                      )
                    })}
                  </div>
                </div>
              </div>
              <div className="nights-chart-foot">
                <div className="legend nights-legend">
                  <span><i className="sw-norm" />{t('app.sleep.score_col')}</span>
                  {norm !== null && <span><i className="sw-bad" />{t('app.sleep.below_norm')}</span>}
                </div>
                <span className="nights-chart-hint">{t('app.sleep.chart_hint')}</span>
              </div>
            </div>
          </Section>

          {active && (
            <Section
              title={longDate(parseIsoDate(active.date), lang)}
              meta={
                active.start_time && active.end_time
                  ? `${active.start_time}–${active.end_time} · ${fmtHM(active.duration_seconds)}`
                  : fmtHM(active.duration_seconds)
              }
            >
              <div className="panel night-selected">
                <div className="night-sel-metrics">
                  <div className="f">
                    <div className={cx('f-v', activeBelow && 'bad')}>{active.score ?? '—'}</div>
                    <div className="f-l">{t('today.metric_sleep_score')}</div>
                  </div>
                  <div className="f">
                    <div className="f-v">{active.awake_count ?? '—'}</div>
                    <div className="f-l">{t('app.metric.awake')}</div>
                  </div>
                  <div className="f">
                    <div className="f-v">{awakeMin == null ? '—' : formatInt(awakeMin, lang)}</div>
                    <div className="f-l">{t('app.sleep.awake_time_min')}</div>
                  </div>
                  <div className="f">
                    <div className="f-v">{bbText(active.bb_change)}</div>
                    <div className="f-l">{t('today.metric_body_battery_high')}</div>
                  </div>
                </div>

                <div className="compo night-sel-compo">
                  <i style={{ flex: active.deep_seconds ?? 0, background: 'var(--deep)' }} />
                  <i style={{ flex: active.light_seconds ?? 0, background: 'var(--cool)' }} />
                  <i style={{ flex: active.rem_seconds ?? 0, background: 'var(--violet)' }} />
                  <i style={{ flex: active.awake_seconds ?? 0, background: 'var(--bad)' }} />
                </div>

                <div className="hyp-legend sleep-phase-legend">
                  <div>
                    <i style={{ background: 'var(--deep)' }} />
                    {t('app.stage.deep')}
                    <b>{fmtHM(active.deep_seconds)}</b>
                  </div>
                  <div>
                    <i style={{ background: 'var(--cool)' }} />
                    {t('app.stage.light')}
                    <b>{fmtHM(active.light_seconds)}</b>
                  </div>
                  <div>
                    <i style={{ background: 'var(--violet)' }} />
                    {t('app.stage.rem')}
                    <b>{fmtHM(active.rem_seconds)}</b>
                  </div>
                  <div>
                    <i style={{ background: 'var(--bad)' }} />
                    {t('app.stage.awake')}
                    <b>{awakeMin == null ? '—' : t('app.duration.min', { m: awakeMin })}</b>
                  </div>
                </div>

                <div className="night-sel-foot">
                  <Link to="/recovery/sleep/$date" params={{ date: active.date }} className="ghost night-open-link">
                    <span>{t('app.sleep.open_night')}</span>
                    <Icon name="chevR" />
                  </Link>
                </div>
              </div>
            </Section>
          )}
        </>
      )}
    </>
  )
}
