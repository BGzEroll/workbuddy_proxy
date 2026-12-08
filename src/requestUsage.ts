import type { Variant } from './models'

export type RequestEntry = {
  at: number; id: string; model: string; provider: Variant | null; account_id: string | null
  status: number; input_tokens: number | null; output_tokens: number | null
  cached_tokens: number | null; cache_miss_tokens?: number | null; cache_write_tokens?: number | null
  credit?: number | null; first_token_ms: number | null; elapsed_ms: number; error: string | null
}

export function cacheSummary(entries: Pick<RequestEntry, 'cached_tokens' | 'input_tokens'>[]) {
  let reported = 0
  let hits = 0
  let cachedTokens = 0
  let inputTokens = 0
  for (const row of entries) {
    if (row.cached_tokens == null) continue
    reported++
    if (row.cached_tokens > 0) hits++
    if (row.input_tokens == null) continue
    cachedTokens += row.cached_tokens
    inputTokens += row.input_tokens
  }
  return { hits, reported, tokenRate: inputTokens > 0 ? cachedTokens / inputTokens : null }
}
