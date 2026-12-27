import { clockTime, formatCompact, type Lang } from '@/lib/format'

export const PLURAL_SIGNAL_UNITS = new Set(['glasses', 'shots', 'serving'])

/** Resolve singular/plural label for known countable signal units; leave unknown units untouched. */
export function resolveSignalUnit(
  unit: string,
  value: number,
  t: (key: string) => string,
  plural: (n: number, one: string, few: string, many: string) => string,
): string {
  const key = unit.trim().toLowerCase()
  if (!PLURAL_SIGNAL_UNITS.has(key)) return unit
  if (!Number.isInteger(value)) return t(`app.signal_unit.${key}.few`)
  return plural(
    Math.abs(value),
    t(`app.signal_unit.${key}.one`),
    t(`app.signal_unit.${key}.few`),
    t(`app.signal_unit.${key}.many`),
  )
}

/** The value of a logged signal as written by the person: "3", "0,25", "7,5 ч" — no padded ",0". */
export function signalValue(
  value: number,
  unit: string | null | undefined,
  lang: Lang,
  formatUnit?: (unit: string, value: number) => string,
): string {
  const number = formatCompact(value, lang, 2)
  if (!unit) return number
  const resolved = formatUnit ? formatUnit(unit, value) : unit
  return `${number} ${resolved}`
}

/** The time a signal was logged, to the minute. */
export const signalTime = (time: string): string => clockTime(time)
