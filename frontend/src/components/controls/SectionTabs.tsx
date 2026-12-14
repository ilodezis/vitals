import { useCallback, useLayoutEffect, useRef, useState } from 'react'
import { cx } from '@/lib/cx'

export interface TabItem {
  id: string
  label: string
  /** The real address, so the tab is a link a right-click or a long-press understands. */
  href?: string
}

interface SectionTabsProps {
  items: readonly TabItem[]
  active: string | null
  onSelect: (id: string) => void
  /** Called on hover / focus so the next screen can be fetched before the tap. */
  onPreload?: (id: string) => void
  /** The second level of "where you are": the same underline, a step quieter. */
  sub?: boolean
}

interface InkStyle {
  transform: string
  transition: string
}

const TAB_EDGE_PAD = 16

/** Computes horizontal scroll position so the active tab is inside the viewport, plus edge-fade flags. */
export function computeTabScroll(
  scrollLeft: number,
  clientWidth: number,
  scrollWidth: number,
  itemLeft: number,
  itemWidth: number,
): { nextScrollLeft: number; fadeLeft: boolean; fadeRight: boolean } {
  const maxScroll = Math.max(0, scrollWidth - clientWidth)
  if (maxScroll <= 1) {
    return { nextScrollLeft: 0, fadeLeft: false, fadeRight: false }
  }
  let next = scrollLeft
  const itemRight = itemLeft + itemWidth
  if (itemRight > scrollLeft + clientWidth - TAB_EDGE_PAD) {
    next = Math.min(maxScroll, itemRight - clientWidth + TAB_EDGE_PAD)
  } else if (itemLeft < scrollLeft + TAB_EDGE_PAD) {
    next = Math.max(0, itemLeft - TAB_EDGE_PAD)
  }
  return {
    nextScrollLeft: next,
    fadeLeft: next > 2,
    fadeRight: next < maxScroll - 2,
  }
}

/** Puts the underline under the active tab. Each screen draws its own row, so on the row's first
 *  placement the underline jumps straight there: sliding from where it was born (the first tab)
 *  reads as the page flicking back to the first section. Later moves slide. Returns whether the
 *  ink is placed; a hidden row (no width yet) waits for its resize. */
export function placeInk(ink: { style: InkStyle; readonly offsetWidth: number }, on: { offsetLeft: number; offsetWidth: number }, first: boolean): boolean {
  if (on.offsetWidth === 0) return false
  const transform = `translateX(${on.offsetLeft}px) scaleX(${on.offsetWidth / 100})`
  if (!first) {
    ink.style.transform = transform
    return true
  }
  ink.style.transition = 'none'
  ink.style.transform = transform
  void ink.offsetWidth // commit the jump before the transition comes back
  ink.style.transition = ''
  return true
}

/** "Where you are": text with an amber underline that slides to the active tab. */
export function SectionTabs({ items, active, onSelect, onPreload, sub = false }: SectionTabsProps) {
  const nav = useRef<HTMLElement>(null)
  const placed = useRef(false)
  const [fade, setFade] = useState({ left: false, right: false })

  const syncFades = useCallback((el: HTMLElement) => {
    const maxScroll = Math.max(0, el.scrollWidth - el.clientWidth)
    const nextLeft = maxScroll > 1 && el.scrollLeft > 2
    const nextRight = maxScroll > 1 && el.scrollLeft < maxScroll - 2
    setFade((prev) => (prev.left === nextLeft && prev.right === nextRight ? prev : { left: nextLeft, right: nextRight }))
  }, [])

  useLayoutEffect(() => {
    const el = nav.current
    if (el === null) return
    const place = () => {
      const on = el.querySelector<HTMLElement>('.chip.on')
      const ink = el.querySelector<HTMLElement>('.ink')
      if (on !== null && ink !== null && placeInk(ink, on, !placed.current)) {
        placed.current = true
        const scrolled = computeTabScroll(el.scrollLeft, el.clientWidth, el.scrollWidth, on.offsetLeft, on.offsetWidth)
        if (Math.abs(scrolled.nextScrollLeft - el.scrollLeft) > 1) {
          el.scrollLeft = scrolled.nextScrollLeft
        }
      }
      syncFades(el)
    }
    place()
    const observer = new ResizeObserver(place)
    observer.observe(el)
    return () => observer.disconnect()
  }, [active, items, syncFades])

  return (
    <nav
      ref={nav}
      className={cx('chips', sub && 'sub', fade.left && 'fade-l', fade.right && 'fade-r')}
      onScroll={(e) => syncFades(e.currentTarget)}
    >
      {items.map((item) => (
        <a
          key={item.id}
          href={item.href ?? '#'}
          className={cx('chip', item.id === active && 'on')}
          aria-current={item.id === active ? 'page' : undefined}
          onClick={(e) => {
            if (e.metaKey || e.ctrlKey || e.shiftKey || e.button !== 0) return
            e.preventDefault()
            onSelect(item.id)
          }}
          onPointerEnter={() => onPreload?.(item.id)}
          onFocus={() => onPreload?.(item.id)}
        >
          {item.label}
        </a>
      ))}
      <i className="ink" />
    </nav>
  )
}
