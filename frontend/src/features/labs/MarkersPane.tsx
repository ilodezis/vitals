import { useMemo, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { sessionQuery } from '@/app/session'
import { api, failText, ok } from '@/api/client'
import { MarkerChart } from '@/components/charts/MarkerChart'
import { FilterRow } from '@/components/controls/Choices'
import { ConfirmButton } from '@/components/controls/ConfirmButton'
import { Disclosure } from '@/components/controls/Disclosure'
import { DomainAlerts } from '@/components/controls/DomainAlerts'
import { Badge, Delta, TextButton } from '@/components/controls/Marks'
import { RangeBar } from '@/components/controls/Meters'
import { Section } from '@/components/controls/Section'
import { toast } from '@/components/controls/toast'
import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { longDate, parseIsoDate, shortDate } from '@/lib/dates'
import { formatNumber, precisionForRange } from '@/lib/format'
import { DropZone } from './DropZone'
import { filterLabMarkers, groupArchiveByDate, normalizeGroupKey, pickSelectedMarker } from './labsFilter'
import { buildMarkerNote, formatLabUnit, rangeText } from './notes'
import { refreshMedical } from './recordsQuery'
import { countLatestOutOfRange, effectiveStatusOf, type LabMarker, type LabsView } from './types'

/** A stretch of the scale that reads better than the whole range for markers whose reference range
 *  is very wide next to where the results sit. The server will send this with the marker. */
const FOCUS: Record<string, readonly [number, number]> = { vitd: [10, 60], tg: [60, 190], fer: [20, 160] }

interface MarkersPaneProps {
  view: LabsView
  /** A marker the address points at, by name. */
  marker: string | null
  onPick: () => void
}

/** The lab values: the latest of each marker against its range, and beside the list the one that is open. */
export function MarkersPane({ view, marker, onPick }: MarkersPaneProps) {
  const { t, tOr, lang } = useT()
  const { desktop } = useLayout()
  const queryClient = useQueryClient()
  const pointed = marker === null ? undefined : view.markers.find((m) => m.name === marker)

  const [filter, setFilter] = useState(pointed?.freshness === 'archive' ? 'archive' : 'main')
  const [filtered, setFiltered] = useState(false)
  const [selected, setSelected] = useState<string | null>(pointed?.id ?? null)
  const [catalogOpen, setCatalogOpen] = useState(false)

  const hrtEnabled = useQuery({ ...sessionQuery, retry: false }).data?.enabled_modules?.hrt === true

  const outCount = useMemo(() => countLatestOutOfRange(view.markers, view.outOfRangeCount), [view.markers, view.outOfRangeCount])
  const archiveCount = view.markers.filter((m) => m.freshness === 'archive').length
  const retestCount = view.markers.filter((m) => m.freshness === 'retest').length
  const visible = useMemo(() => filterLabMarkers(view.markers, filter, hrtEnabled), [view.markers, filter, hrtEnabled])
  const activeSelected = pickSelectedMarker(visible, selected, desktop)
  const shown = visible.find((m) => m.id === activeSelected) ?? null

  const handleDeleteResult = async (resultId: string) => {
    try {
      await ok(api.DELETE('/api/v1/labs/results/{result_id}', { params: { path: { result_id: parseInt(resultId, 10) } } }))
      toast(t('common.deleted'))
      refreshMedical(queryClient)
    } catch (err) {
      toast(failText(err, t('app.delete_failed')), { icon: 'warn' })
    }
  }

  const markerDecimals = (m: LabMarker) => precisionForRange(m.value, m.lo, m.hi, m.decimals)
  const num = (m: LabMarker, v: number) => formatNumber(v, lang, markerDecimals(m))
  const range = (m: LabMarker) => rangeText(m, (v) => num(m, v))
  const pick = (id: string) => setSelected((prev) => (desktop ? id : prev === id ? null : id))
  const statusText = (m: LabMarker) => t(`app.labs.status.${effectiveStatusOf(m)}`)
  const groupName = (m: LabMarker) => tOr(`app.lab_cat.${normalizeGroupKey(m.groupKey)}`, m.group)
  const dateIsoOf = (m: LabMarker) => m.dateIso ?? view.collectedIso
  const noteFor = (m: LabMarker) =>
    buildMarkerNote({ ...m, unit: formatLabUnit(m.unit) }, { collectedIso: dateIsoOf(m), lang, t, formatVal: (v) => num(m, v) })
  const chartOf = (m: LabMarker) => (
    <MarkerChart
      lo={m.lo}
      hi={m.hi}
      min={m.min}
      max={m.max}
      decimals={m.decimals}
      history={m.history.map((h) => ({ date: parseIsoDate(h.dateIso), value: h.value }))}
      focus={FOCUS[m.id]}
    />
  )
  const deleteConfirmText = (m: LabMarker) => {
    const latestIso = m.history[m.history.length - 1]?.dateIso ?? dateIsoOf(m)
    const unit = formatLabUnit(m.unit)
    return t('app.labs.confirm_delete', {
      name: m.name,
      date: shortDate(parseIsoDate(latestIso), lang),
      value: `${num(m, m.value)}${unit ? ` ${unit}` : ''}`,
    })
  }
  const prevValuesText = (m: LabMarker) => {
    const prior = m.history.slice(0, -1).slice(-3).reverse()
    return prior.length === 0 ? '—' : prior.map((h) => num(m, h.value)).join(' · ')
  }

  const renderTable = (items: readonly LabMarker[]) => (
    <div className="mk-tbl-wrap">
      <table className="mk-tbl">
        <thead>
          <tr>
            <th>{t('app.labs.col_marker')}</th>
            <th className="num-c">{t('app.labs.col_value')}</th>
            <th>{t('app.labs.col_scale')}</th>
            <th className="num-c">{t('app.labs.col_norm')}</th>
            <th>{t('app.labs.col_verdict')}</th>
            <th className="num-c">{t('app.labs.col_prev')}</th>
            <th className="num-c">{t('app.labs.col_date')}</th>
          </tr>
        </thead>
        <tbody>
          {items.map((m) => {
            const bad = effectiveStatusOf(m) !== 'ok'
            const unit = formatLabUnit(m.unit)
            return (
              <tr key={m.id} className={cx(activeSelected === m.id && 'sel')} onClick={() => pick(m.id)}>
                <td>
                  <button type="button" className="mk-t-btn">
                    <span className="t">{m.name}</span>
                    <span className="m">{groupName(m)}</span>
                  </button>
                </td>
                <td className={cx('num-c v', bad && 'bad')}>
                  {num(m, m.value)}
                  {unit !== '' && <span className="u"> {unit}</span>}
                </td>
                <td>
                  <RangeBar value={m.value} lo={m.lo} hi={m.hi} min={m.min} max={m.max} tone={bad ? 'bad' : ''} />
                </td>
                <td className="num-c">{range(m)}</td>
                <td>
                  <span className={cx('st', bad ? 'bad' : 'fine')}>{statusText(m)}</span>
                </td>
                <td className="num-c prev">{prevValuesText(m)}</td>
                <td className="num-c dt">{shortDate(parseIsoDate(dateIsoOf(m)), lang)}</td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </div>
  )

  // Grouped by date the rows do not repeat it.
  const renderRows = (items: readonly LabMarker[], dated: boolean) => (
    <div className="rows mk-list">
      {items.map((m, i) => {
        const bad = effectiveStatusOf(m) !== 'ok'
        const open = activeSelected === m.id
        const meta = [groupName(m), dated && shortDate(parseIsoDate(dateIsoOf(m)), lang), dated && m.freshness === 'retest' && t('app.labs.freshness.retest')]
        return (
          <div
            key={m.id}
            className={cx('row', 'mk', open && 'sel', filtered && 'enter')}
            style={filtered ? { animationDelay: `${i * 25}ms` } : undefined}
            role="group"
            aria-label={m.name}
            onClick={() => pick(m.id)}
          >
            <button type="button" className="mk-name" aria-expanded={desktop ? undefined : open}>
              <span className="mk-name-top">
                <span className="t">{m.name}</span>
                {!desktop && <Icon name="chevR" className="mk-chev" />}
              </span>
              <span className="m">{meta.filter(Boolean).join(' · ')}</span>
            </button>
            <div className="mk-value">
              <div className={cx('v', bad && 'bad')}>
                {num(m, m.value)}
                <span className="u">{formatLabUnit(m.unit)}</span>
              </div>
              <div className={cx('st', bad ? 'bad' : 'fine')}>{statusText(m)}</div>
            </div>
            <RangeBar value={m.value} lo={m.lo} hi={m.hi} min={m.min} max={m.max} tone={bad ? 'bad' : ''} />
            <div className="scale">
              <span>{num(m, m.min)}</span>
              <span>{t('app.labs.norm', { range: range(m) })}</span>
              <span>{num(m, m.max)}</span>
            </div>
            <div className={cx('mk-detail', 'collapse', open && 'open')}>
              <div>
                <div className="mk-detail-in">
                  {open && !desktop && chartOf(m)}
                  <p className="mk-note">{noteFor(m)}</p>
                  <div className="mk-detail-acts">
                    <ConfirmButton
                      key={`${m.id}-${open}`}
                      text
                      stopPropagation
                      label={t('common.delete')}
                      confirmLabel={deleteConfirmText(m)}
                      onConfirm={() => handleDeleteResult(m.id)}
                    />
                  </div>
                </div>
              </div>
            </div>
          </div>
        )
      })}
    </div>
  )

  return (
    <>
      <div className="labs-alerts">
        <DomainAlerts domain="labs" foldInfo />
      </div>

      {view.markers.length === 0 ? (
        <DropZone onPick={onPick} />
      ) : (
        <>
          <div className="labs-filters">
            <FilterRow
              value={filter}
              onChange={(id) => {
                setFilter(id)
                setFiltered(true)
              }}
              options={[
                { id: 'main', label: t('app.labs.filter_main'), count: view.markers.length - archiveCount },
                { id: 'out', label: t('app.labs.filter_out'), count: outCount },
                { id: 'retest', label: t('app.labs.filter_retest'), count: retestCount },
                { id: 'archive', label: t('app.labs.filter_archive'), count: archiveCount },
              ]}
            />
          </div>

          <div className="grid labs-grid">
            <div className="c7">
              {visible.length === 0 ? (
                <div className="empty">
                  <Icon name="flask" />
                  <p>{t('app.labs.filter_empty')}</p>
                  <TextButton onClick={() => setFilter('main')}>{t('app.labs.show_all')}</TextButton>
                </div>
              ) : filter === 'archive' ? (
                <div className="labs-archive">
                  {groupArchiveByDate(visible, view.collectedIso).map((group) => (
                    <div key={group.dateIso}>
                      <h3 className="labs-archive-h">{longDate(parseIsoDate(group.dateIso), lang)}</h3>
                      {renderTable(group.items)}
                      {renderRows(group.items, false)}
                    </div>
                  ))}
                </div>
              ) : (
                <>
                  {renderTable(visible)}
                  {renderRows(visible, true)}
                </>
              )}
            </div>

            <div className="c5">
              <div className="lab-side sticky">
                {shown !== null && (
                  <div className="panel" key={shown.id}>
                    <div className="panel-h">
                      <h3>{shown.name}</h3>
                      <span className="sub">{longDate(parseIsoDate(dateIsoOf(shown)), lang)}</span>
                    </div>
                    <div className="fig-hero lab-hero">
                      <div className={cx('big', effectiveStatusOf(shown) !== 'ok' && 'bad')}>
                        {num(shown, shown.value)}
                        <span className="unit">{formatLabUnit(shown.unit)}</span>
                      </div>
                      <div className="side">
                        <Delta tone={effectiveStatusOf(shown) !== 'ok' ? 'bad' : undefined}>{statusText(shown)}</Delta>
                        <span className="sub">{t('app.labs.norm', { range: range(shown) })}</span>
                      </div>
                    </div>
                    {desktop && <div className="lab-chart">{chartOf(shown)}</div>}
                    <p className="mk-note">{noteFor(shown)}</p>
                    <div className="rows lab-history">
                      {[...shown.history].reverse().map((h) => (
                        <div key={h.dateIso} className="row r-kv lab-past">
                          <span className="m">{longDate(parseIsoDate(h.dateIso), lang)}</span>
                          <div className={cx('v', (h.value < shown.lo || h.value > shown.hi) && 'bad')}>
                            {num(shown, h.value)}
                            <span className="u">{formatLabUnit(shown.unit)}</span>
                          </div>
                        </div>
                      ))}
                    </div>
                    <div className="mk-detail-acts">
                      <ConfirmButton
                        key={shown.id}
                        text
                        label={t('common.delete')}
                        confirmLabel={deleteConfirmText(shown)}
                        onConfirm={() => handleDeleteResult(shown.id)}
                      />
                    </div>
                  </div>
                )}
              </div>
            </div>
          </div>
        </>
      )}

      {view.catalog.length > 0 && (
        <Section className="lab-catalog">
          <Disclosure open={catalogOpen} onToggle={() => setCatalogOpen(!catalogOpen)} title={t('app.labs.catalog_title')} count={view.catalog.length}>
            <div className="rows">
              {view.catalog.map((c) => (
                <div key={c.name} className="row r-kv tight">
                  <span className="t plain">
                    {c.name}
                    {c.tier === 1 && (
                      <Badge tone="bad" className="lab-tier">
                        {t('app.labs.tier1')}
                      </Badge>
                    )}
                  </span>
                  <span className="m num">
                    {c.retestIntervalDays == null
                      ? '—'
                      : [
                          t('app.labs.retest_every', { days: c.retestIntervalDays }),
                          c.deferUntil ? t('app.labs.deferred_until', { date: shortDate(parseIsoDate(c.deferUntil), lang) }) : null,
                        ]
                          .filter((x) => x !== null)
                          .join(' · ')}
                  </span>
                </div>
              ))}
            </div>
          </Disclosure>
        </Section>
      )}
    </>
  )
}
