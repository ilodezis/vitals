import { describe, expect, it } from 'vitest'
import { deriveLabGroups, filterLabMarkers, groupArchiveByDate, normalizeGroupKey, pickSelectedMarker } from './LabsScreen'
import { countLatestMarkers, countLatestOutOfRange, effectiveStatusOf, type LabMarker } from './types'

describe('normalizeGroupKey', () => {
  it('normalizes Russian and English aliases', () => {
    expect(normalizeGroupKey('metabolism')).toBe('metabolic')
    expect(normalizeGroupKey('метаболизм')).toBe('metabolic')
    expect(normalizeGroupKey('hormones')).toBe('hormones')
    expect(normalizeGroupKey('гормоны')).toBe('hormones')
    expect(normalizeGroupKey('hrt_panel')).toBe('hrt_panel')
    expect(normalizeGroupKey('hrt')).toBe('hrt_panel')
    expect(normalizeGroupKey('Панель ГЗТ')).toBe('hrt_panel')
    expect(normalizeGroupKey('ГЗТ')).toBe('hrt_panel')
  })
})

describe('labs group filter (B4)', () => {
  const dummyHistory = [{ dateIso: '2026-09-01', value: 20 }]
  const sampleMarkers: LabMarker[] = [
    {
      id: 'glucose',
      name: 'Глюкоза',
      groupKey: 'metabolic',
      group: 'Метаболизм',
      unit: 'ммоль/л',
      value: 5.1,
      lo: 3.9,
      hi: 6.1,
      min: 2.0,
      max: 10.0,
      decimals: 1,
      history: dummyHistory,
    },
    {
      id: 'testo',
      name: 'Тестостерон общий',
      groupKey: 'hrt_panel',
      group: 'Панель ГЗТ',
      unit: 'нмоль/л',
      value: 28.5,
      lo: 12.0,
      hi: 33.0,
      min: 5.0,
      max: 50.0,
      decimals: 1,
      history: dummyHistory,
    },
    {
      id: 'tsh',
      name: 'ТТГ',
      groupKey: 'thyroid',
      group: 'Щитовидная железа',
      unit: 'мЕд/л',
      value: 2.1,
      lo: 0.4,
      hi: 4.0,
      min: 0.1,
      max: 8.0,
      decimals: 2,
      history: dummyHistory,
    },
  ]

  it('hides hrt_panel tab when HRT is disabled, but keeps markers in "all"', () => {
    const translate = (key: string, fallback: string) => (key === 'app.lab_cat.hrt_panel' ? 'Панель ГЗТ' : fallback)
    const groups = deriveLabGroups(sampleMarkers, false, translate)
    const groupKeys = groups.map(([key]) => key)

    // hrt_panel tab must be hidden
    expect(groupKeys).not.toContain('hrt_panel')
    expect(groupKeys).toContain('metabolic')
    expect(groupKeys).toContain('thyroid')

    // But in "all" filter, the HRT marker must still be present
    const all = filterLabMarkers(sampleMarkers, 'all', false)
    expect(all.map((m) => m.id)).toEqual(['glucose', 'testo', 'tsh'])
  })

  it('shows hrt_panel tab with translation when HRT is enabled', () => {
    const translate = (key: string, fallback: string) => (key === 'app.lab_cat.hrt_panel' ? 'Панель ГЗТ' : fallback)
    const groups = deriveLabGroups(sampleMarkers, true, translate)
    const groupKeys = groups.map(([key]) => key)

    expect(groupKeys).toContain('hrt_panel')
    const hrtGroup = groups.find(([key]) => key === 'hrt_panel')
    expect(hrtGroup?.[1]).toBe('Панель ГЗТ')

    // Filtering by hrt_panel returns only HRT markers
    const hrtOnly = filterLabMarkers(sampleMarkers, 'hrt_panel', true)
    expect(hrtOnly.map((m) => m.id)).toEqual(['testo'])
  })
})

const marker = (id: string, groupKey: string, value: number, lo = 10, hi = 20): LabMarker => ({
  id,
  name: id,
  groupKey,
  group: groupKey,
  unit: 'u',
  value,
  lo,
  hi,
  min: 0,
  max: 30,
  decimals: 1,
  history: [{ dateIso: '2026-12-01', value }],
})

describe('out-of-range ordering and selection sync', () => {
  const eightMarkers: LabMarker[] = [
    marker('m1_ok', 'metabolic', 15),
    marker('m2_high', 'metabolic', 25),
    marker('m3_ok', 'lipids', 14),
    marker('m4_low', 'vitamins', 5),
    marker('m5_ok', 'vitamins', 16),
    marker('m6_high', 'lipids', 22),
    marker('m7_ok', 'metabolic', 12),
    marker('m8_ok', 'thyroid', 11),
  ]

  it('sorts out-of-range markers first in "all" while preserving relative order inside groups', () => {
    const res = filterLabMarkers(eightMarkers, 'all', true)
    expect(res.map((m) => m.id)).toEqual([
      'm2_high',
      'm4_low',
      'm6_high',
      'm1_ok',
      'm3_ok',
      'm5_ok',
      'm7_ok',
      'm8_ok',
    ])
  })

  it('sorts out-of-range markers first within a group filter', () => {
    const res = filterLabMarkers(eightMarkers, 'metabolic', true)
    expect(res.map((m) => m.id)).toEqual(['m2_high', 'm1_ok', 'm7_ok'])
  })

  it('handles 0 out-of-range markers, empty filter results, and empty history', () => {
    const allOk = eightMarkers.filter((m) => m.value >= m.lo && m.value <= m.hi)
    expect(filterLabMarkers(allOk, 'all', true).map((m) => m.id)).toEqual([
      'm1_ok',
      'm3_ok',
      'm5_ok',
      'm7_ok',
      'm8_ok',
    ])
    expect(filterLabMarkers(allOk, 'out', true)).toEqual([])
    expect(filterLabMarkers(eightMarkers, 'unknown_group', true)).toEqual([])
    expect(filterLabMarkers([], 'all', true)).toEqual([])
  })

  it('keeps selected marker inside visible list on desktop and allows null on mobile', () => {
    const visible = filterLabMarkers(eightMarkers, 'metabolic', true)
    expect(pickSelectedMarker(visible, 'm7_ok', true)).toBe('m7_ok')
    expect(pickSelectedMarker(visible, 'm4_low', true)).toBe('m2_high')
    expect(pickSelectedMarker(visible, null, true)).toBe('m2_high')
    expect(pickSelectedMarker(visible, 'm4_low', false)).toBeNull()
    expect(pickSelectedMarker([], 'm2_high', true)).toBeNull()
  })
})

describe('freshness counts and effective server flags', () => {
  const mixed: LabMarker[] = [
    { ...marker('latest_ok', 'metabolic', 15), dateIso: '2026-06-10', freshness: 'latest', flag: 'normal' },
    { ...marker('latest_high', 'lipids', 25), dateIso: '2026-06-08', freshness: 'latest', flag: 'high' },
    { ...marker('retest_low', 'vitamins', 5), dateIso: '2026-03-01', freshness: 'retest', flag: 'low' },
    { ...marker('archive_ok', 'thyroid', 12), dateIso: '2026-01-15', freshness: 'archive', flag: 'normal' },
    { ...marker('archive_old_out', 'hormones', 30), dateIso: '2025-12-01', freshness: 'archive', flag: 'high' },
    // Catalog-overridden flag: numeric value is inside [10, 20], but server flag marks it low.
    { ...marker('latest_flag_low', 'metabolic', 12), dateIso: '2026-06-10', freshness: 'latest', flag: 'low' },
  ]

  it('counts only latest markers and latest out-of-range markers for header figures', () => {
    expect(countLatestMarkers(mixed)).toBe(3)
    expect(countLatestOutOfRange(mixed)).toBe(2)
    expect(countLatestOutOfRange(mixed, 0)).toBe(0)
  })

  it('filters "out" to latest out-of-range markers so the pill matches the header count', () => {
    expect(filterLabMarkers(mixed, 'out', true).map((m) => m.id)).toEqual([
      'latest_high',
      'latest_flag_low',
    ])
  })

  it('orders latest out-of-range markers before retest and in-range markers', () => {
    expect(filterLabMarkers(mixed, 'all', true).map((m) => m.id)).toEqual([
      'latest_high',
      'latest_flag_low',
      'retest_low',
      'archive_old_out',
      'latest_ok',
      'archive_ok',
    ])
  })

  it('prefers the server flag over local range comparison when present', () => {
    expect(effectiveStatusOf({ value: 15, lo: 10, hi: 20, flag: 'critical_low' })).toBe('low')
    expect(effectiveStatusOf({ value: 15, lo: 10, hi: 20, flag: 'critical_high' })).toBe('high')
    expect(effectiveStatusOf({ value: 25, lo: 10, hi: 20, flag: 'normal' })).toBe('ok')
    expect(effectiveStatusOf({ value: 25, lo: 10, hi: 20, flag: null })).toBe('high')
    expect(effectiveStatusOf({ value: 5, lo: 10, hi: 20 })).toBe('low')
  })

  it('splits main, retest, and archive tabs and groups archive draws newest first', () => {
    expect(filterLabMarkers(mixed, 'main', true).map((m) => m.id)).toEqual([
      'latest_high',
      'latest_flag_low',
      'retest_low',
      'latest_ok',
    ])
    expect(filterLabMarkers(mixed, 'retest', true).map((m) => m.id)).toEqual(['retest_low'])
    const archived = filterLabMarkers(mixed, 'archive', true)
    expect(archived.map((m) => m.id)).toEqual(['archive_old_out', 'archive_ok'])
    expect(groupArchiveByDate(archived, '2026-06-10').map((g) => g.dateIso)).toEqual([
      '2026-01-15',
      '2025-12-01',
    ])
  })
})
