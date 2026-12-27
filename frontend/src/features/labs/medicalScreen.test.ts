import { describe, expect, it } from 'vitest'
import { domainName } from '@/i18n/domainName'
import { medicalSearch, parseMedicalParams } from './medicalParams'
import { nearbyResults } from './nearby'
import { recordDate, recordDateShort } from './recordDate'
import type { LabMarker } from './types'
import { stepZoom } from './zoom'

const sources = import.meta.glob<string>(['./*.tsx', './*.ts', './*.css', '!./*.test.ts'], { query: '?raw', import: 'default', eager: true })

describe('the address of the medical screen', () => {
  it('opens on the markers, and on the reports when it names one', () => {
    expect(parseMedicalParams('')).toEqual({ tab: 'markers', record: null, marker: null })
    expect(parseMedicalParams('?tab=records')).toMatchObject({ tab: 'records', record: null })
    expect(parseMedicalParams('?record=12')).toMatchObject({ tab: 'records', record: 12 })
    expect(parseMedicalParams('?tab=nope&record=abc')).toMatchObject({ tab: 'markers', record: null })
    expect(parseMedicalParams('?marker=TSH')).toMatchObject({ tab: 'markers', marker: 'TSH' })
  })

  it('writes only what differs from the plain screen', () => {
    expect(medicalSearch({ tab: 'markers', record: null, marker: null })).toEqual({})
    expect(medicalSearch({ tab: 'records', record: 5, marker: null })).toEqual({ tab: 'records', record: 5 })
  })
})

describe('lab results around a report', () => {
  const marker = (id: string, ...history: [string, number][]): LabMarker => ({
    id, name: id, groupKey: 'g', group: 'g', unit: '', value: 0, lo: 1, hi: 5, min: 0, max: 9, decimals: 0,
    history: history.map(([dateIso, value]) => ({ dateIso, value })),
  })
  it('takes three days either way, out of range first', () => {
    const found = nearbyResults([marker('a', ['2026-03-07', 2], ['2026-03-14', 2]), marker('b', ['2026-03-13', 9])], '2026-03-10')
    expect(found.map((r) => [r.marker.id, r.dateIso, r.out])).toEqual([
      ['b', '2026-03-13', true],
      ['a', '2026-03-07', false],
    ])
  })
})

describe('the date of a report', () => {
  it('carries the year, except for this year’s rows in the list', () => {
    expect(recordDate('2024-03-10', 'ru')).toMatch(/2024$/)
    expect(recordDateShort('2026-03-10', '2026-12-01', 'en')).toBe('Mar 10')
    expect(recordDateShort('2024-03-10', '2026-12-01', 'en')).toBe('Mar 10, 2024')
  })
})

describe('the page viewer', () => {
  it('steps through its stops and holds at the ends', () => {
    expect([stepZoom(1, 1), stepZoom(1, -1), stepZoom(4, 1), stepZoom(2, -1)]).toEqual([1.5, 1, 4, 1.5])
  })
})

describe('domain names', () => {
  it('tells the markers and the reports of one section apart', () => {
    const t = (key: string) => key
    const names = { t, tOr: (key: string) => key }
    expect(domainName(names, 'labs')).toBe('app.domain.labs')
    expect(domainName(names, 'medical')).toBe('app.domain.medical')
    expect(domainName(names, 'weight')).toBe('nav.weight')
  })
})

describe('forms of the medical screen', () => {
  it('never turn a typed zero into nothing, and never open the old modal', () => {
    const offenders = Object.entries(sources).filter(([, text]) => /parseFloat\([^)]*\)\s*\|\||hrt-form-modal/.test(text))
    expect(offenders.map(([path]) => path)).toEqual([])
  })
})
