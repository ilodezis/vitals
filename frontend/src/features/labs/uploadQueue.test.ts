import { afterEach, describe, expect, it, vi } from 'vitest'
import type { UploadResponse } from './review'
import { applyParse, MAX_FILE_BYTES, newDoc, nextToParse, nextToReview, sortFiles, suggestOneDocument, uploadDocument, type DocStatus } from './uploadQueue'

const file = (name: string, type = 'image/jpeg', lastModified = 0) => new File(['x'], name, { type, lastModified })
const docs = (...statuses: DocStatus[]) => statuses.map((status) => ({ ...newDoc([file('a.jpg')]), status }))
const answer: UploadResponse = { ok: true, docType: 'labs', stagedFiles: [], rawPayloadId: 3, lab: { date: '2026-11-20', markers: [] } }

describe('sorting what was dropped', () => {
  it('keeps PDFs apart from photos and photos in the order of their numbers', () => {
    const { images, pdfs, rejected } = sortFiles([file('IMG_10.jpg'), file('IMG_2.HEIC', ''), file('x.pdf', 'application/pdf'), file('notes.docx', '')])
    expect(images.map((f) => f.name)).toEqual(['IMG_2.HEIC', 'IMG_10.jpg'])
    expect(pdfs.map((f) => f.name)).toEqual(['x.pdf'])
    expect(rejected).toEqual([{ name: 'notes.docx', reason: 'type' }])
  })

  it('refuses a file over the limit before sending it', () => {
    const big = file('big.pdf', 'application/pdf')
    Object.defineProperty(big, 'size', { value: MAX_FILE_BYTES + 1 })
    expect(sortFiles([big]).rejected).toEqual([{ name: 'big.pdf', reason: 'size' }])
  })
})

describe('one document or several', () => {
  const taken = (...minutes: number[]) => minutes.map((m) => ({ lastModified: m * 60_000 }))
  it('suggests one for photos taken in a row', () => {
    expect(suggestOneDocument(taken(0, 1, 4, 8))).toBe(true)
    expect(suggestOneDocument(taken(0, 1, 40))).toBe(false)
    expect(suggestOneDocument(taken(0))).toBe(false)
    expect(suggestOneDocument(taken(...Array.from({ length: 11 }, () => 0)))).toBe(false)
  })
})

describe('the queue', () => {
  it('reads two at a time, in order', () => {
    const [a, b, c] = docs('queued', 'queued', 'queued')
    expect(nextToParse([a!, b!, c!])).toEqual([a, b])
    expect(nextToParse(docs('parsing', 'parsing', 'queued'))).toEqual([])
    expect(nextToParse(docs('parsing', 'ready', 'queued'))).toHaveLength(1)
  })

  it('goes on to a document that can be checked before one still being read', () => {
    const all = docs('ready', 'parsing', 'saved', 'ready')
    expect(nextToReview(all, all[0]!.id)).toBe(all[3]!.id)
    const rest = docs('failed', 'parsing', 'saved')
    expect(nextToReview(rest, rest[2]!.id)).toBe(rest[1]!.id)
    const over = docs('saved', 'ready')
    expect(nextToReview(over, over[1]!.id)).toBeNull()
  })
})

describe('what a reading comes back as', () => {
  const [doc] = docs('parsing')
  it('opens a form for it', () => {
    expect(applyParse(doc!, answer, { today: '2026-12-01', lang: 'en', fallback: 'failed' })).toMatchObject({ status: 'ready', rawPayloadId: 3, error: null })
  })

  it('is this document’s own failure, with the scan kept for a second try', () => {
    const failed = applyParse(doc!, { ...answer, ok: false, lab: null, reason: 'unreadable', message: 'Blurred' }, { today: '2026-12-01', lang: 'en', fallback: 'failed' })
    expect(failed).toMatchObject({ status: 'failed', error: 'Blurred', final: false, draft: null })
    expect(applyParse(doc!, { ...answer, ok: false, lab: null, reason: 'not_configured' }, { today: '2026-12-01', lang: 'en', fallback: 'failed' })).toMatchObject({ error: 'failed', final: true })
  })
})

describe('sending a document', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('puts all its pages into one request', async () => {
    const fetch = vi.fn(async (_url: string, _init: RequestInit) => new Response(JSON.stringify(answer)))
    vi.stubGlobal('fetch', fetch)
    await uploadDocument([file('1.jpg'), file('2.jpg')], new AbortController().signal)
    expect((fetch.mock.calls[0]![1].body as FormData).getAll('files')).toHaveLength(2)
  })

  it('throws when the server refuses', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{}', { status: 429 })))
    await expect(uploadDocument([file('1.jpg')], new AbortController().signal)).rejects.toMatchObject({ status: 429 })
  })
})
