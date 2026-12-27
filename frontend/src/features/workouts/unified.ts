import type { components } from '@/api/schema'

export type HevyWorkoutItem = components['schemas']['HevyWorkoutItem']
export type ActivityItem = components['schemas']['ActivityItem']
export type ExerciseCatalogItem = components['schemas']['ExerciseCatalogItem']

export const STALE_WORKOUT_DAYS = 14

export type UnifiedLogEntry =
  | { kind: 'hevy'; sortKey: string; workout: HevyWorkoutItem }
  | { kind: 'garmin'; sortKey: string; activity: ActivityItem }

export interface WorkingWeightSummary {
  lastKg: number | null
  direction: 'up' | 'down' | 'flat' | 'none'
}

export function isWorkoutGapLong(daysSince: number | null | undefined): boolean {
  return daysSince != null && daysSince > STALE_WORKOUT_DAYS
}

/** Latest working weight and progression direction for an exercise catalog row. */
export function workingWeightOf(item: Pick<ExerciseCatalogItem, 'working_weight_series' | 'progression_verdict'>): WorkingWeightSummary {
  const pts = item.working_weight_series ?? []
  const last = pts.length > 0 ? pts[pts.length - 1] : undefined
  const lastKg = last?.weight_kg ?? null

  if (item.progression_verdict === 'advance') return { lastKg, direction: 'up' }
  if (item.progression_verdict === 'deload') return { lastKg, direction: 'down' }
  if (item.progression_verdict === 'hold') return { lastKg, direction: 'flat' }

  if (pts.length >= 2) {
    const prev = pts[pts.length - 2]
    if (prev && last) {
      if (last.weight_kg > prev.weight_kg) return { lastKg, direction: 'up' }
      if (last.weight_kg < prev.weight_kg) return { lastKg, direction: 'down' }
      return { lastKg, direction: 'flat' }
    }
  }
  return { lastKg, direction: 'none' }
}

function workoutSortKey(w: HevyWorkoutItem): string {
  const st = w.start_time?.trim()
  if (!st) return `${w.date}T23:59:59`
  const norm = st.replace(' ', 'T')
  return norm.includes('T') ? norm : `${w.date}T${norm}`
}

/** Merge Hevy workouts and unmatched Garmin activities into one newest-first timeline. */
export function mergeWorkoutLog(
  workouts: readonly HevyWorkoutItem[],
  activities: readonly ActivityItem[],
): UnifiedLogEntry[] {
  const entries: UnifiedLogEntry[] = []
  for (const w of workouts) {
    entries.push({ kind: 'hevy', sortKey: workoutSortKey(w), workout: w })
  }
  for (const a of activities) {
    entries.push({ kind: 'garmin', sortKey: a.start_time.replace(' ', 'T'), activity: a })
  }
  return entries.sort((a, b) => b.sortKey.localeCompare(a.sortKey))
}
