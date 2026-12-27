import { OptionGroup } from '@/components/controls/Choices'
import { DateField } from '@/components/controls/DateField'
import { useT } from '@/i18n/useT'
import { RECORD_KINDS, type RecordFields, type RecordKind } from './review'

type TextField = 'specialty' | 'doctor' | 'clinic' | 'summary' | 'findings' | 'recommendations' | 'body'

const LIMITS: Partial<Record<TextField, number>> = { specialty: 64, doctor: 128, clinic: 128 }

/** The fields of a doctor's report: the same in the review of an upload, by hand and in an edit. */
export function RecordFieldset({ value, onChange, showProblems = false }: { value: RecordFields; onChange: (next: RecordFields) => void; showProblems?: boolean }) {
  const { t } = useT()
  const set = (change: Partial<RecordFields>) => onChange({ ...value, ...change })
  const line = (key: TextField) => (
    <label className="field">
      <span className="flabel">{t(`app.med.f_${key}`)}</span>
      <input className="input" maxLength={LIMITS[key]} value={value[key]} onChange={(e) => set({ [key]: e.target.value })} />
    </label>
  )
  const text = (key: TextField, rows: number) => (
    <label className="field">
      <span className="flabel">{t(`app.med.f_${key}`)}</span>
      <textarea className="input med-text" rows={rows} value={value[key]} onChange={(e) => set({ [key]: e.target.value })} />
    </label>
  )

  return (
    <div className="form">
      <label className="field">
        <span className="flabel">{t('app.med.f_title')}</span>
        <input
          className="input"
          maxLength={200}
          placeholder={t('app.med.f_title_ph')}
          value={value.title}
          aria-invalid={(showProblems && value.title.trim() === '') || undefined}
          onChange={(e) => set({ title: e.target.value })}
        />
      </label>
      <div className="field">
        <span className="flabel">{t('app.med.f_kind')}</span>
        <OptionGroup
          label={t('app.med.f_kind')}
          value={value.kind}
          onChange={(id) => set({ kind: id as RecordKind })}
          options={RECORD_KINDS.map((id) => ({ id, label: t(`enum.record_kind.${id}`) }))}
        />
      </div>
      <div className="form-g2">
        <label className="field">
          <span className="flabel">{t('app.med.f_date')}</span>
          <DateField value={value.date} invalid={showProblems && value.date === ''} onChange={(date) => set({ date })} />
        </label>
        {line('specialty')}
        {line('doctor')}
        {line('clinic')}
      </div>
      {text('summary', 2)}
      {text('findings', 3)}
      {text('recommendations', 3)}
      <label className="field med-follow">
        <span className="flabel">{t('app.med.f_follow_up')}</span>
        <DateField value={value.followUpDate} placeholder="—" onChange={(followUpDate) => set({ followUpDate })} />
      </label>
      {text('body', 5)}
    </div>
  )
}
