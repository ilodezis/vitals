import { parseIsoDate } from '@/lib/dates'

export interface DatedPoint {
  date: string
  value: number
}

export interface PlotPoint {
  x: number
  y: number
  date: string
  value: number
}

export interface MeasuresChartGeometry {
  minDate: string
  maxDate: string
  midDate: string | null
  weight: { pts: PlotPoint[]; path: string; min: number; max: number }
  waist: { pts: PlotPoint[]; path: string; min: number; max: number }
}

const CHART_W = 480
const CHART_H = 116
const PAD_X = 6
const PAD_Y = 12

function dayMs(iso: string): number {
  const d = parseIsoDate(iso)
  return Date.UTC(d.getFullYear(), d.getMonth(), d.getDate())
}

function isoFromMs(ms: number): string {
  const d = new Date(ms)
  const y = d.getUTCFullYear()
  const m = String(d.getUTCMonth() + 1).padStart(2, '0')
  const day = String(d.getUTCDate()).padStart(2, '0')
  return `${y}-${m}-${day}`
}

function dedupeSorted(points: readonly DatedPoint[]): DatedPoint[] {
  const byDate = new Map<string, number>()
  for (const p of points) {
    if (!Number.isFinite(p.value)) continue
    byDate.set(p.date, p.value)
  }
  return Array.from(byDate.entries())
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([date, value]) => ({ date, value }))
}

function projectSeries(
  points: readonly DatedPoint[],
  tMin: number,
  tMax: number,
): { pts: PlotPoint[]; path: string; min: number; max: number } {
  if (points.length === 0) return { pts: [], path: '', min: 0, max: 0 }
  const values = points.map((p) => p.value)
  const rawMin = Math.min(...values)
  const rawMax = Math.max(...values)
  const spanV = rawMax - rawMin || 1
  const spanT = Math.max(tMax - tMin, 1)

  const pts = points.map((p) => {
    const t = dayMs(p.date)
    const x = tMax === tMin ? CHART_W / 2 : PAD_X + ((t - tMin) / spanT) * (CHART_W - PAD_X * 2)
    const y = rawMax === rawMin ? CHART_H / 2 : CHART_H - PAD_Y - ((p.value - rawMin) / spanV) * (CHART_H - PAD_Y * 2)
    return { x, y, date: p.date, value: p.value }
  })

  const path = pts.length >= 2
    ? pts.map((p, idx) => `${idx === 0 ? 'M' : 'L'} ${p.x.toFixed(1)} ${p.y.toFixed(1)}`).join(' ')
    : ''

  return { pts, path, min: rawMin, max: rawMax }
}

/** Build geometry for stacked weight and waist charts sharing a single chronological X axis. */
export function buildMeasuresCharts(
  weighings: readonly DatedPoint[],
  waists: readonly DatedPoint[],
): MeasuresChartGeometry | null {
  const wClean = dedupeSorted(weighings)
  const mClean = dedupeSorted(waists)
  const all = [...wClean, ...mClean]
  if (all.length === 0) return null

  const times = all.map((p) => dayMs(p.date))
  const tMin = Math.min(...times)
  const tMax = Math.max(...times)
  const midMs = tMax > tMin ? Math.round((tMin + tMax) / 2) : null

  return {
    minDate: isoFromMs(tMin),
    maxDate: isoFromMs(tMax),
    midDate: midMs === null ? null : isoFromMs(midMs),
    weight: projectSeries(wClean, tMin, tMax),
    waist: projectSeries(mClean, tMin, tMax),
  }
}

export const MEASURES_CHART_W = CHART_W
export const MEASURES_CHART_H = CHART_H
