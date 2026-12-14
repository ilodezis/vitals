import { describe, expect, it } from 'vitest'
import { RequestError } from '@/api/client'
import { classifySleepError, pickLatestAvailableNight, sleepRetryPolicy } from './sleepState'

describe('sleepState', () => {
  it('distinguishes missing night (404) from 401, 500, and network errors', () => {
    expect(classifySleepError(new RequestError(404))).toBe('missing')
    expect(classifySleepError(new RequestError(401))).toBe('auth')
    expect(classifySleepError(new RequestError(500))).toBe('server')
    expect(classifySleepError(new TypeError('Failed to fetch'))).toBe('network')
  })

  it('never retries 404 or 401, and retries transient server/network failures up to 2 times', () => {
    expect(sleepRetryPolicy(0, new RequestError(404))).toBe(false)
    expect(sleepRetryPolicy(0, new RequestError(401))).toBe(false)
    expect(sleepRetryPolicy(0, new RequestError(500))).toBe(true)
    expect(sleepRetryPolicy(1, new RequestError(500))).toBe(true)
    expect(sleepRetryPolicy(2, new RequestError(500))).toBe(false)
    expect(sleepRetryPolicy(0, new TypeError('Network error'))).toBe(true)
  })

  it('offers the latest available night with a different date and returns null on empty history', () => {
    expect(
      pickLatestAvailableNight(
        [
          { date: '2026-12-13' },
          { date: '2026-12-12' },
        ],
        '2026-12-14',
      ),
    ).toBe('2026-12-13')

    expect(pickLatestAvailableNight([{ date: '2026-12-14' }], '2026-12-14')).toBeNull()
    expect(pickLatestAvailableNight([], '2026-12-14')).toBeNull()
  })
})
