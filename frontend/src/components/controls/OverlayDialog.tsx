import { useLayoutEffect, useRef, type ReactNode } from 'react'
import { cx } from '@/lib/cx'

interface OverlayDialogProps {
  label: string
  /** Esc, the system's back gesture: a wish to leave. The owner decides whether to unmount. */
  onClose: () => void
  className?: string
  children: ReactNode
}

/** A full-window surface over the whole app: the browser's own modal dialog, so the page under it is
 *  out of reach of the keyboard and a screen reader, and nothing in the stage can draw above it.
 *  Mounted means open. */
export function OverlayDialog({ label, onClose, className, children }: OverlayDialogProps) {
  const dialog = useRef<HTMLDialogElement>(null)

  useLayoutEffect(() => {
    const el = dialog.current
    if (el === null) return
    if (!el.open) el.showModal()
    return () => el.close()
  }, [])

  return (
    <dialog
      ref={dialog}
      className={cx('ov', className)}
      aria-label={label}
      // The app's one-letter shortcuts belong to the page underneath.
      onKeyDown={(e) => {
        if (e.key !== 'Escape') e.nativeEvent.stopImmediatePropagation()
      }}
      onCancel={(e) => {
        if (e.target !== e.currentTarget) return
        e.preventDefault()
        onClose()
      }}
      onClose={(e) => {
        // The browser may close it over our head (a second back gesture): what is mounted stays open.
        const el = e.currentTarget
        if (e.target !== el || el.open || !el.isConnected) return
        el.showModal()
        onClose()
      }}
    >
      {children}
    </dialog>
  )
}
