import { useCallback, useLayoutEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { logOut } from '@/app/logout'
import { useSession } from '@/app/session'
import { Icon } from '@/components/icons/Icon'
import { moreQuery } from '@/features/more/useMoreView'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { formatNumber, type Lang } from '@/lib/format'
import { toggleLogSheet } from '@/components/sheet/logSheetStore'
import { BUILT_SCREENS, navScreen, rubricsOf, SCREEN_TITLE_KEY, type ScreenId, type SessionView } from './nav'
import { ScreenLink } from './navigation'

type RailStat = SessionView['rail'][number]

export interface RailBadge {
  text: string
  tone?: 'good' | 'bad'
}

function compactHm(seconds: number): string {
  const minutes = Math.round(seconds / 60)
  return `${Math.floor(minutes / 60)}:${String(minutes % 60).padStart(2, '0')}`
}

/** Inline right-aligned figures keyed by module key, merging session rail stats and more stats. */
export function buildRailBadges(
  rail: readonly RailStat[],
  moreStats: Record<string, Record<string, unknown>> | undefined,
  lang: Lang,
  t: (key: string, p?: Record<string, string | number>) => string,
): Record<string, RailBadge> {
  const badges: Record<string, RailBadge> = {}
  for (const stat of rail) {
    switch (stat.key) {
      case 'weight':
        if (stat.weight_kg !== null) {
          badges.weight = {
            text: formatNumber(stat.weight_kg, lang),
            tone: stat.tone === 'good' || stat.tone === 'bad' ? stat.tone : undefined,
          }
        }
        break
      case 'recovery':
        if (stat.readiness !== null) {
          badges.garmin = {
            text: String(stat.readiness),
            tone: stat.tone === 'good' || stat.tone === 'bad' ? stat.tone : undefined,
          }
        } else if (stat.sleep_seconds !== null) {
          badges.garmin = { text: compactHm(stat.sleep_seconds) }
        }
        break
      case 'nutrition':
        if (stat.calories !== null) {
          badges.nutrition = { text: formatNumber(stat.calories, lang, 0) }
        }
        break
      case 'workouts':
        if (stat.days_since !== null) {
          badges.hevy = { text: t('app.rail.days_ago', { n: stat.days_since }) }
        }
        break
    }
  }
  const labsOut = Number(moreStats?.labs?.out_of_range ?? 0)
  if (labsOut > 0) badges.labs = { text: String(labsOut), tone: 'bad' }
  const firing = Number(moreStats?.interactions?.firing ?? 0)
  if (firing > 0) badges.interactions = { text: String(firing), tone: 'bad' }
  return badges
}

/** The desktop rail: the log button, today, the rubrics with their sections and inline figures,
 *  and the account rows. The amber plate slides to the active section. */
export function Rail({ active, onToggleLog }: { active: ScreenId; onToggleLog?: () => void }) {
  const { t, lang } = useT()
  const session = useSession()
  const more = useQuery({ ...moreQuery, retry: false }).data
  const rubrics = rubricsOf(session.nav.items)
  const nav = useRef<HTMLElement>(null)
  const current = navScreen(active)
  const [navFade, setNavFade] = useState({ top: false, bottom: false })

  const syncNavFade = useCallback((el: HTMLElement) => {
    const maxScroll = Math.max(0, el.scrollHeight - el.clientHeight)
    const top = maxScroll > 2 && el.scrollTop > 2
    const bottom = maxScroll > 2 && el.scrollTop < maxScroll - 2
    setNavFade((prev) => (prev.top === top && prev.bottom === bottom ? prev : { top, bottom }))
  }, [])

  useLayoutEffect(() => {
    const el = nav.current
    if (el === null) return
    const place = () => {
      const on = el.querySelector<HTMLElement>('.rail-a.on')
      const ink = el.querySelector<HTMLElement>('.rail-ink')
      if (ink !== null) {
        if (on === null) {
          ink.style.opacity = '0'
        } else {
          ink.style.opacity = '1'
          ink.style.height = `${on.offsetHeight}px`
          ink.style.transform = `translateY(${on.offsetTop}px)`
        }
      }
      syncNavFade(el)
    }
    place()
    const observer = new ResizeObserver(place)
    observer.observe(el)
    return () => observer.disconnect()
  }, [current, rubrics.length, syncNavFade])

  const badges = buildRailBadges(
    session.rail,
    more?.stats as Record<string, Record<string, unknown>> | undefined,
    lang,
    t,
  )

  return (
    <aside className="rail">
      <div className="brand rail-brand">
        Vitals
        <button type="button" className="rail-out" aria-label={t('nav.logout')} title={t('nav.logout')} onClick={() => void logOut()}>
          <Icon name="lock" />
        </button>
      </div>
      <button type="button" className="rail-log" onClick={() => (onToggleLog ? onToggleLog() : toggleLogSheet('weight'))}>
        <Icon name="plus" />
        {t('app.log')}
        <kbd>N</kbd>
      </button>
      <nav
        ref={nav}
        className={cx('rail-nav', navFade.top && 'fade-t', navFade.bottom && 'fade-b')}
        onScroll={(e) => syncNavFade(e.currentTarget)}
      >
        <span className="rail-ink" />
        <ScreenLink screen="today" mode="tab" className={cx('rail-a', 'pinned', current === 'today' && 'on')}>
          <span className="ic">
            <Icon name="today" />
          </span>
          <span>{t('nav.today')}</span>
        </ScreenLink>
        {rubrics.map((rubric) => (
          <div key={rubric.id}>
            <div className="rail-g">{t(`masthead.rubric.${rubric.id}`)}</div>
            {rubric.sections.map((s) => {
              const badge = badges[s.key]
              return (
                <ScreenLink key={s.key} screen={s.screen} mode="tab" className={cx('rail-a', !BUILT_SCREENS.has(s.screen) && 'soon', current === s.screen && 'on')}>
                  <span className="ic">
                    <Icon name={s.icon} />
                  </span>
                  <span>{t(SCREEN_TITLE_KEY[s.screen])}</span>
                  {badge !== undefined && <span className={cx('n', badge.tone)}>{badge.text}</span>}
                </ScreenLink>
              )
            })}
          </div>
        ))}
      </nav>
      <div className="rail-foot">
        <ScreenLink screen="share" mode="tab" className={cx(current === 'share' && 'on')}>
          <Icon name="clipboard" />
          {t('app.nav.share')}
        </ScreenLink>
        <ScreenLink screen="settings" mode="tab" className={cx(current === 'settings' && 'on')}>
          <Icon name="sliders" />
          {t('nav.settings')}
        </ScreenLink>
      </div>
    </aside>
  )
}
