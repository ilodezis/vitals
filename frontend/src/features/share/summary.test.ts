import { describe, expect, it } from 'vitest'
import { buildShareSummary } from './summary'

describe('buildShareSummary', () => {
  const domainLabel = (d: string) => ({ weight: 'Вес', labs: 'Анализы', glp1: 'GLP-1', supplements: 'Добавки' }[d] ?? d)

  it('summarizes a preset with enabled sections, period text, and expiry', () => {
    const s = buildShareSummary({
      selectedDomains: ['weight', 'labs'],
      availableDomains: ['weight', 'labs', 'supplements'],
      period: '90',
      customStart: '',
      customEnd: '',
      expiresDays: 14,
      labsFlaggedOnly: true,
      domainLabel,
    })
    expect(s).toEqual({
      activeDomains: ['weight', 'labs'],
      domainNames: ['Вес', 'Анализы'],
      includeLabsFlaggedNote: true,
      periodKind: 'days',
      periodDays: '90',
      customStart: '',
      customEnd: '',
      expiresDays: 14,
      canSubmit: true,
    })
  })

  it('filters out disabled modules from activeDomains even when present in a preset', () => {
    const s = buildShareSummary({
      selectedDomains: ['weight', 'glp1', 'supplements'],
      availableDomains: ['weight', 'supplements'],
      period: '30',
      customStart: '',
      customEnd: '',
      expiresDays: 30,
      labsFlaggedOnly: false,
      domainLabel,
    })
    expect(s.activeDomains).toEqual(['weight', 'supplements'])
    expect(s.domainNames).toEqual(['Вес', 'Добавки'])
    expect(s.includeLabsFlaggedNote).toBe(false)
    expect(s.expiresDays).toBe(30)
  })

  it('tracks custom dates and marks empty section selections unsubmittable', () => {
    const custom = buildShareSummary({
      selectedDomains: ['labs'],
      availableDomains: ['labs'],
      period: 'custom',
      customStart: '2026-10-01',
      customEnd: '2026-12-14',
      expiresDays: 7,
      labsFlaggedOnly: false,
      domainLabel,
    })
    expect(custom.periodKind).toBe('custom')
    expect(custom.customStart).toBe('2026-10-01')
    expect(custom.customEnd).toBe('2026-12-14')
    expect(custom.canSubmit).toBe(true)

    const empty = buildShareSummary({
      selectedDomains: [],
      availableDomains: ['weight', 'labs'],
      period: 'all',
      customStart: '',
      customEnd: '',
      expiresDays: 14,
      labsFlaggedOnly: false,
      domainLabel,
    })
    expect(empty.activeDomains).toEqual([])
    expect(empty.canSubmit).toBe(false)
  })
})
