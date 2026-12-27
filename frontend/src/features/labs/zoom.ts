/** The stops of the page viewer: 1 is the whole page in view. */
const ZOOMS = [1, 1.5, 2, 3, 4]

export const ZOOM_MIN = 1
export const ZOOM_MAX = 4

/** The next stop up or down, held at the ends. */
export function stepZoom(zoom: number, direction: 1 | -1): number {
  const at = ZOOMS.indexOf(zoom)
  return ZOOMS[Math.min(ZOOMS.length - 1, Math.max(0, at + direction))] ?? ZOOM_MIN
}
