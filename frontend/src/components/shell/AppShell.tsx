import { lazy, Suspense, useEffect, useLayoutEffect, useRef, useState, type ComponentType } from 'react'
import { useRouter } from '@tanstack/react-router'
import { useSession } from '@/app/session'
import { ToastHost } from '@/components/controls/ToastHost'
import { toast } from '@/components/controls/toast'
import { closeLogSheet, getNutritionContextDate, toggleLogSheet, useLogSheet } from '@/components/sheet/logSheetStore'
import { I18nProvider } from '@/i18n/I18nProvider'
import { useT } from '@/i18n/useT'
import type { Dictionary } from '@/i18n/translate'
import { cx } from '@/lib/cx'
import type { Lang } from '@/lib/format'
import { BottomNav } from './BottomNav'
import { DESKTOP_MIN_WIDTH, LayoutContext } from './layout'
import { availableLogTabs, logTabFor } from './logContext'
import { isScreenEnabled, screenForPath, type ScreenId } from './nav'
import { Rail } from './Rail'
import { Stage, type StackInfo } from './Stage'

// The sheet and its four forms are not needed to draw the first screen: their code comes once the
// app is idle (or at the first "+", whichever is sooner), not with the code every visit waits for.
// A chunk that cannot be fetched (offline before the worker has it, a build replaced under an open
// tab) leaves the sheet out rather than taking the whole frame down with it.
const loadLogSheet = () => import('@/components/sheet/LogSheet')
const NoSheet: ComponentType = () => null
const LogSheet = lazy(
  (): Promise<{ default: ComponentType }> =>
    loadLogSheet().then(
      (m) => ({ default: m.LogSheet }),
      () => ({ default: NoSheet }),
    ),
)

/** The frame around every screen: the rail (desktop), the stage, the bottom bar (phone), the log
 *  sheet and the toasts. The host is the container the layout rules ask about; the shell tells the
 *  few parts that are drawn in script whether it is a desktop yet. */
export function AppShell({ lang, dictionary }: { lang: Lang; dictionary: Dictionary }) {
  const router = useRouter()
  const session = useSession()
  const host = useRef<HTMLDivElement>(null)
  const [desktop, setDesktop] = useState(() => window.innerWidth >= DESKTOP_MIN_WIDTH)
  const { open } = useLogSheet()
  const [sheetArmed, setSheetArmed] = useState(false)
  const [stack, setStack] = useState<StackInfo>(() => {
    const candidate: ScreenId = screenForPath(router.state.location.pathname) ?? 'today'
    const first = isScreenEnabled(candidate, session.enabled_modules) ? candidate : 'today'
    return { root: first, top: first, depth: 1 }
  })

  const availableTabs = availableLogTabs(session.enabled_modules)
  const contextTab = logTabFor(stack.top, availableTabs)
  const handleToggleLog = () =>
    toggleLogSheet(contextTab, {
      mealDate: stack.top === 'nutrition' && contextTab === 'meal' ? getNutritionContextDate() : null,
    })

  useLayoutEffect(() => {
    const el = host.current
    if (el === null) return
    const read = () => setDesktop(el.clientWidth >= DESKTOP_MIN_WIDTH)
    read()
    const observer = new ResizeObserver(read)
    observer.observe(el)
    return () => observer.disconnect()
  }, [])

  useEffect(() => {
    if (open) setSheetArmed(true)
  }, [open])

  useEffect(() => {
    const arm = () => {
      loadLogSheet().then(
        () => setSheetArmed(true),
        () => undefined,
      )
    }
    if (typeof requestIdleCallback === 'function') {
      const id = requestIdleCallback(arm, { timeout: 3000 })
      return () => cancelIdleCallback(id)
    }
    const id = window.setTimeout(arm, 1500)
    return () => window.clearTimeout(id)
  }, [])

  // N opens the context-matching log tab (from anywhere but a field), Esc closes it.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const target = e.target
      if (target instanceof Element && target.closest('input, textarea, select, [contenteditable]')) return
      if ((e.key === 'n' || e.code === 'KeyN' || e.key === '\u0442') && !e.metaKey && !e.ctrlKey && !e.altKey) {
        toggleLogSheet(contextTab, {
          mealDate: stack.top === 'nutrition' && contextTab === 'meal' ? getNutritionContextDate() : null,
        })
      }
      if (e.key === 'Escape') closeLogSheet()
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  }, [contextTab, stack.top])

  return (
    <I18nProvider lang={lang} dictionary={dictionary}>
      <OfflineWatcher />
      <LayoutContext value={{ desktop }}>
        <div ref={host} className="app-host">
          <div className={cx('vt', open && 'sheet-open')}>
            <Rail active={stack.top} onToggleLog={handleToggleLog} />
            <Stage onStack={setStack} />
            <BottomNav root={stack.root} depth={stack.depth} onToggleLog={handleToggleLog} />
            {(sheetArmed || open) && (
              <Suspense fallback={null}>
                <LogSheet />
              </Suspense>
            )}
            <ToastHost />
          </div>
        </div>
      </LayoutContext>
    </I18nProvider>
  )
}

function OfflineWatcher() {
  const { t } = useT()
  useEffect(() => {
    const handleOffline = () => {
      toast(t('app.offline_toast'), { icon: 'wifiOff' })
    }
    window.addEventListener('offline', handleOffline)
    return () => window.removeEventListener('offline', handleOffline)
  }, [t])
  return null
}
