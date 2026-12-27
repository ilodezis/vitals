export type LabStatus = 'low' | 'ok' | 'high'
export type LabFreshness = 'latest' | 'retest' | 'archive'

export interface LabMarker {
  id: string
  name: string
  /** The group's key, for the filter, and its name in the user's language. */
  groupKey: string
  group: string
  unit: string
  value: number
  /** The lab's reference range, and how wide the scale is drawn around it. */
  lo: number
  hi: number
  min: number
  max: number
  decimals: number
  /** Date of this marker's latest result (YYYY-MM-DD). */
  dateIso?: string
  /** Freshness bucket relative to the latest draw across all markers. */
  freshness?: LabFreshness
  /** Server-resolved effective flag (normal, low, high, critical_low, critical_high, suspect). */
  flag?: string | null
  /** Earlier results, oldest first; the last one is the latest draw. */
  history: { dateIso: string; value: number }[]
}

/** `GET /api/v1/labs`. */
export interface LabsView {
  collectedIso: string
  lab: string
  source: string
  /** Out-of-range markers within the latest draw window. */
  outOfRangeCount?: number
  markers: LabMarker[]
  /** Every marker of the catalog: its retest interval, its priority (1 is the highest) and a
   *  paused reminder. */
  catalog: { name: string; tier: number; retestIntervalDays?: number | null; deferUntil?: string | null }[]
}

export function statusOf(m: Pick<LabMarker, 'value' | 'lo' | 'hi'>): LabStatus {
  return m.value < m.lo ? 'low' : m.value > m.hi ? 'high' : 'ok'
}

export function effectiveStatusOf(m: Pick<LabMarker, 'value' | 'lo' | 'hi' | 'flag'>): LabStatus {
  if (m.flag === 'low' || m.flag === 'critical_low') return 'low'
  if (m.flag === 'high' || m.flag === 'critical_high') return 'high'
  if (m.flag === 'normal' || m.flag === 'suspect') return 'ok'
  return statusOf(m)
}

export function isLatestMarker(m: Pick<LabMarker, 'freshness'>): boolean {
  return m.freshness === undefined || m.freshness === 'latest'
}

export function isOutOfRangeMarker(m: Pick<LabMarker, 'value' | 'lo' | 'hi' | 'flag'>): boolean {
  return effectiveStatusOf(m) !== 'ok'
}

export function countLatestMarkers(markers: readonly Pick<LabMarker, 'freshness'>[]): number {
  return markers.filter(isLatestMarker).length
}

export function countLatestOutOfRange(
  markers: readonly Pick<LabMarker, 'value' | 'lo' | 'hi' | 'flag' | 'freshness'>[],
  serverCount?: number,
): number {
  return serverCount ?? markers.filter((m) => isLatestMarker(m) && isOutOfRangeMarker(m)).length
}
