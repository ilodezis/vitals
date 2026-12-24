import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useT } from '@/i18n/useT'
import { Alert } from './Alert'
import { alertsQuery, partitionDomainAlerts, toneOf, useHideAlerts, type SystemAlert } from './alerts'
import { Disclosure } from './Disclosure'
import { TextButton } from './Marks'

interface DomainAlertsProps {
  /** Whose alerts: a `Domain` value of the server ("weight", "garmin"). */
  domain: string
  /** The query key of the screen that shows them, when it is not the domain's name. */
  scope?: string
  /** Keep blockers and warnings visible, while quiet notes fold under a compact disclosure. */
  foldInfo?: boolean
}

/** What the system has to say about one domain, at the top of that domain's screen: each
 *  alert with a way to hide it, and "Hide all" once there is more than one. Nothing is drawn
 *  while there is nothing to say — or while it is not known yet. */
export function DomainAlerts({ domain, scope = domain, foldInfo = false }: DomainAlertsProps) {
  const { t } = useT()
  const [infoOpen, setInfoOpen] = useState(false)
  const alerts = useQuery(alertsQuery(scope, domain)).data
  const { hide, hideAll } = useHideAlerts(scope)
  if (alerts === undefined || alerts.length === 0) return null

  const { urgent, info } = foldInfo
    ? partitionDomainAlerts(alerts)
    : { urgent: alerts, info: [] as SystemAlert[] }

  const renderAlert = (a: SystemAlert) => (
    <Alert
      key={a.id}
      tone={toneOf(a.severity)}
      evidence={a.overridden ? t('alert.overridden') : undefined}
      onDismiss={() => hide(a.id)}
      dismissLabel={t('alert.hide')}
    >
      {a.message}
    </Alert>
  )

  return (
    <section className="sec alerts-sec">
      {alerts.length > 1 ? (
        <div className="alerts-h">
          <TextButton onClick={() => hideAll(domain)}>{t('alert.hide_all')}</TextButton>
        </div>
      ) : null}
      {urgent.length > 0 && <div className="alerts">{urgent.map(renderAlert)}</div>}
      {info.length > 0 && (
        <div className={urgent.length > 0 ? 'alerts-fold mt-s3' : 'alerts-fold'}>
          <Disclosure
            open={infoOpen}
            onToggle={() => setInfoOpen((v) => !v)}
            title={t('alert.info_group')}
            count={info.length}
          >
            <div className="alerts">{info.map(renderAlert)}</div>
          </Disclosure>
        </div>
      )}
    </section>
  )
}
