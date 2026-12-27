import { useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, ok } from '@/api/client'
import { useOwnerTodayIso } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { DateField } from '@/components/controls/DateField'
import { TextButton } from '@/components/controls/Marks'
import { PrimaryButton, type PrimaryButtonHandle } from '@/components/controls/PrimaryButton'
import { Segmented } from '@/components/controls/Segmented'
import { Switch } from '@/components/controls/Switch'
import { useT } from '@/i18n/useT'
import { useConflictMutation } from '@/lib/useConflictMutation'
import { MarkerRows } from './MarkerRows'
import { RecordFieldset } from './RecordFieldset'
import { attachFiles, refreshMedical } from './recordsQuery'
import { createBody, draftProblem, includedRows, markersBody, mergeReparse, type Draft, type ReviewMode } from './review'
import type { QueueDoc } from './uploadQueue'
import type { UploadQueue } from './useUploadQueue'

/** What one document added, for the closing line. */
export interface SavedDoc {
  markers: number
  recordId: number | null
  /** The report was saved but its scan did not make it. */
  scanLost: boolean
}

interface DocReviewProps {
  doc: QueueDoc
  draft: Draft
  queue: UploadQueue
  catalog: ReadonlySet<string>
  onSaved: (saved: SavedDoc) => void
  /** The "Recorded" of the button has been shown: move on. */
  onNext: () => void
  onDiscard: () => void
}

/** The form a document is checked in: what it is, its fields, and the one button that saves it. */
export function DocReview({ doc, draft, queue, catalog, onSaved, onNext, onDiscard }: DocReviewProps) {
  const { t, lang } = useT()
  const queryClient = useQueryClient()
  const today = useOwnerTodayIso()
  const button = useRef<PrimaryButtonHandle>(null)
  const [tried, setTried] = useState(false)
  const [reparsing, setReparsing] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)

  const problem = draftProblem(draft)
  const rows = includedRows(draft).length
  const edit = (change: Partial<Draft>) => {
    conflict.clearConflict()
    queue.edit(doc.id, (d) => ({ ...d, edited: true, ...change }))
  }

  const conflict = useConflictMutation({
    mutationFn: async ({ override }): Promise<SavedDoc> => {
      if (draft.mode === 'labs') {
        const res = await ok(
          api.POST('/api/v1/labs/confirm', {
            body: { date: draft.labDate, labName: draft.labName.trim() || null, rawPayloadId: doc.rawPayloadId, markers: markersBody(draft), override },
          }),
        )
        return { markers: res.created, recordId: null, scanLost: false }
      }
      const res = await ok(api.POST('/api/v1/records', { body: createBody(draft, doc.staged, doc.rawPayloadId, override) }))
      // Filled in by hand after a failed reading: the server has not kept the scan, so it goes now.
      const scanLost = doc.staged.length === 0 && !(await attachFiles(res.record.id, doc.files).then(() => true, () => false))
      return { markers: res.createdLabCount, recordId: res.record.id, scanLost }
    },
    onSuccess: (saved) => {
      queue.patch(doc.id, { status: 'saved' })
      onSaved(saved)
      refreshMedical(queryClient)
    },
    fallbackErrorMessage: t('app.save_failed'),
  })

  const save = async ({ override }: { override: boolean }): Promise<boolean> => {
    setNotice(null)
    if (problem !== null) {
      setTried(true)
      return false
    }
    return conflict.submit({ override })
  }

  const reparse = async () => {
    setReparsing(true)
    setNotice(null)
    conflict.clearConflict()
    const parts = draft.mode === 'both' ? (['labs', 'record'] as const) : ([draft.mode] as const)
    try {
      for (const part of parts) {
        const res = await ok(
          api.POST('/api/v1/medical/reparse', {
            body: {
              mode: part,
              rawPayloadId: doc.rawPayloadId,
              stagedFiles: doc.staged.map(({ fileKey, mimeType, originalName, pageCount }) => ({ fileKey, mimeType, originalName, pageCount })),
            },
          }),
        )
        if (!res.ok) {
          setNotice(res.message ?? t('app.med.reparse_failed'))
          break
        }
        if ((part === 'labs' ? res.lab : res.record) == null) setNotice(t(`app.med.reparse_none_${part}`))
        queue.patch(doc.id, (d) => ({
          ...d,
          rawPayloadId: res.rawPayloadId ?? d.rawPayloadId,
          draft: d.draft === null ? null : { ...mergeReparse(d.draft, part, res, today, lang), edited: false },
        }))
      }
    } catch {
      setNotice(t('app.med.reparse_failed'))
    } finally {
      setReparsing(false)
    }
  }

  const modes: ReviewMode[] = ['labs', 'record', 'both']
  const saveLabel = draft.mode === 'record' || (draft.mode === 'both' && rows === 0) ? t('app.med.save_record') : t(`app.med.save_${draft.mode}`, { n: rows })

  return (
    <>
      <div className="sd-form" inert={reparsing || doc.status === 'saved'} aria-busy={reparsing}>
        <div className="sd-mode">
          <div className="field">
            <span className="flabel">{t('app.med.mode_label')}</span>
            <Segmented
              label={t('app.med.mode_label')}
              value={draft.mode}
              onChange={(mode) => edit({ mode, edited: draft.edited })}
              options={modes.map((id) => ({ id, label: t(`app.med.mode.${id}`) }))}
            />
          </div>
          {doc.staged.length > 0 &&
            (draft.edited ? (
              <ConfirmButton text icon="sync" label={t('app.med.reparse')} confirmLabel={t('app.med.reparse_ask')} onConfirm={reparse} />
            ) : (
              <TextButton icon="sync" spinning={reparsing} onClick={() => void reparse()}>
                {reparsing ? t('app.med.reparse_busy') : t('app.med.reparse')}
              </TextButton>
            ))}
        </div>

        {notice !== null && <Alert tone="info">{notice}</Alert>}

        {draft.mode !== 'record' && (
          <section className="sd-part">
            <h3>{t('app.med.mode.labs')}</h3>
            <div className="form-g2">
              <label className="field">
                <span className="flabel">{t('app.med.lab_date')}</span>
                <DateField value={draft.labDate} invalid={tried && draft.labDate === ''} onChange={(labDate) => edit({ labDate })} />
              </label>
              <label className="field">
                <span className="flabel">{t('app.med.lab_name')}</span>
                <input className="input" value={draft.labName} onChange={(e) => edit({ labName: e.target.value })} />
              </label>
            </div>
            <MarkerRows rows={draft.rows} catalog={catalog} showProblems={tried} onChange={(next) => edit({ rows: next })} />
          </section>
        )}

        {draft.mode !== 'labs' && (
          <section className="sd-part">
            <h3>{t('app.med.mode.record')}</h3>
            <RecordFieldset value={draft.record} showProblems={tried} onChange={(record) => edit({ record })} />
            {draft.followUps.length > 0 && (
              <div className="sd-steps">
                <h4>{t('app.med.steps')}</h4>
                <p className="fhint">{t('app.med.steps_sub')}</p>
                {draft.followUps.map((step) => {
                  const patch = (change: Partial<typeof step>) => edit({ followUps: draft.followUps.map((f) => (f.key === step.key ? { ...f, ...change } : f)) })
                  return (
                    <div key={step.key} className="sd-step">
                      <Switch checked={step.include} onChange={(include) => patch({ include })}>
                        {step.title}
                      </Switch>
                      {step.include && (
                        <DateField value={step.date} invalid={tried && step.date === ''} placeholder={t('app.med.f_date')} onChange={(date) => patch({ date })} />
                      )}
                    </div>
                  )
                })}
              </div>
            )}
          </section>
        )}
      </div>

      <div className="sd-foot">
        {tried && problem !== null && <Alert tone="warn">{t(`app.med.problem.${problem}`)}</Alert>}
        {conflict.problem !== null && <Alert tone="warn">{conflict.problem}</Alert>}
        <ConflictAlert violations={conflict.violations} onFix={conflict.clearConflict} onSaveAnyway={() => button.current?.press({ override: true })} />
        <div className="sd-foot-acts">
          <ConfirmButton text icon="trash" label={t('app.med.drop_doc')} confirmLabel={t('app.med.drop_doc_ask')} disabled={doc.status === 'saved'} onConfirm={onDiscard} />
          <PrimaryButton ref={button} disabled={reparsing} onPress={save} onDone={onNext}>
            {saveLabel}
          </PrimaryButton>
        </div>
      </div>
    </>
  )
}
