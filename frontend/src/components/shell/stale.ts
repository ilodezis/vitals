import { clockLabel, shortDate, toIsoDate } from '@/lib/dates'
import type { Lang } from '@/lib/format'

export interface StaleSnapshot {
  updatedAt: number
  retrying: boolean
  failingCount: number
}

export interface CacheQueryLike {
  state: {
    data: unknown
    dataUpdatedAt: number
    status: string
    fetchStatus: string
  }
}

/** Snapshot of cached queries whose latest refresh failed. Returns null when every visible read is fresh. */
export function computeStaleSnapshot(queries: readonly CacheQueryLike[]): StaleSnapshot | null {
  const failing = queries.filter(
    (q) => q.state.data !== undefined && q.state.dataUpdatedAt > 0 && q.state.status === 'error',
  )
  if (failing.length === 0) return null
  return {
    updatedAt: Math.min(...failing.map((q) => q.state.dataUpdatedAt)),
    retrying: failing.some((q) => q.state.fetchStatus === 'fetching'),
    failingCount: failing.length,
  }
}

/** Formats the stale-cache timestamp: time only for today, date + time for an earlier day. */
export function formatStaleLabel(
  updatedAt: number,
  now: Date,
  lang: Lang,
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  const stamp = new Date(updatedAt)
  const time = clockLabel(stamp)
  if (toIsoDate(stamp) === toIsoDate(now)) {
    return t('app.stale.time_only', { time })
  }
  return t('app.stale.date_time', { date: shortDate(stamp, lang), time })
}
