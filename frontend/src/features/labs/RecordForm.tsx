import { useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, ok } from '@/api/client'
import { useOwnerTodayIso } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { TextButton } from '@/components/controls/Marks'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { useConflictMutation } from '@/lib/useConflictMutation'
import { RecordFieldset } from './RecordFieldset'
import { refreshMedical, type RecordDetail } from './recordsQuery'
import { emptyRecord, recordBody, type RecordFields } from './review'

const fieldsOf = (r: RecordDetail): RecordFields => ({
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

/** A report typed in by hand, or one being corrected. */
export function RecordForm({ record, onClose, onSaved }: { record?: RecordDetail; onClose: () => void; onSaved: (id: number) => void }) {
  const { t } = useT()
  const queryClient = useQueryClient()
  const today = useOwnerTodayIso()
  const [fields, setFields] = useState<RecordFields>(() => (record === undefined ? emptyRecord(today) : fieldsOf(record)))
  const [tried, setTried] = useState(false)
  // Read when the button lets go, long after the press that saved it.
  const savedId = useRef<number | null>(null)
  const problem = fields.title.trim() === '' ? 'no_title' : fields.date === '' ? 'no_date' : null

  const save = useConflictMutation({
    mutationFn: async (): Promise<number> => {
      if (record !== undefined) {
        await ok(api.PATCH('/api/v1/records/{record_id}', { params: { path: { record_id: record.id } }, body: recordBody(fields) }))
        return record.id
      }
      return (await ok(api.POST('/api/v1/records', { body: { ...recordBody(fields), override: false } }))).record.id
    },
    onSuccess: (id) => {
      refreshMedical(queryClient)
      savedId.current = id
    },
    fallbackErrorMessage: t('app.save_failed'),
  })

  return (
    <div className="panel fpanel med-form">
      <div className="panel-h">
        <h3>{record === undefined ? t('app.med.new_record') : t('app.med.edit_record')}</h3>
        <button type="button" className="ibtn" onClick={onClose} aria-label={t('common.close')}>
          <Icon name="x" />
        </button>
      </div>
      <RecordFieldset
        value={fields}
        showProblems={tried}
        onChange={(next) => {
          save.clearConflict()
          setFields(next)
        }}
      />
      {record === undefined && <p className="fhint med-form-hint">{t('app.med.files_later')}</p>}
      {tried && problem !== null && <Alert tone="warn">{t(`app.med.problem.${problem}`)}</Alert>}
      {save.problem !== null && <Alert tone="warn">{save.problem}</Alert>}
      <div className="form-acts">
        <PrimaryButton
          onPress={async (context) => {
            setTried(true)
            return problem === null && save.submit(context)
          }}
          onDone={() => {
            if (savedId.current !== null) onSaved(savedId.current)
          }}
        >
          {t('common.save')}
        </PrimaryButton>
        <TextButton onClick={onClose}>{t('common.cancel')}</TextButton>
      </div>
    </div>
  )
}
