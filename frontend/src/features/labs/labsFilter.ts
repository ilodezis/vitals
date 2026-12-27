import { isLatestMarker, isOutOfRangeMarker, type LabMarker } from './types'

/** The order the group filters come in. */
export const GROUP_ORDER = [
  'blood',
  'lipids',
  'thyroid',
  'hormones',
  'hrt_panel',
  'liver_kidney',
  'minerals_vitamins',
  'inflammation',
  'urine',
  'infections',
  'metabolic',
  'vitamins',
  'other',
]

/** Normalize group keys to unify variants like metabolism / metabolic. */
export function normalizeGroupKey(k: string): string {
  const lower = k.toLowerCase().trim()
  if (lower === 'blood' || lower === '\u043A\u0440\u043E\u0432\u044C' || lower === 'hematology') return 'blood'
  if (lower === 'lipids' || lower === '\u043B\u0438\u043F\u0438\u0434\u044B') return 'lipids'
  if (lower === 'thyroid' || lower === '\u0449\u0438\u0442\u043E\u0432\u0438\u0434\u043D\u0430\u044F') return 'thyroid'
  if (lower === 'hormones' || lower === '\u0433\u043E\u0440\u043C\u043E\u043D\u044B') return 'hormones'
  if (lower === 'hrt_panel' || lower === 'hrt' || lower === '\u043F\u0430\u043D\u0435\u043B\u044C \u0433\u0437\u0442' || lower === '\u0433\u0437\u0442') return 'hrt_panel'
  if (lower === 'liver_kidney' || lower === 'liver' || lower === 'kidney') return 'liver_kidney'
  if (lower === 'minerals_vitamins' || lower === 'vitamins' || lower === '\u0432\u0438\u0442\u0430\u043C\u0438\u043D\u044B') return 'minerals_vitamins'
  if (lower === 'inflammation') return 'inflammation'
  if (lower === 'urine') return 'urine'
  if (lower === 'infections') return 'infections'
  if (lower === 'metabolism' || lower === '\u043C\u0435\u0442\u0430\u0431\u043E\u043B\u0438\u0437\u043C' || lower === 'metabolic') return 'metabolic'
  if (lower === 'other') return 'other'
  return lower
}

export function deriveLabGroups(
  markers: readonly LabMarker[],
  hrtEnabled: boolean,
  translate: (key: string, fallback: string) => string,
): [string, string][] {
  const seen = new Map<string, string>()
  for (const m of markers) {
    const normKey = normalizeGroupKey(m.groupKey)
    if (normKey === 'hrt_panel' && !hrtEnabled) continue
    if (!seen.has(normKey)) {
      const translatedLabel = translate(`app.lab_cat.${normKey}`, m.group)
      seen.set(normKey, translatedLabel)
    }
  }
  const rank = (key: string) => {
    const i = GROUP_ORDER.indexOf(key)
    return i === -1 ? GROUP_ORDER.length : i
  }
  return [...seen].sort(([a], [b]) => rank(a) - rank(b))
}

export function filterLabMarkers(
  markers: readonly LabMarker[],
  filter: string,
  hrtEnabled: boolean,
): LabMarker[] {
  const activeFilter = !hrtEnabled && filter === 'hrt_panel' ? 'all' : filter
  const matched = markers.filter((m) => {
    if (activeFilter === 'all') return true
    if (activeFilter === 'main') return m.freshness !== 'archive'
    if (activeFilter === 'out') return isLatestMarker(m) && isOutOfRangeMarker(m)
    if (activeFilter === 'retest') return m.freshness === 'retest'
    if (activeFilter === 'archive') return m.freshness === 'archive'
    return normalizeGroupKey(m.groupKey) === activeFilter
  })
  const latestOut: LabMarker[] = []
  const olderOut: LabMarker[] = []
  const inRange: LabMarker[] = []
  for (const m of matched) {
    if (!isOutOfRangeMarker(m)) inRange.push(m)
    else if (isLatestMarker(m)) latestOut.push(m)
    else olderOut.push(m)
  }
  return [...latestOut, ...olderOut, ...inRange]
}

/** Group archived markers by draw date (newest draw first). */
export function groupArchiveByDate(
  markers: readonly LabMarker[],
  fallbackIso: string,
): { dateIso: string; items: LabMarker[] }[] {
  const map = new Map<string, LabMarker[]>()
  for (const m of markers) {
    const d = m.dateIso ?? fallbackIso
    const bucket = map.get(d)
    if (bucket !== undefined) bucket.push(m)
    else map.set(d, [m])
  }
  return [...map.entries()]
    .sort(([a], [b]) => b.localeCompare(a))
    .map(([dateIso, items]) => ({ dateIso, items }))
}

/** Keeps the selected marker synced with the filtered list on desktop, or leaves mobile collapsed when filtered out. */
export function pickSelectedMarker(
  visible: readonly LabMarker[],
  selected: string | null,
  desktop: boolean,
): string | null {
  if (visible.length === 0) return null
  if (selected !== null && visible.some((m) => m.id === selected)) return selected
  return desktop ? (visible[0]?.id ?? null) : null
}
