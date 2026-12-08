import { expect, test } from 'vitest'
import { cacheSummary } from './requestUsage'

test('weights hit tokens by reported input and keeps missing usage distinct from zero', () => {
  expect(cacheSummary([
    { cached_tokens: 0, input_tokens: 100 },
    { cached_tokens: 80, input_tokens: 900 },
    { cached_tokens: null, input_tokens: 1000 },
    { cached_tokens: 1, input_tokens: null },
  ])).toEqual({ hits: 2, reported: 3, tokenRate: 0.08 })
  expect(cacheSummary([]).tokenRate).toBeNull()
})
