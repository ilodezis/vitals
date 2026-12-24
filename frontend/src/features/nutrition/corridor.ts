export type CorridorZone = 'empty' | 'below' | 'inside' | 'above'

/** Classifies daily calorie intake relative to `[min, max]` including equal bounds. */
export function classifyCorridor(calories: number, min: number, max: number): CorridorZone {
  if (calories <= 0) return 'empty'
  const lo = Math.min(min, max)
  const hi = Math.max(min, max)
  if (calories < lo) return 'below'
  if (calories > hi) return 'above'
  return 'inside'
}

/** SVG vertical coordinates for the target corridor band and its upper/lower boundary lines. */
export function corridorGeometry(
  min: number,
  max: number,
  maxDayCal: number,
  chartHeight: number,
): { yTop: number; yBottom: number; height: number } {
  const safeMax = Math.max(maxDayCal, 1)
  const lo = Math.min(min, max)
  const hi = Math.max(min, max)
  const clamp = (y: number) => Math.min(chartHeight, Math.max(0, y))
  const yTop = clamp(chartHeight - (hi / safeMax) * chartHeight)
  const yBottom = clamp(chartHeight - (lo / safeMax) * chartHeight)
  return {
    yTop,
    yBottom,
    height: Math.max(2, yBottom - yTop),
  }
}
