import { QueryClient } from '@tanstack/react-query'
import { describe, expect, it, vi } from 'vitest'
import { runWarm, screenReads } from './warm'

describe('runWarm', () => {
  it('runs every job, never more than `parallel` at once, and skips a failing one', async () => {
    let inFlight = 0
    let peak = 0
    const ran: number[] = []
    const job = (n: number) => async () => {
      inFlight += 1
      peak = Math.max(peak, inFlight)
      await Promise.resolve()
      inFlight -= 1
      ran.push(n)
      if (n === 2) throw new Error('read failed')
    }
    await runWarm([0, 1, 2, 3, 4, 5].map(job), 2)
    expect(ran.sort()).toEqual([0, 1, 2, 3, 4, 5])
    expect(peak).toBeLessThanOrEqual(2)
  })
})

describe('screenReads module gating', () => {
  it('excludes disabled optional modules while keeping core screens', () => {
    const client = new QueryClient()
    const spy = vi.spyOn(client, 'prefetchQuery').mockResolvedValue(undefined)

    const jobs = screenReads(client, {
      garmin: false,
      hevy: false,
      glp1: false,
      hrt: false,
      labs: false,
      genetics: false,
      supplements: false,
      skincare: false,
      timeline: false,
      signals: false,
      charts: false,
      reports: false,
      interactions: false,
    })

    for (const job of jobs) void job()

    const keys = spy.mock.calls.map(([opts]) => JSON.stringify(opts.queryKey))
    expect(keys).toContain('["weight"]')
    expect(keys).toContain('["weight","measures"]')
    expect(keys).toContain('["more"]')
    expect(keys).toContain('["settings"]')
    expect(keys).toContain('["share"]')

    expect(keys).not.toContain('["recovery"]')
    expect(keys).not.toContain('["recovery","nights"]')
    expect(keys).not.toContain('["recovery","activities"]')
    expect(keys).not.toContain('["workouts"]')
    expect(keys).not.toContain('["glp1"]')
    expect(keys).not.toContain('["hrt"]')
    expect(keys).not.toContain('["genetics"]')
    expect(keys).not.toContain('["labs"]')
  })

  it('includes enabled optional modules when turned on', () => {
    const client = new QueryClient()
    const spy = vi.spyOn(client, 'prefetchQuery').mockResolvedValue(undefined)

    const jobs = screenReads(client, {
      garmin: true,
      hevy: true,
      glp1: true,
      hrt: true,
    })
    for (const job of jobs) void job()

    const keys = spy.mock.calls.map(([opts]) => JSON.stringify(opts.queryKey))
    expect(keys).toContain('["recovery"]')
    expect(keys).toContain('["workouts"]')
    expect(keys).toContain('["glp1"]')
    expect(keys).toContain('["hrt"]')
  })
})
