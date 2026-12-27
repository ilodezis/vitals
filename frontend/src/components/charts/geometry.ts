/* Chart geometry, apart from any drawing. Every chart is laid out at the real pixel width of
   its box: these functions take that width and the data and return where things go. The
   numbers (paddings, heights, tick counts, opacities) are the mockup's. d3 supplies the
   scales, the tick choice and the monotone curve; nothing here touches the DOM. */

import { scaleLinear } from 'd3-scale'
import { area as d3area, curveMonotoneX, line as d3line } from 'd3-shape'
import { DAY_MS } from '@/lib/dates'

export type Point = readonly [number, number]

const smooth = d3line<Point>().curve(curveMonotoneX).digits(1)
const straight = d3line<Point>().digits(1)

/** A smooth path through the points (monotone: it never overshoots a reading). */
export const smoothPath = (points: readonly Point[]): string => smooth(points as Point[]) ?? ''
/** A path with straight segments. */
export const linePath = (points: readonly Point[]): string => straight(points as Point[]) ?? ''
/** The smooth path closed down to a baseline, for the quiet fill under a line. */
export function areaPath(points: readonly Point[], baseline: number): string {
  return (
    d3area<Point>()
      .curve(curveMonotoneX)
      .digits(1)
      .x((p) => p[0])
      .y0(baseline)
      .y1((p) => p[1])(points as Point[]) ?? ''
  )
}

/** Round tick values inside [lo, hi], about `count` of them. */
export function niceTicks(lo: number, hi: number, count: number): number[] {
  return scaleLinear().domain([lo, hi]).ticks(count).filter((v) => v >= lo - 1e-9 && v <= hi + 1e-9)
}

export interface ScrubPoint {
  x: number
  y: number
  /** The reading, and the date it belongs to — what the tip prints. */
  value: number
  date: Date
}

/* ---------- Weight and its 7-day trend ---------- */
export interface TrendInput {
  width: number
  phone: boolean
  /** Weighings and the trend, oldest first, already limited to the visible range. */
  weighings: readonly { date: Date; kg: number }[]
  trend: readonly { date: Date; kg: number }[]
  phases: readonly { from: Date; to: Date; label: string }[]
  /** The last day drawn: today. */
  end: Date
}

export interface TrendGeometry {
  width: number
  height: number
  top: number
  bottom: number
  phaseLabelY: number
  yTicks: { value: number; y: number }[]
  xTicks: { date: Date; x: number; anchor: 'start' | 'middle' | 'end' }[]
  phases: { index: number; x: number; width: number; label: string | null }[]
  trendPath: string
  areaPath: string
  dots: { x: number; y: number }[]
  now: { x: number; y: number } | null
  scrub: ScrubPoint[]
}

export function trendGeometry(input: TrendInput): TrendGeometry {
  const { width, phone, weighings, trend, phases, end } = input
  const height = phone ? 224 : 300
  const [L, R, T, B] = [0, 36, phases.length > 0 ? 34 : 26, 26]
  const phaseLabelY = 14
  const start = trend[0]?.date ?? weighings[0]?.date ?? end
  const x0 = start.getTime()
  const x1 = end.getTime()

  const visibleWeighings = weighings.filter((p) => {
    const t = p.date.getTime()
    return t >= x0 && t <= x1
  })

  const all = [...trend.map((p) => p.kg), ...visibleWeighings.map((p) => p.kg)]
  const lo = all.length === 0 ? 0 : Math.floor(Math.min(...all) - 0.4)
  const hi = all.length === 0 ? 1 : Math.ceil(Math.max(...all) + 0.4)
  const X = scaleLinear().domain([x0, x1 === x0 ? x0 + DAY_MS : x1]).range([L, width - R])
  const Y = scaleLinear().domain([lo, hi]).range([height - B, T])

  const trendPoints: Point[] = trend.map((p) => [X(p.date.getTime()), Y(p.kg)])
  const last = trendPoints[trendPoints.length - 1]
  const nx = phone ? 3 : 6

  const bands: TrendGeometry['phases'] = []
  phases.forEach((ph, index) => {
    const a = X(Math.max(ph.from.getTime(), x0))
    const b = X(Math.min(ph.to.getTime(), x1))
    if (b <= a) return
    bands.push({ index, x: a, width: b - a, label: b - a > 64 ? ph.label : null })
  })

  return {
    width,
    height,
    top: T,
    bottom: B,
    phaseLabelY,
    yTicks: niceTicks(lo, hi, phone ? 3 : 4).map((value) => ({ value, y: Y(value) })),
    xTicks: Array.from({ length: nx + 1 }, (_, i) => ({
      date: new Date(x0 + ((x1 - x0) * i) / nx),
      x: X(x0 + ((x1 - x0) * i) / nx),
      anchor: i === 0 ? ('start' as const) : i === nx ? ('end' as const) : ('middle' as const),
    })),
    phases: bands,
    trendPath: smoothPath(trendPoints),
    areaPath: trendPoints.length > 1 ? areaPath(trendPoints, height - B) : '',
    dots: visibleWeighings.map((p) => ({ x: X(p.date.getTime()), y: Y(p.kg) })),
    now: last === undefined ? null : { x: last[0], y: last[1] },
    scrub: trend.map((p, i) => ({ x: (trendPoints[i] as Point)[0], y: (trendPoints[i] as Point)[1], value: p.kg, date: p.date })),
  }
}

/* ---------- The night, as a hypnogram ---------- */
export const HYPNOGRAM_STAGES = ['awake', 'rem', 'light', 'deep'] as const

export interface HypnogramGeometry {
  width: number
  height: number
  rowHeight: number
  left: number
  rows: { stage: (typeof HYPNOGRAM_STAGES)[number]; labelY: number; lineY: number }[]
  outline: string
  blocks: { x: number; y: number; width: number; height: number; stage: number }[]
  /** Clock ticks every second hour, in minutes since midnight. */
  ticks: { minutes: number; x: number }[]
}

export function hypnogramGeometry(width: number, stages: readonly number[], startMinutes: number): HypnogramGeometry {
  const [H, T, B, L] = [132, 4, 22, 64]
  const rh = (H - T - B) / 4
  const n = stages.length
  const bw = n === 0 ? 0 : (width - L) / n

  let outline = ''
  stages.forEach((stage, i) => {
    const y = T + rh * stage + rh / 2
    outline += (i > 0 ? `L${L + i * bw} ${y}` : `M${L} ${y}`) + `L${L + (i + 1) * bw} ${y}`
  })

  const blocks: HypnogramGeometry['blocks'] = []
  for (let i = 0; i < n; ) {
    const stage = stages[i] as number
    let j = i
    while (j < n && stages[j] === stage) j++
    blocks.push({ x: L + i * bw + 0.5, y: T + rh * stage + 4, width: Math.max(1, (j - i) * bw - 1), height: rh - 8, stage })
    i = j
  }

  const ticks: HypnogramGeometry['ticks'] = []
  for (let t = Math.ceil(startMinutes / 60) * 60; t - startMinutes <= n * 5 - 30; t += 120) {
    ticks.push({ minutes: t, x: L + ((t - startMinutes) / 5) * bw })
  }

  return {
    width,
    height: H,
    rowHeight: rh,
    left: L,
    rows: HYPNOGRAM_STAGES.map((stage, i) => ({ stage, labelY: T + rh * i + rh / 2 + 4, lineY: T + rh * i + rh })),
    outline,
    blocks,
    ticks,
  }
}

/* ---------- Dose and weight ---------- */
export interface DosePhaseInput {
  from: Date
  doseMg: number
  drug?: string | null
}

export interface DoseSegment {
  drug: string
  fromX: number
  toX: number
  path: string
  levels: { dose: number; y: number }[]
}

export interface DoseGeometry {
  width: number
  height: number
  bottom: number
  /** Dose levels drawn as rules, top to bottom (for single-drug view, or active segment). */
  levels: { dose: number; y: number }[]
  /** Separate per-drug step segments; each uses its own 0-based linear dose scale when drugs differ. */
  segments: DoseSegment[]
  /** Vertical dividers where the drug changes. */
  dividers: { x: number; drug: string }[]
  stepPath: string
  weightPath: string
  first: { x: number; y: number; kg: number } | null
  last: { x: number; y: number; kg: number } | null
  months: { date: Date; x: number }[]
}

export function doseGeometry(input: {
  width: number
  phone: boolean
  phases: readonly DosePhaseInput[]
  trend: readonly { date: Date; kg: number }[]
  start: Date
  end: Date
}): DoseGeometry {
  const { width, phone, phases, trend, start, end } = input
  const height = phone ? 170 : 210
  const [T, B, L, R] = [20, 24, 2, 38]
  const startMs = start.getTime()
  const endMs = end.getTime() === startMs ? startMs + DAY_MS : end.getTime()
  const X = scaleLinear().domain([startMs, endMs]).range([L, width - R])
  const bottom = height - B
  const availH = bottom - T

  // Weight scale: derived from trend data with padding, continuous across drug changes
  const weights = trend.map((p) => p.kg)
  const minW = weights.length > 0 ? Math.min(...weights) : 85
  const maxW = weights.length > 0 ? Math.max(...weights) : 95
  const span = Math.max(2, maxW - minW)
  const pad = Math.max(0.5, span * 0.1)
  const wLo = Math.floor(minW - pad)
  const wHi = Math.ceil(maxW + pad)
  const Yw = scaleLinear().domain([wLo, wHi]).range([bottom, T])

  const MIN_LABEL_GAP = 16
  const thinLevels = (raw: { dose: number; y: number }[]): { dose: number; y: number }[] => {
    const out: { dose: number; y: number }[] = []
    for (let i = 0; i < raw.length; i++) {
      const curr = raw[i]!
      const prev = out[out.length - 1]
      if (prev === undefined || Math.abs(curr.y - prev.y) >= MIN_LABEL_GAP || i === raw.length - 1) {
        out.push(curr)
      }
    }
    return out
  }

  // Group consecutive phases sharing the same drug so each drug gets its own 0-based scale.
  const normDrug = (d?: string | null) => (d ?? '').trim().toLowerCase()
  const groups: { drug: string; items: { phase: DosePhaseInput; endDate: Date }[] }[] = []
  phases.forEach((phase, i) => {
    const endDate = phases[i + 1]?.from ?? end
    const key = normDrug(phase.drug)
    const lastGroup = groups[groups.length - 1]
    if (lastGroup && normDrug(lastGroup.drug) === key) {
      lastGroup.items.push({ phase, endDate })
    } else {
      groups.push({ drug: (phase.drug ?? '').trim(), items: [{ phase, endDate }] })
    }
  })

  const multiDrug = groups.length > 1
  const segments: DoseSegment[] = groups.map((group) => {
    const sortedDoses = [...new Set(group.items.map((it) => it.phase.doseMg).filter((d) => d > 0))].sort((a, b) => a - b)
    const minDose = sortedDoses[0] ?? 0
    const maxDose = sortedDoses[sortedDoses.length - 1] ?? 1
    const K = sortedDoses.length
    // Multi-drug segments always use a strictly 0-based linear scale proportional to dose.
    // Single-drug segments use linear 0-based when spread <= 10x, or equal steps for extreme 40x titration spans.
    const useLinear = multiDrug || (minDose > 0 && maxDose / minDose <= 10)
    const linearMax = maxDose * 1.12

    const doseYMap = new Map<number, number>()
    if (useLinear) {
      const Ylin = scaleLinear().domain([0, linearMax]).range([bottom, T])
      for (const d of sortedDoses) doseYMap.set(d, Ylin(d))
    } else {
      sortedDoses.forEach((d, i) => {
        doseYMap.set(d, bottom - ((i + 1) / (K + 0.35)) * availH)
      })
    }

    const Yd = (dose: number): number => {
      if (dose <= 0) return bottom
      const exact = doseYMap.get(dose)
      if (exact !== undefined) return exact
      if (useLinear) return scaleLinear().domain([0, linearMax]).range([bottom, T])(dose)
      return bottom
    }

    const fromX = X(group.items[0]!.phase.from.getTime())
    const toX = X(group.items[group.items.length - 1]!.endDate.getTime())
    let path = `M${fromX} ${bottom}`
    for (const it of group.items) {
      const x0 = X(it.phase.from.getTime())
      const x1 = X(it.endDate.getTime())
      const y = Yd(it.phase.doseMg)
      path += `L${x0} ${y}L${x1} ${y}`
    }

    const levels = thinLevels(sortedDoses.map((dose) => ({ dose, y: doseYMap.get(dose)! })))
    return { drug: group.drug, fromX, toX, path, levels }
  })

  const dividers = segments.slice(1).map((seg) => ({ x: seg.fromX, drug: seg.drug }))
  const activeLevels = segments[segments.length - 1]?.levels ?? []
  const legacyStepPath =
    segments.length === 1
      ? `M${L} ${bottom}L${segments[0]!.path.slice(1)}`
      : segments.map((s) => s.path).join(' ')

  const wp: Point[] = trend.map((p) => [X(p.date.getTime()), Yw(p.kg)])
  const firstP = trend[0]
  const lastP = trend[trend.length - 1]

  // Prevent month label overlap on narrow phone screens (e.g. 402px).
  const MIN_MONTH_GAP = 42
  const months: DoseGeometry['months'] = []
  for (let d = new Date(start.getFullYear(), start.getMonth() + 1, 1); d <= end; d = new Date(d.getFullYear(), d.getMonth() + 1, 1)) {
    const mx = X(d.getTime())
    const prev = months[months.length - 1]
    if (prev === undefined || mx - prev.x >= MIN_MONTH_GAP) {
      months.push({ date: d, x: mx })
    }
  }

  return {
    width,
    height,
    bottom,
    levels: activeLevels,
    segments,
    dividers,
    stepPath: legacyStepPath,
    weightPath: smoothPath(wp),
    first: firstP === undefined ? null : { x: X(firstP.date.getTime()), y: Yw(firstP.kg), kg: firstP.kg },
    last: lastP === undefined ? null : { x: X(lastP.date.getTime()), y: Yw(lastP.kg), kg: lastP.kg },
    months,
  }
}

/* ---------- One lab marker over time ---------- */
export interface MarkerInput {
  width: number
  phone: boolean
  lo: number
  hi: number
  min: number
  max: number
  history: readonly { date: Date; value: number }[]
  /** Show this stretch of the scale instead of one derived from the data and the range. */
  focus?: readonly [number, number]
}

export interface MarkerGeometry {
  width: number
  height: number
  band: { x: number; y: number; width: number; height: number; labelY: number }
  bounds: { value: number; y: number }[]
  points: { x: number; y: number; value: number; date: Date; out: boolean; last: boolean }[]
  path: string
}

export function markerGeometry(input: MarkerInput): MarkerGeometry {
  const { width, phone, lo, hi, min, max, history, focus } = input
  const height = phone ? 150 : 190
  const [T, B, L, R] = [18, 24, 8, 44]
  const values = history.map((h) => h.value)
  let dLo: number
  let dHi: number
  if (focus !== undefined) {
    ;[dLo, dHi] = focus
  } else {
    dLo = Math.min(lo, ...values)
    dHi = Math.max(hi, ...values)
    const pad = (dHi - dLo) * 0.12
    dLo = Math.max(min, dLo - pad)
    dHi = Math.min(max, dHi + pad)
  }
  const t0 = history[0]?.date.getTime() ?? 0
  const t1 = history[history.length - 1]?.date.getTime() ?? 1
  const X = scaleLinear().domain([t0, t1 === t0 ? t0 + DAY_MS : t1]).range([L + 18, width - R - 18])
  const Y = scaleLinear().domain([dLo, dHi]).range([height - B, T]).clamp(true)

  const ry0 = Y(Math.min(hi, dHi))
  const ry1 = Y(Math.max(lo, dLo))
  const pts = history.map((h, i) => ({
    x: X(h.date.getTime()),
    y: Y(h.value),
    value: h.value,
    date: h.date,
    out: h.value < lo || h.value > hi,
    last: i === history.length - 1,
  }))
  return {
    width,
    height,
    band: { x: L, y: ry0, width: width - L - R + 8, height: Math.max(0, ry1 - ry0), labelY: ry0 + 16 },
    bounds: [
      ...(lo > dLo ? [{ value: lo, y: Y(lo) }] : []),
      ...(hi < dHi ? [{ value: hi, y: Y(hi) }] : []),
    ],
    points: pts,
    path: linePath(pts.map((p) => [p.x, p.y] as const)),
  }
}
