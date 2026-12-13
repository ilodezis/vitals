/** Where an injection can go. The body map draws them; the API names them the same way. */
export type SiteId =
  | 'shoulder_left' | 'shoulder_right'
  | 'abdomen_left' | 'abdomen_right'
  | 'thigh_left' | 'thigh_right'

/** High-level injection area shown as an interactive anatomical map. */
export type SiteZone = 'abdomen' | 'thigh' | 'arm'

/** Exact normalised [0..1] tap spot inside a zone map, paired with its coarse SiteId. */
export interface SiteSpot {
  zone: SiteZone
  site: SiteId
  x: number
  y: number
}

export interface Injection {
  /** The record's id: what an edit or a delete names. */
  id?: number
  dateIso: string
  /** Null for an entry that was logged without a site. */
  site: SiteId | null
  /** Normalised [0..1] tap coordinates inside the zone map; null for legacy rows. */
  siteX?: number | null
  siteY?: number | null
  doseMg: number
  drug?: string
  note?: string
}

/** One step of the dose. `toIso` of the running phase is today — the chart needs an end —
 *  and `open` says that it has none of its own yet. */
export interface DosePhase {
  id?: number
  fromIso: string
  toIso: string
  doseMg: number
  drug?: string
  open?: boolean
}

export interface SideEffect {
  id?: number
  dateIso: string
  name: string
  severity: 1 | 2 | 3 | 4 | 5
}

/** `GET /api/v1/glp1`. What the server does not have yet — no injection logged — stays `null`:
 *  the screen prints a dash, never a likely dose. */
export interface Glp1View {
  drug: string | null
  doseMg: number | null
  sinceIso: string | null
  /** Days on the current dose, counting the first. */
  dayOnDose: number | null
  /** Weight change since the current dose began; null with fewer than two weigh-ins. */
  deltaOnDoseKg: number | null
  cycle: {
    lastIso: string | null
    nextIso: string | null
    /** Negative when the injection is overdue. */
    daysToNext: number | null
    overdue: boolean
    unscheduled: boolean
  }
  /** Steps of the dose over time, oldest first, and the weight trend under them. */
  dosePhases: DosePhase[]
  trend: { date: string; kg: number }[]
  /** Site names in the user's language. */
  siteLabels: Record<string, string>
  /** Newest first. */
  injections: Injection[]
  sideEffects: SideEffect[]
}
