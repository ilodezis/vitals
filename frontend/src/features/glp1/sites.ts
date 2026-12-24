import { daysBetween } from '@/lib/dates'
import type { Injection, SiteId, SiteSpot, SiteZone } from './types'

/** SVG coordinate space shared by all three zone diagrams. */
export const MAP_WIDTH = 240
export const MAP_HEIGHT = 200

export const SITE_ZONES: readonly SiteZone[] = ['abdomen', 'thigh', 'arm'] as const

/** Where each coarse site was drawn on the legacy body outline (150 × 190). */
export const SITE_POSITION: Record<SiteId, readonly [number, number]> = {
  shoulder_left: [44, 64],
  shoulder_right: [106, 64],
  abdomen_left: [64, 104],
  abdomen_right: [86, 104],
  thigh_left: [62, 150],
  thigh_right: [88, 150],
}

export const SITE_IDS = Object.keys(SITE_POSITION) as SiteId[]

export type SiteMark =
  /** The one used least recently — where the next one goes. */
  | { kind: 'next' }
  /** Used in the last three days. */
  | { kind: 'recent' }
  /** Older: the dimmer, the longer ago. `opacity` is the dot's fill opacity. */
  | { kind: 'older'; opacity: number }

export interface SiteUsage {
  site: SiteId
  /** The most recent injection at the site; null if never. */
  last: Date | null
  mark: SiteMark
}

interface EllipseArea {
  cx: number
  cy: number
  rx: number
  ry: number
}

/** Safe injection geometry in normalised [0..1] coordinates (viewBox 240 × 200).
 *  Mirror/first-person orientation: left side of the diagram (x < 0.5) is the
 *  user's left side, right side (x >= 0.5) is the user's right side. */
export const ABDOMEN_OUTER: EllipseArea = { cx: 0.5, cy: 0.52, rx: 0.308, ry: 0.32 }
export const ABDOMEN_NAVEL: EllipseArea = { cx: 0.5, cy: 0.5, rx: 0.1, ry: 0.12 }

export const PAIRED_AREAS: Record<'thigh' | 'arm', { left: EllipseArea; right: EllipseArea }> = {
  thigh: {
    left: { cx: 0.292, cy: 0.51, rx: 0.1, ry: 0.26 },
    right: { cx: 0.708, cy: 0.51, rx: 0.1, ry: 0.26 },
  },
  arm: {
    left: { cx: 0.283, cy: 0.51, rx: 0.083, ry: 0.24 },
    right: { cx: 0.717, cy: 0.51, rx: 0.083, ry: 0.24 },
  },
}

const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v))
const round4 = (v: number) => Math.round(v * 10_000) / 10_000

export function siteToZone(site: SiteId | null | undefined): SiteZone | null {
  if (site === null || site === undefined) return null
  if (site === 'abdomen_left' || site === 'abdomen_right') return 'abdomen'
  if (site === 'thigh_left' || site === 'thigh_right') return 'thigh'
  return 'arm'
}

export function pointToSite(zone: SiteZone, x: number): SiteId {
  const isLeft = x < 0.5
  if (zone === 'abdomen') return isLeft ? 'abdomen_left' : 'abdomen_right'
  if (zone === 'thigh') return isLeft ? 'thigh_left' : 'thigh_right'
  return isLeft ? 'shoulder_left' : 'shoulder_right'
}

export function isLeftSite(site: SiteId): boolean {
  return site === 'abdomen_left' || site === 'thigh_left' || site === 'shoulder_left'
}

function clampToEllipse(x: number, y: number, area: EllipseArea): { x: number; y: number } {
  const dx = (x - area.cx) / area.rx
  const dy = (y - area.cy) / area.ry
  const r = Math.hypot(dx, dy)
  if (r <= 1) return { x, y }
  return {
    x: area.cx + (dx / r) * area.rx,
    y: area.cy + (dy / r) * area.ry,
  }
}

/** Clamps a raw [0..1] tap into the safe subcutaneous region for the active zone.
 *  On the abdomen, taps inside the navel exclusion ring are pushed radially out
 *  onto the safe boundary; taps outside the outer boundary clamp to its edge. */
export function clampPointToZone(zone: SiteZone, rawX: number, rawY: number): SiteSpot {
  const x0 = clamp(rawX, 0, 1)
  const y0 = clamp(rawY, 0, 1)

  if (zone === 'abdomen') {
    let { x, y } = clampToEllipse(x0, y0, ABDOMEN_OUTER)
    const ndx = (x - ABDOMEN_NAVEL.cx) / ABDOMEN_NAVEL.rx
    const ndy = (y - ABDOMEN_NAVEL.cy) / ABDOMEN_NAVEL.ry
    const nr = Math.hypot(ndx, ndy)
    if (nr < 1) {
      // Push straight out of the navel ring; if dead-center, nudge lower-right.
      const push = 1.08
      const ux = nr > 1e-4 ? ndx / nr : 0.7071
      const uy = nr > 1e-4 ? ndy / nr : 0.7071
      x = ABDOMEN_NAVEL.cx + ux * ABDOMEN_NAVEL.rx * push
      y = ABDOMEN_NAVEL.cy + uy * ABDOMEN_NAVEL.ry * push
    }
    const cx = round4(clamp(x, 0, 1))
    const cy = round4(clamp(y, 0, 1))
    return { zone, site: pointToSite(zone, cx), x: cx, y: cy }
  }

  const pair = PAIRED_AREAS[zone]
  const target = x0 < 0.5 ? pair.left : pair.right
  const clamped = clampToEllipse(x0, y0, target)
  const cx = round4(clamp(clamped.x, 0, 1))
  const cy = round4(clamp(clamped.y, 0, 1))
  return { zone, site: pointToSite(zone, cx), x: cx, y: cy }
}

/** The zone the user actually uses most recently, defaulting to abdomen. */
export function defaultZoneForInjections(injections: readonly Pick<Injection, 'site'>[]): SiteZone {
  for (const inj of injections) {
    const z = siteToZone(inj.site)
    if (z !== null) return z
  }
  return 'abdomen'
}

export interface PlottedInjection {
  id?: number
  dateIso: string
  date: Date
  ageDays: number
  site: SiteId
  x: number
  y: number
  doseMg: number
  drug?: string
  note?: string
  /** Visual prominence 0.2..1 based on recency. */
  opacity: number
  recent: boolean
}

/** Recent injections in `zone` that carry exact coordinates, newest first (capped). */
export function zoneHistoryPoints(
  zone: SiteZone,
  injections: readonly Injection[],
  today: Date,
  parse: (iso: string) => Date,
  maxPoints = 10,
): PlottedInjection[] {
  const out: PlottedInjection[] = []
  for (const inj of injections) {
    if (siteToZone(inj.site) !== zone) continue
    if (inj.site === null || inj.siteX == null || inj.siteY == null) continue
    const date = parse(inj.dateIso)
    const ageDays = Math.max(0, daysBetween(date, today))
    const recent = ageDays <= 8
    const opacity = recent ? 1 : clamp(0.76 - ageDays / 85, 0.24, 0.72)
    out.push({
      id: inj.id,
      dateIso: inj.dateIso,
      date,
      ageDays,
      site: inj.site,
      x: inj.siteX,
      y: inj.siteY,
      doseMg: inj.doseMg,
      drug: inj.drug,
      note: inj.note,
      opacity,
      recent,
    })
    if (out.length >= maxPoints) break
  }
  return out
}

function candidateSpots(zone: SiteZone): readonly SiteSpot[] {
  if (zone === 'abdomen') {
    const spots: SiteSpot[] = []
    // Two concentric rings around the navel: comfortable inner ring and wider outer ring.
    const rings = [
      { rx: 0.175, ry: 0.195, count: 12 },
      { rx: 0.255, ry: 0.255, count: 12 },
    ]
    for (const ring of rings) {
      for (let i = 0; i < ring.count; i++) {
        // Start slightly off vertical axis so candidates sit cleanly on left/right sides.
        const angle = ((i + 0.5) / ring.count) * Math.PI * 2
        const x = ABDOMEN_OUTER.cx + Math.cos(angle) * ring.rx
        const y = ABDOMEN_OUTER.cy + Math.sin(angle) * ring.ry
        spots.push(clampPointToZone('abdomen', x, y))
      }
    }
    return spots
  }

  const pair = PAIRED_AREAS[zone]
  const spots: SiteSpot[] = []
  for (const area of [pair.left, pair.right]) {
    for (const dy of [-0.65, -0.32, 0, 0.32, 0.65]) {
      for (const dx of [-0.35, 0.35]) {
        spots.push(clampPointToZone(zone, area.cx + dx * area.rx, area.cy + dy * area.ry))
      }
    }
  }
  return spots
}

/** Suggests the most rested spot within `zone` by repelling from recent injections.
 *  Legacy shots in the same zone without coordinates gently bias away from their side. */
export function suggestZonePoint(
  zone: SiteZone,
  injections: readonly Pick<Injection, 'site' | 'siteX' | 'siteY' | 'dateIso'>[],
  today: Date,
  parse: (iso: string) => Date,
): SiteSpot {
  const relevant = injections
    .filter((inj) => siteToZone(inj.site) === zone && inj.site !== null)
    .slice(0, 12)
    .map((inj) => ({
      site: inj.site as SiteId,
      x: inj.siteX ?? null,
      y: inj.siteY ?? null,
      ageDays: Math.max(0, daysBetween(parse(inj.dateIso), today)),
    }))
    .filter((item) => item.ageDays <= 120)

  if (relevant.length === 0) {
    return zone === 'abdomen'
      ? clampPointToZone('abdomen', 0.3, 0.64)
      : clampPointToZone(zone, 0.29, 0.48)
  }

  const candidates = candidateSpots(zone)
  let best = candidates[0]!
  let bestCost = Number.POSITIVE_INFINITY

  for (const cand of candidates) {
    let cost = 0
    for (const prev of relevant) {
      const weight = 1 / (1 + prev.ageDays / 14)
      if (prev.x !== null && prev.y !== null) {
        const dx = cand.x - prev.x
        const dy = cand.y - prev.y
        cost += weight / (dx * dx + dy * dy + 0.014)
      } else {
        // Legacy row with only a coarse side: softly discourage that half.
        const sameSide = isLeftSite(cand.site) === isLeftSite(prev.site)
        if (sameSide) cost += weight * 4.5
      }
    }
    // Tiny tie-breaker preferring comfortable mid-lower flanks on the abdomen.
    if (zone === 'abdomen') {
      cost += Math.abs(cand.y - 0.56) * 0.05
    }
    if (cost < bestCost) {
      bestCost = cost
      best = cand
    }
  }

  return best
}

export type SpotRegionKey =
  | 'upper_left'
  | 'left'
  | 'lower_left'
  | 'upper_right'
  | 'right'
  | 'lower_right'
  | 'upper'
  | 'lower'
  | 'center'

/** Maps normalised (x, y) inside a zone to a human-readable directional key. */
export function classifySpotRegion(zone: SiteZone, x: number, y: number): SpotRegionKey {
  if (zone === 'abdomen') {
    const horiz = x < 0.43 ? 'left' : x > 0.57 ? 'right' : 'center'
    const vert = y < 0.42 ? 'top' : y > 0.58 ? 'bottom' : 'mid'
    if (horiz === 'left') return vert === 'top' ? 'upper_left' : vert === 'bottom' ? 'lower_left' : 'left'
    if (horiz === 'right') return vert === 'top' ? 'upper_right' : vert === 'bottom' ? 'lower_right' : 'right'
    if (vert === 'top') return 'upper'
    if (vert === 'bottom') return 'lower'
    return x < 0.5 ? 'left' : 'right'
  }

  if (y < 0.41) return 'upper'
  if (y > 0.59) return 'lower'
  return 'center'
}

/** Human-readable label for a shot: e.g. "Живот · слева снизу" when coordinates exist,
 *  or the classic coarse site name ("Живот Л") for legacy rows without coordinates. */
export function formatInjectionSite(
  site: SiteId | null | undefined,
  siteX: number | null | undefined,
  siteY: number | null | undefined,
  t: (key: string) => string,
  tOr: (key: string, fallback: string) => string,
  siteLabels?: Record<string, string>,
): string {
  if (site === null || site === undefined) return '—'
  const zone = siteToZone(site)
  if (zone !== null && siteX != null && siteY != null) {
    const region = classifySpotRegion(zone, siteX, siteY)
    if (zone === 'abdomen') {
      return `${t('app.glp1.zone.abdomen')} · ${t(`app.glp1.spot.${region}`)}`
    }
    const base = tOr(`app.site.${site}`, siteLabels?.[site] ?? site)
    return region === 'center' ? base : `${base} · ${t(`app.glp1.spot.${region}`)}`
  }
  return tOr(`app.site.${site}`, siteLabels?.[site] ?? site)
}

/** Legacy 6-site rotation summary (kept for coarse history/tests). */
export function siteUsage(injections: readonly Pick<Injection, 'site' | 'dateIso'>[], today: Date, parse: (iso: string) => Date): SiteUsage[] {
  const last = new Map<SiteId, Date>()
  for (const inj of injections) {
    if (inj.site === null) continue
    const d = parse(inj.dateIso)
    const seen = last.get(inj.site)
    if (seen === undefined || d > seen) last.set(inj.site, d)
  }
  const ordered = [...SITE_IDS].sort((a, b) => (last.get(a)?.getTime() ?? 0) - (last.get(b)?.getTime() ?? 0))
  return ordered.map((site, i): SiteUsage => {
    const date = last.get(site) ?? null
    if (i === 0) return { site, last: date, mark: { kind: 'next' } }
    const age = date === null ? 99 : daysBetween(date, today)
    if (age <= 3) return { site, last: date, mark: { kind: 'recent' } }
    return { site, last: date, mark: { kind: 'older', opacity: clamp(0.7 - age / 40, 0.15, 0.6) } }
  })
}
