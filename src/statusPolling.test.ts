import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { startStatusPolling } from './statusPolling'

const visibility = Object.assign(new EventTarget(), { hidden: false })

beforeEach(() => {
  visibility.hidden = false
  vi.stubGlobal('document', visibility)
  vi.useFakeTimers()
})

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
})

function request() {
  let finish!: (status: string) => void
  const response = new Promise<string>(resolve => { finish = resolve })
  return { response, finish }
}

test('slow polls are serialized and manual refreshes replace a pending snapshot', async () => {
  const first = request()
  const next = request()
  const load = vi.fn().mockReturnValueOnce(first.response).mockReturnValueOnce(next.response)
  const update = vi.fn()
  const poll = startStatusPolling(load, update)
  try {
    expect(load).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(15000)
    expect(load).toHaveBeenCalledTimes(1)
    const refresh = poll.refresh()
    expect(poll.refresh()).toBe(refresh)
    expect(load).toHaveBeenCalledTimes(1)

    first.finish('old')
    await vi.advanceTimersByTimeAsync(0)
    expect(load).toHaveBeenCalledTimes(2)
    expect(update).not.toHaveBeenCalled()
    next.finish('new')
    await refresh
    expect(update.mock.calls).toEqual([['new']])
  } finally {
    poll.stop()
  }
})

test('polling recovers from network failure, pauses when hidden, and aborts on stop', async () => {
  const waiting = request()
  const load = vi.fn()
    .mockRejectedValueOnce(new Error('offline'))
    .mockResolvedValueOnce('online')
    .mockReturnValueOnce(waiting.response)
  const update = vi.fn()
  const poll = startStatusPolling(load, update)
  try {
    await vi.advanceTimersByTimeAsync(0)
    expect(update.mock.calls).toEqual([[undefined]])
    await vi.advanceTimersByTimeAsync(4999)
    expect(load).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(1)
    expect(update.mock.calls).toEqual([[undefined], ['online']])

    visibility.hidden = true
    visibility.dispatchEvent(new Event('visibilitychange'))
    await vi.advanceTimersByTimeAsync(60000)
    expect(load).toHaveBeenCalledTimes(2)

    visibility.hidden = false
    visibility.dispatchEvent(new Event('visibilitychange'))
    expect(load).toHaveBeenCalledTimes(3)
    const signal: AbortSignal = load.mock.calls[2][0]
    poll.stop()
    expect(signal.aborted).toBe(true)
    waiting.finish('unmounted')
    visibility.dispatchEvent(new Event('visibilitychange'))
    await vi.advanceTimersByTimeAsync(10000)
    expect(load).toHaveBeenCalledTimes(3)
    expect(update.mock.calls).toEqual([[undefined], ['online']])
  } finally {
    poll.stop()
  }
})
