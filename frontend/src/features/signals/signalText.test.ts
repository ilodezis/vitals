import { describe, expect, it } from 'vitest'
import { plural } from '@/i18n/translate'
import { resolveSignalUnit, signalTime, signalValue } from './signalText'

describe('signal text', () => {
  it('keeps a whole value whole and a fractional value as written', () => {
    expect(signalValue(3, null, 'ru')).toBe('3')
    expect(signalValue(0.25, null, 'ru')).toBe('0,25')
    expect(signalValue(7.5, 'h', 'en')).toBe('7.5 h')
  })

  it('pluralizes known countable units and leaves unknown units unchanged', () => {
    const dict: Record<string, string> = {
      'app.signal_unit.glasses.one': 'стакан',
      'app.signal_unit.glasses.few': 'стакана',
      'app.signal_unit.glasses.many': 'стаканов',
      'app.signal_unit.shots.one': 'shot',
      'app.signal_unit.shots.few': 'shots',
      'app.signal_unit.shots.many': 'shots',
      'app.signal_unit.serving.one': 'порция',
      'app.signal_unit.serving.few': 'порции',
      'app.signal_unit.serving.many': 'порций',
    }
    const t = (k: string) => dict[k] ?? k
    const ruPlural = (n: number, one: string, few: string, many: string) => plural('ru', n, one, few, many)
    const enPlural = (n: number, one: string, few: string, many: string) => plural('en', n, one, few, many)

    expect(signalValue(1, 'glasses', 'ru', (u, v) => resolveSignalUnit(u, v, t, ruPlural))).toBe('1 стакан')
    expect(signalValue(2, 'glasses', 'ru', (u, v) => resolveSignalUnit(u, v, t, ruPlural))).toBe('2 стакана')
    expect(signalValue(5, 'glasses', 'ru', (u, v) => resolveSignalUnit(u, v, t, ruPlural))).toBe('5 стаканов')
    expect(signalValue(1.5, 'serving', 'ru', (u, v) => resolveSignalUnit(u, v, t, ruPlural))).toBe('1,5 порции')
    expect(signalValue(1, 'shots', 'en', (u, v) => resolveSignalUnit(u, v, t, enPlural))).toBe('1 shot')
    expect(signalValue(3, 'shots', 'en', (u, v) => resolveSignalUnit(u, v, t, enPlural))).toBe('3 shots')
    expect(signalValue(4, 'cups', 'en', (u, v) => resolveSignalUnit(u, v, t, enPlural))).toBe('4 cups')
  })

  it('cuts the seconds off a time of day', () => {
    expect(signalTime('09:00:00')).toBe('09:00')
    expect(signalTime('9:05')).toBe('9:05')
  })
})
