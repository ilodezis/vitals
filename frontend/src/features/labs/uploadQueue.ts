import { RequestError } from '@/api/client'
import type { Lang } from '@/lib/format'
import type { Draft, StagedFile, UploadResponse } from './review'
import { draftFrom } from './review'

/** What the server takes in one document, and how big a file may be. */
export const MAX_FILES = 10
export const MAX_FILE_BYTES = 25 * 1024 * 1024
export const ACCEPT = '.pdf,.png,.jpg,.jpeg,.webp,.heic,.heif'
/** Documents read at the same time: each is a paid call, and the server is one box. */
export const PARSE_PARALLEL = 2

const TYPES = /\.(pdf|png|jpe?g|webp|heic|heif)$/i
/** A pasted screenshot arrives as `image.png`; one without a name still has a type. */
const isImage = (f: File): boolean => f.type.startsWith('image/') || (!/\.pdf$/i.test(f.name) && TYPES.test(f.name))

export type DocStatus = 'queued' | 'parsing' | 'ready' | 'failed' | 'saved'

export interface QueueDoc {
  id: number
  name: string
  files: File[]
  status: DocStatus
  staged: StagedFile[]
  rawPayloadId: number | null
  draft: Draft | null
  /** Why it could not be read, in the user's language. */
  error: string | null
  /** Recognition is not set up: another try would end the same way. */
  final: boolean
}

let nextId = 1

export const newDoc = (files: File[]): QueueDoc => ({
  id: nextId++,
  name: `${files[0]?.name ?? ''}${files.length > 1 ? ` +${files.length - 1}` : ''}`,
  files,
  status: 'queued',
  staged: [],
  rawPayloadId: null,
  draft: null,
  error: null,
  final: false,
})

export interface SortedFiles {
  /** Photos that may be the pages of one document: the user is asked. */
  images: File[]
  /** A PDF is a document of its own. */
  pdfs: File[]
  rejected: { name: string; reason: 'type' | 'size' }[]
}

/** Split what was dropped, pasted or picked; pages come in the order of their names (IMG_2 before IMG_10). */
export function sortFiles(files: readonly File[]): SortedFiles {
  const out: SortedFiles = { images: [], pdfs: [], rejected: [] }
  for (const f of files) {
    if (!TYPES.test(f.name)) out.rejected.push({ name: f.name, reason: 'type' })
    else if (f.size > MAX_FILE_BYTES) out.rejected.push({ name: f.name, reason: 'size' })
    else if (isImage(f)) out.images.push(f)
    else out.pdfs.push(f)
  }
  out.images.sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }))
  return out
}

/** Photos taken one after another are most likely the pages of one paper. */
const SAME_SITTING_MS = 5 * 60_000

export function suggestOneDocument(images: readonly Pick<File, 'lastModified'>[]): boolean {
  if (images.length < 2 || images.length > MAX_FILES) return false
  const times = images.map((f) => f.lastModified).sort((a, b) => a - b)
  return times.every((t, i) => i === 0 || t - (times[i - 1] as number) <= SAME_SITTING_MS)
}

/** Whether leaving now would lose a document nobody has saved. */
export const unsavedDocs = (docs: readonly QueueDoc[]): QueueDoc[] => docs.filter((d) => d.status !== 'saved')

/** The documents to start reading now, oldest first, without going over the limit. */
export function nextToParse(docs: readonly QueueDoc[]): QueueDoc[] {
  const free = PARSE_PARALLEL - docs.filter((d) => d.status === 'parsing').length
  return free <= 0 ? [] : docs.filter((d) => d.status === 'queued').slice(0, free)
}

/** Where the review goes once `id` is done with: the next one to check, else one still being read,
 *  else one that failed; null when every document is finished. */
export function nextToReview(docs: readonly QueueDoc[], id: number): number | null {
  const at = docs.findIndex((d) => d.id === id)
  const rest = [...docs.slice(at + 1), ...docs.slice(0, Math.max(at, 0))]
  for (const want of [['ready'], ['parsing', 'queued'], ['failed']] as DocStatus[][]) {
    const found = rest.find((d) => want.includes(d.status))
    if (found !== undefined) return found.id
  }
  return null
}

/** What a reading came back as, laid over the document. A refusal is this document's own failure:
 *  the rest of the queue goes on. */
export function applyParse(doc: QueueDoc, res: UploadResponse, context: { today: string; lang: Lang; fallback: string }): QueueDoc {
  const staged = res.stagedFiles
  const rawPayloadId = res.rawPayloadId ?? null
  if (res.ok && (res.lab != null || res.record != null)) {
    return { ...doc, status: 'ready', staged, rawPayloadId, draft: draftFrom(res, context.today, context.lang), error: null, final: false }
  }
  return { ...doc, status: 'failed', staged, rawPayloadId, error: res.message || context.fallback, final: res.reason === 'not_configured' }
}

/** Send one document's files to be read. */
export async function uploadDocument(files: readonly File[], signal: AbortSignal): Promise<UploadResponse> {
  const body = new FormData()
  for (const f of files) body.append('files', f, f.name)
  body.append('hint', 'auto')
  const res = await fetch('/api/v1/medical/upload', { method: 'POST', body, credentials: 'same-origin', signal })
  if (!res.ok) throw new RequestError(res.status)
  return (await res.json()) as UploadResponse
}
