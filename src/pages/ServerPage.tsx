import { useEffect, useState, type FormEvent } from "react";
import { toast } from "sonner";
import { AccountCard } from "@/components/account-card";
import { AccountInfoDialog } from "@/components/account-info-dialog";
import { ExportAccountsDialog } from "@/components/export-accounts-dialog";
import { ImportAccountsDialog } from "@/components/import-accounts-dialog";
import { OAuthLoginDialog } from "@/components/oauth-login-dialog";
import { AppIconMark } from "@/components/product-marks";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { asError, refreshAccountToken } from "@/lib/api";
import { displayName } from "@/lib/account-display";
import { accountVariant, variantLabel } from "@/lib/variant";
import type { AccountMeta, WbVariant } from "@/lib/types";
import CreditStatsPage from "@/pages/CreditStatsPage";
import { useAccountsStore } from "@/stores/accounts";

type Provider = WbVariant | "mock";
type Model = {
  id: string;
  upstream_model: string;
  provider: Provider;
  account_id: string;
  enabled: boolean;
  source: string;
  context_length?: number;
  max_output_tokens?: number;
  tools?: boolean;
  reasoning?: boolean;
  multimodal?: boolean;
};
type GatewaySettings = { models: Model[]; disabled_accounts: string[] };
type RequestLog = {
  at: number; id: string; model: string; upstream_model: string; provider: Provider;
  status: number; input_tokens?: number; output_tokens?: number; cached_tokens?: number;
  first_token_ms?: number; elapsed_ms: number; error?: string;
};
type GatewayStatus = {
  uptime_seconds: number; max_concurrency: number; account_concurrency: number;
  timeout_seconds: number; concurrency: number; available_accounts: number;
  available_models: number; requests: number; successes: number; recent: RequestLog[];
  mock_enabled: boolean; account_status: Record<string, string>;
};

const statusNames: Record<string, string> = {
  ready: "正常", needs_login: "需重新登录", refreshing: "正在刷新 Token", disabled: "已禁用",
  insufficient_quota: "余额不足", rate_limited: "限流", upstream_error: "上游异常",
};

function providerLabel(provider: Provider) {
  return provider === "mock" ? "Mock" : variantLabel(provider);
}

class AdminError extends Error {
  constructor(readonly status: number, message: string) { super(message); }
}

async function admin<T>(path: string, body?: unknown): Promise<T> {
  const response = await fetch(`/api/gateway/${path}`, body === undefined ? undefined : {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  const data = await response.json();
  if (!response.ok) {
    throw new AdminError(response.status, data.error?.message ?? data.error ?? `HTTP ${response.status}`);
  }
  return data as T;
}

export default function ServerPage() {
  const [status, setStatus] = useState<GatewayStatus>();
  const [config, setConfig] = useState<GatewaySettings>();
  const [locked, setLocked] = useState(false);
  const [error, setError] = useState("");
  const [page, setPage] = useState<"accounts" | "gateway" | "credits">("accounts");
  const [password, setPassword] = useState("");
  const reconcile = useAccountsStore((s) => s.reconcileAccounts);

  useEffect(() => {
    let active = true;
    function update() {
      void admin<GatewayStatus>("status").then((value) => {
        if (active) { setStatus(value); setLocked(false); }
      }).catch((cause) => {
        if (!active) return;
        if (cause instanceof AdminError && cause.status === 401) {
          setStatus(undefined); setLocked(true);
        } else setError(asError(cause));
      });
    }
    update();
    const timer = window.setInterval(update, 5000);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  useEffect(() => {
    if (!status || config) return;
    void Promise.all([admin<GatewaySettings>("settings"), reconcile()])
      .then(([settings]) => setConfig(settings)).catch((cause) => setError(asError(cause)));
  }, [status, config, reconcile]);

  async function login(event: FormEvent) {
    event.preventDefault();
    setError("");
    try {
      await admin("login", { password });
      setPassword("");
      setStatus(await admin("status"));
      setLocked(false);
    } catch (cause) { setError(asError(cause)); }
  }

  async function save(settings: GatewaySettings) {
    await admin("settings", settings);
    setConfig(settings);
    setStatus(await admin("status"));
  }

  async function logout() {
    try {
      await admin("logout", {});
      setStatus(undefined);
      setConfig(undefined);
      useAccountsStore.setState({ accounts: [], creditMap: {}, creditUpdatedAtMap: {} });
      setLocked(true);
    } catch (cause) { setError(asError(cause)); }
  }

  if (locked) return (
    <main className="mx-auto grid min-h-screen max-w-sm content-center px-6">
      <form className="space-y-4 rounded-2xl border bg-card p-6" onSubmit={(event) => void login(event)}>
        <AppIconMark size={40} />
        <h1 className="text-lg font-semibold">WorkBuddy Gateway</h1>
        <label className="block space-y-2 text-sm">
          管理员密码
          <Input type="password" autoComplete="current-password" required value={password} onChange={(event) => setPassword(event.target.value)} />
        </label>
        {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
        <Button className="w-full">登录</Button>
      </form>
    </main>
  );
  if (!status || !config) return <main className="p-6" role="status">{error || "正在连接网关…"}</main>;

  return (
    <div className="min-h-screen bg-background">
      <header className="border-b bg-card">
        <div className="mx-auto flex max-w-7xl flex-wrap items-center gap-2 px-5 py-3">
          <AppIconMark size={32} />
          <h1 className="mr-3 font-semibold">WorkBuddy Gateway</h1>
          <nav aria-label="主导航" className="flex flex-wrap gap-1">
            <Button variant={page === "accounts" ? "secondary" : "ghost"} onClick={() => setPage("accounts")}>账号管理</Button>
            <Button variant={page === "gateway" ? "secondary" : "ghost"} onClick={() => setPage("gateway")}>网关与模型</Button>
            <Button variant={page === "credits" ? "secondary" : "ghost"} onClick={() => setPage("credits")}>积分统计</Button>
          </nav>
          <Button className="ml-auto" variant="ghost" onClick={() => void logout()}>退出</Button>
        </div>
      </header>
      <main className="mx-auto max-w-7xl p-5">
        {error && <p role="alert" className="mb-4 text-sm text-destructive">{error}</p>}
        {page === "accounts" && <ServerAccounts status={status} config={config} save={save} />}
        {page === "gateway" && <GatewayPanel status={status} config={config} save={save} />}
        {page === "credits" && <CreditStatsPage />}
      </main>
    </div>
  );
}

type PanelProps = { status: GatewayStatus; config: GatewaySettings; save: (settings: GatewaySettings) => Promise<void> };

const serverTools = { workbuddy: false, codebuddyCli: false, codebuddyIde: false, vscodeExt: false, jetbrains: false };

function ServerAccounts({ status, config, save }: PanelProps) {
  const accounts = useAccountsStore((s) => s.accounts);
  const store = useAccountsStore.getState();
  const credits = useAccountsStore((s) => s.creditMap);
  const loading = useAccountsStore((s) => s.creditLoadingMap);
  const [variant, setVariant] = useState<WbVariant>("cn");
  const [dialog, setDialog] = useState<"login" | "import" | "export">();
  const [info, setInfo] = useState<AccountMeta | null>(null);
  const visible = accounts.filter((account) => accountVariant(account) === variant);
  const run = (work: Promise<unknown>) => void work.catch((error) => toast.error(asError(error)));

  async function refreshToken(account: AccountMeta) {
    const updated = await refreshAccountToken(account.id);
    await store.reconcileAccounts();
    if (updated.needsRelogin) toast.error("Token 刷新失败，请重新登录");
    else if (account.refreshedAt === updated.refreshedAt) toast.error("上游暂未返回新 Token");
    else toast.success("Token 已刷新");
  }

  function toggleAccount(id: string) {
    const disabled = config.disabled_accounts.includes(id);
    return save({ ...config, disabled_accounts: disabled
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
        <Button variant="outline" disabled={!visible.length} onClick={() => run(store.refreshCredits(visible.map(({ id }) => id)))}>查询积分和到期时间</Button>
      </div>
      {visible.length === 0 && <p className="rounded-xl border bg-card p-5 text-sm text-muted-foreground">当前档位还没有账号。请先登录或导入账号备份。</p>}
      <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
        {visible.map((account) => {
          const accountStatus = status.account_status[account.id] ?? "ready";
          return <div key={account.id} className="space-y-1">
            <AccountCard account={account} credit={credits[account.id]} creditLoading={loading[account.id]}
              enabledTools={serverTools} featuresDisabled={false}
              onRefresh={() => run(refreshToken(account))}
              onShowInfo={setInfo}
              onDelete={() => {
                if (window.confirm(`删除账号 ${displayName(account)}？`)) run(store.deleteAccount(account.id));
              }} />
            <div className="flex items-center justify-between px-2 text-sm">
              <span>{statusNames[accountStatus] ?? accountStatus}</span>
              <Button size="sm" variant="ghost" onClick={() => run(toggleAccount(account.id))}>
                {config.disabled_accounts.includes(account.id) ? "启用推理" : "禁用推理"}
              </Button>
            </div>
          </div>;
        })}
      </div>
      <OAuthLoginDialog open={dialog === "login"} onOpenChange={(open) => { if (!open) setDialog(undefined); }} variant={variant} />
      <ImportAccountsDialog open={dialog === "import"} onOpenChange={(open) => { if (!open) setDialog(undefined); }}
        onImported={() => run(store.reconcileAccounts())} variant={variant} />
      <ExportAccountsDialog open={dialog === "export"} onOpenChange={(open) => { if (!open) setDialog(undefined); }} accounts={visible} />
      <AccountInfoDialog open={info !== null} onOpenChange={(open) => { if (!open) setInfo(null); }}
        account={info} onSaved={() => run(store.reconcileAccounts())} />
    </section>
  );
}

function GatewayPanel({ status, config, save }: PanelProps) {
  const accounts = useAccountsStore((s) => s.accounts);
  const [draft, setDraft] = useState<Model>();
  const [index, setIndex] = useState<number>();
  const [saving, setSaving] = useState(false);
  const [testModel, setTestModel] = useState("");
  const [prompt, setPrompt] = useState("");
  const [output, setOutput] = useState("");
  const [testing, setTesting] = useState(false);

  async function persist(models: Model[]) {
    setSaving(true);
    try { await save({ ...config, models }); setDraft(undefined); }
    catch (error) { toast.error(asError(error)); }
    finally { setSaving(false); }
  }

  async function test(event: FormEvent) {
    event.preventDefault();
    setOutput("");
    setTesting(true);
    try {
      const result = await admin("test", { model: testModel, messages: [{ role: "user", content: prompt }] });
      setOutput(JSON.stringify(result, null, 2));
    } catch (error) { setOutput(asError(error)); }
    finally { setTesting(false); }
  }

  return (
    <div className="space-y-6">
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">网关运行中{status.mock_enabled ? " · Mock" : ""}</h2>
        <p className="text-sm">已运行 {status.uptime_seconds} 秒 · 可用账号 {status.available_accounts} · 可用模型 {status.available_models} · 并发 {status.concurrency}/{status.max_concurrency} · 请求 {status.requests} · 成功率 {status.requests ? Math.round(100 * status.successes / status.requests) + "%" : "—"}</p>
        <dl className="grid gap-2 text-sm">
          <div><dt className="inline font-medium">Base URL </dt><dd className="inline"><code>{location.origin}/v1</code></dd></div>
          <div><dt className="inline font-medium">Gateway API Key </dt><dd className="inline">使用部署环境中的 <code>WB_GATEWAY_KEY</code></dd></div>
          <div><dt className="inline font-medium">请求超时 </dt><dd className="inline">{status.timeout_seconds} 秒 · 单账号并发 {status.account_concurrency} · 通过环境变量修改</dd></div>
          <div><dt className="inline font-medium">Sub2API </dt><dd className="inline">添加 OpenAI / API Key 账号，同 Docker 网络内使用 <code>http://workbuddy-gateway:8080/v1</code>，填入 Gateway API Key 和下面的对外模型 ID。</dd></div>
        </dl>
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <div className="flex items-center justify-between">
          <h2 className="font-semibold">模型配置</h2>
          <Button variant="outline" onClick={() => {
            setIndex(undefined);
            setDraft({ id: "", upstream_model: "", provider: status.mock_enabled ? "mock" : "cn", account_id: "", enabled: false, source: "" });
          }}>添加模型</Button>
        </div>
        {config.models.map((model, item) => <div key={model.id} className="flex flex-wrap items-center justify-between gap-2 border-t pt-3 text-sm">
          <div className="min-w-0 break-all"><code>{model.id}</code> → <code>{model.upstream_model}</code> · {providerLabel(model.provider)} · {model.enabled ? "已启用" : "已禁用"}</div>
          <div className="flex gap-1">
            <Button variant="ghost" size="sm" onClick={() => { setIndex(item); setDraft(model); }}>编辑</Button>
            <Button variant="ghost" size="sm" disabled={saving} onClick={() => void persist(config.models.filter((_, i) => i !== item))}>删除</Button>
          </div>
        </div>)}
        {draft && <form className="grid gap-3 border-t pt-4 sm:grid-cols-2" onSubmit={(event) => {
          event.preventDefault();
          void persist(index === undefined ? [...config.models, draft] : config.models.map((model, i) => i === index ? draft : model));
        }}>
          <label className="space-y-1 text-sm">对外模型 ID / 别名<Input required value={draft.id} onChange={(event) => setDraft({ ...draft, id: event.target.value })} /></label>
          <label className="space-y-1 text-sm">上游模型 ID<Input required value={draft.upstream_model} onChange={(event) => setDraft({ ...draft, upstream_model: event.target.value })} /></label>
          <label className="space-y-1 text-sm">Provider
            <select className="block h-9 w-full rounded-md border bg-background px-2" value={draft.provider} onChange={(event) => setDraft({ ...draft, provider: event.target.value as Provider, account_id: "" })}>
              <option value="cn">国内版</option><option value="ai">国际版</option>{status.mock_enabled && <option value="mock">Mock</option>}
            </select>
          </label>
          {draft.provider !== "mock" && <label className="space-y-1 text-sm">绑定账号
            <select className="block h-9 w-full rounded-md border bg-background px-2" value={draft.account_id} onChange={(event) => setDraft({ ...draft, account_id: event.target.value })}>
              <option value="">选择账号</option>
              {accounts.filter((account) => accountVariant(account) === draft.provider).map((account) => <option key={account.id} value={account.id}>{displayName(account)}</option>)}
            </select>
          </label>}
          <label className="space-y-1 text-sm">模型来源<Input required value={draft.source} onChange={(event) => setDraft({ ...draft, source: event.target.value })} /></label>
          <label className="space-y-1 text-sm">上下文长度<Input type="number" min={1} value={draft.context_length ?? ""} onChange={(event) => setDraft({ ...draft, context_length: Number(event.target.value) || undefined })} /></label>
          <label className="space-y-1 text-sm">最大输出 Token<Input type="number" min={1} value={draft.max_output_tokens ?? ""} onChange={(event) => setDraft({ ...draft, max_output_tokens: Number(event.target.value) || undefined })} /></label>
          <div className="flex items-center gap-2">
            <label className="flex items-center gap-1.5 text-sm"><input type="checkbox" checked={draft.enabled} onChange={(event) => setDraft({ ...draft, enabled: event.target.checked })} />启用</label>
            <Button disabled={saving}>保存</Button>
            <Button type="button" variant="ghost" onClick={() => setDraft(undefined)}>取消</Button>
          </div>
        </form>}
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">模型调用测试</h2>
        <form className="flex flex-wrap gap-2" onSubmit={(event) => void test(event)}>
          <select aria-label="测试模型" className="rounded-md border bg-background px-2 text-sm" required value={testModel} onChange={(event) => setTestModel(event.target.value)}>
            <option value="">选择模型</option>
            {config.models.filter((model) => model.enabled).map((model) => <option key={model.id}>{model.id}</option>)}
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
            <thead><tr>{["时间", "请求 ID", "模型 / 上游", "Provider", "HTTP", "输入 / 输出 / 缓存", "首 Token / 总耗时", "错误"].map((label) => <th className="p-2" key={label}>{label}</th>)}</tr></thead>
            <tbody>{status.recent.map((log) => <tr className="border-t" key={log.id}>
              <td className="p-2">{new Date(log.at).toLocaleString()}</td><td title={log.id} className="p-2 font-mono">{log.id.slice(0, 8)}</td>
              <td className="p-2">{log.model} / {log.upstream_model}</td><td className="p-2">{providerLabel(log.provider)}</td>
              <td className="p-2">{log.status}</td><td className="p-2">{log.input_tokens ?? "—"} / {log.output_tokens ?? "—"} / {log.cached_tokens ?? "—"}</td>
              <td className="p-2">{log.first_token_ms ?? "—"} / {log.elapsed_ms} ms</td><td className="p-2">{log.error ?? "—"}</td>
            </tr>)}</tbody>
          </table>
        </div>}
      </section>
    </div>
  );
}
