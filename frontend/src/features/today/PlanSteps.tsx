import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, failText, ok } from '@/api/client'
import { useSession } from '@/app/session'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { DateField } from '@/components/controls/DateField'
import { TextButton } from '@/components/controls/Marks'
import { PrimaryButton } from '@/components/controls/PrimaryButton'
import { Section } from '@/components/controls/Section'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { domainName } from '@/i18n/domainName'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { longDate, parseIsoDate } from '@/lib/dates'
import { stepDomains, stepWhen } from './stepRules'
import type { PlanStep } from './types'

type Editing = 'new' | number | null

/** What is planned next, with dates: closed or moved right here, or from the bot's message. */
export function PlanSteps({ steps, today, className }: { steps: PlanStep[]; today: string; className?: string }) {
  const { t } = useT()
  const [editing, setEditing] = useState<Editing>(null)
  const close = () => setEditing(null)
  return (
    <Section
      className={className}
      title={t('app.steps.title')}
      meta={
        <span className="acts">
          <TextButton icon="plus" onClick={() => setEditing('new')}>
            {t('app.steps.add')}
          </TextButton>
        </span>
      }
    >
      {editing === 'new' && <StepForm steps={steps} today={today} onClose={close} />}
      {steps.length === 0 ? (
        editing !== 'new' && <p className="sub empty-line">{t('app.steps.empty')}</p>
      ) : (
        <div className="rows">
          {steps.map((step) =>
            editing === step.id ? (
              <StepForm key={step.id} step={step} steps={steps} today={today} onClose={close} />
            ) : (
              <StepRow key={step.id} step={step} onEdit={() => setEditing(step.id)} />
            ),
          )}
        </div>
      )}
    </Section>
  )
}

function useStepAction() {
  const { t } = useT()
  const queryClient = useQueryClient()
  return async (work: () => Promise<unknown>, done: string, undo?: () => void): Promise<boolean> => {
    try {
      await work()
      toast(done, undo === undefined ? {} : { undo })
      return true
    } catch (err) {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
      return false
    } finally {
      void queryClient.invalidateQueries({ queryKey: ['today'] })
    }
  }
}

function StepRow({ step, onEdit }: { step: PlanStep; onEdit: () => void }) {
  const { t, lang, plural } = useT()
  const act = useStepAction()
  const [busy, setBusy] = useState(false)
  const patch = (body: { status?: 'open' | 'done'; postpone_days?: number; date?: string }) =>
    ok(api.PATCH('/api/v1/steps/{step_id}', { params: { path: { step_id: step.id } }, body }))
  const run = async (work: Promise<boolean>) => {
    setBusy(true)
    await work
    setBusy(false)
  }

  const near = stepWhen(step)
  const when =
    near === null
      ? longDate(parseIsoDate(step.date), lang)
      : t(near.key, {
          n: near.days,
          days: plural(near.days, t('app.today.days.one'), t('app.today.days.few'), t('app.today.days.many')),
        })
  const parts = [when, step.remind_at, step.waiting_for === null ? null : t('app.steps.after', { title: step.waiting_for }), step.note]

  return (
    <div className={cx('row step', step.waiting_for !== null && 'waiting')}>
      <button type="button" className="step-main" onClick={onEdit}>
        <span className="t">{step.title}</span>
        <span className={cx('m', step.due && step.days_left < 0 && 'warn')}>{parts.filter(Boolean).join(' · ')}</span>
      </button>
      <span className="acts">
        <TextButton
          disabled={busy}
          onClick={() =>
            void run(act(() => patch({ postpone_days: 1 }), t('app.steps.moved'), () => void act(() => patch({ date: step.date }), t('app.steps.restored'))))
          }
        >
          {t('app.steps.plus_day')}
        </TextButton>
        <button
          type="button"
          className="ibtn"
          aria-label={t('app.steps.done')}
          title={t('app.steps.done')}
          disabled={busy || step.waiting_for !== null}
          onClick={() =>
            void run(act(() => patch({ status: 'done' }), t('app.steps.closed'), () => void act(() => patch({ status: 'open' }), t('app.steps.restored'))))
          }
        >
          <Icon name="check" />
        </button>
      </span>
    </div>
  )
}

function StepForm({ step, steps, today, onClose }: { step?: PlanStep; steps: PlanStep[]; today: string; onClose: () => void }) {
  const { t, tOr } = useT()
  const { enabled_modules: modules } = useSession()
  const act = useStepAction()
  const [title, setTitle] = useState(step?.title ?? '')
  const [date, setDate] = useState(step?.date ?? today)
  const [remindAt, setRemindAt] = useState(step?.remind_at ?? '')
  const [domain, setDomain] = useState(step?.domain ?? 'timeline')
  const [after, setAfter] = useState(step?.after_step_id == null ? '' : String(step.after_step_id))
  const [note, setNote] = useState(step?.note ?? '')
  const others = steps.filter((other) => other.id !== step?.id)

  const save = async () => {
    if (title.trim() === '' || date === '') {
      toast(t('app.steps.need_title'), { icon: 'warn' })
      return false
    }
    const body = {
      title: title.trim(),
      date,
      domain,
      remind_at: remindAt || null,
      note: note.trim() || null,
      after_step_id: after === '' ? null : Number(after),
    }
    return act(
      () =>
        step === undefined
          ? ok(api.POST('/api/v1/steps', { body }))
          : ok(api.PATCH('/api/v1/steps/{step_id}', { params: { path: { step_id: step.id } }, body })),
      t('common.saved'),
    )
  }
  const remove = async (id: number) => {
    const gone = await act(() => ok(api.DELETE('/api/v1/steps/{step_id}', { params: { path: { step_id: id } } })), t('common.deleted'))
    if (gone) onClose()
  }

  return (
    <div className="row-edit">
      <label className="field">
        <span className="flabel">{t('app.steps.field_title')}</span>
        <input className="input" maxLength={200} value={title} onChange={(e) => setTitle(e.target.value)} />
      </label>
      <div className="two">
        <label className="field">
          <span className="flabel">{t('app.steps.field_date')}</span>
          <DateField value={date} onChange={setDate} />
        </label>
        <label className="field">
          <span className="flabel">{t('app.steps.field_time')}</span>
          <input type="time" className="input" value={remindAt} onChange={(e) => setRemindAt(e.target.value)} />
        </label>
      </div>
      <div className="two">
        <label className="field">
          <span className="flabel">{t('app.steps.field_domain')}</span>
          <select className="input" value={domain} onChange={(e) => setDomain(e.target.value)}>
            {stepDomains(modules, domain).map((d) => (
              <option key={d} value={d}>
                {d === 'timeline' ? t('app.steps.domain_other') : domainName({ t, tOr }, d)}
              </option>
            ))}
          </select>
        </label>
        <label className="field">
          <span className="flabel">{t('app.steps.field_after')}</span>
          <select className="input" value={after} onChange={(e) => setAfter(e.target.value)}>
            <option value="">{t('app.steps.after_none')}</option>
            {step?.waiting_for != null && !others.some((o) => String(o.id) === after) && <option value={after}>{step.waiting_for}</option>}
            {others.map((other) => (
              <option key={other.id} value={other.id}>
                {other.title}
              </option>
            ))}
          </select>
        </label>
      </div>
      <label className="field">
        <span className="flabel">{t('app.steps.field_note')}</span>
        <input className="input" value={note} onChange={(e) => setNote(e.target.value)} />
        <p className="fhint">{t('app.steps.hint')}</p>
      </label>
      <div className="edit-acts">
        <PrimaryButton onPress={save} onDone={onClose}>
          {t('common.save')}
        </PrimaryButton>
        <TextButton onClick={onClose}>{t('common.cancel')}</TextButton>
        {step !== undefined && <ConfirmButton text label={t('common.delete')} onConfirm={() => remove(step.id)} />}
      </div>
    </div>
  )
}
