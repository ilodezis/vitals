import { describe, expect, it } from 'vitest'
import { sampleTodayView } from '@/fixtures/todayView'
import {
  corridorStatus,
  forecastPhrase,
  goalProgress,
  groupAttention,
  isEmptyToday,
  metricBarTone,
  partitionAttention,
  pickTodayHeadline,
  splitNarrative,
  todayHeadline,
  weightTrendTone,
} from './derive'

describe('holding the weight', () => {
  const phase = { mode: 'maintain' as const, min_kg: 70, max_kg: 71, average_kg: 70.5, status: 'in' as const }

  it('leads with recovery instead of the scale', () => {
    expect(pickTodayHeadline(sampleTodayView())).toMatchObject({ key: 'weight' })
    expect(pickTodayHeadline(sampleTodayView({ phase }))).toMatchObject({ key: 'hrv_avg' })
  })

  it('passes over a change of nothing', () => {
    const row = { domain_key: 'garmin' as const, lo: null, hi: null, tone: '' as const }
    const still = { ...row, key: 'sleep_score' as const, before: 84, after: 84 }
    const moved = { ...row, key: 'body_battery_high' as const, before: 70, after: 74 }
    expect(pickTodayHeadline(sampleTodayView({ phase, changes: [still, moved] }))).toMatchObject({ key: 'body_battery_high' })
    expect(pickTodayHeadline(sampleTodayView({ phase, changes: [still] }))).toEqual({ kind: 'neutral' })
  })

  it('still says something when the scale is all there is', () => {
    const changes = sampleTodayView().changes.filter((c) => c.key === 'weight')
    expect(pickTodayHeadline(sampleTodayView({ phase, changes }))).toMatchObject({ key: 'weight' })
  })
})

describe('splitNarrative', () => {
  it('sets the first sentence apart from the rest', () => {
    expect(splitNarrative('Вес 86,1 и уходит на 0,6 в неделю. Сон 82, но HRV ниже нормы.')).toEqual({
      lead: 'Вес 86,1 и уходит на 0,6 в неделю.',
      note: 'Сон 82, но HRV ниже нормы.',
    })
  })

  it('keeps a one-sentence line whole', () => {
    expect(splitNarrative('Вес 86.1 кг, тренд −0.6 кг/нед, сон 82, HRV 46.')).toEqual({
      lead: 'Вес 86.1 кг, тренд −0.6 кг/нед, сон 82, HRV 46.',
      note: '',
    })
  })

  it('does not break a sentence at a decimal point', () => {
    expect(splitNarrative('Weight is 86.1 and trending down. Sleep was 82.')).toEqual({
      lead: 'Weight is 86.1 and trending down.',
      note: 'Sleep was 82.',
    })
  })

  it('carries everything after the first sentence, across paragraphs', () => {
    expect(splitNarrative('Первое.\n\nВторое! Третье?')).toEqual({ lead: 'Первое.', note: 'Второе! Третье?' })
  })

  it('has nothing to say about nothing', () => {
    expect(splitNarrative('')).toEqual({ lead: '', note: '' })
    expect(splitNarrative('   ')).toEqual({ lead: '', note: '' })
  })
})

describe('goalProgress', () => {
  it('is the distance covered from where he started', () => {
    expect(goalProgress({ start_kg: 100, current_kg: 94, target_kg: 85 })).toEqual({ done: 6, total: 15, pct: 40 })
  })

  it('never leaves the bar', () => {
    expect(goalProgress({ start_kg: 100, current_kg: 101, target_kg: 85 }).pct).toBe(0)
    expect(goalProgress({ start_kg: 100, current_kg: 80, target_kg: 85 }).pct).toBe(100)
  })

  it('has no progress toward a goal that is not below the start', () => {
    expect(goalProgress({ start_kg: 80, current_kg: 80, target_kg: 85 })).toEqual({ done: 0, total: -5, pct: 0 })
  })
})

describe('corridorStatus', () => {
  const corridor = { lo: 50, hi: 58 }

  it('says where a value sits against its range', () => {
    expect(corridorStatus(46, corridor)).toBe('below')
    expect(corridorStatus(54, corridor)).toBe('in')
    expect(corridorStatus(50, corridor)).toBe('in')
    expect(corridorStatus(58, corridor)).toBe('in')
    expect(corridorStatus(61, corridor)).toBe('above')
  })

  it('says nothing without a value or a range', () => {
    expect(corridorStatus(null, corridor)).toBeNull()
    expect(corridorStatus(54, null)).toBeNull()
  })
})

describe('forecastPhrase', () => {
  const date = '2026-12-10'

  it('names how far ahead of the deadline it lands', () => {
    expect(forecastPhrase({ date, days_ahead: 17 })).toEqual({ key: 'app.today.forecast_early', days: 17 })
  })

  it('names how far behind it lands', () => {
    expect(forecastPhrase({ date, days_ahead: -4 })).toEqual({ key: 'app.today.forecast_late', days: 4 })
  })

  it('says so when it lands on the day', () => {
    expect(forecastPhrase({ date, days_ahead: 0 })).toEqual({ key: 'app.today.forecast_on_time', days: 0 })
  })

  it('gives just the date when there is no deadline to measure against', () => {
    expect(forecastPhrase({ date, days_ahead: null })).toEqual({ key: 'app.today.forecast', days: 0 })
  })
})

describe('pickTodayHeadline', () => {
  it('picks weight change (after - before) when narrative_source is computed', () => {
    const view = sampleTodayView({
      narrative_source: 'computed',
      changes: [
        { key: 'hrv_avg', domain_key: 'garmin', before: 53.8, after: 47.5, lo: 50, hi: 58, tone: 'bad' },
        { key: 'weight', domain_key: 'weight', before: 87.0, after: 86.2, lo: null, hi: null, tone: 'good' },
      ],
    })
    const h = pickTodayHeadline(view)
    expect(h).toEqual({
      kind: 'change',
      key: 'weight',
      domainKey: 'weight',
      before: 87.0,
      after: 86.2,
      delta: -0.8,
      tone: 'good',
    })
  })

  it('falls back to first available change when weight is missing, and neutral when changes is empty', () => {
    const noWeight = sampleTodayView({
      narrative_source: 'computed',
      changes: [{ key: 'hrv_avg', domain_key: 'garmin', before: 50, after: 55.2, lo: 48, hi: 60, tone: 'good' }],
    })
    expect(pickTodayHeadline(noWeight)).toMatchObject({ kind: 'change', key: 'hrv_avg', delta: 5.2 })

    const noChanges = sampleTodayView({ narrative_source: 'computed', changes: [] })
    expect(pickTodayHeadline(noChanges)).toEqual({ kind: 'neutral' })
  })

  it('preserves author text for digest narratives', () => {
    const digest = sampleTodayView({
      narrative_source: 'digest',
      narrative: 'Неделя прошла ровно. Сон стабилизировался и шаги выросли.',
    })
    expect(pickTodayHeadline(digest)).toEqual({
      kind: 'digest',
      lead: 'Неделя прошла ровно.',
      note: 'Сон стабилизировался и шаги выросли.',
    })
  })
})

describe('partitionAttention', () => {
  it('surfaces block even when 4th in an 8-item list, keeps distinct warns visible, and separates info items', () => {
    const items = [
      { severity: 'info' as const, message: 'Инфо 1', domain: 'garmin' },
      { severity: 'warn' as const, message: 'Витамин D ниже референса', domain: 'labs' },
      { severity: 'info' as const, message: 'Инфо 2', domain: 'weight' },
      { severity: 'block' as const, message: 'Критический сбой дозы', domain: 'glp1' },
      { severity: 'note' as const, message: 'Наблюдение по сну', domain: 'garmin' },
      { severity: 'warn' as const, message: 'Витамин B12 ниже референса', domain: 'labs' },
      { severity: 'info' as const, message: 'Инфо 3', domain: 'labs' },
      { severity: 'info' as const, message: 'Инфо 4', domain: null },
    ]
    const p = partitionAttention(items)
    expect(p.blocks.map((x) => x.message)).toEqual(['Критический сбой дозы'])
    // Distinct warnings with overlapping words ("ниже референса") must NOT be merged.
    expect(p.warns.map((x) => x.message)).toEqual([
      'Витамин D ниже референса',
      'Витамин B12 ниже референса',
    ])
    expect(p.info).toHaveLength(5)
  })
})

describe('isEmptyToday', () => {
  it('returns true for a fresh empty database and false when weight history exists', () => {
    const empty = sampleTodayView({
      sync: [],
      figures: [
        { key: 'weight', value: null, trend: null, baseline: null, corridor: null, sleep_seconds: null, gained: null, series: [] },
        { key: 'sleep_score', value: null, trend: null, baseline: null, corridor: null, sleep_seconds: null, gained: null, series: [] },
      ],
      changes: [],
      feed: [],
      goal: null,
      latest_weight: null,
    })
    expect(isEmptyToday(empty)).toBe(true)

    const weightOnlyHistory = {
      ...empty,
      latest_weight: { kg: 86.1, date: '2026-09-20' },
    }
    expect(isEmptyToday(weightOnlyHistory)).toBe(false)
  })
})

describe('weightTrendTone', () => {
  it('colors loss good in goal mode and stays neutral on flat or positive trend', () => {
    expect(weightTrendTone(null, -0.4)).toBe('good')
    expect(weightTrendTone(null, 0.02)).toBeUndefined()
    expect(weightTrendTone(null, 0.4)).toBeUndefined()
    expect(weightTrendTone(null, null)).toBeUndefined()
  })

  it('uses corridor status in maintain mode regardless of delta sign', () => {
    expect(weightTrendTone({ status: 'in' }, -0.5)).toBeUndefined()
    expect(weightTrendTone({ status: 'in' }, 0.5)).toBeUndefined()
    expect(weightTrendTone({ status: 'above' }, -0.2)).toBe('bad')
    expect(weightTrendTone({ status: 'below' }, 0.2)).toBe('bad')
    expect(weightTrendTone({ status: null }, -0.5)).toBeUndefined()
  })
})

describe('todayHeadline, metricBarTone, and groupAttention', () => {
  it('returns none for empty computed narrative and preserves digest/computed text', () => {
    expect(todayHeadline({ narrative: '', narrative_source: 'computed' })).toEqual({ kind: 'none' })
    expect(todayHeadline({ narrative: '   ', narrative_source: 'computed' })).toEqual({ kind: 'none' })
    expect(todayHeadline({ narrative: 'HRV below range.', narrative_source: 'computed' })).toEqual({
      kind: 'computed',
      text: 'HRV below range.',
    })
    expect(todayHeadline({ narrative: 'Lead. Details.', narrative_source: 'digest' })).toEqual({
      kind: 'digest',
      lead: 'Lead.',
      note: 'Details.',
    })
  })

  it('colors bars inversely for resting HR and stress vs sleep/HRV', () => {
    expect(metricBarTone('hrv_avg', 44, { lo: 50, hi: 60 })).toBe('bad')
    expect(metricBarTone('hrv_avg', 64, { lo: 50, hi: 60 })).toBe('good')
    expect(metricBarTone('resting_hr', 62, { lo: 50, hi: 58 })).toBe('bad')
    expect(metricBarTone('resting_hr', 47, { lo: 50, hi: 58 })).toBe('good')
    expect(metricBarTone('avg_stress', 30, { lo: 20, hi: 40 })).toBe('')
  })

  it('groups alerts sharing severity, domain, and alert_key while keeping distinct items separate', () => {
    const groups = groupAttention([
      { severity: 'warn', domain: 'labs', alert_key: 'labs.out_of_range', message: 'A out' },
      { severity: 'warn', domain: 'labs', alert_key: 'labs.out_of_range', message: 'B out' },
      { severity: 'warn', domain: 'labs', alert_key: 'labs.retest', message: 'C retest' },
      { severity: 'warn', domain: 'garmin', message: 'Distinct notice' },
    ])
    expect(groups).toHaveLength(3)
    expect(groups[0]?.items).toHaveLength(2)
    expect(groups[1]?.items).toHaveLength(1)
    expect(groups[2]?.items).toHaveLength(1)
  })
})
