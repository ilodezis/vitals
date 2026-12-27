import { useDeferredValue, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useOwnerTodayIso } from '@/app/session'
import { FilterRow } from '@/components/controls/Choices'
import { TextButton } from '@/components/controls/Marks'
import { Icon, type IconName } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { DropZone } from './DropZone'
import { RecordCard } from './RecordCard'
import { recordDateShort } from './recordDate'
import { recordQuery, recordsQuery, type RecordListItem } from './recordsQuery'
import { RECORD_KINDS, type RecordKind } from './review'

const KIND_ICON: Record<RecordKind, IconName> = {
  consultation: 'clipboard',
  imaging: 'image',
  prescription: 'pill',
  discharge: 'doc',
  certificate: 'check',
  other: 'doc',
}

interface RecordsPaneProps {
  /** The report the address points at. */
  selected: number | null
  onSelect: (id: number | null) => void
  onMarker: (name: string) => void
  onPick: () => void
}

/** The doctors' reports: the list with its filters, and beside it the one that is open. A phone shows
 *  the list or the report. */
export function RecordsPane({ selected, onSelect, onMarker, onPick }: RecordsPaneProps) {
  const { t } = useT()
  const { desktop } = useLayout()
  const [search, setSearch] = useState('')
  const [kind, setKind] = useState('all')
  const [specialty, setSpecialty] = useState('')
  const q = useDeferredValue(search.trim())
  const list = useQuery(recordsQuery({ q, kind: kind === 'all' ? null : kind, specialty: specialty || null }))
  if (list.isError && list.data === undefined) throw list.error

  const items = list.data?.items ?? []
  const counts = list.data?.kindCounts ?? {}
  const archive = Object.values(counts).reduce((sum, n) => sum + n, 0)
  const open = selected ?? (desktop ? (items[0]?.id ?? null) : null)
  const reset = () => {
    setSearch('')
    setKind('all')
    setSpecialty('')
  }

  if (!desktop && open !== null) return <OpenRecord id={open} onSelect={onSelect} onMarker={onMarker} />
  if (list.data === undefined) return <div className="rec-loading" aria-busy="true" />
  if (archive === 0 && selected === null) {
    return (
      <div className="empty rec-none">
        <Icon name="clipboard" />
        <p>{t('app.med.empty')}</p>
        <DropZone onPick={onPick} />
      </div>
    )
  }

  return (
    <div className="grid labs-grid">
      <div className="c7">
        <div className="rec-filters">
          <label className="rec-search">
            <span className="sr-only">{t('app.med.search')}</span>
            <input className="input" type="search" placeholder={t('app.med.search')} value={search} onChange={(e) => setSearch(e.target.value)} />
          </label>
          {(list.data.specialties.length > 1 || specialty !== '') && (
            <label className="rec-spec">
              <span className="sr-only">{t('app.med.f_specialty')}</span>
              <select className="input" value={specialty} onChange={(e) => setSpecialty(e.target.value)}>
                <option value="">{t('app.med.any_specialty')}</option>
                {list.data.specialties.map((s) => (
                  <option key={s} value={s}>
                    {s}
                  </option>
                ))}
              </select>
            </label>
          )}
        </div>
        <FilterRow
          value={kind}
          onChange={setKind}
          options={[
            { id: 'all', label: t('app.med.all_kinds'), count: archive },
            ...RECORD_KINDS.filter((k) => (counts[k] ?? 0) > 0).map((k) => ({ id: k, label: t(`enum.record_kind.${k}`), count: counts[k] })),
          ]}
        />
        {items.length === 0 ? (
          <div className="empty">
            <Icon name="clipboard" />
            <p>{t('app.med.empty_found')}</p>
            <TextButton onClick={reset}>{t('app.med.reset')}</TextButton>
          </div>
        ) : (
          <div className="rec-list" aria-busy={list.isPlaceholderData}>
            {items.map((item) => (
              <RecordRow key={item.id} item={item} selected={item.id === open} onOpen={() => onSelect(item.id)} />
            ))}
          </div>
        )}
      </div>
      {desktop && (
        <div className="c5">
          <div className="sticky rec-side">{open !== null && <OpenRecord key={open} id={open} onSelect={onSelect} onMarker={onMarker} />}</div>
        </div>
      )}
    </div>
  )
}

function OpenRecord({ id, onSelect, onMarker }: { id: number } & Pick<RecordsPaneProps, 'onSelect' | 'onMarker'>) {
  const { t } = useT()
  const { data, isError, error } = useQuery(recordQuery(id))
  if (isError && data === undefined) throw error
  if (data === undefined) return <div className="rec-loading" aria-busy="true" />
  if (data === null) {
    return (
      <div className="empty">
        <Icon name="clipboard" />
        <p>{t('app.med.missing')}</p>
        <TextButton onClick={() => onSelect(null)}>{t('app.med.reset')}</TextButton>
      </div>
    )
  }
  return <RecordCard key={data.id} record={data} onDeleted={() => onSelect(null)} onMarker={onMarker} />
}

function RecordRow({ item, selected, onOpen }: { item: RecordListItem; selected: boolean; onOpen: () => void }) {
  const { t, lang } = useT()
  const today = useOwnerTodayIso()
  const about = [t(`enum.record_kind.${item.kind}`), item.specialty, item.clinic].filter(Boolean).join(' · ')
  return (
    <button type="button" className={cx('rec-row', selected && 'sel')} aria-current={selected || undefined} onClick={onOpen}>
      <Icon name={KIND_ICON[item.kind]} />
      <span className="rec-row-b">
        <span className="t">{item.title}</span>
        <span className="m">{about}</span>
        {item.summary && <span className="rec-row-s">{item.summary}</span>}
      </span>
      <span className="rec-row-e">
        <span className="num">{recordDateShort(item.date, today, lang)}</span>
        {item.filesCount > 0 && (
          <span className="rec-row-f" title={t('app.med.pages_n', { n: item.filesCount })}>
            <Icon name="link" />
            {item.filesCount}
          </span>
        )}
      </span>
    </button>
  )
}
