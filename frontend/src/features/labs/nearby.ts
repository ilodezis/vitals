import { daysBetween, parseIsoDate } from '@/lib/dates'
import type { LabMarker } from './types'

/** How far from a report its lab results are looked for, the same as the server counts them. */
export const NEARBY_DAYS = 3

export interface NearbyResult {
  marker: LabMarker
  dateIso: string
  value: number
  out: boolean
}

/** The lab results taken within a few days of a report, the ones outside their range first. */
export function nearbyResults(markers: readonly LabMarker[], dateIso: string): NearbyResult[] {
  const day = parseIsoDate(dateIso)
  const found = markers.flatMap((marker) =>
    marker.history
      .filter((h) => Math.abs(daysBetween(day, parseIsoDate(h.dateIso))) <= NEARBY_DAYS)
      .map((h) => ({ marker, dateIso: h.dateIso, value: h.value, out: h.value < marker.lo || h.value > marker.hi })),
  )
  return [...found.filter((r) => r.out), ...found.filter((r) => !r.out)]
}
