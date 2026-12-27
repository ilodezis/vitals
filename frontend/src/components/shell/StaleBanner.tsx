import { useEffect, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { computeStaleSnapshot, formatStaleLabel, type StaleSnapshot } from './stale'

/** Compact inline notice shown at the top of a screen while cached data stays visible after a failed refresh. */
export function StaleBanner() {
  const queryClient = useQueryClient()
  const { t, lang } = useT()
  const [snapshot, setSnapshot] = useState<StaleSnapshot | null>(() =>
    computeStaleSnapshot(queryClient.getQueryCache().getAll()),
  )

  useEffect(() => {
    const cache = queryClient.getQueryCache()
    const sync = () => setSnapshot(computeStaleSnapshot(cache.getAll()))
    sync()
    return cache.subscribe(sync)
  }, [queryClient])

  if (snapshot === null) return null

  const label = formatStaleLabel(snapshot.updatedAt, new Date(), lang, t)
  const retry = () => {
    void queryClient.refetchQueries({
      predicate: (q) => q.state.data !== undefined && q.state.status === 'error',
    })
  }

  return (
    <div className="stale-bar" role="status" aria-live="polite">
      <Icon name="wifiOff" />
      <span className="stale-bar-t">{label}</span>
      <button type="button" className="ghost" disabled={snapshot.retrying} onClick={retry}>
        {t('app.retry')}
      </button>
    </div>
  )
}
