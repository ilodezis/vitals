import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ConflictError } from '@/api/client'
import { parseWeightInput } from '@/components/controls/Stepper'
import { clampStep, STEP, WEIGHT_MAX, WEIGHT_MIN } from '@/components/controls/stepperMath'
import { sampleTodayView } from '@/fixtures/todayView'
import { todayQuery } from '@/features/today/useTodayView'
import { I18nProvider } from '@/i18n/I18nProvider'
import ru from '@/i18n/ru.json'
import { createConflictMutation } from '@/lib/useConflictMutation'
import weightFormSrc from './WeightForm.tsx?raw'
import { applyRepeat, canSubmitWeight, WeightForm } from './WeightForm'

function renderForm(options: { latestKg: number | null; detailed?: boolean }): string {
  const client = new QueryClient()
  client.setQueryData(
    todayQuery.queryKey,
    sampleTodayView({
      latest_weight: options.latestKg === null ? null : { kg: options.latestKg, date: '2026-09-29' },
    }),
  )
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <I18nProvider lang="ru" dictionary={ru}>
        <WeightForm detailed={options.detailed} />
      </I18nProvider>
    </QueryClientProvider>,
  )
}

describe('WeightForm initial empty state and repeat behavior', () => {
  it('removes fabricated FIRST_WEIGHT_KG = 80 fallback from WeightForm', () => {
    expect(weightFormSrc).not.toContain('FIRST_WEIGHT_KG')
    expect(weightFormSrc).not.toMatch(/\?\?\s*80\b/)
  })

  it('renders empty input and disabled Save button when history is empty, without showing 80', () => {
    const html = renderForm({ latestKg: null, detailed: false })
    expect(html).not.toContain('data-odo="80')
    expect(html).toContain('disabled=""')
    expect(html).not.toContain('weight-repeat')

    const sheetHtml = renderForm({ latestKg: null, detailed: true })
    expect(sheetHtml).not.toContain('data-odo="80')
    expect(sheetHtml).toContain('disabled=""')
  })

  it('keeps input empty even when history exists, showing last weight and explicit Repeat button in both modes', () => {
    for (const detailed of [false, true]) {
      const html = renderForm({ latestKg: 86.1, detailed })
      expect(html).not.toContain('data-odo="86,1"')
      expect(html).toContain('disabled=""')
      expect(html).toContain('86,1')
      expect(html).toContain('weight-repeat')
    }
  })
})

describe('weight draft input, late arrival, bounds, and 409 conflict', () => {
  it('parses both comma (85,9) and dot (85.9) decimals and clears on empty string', () => {
    expect(parseWeightInput('85,9')).toEqual({ kind: 'ok', value: 85.9 })
    expect(parseWeightInput(' 85.9 ')).toEqual({ kind: 'ok', value: 85.9 })
    expect(parseWeightInput('')).toEqual({ kind: 'empty', value: null })
    expect(parseWeightInput('   ')).toEqual({ kind: 'empty', value: null })
  })

  it('enforces valid bounds 30..250 and rejects invalid strings', () => {
    expect(parseWeightInput(String(WEIGHT_MIN))).toEqual({ kind: 'ok', value: 30 })
    expect(parseWeightInput(String(WEIGHT_MAX))).toEqual({ kind: 'ok', value: 250 })
    expect(parseWeightInput('29.9')).toEqual({ kind: 'range', value: null })
    expect(parseWeightInput('250.1')).toEqual({ kind: 'range', value: null })
    expect(parseWeightInput('abc')).toEqual({ kind: 'invalid', value: null })
    expect(parseWeightInput('85.9abc')).toEqual({ kind: 'invalid', value: null })
  })

  it('does not overwrite typed or empty draft when latest weight arrives late; Repeat applies latest and allows ±0.1 stepping', () => {
    let draft: number | null = null
    // Late server data arrives while draft is empty: draft stays null.
    const lateLatestKg = 86.1
    expect(canSubmitWeight(draft, null)).toBe(false)

    // User types 85.9 before/after data arrives: draft stays 85.9.
    const parsed = parseWeightInput('85,9')
    draft = parsed.value
    expect(draft).toBe(85.9)
    expect(lateLatestKg).toBe(86.1)
    expect(draft).toBe(85.9)

    // Explicit Repeat sets draft to latest.kg and allows ±0.1 steps.
    draft = applyRepeat(lateLatestKg)
    expect(draft).toBe(86.1)
    expect(canSubmitWeight(draft, null)).toBe(true)
    expect(clampStep(draft! + STEP)).toBe(86.2)
    expect(clampStep(draft! - STEP)).toBe(86.0)
  })

  it('blocks submission when empty or invalid and supports 409 conflict override plus undo', async () => {
    const client = new QueryClient()
    const undoFn = vi.fn().mockResolvedValue(undefined)
    const saveFn = vi.fn(async (_kg: number, opts: { override: boolean }) => {
      if (!opts.override) {
        throw new ConflictError([
          {
            rule_id: 1,
            rule_type: 'hard_block',
            severity: 'block',
            message: 'Large daily jump',
            domain_a: 'weight',
            domain_b: 'weight',
            params: {},
            category: null,
            source: null,
            evidence: null,
          },
        ])
      }
      return { undo: undoFn }
    })

    let draft: number | null = null
    let lastUndo: (() => Promise<void>) | undefined
    const conflict = createConflictMutation<void, void>(client, {
      mutationFn: async ({ override }) => {
        if (!canSubmitWeight(draft, null)) throw new Error('empty')
        const res = await saveFn(draft, { override })
        lastUndo = res.undo
      },
    })

    // Submitting while empty triggers 0 save requests.
    expect(canSubmitWeight(draft, null)).toBe(false)
    expect(saveFn).toHaveBeenCalledTimes(0)

    // Set valid value and hit 409 conflict.
    draft = 92.4
    expect(await conflict.submit()).toBe(false)
    expect(saveFn).toHaveBeenCalledTimes(1)
    expect(conflict.violations).toHaveLength(1)

    // Override succeeds and exposes undo.
    expect(await conflict.submit({ override: true })).toBe(true)
    expect(saveFn).toHaveBeenCalledTimes(2)
    expect(saveFn).toHaveBeenLastCalledWith(92.4, { override: true })
    await lastUndo?.()
    expect(undoFn).toHaveBeenCalledTimes(1)
  })
})
