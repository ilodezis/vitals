import type { TimelineEventItem } from './types'

export type DayEventGroup =
  | {
      kind: 'single'
      key: string
      domain: string
      eventKind: string
      items: [TimelineEventItem]
    }
  | {
      kind: 'cluster'
      key: string
      domain: string
      eventKind: string
      items: TimelineEventItem[]
    }

/** Clusters 2+ events on the same date that share the same domain and kind, preserving order of first appearance. */
export function groupDayEvents(events: readonly TimelineEventItem[]): DayEventGroup[] {
  const buckets = new Map<string, TimelineEventItem[]>()
  const order: string[] = []
  for (const e of events) {
    const dom = e.domain || e.dom
    const bucketKey = `${dom}::${e.kind}`
    let list = buckets.get(bucketKey)
    if (!list) {
      list = []
      buckets.set(bucketKey, list)
      order.push(bucketKey)
    }
    list.push(e)
  }

  return order.map((bucketKey) => {
    const list = buckets.get(bucketKey)!
    const first = list[0]!
    const dom = first.domain || first.dom
    if (list.length === 1) {
      return {
        kind: 'single',
        key: `${first.id ?? first.ref ?? bucketKey}`,
        domain: dom,
        eventKind: first.kind,
        items: [first],
      }
    }
    return {
      kind: 'cluster',
      key: bucketKey,
      domain: dom,
      eventKind: first.kind,
      items: list,
    }
  })
}
