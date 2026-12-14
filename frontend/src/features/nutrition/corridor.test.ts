import { describe, expect, it } from 'vitest'
import { compareWithPreviousSameProgram } from '@/features/workouts/compare'
import { classifyCorridor, corridorGeometry } from './corridor'

describe('nutrition corridor classification and geometry', () => {
  it('classifies empty, below, inside, above, and matching equal bounds', () => {
    expect(classifyCorridor(0, 1600, 2000)).toBe('empty')
    expect(classifyCorridor(1400, 1600, 2000)).toBe('below')
    expect(classifyCorridor(1600, 1600, 2000)).toBe('inside')
    expect(classifyCorridor(1850, 1600, 2000)).toBe('inside')
    expect(classifyCorridor(2000, 1600, 2000)).toBe('inside')
    expect(classifyCorridor(2250, 1600, 2000)).toBe('above')

    // Equal min and max bounds
    expect(classifyCorridor(1800, 1800, 1800)).toBe('inside')
    expect(classifyCorridor(1799, 1800, 1800)).toBe('below')
    expect(classifyCorridor(1801, 1800, 1800)).toBe('above')
  })

  it('computes distinct top/bottom y coordinates clamped within chart height', () => {
    const g = corridorGeometry(1500, 2000, 2500, 44)
    expect(g.yTop).toBeLessThan(g.yBottom)
    expect(g.yTop).toBeGreaterThanOrEqual(0)
    expect(g.yBottom).toBeLessThanOrEqual(44)
    expect(g.height).toBeCloseTo(g.yBottom - g.yTop, 4)

    const equal = corridorGeometry(1800, 1800, 2500, 44)
    expect(equal.yTop).toBe(equal.yBottom)
    expect(equal.height).toBeGreaterThanOrEqual(2)
  })
})

describe('workouts same-program comparison', () => {
  const wk = (date: string, program: string | null, duration_min: number | null, exCount: number) => ({
    date,
    program,
    duration_min,
    exercises: Array.from({ length: exCount }, (_, i) => ({ title: `Ex ${i}` })),
  })

  it('returns comparison only when a previous session shares the same non-empty program', () => {
    const res = compareWithPreviousSameProgram([
      wk('2026-12-12', 'Upper A', 55, 6),
      wk('2026-12-10', 'Lower B', 45, 5),
      wk('2026-12-06', ' upper a ', 50, 5),
    ])
    expect(res).toEqual({
      previousDate: '2026-12-06',
      program: 'Upper A',
      durationDeltaMin: 5,
      exerciseCountDelta: 1,
    })
  })

  it('returns null when program is missing, unique, or history has fewer than 2 entries', () => {
    expect(compareWithPreviousSameProgram([])).toBeNull()
    expect(compareWithPreviousSameProgram([wk('2026-12-12', 'Upper A', 55, 6)])).toBeNull()
    expect(compareWithPreviousSameProgram([wk('2026-12-12', null, 55, 6), wk('2026-12-10', null, 50, 6)])).toBeNull()
    expect(
      compareWithPreviousSameProgram([
        wk('2026-12-12', 'Upper A', 55, 6),
        wk('2026-12-10', 'Lower B', 50, 6),
      ]),
    ).toBeNull()
  })
})
