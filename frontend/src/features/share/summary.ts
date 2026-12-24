export interface ShareSummaryInput {
  selectedDomains: readonly string[]
  availableDomains: readonly string[]
  period: string
  customStart: string
  customEnd: string
  expiresDays: number
  labsFlaggedOnly: boolean
  domainLabel: (domain: string) => string
}

export interface ShareSummary {
  activeDomains: string[]
  domainNames: string[]
  includeLabsFlaggedNote: boolean
  periodKind: 'all' | 'custom' | 'days'
  periodDays: string
  customStart: string
  customEnd: string
  expiresDays: number
  canSubmit: boolean
}

/** Builds a transparent pre-create summary intersecting chosen sections with enabled modules. */
export function buildShareSummary(input: ShareSummaryInput): ShareSummary {
  const availableSet = new Set(input.availableDomains)
  const activeDomains = input.selectedDomains.filter((d) => availableSet.has(d))
  const domainNames = activeDomains.map(input.domainLabel)
  const periodKind =
    input.period === 'all' ? 'all' : input.period === 'custom' ? 'custom' : 'days'

  return {
    activeDomains,
    domainNames,
    includeLabsFlaggedNote: input.labsFlaggedOnly && activeDomains.includes('labs'),
    periodKind,
    periodDays: input.period,
    customStart: input.customStart,
    customEnd: input.customEnd,
    expiresDays: input.expiresDays,
    canSubmit: activeDomains.length > 0,
  }
}
