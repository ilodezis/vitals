import { useMemo } from 'react'
import { queryOptions, useQuery, useSuspenseQuery } from '@tanstack/react-query'
import { api } from '@/api/client'
import type { SessionView } from '@/components/shell/nav'
import { parseIsoDate, toIsoDate } from '@/lib/dates'

/** `GET /api/v1/session`: who is signed in, the language, the module switches, the navigation
 *  built from them and the rail's status card. The root route loads it before anything draws. */
export const sessionQuery = queryOptions({
  queryKey: ['session'],
  queryFn: async (): Promise<SessionView> => {
    const { data } = await api.GET('/api/v1/session')
    if (data === undefined) throw new Error('The session could not be read')
    return data
  },
  // The shell is drawn from it on every screen, and every screen's header reads it: a refetch on
  // each mount was a request per navigation. A write that changes it (a switched module, a new
  // weigh-in in the rail) invalidates it explicitly; what can change on its own — the date, at
  // midnight — is caught on the next screen after a minute, and whenever the app comes back.
  staleTime: 60_000,
  refetchOnWindowFocus: 'always',
})

export const useSession = (): SessionView => useSuspenseQuery(sessionQuery).data

/** Today's date for a new entry, given the server's date as last read.
 *
 *  The server's date (`VITALS_TIMEZONE`) wins — except when it is behind the device's calendar.
 *  The date never runs backwards, so that only means the reading is stale: the app was opened in
 *  the morning from a cache written last night, and a weight saved before the refetch landed
 *  would go on yesterday and push yesterday's reading out. */
export function freshTodayIso(serverToday: string | undefined, now: Date = new Date()): string {
  const device = toIsoDate(now)
  if (!serverToday) return device
  return serverToday < device ? device : serverToday
}

/** The local date (see `freshTodayIso`), with a local-calendar fallback for isolated component
 *  tests where session isn't prefetched. */
export const useToday = (): Date => {
  const iso = useTodayIso()
  return useMemo(() => parseIsoDate(iso), [iso])
}

export const useTodayIso = (): string => {
  const { data } = useQuery({ ...sessionQuery, retry: false })
  return freshTodayIso(data?.today)
}
