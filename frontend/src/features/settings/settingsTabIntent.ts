/* One-shot intent to open a specific Settings tab when navigating from another screen. */

export type SettingsTabTarget = 'profile' | 'app' | 'conn' | 'notify' | 'data' | 'security'

let pending: SettingsTabTarget | null = null
const listeners = new Set<(tab: SettingsTabTarget) => void>()

export function requestSettingsTab(tab: SettingsTabTarget): void {
  pending = tab
  for (const listener of listeners) listener(tab)
}

export function takeSettingsTabRequest(): SettingsTabTarget | null {
  const value = pending
  pending = null
  return value
}

export function onSettingsTabRequest(listener: (tab: SettingsTabTarget) => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}
