import { createFileRoute, redirect } from '@tanstack/react-router'

export const Route = createFileRoute('/recovery/activities')({
  beforeLoad: () => {
    throw redirect({ to: '/workouts', replace: true })
  },
})
