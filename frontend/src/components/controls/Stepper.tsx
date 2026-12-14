import { useEffect, useRef, useState } from 'react'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { formatNumber } from '@/lib/format'
import { Odometer } from './Odometer'
import { clampStep, HOLD_START, repeatDelay, STEP, WEIGHT_MAX, WEIGHT_MIN } from './stepperMath'

export type WeightInputResult =
  | { kind: 'empty'; value: null }
  | { kind: 'ok'; value: number }
  | { kind: 'range'; value: null }
  | { kind: 'invalid'; value: null }

const NUMBER_RE = /^-?\d+(?:\.\d+)?$/

/** Parse typed decimal weight ("85,9" or "85.9"), enforcing bounds without inventing defaults. */
export function parseWeightInput(raw: string, min = WEIGHT_MIN, max = WEIGHT_MAX): WeightInputResult {
  const cleaned = raw.trim().replace(',', '.').replace('−', '-')
  if (cleaned === '') return { kind: 'empty', value: null }
  if (!NUMBER_RE.test(cleaned)) return { kind: 'invalid', value: null }
  const parsed = Number.parseFloat(cleaned)
  if (!Number.isFinite(parsed)) return { kind: 'invalid', value: null }
  if (parsed < min || parsed > max) return { kind: 'range', value: null }
  return { kind: 'ok', value: clampStep(parsed, min, max) }
}

interface StepperProps {
  value: number | null
  onChange: (value: number | null) => void
  unit: string
  min?: number
  max?: number
  placeholder?: string
  label?: string
  onInvalid?: (reason: 'range' | 'invalid' | null) => void
}

/** A number between two round keys. Hold a key to run; tap the readout to type it. */
export function Stepper({ value, onChange, unit, min = WEIGHT_MIN, max = WEIGHT_MAX, placeholder, label, onInvalid }: StepperProps) {
  const { t, lang } = useT()
  const latest = useRef(value)
  const timer = useRef<number | undefined>(undefined)
  const cancelledRef = useRef(false)
  const [held, setHeld] = useState<-1 | 1 | null>(null)
  const [typing, setTyping] = useState<string | null>(null)

  useEffect(() => {
    latest.current = value
  }, [value])
  useEffect(() => () => window.clearTimeout(timer.current), [])

  const tick = (dir: -1 | 1) => {
    if (latest.current === null) return
    const next = clampStep(latest.current + dir * STEP, min, max)
    latest.current = next
    onInvalid?.(null)
    onChange(next)
  }

  const start = (dir: -1 | 1) => {
    if (latest.current === null) return
    tick(dir)
    setHeld(dir)
    let repeats = 0
    const run = () => {
      tick(dir)
      repeats += 1
      timer.current = window.setTimeout(run, repeatDelay(repeats))
    }
    timer.current = window.setTimeout(run, HOLD_START)
  }
  const stop = () => {
    window.clearTimeout(timer.current)
    setHeld(null)
  }

  const commit = (text: string) => {
    const wasCancelled = cancelledRef.current
    cancelledRef.current = false
    setTyping(null)
    if (wasCancelled) return
    const res = parseWeightInput(text, min, max)
    if (res.kind === 'empty') {
      latest.current = null
      onInvalid?.(null)
      onChange(null)
      return
    }
    if (res.kind === 'ok') {
      latest.current = res.value
      onInvalid?.(null)
      onChange(res.value)
      return
    }
    onInvalid?.(res.kind)
  }

  const startTyping = (initial?: string) => {
    cancelledRef.current = false
    setTyping(initial ?? (value === null ? '' : formatNumber(value, lang)))
  }

  const key = (dir: -1 | 1, label: string) => (
    <button
      type="button"
      className={held === dir ? 'k held' : 'k'}
      aria-label={label}
      disabled={value === null}
      onPointerDown={(e) => {
        if (value === null) return
        e.preventDefault()
        start(dir)
      }}
      onPointerUp={stop}
      onPointerCancel={stop}
      onPointerLeave={stop}
      // A pointer press is handled above. A click without one (Enter, Space, a screen reader's
      // activation) has detail 0 and steps once.
      onClick={(e) => {
        if (e.detail === 0) tick(dir)
      }}
    >
      <Icon name={dir < 0 ? 'minus' : 'plus'} />
    </button>
  )

  const valueText = value === null ? t('app.stepper.empty') : `${formatNumber(value, lang)} ${unit}`

  return (
    <div className="stepper">
      {key(-1, t('app.stepper.minus', { value: formatNumber(STEP, lang), unit }))}
      <div
        className={cx('val', value === null && 'is-empty')}
        role="spinbutton"
        tabIndex={0}
        aria-label={label ?? t('app.stepper.label')}
        aria-valuenow={value ?? undefined}
        aria-valuemin={min}
        aria-valuemax={max}
        aria-valuetext={valueText}
        onClick={() => startTyping()}
        onKeyDown={(e) => {
          if (typing !== null) return
          if (e.key === 'ArrowUp') {
            e.preventDefault()
            tick(1)
          } else if (e.key === 'ArrowDown') {
            e.preventDefault()
            tick(-1)
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault()
            startTyping()
          } else if (/^[\d.,]$/.test(e.key)) {
            e.preventDefault()
            startTyping(e.key)
          }
        }}
      >
        {value === null ? (
          <span className="stepper-empty" aria-hidden="true">{placeholder ?? '—'}</span>
        ) : (
          <>
            <Odometer value={formatNumber(value, lang)} decorative />
            <span className="u" aria-hidden="true">{unit}</span>
          </>
        )}
        {typing !== null && (
          <input
            autoFocus
            inputMode="decimal"
            defaultValue={typing}
            aria-label={unit}
            onFocus={(e) => {
              if (typing !== '' && value !== null) e.currentTarget.select()
            }}
            onBlur={(e) => commit(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                e.currentTarget.blur()
              }
              if (e.key === 'Escape') {
                e.preventDefault()
                cancelledRef.current = true
                e.currentTarget.blur()
              }
            }}
          />
        )}
      </div>
      {key(1, t('app.stepper.plus', { value: formatNumber(STEP, lang), unit }))}
    </div>
  )
}
