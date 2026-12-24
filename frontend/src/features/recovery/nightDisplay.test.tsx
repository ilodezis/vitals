import { describe, expect, it } from 'vitest'
import { environmentDisplayMode } from '@/features/environment/model'
import type { EnvLive } from '@/features/environment/types'
import nightsListSrc from './NightsListScreen.tsx?raw'
import recoveryCss from './recovery.css?raw'
import sleepNightSrc from './SleepNightScreen.tsx?raw'

const liveBase: EnvLive = {
  configured: true,
  station: {
    status: 'online',
    last_seen_at: '2026-12-13T07:30:00Z',
    age_s: 30,
    rssi: -62,
    fw: '1.0.0',
  },
  now: {
    co2_ppm: 640,
    temperature_c: 21.4,
    humidity_pct: 44,
    lux: 10,
    co2_zone: 'good',
    co2_trend_ppm_per_h: null,
  },
  thresholds: {
    co2_ok_max: 800,
    co2_warn: 1000,
    co2_bad: 1400,
    temp_day_min: 20,
    temp_day_max: 24,
    temp_sleep_min: 18,
    temp_sleep_max: 22,
    rh_min: 35,
    rh_max: 60,
    rh_alert_low: 25,
    rh_alert_high: 70,
  },
}

describe('sleep & activity display (Block 11.1)', () => {
  it('detects live, history_only when station offline/unconfigured with prior data, and empty state', () => {
    expect(environmentDisplayMode(liveBase)).toBe('live')
    expect(
      environmentDisplayMode({
        ...liveBase,
        station: { ...liveBase.station, status: 'offline' },
      }),
    ).toBe('live')
    expect(
      environmentDisplayMode({
        ...liveBase,
        configured: false,
        station: { ...liveBase.station, status: 'never', last_seen_at: '2026-12-12T22:00:00Z' },
      }),
    ).toBe('history_only')
    expect(
      environmentDisplayMode({
        ...liveBase,
        configured: false,
        station: { status: 'never', last_seen_at: null, age_s: null, rssi: null, fw: null },
      }),
    ).toBe('empty')
  })

  it('includes a sleep phase legend and explicit score label in NightsListScreen', () => {
    expect(nightsListSrc).toContain('sleep-phase-legend')
    expect(nightsListSrc).toContain('app.sleep.score_col')
  })

  it('shows score unit on SleepNightScreen and aligns sleep window timeRange with bedroom air', () => {
    expect(sleepNightSrc).toContain('app.sleep.score_unit')
    expect(sleepNightSrc).toContain('timeRange=')
  })

  it('gives long activity HR labels 2 columns on mobile so labels never clip at 402px', () => {
    expect(recoveryCss).toMatch(/\.act-s\s*\{[^}]*grid-template-columns:\s*repeat\(2,\s*minmax\(0,\s*1fr\)\)/)
    expect(recoveryCss).toMatch(/@container app \(min-width:\s*768px\)[\s\S]*\.act-s\s*\{[^}]*repeat\(4,\s*minmax\(0,\s*1fr\)\)/)
  })
})
