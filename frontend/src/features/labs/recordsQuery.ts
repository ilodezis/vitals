import { keepPreviousData, queryOptions, type QueryClient } from '@tanstack/react-query'
import { api, ok, RequestError } from '@/api/client'
import type { components } from '@/api/schema'

export type RecordListItem = components['schemas']['MedicalRecordListItem']
export type RecordDetail = components['schemas']['MedicalRecordDetail']
export type RecordFile = components['schemas']['MedicalRecordFile']

export interface RecordFilter {
  q: string
  kind: string | null
  specialty: string | null
}

export const NO_FILTER: RecordFilter = { q: '', kind: null, specialty: null }

/** The most the server hands over at once; one person's reports fit in it many times over. */
const LIST_LIMIT = 500

export const recordsQuery = (filter: RecordFilter = NO_FILTER) =>
  queryOptions({
    queryKey: ['records', 'list', filter.q, filter.kind, filter.specialty],
    queryFn: () =>
      ok(
        api.GET('/api/v1/records', {
          params: { query: { q: filter.q || undefined, kind: filter.kind ?? undefined, specialty: filter.specialty ?? undefined, limit: LIST_LIMIT } },
        }),
      ),
    staleTime: 60_000,
    // The list a filter replaces stays until the next one is here.
    placeholderData: keepPreviousData,
  })

/** One report with its files; null once it is gone. */
export const recordQuery = (id: number) =>
  queryOptions({
    queryKey: ['records', 'one', id],
    queryFn: async (): Promise<RecordDetail | null> => {
      try {
        return await ok(api.GET('/api/v1/records/{record_id}', { params: { path: { record_id: id } } }))
      } catch (err) {
        if (err instanceof RequestError && err.status === 404) return null
        throw err
      }
    },
    staleTime: 60_000,
  })

/** Send scans to a report that is already saved. */
export async function attachFiles(recordId: number, files: readonly File[]): Promise<void> {
  const body = new FormData()
  for (const f of files) body.append('files', f, f.name)
  const res = await fetch(`/api/v1/records/${recordId}/files`, { method: 'POST', body, credentials: 'same-origin' })
  if (!res.ok) throw new RequestError(res.status)
}

/** A document touches the markers, the reports, the timeline and, with its steps, Today. */
export function refreshMedical(client: QueryClient): void {
  for (const key of ['labs', 'records', 'timeline', 'today', 'session']) void client.invalidateQueries({ queryKey: [key] })
}
