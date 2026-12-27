import { useEffect, useMemo, useState } from 'react'
import { Alert } from '@/components/controls/Alert'
import { TextButton } from '@/components/controls/Marks'
import { OverlayDialog } from '@/components/controls/OverlayDialog'
import { Segmented } from '@/components/controls/Segmented'
import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { DocReview, type SavedDoc } from './DocReview'
import { DropZone } from './DropZone'
import { PageViewer } from './PageViewer'
import { MAX_FILES, nextToReview, suggestOneDocument, unsavedDocs, type QueueDoc } from './uploadQueue'
import { useObjectUrls } from './useObjectUrls'
import type { UploadQueue } from './useUploadQueue'

interface WorkspaceProps {
  queue: UploadQueue
  /** Photos waiting for an answer: the pages of one document, or several. */
  photos: File[]
  onPhotos: (groups: File[][]) => void
  /** Files that could not be taken, a line for each. */
  rejected: readonly string[]
  over: boolean
  catalog: ReadonlySet<string>
  onPick: () => void
  /** Everything is dealt with or thrown away; `saved` is what was added. */
  onClose: (saved: SavedDoc[]) => void
}

/** Where uploads are checked: the documents in a strip on top, the scan beside its data on a desktop,
 *  one or the other on a phone. Nothing is saved until its button is pressed. */
export function UploadReviewWorkspace({ queue, photos, onPhotos, rejected, over, catalog, onPick, onClose }: WorkspaceProps) {
  const { t } = useT()
  const { desktop } = useLayout()
  const { docs } = queue
  const [picked, setPicked] = useState<number | null>(null)
  const [side, setSide] = useState<'data' | 'scan'>('data')
  const [leaving, setLeaving] = useState(false)
  const [saved, setSaved] = useState<SavedDoc[]>([])
  const [finished, setFinished] = useState<number | null>(null)

  const doc = docs.find((d) => d.id === picked) ?? docs.find((d) => d.status !== 'saved') ?? null
  const unsaved = unsavedDocs(docs).length + (photos.length > 0 ? 1 : 0)

  useEffect(() => {
    if (unsaved === 0) return
    const warn = (e: BeforeUnloadEvent) => e.preventDefault()
    window.addEventListener('beforeunload', warn)
    return () => window.removeEventListener('beforeunload', warn)
  }, [unsaved])

  const requestClose = () => {
    if (unsaved === 0) onClose(saved)
    else setLeaving(true)
  }
  /** The document is finished: open the next one, or close when it was the last. Returns whether the
   *  review goes on; closing it clears the queue by itself. */
  const moveOn = (from: number): boolean => {
    const next = nextToReview(docs, from)
    setSide('data')
    if (next !== null) setPicked(next)
    else if (photos.length === 0) {
      onClose(saved)
      return false
    }
    return true
  }
  const discard = (gone: QueueDoc) => {
    if (moveOn(gone.id)) queue.drop([gone])
  }
  // The save button says "Recorded" for a moment before it lets go, and meanwhile another document may
  // have been read: the way on is chosen from what is there when it is over.
  useEffect(() => {
    if (finished === null) return
    setFinished(null)
    moveOn(finished)
  }, [finished])

  return (
    <OverlayDialog label={t('app.med.studio')} onClose={requestClose} className="studio">
      <header className="sd-head">
        <h2>{t('app.med.studio')}</h2>
        {photos.length === 0 && doc !== null && doc.name !== '' && <span className="sd-file">{doc.name}</span>}
        <button type="button" className="ibtn" aria-label={t('app.close')} title={t('app.close')} onClick={requestClose}>
          <Icon name="x" />
        </button>
      </header>

      {leaving && (
        <div className="sd-leave">
          <Alert
            tone="block"
            actions={
              <>
                <TextButton onClick={() => setLeaving(false)}>{t('app.med.close_no')}</TextButton>
                <TextButton danger onClick={() => onClose(saved)}>
                  {t('app.med.close_yes')}
                </TextButton>
              </>
            }
          >
            {t('app.med.close_ask', { n: unsaved })}
          </Alert>
        </div>
      )}
      {rejected.length > 0 && (
        <div className="sd-leave">
          <Alert tone="warn">
            {rejected.map((line) => (
              <div key={line}>{line}</div>
            ))}
          </Alert>
        </div>
      )}

      {docs.length > 0 && <QueueStrip docs={docs} current={photos.length > 0 ? null : (doc?.id ?? null)} onOpen={setPicked} onAdd={onPick} />}

      {photos.length > 0 ? (
        <GroupStep photos={photos} onPhotos={onPhotos} />
      ) : doc === null ? (
        <div className="sd-empty">
          <DropZone onPick={onPick} />
        </div>
      ) : (
        <>
          {!desktop && (
            <Segmented
              className="sd-side"
              label={t('app.med.view_label')}
              value={side}
              onChange={setSide}
              options={[
                { id: 'data', label: t('app.med.view_data') },
                { id: 'scan', label: t('app.med.view_scan') },
              ]}
            />
          )}
          <div className="sd-body">
            <div className="sd-scan" hidden={!desktop && side !== 'scan'}>
              <DocScan key={doc.id} doc={doc} />
            </div>
            <div className="sd-data" hidden={!desktop && side !== 'data'}>
              {doc.draft !== null && (doc.status === 'ready' || doc.status === 'saved') ? (
                <DocReview
                  key={doc.id}
                  doc={doc}
                  draft={doc.draft}
                  queue={queue}
                  catalog={catalog}
                  onSaved={(one) => {
                    setSaved((all) => [...all, one])
                    setPicked(doc.id)
                  }}
                  onNext={() => setFinished(doc.id)}
                  onDiscard={() => discard(doc)}
                />
              ) : doc.status === 'failed' ? (
                <div className="sd-wait">
                  <Icon name="warn" />
                  <p>{doc.error}</p>
                  <div className="form-acts sd-wait-acts">
                    {!doc.final && (
                      <TextButton icon="sync" onClick={() => queue.retry(doc)}>
                        {t('app.med.retry')}
                      </TextButton>
                    )}
                    <TextButton icon="edit" onClick={() => queue.byHand(doc)}>
                      {t('app.med.by_hand')}
                    </TextButton>
                    <TextButton icon="trash" onClick={() => discard(doc)}>
                      {t('app.med.drop_doc')}
                    </TextButton>
                  </div>
                </div>
              ) : (
                <div className="sd-wait" aria-live="polite">
                  <span className="sd-spin" aria-hidden="true" />
                  <p>{doc.status === 'queued' ? t('app.med.waiting') : t('app.med.reading')}</p>
                  <small>{t('app.med.reading_sub')}</small>
                </div>
              )}
            </div>
          </div>
        </>
      )}
      {over && <div className="drop-veil">{t('app.med.drop_now')}</div>}
    </OverlayDialog>
  )
}

/** The scan: the server's pages once it has them, before that the photos as they were picked. */
function DocScan({ doc }: { doc: QueueDoc }) {
  const { t } = useT()
  const [page, setPage] = useState(0)
  const local = useMemo(() => (doc.staged.length > 0 ? [] : doc.files.filter((f) => f.type.startsWith('image/'))), [doc.staged.length, doc.files])
  const urls = useObjectUrls(local)
  const pages = doc.staged.length > 0 ? doc.staged.flatMap((f) => f.previewUrls) : urls
  // Which file the open page belongs to, for its download.
  let left = page
  const file = doc.staged.find((f) => {
    if (left < f.previewUrls.length) return true
    left -= f.previewUrls.length
    return false
  })
  return (
    <PageViewer
      pages={pages}
      page={page}
      onPage={setPage}
      empty={doc.status === 'queued' || doc.status === 'parsing' ? t('app.med.pages_later') : undefined}
      actions={
        file !== undefined && (
          <a className="ibtn" href={file.downloadUrl} download={file.originalName ?? ''} aria-label={t('app.med.download')} title={t('app.med.download')}>
            <Icon name="download" />
          </a>
        )
      }
    />
  )
}

function QueueStrip({ docs, current, onOpen, onAdd }: { docs: readonly QueueDoc[]; current: number | null; onOpen: (id: number) => void; onAdd: () => void }) {
  const { t } = useT()
  return (
    <div className="sd-strip" role="group" aria-label={t('app.med.queue')}>
      {docs.map((d) => (
        <button key={d.id} type="button" className={cx('sd-doc', d.status, d.id === current && 'on')} aria-pressed={d.id === current} disabled={d.status === 'saved'} onClick={() => onOpen(d.id)}>
          <span className="sd-doc-i" aria-hidden="true">
            {d.status === 'parsing' ? <span className="sd-spin" /> : <Icon name={d.status === 'saved' ? 'check' : d.status === 'failed' ? 'warn' : 'doc'} />}
          </span>
          <span className="sd-doc-t">
            <b>{d.name}</b>
            <small>{t(`app.med.st.${d.status}`)}</small>
          </span>
        </button>
      ))}
      <TextButton icon="plus" onClick={onAdd}>
        {t('app.med.queue_add')}
      </TextButton>
    </div>
  )
}

/** Several photos at once: the one thing only the person who took them knows. */
function GroupStep({ photos, onPhotos }: { photos: File[]; onPhotos: (groups: File[][]) => void }) {
  const { t } = useT()
  const urls = useObjectUrls(photos)
  const together = suggestOneDocument(photos)
  const fits = photos.length <= MAX_FILES
  const one = () => onPhotos([photos])
  const many = () => onPhotos(photos.map((f) => [f]))
  return (
    <div className="sd-group">
      <h3>{t('app.med.group_title', { n: photos.length })}</h3>
      <p className="sub">{t('app.med.group_sub')}</p>
      <div className="sd-thumbs">
        {photos.map((f, i) => (
          <img key={`${f.name}${i}`} src={urls[i]} alt={f.name} />
        ))}
      </div>
      <div className="form-acts">
        <button type="button" className={together ? 'btn' : 'ghost'} disabled={!fits} onClick={one}>
          {t('app.med.group_one', { n: photos.length })}
        </button>
        <button type="button" className={together ? 'ghost' : 'btn'} onClick={many}>
          {t('app.med.group_many')}
        </button>
      </div>
      <p className="fhint">{fits ? t('app.med.group_wait') : t('app.med.group_limit', { n: MAX_FILES })}</p>
    </div>
  )
}
