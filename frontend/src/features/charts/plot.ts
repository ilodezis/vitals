import { seriesColor } from './seriesColors'
import type { ChartOverlay, ChartPoint, CustomChartItem } from './types'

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

export interface PlotOverlay {
  start: string
  end: string | null
  startDay: number
  endDay: number
  startFrac: number
  endFrac: number
  isRange: boolean
  label: string
  tone: string
  kind: string
}

export interface CursorSeriesValue {
  index: number
  label: string
  unit: string | null
  color: string
  rawValue: number | null
  displayValue: number | null
}

export interface CursorSnapshot {
  day: number
  date: string
  xFrac: number
  items: CursorSeriesValue[]
  overlays: PlotOverlay[]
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
  overlays: PlotOverlay[]
  nowFrac: number | null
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

/** Map overlays onto [minDay, maxDay], clipping intervals and dropping overlays outside the range. */
export function resolveOverlays(
  overlays: readonly ChartOverlay[] | undefined,
  minDay: number,
  maxDay: number,
): PlotOverlay[] {
  if (!overlays || overlays.length === 0) return []
  const out: PlotOverlay[] = []
  for (const o of overlays) {
    if (!o.start) continue
    const rawStart = isoToDay(o.start)
    const isRange = Boolean(o.end)
    const rawEnd = o.end ? isoToDay(o.end) : rawStart
    const lo = Math.min(rawStart, rawEnd)
    const hi = Math.max(rawStart, rawEnd)
    if (hi < minDay || lo > maxDay) continue
    const clippedStart = Math.max(lo, minDay)
    const clippedEnd = Math.min(hi, maxDay)
    out.push({
      start: o.start,
      end: o.end ?? null,
      startDay: clippedStart,
      endDay: clippedEnd,
      startFrac: xAtDay(clippedStart, minDay, maxDay, 1),
      endFrac: xAtDay(clippedEnd, minDay, maxDay, 1),
      isRange,
      label: o.label,
      tone: o.tone,
      kind: o.kind,
    })
  }
  return out
}

/** Position of `todayIso` along [minDay, maxDay], or `null` when outside the visible range. */
export function resolveNowFrac(
  todayIso: string | null | undefined,
  minDay: number,
  maxDay: number,
): number | null {
  if (!todayIso) return null
  const day = isoToDay(todayIso)
  if (day < minDay || day > maxDay) return null
  return xAtDay(day, minDay, maxDay, 1)
}

/** Calendar tick days tuned to available pixel width so labels stay legible on phones. */
export function xTickDays(minDay: number, maxDay: number, width: number): number[] {
  if (maxDay <= minDay) return [minDay]
  const span = maxDay - minDay
  const targetCount = width < 380 ? 2 : width < 500 ? 3 : 5
  if (targetCount <= 2 || span <= 1) return [minDay, maxDay]
  const out: number[] = []
  for (let i = 0; i < targetCount; i++) {
    const d = Math.round(minDay + (span * i) / (targetCount - 1))
    if (out[out.length - 1] !== d) out.push(d)
  }
  return out
}

/** Sorted unique days present across all visible series in a plot. */
export function cursorDays(plot: Pick<PlotModel, 'series'>): number[] {
  const days = new Set<number>()
  for (const s of plot.series) {
    for (const p of s.points) days.add(p.day)
  }
  return [...days].sort((a, b) => a - b)
}

/** Find the closest data day to a normalized horizontal fraction [0..1]. */
export function nearestCursorDay(plot: Pick<PlotModel, 'minDay' | 'maxDay' | 'series'>, frac: number): number | null {
  const days = cursorDays(plot)
  if (days.length === 0) return null
  const clamped = Math.min(1, Math.max(0, frac))
  const targetDay = plot.minDay + clamped * (plot.maxDay - plot.minDay)
  let best = days[0]!
  let bestDist = Math.abs(best - targetDay)
  for (const d of days) {
    const dist = Math.abs(d - targetDay)
    if (dist < bestDist) {
      best = d
      bestDist = dist
    }
  }
  return best
}

/** Read raw values, display values, and active overlays across all series for a selected day. */
export function readCursorAtDay(plot: PlotModel, day: number): CursorSnapshot {
  const xFrac = xAtDay(day, plot.minDay, plot.maxDay, 1)
  const items: CursorSeriesValue[] = plot.series.map((s) => {
    const pt = s.points.find((p) => p.day === day)
    return {
      index: s.index,
      label: s.label,
      unit: s.unit,
      color: s.color,
      rawValue: pt ? pt.rawValue : null,
      displayValue: pt ? pt.displayValue : null,
    }
  })
  const overlays = plot.overlays.filter((o) => day >= o.startDay && day <= o.endDay)
  return {
    day,
    date: dayToIso(day),
    xFrac,
    items,
    overlays,
  }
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
  options?: { normalizeOverride?: boolean; todayIso?: string | null },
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
      overlays: [],
      nowFrac: null,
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
      overlays: [],
      nowFrac: null,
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

  const overlays = resolveOverlays(chart.overlays, minDay, maxDay)
  const nowFrac = resolveNowFrac(options?.todayIso, minDay, maxDay)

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
    overlays,
    nowFrac,
  }
}
