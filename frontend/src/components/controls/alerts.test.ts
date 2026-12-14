import { describe, expect, it } from 'vitest'
import { alertIdOf, partitionDomainAlerts, toneOf, type SystemAlert } from './alerts'

const alert = (over: Partial<SystemAlert>): SystemAlert => ({
  id: 1,
  domain: 'weight',
  severity: 'warn',
  alertKey: 'k',
  message: 'Noisy period',
  overridden: false,
  ...over,
})

describe('toneOf', () => {
  it('keeps the four rungs and treats anything else as a heads-up', () => {
    expect(['note', 'info', 'warn', 'block'].map(toneOf)).toEqual(['note', 'info', 'warn', 'block'])
    expect(toneOf('critical')).toBe('info')
  })
})

describe('alertIdOf', () => {
  const alerts = [alert({ id: 7 }), alert({ id: 8, domain: 'labs', message: 'Vitamin D low' })]

  it('finds the alert a line of Today was made from', () => {
    expect(alertIdOf({ domain: 'labs', severity: 'warn', message: 'Vitamin D low' }, alerts)).toBe(8)
  })

  it('has nothing for a line that is not an alert', () => {
    expect(alertIdOf({ domain: 'garmin', severity: 'note', message: 'Slept well' }, alerts)).toBeUndefined()
    expect(alertIdOf({ domain: 'weight', severity: 'block', message: 'Noisy period' }, alerts)).toBeUndefined()
  })
})

describe('partitionDomainAlerts', () => {
  it('places block first, then warn in urgent, and keeps info/note in info', () => {
    const items = [
      alert({ id: 1, severity: 'info', message: 'Note 1' }),
      alert({ id: 2, severity: 'warn', message: 'Warn 1' }),
      alert({ id: 3, severity: 'block', message: 'Block 1' }),
      alert({ id: 4, severity: 'note', message: 'Note 2' }),
      alert({ id: 5, severity: 'warn', message: 'Warn 2' }),
      alert({ id: 6, severity: 'block', message: 'Block 2' }),
    ]
    const partitioned = partitionDomainAlerts(items)
    expect(partitioned.urgent.map((a) => a.id)).toEqual([3, 6, 2, 5])
    expect(partitioned.info.map((a) => a.id)).toEqual([1, 4])
  })

  it('returns empty arrays for empty input', () => {
    expect(partitionDomainAlerts([])).toEqual({ urgent: [], info: [] })
  })
})
