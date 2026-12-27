import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import appCss from '@/styles/app.css?raw'
import { Switch } from './Switch'

describe('Switch', () => {
  it('renders an accessible switch with aria-checked, track, and thumb', () => {
    const off = renderToStaticMarkup(<Switch checked={false} onChange={() => {}}>Alerts</Switch>)
    expect(off).toContain('role="switch"')
    expect(off).toContain('aria-checked="false"')
    expect(off).toContain('switch-track')
    expect(off).toContain('switch-thumb')

    const on = renderToStaticMarkup(<Switch checked onChange={() => {}}>Alerts</Switch>)
    expect(on).toContain('aria-checked="true"')
    expect(on).toContain('class="switch on"')
  })

  it('retires legacy .tgl CSS and enforces 44px touch target on .switch', () => {
    expect(appCss).not.toMatch(/^\.tgl\b/m)
    expect(appCss).toMatch(/\.switch\s*\{[^}]*min-height:\s*44px/)
    expect(appCss).toMatch(/\.switch:focus-visible/)
  })
})
