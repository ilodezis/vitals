import { parseIsoDate, shortDate } from '@/lib/dates'
import { formatCompact, formatNumber, formatPercent, type Lang } from '@/lib/format'
import type { components } from '@/api/schema'

export type MeasurementRow = components['schemas']['BodyMeasurementItem']

/** Finds the latest manual/tape measurement row (ignoring BIA scans). */
export function findLastTape(measurements: readonly MeasurementRow[]): MeasurementRow | null {
  return measurements.find((m) => m.source !== 'scan') ?? null
}

/** Explicit example placeholder so empty fields never look like already-saved readings. */
export function formatExamplePlaceholder(
  value: number | null | undefined,
  lang: Lang,
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  if (value == null) return ''
  return t('app.weight.example_val', { value: formatCompact(value, lang) })
}

/** Formats saved tape dimensions and body-fat percentage for the summary line above the form. */
export function lastTapeParts(
  m: Pick<MeasurementRow, 'neck_cm' | 'waist_cm' | 'hips_cm' | 'body_fat_pct'>,
  female: boolean,
  lang: Lang,
  t: (key: string, params?: Record<string, string | number>) => string,
): string[] {
  return [
    m.neck_cm != null ? `${t('app.weight.neck_short')} ${formatNumber(m.neck_cm, lang)}` : null,
    m.waist_cm != null ? `${t('app.weight.waist_short')} ${formatNumber(m.waist_cm, lang)}` : null,
    female && m.hips_cm != null ? `${t('app.weight.hips_short')} ${formatNumber(m.hips_cm, lang)}` : null,
    m.body_fat_pct != null ? formatPercent(m.body_fat_pct, lang, 1) : null,
  ].filter((part): part is string => part !== null)
}

/** Formats body-fat percentage with its method label and optional measurement date. */
export function formatBodyFatLine(
  pct: number,
  source: string | null | undefined,
  dateIso: string | null | undefined,
  lang: Lang,
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  const fat = formatPercent(pct, lang, 1)
  const meta = [source?.trim() || null, dateIso ? shortDate(parseIsoDate(dateIso), lang) : null]
    .filter((part): part is string => part !== null)
    .join(', ')
  return meta === '' ? t('app.weight.fat', { fat }) : t('app.weight.fat_from', { fat, source: meta })
}
