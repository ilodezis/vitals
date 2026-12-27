import type { MilestoneItem } from './types'

/** Display flags for a milestone card: paused goals hide progress bar and countdown. */
export function goalDisplay(g: Pick<MilestoneItem, 'paused' | 'pct' | 'daysLeft'>): {
  paused: boolean
  pct: number | null
  daysLeft: number | null
} {
  if (g.paused === true) {
    return { paused: true, pct: null, daysLeft: null }
  }
  return {
    paused: false,
    pct: g.pct != null ? Math.min(Math.max(g.pct, 0), 100) : null,
    daysLeft: g.daysLeft ?? null,
  }
}
