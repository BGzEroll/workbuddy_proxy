export type Variant = 'cn' | 'ai'
export const region = { cn: '国内版', ai: '国际版' }

export interface Model {
  id: string
  name?: string | null
  description?: string | null
  context_length?: number | null
  max_output_tokens?: number | null
  tools?: boolean | null
  reasoning?: boolean | null
  multimodal?: boolean | null
}

export interface Account {
  id: string
  name: string
  note: string | null
  email: string | null
  variant: Variant
  enterpriseName: string | null
  paused: boolean
  expiresAt: number | null
  refreshExpiresAt: number | null
  refreshedAt: number | null
  needsReloginReason: string | null
  maintenance: {
    state: 'ready' | 'needs_login' | 'refreshing'
    active: number
    credit: { ok: boolean; updatedAt: number; totalRemaining?: number; totalCapacity?: number; soonestExpireAt?: number } | null
    credit_error: [number, string] | null
    checkin_error: [number, string] | null
    checkin_at: number | null
    today_checked_in: boolean | null
    catalog_error: [number, string] | null
    catalog: { fetched_at: number; models: Model[] } | null
    model_tests: Record<string, [string, number]> | null
    last_error: string | null
  }
}

export interface ModelRow extends Model {
  variant: Variant
  sources: { name: string; catalog: boolean; available: boolean; result?: string }[]
  updated?: number
}

export function modelRows(accounts: Account[]): ModelRow[] {
  const rows = new Map<string, ModelRow>()
  for (const account of accounts) {
    const { catalog, model_tests, state } = account.maintenance
    const catalogModels = new Map(catalog?.models.map(model => [model.id, model]))
    const verified = Object.keys(model_tests ?? {}).filter(id => model_tests?.[id][0] === 'verified')
    for (const id of new Set([...catalogModels.keys(), ...verified])) {
      const model = catalogModels.get(id)
      const key = `${account.variant}/${id}`
      const row = rows.get(key) ?? { id, variant: account.variant, sources: [] }
      const updated = model && catalog ? catalog.fetched_at : undefined
      if (updated && (!row.updated || updated >= row.updated)) {
        Object.assign(row, model, { updated })
      }
      row.sources.push({
        name: account.note || account.name,
        catalog: Boolean(model),
        available: !account.paused && state !== 'needs_login' && model_tests?.[id]?.[0] !== 'denied',
        result: model_tests?.[id]?.[0],
      })
      rows.set(key, row)
    }
  }
  return [...rows.values()].sort((a, b) => a.id.localeCompare(b.id) || a.variant.localeCompare(b.variant))
}
