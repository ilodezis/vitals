import { describe, expect, it } from 'vitest'
import { computeStaleSnapshot, formatStaleLabel, type CacheQueryLike } from './stale'

const q = (over: Partial<CacheQueryLike['state']>): CacheQueryLike => ({
  state: {
    data: { ok: true },
    dataUpdatedAt: new Date(2026, 5, 10, 2, 0).getTime(),
    status: 'success',
    fetchStatus: 'idle',
    ...over,
  },
})

const t = (key: string, params?: Record<string, string | number>) => {
  if (key === 'app.stale.time_only') return `data from ${params?.time}`
  if (key === 'app.stale.date_time') return `data from ${params?.date}, ${params?.time}`
  return key
}

describe('stale cache snapshot', () => {
  it('returns null when no cached query failed', () => {
    expect(computeStaleSnapshot([q({}), q({ data: undefined, status: 'error' })])).toBeNull()
  })

  it('picks the oldest cached timestamp among failing queries and tracks retry state', () => {
    const older = new Date(2026, 5, 10, 2, 0).getTime()
    const newer = new Date(2026, 5, 10, 3, 15).getTime()
    expect(
      computeStaleSnapshot([
        q({ dataUpdatedAt: newer, status: 'error', fetchStatus: 'idle' }),
        q({ dataUpdatedAt: older, status: 'error', fetchStatus: 'fetching' }),
        q({ dataUpdatedAt: 1000, status: 'success', fetchStatus: 'idle' }),
      ]),
    ).toEqual({ updatedAt: older, retrying: true, failingCount: 2 })
  })

  it('clears as soon as the failing query succeeds again', () => {
    expect(computeStaleSnapshot([q({ status: 'success' })])).toBeNull()
  })

  it('formats same-day timestamps as time only and older days with date', () => {
    const now = new Date(2026, 5, 10, 9, 30)
    expect(formatStaleLabel(new Date(2026, 5, 10, 2, 0).getTime(), now, 'en', t)).toBe('data from 02:00')
    expect(formatStaleLabel(new Date(2026, 5, 9, 23, 45).getTime(), now, 'en', t)).toBe('data from Jun 9, 23:45')
  })
})
