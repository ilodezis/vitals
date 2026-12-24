import { createFileRoute, redirect } from '@tanstack/react-router'
import { sessionQuery } from '@/app/session'
import { openScreen } from '@/components/shell/screens'
import { hrtQuery } from '@/features/hrt/useHrtView'

// The screen itself is drawn by the stage; the route holds the address and has its code and its data
// ready before the navigation commits, so the motion never starts on an empty screen.
export const Route = createFileRoute('/hrt')({
  loader: async ({ context }) => {
    const session = await context.queryClient.ensureQueryData(sessionQuery)
    // The optional HRT module is off by default; a pasted /hrt link lands on Today like the
    // server-side screen gate instead of drawing the generic "check connection" error boundary.
    if (session.enabled_modules.hrt !== true) {
      throw redirect({ to: '/today', replace: true })
    }
    await openScreen('hrt', context.queryClient.ensureQueryData(hrtQuery))
  },
})
