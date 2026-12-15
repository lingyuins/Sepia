import { useEffect, useRef, useState } from 'react'
import { api } from './api'

export function useLiveRead<Value>(url: string | null, revision: unknown, delay = 0) {
  const [result, setResult] = useState<{ url: string; data?: Value; failed: boolean }>()
  const [loading, setLoading] = useState(false)
  const schedule = useRef<() => void>(() => {})

  useEffect(() => {
    if (!url) return
    const controller = new AbortController()
    const { signal } = controller
    let running = false
    let pending = false
    const read = async () => {
      if (running) {
        pending = true
        return
      }
      running = true
      setLoading(true)
      do {
        pending = false
        try {
          const data = await api<Value>(url, { signal })
          if (!signal.aborted) setResult({ url, data, failed: false })
        } catch {
          if (!signal.aborted) setResult((last) => ({ url, data: last?.url === url ? last.data : undefined, failed: true }))
        }
      } while (pending && !signal.aborted)
      running = false
      if (!signal.aborted) setLoading(false)
    }
    setLoading(true)
    schedule.current = () => {}
    const timer = window.setTimeout(() => {
      schedule.current = read
      void read()
    }, delay)
    return () => {
      window.clearTimeout(timer)
      controller.abort()
      schedule.current = () => {}
    }
  }, [url, delay])

  useEffect(() => { schedule.current() }, [revision])
  return {
    data: result?.url === url ? result.data : undefined,
    failed: result?.url === url && result.failed,
    loading: !!url && (loading || result?.url !== url),
  }
}
