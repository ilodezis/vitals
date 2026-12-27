import { describe, expect, it } from 'vitest'
import { hasDayIntake, macroSegmentFlex, visibleMacroSegments } from './intake'

describe('nutrition day intake helpers', () => {
  it('treats a day with no meals, calories, or macros as empty', () => {
    expect(
      hasDayIntake({ mealCount: 0, calories: 0, proteinG: 0, fatG: 0, carbsG: 0 }),
    ).toBe(false)
    expect(
      visibleMacroSegments({
        proteinG: 0,
        fatG: 0,
        carbsG: 0,
        proteinPct: 0,
        fatPct: 0,
        carbsPct: 0,
      }),
    ).toEqual([])
  })

  it('shows only the single logged macro instead of three equal thirds', () => {
    const segments = visibleMacroSegments({
      proteinG: 32,
      fatG: 0,
      carbsG: 0,
      proteinPct: 100,
      fatPct: 0,
      carbsPct: 0,
    })
    expect(segments.map((s) => s.key)).toEqual(['protein'])
    expect(macroSegmentFlex(segments[0]!, segments)).toBe(100)
  })

  it('falls back to gram weights when percentages are all zero', () => {
    const input = {
      proteinG: 25,
      fatG: 0,
      carbsG: 15,
      proteinPct: 0,
      fatPct: 0,
      carbsPct: 0,
    }
    expect(hasDayIntake({ mealCount: 1, calories: 0, ...input })).toBe(true)
    const segments = visibleMacroSegments(input)
    expect(segments.map((s) => s.key)).toEqual(['protein', 'carbs'])
    expect(segments.map((s) => macroSegmentFlex(s, segments))).toEqual([25, 15])
  })

  it('omits zero-percent macros on mixed days', () => {
    const segments = visibleMacroSegments({
      proteinG: 40,
      fatG: 10,
      carbsG: 0,
      proteinPct: 64,
      fatPct: 36,
      carbsPct: 0,
    })
    expect(segments.map((s) => s.key)).toEqual(['protein', 'fat'])
    expect(segments.map((s) => macroSegmentFlex(s, segments))).toEqual([64, 36])
  })
})
