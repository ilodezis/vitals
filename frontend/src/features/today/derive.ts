import type { AttentionItem, Corridor, Goal, GoalForecast, TodayPhase, TodayView, WeekChange } from './types'

// A sentence ends at ".", "!", "?" or "…" followed by whitespace. A decimal point is followed by
// a digit and never by whitespace, so "86.1" stays in one piece.
const SENTENCE_END = /(?<=[.!?…])\s+/

/** The first sentence of the narrative and everything after it: the first is set in the
 *  headline's own colour, the rest a step quieter. */
export function splitNarrative(text: string): { lead: string; note: string } {
  const [lead = '', ...rest] = text.trim().split(SENTENCE_END)
  return { lead, note: rest.join(' ') }
}

export type TodayHeadline =
  | { kind: 'digest'; lead: string; note: string }
  | {
      kind: 'change'
      key: WeekChange['key']
      domainKey: string
      before: number
      after: number
      delta: number
      tone: string
    }
  | { kind: 'neutral' }

/** Pick the headline for Today: preserve authored digest text when present, or highlight one
 *  weekly-average observation (`after - before`) instead of enumerating all numbers. While the
 *  weight is held, it is the last thing to lead with. */
export function pickTodayHeadline(
  view: Pick<TodayView, 'narrative' | 'narrative_source' | 'changes'> & Partial<Pick<TodayView, 'phase'>>,
): TodayHeadline {
  if (view.narrative_source === 'digest' && view.narrative.trim() !== '') {
    const { lead, note } = splitNarrative(view.narrative)
    return { kind: 'digest', lead, note }
  }
  const weightRow = view.changes.find((c) => c.key === 'weight')
  const holding = view.phase !== null && view.phase !== undefined
  const picked = holding ? pickRecoveryChange(view.changes) : (weightRow ?? view.changes[0])
  if (picked !== undefined) {
    return {
      kind: 'change',
      key: picked.key,
      domainKey: picked.domain_key,
      before: picked.before,
      after: picked.after,
      delta: Math.round((picked.after - picked.before) * 1000) / 1000,
      tone: picked.tone,
    }
  }
  return { kind: 'neutral' }
}

/** The change worth leading with while the weight is held: one past its usual noise, else any that
 *  moved at all. The scale only when nothing else was measured. */
function pickRecoveryChange(changes: readonly WeekChange[]): WeekChange | undefined {
  const others = changes.filter((c) => c.key !== 'weight')
  if (others.length === 0) return changes[0]
  return others.find((c) => c.tone !== '') ?? others.find((c) => Math.abs(c.after - c.before) >= 0.05)
}

export interface AttentionPartition {
  blocks: AttentionItem[]
  warns: AttentionItem[]
  info: AttentionItem[]
}

const DOMAIN_ORDER = ['weight', 'glp1', 'hrt', 'labs', 'garmin', 'hevy', 'nutrition', 'supplements', 'skincare', 'environment']

function sortByDomain(items: readonly AttentionItem[]): AttentionItem[] {
  const rank = (d: string | null) => {
    if (!d) return DOMAIN_ORDER.length
    const idx = DOMAIN_ORDER.indexOf(d)
    return idx === -1 ? DOMAIN_ORDER.length : idx
  }
  return [...items].sort((a, b) => rank(a.domain) - rank(b.domain))
}

/** Partition notifications into critical blocks (always visible), warnings (visible immediately,
 *  never merged across distinct items), and collapsible info/observation notices. */
export function partitionAttention(items: readonly AttentionItem[]): AttentionPartition {
  const blocks: AttentionItem[] = []
  const warns: AttentionItem[] = []
  const info: AttentionItem[] = []

  for (const item of items) {
    if (item.severity === 'block') blocks.push(item)
    else if (item.severity === 'warn') warns.push(item)
    else info.push(item)
  }

  return {
    blocks: sortByDomain(blocks),
    warns: sortByDomain(warns),
    info: sortByDomain(info),
  }
}

/** True only when the account has no tracked data or history at all (fresh database). */
export function isEmptyToday(
  view: Pick<TodayView, 'latest_weight' | 'figures' | 'changes' | 'feed' | 'sync' | 'goal'> & Partial<Pick<TodayView, 'steps'>>,
): boolean {
  if (view.latest_weight !== null || (view.steps?.length ?? 0) > 0) return false
  if (view.figures.some((f) => f.value !== null)) return false
  if (view.changes.length > 0 || view.feed.length > 0 || view.sync.length > 0 || view.goal !== null) {
    return false
  }
  return true
}

/** The goal as distance covered from where he started. `pct` stays on the bar: 0 to 100. */
export function goalProgress(goal: Pick<Goal, 'start_kg' | 'current_kg' | 'target_kg'>): {
  done: number
  total: number
  pct: number
} {
  const done = goal.start_kg - goal.current_kg
  const total = goal.start_kg - goal.target_kg
  const pct = total > 0 ? Math.max(0, Math.min(100, Math.round((done / total) * 100))) : 0
  return { done, total, pct }
}

/** Where a value sits against its corridor; nothing to say without both. */
export function corridorStatus(value: number | null, corridor: Corridor | null): 'below' | 'in' | 'above' | null {
  if (value === null || corridor === null) return null
  if (value < corridor.lo) return 'below'
  return value > corridor.hi ? 'above' : 'in'
}

/** Which sentence tells the forecast, and the number of days it names (0 when it names none). */
export function forecastPhrase(forecast: GoalForecast): { key: string; days: number } {
  const ahead = forecast.days_ahead
  if (ahead === null) return { key: 'app.today.forecast', days: 0 }
  if (ahead > 0) return { key: 'app.today.forecast_early', days: ahead }
  if (ahead < 0) return { key: 'app.today.forecast_late', days: -ahead }
  return { key: 'app.today.forecast_on_time', days: 0 }
}

/** Tone for the weekly weight trend delta: corridor-driven in maintain mode, loss-driven in goal mode. */
export function weightTrendTone(
  phase: Pick<TodayPhase, 'status'> | null | undefined,
  trend: number | null,
): 'good' | 'bad' | undefined {
  if (phase !== null && phase !== undefined) {
    return phase.status === 'above' || phase.status === 'below' ? 'bad' : undefined
  }
  if (trend === null || Math.abs(trend) < 0.05) return undefined
  return trend < 0 ? 'good' : undefined
}
