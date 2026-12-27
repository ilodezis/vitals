import { useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, failText, ok } from '@/api/client'
import { useOwnerTodayIso } from '@/app/session'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { DateField } from '@/components/controls/DateField'
import { Disclosure } from '@/components/controls/Disclosure'
import { TextButton } from '@/components/controls/Marks'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { addDays, parseIsoDate, toIsoDate } from '@/lib/dates'
import { formatNumber, precisionForRange } from '@/lib/format'
import { Lightbox, type ScanPage } from './Lightbox'
import { nearbyResults } from './nearby'
import { formatLabUnit } from './notes'
import { recordDate } from './recordDate'
import { RecordForm } from './RecordForm'
import { attachFiles, refreshMedical, type RecordDetail } from './recordsQuery'
import { ACCEPT, MAX_FILES, sortFiles } from './uploadQueue'
import { labsQuery } from './useLabsView'

interface RecordCardProps {
  record: RecordDetail
  onDeleted: () => void
  /** Show a marker in the other tab. */
  onMarker: (name: string) => void
}

/** Everything about one report: what it says, what to do about it, and its scans. */
export function RecordCard({ record, onDeleted, onMarker }: RecordCardProps) {
  const { t, lang } = useT()
  const queryClient = useQueryClient()
  const picker = useRef<HTMLInputElement>(null)
  const [editing, setEditing] = useState(false)
  const [planning, setPlanning] = useState(false)
  const [open, setOpen] = useState<'body' | 'nearby' | null>(null)
  const [shown, setShown] = useState<number | null>(null)
  const [adding, setAdding] = useState(false)

  const pages: ScanPage[] = record.files.flatMap((f) => f.previewUrls.map((src) => ({ src, downloadUrl: f.downloadUrl, name: f.originalName ?? null })))
  const date = (iso: string) => recordDate(iso, lang)

  const remove = async () => {
    try {
      await ok(api.DELETE('/api/v1/records/{record_id}', { params: { path: { record_id: record.id } } }))
      toast(t('common.deleted'))
      onDeleted()
      refreshMedical(queryClient)
    } catch (err) {
      toast(failText(err, t('app.delete_failed')), { icon: 'warn' })
    }
  }
  const removeFile = async (fileId: number) => {
    try {
      await ok(api.DELETE('/api/v1/records/{record_id}/files/{file_id}', { params: { path: { record_id: record.id, file_id: fileId } } }))
      refreshMedical(queryClient)
    } catch (err) {
      toast(failText(err, t('app.delete_failed')), { icon: 'warn' })
    }
  }
  const addFiles = async (picked: File[]) => {
    const { images, pdfs, rejected } = sortFiles(picked)
    for (const r of rejected) toast(t(`app.med.rejected_${r.reason}`, { name: r.name }), { icon: 'warn' })
    const files = [...pdfs, ...images].slice(0, MAX_FILES)
    if (files.length === 0) return
    setAdding(true)
    try {
      await attachFiles(record.id, files)
      refreshMedical(queryClient)
    } catch (err) {
      toast(failText(err, t('app.upload_failed')), { icon: 'warn' })
    } finally {
      setAdding(false)
    }
  }

  if (editing) return <RecordForm record={record} onClose={() => setEditing(false)} onSaved={() => setEditing(false)} />

  return (
    <article className="panel rec-card">
      <header className="rec-head">
        <h3>{record.title}</h3>
        <p className="sub">{[date(record.date), t(`enum.record_kind.${record.kind}`), record.specialty].filter(Boolean).join(' · ')}</p>
        {(record.doctor || record.clinic) && <p className="sub">{[record.doctor, record.clinic].filter(Boolean).join(' · ')}</p>}
      </header>

      {record.summary && <p className="rec-lead">{record.summary}</p>}
      <TextBlock title={t('app.med.f_findings')} text={record.findings} />
      <TextBlock
        title={t('app.med.f_recommendations')}
        text={record.recommendations}
        action={
          !planning && (
            <TextButton icon="plus" onClick={() => setPlanning(true)}>
              {t('app.med.to_plan')}
            </TextButton>
          )
        }
      />
      {record.followUpDate && (
        <p className="rec-follow">
          <Icon name="cal" />
          <span>
            {t('app.med.f_follow_up')}: <b>{date(record.followUpDate)}</b>
          </span>
        </p>
      )}
      {planning ? (
        <PlanStepForm record={record} onClose={() => setPlanning(false)} />
      ) : (
        !record.recommendations && (
          <TextButton icon="plus" className="rec-plan" onClick={() => setPlanning(true)}>
            {t('app.med.to_plan')}
          </TextButton>
        )
      )}

      <section className="rec-scans">
        {pages.length > 0 && (
          <div className="ribbon">
            {pages.map((p, i) => (
              <button key={p.src} type="button" className="rec-page" aria-label={t('app.med.page_of', { n: i + 1, total: pages.length })} onClick={() => setShown(i)}>
                <img src={p.src} alt="" loading="lazy" decoding="async" />
              </button>
            ))}
          </div>
        )}
        {record.files.map((f) => (
          <div key={f.id} className="rec-file">
            <a href={f.downloadUrl} download={f.originalName ?? ''} title={t('app.med.download')}>
              <Icon name="download" />
              <span>{f.originalName ?? t('app.med.download')}</span>
            </a>
            <ConfirmButton
              label={t('common.delete')}
              confirmLabel={t('app.med.file_delete', { name: f.originalName ?? '' })}
              onConfirm={() => removeFile(f.id)}
            />
          </div>
        ))}
        <input
          ref={picker}
          type="file"
          accept={ACCEPT}
          multiple
          hidden
          onChange={(e) => {
            const files = Array.from(e.target.files ?? [])
            e.target.value = ''
            void addFiles(files)
          }}
        />
        <TextButton icon={adding ? 'sync' : 'plus'} spinning={adding} disabled={adding} className="rec-add" onClick={() => picker.current?.click()}>
          {adding ? t('app.med.file_adding') : t('app.med.file_add')}
        </TextButton>
      </section>

      {record.nearbyLabsCount > 0 && (
        <Disclosure open={open === 'nearby'} onToggle={() => setOpen(open === 'nearby' ? null : 'nearby')} title={t('app.med.nearby')} count={record.nearbyLabsCount}>
          <NearbyLabs dateIso={record.date} onMarker={onMarker} />
        </Disclosure>
      )}
      {record.body && (
        <Disclosure open={open === 'body'} onToggle={() => setOpen(open === 'body' ? null : 'body')} title={t('app.med.f_body')}>
          <p className="rec-body">{record.body}</p>
        </Disclosure>
      )}

      <footer className="rec-acts">
        <TextButton icon="edit" onClick={() => setEditing(true)}>
          {t('common.edit')}
        </TextButton>
        <ConfirmButton text label={t('common.delete')} confirmLabel={t('app.med.delete_ask')} onConfirm={remove} />
      </footer>
      {shown !== null && <Lightbox pages={pages} start={shown} onClose={() => setShown(null)} />}
    </article>
  )
}

function TextBlock({ title, text, action }: { title: string; text?: string | null; action?: ReactNode }) {
  if (!text) return null
  return (
    <section className="rec-block">
      <div className="rec-block-h">
        <h4>{title}</h4>
        {action}
      </div>
      <p>{text}</p>
    </section>
  )
}

function NearbyLabs({ dateIso, onMarker }: { dateIso: string; onMarker: (name: string) => void }) {
  const { t, lang } = useT()
  const view = useQuery(labsQuery).data
  return (
    <div className="rows rec-labs">
      {nearbyResults(view?.markers ?? [], dateIso).map(({ marker: m, value, out, dateIso: day }) => (
        <button key={`${m.id}${day}`} type="button" className="row r-kv tight" onClick={() => onMarker(m.name)}>
          <span className="t plain">{m.name}</span>
          <span className={cx('v', out && 'bad')}>
            {formatNumber(value, lang, precisionForRange(value, m.lo, m.hi, m.decimals))}
            <span className="u">{formatLabUnit(m.unit)}</span>
            {out && <span className="sr-only">{t(value < m.lo ? 'app.labs.status.low' : 'app.labs.status.high')}</span>}
          </span>
        </button>
      ))}
    </div>
  )
}

/** A dated step out of what the report advises. */
function PlanStepForm({ record, onClose }: { record: RecordDetail; onClose: () => void }) {
  const { t } = useT()
  const queryClient = useQueryClient()
  const today = useOwnerTodayIso()
  const advice = (record.recommendations ?? '').split('\n')[0]?.trim().replace(/^[\d\s.)•–-]+|[.;,]+$/g, '') ?? ''
  const [title, setTitle] = useState((advice || record.title).slice(0, 200))
  const [date, setDate] = useState(record.followUpDate && record.followUpDate >= today ? record.followUpDate : toIsoDate(addDays(parseIsoDate(today), 7)))
  const save = async () => {
    try {
      await ok(api.POST('/api/v1/steps', { body: { title: title.trim(), date, domain: 'medical', note: record.title } }))
      void queryClient.invalidateQueries({ queryKey: ['today'] })
      toast(t('app.med.to_plan_done'))
      return true
    } catch (err) {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
      return false
    }
  }
  return (
    <div className="rec-step form">
      <label className="field">
        <span className="flabel">{t('app.med.to_plan_title')}</span>
        <input className="input" maxLength={200} value={title} onChange={(e) => setTitle(e.target.value)} />
      </label>
      <label className="field">
        <span className="flabel">{t('app.med.f_date')}</span>
        <DateField value={date} min={today} onChange={setDate} />
      </label>
      <div className="form-acts">
        <PrimaryButton disabled={title.trim() === '' || date === ''} onPress={save} onDone={onClose}>
          {t('app.med.to_plan_save')}
        </PrimaryButton>
        <TextButton onClick={onClose}>{t('common.cancel')}</TextButton>
      </div>
    </div>
  )
}
