import { longDate, monthLong, parseIsoDate } from '@/lib/dates'
import type { Lang } from '@/lib/format'
import { effectiveStatusOf, type LabMarker, type LabStatus } from './types'

export type MarkerDirection = 'single' | 'flat' | 'up' | 'down'

/** What a marker's history says, as the facts a sentence is built from: where it started, where it
 *  is, which way it went, and whether the latest result is still outside the range. */
export interface MarkerTrend {
  first: number
  last: number
  direction: MarkerDirection
  status: LabStatus
  /** Outside the range and moving toward it. */
  improving: boolean
}

export function markerTrend(m: Pick<LabMarker, 'history' | 'value' | 'lo' | 'hi' | 'flag'>): MarkerTrend {
  const first = m.history[0]?.value ?? m.value
  const last = m.history[m.history.length - 1]?.value ?? m.value
  const direction: MarkerDirection =
    m.history.length <= 1 ? 'single' : last === first ? 'flat' : last > first ? 'up' : 'down'
  const status = effectiveStatusOf(m)
  const improving = (status === 'low' && direction === 'up') || (status === 'high' && direction === 'down')
  return { first, last, direction, status, improving }
}

/** Build an honest, localized note for single, flat, rising, or falling marker history. */
export function buildMarkerNote(
  m: Pick<LabMarker, 'history' | 'value' | 'lo' | 'hi' | 'unit' | 'decimals' | 'flag'>,
  opts: {
    collectedIso: string
    lang: Lang
    t: (key: string, params?: Record<string, string | number>) => string
    formatVal: (v: number) => string
  },
): string {
  const { collectedIso, lang, t, formatVal } = opts
  const trend = markerTrend(m)
  const firstDateIso = m.history[0]?.dateIso ?? collectedIso

  let start: string
  if (trend.direction === 'single') {
    const onDate = longDate(parseIsoDate(firstDateIso), lang)
    start = t('app.labs.note.single', { date: onDate, value: formatVal(trend.last), unit: m.unit })
  } else if (trend.direction === 'flat') {
    const since = monthLong(parseIsoDate(firstDateIso), lang)
    start = t('app.labs.note.flat', { date: since, value: formatVal(trend.last), unit: m.unit })
  } else {
    const since = monthLong(parseIsoDate(firstDateIso), lang)
    start = t(trend.direction === 'up' ? 'app.labs.note.up' : 'app.labs.note.down', {
      date: since,
      from: formatVal(trend.first),
      to: formatVal(trend.last),
      unit: m.unit,
    })
  }

  const low = trend.status === 'low'
  let verdict: string
  if (trend.status === 'ok') {
    verdict = t('app.labs.note.ok')
  } else if (trend.direction === 'single' || trend.direction === 'flat') {
    verdict = t(low ? 'app.labs.note.single_low' : 'app.labs.note.single_high')
  } else if (trend.improving) {
    verdict = t(low ? 'app.labs.note.improving_low' : 'app.labs.note.improving_high')
  } else {
    verdict = t(low ? 'app.labs.note.worsening_low' : 'app.labs.note.worsening_high')
  }

  return `${start} ${verdict}`
}

/** The reference range as one line: "30–100". */
export function rangeText(m: Pick<LabMarker, 'lo' | 'hi' | 'decimals'>, format: (v: number, digits: number) => string): string {
  return `${format(m.lo, m.decimals)}–${format(m.hi, m.decimals)}`
}

const SUPERSCRIPTS: Record<string, string> = {
  '0': '⁰',
  '1': '¹',
  '2': '²',
  '3': '³',
  '4': '⁴',
  '5': '⁵',
  '6': '⁶',
  '7': '⁷',
  '8': '⁸',
  '9': '⁹',
}

/** Format scientific powers in lab units for display (e.g. `10^9/л` → `10⁹/л`) without mutating stored strings. */
export function formatLabUnit(unit: string): string {
  return unit.replace(/10\^(\d+)/g, (_, exp: string) => `10${exp.split('').map((d) => SUPERSCRIPTS[d] ?? d).join('')}`)
}
