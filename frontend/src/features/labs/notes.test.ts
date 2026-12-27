import { describe, expect, it } from 'vitest'
import { labsFixture } from '@/fixtures/labs'
import en from '@/i18n/en.json'
import ru from '@/i18n/ru.json'
import { translate } from '@/i18n/translate'
import { buildMarkerNote, formatLabUnit, markerTrend, rangeText } from './notes'
import { statusOf } from './types'

const marker = (id: string) => {
  const m = labsFixture.markers.find((x) => x.id === id)
  if (m === undefined) throw new Error(id)
  return m
}

const tRu = (key: string, params?: Record<string, string | number>) => translate(ru, key, params)
const tEn = (key: string, params?: Record<string, string | number>) => translate(en, key, params)

describe('lab markers', () => {
  it('reads the status from the reference range', () => {
    expect(statusOf(marker('vitd'))).toBe('low')
    expect(statusOf(marker('tg'))).toBe('ok')
    expect(statusOf({ value: 160, lo: 0, hi: 150 })).toBe('high')
  })

  it('splits direction into single, flat, up, and down', () => {
    expect(markerTrend(marker('vitd'))).toEqual({ first: 19, last: 28, direction: 'up', status: 'low', improving: true })
    expect(markerTrend(marker('tg'))).toEqual({ first: 164, last: 128, direction: 'down', status: 'ok', improving: false })

    expect(
      markerTrend({
        history: [{ dateIso: '2026-12-01', value: 42 }],
        value: 42,
        lo: 30,
        hi: 100,
      }),
    ).toEqual({ first: 42, last: 42, direction: 'single', status: 'ok', improving: false })

    expect(
      markerTrend({
        history: [
          { dateIso: '2026-10-01', value: 42 },
          { dateIso: '2026-12-01', value: 42 },
        ],
        value: 42,
        lo: 30,
        hi: 100,
      }),
    ).toEqual({ first: 42, last: 42, direction: 'flat', status: 'ok', improving: false })
  })

  it('builds honest notes for single, flat, rising, and falling markers without false decrease claims', () => {
    const singleNote = buildMarkerNote(
      {
        history: [{ dateIso: '2026-12-01', value: 42 }],
        value: 42,
        lo: 30,
        hi: 100,
        unit: 'ng/mL',
        decimals: 0,
      },
      { collectedIso: '2026-12-01', lang: 'ru', t: tRu, formatVal: (v) => String(v) },
    )
    expect(singleNote).toContain('42')
    expect(singleNote).not.toContain('снизился')
    expect(singleNote).not.toContain('вырос')

    const flatNoteRu = buildMarkerNote(
      {
        history: [
          { dateIso: '2026-10-01', value: 42 },
          { dateIso: '2026-12-01', value: 42 },
        ],
        value: 42,
        lo: 30,
        hi: 100,
        unit: 'нг/мл',
        decimals: 0,
      },
      { collectedIso: '2026-12-01', lang: 'ru', t: tRu, formatVal: (v) => String(v) },
    )
    expect(flatNoteRu).toContain('Без изменений')
    expect(flatNoteRu).not.toContain('снизился')

    const flatNoteEn = buildMarkerNote(
      {
        history: [
          { dateIso: '2026-10-01', value: 120 },
          { dateIso: '2026-12-01', value: 120 },
        ],
        value: 120,
        lo: 30,
        hi: 100,
        unit: 'ng/mL',
        decimals: 0,
      },
      { collectedIso: '2026-12-01', lang: 'en', t: tEn, formatVal: (v) => String(v) },
    )
    expect(flatNoteEn).toContain('No change')
    expect(flatNoteEn).toContain('Above the reference range')
    expect(flatNoteEn).not.toContain('fell')
  })

  it('tells improving from worsening only for a result that is out of range', () => {
    expect(markerTrend({ history: [{ dateIso: 'a', value: 10 }, { dateIso: 'b', value: 8 }], value: 8, lo: 30, hi: 100 }).improving).toBe(false)
    expect(markerTrend({ history: [{ dateIso: 'a', value: 180 }, { dateIso: 'b', value: 160 }], value: 160, lo: 0, hi: 150 }).improving).toBe(true)
  })

  it('prints the range with the marker\'s own precision', () => {
    const f = (v: number, d: number) => v.toFixed(d)
    expect(rangeText(marker('vitd'), f)).toBe('30–100')
    expect(rangeText(marker('hba1c'), f)).toBe('4.0–5.7')
  })

  it('has exactly one result outside its range in the fixture, as the screen says', () => {
    expect(labsFixture.markers.filter((m) => statusOf(m) !== 'ok').map((m) => m.id)).toEqual(['vitd'])
  })

  it('formats scientific powers in units with Unicode superscripts on display only', () => {
    expect(formatLabUnit('10^9/л')).toBe('10⁹/л')
    expect(formatLabUnit('10^12/L')).toBe('10¹²/L')
    expect(formatLabUnit('ммоль/л')).toBe('ммоль/л')
  })
})
