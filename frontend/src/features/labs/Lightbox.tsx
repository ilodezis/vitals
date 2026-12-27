import { useState } from 'react'
import { OverlayDialog } from '@/components/controls/OverlayDialog'
import { Icon } from '@/components/icons/Icon'
import { useT } from '@/i18n/useT'
import { PageViewer } from './PageViewer'

export interface ScanPage {
  src: string
  /** The file the page belongs to. */
  downloadUrl: string
  name: string | null
}

/** The scans over the whole window, opened on the page that was tapped. */
export function Lightbox({ pages, start, onClose }: { pages: readonly ScanPage[]; start: number; onClose: () => void }) {
  const { t } = useT()
  const [page, setPage] = useState(start)
  const current = pages[page]
  return (
    <OverlayDialog label={t('app.med.scans')} onClose={onClose} className="lightbox">
      <PageViewer
        pages={pages.map((p) => p.src)}
        page={page}
        onPage={setPage}
        actions={
          <>
            {current !== undefined && (
              <a className="ibtn" href={current.downloadUrl} download={current.name ?? ''} aria-label={t('app.med.download')} title={t('app.med.download')}>
                <Icon name="download" />
              </a>
            )}
            <button type="button" className="ibtn" aria-label={t('app.close')} title={t('app.close')} onClick={onClose}>
              <Icon name="x" />
            </button>
          </>
        }
      />
    </OverlayDialog>
  )
}
