import { useLayoutEffect, useMemo, useRef, useState } from 'react'
import { TextButton } from '@/components/controls/Marks'
import { Segmented } from '@/components/controls/Segmented'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { useBack } from '@/components/shell/navigation'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { useScreen } from '@/components/shell/ScreenFrame'
import { useT } from '@/i18n/useT'
import type { SavedDoc } from './DocReview'
import { MarkerForm } from './MarkerForm'
import { MarkersPane } from './MarkersPane'
import { useMedicalParams, type MedicalTab } from './medicalParams'
import { RecordForm } from './RecordForm'
import { RecordsPane } from './RecordsPane'
import { ACCEPT, sortFiles } from './uploadQueue'
import { UploadReviewWorkspace } from './UploadReviewWorkspace'
import { useFileDrop } from './useFileDrop'
import { useLabsView } from './useLabsView'
import { useUploadQueue } from './useUploadQueue'
import './labs.css'
import './records.css'
import './studio.css'

/** The medical screen: the lab values and the doctors' reports, two halves of one file, and the one
 *  way in for a document of either kind. */
export default function LabsScreen() {
  const { t } = useT()
  const view = useLabsView()
  const { desktop } = useLayout()
  const { back } = useScreen()
  const goBack = useBack()
  const { params, onTop, go } = useMedicalParams()
  const picker = useRef<HTMLInputElement>(null)

  const queue = useUploadQueue()
  const [studio, setStudio] = useState(false)
  const [photos, setPhotos] = useState<File[]>([])
  const [rejected, setRejected] = useState<string[]>([])
  const [form, setForm] = useState<MedicalTab | null>(null)
  // A report opened from the list goes back to the list; one opened by a link goes back where it came from.
  const [fromList, setFromList] = useState(false)
  const listTop = useRef(0)

  const catalog = useMemo(
    () => new Set([...view.catalog.map((c) => c.name.toLowerCase()), ...view.markers.map((m) => m.name.toLowerCase())]),
    [view.catalog, view.markers],
  )
  const names = useMemo(() => [...new Set([...view.catalog.map((c) => c.name), ...view.markers.map((m) => m.name)])], [view.catalog, view.markers])

  const take = (files: File[]) => {
    const sorted = sortFiles(files)
    setRejected(sorted.rejected.map((r) => t(`app.med.rejected_${r.reason}`, { name: r.name })))
    queue.add(sorted.pdfs.map((f) => [f]))
    const waiting = [...photos, ...sorted.images]
    if (waiting.length > 1) setPhotos(waiting)
    else queue.add(waiting.map((f) => [f]))
    setStudio(true)
  }
  const over = useFileDrop(onTop, take)
  const pick = () => picker.current?.click()

  const closeStudio = (saved: SavedDoc[]) => {
    queue.drop(queue.docs)
    setStudio(false)
    setPhotos([])
    setRejected([])
    if (saved.length === 0) return
    const records = saved.flatMap((s) => (s.recordId === null ? [] : [s.recordId]))
    const markers = saved.reduce((sum, s) => sum + s.markers, 0)
    const what = [records.length > 0 && t('app.med.saved_records', { n: records.length }), markers > 0 && t('app.med.saved_markers', { n: markers })]
    toast(t('app.med.saved_sum', { what: what.filter(Boolean).join(', ') }))
    if (saved.some((s) => s.scanLost)) toast(t('app.med.attach_failed'), { icon: 'warn' })
    go(records.length === 0 ? { tab: 'markers', record: null, marker: null } : { tab: 'records', record: desktop ? (records[0] ?? null) : null, marker: null })
  }

  const setTab = (tab: MedicalTab) => {
    setForm(null)
    go({ tab, record: null, marker: null })
  }
  const scroller = () => picker.current?.closest('.screen') ?? null
  const openRecord = (id: number | null) => {
    if (id !== null) listTop.current = scroller()?.scrollTop ?? 0
    setFromList(id !== null)
    go({ tab: 'records', record: id, marker: null }, { push: id !== null && !desktop })
  }

  // On a phone an open report is a screen of its own: the bar leads back, the tabs step aside.
  const reading = !desktop && params.tab === 'records' && params.record !== null && form === null
  // It opens from its top, and the list comes back where it was left.
  useLayoutEffect(() => {
    const el = scroller()
    if (el !== null && !desktop) el.scrollTop = reading ? 0 : listTop.current
  }, [reading])
  const leaveRecord = fromList ? () => goBack() : back === null ? () => openRecord(null) : undefined
  const addLabel = params.tab === 'markers' ? t('app.med.add_marker') : t('app.med.add_record')

  return (
    <>
      <input
        ref={picker}
        type="file"
        accept={ACCEPT}
        multiple
        hidden
        onChange={(e) => {
          const files = Array.from(e.target.files ?? [])
          e.target.value = ''
          if (files.length > 0) take(files)
        }}
      />
      <datalist id="med-markers">
        {names.map((name) => (
          <option key={name} value={name} />
        ))}
      </datalist>

      <TopBar
        title={t('nav.labs')}
        onBack={reading ? leaveRecord : undefined}
        backLabel={reading && leaveRecord !== undefined ? t('app.med.back_list') : undefined}
        right={
          !reading && (
            <>
              <button type="button" className="ibtn" onClick={pick} aria-label={t('app.med.upload')} title={t('app.med.upload')}>
                <Icon name="upload" />
              </button>
              <button type="button" className="ibtn" onClick={() => setForm(params.tab)} aria-label={addLabel} title={addLabel}>
                <Icon name="plus" />
              </button>
            </>
          )
        }
      />
      {!reading && (
        <>
          <Mast
            screen="labs"
            actions={
              <div className="labs-acts">
                <TextButton icon="upload" onClick={() => setStudio(true)}>
                  {t('app.med.upload')}
                </TextButton>
                <TextButton icon="plus" onClick={() => setForm(params.tab)}>
                  {addLabel}
                </TextButton>
              </div>
            }
          />
          <Headline title={t('nav.labs')} />
          <Segmented
            className="med-tabs"
            label={t('app.med.tabs_label')}
            value={params.tab}
            onChange={setTab}
            options={[
              { id: 'markers', label: t('app.med.tab_markers') },
              { id: 'records', label: t('app.med.tab_records') },
            ]}
          />
        </>
      )}

      {form === 'markers' && <MarkerForm markers={view.markers} onClose={() => setForm(null)} />}
      {form === 'records' && (
        <RecordForm
          onClose={() => setForm(null)}
          onSaved={(id) => {
            setForm(null)
            openRecord(id)
          }}
        />
      )}

      {params.tab === 'markers' ? (
        <MarkersPane key={params.marker} view={view} marker={params.marker} onPick={pick} />
      ) : (
        <RecordsPane selected={params.record} onSelect={openRecord} onMarker={(marker) => go({ tab: 'markers', record: null, marker }, { push: true })} onPick={pick} />
      )}

      {over && !studio && <div className="drop-veil">{t('app.med.drop_now')}</div>}
      {studio && (
        <UploadReviewWorkspace
          queue={queue}
          photos={photos}
          onPhotos={(groups) => {
            queue.add(groups)
            setPhotos([])
          }}
          rejected={rejected}
          over={over}
          catalog={catalog}
          onPick={pick}
          onClose={closeStudio}
        />
      )}
    </>
  )
}
