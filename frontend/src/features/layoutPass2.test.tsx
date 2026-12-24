import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { Odometer } from '@/components/controls/Odometer'
import { Stepper } from '@/components/controls/Stepper'
import { I18nProvider } from '@/i18n/I18nProvider'
import appCss from '@/styles/app.css?raw'
import todayCss from '@/features/today/today.css?raw'
import glp1Css from '@/features/glp1/glp1.css?raw'
import geneticsCss from '@/features/genetics/genetics.css?raw'
import reportsCss from '@/features/reports/reports.css?raw'
import shareCss from '@/features/share/share.css?raw'
import shareScreenSrc from '@/features/share/ShareScreen.tsx?raw'
import reportsScreenSrc from '@/features/reports/ReportsScreen.tsx?raw'
import logSheetSrc from '@/components/sheet/LogSheet.tsx?raw'
import todayScreenSrc from '@/features/today/TodayScreen.tsx?raw'

describe('Pass 2 layout guards', () => {
  it('U2: Odometer renders data-digit on reels and app.css centers digits with tabular-nums', () => {
    const html = renderToStaticMarkup(<Odometer value="10,0" />)
    expect(html).toContain('data-digit="1"')
    expect(html).toContain('data-digit="0"')

    // CSS checks
    expect(appCss).toMatch(/\.odo\s*\{[^}]*tabular-nums/)
    expect(appCss).toMatch(/\.odo-d\s*\{[^}]*text-align:\s*center/)
    expect(appCss).toMatch(/\.odo-s\s*>\s*span\s*\{[^}]*text-align:\s*center/)
  })

  it('U3: today.css defines a 4-column equal grid for quick chips in today-log', () => {
    expect(todayCss).toMatch(/\.today-log\s+\.qchips\s*\{[^}]*grid-template-columns:\s*repeat\(4,\s*minmax\(0,\s*1fr\)\)/)
    expect(todayCss).toMatch(/\.today-log\s+\.qchips\s*\{[^}]*width:\s*100%/)
  })

  it('U4: collapse is hidden when not open, LogSheet has no artificial spacer, and opts have no negative margin', () => {
    expect(appCss).toMatch(/\.collapse:not\(\.open\)\s*\{\s*display:\s*none;\s*\}/)
    expect(logSheetSrc).not.toMatch(/style=\{\{\s*height:\s*6\s*\}\}/)
    expect(appCss).toMatch(/\.opts\s*\{[^}]*margin:\s*0/)
    expect(appCss).not.toMatch(/\.opts\s*\{[^}]*margin:\s*0\s+-13px/)
  })

  it('U5: feed rows omit time span and use no-time class when row.time is empty, and feed has border', () => {
    expect(todayScreenSrc).toMatch(/hasTime\s*&&\s*<span className="time">/)
    expect(todayScreenSrc).toMatch(/!hasTime\s*&&\s*'no-time'/)
    expect(todayCss).toMatch(/\.feed\s*\{[^}]*border-top:\s*1px solid var\(--line\)/)
    expect(todayCss).toMatch(/\.feed-row\.no-time\s*\{\s*grid-template-columns:\s*16px 1fr;\s*\}/)
  })

  it('U6: GLP-1 cycle has spacing and no hardcoded 25% progress width in CSS', () => {
    expect(glp1Css).toMatch(/\.cycle\s*\{[^}]*margin-bottom:\s*8px/)
    expect(glp1Css).not.toMatch(/\.cycle\s+\.prog\s*\{[^}]*width:\s*25%/)
  })

  it('U7: Genetics filters align to page column without negative margin', () => {
    expect(geneticsCss).toMatch(/\.gen-filter-wrap\s+\.filters\s*\{[^}]*margin:\s*0;\s*padding:\s*0/)
    expect(appCss).toMatch(/\.filters\s*\{[^}]*margin:\s*var\(--s5\)\s+0\s+0\s+0/)
  })

  it('U8: ReportsScreen uses standard grid and digest takes full column width without rep-grid conflict', () => {
    expect(reportsScreenSrc).not.toMatch(/<div className="rep-grid">/)
    expect(reportsScreenSrc).toMatch(/<div className="grid">/)
    expect(reportsCss).not.toMatch(/grid-template-columns:\s*5fr 7fr/)
    expect(reportsCss).toMatch(/\.digest\s*\{[^}]*width:\s*100%/)
  })

  it('U9: ShareScreen aligns period and expiry in two columns and lab toggle flabel does not duplicate option', () => {
    expect(shareScreenSrc).toMatch(/<div className="share-grid-2">/)
    expect(shareScreenSrc).toMatch(/t\('share\.section\.labs'\)/)
    expect(shareCss).toMatch(/@container app \(min-width:\s*768px\)\s*\{[^}]*\.share-grid-2\s*\{[^}]*grid-template-columns:\s*repeat\(2/)
  })

  it('U10: Odometer keeps reels aria-hidden, exposes single sr-only text, and supports decorative & reduced motion', () => {
    for (const val of ['85,9', '9,9', '10,0', '—']) {
      const html = renderToStaticMarkup(<Odometer value={val} />)
      expect(html).toContain(`<span class="sr-only">${val}</span>`)
      expect(html).toContain('<span class="odo-reels" aria-hidden="true">')
    }

    const deco = renderToStaticMarkup(<Odometer value="85,9" decorative />)
    expect(deco).toContain('aria-hidden="true"')
    expect(deco).not.toContain('sr-only')

    const prevMatchMedia = globalThis.matchMedia
    try {
      globalThis.matchMedia = (() => ({
        matches: true,
        media: '(prefers-reduced-motion: reduce)',
        onchange: null,
        addListener: () => {},
        removeListener: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
        dispatchEvent: () => false,
      })) as typeof matchMedia
      const reducedHtml = renderToStaticMarkup(<Odometer value="85,9" stagger={40} />)
      expect(reducedHtml).not.toContain('transition-delay')
    } finally {
      globalThis.matchMedia = prevMatchMedia
    }

    expect(appCss).toMatch(/\.sr-only\s*\{/)
    expect(appCss).toMatch(/\.odo-reels\s*\{/)
    expect(appCss).toMatch(/@media\s*\(prefers-reduced-motion:\s*reduce\)[\s\S]*animation-delay:\s*0ms\s*!important[\s\S]*transition-delay:\s*0ms\s*!important/)
  })

  it('U11: Stepper spinbutton has accessible label, localized valuetext, and hides decorative readout', () => {
    const dict = {
      'app.stepper.label': 'Вес',
      'app.stepper.empty': 'не задано',
      'app.stepper.minus': 'Минус {value} {unit}',
      'app.stepper.plus': 'Плюс {value} {unit}',
    }
    const filled = renderToStaticMarkup(
      <I18nProvider lang="ru" dictionary={dict}>
        <Stepper value={85.9} onChange={() => {}} unit="кг" />
      </I18nProvider>,
    )
    expect(filled).toContain('role="spinbutton"')
    expect(filled).toContain('aria-label="Вес"')
    expect(filled).toContain('aria-valuetext="85,9 кг"')
    expect(filled).not.toContain('sr-only')
    expect(filled).toContain('class="u" aria-hidden="true">кг</span>')

    const empty = renderToStaticMarkup(
      <I18nProvider lang="ru" dictionary={dict}>
        <Stepper value={null} onChange={() => {}} unit="кг" placeholder="—" />
      </I18nProvider>,
    )
    expect(empty).toContain('aria-valuetext="не задано"')
    expect(empty).toContain('class="val is-empty"')
    expect(empty).toContain('class="stepper-empty" aria-hidden="true"')
    expect(empty).not.toContain('class="u"')
  })

  it('styles disabled primary buttons distinctly and keeps WeightForm grid gap inside sheet-pane', () => {
    expect(appCss).toMatch(/\.btn:disabled\s*\{[^}]*opacity:\s*0?\.\d+/)
    expect(appCss).toMatch(/\.sheet-pane\s*>\s*\.weight-form\s*\{[^}]*display:\s*grid;\s*gap:\s*16px/)
  })

  it('U12: TodayScreen shows figures immediately on first paint without hidden stagger delay', () => {
    expect(todayScreenSrc).not.toMatch(/hidden=\{!arrival\(/)
  })
})
