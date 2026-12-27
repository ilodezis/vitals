import { daysBetween, parseIsoDate } from '@/lib/dates'

/** Digests older than this many days are called out as stale. */
export const STALE_DIGEST_DAYS = 7

/** Whole days between a digest date and today; null when the digest has no date. */
export function digestAgeDays(dateIso: string | null | undefined, todayIso: string): number | null {
  if (!dateIso) return null
  return daysBetween(parseIsoDate(dateIso), parseIsoDate(todayIso))
}

/** True when the latest digest is strictly older than one week. */
export function isDigestStale(dateIso: string | null | undefined, todayIso: string): boolean {
  const age = digestAgeDays(dateIso, todayIso)
  return age !== null && age > STALE_DIGEST_DAYS
}

/** Rounded number of weeks ago for a stale digest, or null when it is still fresh. */
export function staleDigestWeeks(dateIso: string | null | undefined, todayIso: string): number | null {
  const age = digestAgeDays(dateIso, todayIso)
  if (age === null || age <= STALE_DIGEST_DAYS) return null
  return Math.max(1, Math.round(age / 7))
}
