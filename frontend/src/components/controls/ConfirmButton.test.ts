import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { I18nProvider } from '@/i18n/I18nProvider'
import en from '@/i18n/en.json'
import ru from '@/i18n/ru.json'
import geneticsSrc from '@/features/genetics/GeneticsScreen.tsx?raw'
import hrtSrc from '@/features/hrt/HrtScreen.tsx?raw'
import labsSrc from '@/features/labs/MarkersPane.tsx?raw'
import reportsCss from '@/features/reports/reports.css?raw'
import reportsSrc from '@/features/reports/ReportsScreen.tsx?raw'
import supplementsSrc from '@/features/supplements/SupplementsScreen.tsx?raw'
import { ActionMenu, ConfirmButton, createConfirmController, DISARM_MS, pressConfirm } from './ConfirmButton'

afterEach(() => {
  vi.useRealTimers()
})

describe('pressConfirm', () => {
  it('asks on the first press and acts on the second', () => {
    expect(pressConfirm(false)).toEqual({ armed: true, fire: false })
    expect(pressConfirm(true)).toEqual({ armed: false, fire: true })
  })
})

describe('createConfirmController', () => {
  it('calls onConfirm 0 times on first press and 1 time on second press', async () => {
    const onConfirm = vi.fn()
    const ctrl = createConfirmController({ onConfirm })

    expect(ctrl.press()).toEqual({ armed: true, fire: false })
    expect(onConfirm).toHaveBeenCalledTimes(0)
    expect(ctrl.getState().armed).toBe(true)

    expect(ctrl.press()).toEqual({ armed: false, fire: true })
    expect(onConfirm).toHaveBeenCalledTimes(1)
    await Promise.resolve()
    expect(ctrl.getState().armed).toBe(false)
    expect(ctrl.getState().pending).toBe(false)
  })

  it('disarms on blur and after 4 seconds without calling onConfirm', () => {
    vi.useFakeTimers()
    const onConfirm = vi.fn()
    const ctrl = createConfirmController({ onConfirm })

    ctrl.press()
    expect(ctrl.getState().armed).toBe(true)
    ctrl.blur()
    expect(ctrl.getState().armed).toBe(false)
    expect(onConfirm).toHaveBeenCalledTimes(0)

    ctrl.press()
    expect(ctrl.getState().armed).toBe(true)
    vi.advanceTimersByTime(DISARM_MS - 1)
    expect(ctrl.getState().armed).toBe(true)
    vi.advanceTimersByTime(1)
    expect(ctrl.getState().armed).toBe(false)
    expect(onConfirm).toHaveBeenCalledTimes(0)
  })

  it('ignores repeated presses while an async delete is pending', async () => {
    let finish!: () => void
    const onConfirm = vi.fn(
      () =>
        new Promise<void>((res) => {
          finish = res
        }),
    )
    const ctrl = createConfirmController({ onConfirm })

    ctrl.press()
    ctrl.press()
    expect(onConfirm).toHaveBeenCalledTimes(1)
    expect(ctrl.getState().pending).toBe(true)

    ctrl.press()
    ctrl.press()
    expect(onConfirm).toHaveBeenCalledTimes(1)

    finish()
    await Promise.resolve()
    await Promise.resolve()
    expect(ctrl.getState().pending).toBe(false)
    expect(ctrl.getState().armed).toBe(false)
  })

  it('resets armed state when the target ID changes', () => {
    const onConfirm = vi.fn()
    const ctrl = createConfirmController({ onConfirm })
    ctrl.setTarget('marker-1')
    ctrl.press()
    expect(ctrl.getState().armed).toBe(true)

    ctrl.setTarget('marker-2')
    expect(ctrl.getState().armed).toBe(false)

    // First press on the new target must only arm it, not delete it.
    ctrl.press()
    expect(ctrl.getState().armed).toBe(true)
    expect(onConfirm).toHaveBeenCalledTimes(0)
  })
})

describe('ConfirmButton & ActionMenu markup', () => {
  it('renders ConfirmButton with label and trash icon by default', () => {
    const html = renderToStaticMarkup(
      createElement(I18nProvider, {
        lang: 'en',
        dictionary: en,
        children: createElement(ConfirmButton, {
          label: 'Delete',
          confirmLabel: 'Delete «Goal»?',
          onConfirm: () => undefined,
        }),
      }),
    )
    expect(html).toContain('aria-label="Delete"')
    expect(html).toContain('<svg')
    expect(html).not.toContain('Delete «Goal»?')
  })

  it('renders ConfirmButton in text mode with label', () => {
    const html = renderToStaticMarkup(
      createElement(I18nProvider, {
        lang: 'ru',
        dictionary: ru,
        children: createElement(ConfirmButton, {
          text: true,
          label: 'Удалить',
          confirmLabel: 'Удалить Ферритин?',
          onConfirm: () => undefined,
        }),
      }),
    )
    expect(html).toContain('<button')
    expect(html).toContain('Удалить')
    expect(html).not.toContain('Удалить Ферритин?')
  })

  it('renders ActionMenu trigger with menu semantics', () => {
    const html = renderToStaticMarkup(
      createElement(I18nProvider, {
        lang: 'ru',
        dictionary: ru,
        children: createElement(ActionMenu, {
          label: 'Действия: Цель',
          children: () => createElement(ConfirmButton, { text: true, label: 'Удалить', onConfirm: () => undefined }),
        }),
      }),
    )
    expect(html).toContain('act-menu-btn')
    expect(html).toContain('aria-haspopup="menu"')
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('aria-label="Действия: Цель"')
    expect(html).not.toContain('role="menu"')
  })
})

describe('destructive delete guards across screens', () => {
  it('removes negative margin and single 40px action track from reports.css', () => {
    expect(reportsCss).not.toMatch(/\.goal\s+\.ibtn\s*\{[^}]*margin-right:\s*-10px/)
    expect(reportsCss).not.toMatch(/\.goal-h\s*\{[^}]*40px\s*;/)
  })

  it('protects delete handlers behind ConfirmButton on Labs, Genetics, Reports, Supplements, and HRT', () => {
    expect(labsSrc).toContain('ConfirmButton')
    expect(labsSrc).not.toMatch(/onClick=\{[^}]*handleDeleteResult/)

    expect(geneticsSrc).toContain('ConfirmButton')
    expect(geneticsSrc).not.toMatch(/onClick=\{[^}]*handleDeleteVariant/)

    expect(reportsSrc).toContain('ConfirmButton')
    expect(reportsSrc).not.toMatch(/onClick=\{[^}]*handleDeleteGoal/)

    expect(supplementsSrc).toContain('ConfirmButton')
    expect(supplementsSrc).not.toMatch(/onClick=\{[^}]*handleDelete/)

    expect(hrtSrc.match(/<ConfirmButton\b/g)?.length ?? 0).toBeGreaterThanOrEqual(5)
  })
})
