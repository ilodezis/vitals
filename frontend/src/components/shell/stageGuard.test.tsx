import type { ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const route = vi.hoisted(() => ({
  pathname: '/genetics',
  modules: {} as Record<string, boolean>,
  navigated: [] as unknown[],
}))

vi.mock('@tanstack/react-router', () => ({
  useRouter: () => ({
    state: { location: { pathname: route.pathname } },
    navigate: (opts: unknown) => {
      route.navigated.push(opts)
      return Promise.resolve()
    },
    history: { back: vi.fn() },
  }),
  useRouterState: ({ select }: { select: (state: { location: { pathname: string } }) => unknown }) =>
    select({ location: { pathname: route.pathname } }),
}))

vi.mock('@/app/session', () => ({
  useSession: () => ({ enabled_modules: route.modules }),
}))

vi.mock('@/lib/motion', () => ({
  animate: vi.fn(),
  prefersReducedMotion: () => true,
  settle: vi.fn(),
}))

vi.mock('./layout', () => ({
  useLayout: () => ({ desktop: false }),
}))

vi.mock('./screens', () => ({
  screenComponent: (id: string) => () => <div data-screen-body={id}>{id}</div>,
}))

vi.mock('./ScreenBoundary', () => ({
  ScreenBoundary: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

vi.mock('./ScreenFrame', () => ({
  ScreenFrame: ({ id, children }: { id: string; children: ReactNode }) => (
    <section data-screen={id}>{children}</section>
  ),
  ScreenProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

const { Stage } = await import('./Stage')

function renderStage(): string {
  return renderToStaticMarkup(<Stage onStack={() => {}} />)
}

describe('Stage disabled-module guard', () => {
  beforeEach(() => {
    route.pathname = '/genetics'
    route.modules = {}
    route.navigated = []
  })

  it('mounts Today instead of a disabled module screen', () => {
    route.pathname = '/genetics'
    route.modules = { genetics: false }
    const html = renderStage()
    expect(html).toContain('data-screen="today"')
    expect(html).toContain('data-screen-body="today"')
    expect(html).not.toContain('data-screen="genetics"')
  })

  it('mounts the module screen when the module is enabled', () => {
    route.pathname = '/genetics'
    route.modules = { genetics: true }
    const html = renderStage()
    expect(html).toContain('data-screen="genetics"')
    expect(html).toContain('data-screen-body="genetics"')
    expect(html).not.toContain('data-screen="today"')
  })

  it('falls back to Today for a nested route of a disabled module', () => {
    route.pathname = '/recovery/sleep/2026-09-28'
    route.modules = { garmin: false }
    const html = renderStage()
    expect(html).toContain('data-screen="today"')
    expect(html).not.toContain('data-screen="sleep"')
  })

  it('keeps core screens available with an empty module map', () => {
    route.pathname = '/settings'
    route.modules = {}
    const html = renderStage()
    expect(html).toContain('data-screen="settings"')
    expect(html).toContain('data-screen-body="settings"')
  })
})
