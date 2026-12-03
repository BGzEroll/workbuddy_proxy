import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { toast } from "sonner";
import { AccountCard } from "@/components/account-card";
import { AccountInfoDialog } from "@/components/account-info-dialog";
import { ExportAccountsDialog } from "@/components/export-accounts-dialog";
import { ImportAccountsDialog } from "@/components/import-accounts-dialog";
import { OAuthLoginDialog } from "@/components/oauth-login-dialog";
import { AppIconMark } from "@/components/product-marks";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { asError, checkin, refreshAccountToken } from "@/lib/api";
import { displayName } from "@/lib/account-display";
import { accountVariant, variantLabel, variantSupportsCheckin } from "@/lib/variant";
import type { AccountMeta, CreditExpiry, WbVariant } from "@/lib/types";
import { AutoCheckinCard } from "@/pages/SettingsPage";
import { useAccountsStore } from "@/stores/accounts";

type ProxySettings = {
  model_aliases: Record<string, string>;
  account_order: string[];
  disabled_accounts: string[];
  credit_refresh_minutes: number; log_limit: number;
  api_key?: string | null; read_timeout_seconds?: number | null;
};
type Candidate = {
  id: string; name?: string; description?: string;
  context_length?: number; max_output_tokens?: number;
  tools?: boolean; reasoning?: boolean; multimodal?: boolean;
};
type Catalog = { models: Candidate[]; fetched_at: number };
type CatalogResult = Catalog & { refresh_error?: string };
type TestState = ["verified" | "denied", number];
type RequestLog = {
  at: number; id: string; model: string; upstream_model: string; provider?: WbVariant | null;
  account_id?: string;
  status: number; input_tokens?: number; output_tokens?: number; cached_tokens?: number;
  first_token_ms?: number; elapsed_ms: number; error?: string;
};
type AccountStatus = {
  state: string; active: number; credit?: CreditExpiry; today_checked_in?: boolean;
  credit_error?: [number, string]; checkin_error?: [number, string];
  last_error?: string; last_error_at?: number;
  model_tests?: Record<string, TestState>;
  catalog_fetched_at?: number;
};
type ProxyStatus = {
  uptime_seconds: number; key_required: boolean; active_requests: number;
  model_ids: string[]; requests: number; recent: RequestLog[];
  accounts: AccountMeta[]; account_status: Record<string, AccountStatus>;
  checkin_excluded: string[];
};

function date(value?: number | null) {
  return value ? new Date(value).toLocaleString() : "—";
}

function verification(test?: TestState) {
  if (!test) return "未验证";
  return test[0] === "verified" ? "调用已验证" : "上游拒绝访问";
}

const statusNames: Record<string, string> = {
  ready: "正常", running: "推理中", needs_login: "需重新登录", refreshing: "正在刷新 Token",
  disabled: "已禁用推理", insufficient_quota: "余额不足", rate_limited: "上次请求限流",
  upstream_error: "上次请求失败", authentication_error: "上游认证失败",
};

async function proxy<T>(path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
  const response = await fetch(`/api/proxy/${path}`, {
    signal,
    ...(body === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    }),
  });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error?.message ?? data.error ?? `HTTP ${response.status}`);
  return data as T;
}

export default function ServerPage() {
  const [status, setStatus] = useState<ProxyStatus>();
  const [config, setConfig] = useState<ProxySettings>();
  const [error, setError] = useState("");
  const [page, setPage] = useState<"accounts" | "proxy" | "automation">("accounts");

  const pending = useRef<{ promise: Promise<void>; controller: AbortController } | null>(null);
  const refreshStatus = useCallback(() => {
    if (pending.current) return pending.current.promise;
    const controller = new AbortController();
    const promise = proxy<ProxyStatus>("status", undefined, controller.signal).then((value) => {
      setStatus(value);
      useAccountsStore.setState({ accounts: value.accounts });
      setError("");
    }).finally(() => {
      if (pending.current?.controller === controller) pending.current = null;
    });
    pending.current = { promise, controller };
    return promise;
  }, []);

  useEffect(() => {
    document.title = "WorkBuddy Proxy";
  }, []);

  useEffect(() => {
    let disposed = false;
    let polling = false;
    let timer: number;
    async function update() {
      window.clearTimeout(timer);
      if (polling) return;
      polling = true;
      try { await refreshStatus(); }
      catch (cause) { if (!disposed) setError(asError(cause)); }
      finally {
        polling = false;
        if (!disposed) timer = window.setTimeout(update, document.hidden ? 60_000 : 5000);
      }
    }
    document.addEventListener("visibilitychange", update);
    void update();
    return () => {
      disposed = true;
      pending.current?.controller.abort();
      pending.current = null;
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", update);
    };
  }, [refreshStatus]);

  useEffect(() => {
    void proxy<ProxySettings>("settings").then(setConfig).catch((cause) => setError(asError(cause)));
  }, []);

  async function save(settings: Partial<ProxySettings>) {
    setConfig(await proxy<ProxySettings>("settings", settings));
    await refreshStatus();
  }

  if (!status || !config) return <main className="p-6" role="status">{error || "正在连接代理…"}</main>;

  return (
    <div className="min-h-screen bg-background">
      <header className="border-b bg-card">
        <div className="mx-auto flex max-w-7xl flex-wrap items-center gap-2 px-5 py-3">
          <AppIconMark size={32} />
          <h1 className="mr-3 font-semibold">WorkBuddy Proxy</h1>
          <nav aria-label="主导航" className="flex flex-wrap gap-1">
            <Button variant={page === "accounts" ? "secondary" : "ghost"} onClick={() => setPage("accounts")}>账号管理</Button>
            <Button variant={page === "proxy" ? "secondary" : "ghost"} onClick={() => setPage("proxy")}>模型与请求</Button>
            <Button variant={page === "automation" ? "secondary" : "ghost"} onClick={() => setPage("automation")}>自动化</Button>
          </nav>
        </div>
      </header>
      <main className="mx-auto max-w-7xl p-5">
        {error && <p role="alert" className="mb-4 text-sm text-destructive">{error}</p>}
        {page === "accounts" && <ServerAccounts status={status} config={config} save={save} refreshStatus={refreshStatus} />}
        {page === "proxy" && <ModelPanel status={status} config={config} save={save} refreshStatus={refreshStatus} />}
        {page === "automation" && <div className="space-y-4">
          <AutoCheckinCard serverMode />
          <MaintenanceSettings status={status} config={config} save={save} refreshStatus={refreshStatus} />
        </div>}
      </main>
    </div>
  );
}

type PanelProps = {
  status: ProxyStatus;
  config: ProxySettings;
  save: (settings: Partial<ProxySettings>) => Promise<void>;
  refreshStatus: () => Promise<void>;
};

const serverTools = { workbuddy: false, codebuddyCli: false, codebuddyIde: false, vscodeExt: false, jetbrains: false };

function ServerAccounts({ status, config, save, refreshStatus }: PanelProps) {
  const accounts = useAccountsStore((s) => s.accounts);
  const store = useAccountsStore.getState();
  const loading = useAccountsStore((s) => s.creditLoadingMap);
  const [variant, setVariant] = useState<WbVariant>("cn");
  const [dialog, setDialog] = useState<"login" | "import" | "export">();
  const [info, setInfo] = useState<AccountMeta | null>(null);
  const [ordering, setOrdering] = useState(false);
  const ranks = new Map(config.account_order.map((id, index) => [id, index]));
  const ordered = [...accounts].sort((a, b) => (ranks.get(a.id) ?? Number.MAX_SAFE_INTEGER) - (ranks.get(b.id) ?? Number.MAX_SAFE_INTEGER));
  const visible = ordered.filter((account) => accountVariant(account) === variant);
  const run = (work: Promise<unknown>) => void work.catch((error) => toast.error(asError(error)));

  async function refreshToken(account: AccountMeta) {
    const updated = await refreshAccountToken(account.id);
    await refreshStatus();
    if (updated.needsRelogin) toast.error("Token 刷新失败，请重新登录");
    else if (account.refreshedAt === updated.refreshedAt) toast.error("上游暂未返回新 Token");
    else toast.success("Token 已刷新");
  }

  async function signIn(account: AccountMeta) {
    const result = await checkin(account.id);
    if (result.result === "success") {
      toast.success("签到成功");
    } else if (result.result === "already") {
      toast.info("今日已签到");
    } else {
      toast.error(result.error ?? "该账号暂无法签到");
    }
    await refreshStatus();
  }

  function toggleAccount(id: string) {
    const disabled = config.disabled_accounts.includes(id);
    return save({ disabled_accounts: disabled
      ? config.disabled_accounts.filter((entry) => entry !== id)
      : [...config.disabled_accounts, id],
    });
  }

  async function moveAccount(index: number, direction: number) {
    const order = ordered.map(({ id }) => id);
    const target = index + direction;
    [order[index], order[target]] = [order[target], order[index]];
    setOrdering(true);
    try { await save({ account_order: order }); }
    finally { setOrdering(false); }
  }

  return (
    <section className="space-y-4">
      <div className="flex flex-wrap gap-2">
        <select aria-label="账号档位" className="rounded-md border bg-background px-3 text-sm" value={variant} onChange={(event) => setVariant(event.target.value as WbVariant)}>
          <option value="cn">国内版</option><option value="ai">国际版</option>
        </select>
        <Button onClick={() => setDialog("login")}>{variant === "cn" ? "扫码登录" : "网页授权"}</Button>
        <Button variant="outline" onClick={() => setDialog("import")}>导入</Button>
        <Button variant="outline" disabled={!visible.length} onClick={() => setDialog("export")}>导出</Button>
        <Button variant="outline" disabled={!visible.length} onClick={() => run(store.refreshCredits(visible.map(({ id }) => id)).then(refreshStatus))}>查询积分和到期时间</Button>
      </div>
      {visible.length === 0 && <p className="rounded-xl border bg-card p-5 text-sm text-muted-foreground">当前档位还没有账号。请先登录或导入账号备份。</p>}
      <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
        {visible.map((account) => {
          const observation = status.account_status[account.id];
          const accountStatus = observation?.state ?? "ready";
          const index = ordered.indexOf(account);
          return <div key={account.id} className="space-y-1">
            <AccountCard account={account} credit={observation?.credit} creditLoading={loading[account.id]}
              creditUpdatedAt={observation?.credit?.updatedAt}
              todayCheckedIn={observation?.today_checked_in ?? undefined}
              autoCheckinAllowed={variantSupportsCheckin(variant) ? !status.checkin_excluded.includes(account.id) : undefined}
              enabledTools={serverTools} featuresDisabled={false}
              onCheckin={variantSupportsCheckin(variant) ? () => run(signIn(account)) : undefined}
              onRefresh={() => run(refreshToken(account))}
              onShowInfo={setInfo}
              onDelete={() => {
                if (window.confirm(`删除账号 ${displayName(account)}？`)) run(store.deleteAccount(account.id).then(refreshStatus));
              }} />
            <div className="flex flex-wrap items-center gap-1 px-2 text-sm">
              <span className="mr-auto">全局优先级 {index + 1}</span>
              <Button size="sm" variant="ghost" disabled={ordering || index === 0}
                aria-label={`上移 ${displayName(account)}`} onClick={() => run(moveAccount(index, -1))}>上移</Button>
              <Button size="sm" variant="ghost" disabled={ordering || index === ordered.length - 1}
                aria-label={`下移 ${displayName(account)}`} onClick={() => run(moveAccount(index, 1))}>下移</Button>
            </div>
            <div className="flex items-center justify-between px-2 text-sm">
              <span>{statusNames[accountStatus] ?? accountStatus} · {observation?.active ?? 0} 个请求</span>
              <Button size="sm" variant="ghost" onClick={() => run(toggleAccount(account.id))}>
                {config.disabled_accounts.includes(account.id) ? "启用推理" : "禁用推理"}
              </Button>
            </div>
            <div className="space-y-1 px-2 text-xs text-muted-foreground">
              <p>Token 到期 {date(account.expiresAt)} · 最近刷新 {date(account.refreshedAt)}</p>
              {observation?.credit_error && <p role="status">积分查询失败 {date(observation.credit_error[0])} · {observation.credit_error[1]}</p>}
              {observation?.checkin_error && <p role="status">签到查询失败 {date(observation.checkin_error[0])} · {observation.checkin_error[1]}</p>}
              {observation?.last_error && <p>推理错误 {date(observation.last_error_at)} · {statusNames[observation.last_error] ?? observation.last_error}</p>}
            </div>
          </div>;
        })}
      </div>
      <OAuthLoginDialog open={dialog === "login"} onOpenChange={(open) => { if (!open) setDialog(undefined); }} variant={variant} />
      <ImportAccountsDialog open={dialog === "import"} onOpenChange={(open) => { if (!open) setDialog(undefined); }}
        onImported={() => run(refreshStatus())} variant={variant} />
      <ExportAccountsDialog open={dialog === "export"} onOpenChange={(open) => { if (!open) setDialog(undefined); }} accounts={visible} />
      <AccountInfoDialog open={info !== null} onOpenChange={(open) => { if (!open) setInfo(null); }}
        account={info} onSaved={() => run(store.reconcileAccounts())} />
    </section>
  );
}

function MaintenanceSettings({ status, config, save }: PanelProps) {
  const [minutes, setMinutes] = useState(config.credit_refresh_minutes);
  const [limit, setLimit] = useState(config.log_limit);
  const [timeout, setTimeoutSeconds] = useState(config.read_timeout_seconds ?? 900);
  const [saving, setSaving] = useState(false);

  async function submit(event: FormEvent) {
    event.preventDefault();
    setSaving(true);
    try {
      await save({ credit_refresh_minutes: minutes, log_limit: limit, read_timeout_seconds: timeout });
      toast.success("自动化设置已保存");
    } catch (error) {
      toast.error(asError(error));
    } finally {
      setSaving(false);
    }
  }

  return <section className="space-y-3 rounded-xl border bg-card p-5">
    <h2 className="font-semibold">后台维护</h2>
    <form className="flex flex-wrap items-end gap-3 text-sm" onSubmit={(event) => void submit(event)}>
      <label>积分和模型目录刷新间隔（分钟）<Input type="number" min={1} max={1440} required value={minutes} onChange={(event) => setMinutes(Number(event.target.value))} /></label>
      <label>SSE 读取空闲超时（秒）<Input type="number" min={1} required value={timeout} onChange={(event) => setTimeoutSeconds(Number(event.target.value))} /></label>
      <label>请求日志保留条数<Input type="number" min={1} required value={limit} onChange={(event) => setLimit(Number(event.target.value))} /></label>
      <Button disabled={saving}>保存设置</Button>
    </form>
    {status.accounts.length > 0 && <ul className="space-y-1 text-sm text-muted-foreground">
      {status.accounts.map((account) => {
        const view = status.account_status[account.id];
        return <li key={account.id}>{displayName(account)} · Token {date(account.refreshedAt)} · 积分 {date(view?.credit?.updatedAt)}
          {view?.credit_error && ` · 积分查询失败 ${date(view.credit_error[0])}`}
          {view?.today_checked_in && " · 今日已签到"}</li>;
      })}
    </ul>}
  </section>;
}

async function copyConnectionValue(value: string) {
  try {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(value);
    } else {
      const input = document.createElement("textarea");
      input.value = value;
      input.style.position = "fixed";
      input.style.opacity = "0";
      document.body.append(input);
      try {
        input.select();
        if (!document.execCommand("copy")) throw new Error("浏览器不允许剪贴板操作");
      } finally { input.remove(); }
    }
    toast.success("已复制");
  } catch (error) {
    toast.error(asError(error));
  }
}

function ConnectionInfo({ status, config, save }: PanelProps) {
  const base = `${location.origin}/v1`;
  const [key, setKey] = useState(config.api_key ?? "");
  const [saving, setSaving] = useState(false);
  const [model, setModel] = useState("");
  const selectedModel = model.trim() || status.model_ids[0];
  const shell = (text: string) => "'" + text.replace(/'/g, "'\"'\"'") + "'";
  const request = selectedModel ? [
    `curl ${shell(base + "/chat/completions")}`,
    "-H 'Content-Type: application/json'",
    ...(config.api_key ? [`-H ${shell("Authorization: Bearer " + config.api_key)}`] : []),
    `-d ${shell(JSON.stringify({model: selectedModel, messages: [{role: "user", content: "你好"}]}))}`,
  ].join(" ") : "";

  async function saveKey(event: FormEvent) {
    event.preventDefault();
    setSaving(true);
    try {
      await save({ api_key: key.trim() });
      setKey(key.trim());
      toast.success("API Key 已保存");
    } catch (error) {
      toast.error(asError(error));
    } finally { setSaving(false); }
  }

  return <section className="space-y-3 rounded-xl border bg-card p-5">
    <h2 className="font-semibold">API 接入</h2>
    <p className="text-sm">已运行 {status.uptime_seconds} 秒 · 当前请求 {status.active_requests} · 共 {status.requests} 次</p>
    <div className="flex flex-wrap items-center gap-2 text-sm">
      <span>Base URL</span><code>{base}</code>
      <Button size="sm" variant="outline" onClick={() => void copyConnectionValue(base)}>复制地址</Button>
    </div>
    <p className="text-sm">协议 OpenAI Chat Completions</p>
    <form className="flex flex-wrap items-end gap-2 text-sm" onSubmit={(event) => void saveKey(event)}>
      <label>API Key（可选）<Input type="password" autoComplete="off" value={key} onChange={(event) => setKey(event.target.value)} /></label>
      <Button size="sm" disabled={saving || key.trim() === (config.api_key ?? "")}>保存 Key</Button>
      {config.api_key && <Button type="button" size="sm" variant="outline" onClick={() => void copyConnectionValue(config.api_key!)}>复制 Key</Button>}
    </form>
    <div className="flex flex-wrap items-center gap-2 text-sm">
      <label htmlFor="connection-model">对外模型 ID</label>
      <Input id="connection-model" className="max-w-72" placeholder={status.model_ids[0] ?? "填写模型 ID"}
        list="known-model-ids" value={model} onChange={(event) => setModel(event.target.value)} />
      <datalist id="known-model-ids">{status.model_ids.map((id) => <option key={id} value={id} />)}</datalist>
      {selectedModel && <Button size="sm" variant="outline" onClick={() => void copyConnectionValue(selectedModel)}>复制模型</Button>}
    </div>
    {selectedModel && <>
      <div className="flex flex-wrap items-start gap-2">
        <pre className="min-w-48 flex-1 whitespace-pre-wrap break-all rounded-md bg-muted p-2 text-xs">{config.api_key ? request.replace(shell("Authorization: Bearer " + config.api_key), "'Authorization: Bearer YOUR_KEY'") : request}</pre>
        <Button size="sm" variant="outline" onClick={() => void copyConnectionValue(request)}>复制 curl</Button>
      </div>
    </>}
  </section>;
}

type ModelSource = { account: AccountMeta; catalogAt?: number; test?: TestState };
type ListedModel = { provider: WbVariant; model: Candidate; sources: ModelSource[] };

function modelRows(
  accounts: AccountMeta[],
  catalogs: Record<string, Catalog>,
  states: Record<string, AccountStatus>,
): ListedModel[] {
  const models = new Map<string, ListedModel>();
  for (const account of accounts) {
    const provider = accountVariant(account);
    const catalog = catalogs[account.id];
    const tests = states[account.id]?.model_tests ?? {};
    const catalogModels = new Map(catalog?.models.map((model) => [model.id, model]));
    const candidates = new Map(catalogModels);
    for (const id of Object.keys(tests)) {
      if (!candidates.has(id)) candidates.set(id, { id });
    }
    for (const model of candidates.values()) {
      const key = `${provider}:${model.id}`;
      const catalogAt = catalogModels.has(model.id) ? catalog?.fetched_at : undefined;
      const existing = models.get(key);
      const source = { account, catalogAt, test: tests[model.id] };
      if (existing) {
        if (catalogAt && !existing.sources.some((entry) => entry.catalogAt)) existing.model = model;
        existing.sources.push(source);
      } else {
        models.set(key, { provider, model, sources: [source] });
      }
    }
  }
  return [...models.values()].sort((a, b) => a.model.id.localeCompare(b.model.id));
}

function ModelPanel({ status, config, save, refreshStatus }: PanelProps) {
  const accounts = useAccountsStore((s) => s.accounts);
  const [catalogs, setCatalogs] = useState<Record<string, Catalog>>({});
  const [catalogAccount, setCatalogAccount] = useState("");
  const selectedAccount = accounts.find(({ id }) => id === catalogAccount)?.id ?? accounts[0]?.id ?? "";
  const [discovering, setDiscovering] = useState(false);
  const [filter, setFilter] = useState("");
  const [alias, setAlias] = useState("");
  const [target, setTarget] = useState("");
  const [saving, setSaving] = useState(false);
  const [testModel, setTestModel] = useState("");
  const [testAccount, setTestAccount] = useState("");
  const [prompt, setPrompt] = useState("");
  const [output, setOutput] = useState("");
  const [testing, setTesting] = useState(false);
  const catalogRevision = accounts.map(({ id }) => `${id}:${status.account_status[id]?.catalog_fetched_at ?? ""}`).join("|");

  useEffect(() => {
    const controller = new AbortController();
    void proxy<Record<string, Catalog>>("discovery", undefined, controller.signal)
      .then((data) => { if (!controller.signal.aborted) setCatalogs(data); })
      .catch((error) => { if (!controller.signal.aborted) toast.error(asError(error)); });
    return () => controller.abort();
  }, [catalogRevision]);

  async function discover() {
    setDiscovering(true);
    try {
      const result = await proxy<CatalogResult>("discovery", { accountId: selectedAccount, refresh: true });
      setCatalogs((current) => ({ ...current, [selectedAccount]: result }));
      if (result.refresh_error) toast.error(result.refresh_error);
      await refreshStatus();
    } catch (error) { toast.error(asError(error)); }
    finally { setDiscovering(false); }
  }

  async function saveAliases(model_aliases: Record<string, string>) {
    setSaving(true);
    try {
      await save({ model_aliases });
      setAlias("");
      setTarget("");
    } catch (error) { toast.error(asError(error)); }
    finally { setSaving(false); }
  }

  async function test(event: FormEvent) {
    event.preventDefault();
    if (!testModel.trim()) return;
    setOutput("");
    setTesting(true);
    try {
      const result = await proxy("test", {
        model: testModel.trim(), account_id: testAccount || undefined, messages: [{ role: "user", content: prompt }],
      });
      setOutput(JSON.stringify(result, null, 2));
    } catch (error) { setOutput(asError(error)); }
    finally { setTesting(false); void refreshStatus().catch(() => {}); }
  }

  const query = filter.trim().toLowerCase();
  const rows = modelRows(accounts, catalogs, status.account_status)
    .filter(({ model }) => `${model.id} ${model.name ?? ""}`.toLowerCase().includes(query));

  return (
    <div className="space-y-6">
      <ConnectionInfo status={status} config={config} save={save} refreshStatus={refreshStatus} />
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">模型列表</h2>
        <div className="flex flex-wrap gap-2">
          <Input aria-label="筛选模型" className="max-w-72" placeholder="按 ID 或名称筛选" value={filter} onChange={(event) => setFilter(event.target.value)} />
          <select aria-label="模型发现账号" className="rounded-md border bg-background px-2 text-sm" value={selectedAccount}
            disabled={discovering} onChange={(event) => setCatalogAccount(event.target.value)}>
            <option value="" disabled>选择账号</option>
            {accounts.map((account) => <option key={account.id} value={account.id}>{displayName(account)} · {variantLabel(accountVariant(account))}</option>)}
          </select>
          <Button variant="outline" disabled={!selectedAccount || discovering} onClick={() => void discover()}>{discovering ? "查询中…" : "刷新模型目录"}</Button>
        </div>
        {rows.length === 0 && <p className="text-sm text-muted-foreground">{query ? "没有匹配的模型" : "暂无目录或验证记录。可直接在客户端输入上游模型 ID。"}</p>}
        {rows.length > 0 && <div className="max-h-[32rem] overflow-auto">
          <table className="w-full text-left text-sm">
            <thead><tr>{["模型", "档位", "来源与账号", "能力", "最近目录更新", ""].map((label) => <th className="p-2" key={label}>{label}</th>)}</tr></thead>
            <tbody>{rows.map(({ model, provider, sources }) => {
              const capabilities = [model.tools && "工具", model.reasoning && "推理", model.multimodal && "图片",
                model.context_length && `输入 ${model.context_length}`, model.max_output_tokens && `输出 ${model.max_output_tokens}`].filter(Boolean);
              return <tr className="border-t align-top" key={`${provider}:${model.id}`}>
                <td className="p-2 break-all"><code>{model.id}</code>
                  {model.name && model.name !== model.id && <p className="text-muted-foreground">{model.name}</p>}
                  {model.description && <p className="max-w-72 text-xs text-muted-foreground">{model.description}</p>}
                </td>
                <td className="whitespace-nowrap p-2">{variantLabel(provider)}</td>
                <td className="space-y-1 p-2">{sources.map(({ account, catalogAt, test }) =>
                  <p key={account.id} className="text-xs" title={test ? date(test[1]) : undefined}>
                    {displayName(account)} · {catalogAt ? "上游目录" : "调用记录"} · {verification(test)}
                  </p>)}</td>
                <td className="p-2 text-xs">{capabilities.length ? capabilities.join(" · ") : "—"}</td>
                <td className="whitespace-nowrap p-2 text-xs">{date(Math.max(0, ...sources.map(({ catalogAt }) => catalogAt ?? 0)))}</td>
                <td className="p-2"><Button size="sm" variant="ghost" aria-label={`复制模型 ${model.id}`} onClick={() => void copyConnectionValue(model.id)}>复制</Button></td>
              </tr>;
            })}</tbody>
          </table>
        </div>}
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">模型别名</h2>
        <form className="flex flex-wrap items-end gap-2" onSubmit={(event) => {
          event.preventDefault();
          if (!alias.trim() || !target.trim()) return;
          void saveAliases({ ...config.model_aliases, [alias.trim()]: target.trim() });
        }}>
          <label className="text-sm">对外别名<Input required value={alias} onChange={(event) => setAlias(event.target.value)} /></label>
          <label className="text-sm">上游模型 ID<Input required value={target} onChange={(event) => setTarget(event.target.value)} /></label>
          <Button disabled={saving || !alias.trim() || !target.trim()}>保存别名</Button>
        </form>
        {Object.entries(config.model_aliases).map(([id, upstream]) => <div className="flex flex-wrap items-center gap-2 border-t pt-2 text-sm" key={id}>
          <code>{id}</code><span>→</span><code>{upstream}</code>
          <Button size="sm" variant="ghost" onClick={() => { setAlias(id); setTarget(upstream); }}>编辑</Button>
          <Button size="sm" variant="ghost" disabled={saving} onClick={() => {
            const next = { ...config.model_aliases };
            delete next[id];
            void saveAliases(next);
          }}>删除</Button>
        </div>)}
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">模型调用测试</h2>
        <form className="flex flex-wrap gap-2" onSubmit={(event) => void test(event)}>
          <Input aria-label="测试模型" className="max-w-64" required placeholder="输入模型 ID" list="known-model-ids" value={testModel} onChange={(event) => setTestModel(event.target.value)} />
          <select aria-label="指定测试账号" className="rounded-md border bg-background px-2 text-sm" value={testAccount} onChange={(event) => setTestAccount(event.target.value)}>
            <option value="">自动选择账号</option>
            {accounts.filter(({ id }) => !config.disabled_accounts.includes(id)).map((account) =>
              <option value={account.id} key={account.id}>{displayName(account)} · {variantLabel(accountVariant(account))}</option>)}
          </select>
          <Input aria-label="测试消息" className="min-w-44 flex-1" required placeholder="输入一条消息" value={prompt} onChange={(event) => setPrompt(event.target.value)} />
          <Button disabled={testing}>{testing ? "请求中…" : "发送"}</Button>
        </form>
        {output && <pre className="max-h-80 overflow-auto whitespace-pre-wrap rounded-md bg-muted p-3 text-xs">{output}</pre>}
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">最近请求</h2>
        {status.recent.length === 0 ? <p className="text-sm text-muted-foreground">暂无请求</p> : <div className="overflow-x-auto">
          <table className="w-full text-left text-xs">
            <thead><tr>{["时间", "请求 ID", "模型 / 上游", "档位", "账号", "HTTP", "输入 / 输出 / 缓存", "首 Token / 总耗时", "错误"].map((label) => <th className="p-2" key={label}>{label}</th>)}</tr></thead>
            <tbody>{status.recent.map((log) => <tr className="border-t" key={log.id}>
              <td className="p-2">{new Date(log.at).toLocaleString()}</td><td title={log.id} className="p-2 font-mono">{log.id.slice(0, 8)}</td>
              <td className="p-2">{log.model} / {log.upstream_model}</td><td className="p-2">{log.provider ? variantLabel(log.provider) : "—"}</td>
              <td className="p-2">{accounts.find((account) => account.id === log.account_id)?.nickname ?? log.account_id?.slice(0, 8) ?? "—"}</td>
              <td className="p-2">{log.status}</td><td className="p-2">{log.input_tokens ?? "—"} / {log.output_tokens ?? "—"} / {log.cached_tokens ?? "—"}</td>
              <td className="p-2">{log.first_token_ms ?? "—"} / {log.elapsed_ms} ms</td><td className="p-2">{log.error ?? "—"}</td>
            </tr>)}</tbody>
          </table>
        </div>}
      </section>
    </div>
  );
}
