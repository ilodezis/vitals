import { longDate, parseIsoDate, shortDate } from '@/lib/dates'
import type { Lang } from '@/lib/format'

const year = (text: string, iso: string, lang: Lang): string => `${text}${lang === 'en' ? ',' : ''} ${iso.slice(0, 4)}`

/** A report's date in full: reports are kept for years, so the year is always there. */
export const recordDate = (iso: string, lang: Lang): string => year(longDate(parseIsoDate(iso), lang), iso, lang)

/** The same for a row of the list: this year's go without it. */
export function recordDateShort(iso: string, todayIso: string, lang: Lang): string {
  const text = shortDate(parseIsoDate(iso), lang)
  return iso.slice(0, 4) === todayIso.slice(0, 4) ? text : year(text, iso, lang)
}
