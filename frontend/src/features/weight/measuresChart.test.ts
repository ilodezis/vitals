import { describe, expect, it } from 'vitest'
import { buildMeasuresCharts } from './measuresChart'

describe('buildMeasuresCharts', () => {
  it('returns null when both series are empty', () => {
    expect(buildMeasuresCharts([], [])).toBeNull()
  })

  it('projects weight and waist onto the same shared time axis', () => {
    const geom = buildMeasuresCharts(
      [
        { date: '2026-09-01', value: 84 },
        { date: '2026-10-01', value: 81 },
      ],
      [
        { date: '2026-09-16', value: 89 },
        { date: '2026-10-01', value: 87 },
      ],
    )
    expect(geom).not.toBeNull()
    expect(geom?.minDate).toBe('2026-09-01')
    expect(geom?.maxDate).toBe('2026-10-01')

    const wEnd = geom?.weight.pts[1]
    const waistStart = geom?.waist.pts[0]
    const waistEnd = geom?.waist.pts[1]
    expect(waistEnd?.x).toBeCloseTo(wEnd?.x ?? -1, 2)
    expect((waistStart?.x ?? 0)).toBeGreaterThan(geom?.weight.pts[0]?.x ?? 999)
    expect((waistStart?.x ?? 0)).toBeLessThan(waistEnd?.x ?? 0)
  })

  it('dedupes duplicate dates keeping the latest entry', () => {
    const geom = buildMeasuresCharts(
      [
        { date: '2026-09-01', value: 85 },
        { date: '2026-09-01', value: 84.5 },
      ],
      [],
    )
    expect(geom?.weight.pts).toHaveLength(1)
    expect(geom?.weight.pts[0]?.value).toBe(84.5)
    expect(geom?.weight.path).toBe('')
  })
})
