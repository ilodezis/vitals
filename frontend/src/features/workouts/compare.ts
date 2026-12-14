export interface WorkoutSummaryShape {
  date: string
  program?: string | null
  duration_min?: number | null
  exercises: readonly unknown[]
}

export interface SameProgramComparison {
  previousDate: string
  program: string
  durationDeltaMin: number | null
  exerciseCountDelta: number
}

const normalizeProgram = (raw: string | null | undefined): string => (raw ?? '').trim().toLowerCase()

/** Compares the latest workout against the most recent earlier session with the exact same named program. */
export function compareWithPreviousSameProgram(
  workouts: readonly WorkoutSummaryShape[],
): SameProgramComparison | null {
  if (workouts.length < 2) return null
  const latest = workouts[0]
  if (!latest) return null
  const prog = normalizeProgram(latest.program)
  if (prog === '') return null

  const prev = workouts.slice(1).find((w) => normalizeProgram(w.program) === prog)
  if (!prev) return null

  const durationDeltaMin =
    latest.duration_min != null && prev.duration_min != null
      ? latest.duration_min - prev.duration_min
      : null

  return {
    previousDate: prev.date,
    program: (latest.program ?? '').trim(),
    durationDeltaMin,
    exerciseCountDelta: latest.exercises.length - prev.exercises.length,
  }
}
