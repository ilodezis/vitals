import { describe, expect, it } from 'vitest'
import { digestAgeDays, isDigestStale, staleDigestWeeks } from './digest'

describe('digest freshness helpers', () => {
  it('treats digests up to 7 days old as fresh', () => {
    expect(digestAgeDays('2026-06-10', '2026-06-17')).toBe(7)
    expect(isDigestStale('2026-06-10', '2026-06-17')).toBe(false)
    expect(staleDigestWeeks('2026-06-10', '2026-06-17')).toBeNull()
  })

  it('flags digests older than 7 days and reports rounded weeks ago', () => {
    expect(isDigestStale('2026-06-09', '2026-06-17')).toBe(true)
    expect(staleDigestWeeks('2026-06-09', '2026-06-17')).toBe(1)
    expect(staleDigestWeeks('2026-04-22', '2026-06-17')).toBe(8)
  })

  it('handles missing dates without failing', () => {
    expect(digestAgeDays(null, '2026-06-17')).toBeNull()
    expect(isDigestStale(undefined, '2026-06-17')).toBe(false)
    expect(staleDigestWeeks('', '2026-06-17')).toBeNull()
  })
})
