import { useEffect, useState } from 'react'
import { useRouter, useRouterState } from '@tanstack/react-router'
import { SCREEN_PATH } from '@/components/shell/nav'

export type MedicalTab = 'markers' | 'records'

/** What the medical screen keeps in its address. */
export interface MedicalParams {
  tab: MedicalTab
  /** The report that is open. */
  record: number | null
  /** The marker a link points at, by name. */
  marker: string | null
}

export function parseMedicalParams(search: string): MedicalParams {
  const q = new URLSearchParams(search)
  const id = Number(q.get('record'))
  const record = Number.isInteger(id) && id > 0 ? id : null
  return { tab: q.get('tab') === 'records' || record !== null ? 'records' : 'markers', record, marker: q.get('marker') || null }
}

/** The address of a set of params: only what differs from the plain screen is written. */
export function medicalSearch({ tab, record, marker }: MedicalParams): Record<string, string | number> {
  if (tab === 'records') return record === null ? { tab } : { tab, record }
  return marker === null ? {} : { marker }
}

/** The address as the screen's state. A phone keeps this screen mounted under the next one: while the
 *  address is another screen's, the last own one stands. */
export function useMedicalParams(): {
  params: MedicalParams
  /** The screen is the one on show, not one waiting underneath. */
  onTop: boolean
  go: (next: MedicalParams, options?: { push?: boolean }) => void
} {
  const router = useRouter()
  const search = useRouterState({ select: (s) => (s.location.pathname === SCREEN_PATH.labs ? s.location.searchStr : null) })
  const [last, setLast] = useState(search ?? '')
  useEffect(() => {
    if (search !== null) setLast(search)
  }, [search])

  return {
    params: parseMedicalParams(search ?? last),
    onTop: search !== null,
    go: (next, options = {}) => {
      void router.navigate({ to: SCREEN_PATH.labs as never, search: medicalSearch(next) as never, replace: options.push !== true })
    },
  }
}
