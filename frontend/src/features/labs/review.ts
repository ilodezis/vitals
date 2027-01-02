import type { components } from '@/api/schema'
import { parseLocaleNumber, type Lang } from '@/lib/format'

type Schemas = components['schemas']
export type StagedFile = Schemas['MedicalStagedFile']
export type UploadResponse = Schemas['MedicalUploadResponse']
export type RecordKind = Schemas['MedicalRecordKind']

/** What a document is saved as: lab values, a doctor's report, or the two at once. */
export type ReviewMode = 'labs' | 'record' | 'both'

export const RECORD_KINDS: readonly RecordKind[] = ['consultation', 'imaging', 'prescription', 'discharge', 'certificate', 'other']

/** One lab value under review. Numbers stay the text that was typed until the document is saved:
 *  parsing on every key would turn a typed "0" or "0," into nothing. */
export interface MarkerRow {
  key: number
  include: boolean
  marker: string
  value: string
  unit: string
  refLow: string
  refHigh: string
  /** The marker is one the catalog knows; false once it is renamed by hand. */
  matchedCatalog: boolean
  /** The same value of the same marker is already saved for this date. */
  duplicate: boolean
}

export interface FollowUp {
  key: number
  include: boolean
  title: string
  date: string
  domain: string | null
}

export interface RecordFields {
  date: string
  kind: RecordKind
  title: string
  specialty: string
  doctor: string
  clinic: string
  summary: string
  findings: string
  recommendations: string
  body: string
  followUpDate: string
}

export interface Draft {
  mode: ReviewMode
  labDate: string
  labName: string
  rows: MarkerRow[]
  record: RecordFields
  followUps: FollowUp[]
  /** Something was typed over what was read: reading again would lose it. */
  edited: boolean
}

let nextKey = 1
const newKey = (): number => nextKey++

/** A number as the field shows it: the language's decimal mark, no grouping, zero kept. */
export const numberText = (value: number | null | undefined, lang: Lang): string =>
  value === null || value === undefined ? '' : lang === 'ru' ? String(value).replace('.', ',') : String(value)

export const emptyRow = (): MarkerRow => ({
  key: newKey(),
  include: true,
  marker: '',
  value: '',
  unit: '',
  refLow: '',
  refHigh: '',
  matchedCatalog: false,
  duplicate: false,
})

export const emptyRecord = (today: string): RecordFields => ({
  date: today,
  kind: 'consultation',
  title: '',
  specialty: '',
  doctor: '',
  clinic: '',
  summary: '',
  findings: '',
  recommendations: '',
  body: '',
  followUpDate: '',
})

export const emptyDraft = (mode: ReviewMode, today: string): Draft => ({
  mode,
  labDate: today,
  labName: '',
  rows: [],
  record: emptyRecord(today),
  followUps: [],
  edited: false,
})

const rowsOf = (lab: NonNullable<UploadResponse['lab']>, lang: Lang): MarkerRow[] =>
  lab.markers.map((m) => ({
    key: newKey(),
    include: !m.duplicate,
    marker: m.marker,
    value: numberText(m.value, lang),
    unit: m.unit ?? '',
    refLow: numberText(m.refLow, lang),
    refHigh: numberText(m.refHigh, lang),
    matchedCatalog: m.matchedCatalog,
    duplicate: m.duplicate,
  }))

const recordOf = (r: NonNullable<UploadResponse['record']>): RecordFields => ({
  date: r.date,
  kind: r.kind,
  title: r.title,
  specialty: r.specialty ?? '',
  doctor: r.doctor ?? '',
  clinic: r.clinic ?? '',
  summary: r.summary ?? '',
  findings: r.findings ?? '',
  recommendations: r.recommendations ?? '',
  body: r.body ?? '',
  followUpDate: r.followUpDate ?? '',
})

const followUpsOf = (r: NonNullable<UploadResponse['record']>, today: string): FollowUp[] =>
  r.followUps.map((f) => ({
    key: newKey(),
    // A step without a day waits for one, and an old document's advice is long past: neither is planned unasked.
    include: f.date != null && f.date >= today,
    title: f.title,
    date: f.date ?? '',
    domain: f.domain ?? null,
  }))

/** The form a freshly read document opens with. */
export function draftFrom(res: Pick<UploadResponse, 'docType' | 'lab' | 'record'>, today: string, lang: Lang): Draft {
  const hasLab = res.lab != null && res.lab.markers.length > 0
  const hasRecord = res.record != null
  const mode: ReviewMode =
    res.docType === 'mixed' && hasLab && hasRecord ? 'both' : res.docType === 'labs' ? 'labs' : res.docType === 'record' ? 'record' : hasLab ? 'labs' : 'record'
  const draft = emptyDraft(mode, res.lab?.date ?? res.record?.date ?? today)
  return {
    ...draft,
    labName: res.lab?.labName ?? '',
    rows: res.lab == null ? [] : rowsOf(res.lab, lang),
    record: res.record == null ? draft.record : recordOf(res.record),
    followUps: res.record == null ? [] : followUpsOf(res.record, today),
  }
}

/** A second reading replaces only the part it was asked for; the other keeps what was typed. */
export function mergeReparse(draft: Draft, part: 'labs' | 'record', res: Pick<UploadResponse, 'lab' | 'record'>, today: string, lang: Lang): Draft {
  if (part === 'labs') {
    if (res.lab == null) return draft
    return { ...draft, labDate: res.lab.date, labName: res.lab.labName ?? draft.labName, rows: rowsOf(res.lab, lang) }
  }
  if (res.record == null) return draft
  return { ...draft, record: recordOf(res.record), followUps: followUpsOf(res.record, today) }
}

export type RowStatus = 'low' | 'high' | 'ok' | 'none'

/** Where the typed value sits against the typed range, live. No range — nothing to say. */
export function rowStatus(row: Pick<MarkerRow, 'value' | 'refLow' | 'refHigh'>): RowStatus {
  const value = parseLocaleNumber(row.value)
  const low = parseLocaleNumber(row.refLow)
  const high = parseLocaleNumber(row.refHigh)
  if (value === undefined || (low === undefined && high === undefined)) return 'none'
  if (low !== undefined && value < low) return 'low'
  if (high !== undefined && value > high) return 'high'
  return 'ok'
}

const badNumber = (text: string): boolean => text.trim() !== '' && parseLocaleNumber(text) === undefined

/** What keeps a row from being saved, or null. A row that is switched off is never in the way. */
export function rowProblem(row: MarkerRow): 'marker' | 'value' | 'range' | null {
  if (!row.include) return null
  if (row.marker.trim() === '') return 'marker'
  if (parseLocaleNumber(row.value) === undefined) return 'value'
  if (badNumber(row.refLow) || badNumber(row.refHigh)) return 'range'
  const low = parseLocaleNumber(row.refLow)
  const high = parseLocaleNumber(row.refHigh)
  return low !== undefined && high !== undefined && low > high ? 'range' : null
}

const savesLabs = (d: Draft): boolean => d.mode !== 'record'
const savesRecord = (d: Draft): boolean => d.mode !== 'labs'

export const includedRows = (d: Draft): MarkerRow[] => (savesLabs(d) ? d.rows.filter((r) => r.include) : [])
export const plannedSteps = (d: Draft): FollowUp[] => (savesRecord(d) ? d.followUps.filter((f) => f.include) : [])

export type DraftProblem = 'no_rows' | 'bad_rows' | 'no_title' | 'no_date' | 'bad_step'

/** The first thing to fix before the document can be saved, or null when it can. */
export function draftProblem(d: Draft): DraftProblem | null {
  const rows = includedRows(d)
  if (d.mode === 'labs' && rows.length === 0) return 'no_rows'
  if (rows.length > 0 && d.labDate === '') return 'no_date'
  if (rows.some((r) => rowProblem(r) !== null)) return 'bad_rows'
  if (savesRecord(d)) {
    if (d.record.title.trim() === '') return 'no_title'
    if (d.record.date === '') return 'no_date'
    if (plannedSteps(d).some((f) => f.title.trim() === '' || f.date === '')) return 'bad_step'
  }
  return null
}

const orNull = (text: string): string | null => (text.trim() === '' ? null : text.trim())

export const markersBody = (d: Draft): Schemas['LabExtractedMarker'][] =>
  includedRows(d).map((r) => ({
    marker: r.marker.trim(),
    value: parseLocaleNumber(r.value),
    unit: orNull(r.unit),
    refLow: parseLocaleNumber(r.refLow) ?? null,
    refHigh: parseLocaleNumber(r.refHigh) ?? null,
  }))

/** The text fields of a report as the API takes them: an emptied field is cleared, not kept. */
export const recordBody = (r: RecordFields) => ({
  date: r.date,
  kind: r.kind,
  title: r.title.trim(),
  specialty: orNull(r.specialty),
  doctor: orNull(r.doctor),
  clinic: orNull(r.clinic),
  summary: orNull(r.summary),
  findings: orNull(r.findings),
  recommendations: orNull(r.recommendations),
  body: orNull(r.body),
  followUpDate: orNull(r.followUpDate),
})

/** The whole document in one request: the report, its files, the plan steps and the lab values. */
export function createBody(d: Draft, staged: readonly StagedFile[], rawPayloadId: number | null, override: boolean): Schemas['MedicalRecordCreate'] {
  const markers = markersBody(d)
  return {
    ...recordBody(d.record),
    rawPayloadId,
    files: staged.map(({ fileKey, mimeType, originalName, pageCount, sizeBytes }) => ({ fileKey, mimeType, originalName, pageCount, sizeBytes })),
    createPlanSteps: plannedSteps(d).map((f) => ({ title: f.title.trim(), date: f.date, domain: f.domain ?? 'medical', note: orNull(d.record.title) })),
    override,
    labConfirm: markers.length === 0 ? null : { date: d.labDate, labName: orNull(d.labName), markers, override },
  }
}
