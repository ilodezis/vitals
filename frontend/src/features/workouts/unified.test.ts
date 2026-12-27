import { describe, expect, it } from 'vitest'
import { isWorkoutGapLong, mergeWorkoutLog, workingWeightOf, type ActivityItem, type HevyWorkoutItem } from './unified'

const workout = (id: string, date: string, title: string, startTime: string | null = null): HevyWorkoutItem => ({
  id,
  date,
  title,
  start_time: startTime,
  exercises: [],
  working_sets: 0,
})

const activity = (id: string, startTime: string, name: string): ActivityItem => ({
  id,
  name,
  activity_type: 'walking',
  start_time: startTime,
  duration_seconds: 1800,
  hr_zones: [],
  splits: [],
})

describe('workouts unified helpers', () => {
  it('flags workout gaps strictly above 14 days', () => {
    expect(isWorkoutGapLong(null)).toBe(false)
    expect(isWorkoutGapLong(0)).toBe(false)
    expect(isWorkoutGapLong(14)).toBe(false)
    expect(isWorkoutGapLong(15)).toBe(true)
  })

  it('derives latest working weight and progression direction', () => {
    expect(
      workingWeightOf({
        progression_verdict: 'advance',
        working_weight_series: [{ date: '2026-10-01', weight_kg: 60, sets: 3 }],
      }),
    ).toEqual({ lastKg: 60, direction: 'up' })

    expect(
      workingWeightOf({
        progression_verdict: 'deload',
        working_weight_series: [{ date: '2026-10-01', weight_kg: 50, sets: 3 }],
      }),
    ).toEqual({ lastKg: 50, direction: 'down' })

    expect(
      workingWeightOf({
        progression_verdict: null,
        working_weight_series: [
          { date: '2026-10-01', weight_kg: 40, sets: 3 },
          { date: '2026-10-08', weight_kg: 42.5, sets: 3 },
        ],
      }),
    ).toEqual({ lastKg: 42.5, direction: 'up' })

    expect(
      workingWeightOf({
        progression_verdict: null,
        working_weight_series: [],
      }),
    ).toEqual({ lastKg: null, direction: 'none' })
  })

  it('merges Hevy workouts and unmatched Garmin activities newest-first', () => {
    const merged = mergeWorkoutLog(
      [
        workout('w1', '2026-10-02', 'Upper A'),
        workout('w2', '2026-10-05', 'Lower B', '2026-10-05T07:30:00'),
      ],
      [
        activity('a1', '2026-10-06T09:00:00', 'Walk'),
        activity('a_eve', '2026-10-05T18:00:00', 'Evening Run'),
        activity('a2', '2026-10-03T18:10:00', 'Run'),
      ],
    )
    expect(merged.map((e) => (e.kind === 'hevy' ? e.workout.id : e.activity.id))).toEqual(['a1', 'a_eve', 'w2', 'a2', 'w1'])
  })
})
