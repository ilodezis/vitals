import { describe, expect, it } from 'vitest'
import {
  createBody,
  draftFrom,
  draftProblem,
  emptyDraft,
  emptyRow,
  markersBody,
  mergeReparse,
  rowProblem,
  rowStatus,
  type Draft,
  type MarkerRow,
  type StagedFile,
  type UploadResponse,
} from './review'

const TODAY = '2026-12-01'
const marker = (over: object = {}) => ({ marker: 'CRP', value: 0, unit: 'mg/l', refLow: 0, refHigh: 5, flag: 'normal', matchedCatalog: true, duplicate: false, ...over })
const lab = (...markers: object[]): UploadResponse['lab'] => ({ date: '2026-11-20', labName: 'Lab', markers: markers.map(marker) })
const record = (over: object = {}): NonNullable<UploadResponse['record']> => ({ date: '2026-11-21', kind: 'imaging', title: 'Knee MRI', followUps: [], ...over })
const row = (over: Partial<MarkerRow> = {}): MarkerRow => ({ ...emptyRow(), marker: 'CRP', value: '1', ...over })
const staged: StagedFile = { fileKey: 'records/a.pdf', mimeType: 'application/pdf', originalName: 'a.pdf', pageCount: 2, sizeBytes: 9, previewUrls: ['/1', '/2'], downloadUrl: '/a' }

describe('the form a document opens with', () => {
  it('follows what the document was recognized as', () => {
    expect(draftFrom({ docType: 'labs', lab: lab({}), record: null }, TODAY, 'en').mode).toBe('labs')
    expect(draftFrom({ docType: 'record', lab: null, record: record() }, TODAY, 'en').mode).toBe('record')
    expect(draftFrom({ docType: 'mixed', lab: lab({}), record: record() }, TODAY, 'en').mode).toBe('both')
    // Called mixed, but there is only one half to it.
    expect(draftFrom({ docType: 'mixed', lab: null, record: record() }, TODAY, 'en').mode).toBe('record')
  })

  it('keeps a zero, and leaves a value that is already saved switched off', () => {
    const d = draftFrom({ docType: 'labs', lab: lab({}, { marker: 'ALT', value: 30, duplicate: true }), record: null }, TODAY, 'en')
    expect(d.rows.map((r) => [r.value, r.refLow, r.include])).toEqual([
      ['0', '0', true],
      ['30', '0', false],
    ])
    expect(markersBody(d)).toEqual([{ marker: 'CRP', value: 0, unit: 'mg/l', refLow: 0, refHigh: 5 }])
  })

  it('writes a number the way the language does', () => {
    expect(draftFrom({ docType: 'labs', lab: lab({ value: 5.1 }), record: null }, TODAY, 'ru').rows[0]?.value).toBe('5,1')
    expect(markersBody(draftFrom({ docType: 'labs', lab: lab({ value: 5.1 }), record: null }, TODAY, 'ru'))[0]?.value).toBe(5.1)
  })

  it('plans a step only when it has a day that is still ahead', () => {
    const d = draftFrom({ docType: 'record', lab: null, record: record({ followUps: [{ title: 'Repeat', date: '2027-01-10' }, { title: 'Rest' }, { title: 'Old', date: '2024-02-01' }] }) }, TODAY, 'en')
    expect(d.followUps.map((f) => f.include)).toEqual([true, false, false])
  })
})

describe('a marker row', () => {
  it('says live where the value sits, at the edges and around zero', () => {
    expect(rowStatus(row({ value: '0', refLow: '0', refHigh: '5' }))).toBe('ok')
    expect(rowStatus(row({ value: '5,1', refLow: '', refHigh: '5' }))).toBe('high')
    expect(rowStatus(row({ value: '-1', refLow: '0' }))).toBe('low')
    expect(rowStatus(row({ value: '', refLow: '0' }))).toBe('none')
    expect(rowStatus(row({ value: '3' }))).toBe('none')
  })

  it('is held back by a broken name, number or range, unless it is switched off', () => {
    expect(rowProblem(row({ marker: ' ' }))).toBe('marker')
    expect(rowProblem(row({ value: '1.2.3' }))).toBe('value')
    expect(rowProblem(row({ value: '0' }))).toBeNull()
    expect(rowProblem(row({ refLow: 'x' }))).toBe('range')
    expect(rowProblem(row({ refLow: '9', refHigh: '1' }))).toBe('range')
    expect(rowProblem(row({ marker: '', include: false }))).toBeNull()
  })
})

describe('what stands in the way of saving', () => {
  const draft = (over: Partial<Draft>): Draft => ({ ...emptyDraft('labs', TODAY), ...over })
  const titled = { ...emptyDraft('record', TODAY).record, title: 'Visit' }

  it('names the first thing to fix', () => {
    expect(draftProblem(draft({}))).toBe('no_rows')
    expect(draftProblem(draft({ rows: [row({ value: '' })] }))).toBe('bad_rows')
    expect(draftProblem(draft({ rows: [row()], labDate: '' }))).toBe('no_date')
    expect(draftProblem(draft({ mode: 'record' }))).toBe('no_title')
    expect(draftProblem(draft({ mode: 'record', record: titled, followUps: [{ key: 1, include: true, title: 'x', date: '', domain: null }] }))).toBe('bad_step')
  })

  it('does not look at the half that is not being saved', () => {
    expect(draftProblem(draft({ rows: [row()] }))).toBeNull()
    expect(draftProblem(draft({ mode: 'record', record: titled, rows: [row({ value: '' })] }))).toBeNull()
    expect(draftProblem(draft({ mode: 'both', record: titled }))).toBeNull()
  })
})

describe('the request', () => {
  const both = draftFrom({ docType: 'mixed', lab: lab({}), record: record({ followUps: [{ title: 'Repeat', date: '2027-01-10', domain: 'labs' }, { title: 'Later' }] }) }, TODAY, 'en')

  it('carries the report, its files, the chosen steps and the markers together', () => {
    const body = createBody(both, [staged], 7, true)
    expect(body).toMatchObject({
      title: 'Knee MRI',
      kind: 'imaging',
      rawPayloadId: 7,
      specialty: null,
      files: [{ fileKey: 'records/a.pdf', mimeType: 'application/pdf', originalName: 'a.pdf', pageCount: 2, sizeBytes: 9 }],
      createPlanSteps: [{ title: 'Repeat', date: '2027-01-10', domain: 'labs', note: 'Knee MRI' }],
      labConfirm: { date: '2026-11-20', override: true, markers: [{ marker: 'CRP', value: 0 }] },
    })
    expect(body.files?.[0]).not.toHaveProperty('previewUrls')
  })

  it('leaves the markers out of a report saved alone', () => {
    expect(createBody({ ...both, mode: 'record' }, [], null, false).labConfirm).toBeNull()
  })
})

describe('reading again', () => {
  const typed: Draft = { ...emptyDraft('both', TODAY), rows: [row({ value: '42' })], record: { ...emptyDraft('both', TODAY).record, title: 'Mine' } }

  it('replaces only the part that was asked for', () => {
    const next = mergeReparse(typed, 'labs', { lab: lab({ value: 3 }), record: record() }, TODAY, 'en')
    expect(next.rows.map((r) => r.value)).toEqual(['3'])
    expect(next.record.title).toBe('Mine')
  })

  it('keeps everything when nothing was found', () => {
    expect(mergeReparse(typed, 'labs', { lab: null, record: null }, TODAY, 'en')).toBe(typed)
    expect(mergeReparse(typed, 'record', { lab: null, record: null }, TODAY, 'en')).toBe(typed)
  })
})
