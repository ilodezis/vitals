import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { I18nProvider } from '@/i18n/I18nProvider'
import { sessionQuery } from '@/app/session'
import { LayoutContext } from './layout'
import { ScreenProvider } from './ScreenFrame'
import type { SessionView } from './nav'

vi.mock('./navigation', () => ({
  hrefOf: (screen: string) => `/${screen}`,
  useGo: () => vi.fn(),
  useBack: () => vi.fn(),
  ScreenLink: ({ screen, className, children }: { screen: string; className?: string; children?: ReactNode }) => (
    <a href={`/${screen}`} className={className}>
      {children}
    </a>
  ),
}))

vi.mock('@/features/settings/useSettingsView', () => ({
  useSettingsView: () => ({}),
}))
vi.mock('@/features/settings/ProfileSection', () => ({ ProfileSection: () => <div>profile-pane</div> }))
vi.mock('@/features/settings/AppSection', () => ({ AppSection: () => <div>app-pane</div> }))
vi.mock('@/features/settings/ConnectionsSection', () => ({ ConnectionsSection: () => <div>conn-pane</div> }))
vi.mock('@/features/settings/NotificationsSection', () => ({ NotificationsSection: () => <div>notify-pane</div> }))
vi.mock('@/features/settings/DataSection', () => ({ DataSection: () => <div>data-pane</div> }))
vi.mock('@/features/settings/SecuritySection', () => ({ SecuritySection: () => <div>security-pane</div> }))

import { computeTabScroll } from '@/components/controls/SectionTabs'
import { compactFilterOptions } from '@/components/controls/filterCompact'
import { groupDayEvents } from '@/features/timeline/groupEvents'
import SettingsScreen, { SETTINGS_TABS } from '@/features/settings/SettingsScreen'
import { Headline, Mast } from './PageHead'
import { buildRailBadges, Rail } from './Rail'

const DICT: Record<string, string> = {
  'nav.today': 'Сегодня',
  'nav.weight': 'Вес',
  'nav.garmin': 'Восстановление',
  'nav.hevy': 'Тренировки',
  'nav.nutrition': 'Питание',
  'nav.glp1': 'GLP-1',
  'nav.hrt': 'ГЗТ',
  'nav.labs': 'Анализы',
  'nav.genetics': 'Генетика',
  'nav.supplements': 'Добавки',
  'nav.skincare': 'Уход за кожей',
  'nav.interactions': 'Взаимодействия',
  'nav.signals': 'Сигналы',
  'nav.environment': 'Среда',
  'nav.timeline': 'Хронология',
  'nav.reports': 'Отчёты',
  'nav.charts': 'Графики',
  'nav.settings': 'Настройки',
  'nav.logout': 'Выйти',
  'app.nav.share': 'Для врача',
  'app.log': 'Записать',
  'app.system': 'Система',
  'masthead.rubric.body': 'Тело',
  'masthead.rubric.protocol': 'Протокол',
  'masthead.rubric.markers': 'Анализы',
  'masthead.rubric.analysis': 'Анализ',
  'settings.tab.profile': 'Профиль',
  'settings.tab.app': 'Приложение',
  'settings.tab.conn': 'Подключения',
  'settings.tab.notify': 'Уведомления',
  'settings.tab.data': 'Данные',
  'settings.tab.security': 'Безопасность',
  'settings.sub.profile': 'Рост, пол и цели',
  'settings.sub.app': 'Модули и язык',
  'settings.sub.conn': 'Garmin, Hevy и боты',
  'settings.sub.notify': 'Напоминания и сводки',
  'settings.sub.data': 'Импорт и экспорт',
  'settings.sub.security': 'Пароль, 2FA и ключи',
}

const navItem = (key: string, rubric: string): SessionView['nav']['items'][number] => ({
  key,
  rubric,
  eyebrow: rubric,
  route: `/${key}`,
})

function makeSession(items: SessionView['nav']['items']): SessionView {
  return {
    username: 'timur',
    lang: 'ru',
    today: '2026-12-14',
    owner_today: '2026-12-14',
    day_end: '05:00',
    enabled_modules: {},
    rail: [],
    nav: {
      items,
      bottom_slots: [],
      more_routes: [],
      more_rubrics: [],
    },
  }
}

function renderWithSession(session: SessionView, desktop: boolean, ui: ReactNode): string {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  qc.setQueryData(sessionQuery.queryKey, session)
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <I18nProvider lang="ru" dictionary={DICT}>
        <LayoutContext.Provider value={{ desktop }}>
          <ScreenProvider info={{ id: 'settings', back: null, firstVisit: false }}>
            {ui}
          </ScreenProvider>
        </LayoutContext.Provider>
      </I18nProvider>
    </QueryClientProvider>,
  )
}

describe('Rail structure with full and reduced module lists', () => {
  const fullItems: SessionView['nav']['items'] = [
    navItem('weight', 'body'),
    navItem('garmin', 'body'),
    navItem('hevy', 'body'),
    navItem('nutrition', 'body'),
    navItem('glp1', 'protocol'),
    navItem('hrt', 'protocol'),
    navItem('supplements', 'protocol'),
    navItem('skincare', 'protocol'),
    navItem('labs', 'markers'),
    navItem('genetics', 'markers'),
    navItem('environment', 'markers'),
    navItem('charts', 'analysis'),
    navItem('reports', 'analysis'),
    navItem('timeline', 'analysis'),
    navItem('interactions', 'analysis'),
    navItem('signals', 'analysis'),
  ]

  it('keeps scrollable nav separate from pinned share/settings footer with full and reduced modules', () => {
    const fullHtml = renderWithSession(makeSession(fullItems), true, <Rail active="today" />)
    expect(fullHtml).toContain('class="rail-nav')
    expect(fullHtml).toContain('class="rail-foot"')
    expect(fullHtml).toContain('Для врача')
    expect(fullHtml).toContain('Настройки')
    expect(fullHtml.indexOf('class="rail-nav')).toBeLessThan(fullHtml.indexOf('class="rail-foot"'))

    const reducedHtml = renderWithSession(makeSession([navItem('weight', 'body')]), true, <Rail active="weight" />)
    expect(reducedHtml).toContain('Для врача')
    expect(reducedHtml).toContain('Настройки')
    expect(fullHtml).not.toContain('rail-status')
  })

  it('builds inline rail badges from session rail and more stats', () => {
    const stat = (over: Partial<SessionView['rail'][number]> & { key: SessionView['rail'][number]['key'] }): SessionView['rail'][number] => ({
      weight_kg: null,
      delta_kg: null,
      sleep_seconds: null,
      readiness: null,
      calories: null,
      calories_max: null,
      protein_g: null,
      days_since: null,
      tone: '',
      ...over,
    })
    const badges = buildRailBadges(
      [
        stat({ key: 'weight', weight_kg: 84.5, delta_kg: -0.3, tone: 'good' }),
        stat({ key: 'recovery', sleep_seconds: 26400, readiness: 82, tone: 'good' }),
        stat({ key: 'nutrition', calories: 1840 }),
        stat({ key: 'workouts', days_since: 2 }),
      ],
      { labs: { out_of_range: 3 }, interactions: { firing: 1 } },
      'en',
      (key, p) => (key === 'app.rail.days_ago' ? `${p?.n}d` : key),
    )
    expect(badges).toEqual({
      weight: { text: '84.5', tone: 'good' },
      garmin: { text: '82', tone: 'good' },
      nutrition: { text: '1 840' },
      hevy: { text: '2d' },
      labs: { text: '3', tone: 'bad' },
      interactions: { text: '1', tone: 'bad' },
    })
  })
})

describe('SectionTabs computeTabScroll', () => {
  it('scrolls right when active tab overflows right edge and tracks both edge fades', () => {
    const res = computeTabScroll(0, 300, 600, 260, 100)
    expect(res.nextScrollLeft).toBe(76)
    expect(res.fadeLeft).toBe(true)
    expect(res.fadeRight).toBe(true)
  })

  it('scrolls left when active tab starts before current scrollLeft', () => {
    const res = computeTabScroll(220, 300, 600, 120, 90)
    expect(res.nextScrollLeft).toBe(104)
    expect(res.fadeLeft).toBe(true)
    expect(res.fadeRight).toBe(true)
  })

  it('disables edge fades when tabs fit without overflow', () => {
    const res = computeTabScroll(0, 400, 350, 20, 80)
    expect(res.nextScrollLeft).toBe(0)
    expect(res.fadeLeft).toBe(false)
    expect(res.fadeRight).toBe(false)
  })
})

describe('SettingsScreen mobile list vs desktop tabs', () => {
  it('exports all 6 settings subsections and renders a 6-item list below 768px and horizontal tabs on desktop', () => {
    expect(SETTINGS_TABS.map((t) => t.id)).toEqual(['profile', 'app', 'conn', 'notify', 'data', 'security'])
    const session = makeSession([navItem('weight', 'body')])

    const mobileHtml = renderWithSession(session, false, <SettingsScreen />)
    expect(mobileHtml).toContain('settings-index')
    expect(mobileHtml).toContain('Профиль')
    expect(mobileHtml).toContain('Безопасность')
    expect(mobileHtml).toContain('Данные')
    expect(mobileHtml).not.toContain('class="chips')

    const desktopHtml = renderWithSession(session, true, <SettingsScreen />)
    expect(desktopHtml).toContain('class="chips')
    expect(desktopHtml).toContain('profile-pane')
    expect(desktopHtml).not.toContain('settings-index')
  })
})

describe('compactFilterOptions', () => {
  const options = ['weight', 'garmin', 'labs', 'glp1', 'nutrition', 'hrt', 'genetics', 'skincare']

  it('keeps frequent pinned filters, surfaces overflow selection, and handles reset/empty', () => {
    const base = compactFilterOptions(options, 'weight', 4)
    expect(base.pinned).toEqual(['weight', 'garmin', 'labs', 'glp1'])
    expect(base.overflow).toEqual(['nutrition', 'hrt', 'genetics', 'skincare'])

    const promoted = compactFilterOptions(options, 'genetics', 4)
    expect(promoted.pinned).toEqual(['weight', 'garmin', 'labs', 'genetics'])
    expect(promoted.overflow).toEqual(['glp1', 'nutrition', 'hrt', 'skincare'])

    expect(compactFilterOptions(options, 'all', 4).pinned).toEqual(['weight', 'garmin', 'labs', 'glp1'])
    expect(compactFilterOptions([], 'all', 4)).toEqual({ pinned: [], overflow: [] })
  })
})

describe('groupDayEvents', () => {
  const ev = (id: number, domain: string, kind: string) => ({
    id,
    date: '2026-12-14',
    domain,
    dom: domain,
    kind,
    title: `${domain}:${kind}:${id}`,
    tone: 'plain',
    source: 'manual',
    manual: true,
    ref: String(id),
  })

  it('clusters same-day events with identical domain and kind when count >= 2', () => {
    const items = [
      ev(1, 'supplements', 'dose'),
      ev(2, 'weight', 'weigh_in'),
      ev(3, 'supplements', 'dose'),
      ev(4, 'supplements', 'note'),
    ]
    const grouped = groupDayEvents(items)
    expect(grouped).toHaveLength(3)
    expect(grouped[0]).toMatchObject({ kind: 'cluster', domain: 'supplements', eventKind: 'dose' })
    expect(grouped[0]?.items.map((x) => x.id)).toEqual([1, 3])
    expect(grouped[1]).toMatchObject({ kind: 'single' })
    expect(grouped[1]?.items.map((x) => x.id)).toEqual([2])
    expect(grouped[2]).toMatchObject({ kind: 'single' })
    expect(grouped[2]?.items.map((x) => x.id)).toEqual([4])
  })
})

describe('Desktop single-line Mast and nested back link', () => {
  it('hides rubric crumb and primary section tabs on desktop while keeping sub tabs and actions', () => {
    const session = makeSession([navItem('weight', 'body'), navItem('garmin', 'body')])
    const mobileHtml = renderWithSession(
      session,
      false,
      <Mast screen="recovery" actions={<button type="button">Sync</button>} sub={<div className="sub-tabs">sub</div>} />,
    )
    expect(mobileHtml).toContain('class="crumb"')
    expect(mobileHtml).toContain('class="chips')
    expect(mobileHtml).toContain('sub-tabs')

    const desktopHtml = renderWithSession(
      session,
      true,
      <Mast screen="recovery" actions={<button type="button">Sync</button>} sub={<div className="sub-tabs">sub</div>} />,
    )
    expect(desktopHtml).not.toContain('class="crumb"')
    expect(desktopHtml).not.toContain('class="chips')
    expect(desktopHtml).toContain('sub-tabs')
    expect(desktopHtml).toContain('Sync')

    const emptyDesktop = renderWithSession(session, true, <Mast screen="weight" />)
    expect(emptyDesktop).toBe('')
  })

  it('renders a desktop back link inside Headline for nested screens', () => {
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    qc.setQueryData(sessionQuery.queryKey, makeSession([navItem('weight', 'body')]))
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <I18nProvider lang="ru" dictionary={DICT}>
          <LayoutContext.Provider value={{ desktop: true }}>
            <ScreenProvider info={{ id: 'measures', back: 'weight', firstVisit: false }}>
              <Headline title="Замеры" />
            </ScreenProvider>
          </LayoutContext.Provider>
        </I18nProvider>
      </QueryClientProvider>,
    )
    expect(html).toContain('desk-back')
    expect(html).toContain('Вес')
  })
})
