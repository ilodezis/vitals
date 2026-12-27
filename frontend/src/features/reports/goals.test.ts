import { describe, expect, it } from 'vitest'
import { goalDisplay } from './goals'

describe('goalDisplay', () => {
  it('hides progress bar and countdown for paused weight-loss goals', () => {
    expect(goalDisplay({ paused: true, pct: 64, daysLeft: 18 })).toEqual({
      paused: true,
      pct: null,
      daysLeft: null,
    })
  })

  it('clamps active goal progress and preserves countdown', () => {
    expect(goalDisplay({ paused: false, pct: 120, daysLeft: 9 })).toEqual({
      paused: false,
      pct: 100,
      daysLeft: 9,
    })
    expect(goalDisplay({ pct: -5, daysLeft: 4 })).toEqual({
      paused: false,
      pct: 0,
      daysLeft: 4,
    })
  })
})
