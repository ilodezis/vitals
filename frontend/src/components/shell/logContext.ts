import type { LogTab } from '@/components/sheet/logSheetStore'
import type { ScreenId } from './nav'

/** Quick-log tabs available for the currently enabled modules. Weight and body measures remain
 *  available as core tracking forms even when optional modules are turned off. */
export function availableLogTabs(
  enabledModules: Readonly<Record<string, boolean>> = {},
): LogTab[] {
  const tabs: LogTab[] = ['weight']
  if (enabledModules.nutrition === true) tabs.push('meal')
  if (enabledModules.glp1 === true) tabs.push('dose')
  tabs.push('measure')
  return tabs
}

/** Pick the quick-log tab matching the active screen (`stack.top`), falling back to `weight`
 *  when the matching module is disabled or the screen has no dedicated log tab. */
export function logTabFor(screen: ScreenId, available: readonly LogTab[]): LogTab {
  let desired: LogTab = 'weight'
  if (screen === 'nutrition') desired = 'meal'
  else if (screen === 'glp1') desired = 'dose'
  else if (screen === 'measures') desired = 'measure'
  return available.includes(desired) ? desired : 'weight'
}
