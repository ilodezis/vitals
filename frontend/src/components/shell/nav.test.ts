import { describe, expect, it } from 'vitest'
import { SCREEN_MODULE, isScreenEnabled, screenForPath, type ScreenId } from './nav'

describe('isScreenEnabled', () => {
  it('always enables screens without an optional module entry', () => {
    for (const id of ['today', 'more', 'settings', 'share'] as ScreenId[]) {
      expect(SCREEN_MODULE[id]).toBeUndefined()
      expect(isScreenEnabled(id, {})).toBe(true)
      expect(isScreenEnabled(id, { [id]: false, unknown_module: false })).toBe(true)
    }
  })

  it('enables a mapped screen only when its module is explicitly true', () => {
    for (const [screen, module] of Object.entries(SCREEN_MODULE) as [ScreenId, string][]) {
      expect(isScreenEnabled(screen, { [module]: true }), `${screen} enabled`).toBe(true)
      expect(isScreenEnabled(screen, { [module]: false }), `${screen} disabled`).toBe(false)
      expect(isScreenEnabled(screen, {}), `${screen} missing module`).toBe(false)
      expect(isScreenEnabled(screen, { unrelated: true }), `${screen} wrong key`).toBe(false)
    }
  })

  it('gates sub-screens through their parent module', () => {
    expect(isScreenEnabled('weight', { weight: true })).toBe(true)
    expect(isScreenEnabled('measures', { weight: true })).toBe(true)
    expect(isScreenEnabled('measures', { weight: false })).toBe(false)
    for (const id of ['recovery', 'sleep', 'nights', 'activities'] as ScreenId[]) {
      expect(isScreenEnabled(id, { garmin: true }), `${id} enabled`).toBe(true)
      expect(isScreenEnabled(id, { garmin: false }), `${id} disabled`).toBe(false)
    }
    expect(isScreenEnabled('weight', { garmin: true })).toBe(false)
    expect(isScreenEnabled('recovery', { weight: true })).toBe(false)
  })

  it('pairs with screenForPath for nested disabled routes', () => {
    const sleep = screenForPath('/recovery/sleep/2026-09-28')
    expect(sleep).toBe('sleep')
    expect(sleep !== null && !isScreenEnabled(sleep, { garmin: false })).toBe(true)
    expect(sleep !== null && isScreenEnabled(sleep, { garmin: true })).toBe(true)
    expect(screenForPath('/settings')).toBe('settings')
    expect(screenForPath('/not-a-screen')).toBeNull()
  })
})
