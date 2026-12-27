import { describe, expect, it } from 'vitest'
import type { components } from '@/api/schema'
import { findLastTape, formatBodyFatLine, formatExamplePlaceholder, lastTapeParts } from './measures'

type Measurement = components['schemas']['BodyMeasurementItem']

const row = (over: Partial<Measurement>): Measurement => ({
  id: 1,
  date: '2026-12-10',
  source: 'navy',
  source_label: 'Tape',
  neck_cm: 39.5,
  waist_cm: 92,
  hips_cm: null,
  body_fat_pct: 19.4,
  lbm_kg: 68.5,
  ...over,
})

const dict: Record<string, string> = {
  'app.weight.example_val': 'напр. {value}',
  'app.weight.neck_short': 'Шея',
  'app.weight.waist_short': 'Талия',
  'app.weight.hips_short': 'Бёдра',
  'app.weight.fat': 'жир {fat}',
  'app.weight.fat_from': 'жир {fat} ({source})',
}

const t = (key: string, params?: Record<string, string | number>) => {
  const raw = dict[key] ?? key
  if (!params) return raw
  return Object.entries(params).reduce((acc, [k, v]) => acc.replace(`{${k}}`, String(v)), raw)
}

describe('findLastTape', () => {
  it('returns the latest non-scan measurement and ignores scan rows', () => {
    const list = [
      row({ id: 10, date: '2026-12-13', source: 'scan', neck_cm: null, waist_cm: null }),
      row({ id: 9, date: '2026-12-10', source: 'navy' }),
    ]
    expect(findLastTape(list)?.id).toBe(9)
    expect(findLastTape([row({ id: 1, source: 'scan' })])).toBeNull()
    expect(findLastTape([])).toBeNull()
  })
})

describe('formatExamplePlaceholder', () => {
  it('returns empty string when value is null or undefined', () => {
    expect(formatExamplePlaceholder(null, 'ru', t)).toBe('')
    expect(formatExamplePlaceholder(undefined, 'ru', t)).toBe('')
  })

  it('labels example placeholders explicitly without looking like a saved value', () => {
    expect(formatExamplePlaceholder(39.5, 'ru', t)).toBe('напр. 39,5')
    expect(formatExamplePlaceholder(92, 'en', (k, p) => (k === 'app.weight.example_val' ? `e.g. ${p?.value}` : k))).toBe('e.g. 92')
  })
})

describe('lastTapeParts', () => {
  it('formats saved tape dimensions and body fat', () => {
    expect(lastTapeParts(row({}), false, 'ru', t)).toEqual(['Шея 39,5', 'Талия 92,0', '19,4\u00a0%'])
    expect(lastTapeParts(row({ hips_cm: 98.2, body_fat_pct: null }), true, 'ru', t)).toEqual([
      'Шея 39,5',
      'Талия 92,0',
      'Бёдра 98,2',
    ])
  })
})

describe('formatBodyFatLine', () => {
  it('labels the measurement method and date when available', () => {
    expect(formatBodyFatLine(18.4, 'InBody 770', '2026-09-12', 'en', t)).toBe('жир 18.4% (InBody 770, Sep 12)')
    expect(formatBodyFatLine(19.2, 'Navy', null, 'ru', t)).toBe('жир 19,2\u00a0% (Navy)')
    expect(formatBodyFatLine(19.2, null, null, 'ru', t)).toBe('жир 19,2\u00a0%')
  })
})
