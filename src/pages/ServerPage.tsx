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

type Provider = WbVariant;
type Model = {
  id: string;
  upstream_model: string;
  provider: Provider;
  account_ids: string[];
  enabled: boolean;
  source: string;
  context_length?: number;
  max_output_tokens?: number;
  tools?: boolean;
  reasoning?: boolean;
  multimodal?: boolean;
};
type ProxySettings = {
  models: Model[]; disabled_accounts: string[];
  credit_refresh_minutes: number; log_limit: number; discover_models: boolean;
  api_key?: string | null; read_timeout_seconds?: number | null;
};
type Candidate = Pick<Model, "id" | "context_length" | "max_output_tokens" | "tools" | "reasoning" | "multimodal">
  & { name?: string; description?: string };
type ModelCatalog = { provider: Provider; models: Candidate[]; fetched_at: number | null; refresh_error?: string };
type TestState = ["verified" | "denied", number];
type RequestLog = {
  at: number; id: string; model: string; upstream_model: string; provider: Provider;
  account_id?: string;
  status: number; input_tokens?: number; output_tokens?: number; cached_tokens?: number;
  first_token_ms?: number; elapsed_ms: number; error?: string;
};
type AccountStatus = {
  state: string; active: number; credit?: CreditExpiry; today_checked_in?: boolean;
  credit_error?: [number, string]; checkin_error?: [number, string];
  last_error?: string; last_error_at?: number;
  model_tests?: Record<string, TestState>;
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
  const visible = accounts.filter((account) => accountVariant(account) === variant);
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
  const [discover, setDiscover] = useState(config.discover_models);
  const [timeout, setTimeoutSeconds] = useState(config.read_timeout_seconds ?? 900);
  const [saving, setSaving] = useState(false);

  async function submit(event: FormEvent) {
    event.preventDefault();
    setSaving(true);
    try {
      await save({ credit_refresh_minutes: minutes, log_limit: limit, discover_models: discover, read_timeout_seconds: timeout });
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
      <label>积分刷新间隔（分钟）<Input type="number" min={1} max={1440} required value={minutes} onChange={(event) => setMinutes(Number(event.target.value))} /></label>
      <label>SSE 读取空闲超时（秒）<Input type="number" min={1} required value={timeout} onChange={(event) => setTimeoutSeconds(Number(event.target.value))} /></label>
      <label>请求日志保留条数<Input type="number" min={1} required value={limit} onChange={(event) => setLimit(Number(event.target.value))} /></label>
      <label className="flex items-center gap-2 py-2"><input type="checkbox" checked={discover} onChange={(event) => setDiscover(event.target.checked)} />新登录时查模型目录</label>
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
  const selectedModel = status.model_ids.includes(model) ? model : status.model_ids[0];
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
    {selectedModel && <>
      <div className="flex items-center gap-2 text-sm">
        <label htmlFor="connection-model">对外模型 ID</label>
        <select id="connection-model" className="h-9 rounded-md border bg-background px-2" value={selectedModel} onChange={(event) => setModel(event.target.value)}>
          {status.model_ids.map((id) => <option key={id}>{id}</option>)}
        </select>
        <Button size="sm" variant="outline" onClick={() => void copyConnectionValue(selectedModel)}>复制模型</Button>
      </div>
      <div className="flex flex-wrap items-start gap-2">
        <pre className="min-w-48 flex-1 whitespace-pre-wrap break-all rounded-md bg-muted p-2 text-xs">{config.api_key ? request.replace(shell("Authorization: Bearer " + config.api_key), "'Authorization: Bearer YOUR_KEY'") : request}</pre>
        <Button size="sm" variant="outline" onClick={() => void copyConnectionValue(request)}>复制 curl</Button>
      </div>
    </>}
  </section>;
}

function ModelPanel({ status, config, save, refreshStatus }: PanelProps) {
  const accounts = useAccountsStore((s) => s.accounts);
  const [draft, setDraft] = useState<Model>();
  const [index, setIndex] = useState<number>();
  const [saving, setSaving] = useState(false);
  const [testModel, setTestModel] = useState("");
  const [testAccount, setTestAccount] = useState("");
  const [catalogAccount, setCatalogAccount] = useState(accounts[0]?.id ?? "");
  const [discovered, setDiscovered] = useState<ModelCatalog>();
  const [selections, setSelections] = useState<Record<string, string>>({});
  const [discovering, setDiscovering] = useState(false);
  const [prompt, setPrompt] = useState("");
  const [output, setOutput] = useState("");
  const [testing, setTesting] = useState(false);

  async function persist(models: Model[]) {
    setSaving(true);
    try { await save({ models }); setDraft(undefined); setSelections({}); }
    catch (error) { toast.error(asError(error)); }
    finally { setSaving(false); }
  }

  useEffect(() => {
    if (!catalogAccount) return;
    const controller = new AbortController();
    void proxy<ModelCatalog>("discovery", { accountId: catalogAccount, cached_only: true }, controller.signal)
      .then((data) => { if (!controller.signal.aborted) setDiscovered(data); })
      .catch((error) => { if (!controller.signal.aborted) toast.error(asError(error)); });
    return () => controller.abort();
  }, [catalogAccount]);

  async function discover() {
    setDiscovering(true);
    try {
      setDiscovered(await proxy<ModelCatalog>("discovery", { accountId: catalogAccount, refresh: true }));
      setSelections({});
    } catch (error) { toast.error(asError(error)); }
    finally { setDiscovering(false); }
  }

  function addDiscovered() {
    if (!discovered) return;
    const models = [...config.models];
    for (const candidate of discovered.models) {
      const alias = selections[candidate.id]?.trim();
      if (alias === undefined) continue;
      if (!alias) { toast.error("填写对外模型 ID"); return; }
      const existing = models.findIndex((model) => model.id === alias);
      if (existing !== -1) {
        const model = models[existing];
        if (model.provider !== discovered.provider || model.upstream_model !== candidate.id) {
          toast.error(`模型 ID ${alias} 已被占用，请设置别名`);
          return;
        }
        if (!model.account_ids.includes(catalogAccount)) {
          models[existing] = { ...model, account_ids: [...model.account_ids, catalogAccount] };
        }
        continue;
      }
      const { id, context_length, max_output_tokens, tools, reasoning, multimodal } = candidate;
      models.push({ id: alias, upstream_model: id, provider: discovered.provider, account_ids: [catalogAccount],
        enabled: true, source: "WorkBuddy 模型目录", context_length, max_output_tokens, tools, reasoning, multimodal });
    }
    void persist(models);
  }

  async function test(event: FormEvent) {
    event.preventDefault();
    setOutput("");
    setTesting(true);
    try {
      const result = await proxy("test", {
        model: testModel, account_id: testAccount || undefined, messages: [{ role: "user", content: prompt }],
      });
      setOutput(JSON.stringify(result, null, 2));
    } catch (error) { setOutput(asError(error)); }
    finally { setTesting(false); void refreshStatus().catch(() => {}); }
  }

  return (
    <div className="space-y-6">
      <ConnectionInfo status={status} config={config} save={save} refreshStatus={refreshStatus} />
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <div className="flex items-center justify-between">
          <h2 className="font-semibold">模型配置</h2>
          <Button variant="outline" onClick={() => {
            setIndex(undefined);
            setDraft({ id: "", upstream_model: "", provider: "cn", account_ids: [], enabled: true, source: "" });
          }}>添加模型</Button>
        </div>
        <div className="flex flex-wrap gap-2">
          <select aria-label="模型发现账号" className="rounded-md border bg-background px-2 text-sm" value={catalogAccount}
            disabled={discovering} onChange={(event) => { setCatalogAccount(event.target.value); setDiscovered(undefined); setSelections({}); }}>
            <option value="">选择账号</option>
            {accounts.map((account) => <option key={account.id} value={account.id}>{displayName(account)} · {variantLabel(accountVariant(account))}</option>)}
          </select>
          <Button variant="outline" disabled={!catalogAccount || discovering} onClick={() => void discover()}>{discovering ? "查询中…" : "刷新模型目录"}</Button>
          {discovered && <Button disabled={saving || !Object.keys(selections).length} onClick={addDiscovered}>添加所选模型</Button>}
        </div>
        {discovered && <div className="max-h-96 space-y-2 overflow-y-auto rounded-lg border p-3">
          <p className="text-sm text-muted-foreground">{discovered.fetched_at
            ? `${variantLabel(discovered.provider)} · ${discovered.models.length} 个候选模型 · 最近更新 ${date(discovered.fetched_at)}`
            : "暂无模型目录，刷新后可批量添加。"}
          </p>
          {discovered.refresh_error && <p role="status" className="text-sm text-destructive">刷新失败，显示上次成功目录 · {discovered.refresh_error}</p>}
          {discovered.models.map((candidate) => {
            const configured = config.models.some((model) => model.provider === discovered.provider && model.upstream_model === candidate.id && model.account_ids.includes(catalogAccount));
            const test = status.account_status[catalogAccount]?.model_tests?.[candidate.id];
            const selected = Object.prototype.hasOwnProperty.call(selections, candidate.id);
            const capabilities = [candidate.tools && "工具", candidate.reasoning && "推理", candidate.multimodal && "图片",
              candidate.context_length && `输入 ${candidate.context_length}`, candidate.max_output_tokens && `输出 ${candidate.max_output_tokens}`].filter(Boolean);
            return <div key={candidate.id} className="grid gap-1 border-t py-2 text-sm">
              <label className="flex flex-wrap items-center gap-2">
                <input type="checkbox" checked={selected} onChange={(event) => {
                  const next = { ...selections };
                  if (event.target.checked) next[candidate.id] = candidate.id;
                  else delete next[candidate.id];
                  setSelections(next);
                }} />
                <code>{candidate.id}</code>{candidate.name && candidate.name !== candidate.id && <span>{candidate.name}</span>}
                <span className="text-muted-foreground">{configured ? "已配置 · " : ""}{verification(test)}</span>
              </label>
              {candidate.description && <p className="text-xs text-muted-foreground">{candidate.description}</p>}
              {capabilities.length > 0 && <p className="text-xs text-muted-foreground">{capabilities.join(" · ")}</p>}
              {selected && <Input aria-label={`${candidate.id} 的别名`} className="max-w-96" value={selections[candidate.id]}
                onChange={(event) => setSelections({ ...selections, [candidate.id]: event.target.value })} />}
            </div>;
          })}
        </div>}
        {config.models.map((model, item) => <div key={model.id} className="flex flex-wrap items-center justify-between gap-2 border-t pt-3 text-sm">
          <div className="min-w-0 break-all"><code>{model.id}</code> → <code>{model.upstream_model}</code> · {variantLabel(model.provider)} · {model.enabled ? "已启用" : "已禁用"}
            <div className="mt-1 text-muted-foreground">{model.account_ids.map((id) => {
              const account = accounts.find((a) => a.id === id);
              const test = account && accountVariant(account) === model.provider ? status.account_status[id]?.model_tests?.[model.upstream_model] : undefined;
              return <span key={id} title={test ? date(test[1]) : undefined} className="mr-3">{account ? displayName(account) : "已移除的账号"} · {verification(test)}</span>;
            })}</div>
          </div>
          <div className="flex gap-1">
            <Button variant="ghost" size="sm" onClick={() => { setIndex(item); setDraft(model); }}>编辑</Button>
            <Button variant="ghost" size="sm" disabled={saving} onClick={() => void persist(config.models.filter((_, i) => i !== item))}>删除</Button>
          </div>
        </div>)}
        {draft && <form className="grid gap-3 border-t pt-4 sm:grid-cols-2" onSubmit={(event) => {
          event.preventDefault();
          const edited = { ...draft, id: draft.id.trim(), upstream_model: draft.upstream_model.trim() || draft.id.trim() };
          void persist(index === undefined ? [...config.models, edited] : config.models.map((model, i) => i === index ? edited : model));
        }}>
          <label className="space-y-1 text-sm">对外模型 ID / 别名<Input required value={draft.id} onChange={(event) => setDraft({ ...draft, id: event.target.value })} /></label>
          <label className="space-y-1 text-sm">上游模型 ID<Input placeholder="默认与对外模型 ID 相同" value={draft.upstream_model} onChange={(event) => setDraft({ ...draft, upstream_model: event.target.value })} /></label>
          <label className="space-y-1 text-sm">Provider
            <select className="block h-9 w-full rounded-md border bg-background px-2" value={draft.provider} onChange={(event) => setDraft({ ...draft, provider: event.target.value as Provider, account_ids: [] })}>
              <option value="cn">国内版</option><option value="ai">国际版</option>
            </select>
          </label>
          <fieldset className="space-y-2 sm:col-span-2">
            <legend className="text-sm">授权账号（按尝试顺序）</legend>
            <ol className="space-y-1">
              {draft.account_ids.map((id, row) => {
                const account = accounts.find((entry) => entry.id === id);
                return <li key={id} className="flex flex-wrap items-center gap-2 text-sm">
                  <span className="min-w-32">{account ? displayName(account) : "已移除的账号"}</span>
                  <Button type="button" size="sm" variant="ghost" disabled={row === 0} onClick={() => {
                    const next = [...draft.account_ids];
                    [next[row - 1], next[row]] = [next[row], next[row - 1]];
                    setDraft({ ...draft, account_ids: next });
                  }}>上移</Button>
                  <Button type="button" size="sm" variant="ghost" onClick={() =>
                    setDraft({ ...draft, account_ids: draft.account_ids.filter((entry) => entry !== id) })
                  }>移除</Button>
                </li>;
              })}
            </ol>
            <select aria-label="添加授权账号" className="block h-9 w-full rounded-md border bg-background px-2 text-sm" value="" onChange={(event) => {
              if (event.target.value) setDraft({ ...draft, account_ids: [...draft.account_ids, event.target.value] });
            }}>
              <option value="">添加授权账号</option>
              {accounts.filter((account) => accountVariant(account) === draft.provider && !draft.account_ids.includes(account.id))
                .map((account) => <option key={account.id} value={account.id}>{displayName(account)}</option>)}
            </select>
          </fieldset>
          <label className="space-y-1 text-sm">模型来源<Input value={draft.source} onChange={(event) => setDraft({ ...draft, source: event.target.value })} /></label>
          <div className="flex items-center gap-2">
            <label className="flex items-center gap-1.5 text-sm"><input type="checkbox" checked={draft.enabled} onChange={(event) => setDraft({ ...draft, enabled: event.target.checked })} />启用</label>
            <Button disabled={saving || (draft.enabled && draft.account_ids.length === 0)}>保存</Button>
            <Button type="button" variant="ghost" onClick={() => setDraft(undefined)}>取消</Button>
          </div>
        </form>}
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">模型调用测试</h2>
        <form className="flex flex-wrap gap-2" onSubmit={(event) => void test(event)}>
          <select aria-label="测试模型" className="rounded-md border bg-background px-2 text-sm" required value={testModel} onChange={(event) => { setTestModel(event.target.value); setTestAccount(""); }}>
            <option value="">选择模型</option>
            {status.model_ids.map((id) => <option key={id}>{id}</option>)}
          </select>
          <select aria-label="指定测试账号" className="rounded-md border bg-background px-2 text-sm" value={testAccount} onChange={(event) => setTestAccount(event.target.value)}>
            <option value="">按优先顺序</option>
            {config.models.find((model) => model.id === testModel)?.account_ids.map((id) => {
              const account = accounts.find((item) => item.id === id);
              return account && !config.disabled_accounts.includes(id) ? <option value={id} key={id}>{displayName(account)}</option> : null;
            })}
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
              <td className="p-2">{log.model} / {log.upstream_model}</td><td className="p-2">{variantLabel(log.provider)}</td>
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
