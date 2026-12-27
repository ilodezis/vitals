import type { ReactNode } from 'react'
import { SectionTabs } from '@/components/controls/SectionTabs'
import { Icon } from '@/components/icons/Icon'
import { useSession } from '@/app/session'
import { useT } from '@/i18n/useT'
import { useLayout } from './layout'
import { hrefOf, useBack, useGo } from './navigation'
import { navScreen, rubricOfScreen, rubricsOf, SCREEN_TITLE_KEY, type ScreenId } from './nav'
import { preloadScreen } from './screens'
import { useScreen } from './ScreenFrame'

/** The bar at the top of a phone screen: back with the previous screen's name, the compact
 *  title that fades in as the large one scrolls away, and room for an action. */
export function TopBar({
  title,
  right,
  onBack,
  backLabel,
}: {
  title: string
  right?: ReactNode
  onBack?: () => void
  backLabel?: string
}) {
  const { t } = useT()
  const { back } = useScreen()
  const goBack = useBack()
  const showBack = onBack !== undefined || back !== null
  const label = backLabel ?? (back !== null ? t(SCREEN_TITLE_KEY[back]) : '')
  return (
    <div className={!showBack && right === undefined ? 'topbar bare' : 'topbar'}>
      <div className="topbar-l">
        {showBack && (
          <button type="button" className="back" onClick={() => (onBack ? onBack() : goBack())}>
            <Icon name="chevL" />
            <span>{label}</span>
          </button>
        )}
      </div>
      <div className="topbar-title">{title}</div>
      <div className="topbar-r">{right}</div>
    </div>
  )
}

/** "Where you are": on mobile, the rubric name and sibling section tabs; on desktop the rail
 *  already owns navigation, so only `sub` tabs and screen actions remain. */
export function Mast({ screen, actions, sub }: { screen: ScreenId; actions?: ReactNode; sub?: ReactNode }) {
  const { t } = useT()
  const { desktop } = useLayout()
  const session = useSession()
  const go = useGo()
  const rubrics = rubricsOf(session.nav.items)
  const rubric = rubricOfScreen(screen, rubrics)
  const active = navScreen(screen)

  if (desktop && actions === undefined && sub === undefined) return null

  return (
    <header className={desktop ? 'mast mast-desk' : 'mast'}>
      {!desktop && (
        <div className="kicker">
          <span className="crumb">{rubric === undefined ? t('app.system') : t(`masthead.rubric.${rubric.id}`)}</span>
        </div>
      )}
      {actions !== undefined && <div className="mast-actions">{actions}</div>}
      {!desktop && rubric !== undefined && (
        <SectionTabs
          items={rubric.sections.map((s) => ({ id: s.screen, label: t(`nav.${s.key}`), href: hrefOf(s.screen) }))}
          active={active}
          onSelect={(id) => go(id as ScreenId, { mode: 'replace' })}
          onPreload={(id) => void preloadScreen(id as ScreenId)}
        />
      )}
      {sub}
    </header>
  )
}

/** The screen title with an optional desktop back link for nested screens, and beside it the key figures. */
export function Headline({ title, children }: { title: string; children?: ReactNode }) {
  const { t } = useT()
  const { desktop } = useLayout()
  const { back } = useScreen()
  const goBack = useBack()
  return (
    <div className="headline">
      <div className="headline-lead">
        {desktop && back !== null && (
          <button type="button" className="back desk-back" onClick={() => goBack()}>
            <Icon name="chevL" />
            <span>{t(SCREEN_TITLE_KEY[back])}</span>
          </button>
        )}
        <h1 className="h1">{title}</h1>
      </div>
      {children}
    </div>
  )
}
