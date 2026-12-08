import { useEffect, useRef, useState } from 'react'
import { modelRows, region, type Account, type Variant } from '../models'
import { cacheSummary, type RequestEntry } from '../requestUsage'
import { startStatusPolling } from '../statusPolling'

type Page = 'api' | 'accounts' | 'logs'
type Status = {
  uptime_seconds: number; api_key: string; accounts: Account[]; available_accounts: number
  active_requests: number; recent?: RequestEntry[]
}
type Login = { loginId: string; verificationUri: string }
type Receipt = { ts: number; accountId: string; email: string; result: string; error?: string }

const tabs: Record<Page, string> = { api: 'API 接入', accounts: '账号管理', logs: '请求日志' }
const date = (value?: number | null) => value ? new Date(value).toLocaleString('zh-CN', { timeZone: 'Asia/Shanghai' }) : '—'
const number = (value?: number | null) => value == null ? '—' : value.toLocaleString('zh-CN')

async function api<T>(path: string, data?: unknown, signal?: AbortSignal): Promise<T> {
  const response = await fetch(path, data === undefined ? { signal, cache: 'no-store' } : {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(data),
  })
  if (!response.ok) {
    const body = await response.json().catch(() => null)
    throw new Error(body?.error?.message ?? body?.error ?? `请求失败（HTTP ${response.status}）`)
  }
  if (response.status === 204) return undefined as T
  return response.json()
}

function Copy({ value, label = '复制' }: { value: string; label?: string }) {
  const [message, setMessage] = useState('')
  useEffect(() => {
    if (!message) return
    const timer = window.setTimeout(() => setMessage(''), 1800)
    return () => window.clearTimeout(timer)
  }, [message])
  async function copy() {
    try {
      if (navigator.clipboard) {
        await navigator.clipboard.writeText(value)
      } else {
        // HTTP on a LAN is not a secure context for the Clipboard API.
        const field = document.createElement('textarea')
        field.value = value
        field.style.position = 'fixed'
        field.style.opacity = '0'
        document.body.append(field)
        field.select()
        try {
          if (!document.execCommand('copy')) throw new Error('复制失败')
        } finally {
          field.remove()
        }
      }
      setMessage('已复制')
    } catch {
      setMessage('请手动复制')
    }
  }
  return <button className="quiet small" onClick={() => void copy()}>{message || label}</button>
}

function Models({ accounts }: { accounts: Account[] }) {
  const [query, setQuery] = useState('')
  const rows = modelRows(accounts)
  const needle = query.trim().toLowerCase()
  const visible = rows.filter(row => `${row.id} ${row.name ?? ''}`.toLowerCase().includes(needle))
  return <section className="panel">
    <div className="section-heading"><h2>模型列表 <small>{rows.length}</small></h2>
      <input aria-label="搜索模型" placeholder="搜索模型" value={query} onChange={event => setQuery(event.target.value)} />
    </div>
    <div className="table-scroll"><table>
      <thead><tr><th>模型</th><th>来源与验证</th><th>能力</th><th>上下文 / 输出</th><th>目录更新</th></tr></thead>
      <tbody>
        {visible.map(row => <tr key={`${row.variant}/${row.id}`}>
          <td><div className="model-id"><code>{row.id}</code><Copy value={row.id} label="复制 ID" /></div>
            <span className="secondary" title={row.description ?? undefined}>{[row.name, region[row.variant]].filter(Boolean).join(' · ')}</span>
          </td>
          <td>{row.sources.map((source, index) => <div className="source" key={index}>
            {source.name} <span className="secondary">{source.result === 'verified' ? '已验证' : source.result === 'denied' ? '上游拒绝' : '目录候选'}{source.catalog && source.result === 'verified' ? ' · 上游目录' : ''}{source.available ? '' : ' · 当前不可用'}</span>
          </div>)}</td>
          <td>{[row.tools && '工具', row.reasoning && '推理', row.multimodal && '图像'].filter(Boolean).join(' · ') || '—'}</td>
          <td className="numeric">{number(row.context_length)} / {number(row.max_output_tokens)}</td>
          <td>{date(row.updated)}</td>
        </tr>)}
      </tbody>
    </table></div>
    {!visible.length && <p className="empty">{rows.length ? '没有匹配的模型。' : '账号登录后自动获取模型目录。可直接使用已知的真实模型 ID。'}</p>}
  </section>
}

function RequestLogs({ rows, accountNames, offline }: { rows?: RequestEntry[]; accountNames: Map<string, string>; offline: boolean }) {
  const [model, setModel] = useState('')
  const entries = rows ?? []
  const models = [...new Set(entries.map(row => row.model))].sort()
  const visible = model ? entries.filter(row => row.model === model) : entries
  const { hits, reported, tokenRate } = cacheSummary(visible)
  return <section className="panel">
    <div className="section-heading log-filter">
      <h2>最近请求 <small>{visible.length} 条</small></h2>
      <select aria-label="按模型筛选请求" value={model} onChange={event => setModel(event.target.value)}>
        <option value="">全部模型</option>
        {model && !models.includes(model) && <option>{model}</option>}
        {models.map(id => <option key={id}>{id}</option>)}
      </select>
    </div>
    {visible.length > 0 && <div className="summary">
      <span title="分母为上游返回缓存命中数的请求数">命中请求 <b>{hits} / {reported}</b></span>
      <span title="同时报告输入和缓存命中数的请求中，命中 Token 总数占输入 Token 总数的比例">输入 Token 命中率 <b>{tokenRate == null ? '—' : tokenRate.toLocaleString('zh-CN', { style: 'percent', maximumFractionDigits: 1 })}</b></span>
      <span>缺少缓存用量 <b>{visible.length - reported} 条</b></span>
    </div>}
    <div className="table-scroll"><table>
      <thead><tr><th>时间 / 请求 ID</th><th>模型</th><th>账号</th><th>HTTP</th><th>输入 / 输出</th><th>缓存命中 / 未命中 / 写入</th><th>积分</th><th>首 Token / 总耗时</th><th>上游错误</th></tr></thead>
      <tbody>{visible.map(row => <tr key={row.id}>
        <td>{date(row.at)}<br /><code className="secondary">{row.id}</code></td>
        <td><code>{row.model}</code></td>
        <td>{row.account_id ? accountNames.get(row.account_id) ?? row.account_id : '—'}{row.provider && <small className="secondary">{region[row.provider]}</small>}</td>
        <td className={row.status >= 400 ? 'error' : ''}>{row.status}</td>
        <td className="numeric">{number(row.input_tokens)} / {number(row.output_tokens)}</td>
        <td className="numeric">{number(row.cached_tokens)} / {number(row.cache_miss_tokens)} / {number(row.cache_write_tokens)}</td>
        <td className="numeric">{row.credit ?? '—'}</td>
        <td className="numeric">{number(row.first_token_ms)} / {number(row.elapsed_ms)} ms</td>
        <td>{row.error ?? '—'}</td>
      </tr>)}</tbody>
    </table></div>
    {!visible.length && <p className="empty">{rows ? (model ? '此模型暂无请求记录。' : '暂无请求记录。') : (offline ? '请求日志加载失败。' : '正在加载请求日志…')}</p>}
  </section>
}

function AccountCard({ account, position, total, edit, reauthorize, refresh, refreshBalance }: {
  account: Account; position: number; total: number
  edit: (id: string, patch: unknown) => Promise<void>
  reauthorize: (region: Variant) => Promise<void>
  refresh: (id: string) => Promise<void>
  refreshBalance: (id: string) => Promise<void>
}) {
  const [note, setNote] = useState(account.note ?? '')
  const [refreshingBalance, setRefreshingBalance] = useState(false)
  const state = account.maintenance
  const maintenanceErrors = [state.checkin_error, state.catalog_error]
  const latest = maintenanceErrors.reduce<[number, string] | null>(
    (recent, error) => error && (!recent || error[0] > recent[0]) ? error : recent, null,
  )
  const error = account.needsReloginReason || latest?.[1] || state.last_error
  const token = state.state === 'needs_login' ? '需要授权' : state.state === 'refreshing' ? '刷新中' : '可用'
  return <article className="panel account">
    <div className="section-heading">
      <div><h2>{account.note || account.name}</h2>
        <p className="secondary">{[region[account.variant], account.enterpriseName, account.email].filter(Boolean).join(' · ')}</p>
      </div>
      <div className="actions">
        <button className="quiet small" disabled={position === 0} onClick={() => void edit(account.id, 'up')}>上移</button>
        <button className="quiet small" disabled={position + 1 === total} onClick={() => void edit(account.id, 'down')}>下移</button>
        <button className="quiet small" onClick={() => void edit(account.id, { pause: !account.paused })}>{account.paused ? '恢复推理' : '暂停推理'}</button>
      </div>
    </div>
    <dl className="account-grid">
      <div><dt>积分余额</dt><dd>{number(state.credit?.totalRemaining)} / {number(state.credit?.totalCapacity)}
        {state.credit_error && <small className="error">查询失败 · {state.credit_error[1]}</small>}
      </dd></div>
      <div><dt>最近积分到期</dt><dd>{date(state.credit?.soonestExpireAt)}</dd></div>
      <div><dt>今日签到</dt><dd>{account.variant === 'ai' ? '国际版未开放' : state.today_checked_in ? '已签到' : '待确认'} <small>{date(state.checkin_at)}</small></dd></div>
      <div><dt>Token 状态</dt><dd>{token} <small>{account.expiresAt ? `到期 ${date(account.expiresAt)}` : ''}</small></dd></div>
      <div><dt>最近余额查询</dt><dd>{date(Math.max(state.credit?.updatedAt ?? 0, state.credit_error?.[0] ?? 0))}</dd></div>
      <div><dt>最近 Token 刷新</dt><dd>{date(account.refreshedAt)}</dd></div>
    </dl>
    {error && <p className="error">最近异常 · {error}</p>}
    <div className="account-footer">
      <form className="actions" onSubmit={event => { event.preventDefault(); void edit(account.id, { note: note.trim() }) }}>
        <input aria-label="账号备注" value={note} placeholder="账号备注" onChange={event => setNote(event.target.value)} />
        <button className="quiet small" disabled={note.trim() === (account.note ?? '')}>保存备注</button>
      </form>
      <div className="actions">
        <button className="quiet small" disabled={refreshingBalance} aria-busy={refreshingBalance} onClick={async () => {
          setRefreshingBalance(true)
          try { await refreshBalance(account.id) } finally { setRefreshingBalance(false) }
        }}>{refreshingBalance ? '查询余额中…' : '刷新余额'}</button>
        <button className="quiet small" onClick={() => void refresh(account.id)}>刷新目录</button>
        <button className="quiet small" onClick={() => void reauthorize(account.variant)}>重新授权</button>
        <button className="danger small" onClick={() => {
          if (window.confirm(`删除账号 ${account.note || account.name}？`)) void edit(account.id, 'delete')
        }}>删除</button>
      </div>
    </div>
  </article>
}

export default function ServerPage() {
  const [page, setPage] = useState<Page>('api')
  const [status, setStatus] = useState<Status>()
  const [offline, setOffline] = useState(false)
  const [error, setError] = useState('')
  const [login, setLogin] = useState<Login>()
  const [starting, setStarting] = useState(false)
  const [history, setHistory] = useState<Receipt[]>([])
  const [showHistory, setShowHistory] = useState(false)
  const statusPolling = useRef<ReturnType<typeof startStatusPolling<Status>>>(null)
  const base = `${location.origin}/v1`

  function load() {
    return statusPolling.current?.refresh()
  }
  const includeLogs = page === 'logs'
  useEffect(() => {
    const polling = startStatusPolling(
      signal => api<Status>(includeLogs ? '/api/proxy/status' : '/api/proxy/status?recent=false', undefined, signal),
      next => {
        if (next) setStatus(next)
        setOffline(!next)
      },
    )
    statusPolling.current = polling
    return () => {
      polling.stop()
      statusPolling.current = null
    }
  }, [includeLogs])
  useEffect(() => {
    if (!login) return
    let cancelled = false
    let timer: number
    async function poll() {
      try {
        const result = await api<{ done: boolean; error?: string }>(`/api/oauth/status/${login!.loginId}`)
        if (cancelled) return
        if (!result.done) {
          timer = window.setTimeout(() => void poll(), 2000)
          return
        }
        setLogin(undefined)
        if (result.error) setError(result.error)
        await load()
      } catch {
        if (!cancelled) timer = window.setTimeout(() => void poll(), 3000)
      }
    }
    timer = window.setTimeout(() => void poll(), 2000)
    return () => { cancelled = true; clearTimeout(timer) }
  }, [login])

  async function action(fn: () => Promise<void>) {
    setError('')
    try { await fn() } catch (error) { setError(String(error instanceof Error ? error.message : error)) }
  }
  async function authorize(variant: Variant) {
    setStarting(true)
    await action(async () => setLogin(await api<Login>('/api/oauth/start', { variant })))
    setStarting(false)
  }
  async function edit(id: string, patch: unknown) {
    await action(async () => {
      await api(`/api/accounts/${id}`, patch)
      await load()
    })
  }
  async function refresh(id: string) {
    await action(async () => {
      const result = await api<{ refresh_error?: string }>('/api/proxy/discovery', { accountId: id })
      await load()
      if (result.refresh_error) throw new Error(result.refresh_error)
    })
  }
  async function refreshBalance(id: string) {
    await action(async () => {
      try {
        await api(`/api/accounts/${id}/credits`, {})
      } finally {
        await load()
      }
    })
  }
  const accounts = status?.accounts ?? []
  const accountNames = new Map(accounts.map(account => [account.id, account.note || account.name]))
  return <>
    <header className="top"><div className="top-inner">
      <span className="brand">WorkBuddy Proxy</span>
      <nav aria-label="页面">{Object.entries(tabs).map(([key, name]) => <button key={key}
        className={key === page ? 'active' : ''} aria-current={key === page ? 'page' : undefined}
        onClick={() => { setPage(key as Page); setError('') }}>{name}</button>)}</nav>
    </div></header>
    <main>
      <div className="page-heading"><h1>{tabs[page]}</h1><span className={offline ? 'offline' : 'online'}>{offline ? '服务未连接' : status ? '服务运行中' : '正在连接'}</span></div>
      {error && <p className="notice error" role="alert">{error}</p>}
      {page === 'api' && <>
        <section className="panel access">
          <div className="credential"><div><h2>Base URL</h2><code>{base}</code></div><Copy value={base} label="复制地址" /></div>
          <div className="credential"><div><h2>API Key</h2><code>{status?.api_key ?? '—'}</code></div>{status && <Copy value={status.api_key} label="复制密钥" />}</div>
          <div className="summary">
            <span>已登录 <b>{accounts.length}</b></span><span>可用账号 <b>{status?.available_accounts ?? '—'}</b></span>
            <span>当前请求 <b>{status?.active_requests ?? '—'}</b></span><span>后台维护 <b>{status && !offline ? '运行中' : '—'}</b></span>
          </div>
        </section>
        <Models accounts={accounts} />
      </>}
      {page === 'accounts' && <>
        <div className="account-toolbar actions">
          <button disabled={starting || !!login} onClick={() => void authorize('cn')}>登录国内版</button>
          <button className="quiet" disabled={starting || !!login} onClick={() => void authorize('ai')}>登录国际版</button>
          <button className="quiet" onClick={() => void action(async () => {
            if (!showHistory) setHistory(await api<Receipt[]>('/api/checkin/history'))
            setShowHistory(!showHistory)
          })}>{showHistory ? '隐藏签到历史' : '签到历史'}</button>
        </div>
        {showHistory && <section className="panel"><div className="section-heading"><h2>签到历史</h2></div>
          {history.length ? <div className="table-scroll"><table><thead><tr><th>时间</th><th>账号</th><th>结果</th></tr></thead><tbody>
            {history.map((row, index) => <tr key={index}><td>{date(row.ts)}</td><td>{accountNames.get(row.accountId) ?? row.email}</td>
              <td>{row.result === 'success' ? '成功' : row.result === 'already' ? '已签到' : row.error || '失败'}</td></tr>)}
          </tbody></table></div> : <p className="empty">暂无签到记录。</p>}
        </section>}
        {login && <section className="panel authorization"><h2>WorkBuddy 授权</h2>
          <p className="secondary">打开 WorkBuddy 登录页扫码。完成授权后，账号将自动出现。</p>
          <div className="actions"><a className="button" href={login.verificationUri} target="_blank" rel="noreferrer">打开登录页</a>
          <button className="quiet" onClick={() => setLogin(undefined)}>取消</button></div>
        </section>}
        {!accounts.length && !login && <p className="panel empty">登录后，账号会自动参与推理与后台维护。</p>}
        {accounts.map((account, position) => <AccountCard key={account.id} account={account} position={position}
          total={accounts.length} edit={edit} reauthorize={authorize} refresh={refresh} refreshBalance={refreshBalance} />)}
      </>}
      {page === 'logs' && <RequestLogs rows={status?.recent} accountNames={accountNames} offline={offline} />}
    </main>
  </>
}
