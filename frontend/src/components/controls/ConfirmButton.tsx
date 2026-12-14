import { useEffect, useRef, useState, type FocusEvent, type KeyboardEvent, type MouseEvent, type ReactNode } from 'react'
import { Icon, type IconName } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { TextButton } from './Marks'

/** How long a first press stays armed before the button goes back to what it was. */
export const DISARM_MS = 4000

/** The first press asks, the second one does it. */
export function pressConfirm(armed: boolean): { armed: boolean; fire: boolean } {
  return armed ? { armed: false, fire: true } : { armed: true, fire: false }
}

export interface ConfirmControllerState {
  armed: boolean
  pending: boolean
  targetId: string | number | null
}

export interface ConfirmController {
  setTarget: (id: string | number | null) => void
  press: () => { armed: boolean; fire: boolean }
  blur: () => void
  dispose: () => void
  getState: () => ConfirmControllerState
}

/** Headless controller for two-step destructive confirmation: first press arms with an
 *  auto-disarm timer, second press runs the action while ignoring double-clicks until settled,
 *  and switching target IDs or blurring resets armed state so another item is never deleted. */
export function createConfirmController(options: {
  onConfirm: () => void | Promise<unknown>
  disarmMs?: number
}): ConfirmController {
  const disarmMs = options.disarmMs ?? DISARM_MS
  let armed = false
  let pending = false
  let targetId: string | number | null = null
  let timer: ReturnType<typeof setTimeout> | undefined

  const clearTimer = () => {
    if (timer !== undefined) {
      clearTimeout(timer)
      timer = undefined
    }
  }

  return {
    setTarget(id) {
      if (id === targetId) return
      clearTimer()
      armed = false
      pending = false
      targetId = id
    },
    press() {
      if (pending) return { armed: false, fire: false }
      if (!armed) {
        armed = true
        clearTimer()
        timer = setTimeout(() => {
          timer = undefined
          armed = false
        }, disarmMs)
        return { armed: true, fire: false }
      }
      clearTimer()
      armed = false
      pending = true
      try {
        const res = options.onConfirm()
        if (res != null && typeof (res as PromiseLike<unknown>).then === 'function') {
          Promise.resolve(res)
            .catch(() => undefined)
            .finally(() => {
              pending = false
            })
        } else {
          pending = false
        }
      } catch {
        pending = false
      }
      return { armed: false, fire: true }
    },
    blur() {
      clearTimer()
      armed = false
    },
    dispose() {
      clearTimer()
    },
    getState() {
      return { armed, pending, targetId }
    },
  }
}

interface ConfirmButtonProps {
  /** What the button does, for a screen reader and the tooltip ("Delete"). */
  label: string
  /** Explicit confirmation prompt shown after the first press (e.g. item name or details). */
  confirmLabel?: string
  onConfirm: () => void | Promise<unknown>
  icon?: IconName
  /** Draw the label next to the icon: a text action instead of a row's icon. */
  text?: boolean
  disabled?: boolean
  /** Prevent click from bubbling to an expandable parent row. */
  stopPropagation?: boolean
  className?: string
}

/** An action that cannot be taken back (a delete without an Undo): it asks first. The first
 *  press turns the button into the question, a second one within a few seconds confirms it;
 *  looking away — focus moving on, the time running out — leaves everything as it was. */
export function ConfirmButton({
  label,
  confirmLabel,
  onConfirm,
  icon = 'trash',
  text = false,
  disabled = false,
  stopPropagation = false,
  className,
}: ConfirmButtonProps) {
  const { t } = useT()
  const [armed, setArmed] = useState(false)
  const [pending, setPending] = useState(false)
  const alive = useRef(true)

  useEffect(() => {
    alive.current = true
    return () => {
      alive.current = false
    }
  }, [])

  useEffect(() => {
    if (!armed) return
    const timer = window.setTimeout(() => setArmed(false), DISARM_MS)
    return () => window.clearTimeout(timer)
  }, [armed])

  const press = (e: MouseEvent<HTMLButtonElement>) => {
    if (stopPropagation) e.stopPropagation()
    if (disabled || pending) return
    const step = pressConfirm(armed)
    setArmed(step.armed)
    if (step.fire) {
      setPending(true)
      try {
        const res = onConfirm()
        if (res != null && typeof (res as PromiseLike<unknown>).then === 'function') {
          Promise.resolve(res)
            .catch(() => undefined)
            .finally(() => {
              if (alive.current) setPending(false)
            })
        } else if (alive.current) {
          setPending(false)
        }
      } catch {
        if (alive.current) setPending(false)
      }
    }
  }

  const question = confirmLabel ?? t('common.confirm_question')

  if (text) {
    return (
      <TextButton
        icon={armed ? 'warn' : icon}
        danger={armed}
        disabled={disabled || pending}
        className={className}
        onClick={press}
        onBlur={() => setArmed(false)}
      >
        {armed ? question : label}
      </TextButton>
    )
  }
  return (
    <button
      type="button"
      className={cx('ibtn', 'danger', armed && 'armed', className)}
      aria-label={armed ? (confirmLabel ?? `${label}: ${question}`) : label}
      title={armed ? question : label}
      disabled={disabled || pending}
      onClick={press}
      onBlur={() => setArmed(false)}
    >
      <Icon name={armed ? 'warn' : icon} />
    </button>
  )
}

interface ActionMenuProps {
  label: string
  children: (close: () => void) => ReactNode
  className?: string
  stopPropagation?: boolean
}

/** Row-level action menu keeping secondary and destructive actions behind a 44×44 trigger. */
export function ActionMenu({ label, children, className, stopPropagation = false }: ActionMenuProps) {
  const [open, setOpen] = useState(false)
  const wrapRef = useRef<HTMLDivElement>(null)
  const triggerRef = useRef<HTMLButtonElement>(null)
  const popRef = useRef<HTMLDivElement>(null)

  const close = (restoreFocus = false) => {
    setOpen(false)
    if (restoreFocus) triggerRef.current?.focus()
  }

  useEffect(() => {
    if (!open) return
    const onPointerDown = (e: PointerEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) {
        setOpen(false)
      }
    }
    document.addEventListener('pointerdown', onPointerDown)
    return () => document.removeEventListener('pointerdown', onPointerDown)
  }, [open])

  const handleBlur = (e: FocusEvent<HTMLDivElement>) => {
    if (e.relatedTarget !== null && !wrapRef.current?.contains(e.relatedTarget as Node)) {
      setOpen(false)
    }
  }

  const handleKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === 'Escape') {
      e.preventDefault()
      e.stopPropagation()
      close(true)
      return
    }
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Home' || e.key === 'End') {
      const items = Array.from(popRef.current?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? [])
      if (items.length === 0) return
      e.preventDefault()
      const idx = items.indexOf(document.activeElement as HTMLButtonElement)
      let next = 0
      if (e.key === 'ArrowDown') next = idx < 0 ? 0 : (idx + 1) % items.length
      else if (e.key === 'ArrowUp') next = idx < 0 ? items.length - 1 : (idx - 1 + items.length) % items.length
      else if (e.key === 'End') next = items.length - 1
      items[next]?.focus()
    }
  }

  return (
    <div ref={wrapRef} className={cx('act-menu', className)} onBlur={handleBlur}>
      <button
        ref={triggerRef}
        type="button"
        className="ibtn act-menu-btn"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={label}
        onClick={(e) => {
          if (stopPropagation) e.stopPropagation()
          setOpen((v) => !v)
        }}
      >
        <Icon name="more" />
      </button>
      {open && (
        <div
          ref={popRef}
          className="act-menu-pop"
          role="menu"
          aria-label={label}
          onKeyDown={handleKeyDown}
          onClick={(e) => {
            if (stopPropagation) e.stopPropagation()
          }}
        >
          {children(() => close(false))}
        </div>
      )}
    </div>
  )
}
