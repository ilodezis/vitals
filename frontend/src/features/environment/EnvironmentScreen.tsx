import { useRef } from 'react'
import { useTodayIso } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { Icon } from '@/components/icons/Icon'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { ScreenLink } from '@/components/shell/navigation'
import { useT } from '@/i18n/useT'
import { longDate, parseIsoDate } from '@/lib/dates'
import { useNowMs } from '@/lib/useNowMs'
import { useOnScreen } from '@/lib/useOnScreen'
import { LIVE_REFETCH_MS } from './environmentApi'
import { environmentDisplayMode } from './model'
import { NightSection } from './NightSection'
import { NowSection } from './NowSection'
import { TodaySection } from './TodaySection'
import { useEnvironmentLive } from './useEnvironmentView'
import './environment.css'

/** A reading older than this many polls on this device has stopped being kept current. */
const AWAY_AFTER_MS = LIVE_REFETCH_MS * 5

export default function EnvironmentScreen() {
  const { t, lang } = useT()
  const body = useRef<HTMLDivElement>(null)
  const inView = useOnScreen(body)
  const todayIso = useTodayIso()
  const live = useEnvironmentLive(inView)
  const nowMs = useNowMs(1000, inView)

  const { data, dataUpdatedAt } = live
  const mode = environmentDisplayMode(data)
  // Past its time and not being renewed (or being renewed and failing): say so, do not pass it off as live.
  const vitalsAway = nowMs - dataUpdatedAt > AWAY_AFTER_MS && (!live.isFetching || live.isRefetchError)

  return (
    <>
      <TopBar title={t('nav.environment')} />
      <Mast screen="environment" />
      <Headline title={t('nav.environment')} />
      <p className="sub lede">{t('app.env.lede')}</p>

      <div ref={body} className="env">
        {mode === 'empty' ? (
          <section className="sec env-empty">
            <Icon name="air" />
            <h2>{t(data.configured ? 'app.env.waiting.title' : 'app.env.empty.title')}</h2>
            <p>{t(data.configured ? 'app.env.waiting.body' : 'app.env.empty.body')}</p>
            <ScreenLink screen="settings" className="ghost">
              <Icon name="sliders" />
              <span>{t('app.env.empty.action')}</span>
            </ScreenLink>
          </section>
        ) : (
          <>
            {mode === 'live' ? (
              <NowSection live={data} answeredAt={dataUpdatedAt} nowMs={nowMs} vitalsAway={vitalsAway} />
            ) : (
              data.station.last_seen_at !== null && (
                <section className="sec">
                  <Alert
                    tone="info"
                    actions={
                      <ScreenLink screen="settings" className="ghost">
                        <Icon name="sliders" />
                        <span>{t('app.env.empty.action')}</span>
                      </ScreenLink>
                    }
                  >
                    {t('app.env.history_offline', {
                      date: longDate(parseIsoDate(data.station.last_seen_at.slice(0, 10)), lang),
                    })}
                  </Alert>
                </section>
              )
            )}
            <TodaySection thresholds={data.thresholds} inView={inView} />
            <NightSection date={todayIso} thresholds={data.thresholds} />
          </>
        )}
      </div>
    </>
  )
}
