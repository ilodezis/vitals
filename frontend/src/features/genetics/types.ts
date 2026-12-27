export interface GeneticRelatedItem {
  kind: 'supplement' | 'lab' | 'rule'
  label: string
  detail: string
  severity: string
  screen?: string | null
  dateIso?: string | null
}

export interface GeneticVariantItem {
  id: number
  gene: string
  rsid?: string | null
  genotype?: string | null
  gt?: string | null
  marker?: string | null
  impact?: string | null
  impactDomain?: string | null
  dom?: string | null
  interpretation?: string | null
  interp?: string | null
  actionNotes?: string | null
  action?: string | null
  source?: string | null
  hasRisk: boolean
  related?: GeneticRelatedItem[]
}

export interface GeneticsView {
  variants: GeneticVariantItem[]
  count: number
  empty: boolean
}
