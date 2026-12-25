import type { PlanStep } from './types'

/** How a step's date reads: late, today, tomorrow or a plain date. */
export function stepWhen(step: Pick<PlanStep, 'days_left'>): { key: string; days: number } | null {
  if (step.days_left < 0) return { key: 'app.steps.late', days: -step.days_left }
  if (step.days_left === 0) return { key: 'app.steps.today', days: 0 }
  if (step.days_left === 1) return { key: 'app.steps.tomorrow', days: 0 }
  return null
}

/** The areas a step may belong to. The bot announces glp1, hrt and supplements without words. */
export const STEP_DOMAINS = ['timeline', 'labs', 'glp1', 'hrt', 'supplements', 'skincare', 'workouts', 'weight', 'nutrition'] as const

/** The areas to offer: the switched-on ones, and always the one the step already has. */
export function stepDomains(modules: Record<string, boolean>, current: string): string[] {
  const list = STEP_DOMAINS.filter((d) => {
    if (d === 'timeline' || d === 'labs' || d === 'weight') return true
    return modules[d === 'workouts' ? 'hevy' : d] === true
  }) as string[]
  return list.includes(current) ? list : [...list, current]
}
