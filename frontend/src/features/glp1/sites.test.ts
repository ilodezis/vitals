import { describe, expect, it } from 'vitest'
import { parseIsoDate } from '@/lib/dates'
import { glp1Fixture } from '@/fixtures/glp1'
import {
  ABDOMEN_NAVEL,
  clampPointToZone,
  classifySpotRegion,
  defaultZoneForInjections,
  formatInjectionSite,
  siteUsage,
  suggestZonePoint,
  zoneHistoryPoints,
} from './sites'

const today = new Date(2026, 8, 29)

describe('injection site rotation', () => {
  const usage = siteUsage(glp1Fixture.injections, today, parseIsoDate)
  const by = (site: string) => usage.find((u) => u.site === site)

  it('suggests the site that was used least recently — a never-used one first', () => {
    expect(usage[0]?.site).toBe('shoulder_left')
    expect(usage[0]?.mark.kind).toBe('next')
    expect(usage[0]?.last).toBeNull()
  })

  it('marks the last few days as recent and dims older ones the longer ago they were', () => {
    expect(by('thigh_left')?.mark.kind).toBe('recent') // 27 Sep: two days ago
    const older = by('abdomen_right')?.mark // 20 Sep: nine days ago
    expect(older?.kind).toBe('older')
    expect(older?.kind === 'older' ? older.opacity : 0).toBeCloseTo(0.475, 3)
    const oldest = by('abdomen_left')?.mark // 6 Sep: 23 days ago, dimmer still
    expect(oldest?.kind === 'older' ? oldest.opacity : 1).toBeLessThan(0.2)
  })

  it('lists sites from least to most recently used', () => {
    const dates = usage.map((u) => u.last?.getTime() ?? 0)
    expect(dates).toEqual([...dates].sort((a, b) => a - b))
  })

  it('takes the most recent injection when a site was used more than once', () => {
    expect(by('thigh_left')?.last).toEqual(new Date(2026, 8, 27))
    expect(by('abdomen_right')?.last).toEqual(new Date(2026, 8, 20))
  })
})

describe('interactive zone geometry and suggestions', () => {
  it('pushes abdomen taps out of the navel exclusion ring and assigns left/right side', () => {
    const pushed = clampPointToZone('abdomen', 0.5, 0.5)
    const ndx = (pushed.x - ABDOMEN_NAVEL.cx) / ABDOMEN_NAVEL.rx
    const ndy = (pushed.y - ABDOMEN_NAVEL.cy) / ABDOMEN_NAVEL.ry
    expect(Math.hypot(ndx, ndy)).toBeGreaterThanOrEqual(1)

    const lowerLeft = clampPointToZone('abdomen', 0.25, 0.72)
    expect(lowerLeft.site).toBe('abdomen_left')
    expect(classifySpotRegion('abdomen', lowerLeft.x, lowerLeft.y)).toBe('lower_left')

    const upperRight = clampPointToZone('abdomen', 0.75, 0.3)
    expect(upperRight.site).toBe('abdomen_right')
    expect(classifySpotRegion('abdomen', upperRight.x, upperRight.y)).toBe('upper_right')
  })

  it('clamps outer clicks into the safe zone bounds for thigh and arm', () => {
    const leftThigh = clampPointToZone('thigh', 0.02, 0.95)
    expect(leftThigh.site).toBe('thigh_left')
    expect(leftThigh.x).toBeGreaterThan(0.15)
    expect(leftThigh.y).toBeLessThan(0.85)

    const rightArm = clampPointToZone('arm', 0.99, 0.05)
    expect(rightArm.site).toBe('shoulder_right')
    expect(rightArm.x).toBeLessThan(0.85)
  })

  it('defaults to the zone of the latest injection (or abdomen when empty)', () => {
    expect(defaultZoneForInjections([])).toBe('abdomen')
    expect(defaultZoneForInjections([{ site: 'abdomen_right' }, { site: 'thigh_left' }])).toBe('abdomen')
    expect(defaultZoneForInjections([{ site: 'thigh_left' }])).toBe('thigh')
  })

  it('repels suggestions away from recent abdomen points and legacy sides', () => {
    const withPoints = [
      { dateIso: '2026-09-28', site: 'abdomen_left' as const, siteX: 0.3, siteY: 0.65 },
      { dateIso: '2026-09-21', site: 'abdomen_left' as const, siteX: 0.28, siteY: 0.4 },
    ]
    const next = suggestZonePoint('abdomen', withPoints, today, parseIsoDate)
    expect(next.site).toBe('abdomen_right')

    // Legacy shot without coordinates still steers the suggestion to the opposite side.
    const legacy = [{ dateIso: '2026-09-27', site: 'abdomen_left' as const, siteX: null, siteY: null }]
    const nextAfterLegacy = suggestZonePoint('abdomen', legacy, today, parseIsoDate)
    expect(nextAfterLegacy.site).toBe('abdomen_right')
  })

  it('only plots injections that have real coordinates', () => {
    const pts = zoneHistoryPoints(
      'abdomen',
      [
        { dateIso: '2026-09-28', site: 'abdomen_left', siteX: 0.3, siteY: 0.65, doseMg: 12.5 },
        { dateIso: '2026-09-21', site: 'abdomen_right', siteX: null, siteY: null, doseMg: 12.5 },
        { dateIso: '2026-09-14', site: 'thigh_left', siteX: 0.3, siteY: 0.5, doseMg: 12.5 },
      ],
      today,
      parseIsoDate,
    )
    expect(pts).toHaveLength(1)
    expect(pts[0]?.x).toBe(0.3)
    expect(pts[0]?.recent).toBe(true)
  })

  it('formats coordinate spots as zone + direction and falls back for legacy rows', () => {
    const dict: Record<string, string> = {
      'app.glp1.zone.abdomen': 'Живот',
      'app.glp1.spot.lower_left': 'слева снизу',
      'app.glp1.spot.upper': 'сверху',
      'app.site.abdomen_left': 'Живот Л',
      'app.site.thigh_left': 'Бедро Л',
    }
    const t = (k: string) => dict[k] ?? k
    const tOr = (k: string, fb: string) => dict[k] ?? fb

    expect(formatInjectionSite('abdomen_left', 0.3, 0.7, t, tOr)).toBe('Живот · слева снизу')
    expect(formatInjectionSite('abdomen_left', null, null, t, tOr)).toBe('Живот Л')
    expect(formatInjectionSite('thigh_left', 0.29, 0.3, t, tOr)).toBe('Бедро Л · сверху')
    expect(formatInjectionSite(null, null, null, t, tOr)).toBe('—')
  })
})
