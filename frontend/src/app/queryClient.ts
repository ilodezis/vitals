import { QueryClient } from '@tanstack/react-query'
import { CACHE_MAX_AGE_MS } from './persist'

// One client for the app's lifetime: the router's loaders and the screens share
// the same cache, and the device keeps it (see persist.ts).
export const queryClient = new QueryClient({
  // A query outlives its last screen for as long as the device keeps the cache; a shorter
  // gcTime would drop it from memory before it could be written out.
  defaultOptions: {
    queries: {
      gcTime: CACHE_MAX_AGE_MS,
      networkMode: 'offlineFirst',
      retryDelay: 1000,
      retry: (failureCount, error) => {
        if (error instanceof TypeError) return false
        if (error instanceof DOMException && error.name === 'AbortError') return false
        return failureCount < 1
      },
    },
    mutations: {
      networkMode: 'offlineFirst',
    },
  },
})
