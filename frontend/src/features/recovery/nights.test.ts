import { describe, expect, it } from 'vitest'
import {
  awakeMinutesOf,
  isScoreBelowNorm,
  pickSelectedNight,
  scoreBarPercent,
  sortNightsChronological,
  stepSelectedNight,
  type NightListItem,
} from './nights'

const night = (date: string, score: number | null, awakeSeconds: number | null = null): NightListItem => ({
  date,
  score,
  awake_seconds: awakeSeconds,
})

describe('nights chart helpers', () => {
  it('orders nights oldest left to newest right', () => {
    const ordered = sortNightsChronological([night('2026-10-03', 82), night('2026-10-01', 64), night('2026-10-02', 75)])
    expect(ordered.map((n) => n.date)).toEqual(['2026-10-01', '2026-10-02', '2026-10-03'])
  })

  it('flags scores strictly below the personal norm floor', () => {
    const norm = { lo: 72, hi: 88 }
    expect(isScoreBelowNorm(71, norm)).toBe(true)
    expect(isScoreBelowNorm(72, norm)).toBe(false)
    expect(isScoreBelowNorm(85, norm)).toBe(false)
    expect(isScoreBelowNorm(null, norm)).toBe(false)
    expect(isScoreBelowNorm(55, null)).toBe(false)
  })

  it('scales bar heights from a zero baseline and clamps to 0..100', () => {
    expect(scoreBarPercent(null)).toBe(0)
    expect(scoreBarPercent(-5)).toBe(0)
    expect(scoreBarPercent(64)).toBe(64)
    expect(scoreBarPercent(112)).toBe(100)
  })

  it('steps selection with ArrowLeft / ArrowRight bounds and defaults to newest night', () => {
    const ordered = [night('2026-10-01', 60), night('2026-10-02', 74), night('2026-10-03', 83)]
    expect(pickSelectedNight(ordered, null)?.date).toBe('2026-10-03')
    expect(stepSelectedNight(ordered, '2026-10-03', -1)).toBe('2026-10-02')
    expect(stepSelectedNight(ordered, '2026-10-01', -1)).toBe('2026-10-01')
    expect(stepSelectedNight(ordered, '2026-10-02', 1)).toBe('2026-10-03')
    expect(stepSelectedNight(ordered, '2026-10-03', 1)).toBe('2026-10-03')
    expect(stepSelectedNight([], null, 1)).toBeNull()
  })

  it('converts awake seconds to rounded minutes', () => {
    expect(awakeMinutesOf(null)).toBeNull()
    expect(awakeMinutesOf(150)).toBe(3)
    expect(awakeMinutesOf(1800)).toBe(30)
  })
})
