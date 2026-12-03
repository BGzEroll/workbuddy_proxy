export function startStatusPolling<T>(
  load: (signal: AbortSignal) => Promise<T>,
  update: (status: T | undefined) => void,
) {
  let stopped = false
  let timer: ReturnType<typeof setTimeout> | undefined
  let controller: AbortController | undefined
  let current: Promise<void> | undefined
  let queued: Promise<void> | undefined

  function refresh(): Promise<void> {
    clearTimeout(timer)
    if (stopped) return Promise.resolve()
    if (current) {
      queued ??= current.then(() => {
        queued = undefined
        return refresh()
      })
      return queued
    }

    const request = new AbortController()
    controller = request
    current = run(request.signal).finally(() => {
      current = undefined
      controller = undefined
      if (!stopped && !queued && !document.hidden) {
        timer = setTimeout(refresh, 5000)
      }
    })
    return current
  }

  async function run(signal: AbortSignal) {
    let status: T | undefined
    try { status = await load(signal) } catch { /* retry on the next refresh */ }
    // A newer refresh requested during this fetch takes precedence.
    if (!signal.aborted && !queued) update(status)
  }

  function visibilityChanged() {
    if (document.hidden) clearTimeout(timer)
    else void refresh()
  }

  document.addEventListener('visibilitychange', visibilityChanged)
  void refresh()
  return {
    refresh,
    stop() {
      stopped = true
      clearTimeout(timer)
      controller?.abort()
      document.removeEventListener('visibilitychange', visibilityChanged)
    },
  }
}
