import type { ReactNode } from 'react'
import { cx } from '@/lib/cx'

export interface SwitchProps {
  checked: boolean
  onChange: (next: boolean) => void
  disabled?: boolean
  className?: string
  children: ReactNode
}

/** Accessible toggle switch: track and thumb with `role="switch"`, 44px touch target, and visible focus ring. */
export function Switch({ checked, onChange, disabled = false, className, children }: SwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      className={cx('switch', checked && 'on', className)}
      onClick={() => onChange(!checked)}
    >
      <span className="switch-track" aria-hidden="true">
        <span className="switch-thumb" />
      </span>
      <span className="switch-label">{children}</span>
    </button>
  )
}
