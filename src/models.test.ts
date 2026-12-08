import { expect, test } from 'vitest'
import { modelRows, type Account, type Variant } from './models'

function account(id: string, variant: Variant, catalog: Account['maintenance']['catalog'], models: Account['maintenance']['model_tests'], paused = false): Account {
  return {
    id, name: id, variant, paused, email: null, note: null, enterpriseName: null,
    expiresAt: null, refreshExpiresAt: null, refreshedAt: null, needsReloginReason: null,
    maintenance: {
      state: 'ready', active: 0, credit: null, credit_error: null, checkin_error: null,
      checkin_at: null, today_checked_in: null, catalog_error: null, catalog, model_tests: models, last_error: null,
    },
  }
}

test('merges model evidence per region and uses the latest capability information', () => {
  const rows = modelRows([
    account('A', 'cn', { fetched_at: 10, models: [{ id: 'same', context_length: 100 }] }, { same: ['verified', 15] }),
    account('B', 'cn', { fetched_at: 20, models: [{ id: 'same', context_length: 200 }] }, null, true),
    account('C', 'ai', { fetched_at: 30, models: [{ id: 'same' }] }, null),
  ])
  expect(rows).toHaveLength(2)
  expect(rows.find(row => row.variant === 'cn')).toMatchObject({
    id: 'same', context_length: 200, updated: 20,
    sources: [
      { name: 'A', catalog: true, available: true, result: 'verified' },
      { name: 'B', catalog: true, available: false },
    ],
  })
  expect(rows.find(row => row.variant === 'ai')?.sources).toHaveLength(1)
})

test('includes real successful calls without catalog and no denied-only model', () => {
  expect(modelRows([])).toEqual([])
  const rows = modelRows([account('A', 'cn', null, { direct: ['verified', 1], denied: ['denied', 2] })])
  expect(rows.map(row => row.id)).toEqual(['direct'])
  expect(rows[0].sources[0]).toMatchObject({ catalog: false, result: 'verified' })
})

test('shows a listed model with a denied account as unavailable on that account', () => {
  const rows = modelRows([account('A', 'cn', { fetched_at: 1, models: [{ id: 'restricted' }] }, { restricted: ['denied', 2] })])
  expect(rows[0].sources[0]).toMatchObject({ available: false, result: 'denied', catalog: true })
})
