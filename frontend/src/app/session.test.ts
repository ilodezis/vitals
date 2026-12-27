import { describe, expect, it } from 'vitest'
import { freshOwnerTodayIso, freshTodayIso, isBeforeDayEnd, normalizeDayEnd } from './session'

describe('freshTodayIso', () => {
  const morning = new Date(2026, 10, 29, 8, 5)

  it('takes the server date when it is current', () => {
    expect(freshTodayIso('2026-11-29', morning)).toBe('2026-11-29')
  })

  it('never files a new entry on yesterday from a stale overnight cache', () => {
    expect(freshTodayIso('2026-11-28', morning)).toBe('2026-11-29')
  })

  it('keeps the server date when the device calendar is behind it', () => {
    expect(freshTodayIso('2026-11-30', morning)).toBe('2026-11-30')
  })

  it('falls back to the device calendar without a server date', () => {
    expect(freshTodayIso(undefined, morning)).toBe('2026-11-29')
  })
})

describe('freshOwnerTodayIso', () => {
  it('normalizes and clamps day_end to at most 06:00', () => {
    expect(normalizeDayEnd(undefined)).toBe('05:00')
    expect(normalizeDayEnd('03:00')).toBe('03:00')
    expect(normalizeDayEnd('08:30')).toBe('06:00')
    expect(normalizeDayEnd('invalid')).toBe('05:00')
  })

  it('shifts back one day before default 05:00 cutoff and flips at 05:00', () => {
    expect(freshOwnerTodayIso(undefined, '05:00', new Date(2026, 10, 28, 23, 59))).toBe('2026-11-28')
    expect(freshOwnerTodayIso('2026-11-28', '05:00', new Date(2026, 10, 29, 0, 1))).toBe('2026-11-28')
    expect(freshOwnerTodayIso('2026-11-28', '05:00', new Date(2026, 10, 29, 4, 59))).toBe('2026-11-28')
    expect(freshOwnerTodayIso('2026-11-28', '05:00', new Date(2026, 10, 29, 5, 0))).toBe('2026-11-29')
    expect(freshOwnerTodayIso('2026-11-29', '05:00', new Date(2026, 10, 29, 5, 1))).toBe('2026-11-29')
  })

  it('supports non-default day_end and clamped values above 06:00', () => {
    expect(isBeforeDayEnd('03:00', new Date(2026, 10, 29, 2, 59))).toBe(true)
    expect(isBeforeDayEnd('03:00', new Date(2026, 10, 29, 3, 0))).toBe(false)
    expect(freshOwnerTodayIso(undefined, '03:00', new Date(2026, 10, 29, 2, 59))).toBe('2026-11-28')
    expect(freshOwnerTodayIso(undefined, '03:00', new Date(2026, 10, 29, 3, 0))).toBe('2026-11-29')
    expect(freshOwnerTodayIso(undefined, '09:00', new Date(2026, 10, 29, 5, 59))).toBe('2026-11-28')
    expect(freshOwnerTodayIso(undefined, '09:00', new Date(2026, 10, 29, 6, 0))).toBe('2026-11-29')
  })
})
