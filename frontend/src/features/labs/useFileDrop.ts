import { useEffect, useEffectEvent, useState } from 'react'

const carriesFiles = (e: DragEvent): boolean => e.dataTransfer !== null && Array.from(e.dataTransfer.types).includes('Files')

/** Files dropped anywhere on the window or pasted from the clipboard. Returns whether files are being
 *  held over the window right now. Off while the screen is not the one on show. */
export function useFileDrop(active: boolean, onFiles: (files: File[]) => void): boolean {
  const [over, setOver] = useState(false)
  const take = useEffectEvent(onFiles)

  useEffect(() => {
    if (!active) return
    const onDragOver = (e: DragEvent) => {
      if (!carriesFiles(e)) return
      // Without this the browser opens the file in place of the app.
      e.preventDefault()
      setOver(true)
    }
    const onDragLeave = (e: DragEvent) => {
      if (e.relatedTarget === null) setOver(false)
    }
    const onDrop = (e: DragEvent) => {
      if (!carriesFiles(e)) return
      e.preventDefault()
      setOver(false)
      const files = Array.from(e.dataTransfer?.files ?? [])
      if (files.length > 0) take(files)
    }
    const onPaste = (e: ClipboardEvent) => {
      const data = e.clipboardData
      // A table copied from a spreadsheet carries a picture of itself: pasted into a field it is text.
      if (data === null || data.files.length === 0 || data.types.includes('text/plain')) return
      e.preventDefault()
      take(Array.from(data.files))
    }
    window.addEventListener('dragover', onDragOver)
    window.addEventListener('dragleave', onDragLeave)
    window.addEventListener('drop', onDrop)
    window.addEventListener('paste', onPaste)
    return () => {
      setOver(false)
      window.removeEventListener('dragover', onDragOver)
      window.removeEventListener('dragleave', onDragLeave)
      window.removeEventListener('drop', onDrop)
      window.removeEventListener('paste', onPaste)
    }
  }, [active])

  return over
}
