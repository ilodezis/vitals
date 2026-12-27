import { useLayoutEffect, useMemo, useRef, useState, type PointerEvent } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, failText, ok } from '@/api/client'
import { useOwnerTodayIso, useSession, useToday, useTodayIso } from '@/app/session'
import { Alert } from '@/components/controls/Alert'
import { OptionGroup } from '@/components/controls/Choices'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { DateField } from '@/components/controls/DateField'
import { PrimaryButton, type PrimaryButtonHandle } from '@/components/controls/PrimaryButton'
import { Segmented } from '@/components/controls/Segmented'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { availableLogTabs } from '@/components/shell/logContext'
import { sheetCloses } from '@/components/shell/stageMotion'
import { SiteMap } from '@/features/glp1/SiteMap'
import { formatInjectionSite } from '@/features/glp1/sites'
import type { SiteSpot } from '@/features/glp1/types'
import { doseLabel } from '@/features/glp1/doseLabel'
import { useGlp1Snapshot } from '@/features/glp1/useGlp1View'
import { WeightForm } from '@/features/weight/WeightForm'
import { computeNavyFatPct } from '@/features/weight/navy'
import { measuresQuery } from '@/features/weight/measuresQuery'
import { useT } from '@/i18n/useT'
import { parseIsoDate, weekdayLongDate } from '@/lib/dates'
import { formatCompact, formatNumber } from '@/lib/format'
import { EASE_SHEET, animate, settle } from '@/lib/motion'
import { useClock } from '@/lib/useClock'
import { useConflictMutation } from '@/lib/useConflictMutation'
import { closeLogSheet, setLogTab, useLogSheet } from './logSheetStore'

/** Parse a user-typed decimal string that may use either comma or dot as decimal separator. */
export function parseLocaleNumber(raw: string): number | undefined {
  const cleaned = raw.trim().replace(',', '.')
  if (cleaned === '') return undefined
  const n = Number(cleaned)
  return Number.isFinite(n) ? n : undefined
}

export interface MealInput {
  date: string
  time: string
  name: string
  kcalRaw?: string
  proteinRaw?: string
  override?: boolean
}

export function buildMealBody(input: MealInput) {
  return {
    date: input.date,
    time: input.time || undefined,
    name: input.name.trim(),
    calories: parseLocaleNumber(input.kcalRaw ?? ''),
    protein_g: parseLocaleNumber(input.proteinRaw ?? ''),
    override: input.override ?? false,
  }
}

export interface InjectionInput {
  date: string
  mode: 'current' | 'other'
  /** The dose of the current phase; null when no injection has been logged yet. */
  currentDoseMg: number | null
  customDoseRaw?: string
  drug: string | null
  site: string | null
  siteX?: number | null
  siteY?: number | null
  override?: boolean
}

/** The injection to send, or null while there is no dose to send: the dose is the current phase's
 *  or the one typed in — never a likely one. */
export function buildInjectionBody(input: InjectionInput) {
  const typed = parseLocaleNumber(input.customDoseRaw ?? '')
  const doseMg = input.mode === 'other' ? typed : input.currentDoseMg
  if (doseMg === undefined || doseMg === null || doseMg <= 0) return null
  const body: {
    date: string
    doseMg: number
    drug?: string
    site?: string
    siteX?: number
    siteY?: number
    override: boolean
  } = {
    date: input.date,
    doseMg,
    drug: input.drug || undefined,
    site: input.site ?? undefined,
    override: input.override ?? false,
  }
  if (input.site && input.siteX != null && input.siteY != null) {
    body.siteX = input.siteX
    body.siteY = input.siteY
  }
  return body
}

export interface MeasureInput {
  date: string
  waistRaw?: string
  neckRaw?: string
  override?: boolean
}

export function buildMeasureBody(input: MeasureInput) {
  return {
    date: input.date,
    waist_cm: parseLocaleNumber(input.waistRaw ?? ''),
    neck_cm: parseLocaleNumber(input.neckRaw ?? ''),
    override: input.override ?? false,
  }
}

export interface DoseAlertInfo {
  tone: 'warn' | 'info'
  textKey: 'app.log.dose.overdue' | 'app.log.dose.early'
  days: number
  evidenceKey?: 'app.log.dose.unscheduled'
}

export function selectDoseAlert(cycle: { daysToNext: number | null; overdue?: boolean }): DoseAlertInfo | null {
  if (cycle.daysToNext === null) return null
  const isOverdue = Boolean(cycle.overdue) || cycle.daysToNext < 0
  if (isOverdue) {
    return {
      tone: 'warn',
      textKey: 'app.log.dose.overdue',
      days: Math.abs(cycle.daysToNext),
    }
  }
  if (cycle.daysToNext > 0) {
    return {
      tone: 'warn',
      textKey: 'app.log.dose.early',
      days: cycle.daysToNext,
      evidenceKey: 'app.log.dose.unscheduled',
    }
  }
  return null
}

/** Restores keyboard focus to the trigger control when the sheet closes, avoiding scroll jumps. */
export function restoreSheetFocus(
  target: { isConnected: boolean; focus: (opts?: { preventScroll?: boolean }) => void } | null,
): boolean {
  if (!target || !target.isConnected) return false
  target.focus({ preventScroll: true })
  return true
}

/** The closed position: below the screen on a phone, off to the right on a desktop. */
const closedTransform = (desktop: boolean): string => (desktop ? 'translateX(calc(100% + 24px))' : 'translateY(105%)')

export function LogSheet() {
  const { t } = useT()
  const { enabled_modules } = useSession()
  const { desktop } = useLayout()
  const { open, tab, opening, switched, mealDate } = useLogSheet()
  const availableTabs = useMemo(() => availableLogTabs(enabled_modules), [enabled_modules])
  const effectiveTab = availableTabs.includes(tab) ? tab : 'weight'
  const sheet = useRef<HTMLDivElement>(null)
  const scrim = useRef<HTMLDivElement>(null)
  const closeBtnRef = useRef<HTMLButtonElement>(null)
  const returnFocusRef = useRef<HTMLElement | null>(null)
  const drag = useRef<{ pointer: number; y0: number; t0: number; dy: number } | null>(null)
  // The sheet stays drawn while it slides shut.
  const [visible, setVisible] = useState(false)
  const [entered, setEntered] = useState(false)

  useLayoutEffect(() => {
    const el = sheet.current
    if (el === null) return
    if (open) {
      const active = document.activeElement
      if (active instanceof HTMLElement && !el.contains(active)) {
        returnFocusRef.current = active
      }
      setVisible(true)
      setEntered(true)
      // Held open by the inline style once the slide has finished; the class holds it shut.
      el.style.transform = 'none'
      closeBtnRef.current?.focus({ preventScroll: true })
      animate(el, [{ transform: closedTransform(desktop) }, { transform: 'none' }], { duration: 520 })
        .finished.then(() => settle(el))
        .catch(() => undefined)
    } else if (entered) {
      restoreSheetFocus(returnFocusRef.current)
      returnFocusRef.current = null
      animate(el, [{ transform: 'none' }, { transform: closedTransform(desktop) }], { duration: 380 })
        .finished.then(() => {
          el.style.transform = ''
          settle(el)
          setVisible(false)
        })
        .catch(() => undefined)
    }
  }, [open])

  /* ---------- Drag the sheet down to close it (phone) ---------- */
  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    const el = sheet.current
    if (desktop || el === null) return
    if (!(e.target as Element).closest('[data-grab]') || (e.target as Element).closest('button')) return
    drag.current = { pointer: e.pointerId, y0: e.clientY, t0: performance.now(), dy: 0 }
    el.getAnimations().forEach((a) => a.cancel())
    try {
      el.setPointerCapture(e.pointerId)
    } catch {
      /* the pointer is already gone */
    }
  }
  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    const d = drag.current
    const el = sheet.current
    if (d === null || el === null || e.pointerId !== d.pointer) return
    const raw = e.clientY - d.y0
    // Downward follows the finger; upward resists.
    d.dy = raw > 0 ? raw : -Math.sqrt(-raw) * 2
    el.style.transform = `translateY(${d.dy}px)`
    if (scrim.current !== null) scrim.current.style.opacity = String(Math.min(1, Math.max(0, 1 - d.dy / el.offsetHeight)))
  }
  const onPointerUp = (e: PointerEvent<HTMLDivElement>) => {
    const d = drag.current
    const el = sheet.current
    if (d === null || el === null || e.pointerId !== d.pointer) return
    drag.current = null
    if (scrim.current !== null) scrim.current.style.opacity = ''
    const velocity = d.dy / Math.max(1, performance.now() - d.t0)
    if (sheetCloses(d.dy, el.offsetHeight, velocity)) {
      const from = d.dy
      animate(el, [{ transform: `translateY(${from}px)` }, { transform: closedTransform(false) }], { duration: 300 })
        .finished.then(() => {
          el.style.transform = ''
          settle(el)
          setVisible(false)
          closeLogSheet()
        })
        .catch(() => undefined)
    } else {
      el.style.transition = `transform 420ms ${EASE_SHEET}`
      el.style.transform = 'none'
      window.setTimeout(() => {
        el.style.transition = ''
      }, 430)
    }
  }

  return (
    <>
      <div ref={scrim} className="scrim" onClick={closeLogSheet} />
      <div
        ref={sheet}
        className={visible ? 'sheet vis' : 'sheet'}
        role="dialog"
        aria-modal="true"
        aria-label={t('app.log')}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
      >
        <div className="sheet-grab" data-grab>
          <i />
        </div>
        <div className="sheet-head" data-grab>
          <h3>{t('app.log')}</h3>
          <button ref={closeBtnRef} type="button" className="ibtn" aria-label={t('app.close')} onClick={closeLogSheet}>
            <Icon name="x" />
          </button>
        </div>
        <div className="sheet-body">
          <Segmented
            options={availableTabs.map((id) => ({ id, label: t(`app.log.tab.${id}`) }))}
            value={effectiveTab}
            onChange={setLogTab}
            label={t('app.log')}
          />
          {/* Every opening starts the forms fresh: a reading typed and abandoned is not still there. */}
          {/* A shut sheet draws no form: nothing behind it reads the cache or keeps a clock. */}
          {(open || visible) && (
            <div key={opening}>
              {effectiveTab === 'weight' && <WeightPane enter={switched} />}
              {effectiveTab === 'meal' && <MealPane enter={switched} initialDate={mealDate} />}
              {effectiveTab === 'dose' && <DosePane enter={switched} />}
              {effectiveTab === 'measure' && <MeasurePane enter={switched} />}
            </div>
          )}
        </div>
      </div>
    </>
  )
}

/* ---------- Weight: the stepper, and the conflict ladder ---------- */
function WeightPane({ enter }: { enter: boolean }) {
  return (
    <div className={enter ? 'sheet-pane enter' : 'sheet-pane'} data-pane="weight">
      <WeightForm detailed onDone={closeLogSheet} resetMs={420} />
    </div>
  )
}

function MealPane({ enter, initialDate }: { enter: boolean; initialDate: string | null }) {
  const { t } = useT()
  const queryClient = useQueryClient()
  const todayIso = useOwnerTodayIso()
  const clock = useClock()
  const [date, setDate] = useState(() => initialDate || todayIso)
  const [name, setName] = useState('')
  const [kcal, setKcal] = useState('')
  const [protein, setProtein] = useState('')
  const button = useRef<PrimaryButtonHandle>(null)

  const invalidateMealQueries = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ['today'] }),
      queryClient.invalidateQueries({ queryKey: ['nutrition'] }),
      queryClient.invalidateQueries({ queryKey: ['session'] }),
    ])

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      const body = buildMealBody({
        date,
        time: clock,
        name,
        kcalRaw: kcal,
        proteinRaw: protein,
        override,
      })
      const data = await ok(api.POST('/api/v1/nutrition/meals', { body }))
      toast(t('app.log.meal.saved'), {
        undo: () =>
          void api
            .DELETE('/api/v1/nutrition/meals/{meal_id}', { params: { path: { meal_id: data.id } } })
            .then(() => invalidateMealQueries()),
      })
      await invalidateMealQueries()
      return data
    },
    fallbackErrorMessage: t('app.save_failed'),
    onError: (err) => {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    },
  })

  return (
    <div className={enter ? 'sheet-pane enter' : 'sheet-pane'} data-pane="meal">
      <label className="field">
        <span className="flabel">{t('common.date')}</span>
        <DateField
          name="meal_date"
          value={date}
          max={todayIso}
          onChange={(iso) => {
            setDate(iso)
            conflict.clearConflict()
          }}
        />
      </label>
      <label className="field">
        <span className="flabel">{t('app.log.meal.what')}</span>
        <input
          className="input"
          name="meal"
          placeholder={t('app.log.meal.placeholder')}
          value={name}
          onChange={(e) => {
            setName(e.target.value)
            conflict.clearConflict()
          }}
        />
      </label>
      <div className="two">
        <label className="field">
          <span className="flabel">{t('app.log.meal.kcal')}</span>
          <input
            className="input"
            name="kcal"
            inputMode="decimal"
            placeholder={t('app.unit.kcal')}
            value={kcal}
            onChange={(e) => {
              setKcal(e.target.value)
              conflict.clearConflict()
            }}
          />
        </label>
        <label className="field">
          <span className="flabel">{t('app.log.meal.protein')}</span>
          <input
            className="input"
            name="protein"
            inputMode="decimal"
            placeholder={t('app.unit.g')}
            value={protein}
            onChange={(e) => {
              setProtein(e.target.value)
              conflict.clearConflict()
            }}
          />
        </label>
      </div>
      <ConflictAlert
        violations={conflict.violations}
        onFix={() => conflict.clearConflict()}
        onSaveAnyway={() => button.current?.press({ override: true })}
      />
      <div className={conflict.problem === null ? 'collapse' : 'collapse open'}>
        <div>
          <Alert tone="warn">{conflict.problem}</Alert>
        </div>
      </div>
      <PrimaryButton
        ref={button}
        className="w"
        disabled={name.trim() === ''}
        onPress={conflict.submit}
        onDone={closeLogSheet}
        resetMs={420}
      >
        {t('app.log.meal.save')}
      </PrimaryButton>
    </div>
  )
}

function DosePane({ enter }: { enter: boolean }) {
  const { t, tOr, lang } = useT()
  const queryClient = useQueryClient()
  const today = useToday()
  const todayIso = useTodayIso()
  // The sheet is always mounted, so it reads the injections without waiting on them: until they
  // are in, there is no current dose and no history points to draw on the site map.
  const view = useGlp1Snapshot()
  const injections = useMemo(() => view?.injections ?? [], [view?.injections])
  const currentDose = view?.doseMg ?? null
  const currentDrug = view?.drug ?? null

  const [drugMode, setDrugMode] = useState<'current' | 'other'>('current')
  const [customDose, setCustomDose] = useState('')
  const [spot, setSpot] = useState<SiteSpot | null>(null)
  // An injection is often logged afterwards, so the day can be set back; left alone it is today.
  const [pickedDate, setPickedDate] = useState<string | null>(null)
  const date = pickedDate !== null && pickedDate !== '' && pickedDate <= todayIso ? pickedDate : todayIso
  const button = useRef<PrimaryButtonHandle>(null)
  // Without a current phase the dose can only be typed in.
  const mode = currentDose === null ? 'other' : drugMode
  const bodyNow = buildInjectionBody({
    date,
    mode,
    currentDoseMg: currentDose,
    customDoseRaw: customDose,
    drug: currentDrug,
    site: spot?.site ?? null,
    siteX: spot?.x ?? null,
    siteY: spot?.y ?? null,
  })

  const invalidateGlp1Queries = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ['glp1'] }),
      queryClient.invalidateQueries({ queryKey: ['today'] }),
      queryClient.invalidateQueries({ queryKey: ['session'] }),
    ])

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      const body = buildInjectionBody({
        date,
        mode,
        currentDoseMg: currentDose,
        customDoseRaw: customDose,
        drug: currentDrug,
        site: spot?.site ?? null,
        siteX: spot?.x ?? null,
        siteY: spot?.y ?? null,
        override,
      })
      if (body === null) throw new Error('no dose to log')
      const data = await ok(api.POST('/api/v1/glp1/injections', { body }))
      const savedSiteText =
        spot !== null ? formatInjectionSite(spot.site, spot.x, spot.y, t, tOr, view?.siteLabels) : null
      toast(
        savedSiteText !== null
          ? t('app.log.dose.saved', { site: savedSiteText })
          : t('app.log.dose.saved_no_site'),
        {
          undo: () =>
            void api
              .DELETE('/api/v1/glp1/injections/{injection_id}', { params: { path: { injection_id: data.id } } })
              .then(() => invalidateGlp1Queries()),
        },
      )
      await invalidateGlp1Queries()
      setSpot(null)
      setPickedDate(null)
      return data
    },
    fallbackErrorMessage: t('app.save_failed'),
    onError: (err) => {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    },
  })

  // The overdue/early hint is about an injection made now, not one being entered for a past day.
  const alertInfo = view?.cycle.nextIso && date === todayIso ? selectDoseAlert(view.cycle) : null

  return (
    <div className={enter ? 'sheet-pane enter' : 'sheet-pane'} data-pane="dose">
      {currentDose !== null && (
        <div className="field">
          <span className="flabel">{t('app.log.dose.drug')}</span>
          <OptionGroup
            value={drugMode}
            onChange={(id) => {
              setDrugMode(id as 'current' | 'other')
              conflict.clearConflict()
            }}
            options={[
              {
                id: 'current',
                label: currentDrug === null ? formatCompact(currentDose, lang, 3) + ' ' + t('app.unit.mg') : doseLabel(currentDrug, currentDose, lang, t, tOr),
              },
              { id: 'other', label: t('app.log.dose.other') },
            ]}
          />
        </div>
      )}
      {mode === 'other' && (
        <label className="field">
          <span className="flabel">{t('app.unit.mg')}</span>
          <input
            className="input"
            name="dose_mg"
            inputMode="decimal"
            placeholder={currentDose === null ? t('app.unit.mg') : formatCompact(currentDose, lang, 3)}
            value={customDose}
            onChange={(e) => {
              setCustomDose(e.target.value)
              conflict.clearConflict()
            }}
          />
        </label>
      )}
      <div className="field">
        <span className="flabel">{t('app.log.dose.site')}</span>
        <SiteMap
          mode="picker"
          injections={injections}
          today={today}
          siteLabels={view?.siteLabels}
          value={spot}
          onChange={(next) => {
            setSpot(next)
            conflict.clearConflict()
          }}
          allowClear
        />
      </div>
      <label className="field">
        <span className="flabel">{t('common.date')}</span>
        <DateField
          name="date"
          value={date}
          max={todayIso}
          onChange={(iso) => {
            setPickedDate(iso)
            conflict.clearConflict()
          }}
        />
      </label>
      {alertInfo !== null && (
        <Alert
          tone={alertInfo.tone}
          evidence={alertInfo.evidenceKey ? t(alertInfo.evidenceKey) : undefined}
        >
          {t(alertInfo.textKey, {
            date: weekdayLongDate(parseIsoDate(view?.cycle.nextIso ?? todayIso), lang),
            days: alertInfo.days,
          })}
        </Alert>
      )}
      <ConflictAlert
        violations={conflict.violations}
        onFix={() => conflict.clearConflict()}
        onSaveAnyway={() => button.current?.press({ override: true })}
      />
      <div className={conflict.problem === null ? 'collapse' : 'collapse open'}>
        <div>
          <Alert tone="warn">{conflict.problem}</Alert>
        </div>
      </div>
      <PrimaryButton ref={button} className="w" disabled={bodyNow === null} onPress={conflict.submit} onDone={closeLogSheet} resetMs={420}>
        {t('app.log.dose.save')}
      </PrimaryButton>
    </div>
  )
}

function MeasurePane({ enter }: { enter: boolean }) {
  const { t, lang } = useT()
  const queryClient = useQueryClient()
  const todayIso = useTodayIso()
  const { data: measuresView } = useQuery(measuresQuery)
  const latestMeasure = measuresView?.measurements?.[0]

  const [waistRaw, setWaistRaw] = useState('')
  const [neckRaw, setNeckRaw] = useState('')
  const button = useRef<PrimaryButtonHandle>(null)

  const liveNavy = useMemo(() => {
    const waist = parseLocaleNumber(waistRaw) ?? latestMeasure?.waist_cm ?? undefined
    const neck = parseLocaleNumber(neckRaw) ?? latestMeasure?.neck_cm ?? undefined
    // Without the user's height and sex (the settings not read yet) there is nothing to compute from.
    const height = measuresView?.height_cm
    const sex = measuresView?.sex
    if (waist === undefined || neck === undefined || waist <= 0 || neck <= 0 || !height || !sex) {
      return measuresView?.body_fat_pct ?? null
    }
    return computeNavyFatPct(waist, neck, height, sex)
  }, [waistRaw, neckRaw, latestMeasure?.waist_cm, latestMeasure?.neck_cm, measuresView?.height_cm, measuresView?.sex, measuresView?.body_fat_pct])

  const invalidateMeasureQueries = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ['weight'] }),
      queryClient.invalidateQueries({ queryKey: ['today'] }),
      queryClient.invalidateQueries({ queryKey: ['session'] }),
    ])

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      const body = buildMeasureBody({
        date: todayIso,
        waistRaw,
        neckRaw,
        override,
      })
      const data = await ok(api.POST('/api/v1/weight/measures', { body }))
      toast(t('app.log.measure.saved'), {
        undo: () =>
          void api
            .DELETE('/api/v1/weight/measures/{measurement_id}', { params: { path: { measurement_id: data.id } } })
            .then(() => invalidateMeasureQueries()),
      })
      await invalidateMeasureQueries()
      return data
    },
    fallbackErrorMessage: t('app.save_failed'),
    onError: (err) => {
      toast(failText(err, t('app.save_failed')), { icon: 'warn' })
    },
  })

  const waistPlaceholder =
    latestMeasure?.waist_cm != null ? formatNumber(latestMeasure.waist_cm, lang) : t('app.unit.cm')
  const neckPlaceholder =
    latestMeasure?.neck_cm != null ? formatNumber(latestMeasure.neck_cm, lang) : t('app.unit.cm')

  return (
    <div className={enter ? 'sheet-pane enter' : 'sheet-pane'} data-pane="measure">
      <div className="two">
        <label className="field">
          <span className="flabel">{t('app.log.measure.waist')}</span>
          <input
            className="input"
            name="waist"
            inputMode="decimal"
            placeholder={waistPlaceholder}
            value={waistRaw}
            onChange={(e) => {
              setWaistRaw(e.target.value)
              conflict.clearConflict()
            }}
          />
        </label>
        <label className="field">
          <span className="flabel">{t('app.log.measure.neck')}</span>
          <input
            className="input"
            name="neck"
            inputMode="decimal"
            placeholder={neckPlaceholder}
            value={neckRaw}
            onChange={(e) => {
              setNeckRaw(e.target.value)
              conflict.clearConflict()
            }}
          />
        </label>
      </div>
      <p className="sub" style={{ margin: 0 }}>
        {t('app.log.measure.navy', { value: liveNavy !== null ? formatNumber(liveNavy, lang) : '—' })}
      </p>
      <ConflictAlert
        violations={conflict.violations}
        onFix={() => conflict.clearConflict()}
        onSaveAnyway={() => button.current?.press({ override: true })}
      />
      <div className={conflict.problem === null ? 'collapse' : 'collapse open'}>
        <div>
          <Alert tone="warn">{conflict.problem}</Alert>
        </div>
      </div>
      <PrimaryButton ref={button} className="w" onPress={conflict.submit} onDone={closeLogSheet} resetMs={420}>
        {t('app.log.measure.save')}
      </PrimaryButton>
    </div>
  )
}
