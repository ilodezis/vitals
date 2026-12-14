import { useRef, useState } from 'react'
import { InvalidError } from '@/api/client'
import { Alert } from '@/components/controls/Alert'
import { ConflictAlert } from '@/components/controls/ConflictAlert'
import { Badge, TextButton } from '@/components/controls/Marks'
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

/** Pure helper: returns the latest measurement only when explicitly requested via Repeat. */
export function applyRepeat(latestKg: number | null): number | null {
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

/** Weight entry: starts empty so nothing is guessed or fabricated. Users type a value or
 *  explicitly repeat their previous measurement before saving. */
export function WeightForm({ detailed = false, onDone, resetMs }: WeightFormProps) {
  const { t, lang } = useT()
  const latest = useLatestWeight()
  const lastWeighed = useLastWeighed()
  const saveWeight = useSaveWeight()
  const clock = useClock()
  // User draft stays null until typed or explicitly repeated; late server updates never overwrite it.
  const [draft, setDraft] = useState<number | null>(null)
  const [inputError, setInputError] = useState<'range' | 'invalid' | null>(null)
  const button = useRef<PrimaryButtonHandle>(null)
  const canSave = canSubmitWeight(draft, inputError)

  const conflict = useConflictMutation({
    mutationFn: async ({ override }) => {
      if (!canSubmitWeight(draft, inputError)) throw new InvalidError('')
      const kg = draft
      const { undo } = await saveWeight(kg, { override })
      setDraft(kg)
      toast(t(override ? 'app.log.weight.saved_override' : 'app.log.weight.saved', { value: formatNumber(kg, lang) }), {
        undo: undo === undefined ? undefined : () => void undo().catch(() => toast(t('app.log.weight.failed'), { icon: 'warn' })),
      })
    },
    fallbackErrorMessage: t('app.log.weight.failed'),
  })

  const change = (v: number | null) => {
    setDraft(v)
    conflict.clearConflict()
  }

  const handleRepeat = () => {
    const repeated = applyRepeat(latest.kg)
    if (repeated === null) return
    setDraft(repeated)
    setInputError(null)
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
          value={draft}
          onChange={change}
          unit={t('app.unit.kg')}
          placeholder={t('app.log.weight.placeholder')}
          onInvalid={setInputError}
        />
        {lastWeighed !== null && latest.kg !== null && (
          <div className="weight-last-row">
            <span>{lastWeighed}</span>
            <TextButton className="weight-repeat" onClick={handleRepeat}>
              {t('app.log.weight.repeat')}
            </TextButton>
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
        {t('app.log.weight.save')}
      </PrimaryButton>
    </form>
  )
}
