import { describe, expect, it } from 'vitest'
import { buildPlot, dayToIso, isoToDay, roundIndex, xAtDay } from './plot'
import type { CustomChartItem } from './types'

const makeChart = (partial: Partial<CustomChartItem>): CustomChartItem => ({
  id: 'c1',
  name: 'Test chart',
  normalize: false,
  series: [],
  overlays: [],
  ...partial,
})

describe('calendar day conversion and X placement', () => {
  it('aligns Weight (18.06..13.12) and Stress (15.10..13.12) by calendar date on width 178', () => {
    const startDay = isoToDay('2026-06-18')
    const midDay = isoToDay('2026-10-15')
    const endDay = isoToDay('2026-12-13')

    expect(endDay - startDay).toBe(178)
    expect(midDay - startDay).toBe(119)
    expect(xAtDay(midDay, startDay, endDay, 178)).toBe(119)
    expect(xAtDay(endDay, startDay, endDay, 178)).toBe(178)

    const chart = makeChart({
      normalize: false,
      series: [
        {
          label: 'Weight',
          unit: 'kg',
          colorSlot: 0,
          points: [
            { date: '2026-06-18', value: 94.0 },
            { date: '2026-10-15', value: 91.6 },
            { date: '2026-12-13', value: 85.9 },
          ],
        },
        {
          label: 'Stress',
          unit: 'pts',
          colorSlot: 1,
          points: [
            { date: '2026-10-15', value: 27 },
            { date: '2026-12-13', value: 26 },
          ],
        },
      ],
    })

    const plot = buildPlot(chart)
    expect(plot.minDate).toBe('2026-06-18')
    expect(plot.maxDate).toBe('2026-12-13')
    expect(plot.spanDays).toBe(178)

    const weightPts = plot.series[0]!.points
    const stressPts = plot.series[1]!.points
    expect(Math.round(stressPts[0]!.xFrac * 178)).toBe(119)
    expect(Math.round(weightPts[weightPts.length - 1]!.xFrac * 178)).toBe(178)
    expect(Math.round(stressPts[stressPts.length - 1]!.xFrac * 178)).toBe(178)
  })

  it('handles year transitions and irregular dates without timezone drift', () => {
    const d1 = isoToDay('2025-12-30')
    const d2 = isoToDay('2025-12-31')
    const d3 = isoToDay('2026-01-01')
    const d4 = isoToDay('2026-01-05')

    expect(d2 - d1).toBe(1)
    expect(d3 - d2).toBe(1)
    expect(d4 - d3).toBe(4)
    expect(dayToIso(d1)).toBe('2025-12-30')
    expect(dayToIso(d3)).toBe('2026-01-01')
  })

  it('splits segments across daily gaps without inventing zero values', () => {
    const chart = makeChart({
      series: [
        {
          label: 'Sleep',
          unit: 'h',
          colorSlot: 0,
          points: [
            { date: '2026-12-01', value: 7.2 },
            { date: '2026-12-02', value: 7.5 },
            { date: '2026-12-03', value: 6.9 },
            // 2026-12-04 missing
            { date: '2026-12-05', value: 8.1 },
            { date: '2026-12-06', value: 7.8 },
          ],
        },
      ],
    })
    const plot = buildPlot(chart)
    const series = plot.series[0]!
    expect(series.sparse).toBe(false)
    expect(series.points.map((p) => p.rawValue)).not.toContain(0)
    expect(series.segments.length).toBe(2)
    expect(series.segments[0]!.length).toBe(3)
    expect(series.segments[1]!.length).toBe(2)
    expect(series.gapBridges.length).toBe(1)
  })
})

describe('edge cases: single day, empty series, constant series', () => {
  it('centers a single-day measurement', () => {
    const plot = buildPlot(
      makeChart({
        series: [{ label: 'Weight', unit: 'kg', colorSlot: 0, points: [{ date: '2026-12-13', value: 85.9 }] }],
      }),
    )
    expect(plot.singleDay).toBe(true)
    expect(plot.series[0]!.points[0]!.xFrac).toBe(0.5)
  })

  it('returns an empty plot when all series have no points', () => {
    const plot = buildPlot(
      makeChart({
        normalize: true,
        series: [{ label: 'Weight', unit: 'kg', colorSlot: 0, points: [] }],
      }),
    )
    expect(plot.empty).toBe(true)
    expect(plot.panels).toEqual([])
  })

  it('pads a constant series so yMin < value < yMax without divide-by-zero', () => {
    const plot = buildPlot(
      makeChart({
        series: [
          {
            label: 'Target',
            unit: 'kg',
            colorSlot: 0,
            points: [
              { date: '2026-12-01', value: 80 },
              { date: '2026-12-02', value: 80 },
              { date: '2026-12-03', value: 80 },
            ],
          },
        ],
      }),
    )
    const panel = plot.panels[0]!
    expect(panel.constant).toBe(true)
    expect(panel.yMin).toBeLessThan(80)
    expect(panel.yMax).toBeGreaterThan(80)
    expect(Number.isFinite(panel.yMid)).toBe(true)
  })
})

describe('normalization and raw multi-scale panels', () => {
  it('computes common-date index = 100 and leaves saved points untouched when toggled', () => {
    const originalPoints = [
      { date: '2026-06-18', value: 94.0 },
      { date: '2026-10-15', value: 91.6 },
      { date: '2026-12-13', value: 85.9 },
    ]
    const chart = makeChart({
      normalize: true,
      series: [
        { label: 'Weight', unit: 'kg', colorSlot: 0, points: originalPoints },
        {
          label: 'Stress',
          unit: 'pts',
          colorSlot: 1,
          points: [
            { date: '2026-10-15', value: 27 },
            { date: '2026-12-13', value: 26 },
          ],
        },
      ],
    })

    const indexPlot = buildPlot(chart)
    expect(indexPlot.mode).toBe('index')
    expect(indexPlot.baseDate).toBe('2026-10-15')
    expect(indexPlot.earlierPointsCount).toBe(1)
    expect(indexPlot.unavailableReason).toBeNull()
    expect(indexPlot.panels.length).toBe(1)

    const wIdx = indexPlot.series[0]!.points
    const sIdx = indexPlot.series[1]!.points
    expect(wIdx.length).toBe(2)
    expect(wIdx[0]!.displayValue).toBe(100)
    expect(sIdx[0]!.displayValue).toBe(100)
    expect(roundIndex(wIdx[1]!.displayValue)).toBe(93.8)
    expect(roundIndex(sIdx[1]!.displayValue)).toBe(96.3)

    const rawPlot = buildPlot(chart, { normalizeOverride: false })
    expect(rawPlot.mode).toBe('raw')
    expect(rawPlot.series[0]!.points.length).toBe(3)
    expect(chart.series[0]!.points).toEqual(originalPoints)
  })

  it('falls back to raw scales when there is no common date or when base value is zero', () => {
    const disjoint = makeChart({
      normalize: true,
      series: [
        { label: 'A', unit: 'kg', colorSlot: 0, points: [{ date: '2026-10-01', value: 90 }] },
        { label: 'B', unit: 'pts', colorSlot: 1, points: [{ date: '2026-10-02', value: 30 }] },
      ],
    })
    const disjointPlot = buildPlot(disjoint)
    expect(disjointPlot.mode).toBe('raw')
    expect(disjointPlot.unavailableReason).toBe('no_common_date')
    expect(disjointPlot.baseDate).toBeNull()

    const zeroBase = makeChart({
      normalize: true,
      series: [
        {
          label: 'Weight',
          unit: 'kg',
          colorSlot: 0,
          points: [
            { date: '2026-10-15', value: 91.6 },
            { date: '2026-12-13', value: 85.9 },
          ],
        },
        {
          label: 'Zeroed',
          unit: 'min',
          colorSlot: 1,
          points: [
            { date: '2026-10-15', value: 0 },
            { date: '2026-12-13', value: 25 },
          ],
        },
      ],
    })
    const zeroPlot = buildPlot(zeroBase)
    expect(zeroPlot.mode).toBe('raw')
    expect(zeroPlot.unavailableReason).toBe('zero_base')
    expect(zeroPlot.baseDate).toBeNull()
  })

  it('shares a scale only for identical known units and separates different or unknown units', () => {
    const sameUnit = buildPlot(
      makeChart({
        normalize: false,
        series: [
          { label: 'Weight', unit: 'kg', colorSlot: 0, points: [{ date: '2026-12-01', value: 86 }] },
          { label: 'LBM', unit: 'kg', colorSlot: 1, points: [{ date: '2026-12-01', value: 68 }] },
        ],
      }),
    )
    expect(sameUnit.panels.length).toBe(1)

    const diffUnits = buildPlot(
      makeChart({
        normalize: false,
        series: [
          { label: 'Weight', unit: 'kg', colorSlot: 0, points: [{ date: '2026-12-01', value: 86 }] },
          { label: 'Stress', unit: 'pts', colorSlot: 1, points: [{ date: '2026-12-01', value: 27 }] },
        ],
      }),
    )
    expect(diffUnits.panels.length).toBe(2)

    const unknownUnits = buildPlot(
      makeChart({
        normalize: false,
        series: [
          { label: 'A', unit: null, colorSlot: 0, points: [{ date: '2026-12-01', value: 86 }] },
          { label: 'B', unit: '', colorSlot: 1, points: [{ date: '2026-12-01', value: 27 }] },
        ],
      }),
    )
    expect(unknownUnits.panels.length).toBe(2)
  })

  it('marks sparse lab-style series so real measurement points are visible', () => {
    const sparse = buildPlot(
      makeChart({
        series: [
          {
            label: 'Ferritin',
            unit: 'ng/mL',
            colorSlot: 0,
            points: [
              { date: '2026-06-20', value: 65 },
              { date: '2026-09-15', value: 82 },
              { date: '2026-12-10', value: 94 },
            ],
          },
        ],
      }),
    )
    expect(sparse.series[0]!.sparse).toBe(true)
  })
})
