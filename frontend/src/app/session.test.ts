import { describe, expect, it } from 'vitest'
import { freshTodayIso } from './session'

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
