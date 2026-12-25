import { describe, expect, it } from 'vitest'
import { stepDomains, stepWhen } from './stepRules'

describe('stepWhen', () => {
  it('names the near days and leaves the rest to the date', () => {
    expect(stepWhen({ days_left: -3 })).toEqual({ key: 'app.steps.late', days: 3 })
    expect(stepWhen({ days_left: 0 })?.key).toBe('app.steps.today')
    expect(stepWhen({ days_left: 1 })?.key).toBe('app.steps.tomorrow')
    expect(stepWhen({ days_left: 2 })).toBeNull()
  })
})

describe('stepDomains', () => {
  it('offers only what is switched on, but never drops the saved area', () => {
    expect(stepDomains({ glp1: true, hrt: false, hevy: true }, 'timeline')).toEqual(['timeline', 'labs', 'glp1', 'workouts', 'weight'])
    expect(stepDomains({}, 'hrt')).toContain('hrt')
  })
})
