import { Badge, TextButton } from '@/components/controls/Marks'
import { Switch } from '@/components/controls/Switch'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { cx } from '@/lib/cx'
import { emptyRow, rowProblem, rowStatus, type MarkerRow } from './review'

/** The markers a document was read into, each a row that is typed over in place. The verdict and the
 *  catalog badge follow the typing. */
export function MarkerRows({
  rows,
  onChange,
  catalog,
  showProblems,
}: {
  rows: readonly MarkerRow[]
  onChange: (rows: MarkerRow[]) => void
  /** Names of the catalog's markers, lower case. */
  catalog: ReadonlySet<string>
  showProblems: boolean
}) {
  const { t } = useT()
  const patch = (key: number, change: Partial<MarkerRow>) => onChange(rows.map((r) => (r.key === key ? { ...r, ...change } : r)))

  return (
    <div className="lrows">
      {rows.length === 0 && <p className="sub">{t('app.med.rows_empty')}</p>}
      {rows.map((row) => {
        const status = rowStatus(row)
        const problem = showProblems ? rowProblem(row) : null
        const known = row.matchedCatalog || catalog.has(row.marker.trim().toLowerCase())
        const field = (key: 'value' | 'unit' | 'refLow' | 'refHigh', label: string, bad: boolean) => (
          <label className={`field lrow-${key}`}>
            <span className="flabel">{label}</span>
            <input
              className="input"
              inputMode={key === 'unit' ? undefined : 'decimal'}
              value={row[key]}
              aria-invalid={bad || undefined}
              onChange={(e) => patch(row.key, { [key]: e.target.value })}
            />
          </label>
        )
        // Already saved: one quiet line, until it is asked for again.
        if (row.duplicate && !row.include) {
          return (
            <div key={row.key} className="lrow-saved">
              <span>
                {row.marker} <b className="num">{row.value}</b> {row.unit}
              </span>
              <Switch checked={false} onChange={() => patch(row.key, { include: true })}>
                {t('app.med.row_dup')}
              </Switch>
            </div>
          )
        }
        return (
          <div key={row.key} className="lrow" role="group" aria-label={row.marker || t('app.med.row_name')}>
            <label className="field lrow-name">
              <span className="flabel">{t('app.med.row_name')}</span>
              <input
                className="input"
                list="med-markers"
                value={row.marker}
                aria-invalid={problem === 'marker' || undefined}
                onChange={(e) => patch(row.key, { marker: e.target.value, matchedCatalog: false })}
              />
            </label>
            {field('value', t('app.med.row_value'), problem === 'value')}
            {field('unit', t('app.med.row_unit'), false)}
            {field('refLow', t('app.med.row_low'), problem === 'range')}
            {field('refHigh', t('app.med.row_high'), problem === 'range')}
            <button
              type="button"
              className="ibtn lrow-x"
              aria-label={t('app.med.row_remove', { name: row.marker || t('app.med.row_name') })}
              title={t('app.med.row_remove', { name: row.marker || t('app.med.row_name') })}
              onClick={() => onChange(rows.filter((r) => r.key !== row.key))}
            >
              <Icon name="x" />
            </button>
            <div className="lrow-meta">
              <span className={cx('lrow-st', (status === 'low' || status === 'high') && 'bad')}>
                {status === 'none' ? t('app.med.row_no_range') : t(`app.labs.status.${status}`)}
              </span>
              {row.marker.trim() !== '' && <Badge tone={known ? 'good' : 'cool'}>{known ? t('app.med.row_known') : t('app.med.row_new')}</Badge>}
            </div>
            {row.duplicate && (
              <Switch className="lrow-dup" checked onChange={() => patch(row.key, { include: false })}>
                {t('app.med.row_dup')}
              </Switch>
            )}
          </div>
        )
      })}
      <TextButton icon="plus" className="lrows-add" onClick={() => onChange([...rows, emptyRow()])}>
        {t('app.med.row_add')}
      </TextButton>
    </div>
  )
}
