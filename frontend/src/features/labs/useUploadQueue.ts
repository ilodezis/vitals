import { useEffect, useEffectEvent, useRef, useState } from 'react'
import { api } from '@/api/client'
import { useOwnerTodayIso } from '@/app/session'
import { useT } from '@/i18n/useT'
import type { Draft } from './review'
import { emptyDraft } from './review'
import { applyParse, newDoc, nextToParse, unsavedDocs, uploadDocument, type QueueDoc } from './uploadQueue'

/** Close an unsaved document on the server: its scan goes, the reading is marked as refused.
 *  Best effort: the screen moves on either way. */
const discardOnServer = (doc: QueueDoc, leaving = false): void => {
  if (doc.staged.length === 0 && doc.rawPayloadId === null) return
  void api
    .POST('/api/v1/medical/discard', {
      // A page on its way out may still finish this one request.
      keepalive: leaving,
      body: { rawPayloadId: doc.rawPayloadId, stagedFiles: doc.staged.map((f) => ({ fileKey: f.fileKey, pageCount: f.pageCount })) },
    })
    .catch(() => undefined)
}

/** The documents on their way in. Reading goes on in the background, a couple at a time, whichever
 *  of them is open for checking. */
export function useUploadQueue() {
  const { t, lang } = useT()
  const today = useOwnerTodayIso()
  const [docs, setDocs] = useState<QueueDoc[]>([])
  const running = useRef(new Map<number, AbortController>())

  const patch = (id: number, change: Partial<QueueDoc> | ((doc: QueueDoc) => QueueDoc)) =>
    setDocs((all) => all.map((d) => (d.id !== id ? d : typeof change === 'function' ? change(d) : { ...d, ...change })))

  useEffect(() => {
    for (const doc of nextToParse(docs)) {
      if (running.current.has(doc.id)) continue
      const control = new AbortController()
      running.current.set(doc.id, control)
      patch(doc.id, { status: 'parsing', error: null })
      void uploadDocument(doc.files, control.signal)
        .then((res) => patch(doc.id, (d) => applyParse(d, res, { today, lang, fallback: t('app.upload_failed') })))
        .catch(() => patch(doc.id, { status: 'failed', error: t('app.upload_failed') }))
        .finally(() => running.current.delete(doc.id))
    }
  }, [docs])

  // Closing the tab over an unsaved document (the browser has asked) leaves no scan behind.
  const discardUnsaved = useEffectEvent((e: PageTransitionEvent) => {
    if (!e.persisted) for (const doc of unsavedDocs(docs)) discardOnServer(doc, true)
  })
  useEffect(() => {
    window.addEventListener('pagehide', discardUnsaved)
    return () => window.removeEventListener('pagehide', discardUnsaved)
  }, [])

  // Leaving the screen for good stops what is still being sent.
  useEffect(() => {
    const controls = running.current
    return () => controls.forEach((c) => c.abort())
  }, [])

  const drop = (gone: readonly QueueDoc[]) => {
    for (const doc of gone) {
      running.current.get(doc.id)?.abort()
      if (doc.status !== 'saved') discardOnServer(doc)
    }
    setDocs((all) => all.filter((d) => !gone.some((g) => g.id === d.id)))
  }

  return {
    docs,
    patch,
    drop,
    /** Put documents in line; each group of files is one document. Returns the first one's id. */
    add: (groups: File[][]): number | null => {
      const fresh = groups.filter((g) => g.length > 0).map(newDoc)
      setDocs((all) => [...all, ...fresh])
      return fresh[0]?.id ?? null
    },
    retry: (doc: QueueDoc) => {
      discardOnServer(doc)
      patch(doc.id, { status: 'queued', staged: [], rawPayloadId: null, error: null })
    },
    byHand: (doc: QueueDoc) => patch(doc.id, { status: 'ready', error: null, draft: emptyDraft('record', today) }),
    edit: (id: number, change: (draft: Draft) => Draft) => patch(id, (d) => (d.draft === null ? d : { ...d, draft: change(d.draft) })),
  }
}

export type UploadQueue = ReturnType<typeof useUploadQueue>
