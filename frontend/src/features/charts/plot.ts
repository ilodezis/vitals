import { seriesColor } from './seriesColors'
import type { ChartPoint, CustomChartItem } from './types'

const DAY_MS = 86_400_000

export type IndexUnavailableReason = 'no_common_date' | 'zero_base'

export interface PlotPoint {
  date: string
  day: number
  rawValue: number
  displayValue: number
  xFrac: number
}

export interface PlotSeries {
  index: number
  label: string
  unit: string | null
  color: string
  sparse: boolean
  points: PlotPoint[]
  segments: PlotPoint[][]
  gapBridges: [PlotPoint, PlotPoint][]
}

export interface PlotPanel {
  id: string
  title: string
  unit: string | null
  series: PlotSeries[]
  yMin: number
  yMax: number
  yMid: number
  constant: boolean
}

export interface PlotModel {
  empty: boolean
  requestedNormalized: boolean
  mode: 'index' | 'raw'
  baseDate: string | null
  earlierPointsCount: number
  unavailableReason: IndexUnavailableReason | null
  minDay: number
  maxDay: number
  minDate: string | null
  maxDate: string | null
  spanDays: number
  singleDay: boolean
  series: PlotSeries[]
  panels: PlotPanel[]
}

/** Convert an ISO calendar date ("YYYY-MM-DD") to an integer UTC day number without TZ drift. */
export function isoToDay(iso: string): number {
  const [y = 1970, m = 1, d = 1] = iso.slice(0, 10).split('-').map(Number)
  return Math.floor(Date.UTC(y, m - 1, d) / DAY_MS)
}

/** Convert an integer UTC day number back to "YYYY-MM-DD". */
export function dayToIso(day: number): string {
  const dt = new Date(day * DAY_MS)
  const y = dt.getUTCFullYear()
  const m = String(dt.getUTCMonth() + 1).padStart(2, '0')
  const d = String(dt.getUTCDate()).padStart(2, '0')
  return `${y}-${m}-${d}`
}

/** Horizontal coordinate within [0, width]; a single-day span centers at width / 2. */
export function xAtDay(day: number, minDay: number, maxDay: number, width: number): number {
  if (maxDay <= minDay) return width / 2
  return ((day - minDay) / (maxDay - minDay)) * width
}

/** Round an index percentage to one decimal place. */
export function roundIndex(value: number): number {
  return Math.round(value * 10) / 10
}

interface CleanPoint {
  date: string
  day: number
  value: number
}

function cleanSeriesPoints(points: readonly ChartPoint[]): CleanPoint[] {
  const byDay = new Map<number, CleanPoint>()
  for (const p of points) {
    if (!Number.isFinite(p.value) || !p.date) continue
    const day = isoToDay(p.date)
    const date = dayToIso(day)
    byDay.set(day, { date, day, value: p.value })
  }
  return [...byDay.values()].sort((a, b) => a.day - b.day)
}

function isSparseSeries(points: readonly CleanPoint[]): boolean {
  if (points.length <= 3) return true
  const diffs: number[] = []
  for (let i = 1; i < points.length; i++) {
    diffs.push(points[i]!.day - points[i - 1]!.day)
  }
  diffs.sort((a, b) => a - b)
  const median = diffs[Math.floor(diffs.length / 2)] ?? 1
  return median > 2
}

function splitSegments(points: readonly PlotPoint[], sparse: boolean): {
  segments: PlotPoint[][]
  gapBridges: [PlotPoint, PlotPoint][]
} {
  if (points.length === 0) return { segments: [], gapBridges: [] }
  if (sparse) return { segments: [[...points]], gapBridges: [] }

  const segments: PlotPoint[][] = []
  const gapBridges: [PlotPoint, PlotPoint][] = []
  let current: PlotPoint[] = [points[0]!]

  for (let i = 1; i < points.length; i++) {
    const prev = points[i - 1]!
    const next = points[i]!
    if (next.day - prev.day > 1) {
      segments.push(current)
      gapBridges.push([prev, next])
      current = [next]
    } else {
      current.push(next)
    }
  }
  segments.push(current)
  return { segments, gapBridges }
}

function computeYBounds(series: readonly PlotSeries[]): { yMin: number; yMax: number; yMid: number; constant: boolean } {
  const values = series.flatMap((s) => s.points.map((p) => p.displayValue))
  if (values.length === 0) return { yMin: 0, yMax: 1, yMid: 0.5, constant: true }
  const rawMin = Math.min(...values)
  const rawMax = Math.max(...values)
  if (rawMax === rawMin) {
    const pad = Math.max(Math.abs(rawMin) * 0.05, 1)
    return { yMin: rawMin - pad, yMax: rawMax + pad, yMid: rawMin, constant: true }
  }
  return { yMin: rawMin, yMax: rawMax, yMid: (rawMin + rawMax) / 2, constant: false }
}

/** Build a calendar-aligned, scale-safe plot model from a CustomChartItem without mutating it. */
export function buildPlot(
  chart: CustomChartItem,
  options?: { normalizeOverride?: boolean },
): PlotModel {
  const cleaned = chart.series.map((s, index) => ({
    index,
    label: s.label,
    unit: s.unit?.trim() || null,
    color: seriesColor(s.colorSlot),
    rawPoints: cleanSeriesPoints(s.points),
  }))

  const nonEmptyRaw = cleaned.filter((s) => s.rawPoints.length > 0)
  const requestedNormalized = chart.normalize
  const wantIndex = options?.normalizeOverride ?? chart.normalize

  if (nonEmptyRaw.length === 0) {
    return {
      empty: true,
      requestedNormalized,
      mode: wantIndex ? 'index' : 'raw',
      baseDate: null,
      earlierPointsCount: 0,
      unavailableReason: null,
      minDay: 0,
      maxDay: 0,
      minDate: null,
      maxDate: null,
      spanDays: 0,
      singleDay: false,
      series: [],
      panels: [],
    }
  }

  let mode: 'index' | 'raw' = 'raw'
  let baseDay: number | null = null
  let baseDate: string | null = null
  let earlierPointsCount = 0
  let unavailableReason: IndexUnavailableReason | null = null
  const baseValues = new Map<number, number>()

  if (wantIndex) {
    // Require a common calendar date across ALL configured series.
    const daySets = cleaned.map((s) => new Set(s.rawPoints.map((p) => p.day)))
    const firstSet = daySets[0]
    let commonDays: number[] = []
    if (firstSet && daySets.every((set) => set.size > 0)) {
      commonDays = [...firstSet].filter((d) => daySets.every((set) => set.has(d))).sort((a, b) => a - b)
    }

    if (commonDays.length === 0) {
      unavailableReason = 'no_common_date'
    } else {
      const candidateDay = commonDays[0]!
      let hasZero = false
      for (const s of cleaned) {
        const pt = s.rawPoints.find((p) => p.day === candidateDay)
        if (!pt || pt.value === 0) {
          hasZero = true
          break
        }
        baseValues.set(s.index, pt.value)
      }
      if (hasZero) {
        unavailableReason = 'zero_base'
        baseValues.clear()
      } else {
        mode = 'index'
        baseDay = candidateDay
        baseDate = dayToIso(candidateDay)
      }
    }
  }

  const prepared = cleaned.map((s) => {
    let pts = s.rawPoints
    if (mode === 'index' && baseDay !== null) {
      earlierPointsCount += pts.filter((p) => p.day < baseDay).length
      pts = pts.filter((p) => p.day >= baseDay)
    }
    return { ...s, pts }
  })

  const visibleDays = prepared.flatMap((s) => s.pts.map((p) => p.day))
  if (visibleDays.length === 0) {
    return {
      empty: true,
      requestedNormalized,
      mode,
      baseDate,
      earlierPointsCount,
      unavailableReason,
      minDay: 0,
      maxDay: 0,
      minDate: null,
      maxDate: null,
      spanDays: 0,
      singleDay: false,
      series: [],
      panels: [],
    }
  }

  const minDay = Math.min(...visibleDays)
  const maxDay = Math.max(...visibleDays)
  const spanDays = maxDay - minDay
  const singleDay = spanDays === 0

  const series: PlotSeries[] = prepared.map((s) => {
    const sparse = isSparseSeries(s.pts)
    const baseVal = baseValues.get(s.index)
    const points: PlotPoint[] = s.pts.map((p) => ({
      date: p.date,
      day: p.day,
      rawValue: p.value,
      displayValue: mode === 'index' && baseVal !== undefined ? (100 * p.value) / baseVal : p.value,
      xFrac: xAtDay(p.day, minDay, maxDay, 1),
    }))
    const { segments, gapBridges } = splitSegments(points, sparse)
    return {
      index: s.index,
      label: s.label,
      unit: s.unit,
      color: s.color,
      sparse,
      points,
      segments,
      gapBridges,
    }
  })

  const nonEmptySeries = series.filter((s) => s.points.length > 0)
  const units = nonEmptySeries.map((s) => s.unit)
  const firstUnit = units[0] ?? null
  const sharedRawScale =
    nonEmptySeries.length <= 1 ||
    (firstUnit !== null && units.every((u) => u === firstUnit))

  let panels: PlotPanel[]
  if (mode === 'index' || sharedRawScale) {
    const bounds = computeYBounds(nonEmptySeries)
    panels = [
      {
        id: 'shared',
        title: nonEmptySeries.map((s) => s.label).join(' · '),
        unit: mode === 'index' ? '%' : firstUnit,
        series: nonEmptySeries,
        ...bounds,
      },
    ]
  } else {
    panels = nonEmptySeries.map((s) => {
      const bounds = computeYBounds([s])
      return {
        id: `series-${s.index}`,
        title: s.label,
        unit: s.unit,
        series: [s],
        ...bounds,
      }
    })
  }

  return {
    empty: false,
    requestedNormalized,
    mode,
    baseDate,
    earlierPointsCount,
    unavailableReason,
    minDay,
    maxDay,
    minDate: dayToIso(minDay),
    maxDate: dayToIso(maxDay),
    spanDays,
    singleDay,
    series,
    panels,
  }
}
