import { useRef, useState } from 'react'
import { useTodayIso } from '@/app/session'
import { useQueryClient } from '@tanstack/react-query'
import { api, failText, InvalidError, ok } from '@/api/client'
import { ActionMenu, ConfirmButton } from '@/components/controls/ConfirmButton'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { Disclosure } from '@/components/controls/Disclosure'
import { Badge, TextButton } from '@/components/controls/Marks'
import { PrimaryButton, type PrimaryButtonHandle } from '@/components/controls/PrimaryButton'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { DomainAlerts } from '@/components/controls/DomainAlerts'
import { Headline, Mast, TopBar } from '@/components/shell/PageHead'
import { useT } from '@/i18n/useT'
import { useConflictMutation } from '@/lib/useConflictMutation'
import type { SupplementItem } from './types'
import { useSupplementsView } from './useSupplementsView'
import { switchDate } from './since'
import { CUSTOM, joinTiming, splitTiming, TIMING_CHOICES, timingWorthShowing } from './timing'
import './supplements.css'

export default function SupplementsScreen() {
  const { t, tOr, lang } = useT()
  const todayIso = useTodayIso()
  const view = useSupplementsView()
  const queryClient = useQueryClient()

  const [formOpen, setFormOpen] = useState(false)
  const [editingItem, setEditingItem] = useState<SupplementItem | null>(null)
  const [archOpen, setArchOpen] = useState(false)
  const saveButtonRef = useRef<PrimaryButtonHandle>(null)

  // Form states
  const [name, setName] = useState('')
  const [dose, setDose] = useState('')
  const [timing, setTiming] = useState('morning')
  const [timingCustom, setTimingCustom] = useState('')
  const [evidence, setEvidence] = useState('')
  const [active, setActive] = useState(true)
  const [contra, setContra] = useState('')
  const [note, setNote] = useState('')

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: ['supplements'] })
    void queryClient.invalidateQueries({ queryKey: ['today'] })
  }

  const saveConflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      if (!name.trim()) {
        throw new InvalidError(t('app.name_required'))
      }
      if (editingItem) {
        await ok(api.PATCH('/api/v1/supplements/{supplement_id}', {
          params: { path: { supplement_id: editingItem.id } },
          body: {
            name: name.trim(),
            dose: dose.trim() || null,
            timing: joinTiming(timing, timingCustom),
            evidence: evidence || null,
            active,
            contraindications: contra.trim() || null,
            note: note.trim() || null,
            override,
          },
        }))
      } else {
        await ok(api.POST('/api/v1/supplements', {
          body: {
            name: name.trim(),
            dose: dose.trim() || null,
            timing: joinTiming(timing, timingCustom),
            evidence: evidence || null,
            active,
            contraindications: contra.trim() || null,
            note: note.trim() || null,
            override,
          },
        }))
      }
      toast(t('common.saved'))
      setFormOpen(false)
      refresh()
    },
    fallbackErrorMessage: t('app.save_failed'),
    onError: (err) => {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    },
  })

  const toggleConflict = useConflictMutation<void, { item: SupplementItem }>({
    mutationFn: async ({ item, override }) => {
      await ok(api.POST('/api/v1/supplements/{supplement_id}/toggle', {
        params: { path: { supplement_id: item.id } },
        body: { active: !item.active, override },
      }))
      toast(item.active ? t('app.supplements.toast_archived') : t('app.supplements.toast_restored'))
      refresh()
    },
    fallbackErrorMessage: t('app.action_failed'),
    onError: (err) => {
      toast(failText(err, t('app.action_failed')), { icon: 'warn' })
    },
  })

  const openCreate = () => {
    setEditingItem(null)
    setName('')
    setDose('')
    setTiming('morning')
    setTimingCustom('')
    setEvidence('')
    setActive(true)
    setContra('')
    setNote('')
    saveConflict.clearConflict()
    setFormOpen(true)
  }

  const openEdit = (item: SupplementItem) => {
    setEditingItem(item)
    setName(item.name)
    setDose(item.dose || '')
    const split = splitTiming(item.timing)
    setTiming(split.choice)
    setTimingCustom(split.custom)
    setEvidence(item.evidence || '')
    setActive(item.active)
    setContra(item.contraindications || item.contra || '')
    setNote(item.note || '')
    saveConflict.clearConflict()
    setFormOpen(true)
  }

  const handleToggle = (item: SupplementItem) => {
    void toggleConflict.submit({ item })
  }

  const handleDelete = async (item: SupplementItem): Promise<boolean> => {
    try {
      const removed = await ok(api.DELETE('/api/v1/supplements/{supplement_id}', {
        params: { path: { supplement_id: item.id } },
      }))
      toast(removed.result === 'archived' ? t('supplements.toast_archived') : t('common.deleted'))
      refresh()
      return true
    } catch (err) {
      toast(failText(err, t('app.delete_failed')), { icon: 'warn' })
      return false
    }
  }

  const renderRow = (s: SupplementItem, archived = false) => {
    const evTone = s.evidence === 'A' ? 'good' : s.evidence === 'B' ? 'cool' : undefined
    const contraText = s.contraindications || s.contra

    return (
      <div key={s.id} className="row r-supp" data-item>
        <button type="button" className="supp-main" onClick={() => openEdit(s)}>
          <div className="t">{s.name}</div>
          {contraText && !archived && (
            <div className="flag">
              <Icon name="warn" />
              <span>{contraText}</span>
            </div>
          )}
          {timingWorthShowing(s.timing) && !archived && <div className="m">{tOr(`app.supplements.timing.${(s.timing ?? '').trim().toLowerCase()}`, s.timing ?? '')}</div>}
          {s.note && !archived && <div className="m">{s.note}</div>}
          {!archived && s.since && (
            <div className="m">{t('app.supplements.since', { date: switchDate(s.since, todayIso, lang) })}</div>
          )}
          {archived && s.stoppedOn && (
            <div className="m">{t('app.supplements.stopped_on', { date: switchDate(s.stoppedOn, todayIso, lang) })}</div>
          )}
        </button>
        <span className="v">{s.dose || '—'}</span>
        {s.evidence ? (
          <Badge tone={evTone}>{t('app.supplements.tier', { tier: s.evidence })}</Badge>
        ) : (
          <span />
        )}
        <span className="acts">
          <ActionMenu stopPropagation label={t('app.actions_for', { name: s.name })}>
            {(close) => (
              <>
                <TextButton
                  icon="edit"
                  onClick={() => {
                    close()
                    openEdit(s)
                  }}
                >
                  {t('common.edit')}
                </TextButton>
                <TextButton
                  icon={archived ? 'sync' : 'archive'}
                  onClick={() => {
                    close()
                    handleToggle(s)
                  }}
                >
                  {archived ? t('app.supplements.restore_btn') : t('app.supplements.archive_btn')}
                </TextButton>
                <ConfirmButton
                  key={s.id}
                  text
                  label={t('common.delete')}
                  confirmLabel={t('app.confirm_delete_named', { name: s.name })}
                  onConfirm={async () => {
                    const okDel = await handleDelete(s)
                    if (okDel) close()
                  }}
                />
              </>
            )}
          </ActionMenu>
        </span>
      </div>
    )
  }

  return (
    <>
      <TopBar
        title={t('nav.supplements')}
        right={
          <button type="button" className="ibtn" onClick={openCreate} aria-label={t('app.supplements.new')}>
            <Icon name="plus" />
          </button>
        }
      />
      <Mast
        screen="supplements"
        actions={
          <button type="button" className="ghost" onClick={openCreate}>
            <Icon name="plus" />
            <span>{t('app.supplements.new')}</span>
          </button>
        }
      />
      <Headline title={t('nav.supplements')}>
        <div className="figs inline">
          <div className="f">
            <div className="f-v">{view.activeCount}</div>
            <div className="f-l">{t('app.supplements.active')}</div>
          </div>
          <div className="f">
            <div className="f-v">{view.totalCount}</div>
            <div className="f-l">{t('app.supplements.total')}</div>
          </div>
        </div>
      </Headline>
      <DomainAlerts domain="supplements" />

      {/* Form modal */}
      {formOpen && (
        <div className="panel fpanel">
          <div className="panel-h">
            <h3>{editingItem ? t('app.supplements.edit') : t('app.supplements.new')}</h3>
            <button type="button" className="ibtn" onClick={() => setFormOpen(false)} aria-label={t('common.close')}>
              <Icon name="x" />
            </button>
          </div>
          <div className="form">
            <label className="field">
              <span className="flabel">{t('app.supplements.name')}</span>
              <input
                className="input"
                placeholder={t('app.supplements.name_ph')}
                value={name}
                onChange={(e) => setName(e.target.value)}
              />
            </label>
            <div className="form-g2">
              <label className="field">
                <span className="flabel">{t('app.supplements.dose')}</span>
                <input
                  className="input"
                  placeholder={t('app.supplements.dose_ph')}
                  value={dose}
                  onChange={(e) => setDose(e.target.value)}
                />
              </label>
              <label className="field">
                <span className="flabel">{t('app.supplements.timing')}</span>
                <select
                  className="input"
                  value={timing}
                  onChange={(e) => setTiming(e.target.value)}
                >
                  {TIMING_CHOICES.map((c) => (
                    <option key={c} value={c}>
                      {t(`app.supplements.timing.${c}`)}
                    </option>
                  ))}
                  <option value={CUSTOM}>{t('app.supplements.timing_custom')}</option>
                </select>
                {timing === CUSTOM && (
                  <input
                    className="input supp-custom"
                    aria-label={t('app.supplements.timing_custom')}
                    placeholder={t('app.supplements.timing_custom_ph')}
                    value={timingCustom}
                    onChange={(e) => setTimingCustom(e.target.value)}
                  />
                )}
              </label>
            </div>
            <label className="field">
              <span className="flabel">{t('app.supplements.evidence')}</span>
              <select
                className="input"
                value={evidence}
                onChange={(e) => setEvidence(e.target.value)}
              >
                <option value="">—</option>
                <option value="A">Tier A</option>
                <option value="B">Tier B</option>
                <option value="C">Tier C</option>
              </select>
            </label>
            <label className="field">
              <span className="flabel">{t('app.supplements.contra')}</span>
              <textarea
                className="input"
                placeholder={t('app.supplements.contra_ph')}
                value={contra}
                onChange={(e) => setContra(e.target.value)}
              />
            </label>
            <label className="field">
              <span className="flabel">{t('app.supplements.note')}</span>
              <input
                className="input"
                placeholder={t('app.supplements.note_ph')}
                value={note}
                onChange={(e) => setNote(e.target.value)}
              />
            </label>
            <ConflictAlert
              violations={saveConflict.violations}
              onFix={() => saveConflict.clearConflict()}
              onSaveAnyway={() => saveButtonRef.current?.press({ override: true })}
            />
            <div className="form-acts">
              <PrimaryButton
                ref={saveButtonRef}
                className="btn grow"
                onPress={saveConflict.submit}
                disabled={saveConflict.isPending}
              >
                {t('common.save')}
              </PrimaryButton>
              <button
                type="button"
                className="ghost"
                onClick={() => setFormOpen(false)}
              >
                {t('common.cancel')}
              </button>
            </div>
          </div>
        </div>
      )}
      <ConflictAlert
        violations={toggleConflict.violations}
        onFix={() => toggleConflict.clearConflict()}
        onSaveAnyway={() => void toggleConflict.retryWithOverride()}
      />

      {/* Timing Groups */}
      {view.groups.map((g) => {
        return (
          <section key={g.key} className="sec tgrp">
            <div className="sec-h">
              <h2>
                <span className={`dot ${g.tone}`} />
                {g.label}
              </h2>
              {g.sub && <span className="meta">{g.sub}</span>}
            </div>
            <div className="rows">
              {g.items.length ? (
                g.items.map((s) => renderRow(s))
              ) : (
                <div className="row">
                  <span className="m">{t('app.supplements.no_active_timing')}</span>
                </div>
              )}
            </div>
          </section>
        )
      })}

      {/* Archive Accordion */}
      <section className="sec">
        <Disclosure open={archOpen} onToggle={() => setArchOpen(!archOpen)} title={t('app.supplements.archive_title')} count={view.archived.length}>
          <div className="rows arch">
            {view.archived.length ? (
              view.archived.map((s) => renderRow(s, true))
            ) : (
              <div className="row">
                <span className="m">{t('app.supplements.archive_empty')}</span>
              </div>
            )}
          </div>
        </Disclosure>
      </section>
    </>
  )
}
