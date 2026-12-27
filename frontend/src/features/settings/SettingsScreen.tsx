import { useEffect, useState } from 'react'
import { SectionTabs } from '@/components/controls/SectionTabs'
import { Icon, type IconName } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { Headline, TopBar } from '@/components/shell/PageHead'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { AppSection } from './AppSection'
import { ConnectionsSection } from './ConnectionsSection'
import { DataSection } from './DataSection'
import { NotificationsSection } from './NotificationsSection'
import { ProfileSection } from './ProfileSection'
import { SecuritySection } from './SecuritySection'
import { onSettingsTabRequest, takeSettingsTabRequest } from './settingsTabIntent'
import { useSettingsView } from './useSettingsView'
import './settings.css'

/** One tab per question the owner comes with: who I am, what the app shows, where the data
 *  comes from, when the bot may speak, how to get the data out, who may sign in. */
export const SETTINGS_TABS: readonly {
  id: 'profile' | 'app' | 'conn' | 'notify' | 'data' | 'security'
  key: string
  subKey: string
  icon: IconName
}[] = [
  { id: 'profile', key: 'settings.tab.profile', subKey: 'settings.sub.profile', icon: 'scale' },
  { id: 'app', key: 'settings.tab.app', subKey: 'settings.sub.app', icon: 'sliders' },
  { id: 'conn', key: 'settings.tab.conn', subKey: 'settings.sub.conn', icon: 'link' },
  { id: 'notify', key: 'settings.tab.notify', subKey: 'settings.sub.notify', icon: 'signals' },
  { id: 'data', key: 'settings.tab.data', subKey: 'settings.sub.data', icon: 'download' },
  { id: 'security', key: 'settings.tab.security', subKey: 'settings.sub.security', icon: 'lock' },
]

export type SettingsTabId = (typeof SETTINGS_TABS)[number]['id']

export default function SettingsScreen() {
  const { t } = useT()
  const { desktop } = useLayout()
  const settings = useSettingsView()
  const [requestedInitial] = useState(() => takeSettingsTabRequest())
  const [activeTab, setActiveTab] = useState<SettingsTabId>(requestedInitial ?? 'profile')
  const [mobileOpen, setMobileOpen] = useState(requestedInitial !== null)

  useEffect(() => {
    return onSettingsTabRequest((tab) => {
      takeSettingsTabRequest()
      setActiveTab(tab)
      setMobileOpen(true)
    })
  }, [])

  const activeMeta = SETTINGS_TABS.find((tab) => tab.id === activeTab) ?? SETTINGS_TABS[0]!
  const body = (
    <div className="settings-content">
      {activeTab === 'profile' && <ProfileSection settings={settings} />}
      {activeTab === 'app' && <AppSection settings={settings} />}
      {activeTab === 'conn' && <ConnectionsSection settings={settings} />}
      {activeTab === 'notify' && <NotificationsSection settings={settings} />}
      {activeTab === 'data' && <DataSection />}
      {activeTab === 'security' && <SecuritySection settings={settings} />}
    </div>
  )

  if (!desktop && !mobileOpen) {
    return (
      <>
        <TopBar title={t('nav.settings')} />
        <Headline title={t('nav.settings')} />
        <div className="rows settings-index">
          {SETTINGS_TABS.map((tab) => (
            <button
              key={tab.id}
              type="button"
              className={cx('row', 'settings-index-row', tab.id === activeTab && 'last')}
              onClick={() => {
                setActiveTab(tab.id)
                setMobileOpen(true)
              }}
            >
              <span className="set-idx-ico">
                <Icon name={tab.icon} />
              </span>
              <span className="set-idx-txt">
                <span className="t">{t(tab.key)}</span>
                <span className="m">{t(tab.subKey)}</span>
              </span>
              <Icon name="chevR" className="set-idx-chev" />
            </button>
          ))}
        </div>
      </>
    )
  }

  if (!desktop && mobileOpen) {
    return (
      <>
        <TopBar
          title={t(activeMeta.key)}
          onBack={() => setMobileOpen(false)}
          backLabel={t('nav.settings')}
        />
        <Headline title={t(activeMeta.key)} />
        {body}
      </>
    )
  }

  return (
    <>
      <TopBar title={t('nav.settings')} />

      <header className="mast">
        <div className="kicker">
          <span className="crumb">{t('app.system')}</span>
        </div>
        <SectionTabs
          items={SETTINGS_TABS.map((tab) => ({ id: tab.id, label: t(tab.key) }))}
          active={activeTab}
          onSelect={(id) => setActiveTab(id as SettingsTabId)}
        />
      </header>

      <Headline title={t('nav.settings')} />

      {body}
    </>
  )
}
