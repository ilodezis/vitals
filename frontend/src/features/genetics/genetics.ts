import { SCREEN_PATH, type ScreenId } from '@/components/shell/nav'
import type { GeneticVariantItem } from './types'

export interface VariantDomainGroup {
  domain: string
  variants: GeneticVariantItem[]
}

export interface GroupedVariants {
  riskGroups: VariantDomainGroup[]
  otherGroups: VariantDomainGroup[]
  riskCount: number
  otherCount: number
}

const DOMAIN_ORDER: readonly string[] = [
  'supplements',
  'labs',
  'glp1',
  'hrt',
  'weight',
  'workouts',
  'skincare',
  'metabolism',
  'health',
  'system',
  'general',
]

export function isRiskVariant(v: GeneticVariantItem): boolean {
  return v.hasRisk || Boolean(v.marker && v.marker.trim())
}

export function domainKeyOf(v: GeneticVariantItem): string {
  const raw = (v.impactDomain ?? v.dom ?? '').trim().toLowerCase()
  return raw || 'general'
}

export function variantTitle(v: GeneticVariantItem): string {
  const rsid = v.rsid?.trim()
  return rsid ? `${v.gene} ${rsid}` : v.gene
}

/** Editing uses the existing upsert endpoint, which matches rows by rsID. */
export function canEditVariant(v: GeneticVariantItem): boolean {
  return Boolean(v.rsid && v.rsid.trim())
}

export function isNavigableScreen(screen?: string | null): screen is ScreenId {
  return typeof screen === 'string' && Object.prototype.hasOwnProperty.call(SCREEN_PATH, screen)
}

export function matchesDomainTab(v: GeneticVariantItem, tab: string): boolean {
  if (tab === 'all') return true
  const domain = domainKeyOf(v)
  if (tab === 'supplements') return domain === 'supplements'
  if (tab === 'workouts') return domain === 'workouts' || domain === 'weight' || domain === 'glp1'
  if (tab === 'health') return ['system', 'labs', 'hrt', 'skincare', 'metabolism', 'health', 'general'].includes(domain)
  return domain === tab
}

export function matchesGeneticsQuery(v: GeneticVariantItem, rawQuery: string): boolean {
  const q = rawQuery.trim().toLowerCase()
  if (!q) return true
  const haystack: (string | null | undefined)[] = [
    v.gene,
    v.rsid,
    v.genotype,
    v.gt,
    v.marker,
    v.impact,
    v.impactDomain,
    v.dom,
    v.interpretation,
    v.interp,
    v.actionNotes,
    v.action,
  ]
  if (Array.isArray(v.related)) {
    for (const item of v.related) {
      haystack.push(item.label, item.detail)
    }
  }
  return haystack.some((part) => typeof part === 'string' && part.toLowerCase().includes(q))
}

function compareDomains(a: string, b: string): number {
  const ia = DOMAIN_ORDER.indexOf(a)
  const ib = DOMAIN_ORDER.indexOf(b)
  if (ia !== -1 && ib !== -1) return ia - ib
  if (ia !== -1) return -1
  if (ib !== -1) return 1
  return a.localeCompare(b)
}

function compareVariants(a: GeneticVariantItem, b: GeneticVariantItem): number {
  const byGene = a.gene.localeCompare(b.gene)
  if (byGene !== 0) return byGene
  return (a.rsid ?? '').localeCompare(b.rsid ?? '')
}

function groupByDomain(items: readonly GeneticVariantItem[]): VariantDomainGroup[] {
  const buckets = new Map<string, GeneticVariantItem[]>()
  for (const item of items) {
    const key = domainKeyOf(item)
    const list = buckets.get(key)
    if (list) list.push(item)
    else buckets.set(key, [item])
  }
  return Array.from(buckets.entries())
    .sort(([a], [b]) => compareDomains(a, b))
    .map(([domain, variants]) => ({
      domain,
      variants: variants.slice().sort(compareVariants),
    }))
}

export function groupVariants(variants: readonly GeneticVariantItem[]): GroupedVariants {
  const risk: GeneticVariantItem[] = []
  const other: GeneticVariantItem[] = []
  for (const v of variants) {
    if (isRiskVariant(v)) risk.push(v)
    else other.push(v)
  }
  return {
    riskGroups: groupByDomain(risk),
    otherGroups: groupByDomain(other),
    riskCount: risk.length,
    otherCount: other.length,
  }
}

/** Keep selection valid on desktop (defaulting to first risk variant, else first other variant). */
export function pickSelectedVariant(
  grouped: GroupedVariants,
  selectedId: number | null,
  desktop: boolean,
): GeneticVariantItem | null {
  const all = [
    ...grouped.riskGroups.flatMap((g) => g.variants),
    ...grouped.otherGroups.flatMap((g) => g.variants),
  ]
  if (selectedId !== null) {
    const match = all.find((v) => v.id === selectedId)
    if (match) return match
  }
  return desktop ? (all[0] ?? null) : null
}

export function relatedTone(severity: string): 'bad' | 'violet' | 'cool' {
  const s = severity.trim().toLowerCase()
  if (s === 'bad' || s === 'high' || s === 'block' || s === 'critical') return 'bad'
  if (s === 'warn' || s === 'medium' || s === 'warning' || s === 'violet' || s === 'info') return 'violet'
  return 'cool'
}
