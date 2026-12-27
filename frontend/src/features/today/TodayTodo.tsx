import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, failText, ok } from '@/api/client'
import { TextButton } from '@/components/controls/Marks'
import { Section } from '@/components/controls/Section'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { openLogSheet } from '@/components/sheet/logSheetStore'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { longDate, parseIsoDate } from '@/lib/dates'
import { PlanSteps } from './PlanSteps'
import type { PlanStep, TodayTodoItem } from './types'

/** Unified "To do" list: plan steps, active skincare routine, and next due GLP-1 injection. */
export function TodayTodo({
  todo,
  steps,
  today,
  className,
}: {
  todo: readonly TodayTodoItem[]
  steps: PlanStep[]
  today: string
  className?: string
}) {
  const { t, lang } = useT()
  const queryClient = useQueryClient()
  const [busyId, setBusyId] = useState<string | null>(null)
  const [stepsExpanded, setStepsExpanded] = useState(false)

  const extraItems = todo.filter((item) => item.kind !== 'step')
  const stepItems = todo.filter((item) => item.kind === 'step')

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: ['today'] })
    void queryClient.invalidateQueries({ queryKey: ['skincare'] })
  }

  const toggleSkincare = async (item: TodayTodoItem) => {
    if (item.skincare_slot == null || item.product_id == null) return
    setBusyId(item.id)
    try {
      await ok(
        api.POST('/api/v1/skincare/checks', {
          body: {
            date: item.due_date ?? today,
            slot: item.skincare_slot as 'morning' | 'evening',
            productId: item.product_id,
            done: !item.done,
            override: false,
          },
        }),
      )
      refresh()
    } catch (err) {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    } finally {
      setBusyId(null)
    }
  }

  const postponeStep = async (stepId: number, prevDate: string) => {
    setBusyId(`step:${stepId}`)
    try {
      await ok(
        api.PATCH('/api/v1/steps/{step_id}', {
          params: { path: { step_id: stepId } },
          body: { postpone_days: 1 },
        }),
      )
      toast(t('app.steps.moved'), {
        undo: () =>
          void api
            .PATCH('/api/v1/steps/{step_id}', {
              params: { path: { step_id: stepId } },
              body: { date: prevDate },
            })
            .then(() => refresh()),
      })
      refresh()
    } catch (err) {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    } finally {
      setBusyId(null)
    }
  }

  const closeStep = async (stepId: number) => {
    setBusyId(`step:${stepId}`)
    try {
      await ok(
        api.PATCH('/api/v1/steps/{step_id}', {
          params: { path: { step_id: stepId } },
          body: { status: 'done' },
        }),
      )
      toast(t('app.steps.closed'), {
        undo: () =>
          void api
            .PATCH('/api/v1/steps/{step_id}', {
              params: { path: { step_id: stepId } },
              body: { status: 'open' },
            })
            .then(() => refresh()),
      })
      refresh()
    } catch (err) {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    } finally {
      setBusyId(null)
    }
  }

  // When there are no skincare/GLP-1 entries, render PlanSteps directly so editing/adding stays identical.
  if (extraItems.length === 0 && stepItems.length === 0) {
    return <PlanSteps className={className} steps={steps} today={today} />
  }

  const hasAny = extraItems.length > 0 || stepItems.length > 0

  return (
    <Section
      className={className}
      title={t('app.today.todo_title')}
      meta={
        <TextButton icon="plus" onClick={() => setStepsExpanded((v) => !v)}>
          {t('app.steps.add')}
        </TextButton>
      }
    >
      {!hasAny && <p className="sub empty-line">{t('app.today.todo_empty')}</p>}
      <div className="rows todo-list">
        {extraItems.map((item) => {
          if (item.kind === 'glp1') {
            const sub = Array.from(
              new Set(
                [item.subtitle, item.suggested_site_label ?? item.suggested_site].filter(
                  (part): part is string => Boolean(part && part.trim() !== ''),
                ),
              ),
            ).join(' · ')
            return (
              <div key={item.id} className="row todo-row">
                <button
                  type="button"
                  className="todo-check todo-dose"
                  aria-label={t('app.today.todo_log_dose')}
                  onClick={() => openLogSheet('dose')}
                >
                  <Icon name="syringe" />
                </button>
                <div className="todo-body">
                  <span className="t">{item.title}</span>
                  {sub !== '' && (
                    <span className={cx('m', item.overdue && 'warn')}>{sub}</span>
                  )}
                </div>
                <TextButton onClick={() => openLogSheet('dose')}>
                  {t('app.today.todo_log_dose')}
                </TextButton>
              </div>
            )
          }

          return (
            <div key={item.id} className={cx('row todo-row', item.done && 'is-done')}>
              <button
                type="button"
                className={cx('todo-check', item.done && 'on')}
                aria-label={item.title}
                aria-pressed={item.done}
                disabled={busyId === item.id}
                onClick={() => void toggleSkincare(item)}
              >
                {item.done && <Icon name="check" />}
              </button>
              <div className="todo-body">
                <span className="t">{item.title}</span>
                {item.subtitle && <span className="m">{item.subtitle}</span>}
              </div>
            </div>
          )
        })}

        {stepItems.map((item) => {
          const step = item.step_id != null ? steps.find((s) => s.id === item.step_id) : undefined
          const sub = [
            item.subtitle,
            item.due_date ? longDate(parseIsoDate(item.due_date), lang) : null,
          ]
            .filter(Boolean)
            .join(' · ')
          return (
            <div key={item.id} className={cx('row todo-row todo-step', item.done && 'is-done')}>
              <button
                type="button"
                className={cx('todo-check', item.done && 'on')}
                aria-label={t('app.steps.done')}
                disabled={busyId === item.id || item.step_id == null}
                onClick={() => item.step_id != null && void closeStep(item.step_id)}
              >
                {item.done && <Icon name="check" />}
              </button>
              <div className="todo-body">
                <span className="t">{item.title}</span>
                {sub !== '' && <span className={cx('m', item.overdue && 'warn')}>{sub}</span>}
              </div>
              {step !== undefined && !item.done && (
                <TextButton
                  disabled={busyId === `step:${step.id}`}
                  onClick={() => void postponeStep(step.id, step.date)}
                >
                  {t('app.steps.plus_day')}
                </TextButton>
              )}
            </div>
          )
        })}
      </div>

      {stepsExpanded && (
        <div className="todo-steps-manage">
          <PlanSteps steps={steps} today={today} />
        </div>
      )}
    </Section>
  )
}
