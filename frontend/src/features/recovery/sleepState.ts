import { RequestError } from '@/api/client'

export type SleepErrorKind = 'missing' | 'auth' | 'server' | 'network'

/** Classify a sleep-night read error so only a genuine 404 is treated as missing data. */
export function classifySleepError(error: unknown): SleepErrorKind {
  if (error instanceof RequestError) {
    if (error.status === 404) return 'missing'
    if (error.status === 401 || error.status === 403) return 'auth'
    return 'server'
  }
  return 'network'
}

/** Never retry 404 or auth failures; allow brief retries only on transient server/network errors. */
export function sleepRetryPolicy(failureCount: number, error: unknown): boolean {
  const kind = classifySleepError(error)
  if (kind === 'missing' || kind === 'auth') return false
  return failureCount < 2
}

/** Pick the latest recorded night date distinct from the missing date, or null when none exist. */
export function pickLatestAvailableNight(
  nights: readonly { date?: string | null }[],
  missingDate: string,
): string | null {
  for (const n of nights) {
    if (n.date && n.date !== missingDate) return n.date
  }
  return null
}
