import { useEffect, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { stepZoom, ZOOM_MAX, ZOOM_MIN } from './zoom'

interface PageViewerProps {
  /** Addresses of the page pictures, in reading order. */
  pages: readonly string[]
  page: number
  onPage: (page: number) => void
  /** What to say when there is no picture to show. */
  empty?: string
  /** Buttons at the end of the bar (download, close). */
  actions?: ReactNode
  className?: string
}

/** A document's pages, one at a time: arrows and keys turn them, the buttons, a double click or
 *  Ctrl with the wheel bring them closer, and a zoomed page is dragged or scrolled. */
export function PageViewer({ pages, page, onPage, empty, actions, className }: PageViewerProps) {
  const { t } = useT()
  const [zoom, setZoom] = useState(ZOOM_MIN)
  const [failed, setFailed] = useState<string | null>(null)
  const pane = useRef<HTMLDivElement>(null)
  const drag = useRef<{ id: number; x: number; y: number; left: number; top: number } | null>(null)
  const at = Math.min(page, Math.max(pages.length - 1, 0))
  const src = pages[at]

  const turn = (to: number) => {
    if (to < 0 || to >= pages.length) return
    setZoom(ZOOM_MIN)
    onPage(to)
  }

  // React listens to the wheel passively, and the browser would zoom the whole page.
  useEffect(() => {
    const el = pane.current
    if (el === null) return
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey) return
      e.preventDefault()
      setZoom((z) => stepZoom(z, e.deltaY < 0 ? 1 : -1))
    }
    el.addEventListener('wheel', onWheel, { passive: false })
    return () => el.removeEventListener('wheel', onWheel)
  }, [])

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key === 'ArrowLeft') turn(at - 1)
    else if (e.key === 'ArrowRight') turn(at + 1)
    else if (e.key === '+' || e.key === '=') setZoom((z) => stepZoom(z, 1))
    else if (e.key === '-') setZoom((z) => stepZoom(z, -1))
    else return
    e.preventDefault()
  }

  // A finger scrolls the pane by itself; a mouse has to be given something to hold.
  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    if (e.pointerType !== 'mouse' || e.button !== 0 || zoom === ZOOM_MIN) return
    const el = e.currentTarget
    drag.current = { id: e.pointerId, x: e.clientX, y: e.clientY, left: el.scrollLeft, top: el.scrollTop }
    el.setPointerCapture(e.pointerId)
  }
  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    const d = drag.current
    if (d === null || d.id !== e.pointerId) return
    e.currentTarget.scrollLeft = d.left - (e.clientX - d.x)
    e.currentTarget.scrollTop = d.top - (e.clientY - d.y)
  }
  const onPointerEnd = () => {
    drag.current = null
  }

  return (
    <div className={cx('pgv', className)} onKeyDown={onKeyDown}>
      <div
        ref={pane}
        className={cx('pgv-pane', zoom > ZOOM_MIN && 'zoomed')}
        tabIndex={0}
        role="group"
        aria-label={t('app.med.page_of', { n: at + 1, total: Math.max(pages.length, 1) })}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerEnd}
        onPointerCancel={onPointerEnd}
        onDoubleClick={() => setZoom(zoom === ZOOM_MIN ? 2 : ZOOM_MIN)}
      >
        {src === undefined || failed === src ? (
          <div className="pgv-none">
            <Icon name="doc" />
            <p>{empty ?? t('app.med.no_preview')}</p>
          </div>
        ) : (
          <img
            key={src}
            src={src}
            alt={t('app.med.page_of', { n: at + 1, total: pages.length })}
            draggable={false}
            decoding="async"
            style={zoom === ZOOM_MIN ? undefined : { width: `${zoom * 100}%` }}
            onError={() => setFailed(src)}
          />
        )}
      </div>
      <div className="pgv-bar">
        {pages.length > 1 && (
          <>
            <button type="button" className="ibtn" aria-label={t('app.med.page_prev')} title={t('app.med.page_prev')} disabled={at === 0} onClick={() => turn(at - 1)}>
              <Icon name="chevL" />
            </button>
            <span className="pgv-n num" aria-live="polite">
              {at + 1} / {pages.length}
            </span>
            <button type="button" className="ibtn" aria-label={t('app.med.page_next')} title={t('app.med.page_next')} disabled={at === pages.length - 1} onClick={() => turn(at + 1)}>
              <Icon name="chevR" />
            </button>
          </>
        )}
        <span className="pgv-gap" />
        <button type="button" className="ibtn" aria-label={t('app.med.zoom_out')} title={t('app.med.zoom_out')} disabled={zoom === ZOOM_MIN} onClick={() => setZoom(stepZoom(zoom, -1))}>
          <Icon name="minus" />
        </button>
        <button type="button" className="ibtn" aria-label={t('app.med.zoom_in')} title={t('app.med.zoom_in')} disabled={zoom === ZOOM_MAX || src === undefined} onClick={() => setZoom(stepZoom(zoom, 1))}>
          <Icon name="plus" />
        </button>
        {actions}
      </div>
    </div>
  )
}
