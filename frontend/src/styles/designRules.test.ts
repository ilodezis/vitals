import { describe, expect, it } from 'vitest'
import tokensCss from './tokens.css?raw'

/* The rules of the design system that used to be checked against the server-rendered
   stylesheet, kept here against the stylesheets the app ships: a type ladder nothing
   falls off, radii from the token set, no `transition: all`, touch targets a thumb can hit. */

const sheets = import.meta.glob('../**/*.css', { query: '?raw', import: 'default', eager: true }) as Record<string, string>
const named = Object.entries(sheets).map(([path, css]) => ({ path: path.replace(/^\.\.\//, '').replace(/^\.\//, 'styles/'), css: css.replace(/\/\*[\s\S]*?\*\//g, '') }))

function declarations(property: string): { path: string; value: string }[] {
  const found: { path: string; value: string }[] = []
  const re = new RegExp(`(?:^|[\\s;{])${property}\\s*:\\s*([^;}\\n]+)`, 'g')
  for (const { path, css } of named) {
    for (const match of css.matchAll(re)) found.push({ path, value: (match[1] ?? '').trim() })
  }
  return found
}

/** The type ladder of tokens.css, in px. */
const LADDER = new Set([11, 12, 13, 14, 15, 18, 22, 28, 38])
/** Display figures (the big numerals) sit above the ladder on purpose. */
const DISPLAY_FROM = 38
/** Sizes between rungs that were set by hand, each with the file that owns it. A new one needs a
 *  reason to be here; none of them may be added to get a screen to look right. */
const OFF_LADDER = new Set(['styles/app.css 16px', 'styles/app.css 34px', 'features/hrt/hrt.css 24px', 'features/today/today.css 29px'])

describe('the type ladder', () => {
  it('has stylesheets to check', () => {
    expect(named.length).toBeGreaterThan(10)
  })

  it('has no text smaller than 11px', () => {
    const tooSmall = declarations('font-size').filter(({ value }) => {
      const px = /^(\d+(?:\.\d+)?)px$/.exec(value)
      return px !== null && Number(px[1]) < 11
    })
    expect(tooSmall).toEqual([])
  })

  it('sets text on a rung of the ladder or as a display figure', () => {
    const stray = declarations('font-size')
      .filter(({ value }) => {
        if (value.startsWith('var(--t-') || value === 'inherit' || value === '1em' || value === '100%') return false
        const px = /^(\d+(?:\.\d+)?)px$/.exec(value)
        if (px === null) return true
        const size = Number(px[1])
        return !(LADDER.has(size) || size >= DISPLAY_FROM)
      })
      .filter(({ path, value }) => !OFF_LADDER.has(`${path} ${value}`))
    expect(stray).toEqual([])
  })
})

describe('shape and motion', () => {
  it('rounds corners from the radius tokens, or with the few shapes that are not corners', () => {
    // Not corners: a hairline bar's 1-4px, a circle, a pill, and the bottom sheet's top edge.
    const shapes = new Set(['0', '50%', '999px', 'inherit', '1px', '2px', '3px', '4px', '28px'])
    const stray = declarations('border-radius').filter(({ value }) => {
      const rest = value.replace(/var\(--r[\w-]*(?:,[^)]*)?\)/g, ' ').trim()
      return rest !== '' && !rest.split(/\s+/).every((part) => shapes.has(part))
    })
    expect(stray).toEqual([])
  })

  it('never transitions "all": a change names what it animates', () => {
    const all = declarations('transition').filter(({ value }) => /^all\b/.test(value))
    expect(all).toEqual([])
  })

  it('only references CSS custom properties that are declared in stylesheets or known dynamic inline vars', () => {
    const dynamicInline = new Set(['--figs', '--nights-count'])
    const declared = new Set<string>()
    for (const { css } of named) {
      for (const m of css.matchAll(/(--[a-zA-Z0-9_-]+)\s*:/g)) {
        if (m[1]) declared.add(m[1])
      }
    }
    const missing: { path: string; name: string }[] = []
    for (const { path, css } of named) {
      for (const m of css.matchAll(/var\(\s*(--[a-zA-Z0-9_-]+)/g)) {
        const name = m[1]
        if (name && !declared.has(name) && !dynamicInline.has(name)) {
          missing.push({ path, name })
        }
      }
    }
    expect(missing).toEqual([])
  })
})

describe('touch targets', () => {
  it('makes the icon button at least 44px square', () => {
    const app = named.find(({ path }) => path === 'styles/app.css')
    const rule = /(?:^|\n)\.ibtn\s*\{([^}]*)\}/.exec(app?.css ?? '')?.[1] ?? ''
    const width = /width:\s*(\d+)px/.exec(rule)?.[1]
    const height = /height:\s*(\d+)px/.exec(rule)?.[1]
    expect(Number(width)).toBeGreaterThanOrEqual(44)
    expect(Number(height)).toBeGreaterThanOrEqual(44)
  })
})

function hexLuminance(hex: string): number {
  const clean = hex.replace('#', '')
  const rgb = [0, 2, 4].map((i) => Number.parseInt(clean.slice(i, i + 2), 16) / 255)
  const [r = 0, g = 0, b = 0] = rgb.map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4))
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

function contrastRatio(a: string, b: string): number {
  const la = hexLuminance(a)
  const lb = hexLuminance(b)
  return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05)
}

function readToken(name: string): string {
  const match = new RegExp(`--${name}:\\s*(#[0-9A-Fa-f]{6})\\b`).exec(tokensCss)
  if (!match?.[1]) throw new Error(`Missing hex token --${name}`)
  return match[1]
}

describe('contrast and icon accessibility', () => {
  it('keeps secondary text (--muted and --faint) at >= 4.5:1 WCAG AA contrast on dark surfaces', () => {
    const bg = readToken('bg')
    const surface = readToken('surface')
    const surface2 = readToken('surface-2')
    const muted = readToken('muted')
    const faint = readToken('faint')

    for (const fg of [muted, faint]) {
      for (const panel of [bg, surface, surface2]) {
        expect(contrastRatio(fg, panel)).toBeGreaterThanOrEqual(4.5)
      }
    }
  })

  it('gives every icon button (<button class="...ibtn...">) an explicit aria-label', () => {
    const tsxFiles = import.meta.glob('../**/*.tsx', { query: '?raw', import: 'default', eager: true }) as Record<string, string>
    const missing: string[] = []
    for (const [path, src] of Object.entries(tsxFiles)) {
      if (path.endsWith('.test.tsx')) continue
      let i = 0
      while (true) {
        const idx = src.indexOf('<button', i)
        if (idx === -1) break
        const next = src.slice(idx + 7, idx + 8)
        if (!/[\s\r\n]/.test(next)) {
          i = idx + 7
          continue
        }
        let depth = 0
        let inStr: string | null = null
        let j = idx + 7
        while (j < src.length) {
          const ch = src[j]!
          if (inStr !== null) {
            if (ch === '\\' && j + 1 < src.length) {
              j += 2
              continue
            }
            if (ch === inStr) inStr = null
          } else {
            if (ch === '"' || ch === "'" || ch === '`') inStr = ch
            else if (ch === '{') depth++
            else if (ch === '}') depth = Math.max(0, depth - 1)
            else if (ch === '>' && depth === 0) {
              const tag = src.slice(idx, j + 1)
              if (/\bibtn\b/.test(tag) && !tag.includes('aria-label')) {
                const line = src.slice(0, idx).split('\n').length
                missing.push(`${path}:${line}`)
              }
              break
            }
          }
          j++
        }
        i = j + 1
      }
    }
    expect(missing).toEqual([])
  })
})
