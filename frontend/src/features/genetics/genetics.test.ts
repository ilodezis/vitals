import { describe, expect, it } from 'vitest'
import {
  canEditVariant,
  domainKeyOf,
  groupVariants,
  isNavigableScreen,
  isRiskVariant,
  matchesDomainTab,
  matchesGeneticsQuery,
  pickSelectedVariant,
  relatedTone,
  variantTitle,
} from './genetics'
import type { GeneticVariantItem } from './types'

const sample = (overrides: Partial<GeneticVariantItem> & Pick<GeneticVariantItem, 'id' | 'gene'>): GeneticVariantItem => ({
  rsid: null,
  genotype: null,
  marker: null,
  impact: null,
  impactDomain: 'health',
  interpretation: null,
  actionNotes: null,
  source: 'manual',
  hasRisk: false,
  related: [],
  ...overrides,
})

describe('genetics helpers', () => {
  it('separates risk markers from non-risk variants and groups by domain order', () => {
    const variants: GeneticVariantItem[] = [
      sample({ id: 1, gene: 'G_C', impactDomain: 'workouts', hasRisk: false }),
      sample({ id: 2, gene: 'G_B', impactDomain: 'labs', marker: 'demo_marker', hasRisk: false }),
      sample({ id: 3, gene: 'G_A', impactDomain: 'supplements', hasRisk: true }),
      sample({ id: 4, gene: 'G_D', impactDomain: 'custom_area', hasRisk: false }),
      sample({ id: 5, gene: 'G_E', impactDomain: 'workouts', hasRisk: false }),
    ]

    const grouped = groupVariants(variants)

    expect(grouped.riskCount).toBe(2)
    expect(grouped.otherCount).toBe(3)
    expect(grouped.riskGroups.map((g) => g.domain)).toEqual(['supplements', 'labs'])
    expect(grouped.otherGroups.map((g) => g.domain)).toEqual(['workouts', 'custom_area'])
    expect(grouped.otherGroups[0]?.variants.map((v) => v.gene)).toEqual(['G_C', 'G_E'])
  })

  it('matches search queries across gene, rsID, notes, and related entries', () => {
    const v = sample({
      id: 10,
      gene: 'DEMO1',
      rsid: 'rs1000001',
      genotype: 'A/G',
      impact: 'Sample metabolic note',
      interpretation: 'Extended synthetic text',
      actionNotes: 'Review synthetic marker annually',
      related: [
        { kind: 'supplement', label: 'Synthetic Zinc', detail: 'Active daily', severity: 'warn', screen: 'supplements' },
      ],
    })

    expect(matchesGeneticsQuery(v, '')).toBe(true)
    expect(matchesGeneticsQuery(v, 'demo1')).toBe(true)
    expect(matchesGeneticsQuery(v, 'RS1000001')).toBe(true)
    expect(matchesGeneticsQuery(v, 'annually')).toBe(true)
    expect(matchesGeneticsQuery(v, 'synthetic zinc')).toBe(true)
    expect(matchesGeneticsQuery(v, 'nonexistent')).toBe(false)
  })

  it('filters by domain tab consistently', () => {
    expect(matchesDomainTab(sample({ id: 1, gene: 'A', impactDomain: 'supplements' }), 'supplements')).toBe(true)
    expect(matchesDomainTab(sample({ id: 2, gene: 'B', impactDomain: 'glp1' }), 'workouts')).toBe(true)
    expect(matchesDomainTab(sample({ id: 3, gene: 'C', impactDomain: 'labs' }), 'health')).toBe(true)
    expect(matchesDomainTab(sample({ id: 4, gene: 'D', impactDomain: 'labs' }), 'supplements')).toBe(false)
    expect(matchesDomainTab(sample({ id: 5, gene: 'E', impactDomain: null }), 'all')).toBe(true)
  })

  it('resolves selection on desktop vs mobile', () => {
    const grouped = groupVariants([
      sample({ id: 1, gene: 'RISK1', impactDomain: 'labs', hasRisk: true }),
      sample({ id: 2, gene: 'INFO1', impactDomain: 'workouts', hasRisk: false }),
    ])

    expect(pickSelectedVariant(grouped, null, true)?.id).toBe(1)
    expect(pickSelectedVariant(grouped, 2, true)?.id).toBe(2)
    expect(pickSelectedVariant(grouped, 999, true)?.id).toBe(1)
    expect(pickSelectedVariant(grouped, null, false)).toBeNull()
    expect(pickSelectedVariant(grouped, 2, false)?.id).toBe(2)
  })

  it('checks risk, editability, screen validity, title, domain fallback, and tones', () => {
    const withRsid = sample({ id: 1, gene: 'SYNTH', rsid: 'rs2000002', marker: 'flag_x' })
    const withoutRsid = sample({ id: 2, gene: 'MANUAL', impactDomain: '   ' })

    expect(isRiskVariant(withRsid)).toBe(true)
    expect(isRiskVariant(withoutRsid)).toBe(false)
    expect(canEditVariant(withRsid)).toBe(true)
    expect(canEditVariant(withoutRsid)).toBe(false)
    expect(variantTitle(withRsid)).toBe('SYNTH rs2000002')
    expect(variantTitle(withoutRsid)).toBe('MANUAL')
    expect(domainKeyOf(withoutRsid)).toBe('general')
    expect(isNavigableScreen('supplements')).toBe(true)
    expect(isNavigableScreen('unknown_screen')).toBe(false)
    expect(isNavigableScreen(null)).toBe(false)
    expect(relatedTone('high')).toBe('bad')
    expect(relatedTone('warn')).toBe('violet')
    expect(relatedTone('info')).toBe('violet')
    expect(relatedTone('other')).toBe('cool')
  })
})
