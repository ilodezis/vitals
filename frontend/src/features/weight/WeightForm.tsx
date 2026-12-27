import { useRef, useState } from 'react'
import { InvalidError } from '@/api/client'
import { Alert } from '@/components/controls/Alert'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { Badge } from '@/components/controls/Marks'
import { PrimaryButton, type PrimaryButtonHandle } from '@/components/controls/PrimaryButton'
import { Stepper } from '@/components/controls/Stepper'
import { WEIGHT_MAX, WEIGHT_MIN } from '@/components/controls/stepperMath'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { formatNumber } from '@/lib/format'
import { useClock } from '@/lib/useClock'
import { useConflictMutation } from '@/lib/useConflictMutation'
import { useLastWeighed } from './useLastWeighed'
import { useLatestWeight, useSaveWeight } from './weightLog'

/** Pure helper: seeds the stepper from the latest recorded weight until the user edits the field. */
export function effectiveWeightDraft(
  hasEdited: boolean,
  draft: number | null,
  latestKg: number | null,
): number | null {
  if (hasEdited) return draft
  return latestKg !== null && Number.isFinite(latestKg) ? latestKg : null
}

/** Pure guard: only a finite in-bounds weight without an active input error can be submitted. */
export function canSubmitWeight(
  kg: number | null,
  inputError: 'range' | 'invalid' | null,
): kg is number {
  return inputError === null && kg !== null && Number.isFinite(kg) && kg >= WEIGHT_MIN && kg <= WEIGHT_MAX
}

interface WeightFormProps {
  /** The caption under the stepper and the "today · manual" line: the sheet shows them, the
   *  panel on Today's desktop does not. */
  detailed?: boolean
  onDone?: () => void
  resetMs?: number
}

/** Weight entry: seeds from the latest reading so ± stepping is immediate, without auto-saving
 *  or overwriting anything once the user edits the input. */
export function WeightForm({ detailed = false, onDone, resetMs }: WeightFormProps) {
  const { t, lang } = useT()
  const latest = useLatestWeight()
  const lastWeighed = useLastWeighed()
  const saveWeight = useSaveWeight()
  const clock = useClock()
  const [hasEdited, setHasEdited] = useState(false)
  const [draft, setDraft] = useState<number | null>(null)
  const [inputError, setInputError] = useState<'range' | 'invalid' | null>(null)
  const button = useRef<PrimaryButtonHandle>(null)
  const value = effectiveWeightDraft(hasEdited, draft, latest.kg)
  const canSave = canSubmitWeight(value, inputError)

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      if (!canSubmitWeight(value, inputError)) throw new InvalidError('')
      const kg = value
      const { undo } = await saveWeight(kg, { override })
      setHasEdited(true)
      setDraft(kg)
      toast(t(override ? 'app.log.weight.saved_override' : 'app.log.weight.saved', { value: formatNumber(kg, lang) }), {
        undo: undo === undefined ? undefined : () => void undo().catch(() => toast(t('app.log.weight.failed'), { icon: 'warn' })),
      })
    },
    fallbackErrorMessage: t('app.log.weight.failed'),
  })

  const change = (v: number | null) => {
    setHasEdited(true)
    setDraft(v)
    conflict.clearConflict()
  }

  const invalidMessage =
    inputError !== null
      ? t('app.log.weight.range_error', { min: WEIGHT_MIN, max: WEIGHT_MAX })
      : null

  return (
    <form
      className="weight-form"
      onSubmit={(e) => {
        e.preventDefault()
        if (canSave) button.current?.press()
      }}
    >
      <div className="weight-stepper-block">
        <Stepper
          value={value}
          onChange={change}
          unit={t('app.unit.kg')}
          placeholder={t('app.log.weight.placeholder')}
          onInvalid={setInputError}
        />
        {lastWeighed !== null && latest.kg !== null && (
          <div className="weight-last-row">
            <span>{lastWeighed}</span>
          </div>
        )}
        {detailed && (
          <div className="stepper-cap">
            <span>{t('app.log.weight.hint', { step: formatNumber(0.1, lang) })}</span>
          </div>
        )}
      </div>
      {detailed && (
        <div className="meta-line">
          <Badge tone="plain">
            <Icon name="cal" />
            {t('app.log.today_at', { time: clock })}
          </Badge>
          <Badge tone="good">{t('app.log.weight.manual_priority')}</Badge>
        </div>
      )}
      <ConflictAlert
        violations={conflict.violations}
        onFix={() => conflict.clearConflict()}
        onSaveAnyway={() => button.current?.press({ override: true })}
        evidence={t('app.log.weight.conflict_rule')}
      />
      <div className={invalidMessage === null && conflict.problem === null ? 'collapse' : 'collapse open'}>
        <div>
          <Alert tone="warn">{invalidMessage ?? conflict.problem}</Alert>
        </div>
      </div>
      <PrimaryButton
        ref={button}
        className="w"
        disabled={!canSave}
        onPress={conflict.submit}
        onDone={onDone}
        resetMs={resetMs}
      >
        {canSave
          ? t('app.log.weight.save_value', { value: formatNumber(value, lang) })
          : t('app.log.weight.save')}
      </PrimaryButton>
    </form>
  )
}
