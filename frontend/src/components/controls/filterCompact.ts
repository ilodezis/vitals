/** Keeps the most common filters pinned while surfacing any active overflow pick. */
export function compactFilterOptions(
  options: readonly string[],
  selected: string,
  maxPinned = 5,
): { pinned: string[]; overflow: string[] } {
  if (options.length === 0) return { pinned: [], overflow: [] }
  if (options.length <= maxPinned) return { pinned: [...options], overflow: [] }

  const pinned = options.slice(0, maxPinned)
  if (selected !== 'all' && options.includes(selected) && !pinned.includes(selected) && pinned.length > 0) {
    pinned[pinned.length - 1] = selected
  }
  const overflow = options.filter((o) => !pinned.includes(o))
  return { pinned, overflow }
}
