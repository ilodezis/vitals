export interface MacroSegment {
  key: 'protein' | 'fat' | 'carbs'
  tone: 'good' | 'violet' | 'cool'
  grams: number
  pct: number
}

export interface DayIntakeInput {
  mealCount: number
  calories: number
  proteinG: number
  fatG: number
  carbsG: number
  proteinPct: number
  fatPct: number
  carbsPct: number
}

/** True when the day has a logged meal or any positive calorie/macro total. */
export function hasDayIntake(
  input: Pick<DayIntakeInput, 'mealCount' | 'calories' | 'proteinG' | 'fatG' | 'carbsG'>,
): boolean {
  return (
    input.mealCount > 0 ||
    input.calories > 0 ||
    input.proteinG > 0 ||
    input.fatG > 0 ||
    input.carbsG > 0
  )
}

/** Only macros with a positive share (or grams when percentages are all zero) render a bar segment. */
export function visibleMacroSegments(
  input: Pick<DayIntakeInput, 'proteinG' | 'fatG' | 'carbsG' | 'proteinPct' | 'fatPct' | 'carbsPct'>,
): MacroSegment[] {
  const all: MacroSegment[] = [
    { key: 'protein', tone: 'good', grams: input.proteinG, pct: input.proteinPct },
    { key: 'fat', tone: 'violet', grams: input.fatG, pct: input.fatPct },
    { key: 'carbs', tone: 'cool', grams: input.carbsG, pct: input.carbsPct },
  ]
  const hasPct = all.some((s) => s.pct > 0)
  return all.filter((s) => (hasPct ? s.pct > 0 : s.grams > 0))
}

/** Flex weight for a visible segment: calorie percentage when present, otherwise grams. */
export function macroSegmentFlex(segment: MacroSegment, all: readonly MacroSegment[]): number {
  return all.some((s) => s.pct > 0) ? segment.pct : segment.grams
}
