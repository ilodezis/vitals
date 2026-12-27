import { useRef, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, InvalidError, ok } from '@/api/client'
import { useOwnerTodayIso } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { DateField } from '@/components/controls/DateField'
import { TextButton } from '@/components/controls/Marks'
import { PrimaryButton, type PrimaryButtonHandle } from '@/components/controls/PrimaryButton'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { parseLocaleNumber } from '@/lib/format'
import { useConflictMutation } from '@/lib/useConflictMutation'
import { refreshMedical } from './recordsQuery'
import { emptyRow, rowProblem } from './review'
import type { LabMarker } from './types'

/** One lab value typed in by hand. A marker that already has results brings its unit along. */
export function MarkerForm({ markers, onClose }: { markers: readonly LabMarker[]; onClose: () => void }) {
  const { t } = useT()
  const queryClient = useQueryClient()
  const today = useOwnerTodayIso()
  const button = useRef<PrimaryButtonHandle>(null)
  const [date, setDate] = useState(today)
  const [row, setRow] = useState(emptyRow)
  const [lab, setLab] = useState('')
  const [note, setNote] = useState('')
  const [tried, setTried] = useState(false)
  const problem = tried ? rowProblem(row) : null

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      const value = parseLocaleNumber(row.value)
      if (rowProblem(row) !== null || value === undefined) {
        setTried(true)
        throw new InvalidError(row.marker.trim() === '' || value === undefined ? t('app.labs.manual_required') : t('app.med.problem.bad_rows'))
      }
      await ok(
        api.POST('/api/v1/labs/results', {
          body: {
            date,
            marker: row.marker.trim(),
            value,
            unit: row.unit.trim() || null,
            refLow: parseLocaleNumber(row.refLow) ?? null,
            refHigh: parseLocaleNumber(row.refHigh) ?? null,
            labName: lab.trim() || null,
            note: note.trim() || null,
            override,
          },
        }),
      )
      refreshMedical(queryClient)
    },
    fallbackErrorMessage: t('app.save_failed'),
  })

  const set = (change: Partial<typeof row>) => {
    conflict.clearConflict()
    setRow({ ...row, ...change })
  }
  const field = (key: 'value' | 'unit' | 'refLow' | 'refHigh', label: string, bad: boolean) => (
    <label className="field">
      <span className="flabel">{label}</span>
      <input
        className="input"
        inputMode={key === 'unit' ? undefined : 'decimal'}
        value={row[key]}
        aria-invalid={bad || undefined}
        onChange={(e) => set({ [key]: e.target.value })}
      />
    </label>
  )

  return (
    <div className="panel fpanel med-form">
      <div className="panel-h">
        <h3>{t('app.labs.manual_title')}</h3>
        <button type="button" className="ibtn" onClick={onClose} aria-label={t('common.close')}>
          <Icon name="x" />
        </button>
      </div>
      <div className="form">
        <div className="form-g2">
          <label className="field med-name">
            <span className="flabel">{t('app.med.row_name')}</span>
            <input
              className="input"
              list="med-markers"
              placeholder={t('app.labs.marker_ph')}
              value={row.marker}
              aria-invalid={problem === 'marker' || undefined}
              onChange={(e) => {
                const known = markers.find((m) => m.name.toLowerCase() === e.target.value.trim().toLowerCase())
                set({ marker: e.target.value, unit: row.unit === '' && known !== undefined ? known.unit : row.unit })
              }}
            />
          </label>
          <label className="field">
            <span className="flabel">{t('app.med.lab_date')}</span>
            <DateField value={date} max={today} invalid={tried && date === ''} onChange={setDate} />
          </label>
          {field('value', t('app.med.row_value'), problem === 'value')}
          {field('unit', t('app.med.row_unit'), false)}
          {field('refLow', t('app.med.row_low'), problem === 'range')}
          {field('refHigh', t('app.med.row_high'), problem === 'range')}
          <label className="field">
            <span className="flabel">{t('app.med.lab_name')}</span>
            <input className="input" placeholder={t('app.labs.clinic_ph')} value={lab} onChange={(e) => setLab(e.target.value)} />
          </label>
          <label className="field">
            <span className="flabel">{t('app.labs.note_label')}</span>
            <input className="input" placeholder={t('app.labs.note_ph')} value={note} onChange={(e) => setNote(e.target.value)} />
          </label>
        </div>
        <ConflictAlert violations={conflict.violations} onFix={conflict.clearConflict} onSaveAnyway={() => button.current?.press({ override: true })} />
        {conflict.problem !== null && <Alert tone="warn">{conflict.problem}</Alert>}
        <div className="form-acts">
          <PrimaryButton ref={button} disabled={date === ''} onPress={conflict.submit} onDone={onClose}>
            {t('common.save')}
          </PrimaryButton>
          <TextButton onClick={onClose}>{t('common.cancel')}</TextButton>
        </div>
      </div>
    </div>
  )
}
