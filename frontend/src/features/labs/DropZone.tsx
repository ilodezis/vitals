import { Icon } from '@/components/icons/Icon'
import { useLayout } from '@/components/shell/layout'
import { useT } from '@/i18n/useT'

/** The place to put a document. Files dropped anywhere on the screen are taken too: this one says so
 *  and opens the picker. */
export function DropZone({ onPick }: { onPick: () => void }) {
  const { t } = useT()
  const { desktop } = useLayout()
  return (
    <button type="button" className="drop" onClick={onPick}>
      <span className="ico">
        <Icon name="upload" />
      </span>
      <span>
        <b>{desktop ? t('app.med.drop_title') : t('app.med.upload')}</b>
        <small>{desktop ? t('app.med.drop_sub') : t('app.med.drop_tap')}</small>
      </span>
    </button>
  )
}
