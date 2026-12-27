import type { components } from '@/api/schema'

export type NightListItem = components['schemas']['NightListItem']
export type SleepCorridor = components['schemas']['Corridor']

/** Sort nights oldest-first for left-to-right chart display. */
export function sortNightsChronological(nights: readonly NightListItem[]): NightListItem[] {
  return nights.slice().sort((a, b) => a.date.localeCompare(b.date))
}

/** True when a night's sleep score sits strictly below the personal corridor lower bound. */
export function isScoreBelowNorm(score: number | null | undefined, norm: SleepCorridor | null | undefined): boolean {
  if (score == null || norm == null) return false
  return score < norm.lo
}

/** Clamp a 0..100 sleep score to a percentage height for a zero-baseline bar chart. */
export function scoreBarPercent(score: number | null | undefined): number {
  if (score == null || !Number.isFinite(score)) return 0
  return Math.max(0, Math.min(100, score))
}

/** Move selected date along the chronological nights array on ArrowLeft / ArrowRight. */
export function stepSelectedNight(
  ordered: readonly NightListItem[],
  currentDate: string | null,
  direction: -1 | 1,
): string | null {
  if (ordered.length === 0) return null
  const idx = currentDate ? ordered.findIndex((n) => n.date === currentDate) : ordered.length - 1
  const base = idx === -1 ? ordered.length - 1 : idx
  const next = Math.max(0, Math.min(ordered.length - 1, base + direction))
  return ordered[next]?.date ?? null
}

/** Resolve selected night (defaulting to the newest night in the chronological slice). */
export function pickSelectedNight(
  ordered: readonly NightListItem[],
  selectedDate: string | null,
): NightListItem | null {
  if (ordered.length === 0) return null
  if (selectedDate) {
    const match = ordered.find((n) => n.date === selectedDate)
    if (match) return match
  }
  return ordered[ordered.length - 1] ?? null
}

/** Awake seconds rounded to whole minutes (null when absent). */
export function awakeMinutesOf(awakeSeconds: number | null | undefined): number | null {
  if (awakeSeconds == null || !Number.isFinite(awakeSeconds)) return null
  return Math.round(awakeSeconds / 60)
}
