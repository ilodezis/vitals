import { describe, expect, it } from 'vitest'
import en from '@/i18n/en.json'
import ru from '@/i18n/ru.json'
import interactionsSrc from '@/features/interactions/InteractionsScreen.tsx?raw'
import skincareSrc from '@/features/skincare/SkincareScreen.tsx?raw'
import supplementsSrc from './SupplementsScreen.tsx?raw'

describe('supplements, skincare, signals, and interactions polish (Block 11.4)', () => {
  it('separates row edit click target from ActionMenu and archives without calling DELETE', () => {
    expect(supplementsSrc).toContain('className="supp-main"')
    expect(supplementsSrc).toContain('ActionMenu stopPropagation')
    expect(supplementsSrc).toMatch(/toggleConflict[\s\S]*\/toggle[\s\S]*handleToggle/)
  })

  it('explains absent weekly adherence on SkincareScreen', () => {
    expect(skincareSrc).toContain('app.skincare.adherence_empty')
  })

  it('renames Signal summary labels to Topics and Unrecognized', () => {
    expect(en['app.signals.keys']).toBe('Topics')
    expect(en['app.signals.misparses']).toBe('Unrecognized')
    expect(ru['app.signals.keys']).toBe('Темы')
    expect(ru['app.signals.misparses']).toBe('Не распознано')
  })

  it('keeps zero firing interactions as a single concise line before the rule catalog', () => {
    expect(interactionsSrc).toContain('interactions-calm')
  })
})
