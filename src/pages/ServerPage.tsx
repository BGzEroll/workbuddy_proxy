import { useCallback, useEffect, useState, type FormEvent } from "react";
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
type ProxySettings = { models: Model[]; disabled_accounts: string[] };
type RequestLog = {
  at: number; id: string; model: string; upstream_model: string; provider: Provider;
  account_id?: string;
  status: number; input_tokens?: number; output_tokens?: number; cached_tokens?: number;
  first_token_ms?: number; elapsed_ms: number; error?: string;
};
type AccountStatus = {
  state: string; active: number; credit?: CreditExpiry; today_checked_in?: boolean;
};
type ProxyStatus = {
  uptime_seconds: number; key_required: boolean; active_requests: number;
  model_ids: string[]; requests: number; recent: RequestLog[];
  accounts: AccountMeta[]; account_status: Record<string, AccountStatus>;
  checkin_excluded: string[];
};

const statusNames: Record<string, string> = {
  ready: "正常", running: "推理中", needs_login: "需重新登录", refreshing: "正在刷新 Token",
  disabled: "已禁用推理", insufficient_quota: "余额不足", rate_limited: "上次请求限流",
  upstream_error: "上次请求失败",
};

async function proxy<T>(path: string, body?: unknown): Promise<T> {
  const response = await fetch(`/api/proxy/${path}`, body === undefined ? undefined : {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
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

  const refreshStatus = useCallback(async () => {
    const value = await proxy<ProxyStatus>("status");
    setStatus(value);
    useAccountsStore.setState({ accounts: value.accounts });
    setError("");
  }, []);

  useEffect(() => {
    document.title = "WorkBuddy Proxy";
  }, []);

  useEffect(() => {
    const update = () => void refreshStatus().catch((cause) => setError(asError(cause)));
    update();
    const timer = window.setInterval(update, 5000);
    return () => window.clearInterval(timer);
  }, [refreshStatus]);

  useEffect(() => {
    void proxy<ProxySettings>("settings").then(setConfig).catch((cause) => setError(asError(cause)));
  }, []);

  async function save(settings: ProxySettings) {
    await proxy("settings", settings);
    setConfig(settings);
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
        {page === "automation" && <AutoCheckinCard serverMode />}
      </main>
    </div>
  );
}

type PanelProps = {
  status: ProxyStatus;
  config: ProxySettings;
  save: (settings: ProxySettings) => Promise<void>;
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
      await store.refreshCredits([account.id]);
    } else if (result.result === "already") {
      toast.info("今日已签到");
    } else {
      toast.error(result.error ?? "该账号暂无法签到");
    }
    await refreshStatus();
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

function ModelPanel({ status, config, save, refreshStatus }: PanelProps) {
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
      const result = await proxy("test", { model: testModel, messages: [{ role: "user", content: prompt }] });
      setOutput(JSON.stringify(result, null, 2));
      await refreshStatus();
    } catch (error) { setOutput(asError(error)); }
    finally { setTesting(false); }
  }

  return (
    <div className="space-y-6">
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <h2 className="font-semibold">代理运行中</h2>
        <p className="text-sm">已运行 {status.uptime_seconds} 秒 · 当前请求 {status.active_requests} · 共 {status.requests} 次 · 可用模型 {status.model_ids.length}</p>
        <dl className="grid gap-2 text-sm">
          <div><dt className="inline font-medium">Base URL </dt><dd className="inline"><code>{location.origin}/v1</code></dd></div>
          <div><dt className="inline font-medium">API Key </dt><dd className="inline">{status.key_required ? "使用 WB_GATEWAY_KEY 的值" : "可留空"}</dd></div>
        </dl>
      </section>
      <section className="space-y-3 rounded-xl border bg-card p-5">
        <div className="flex items-center justify-between">
          <h2 className="font-semibold">模型配置</h2>
          <Button variant="outline" onClick={() => {
            setIndex(undefined);
            setDraft({ id: "", upstream_model: "", provider: "cn", account_ids: [], enabled: true, source: "" });
          }}>添加模型</Button>
        </div>
        {config.models.map((model, item) => <div key={model.id} className="flex flex-wrap items-center justify-between gap-2 border-t pt-3 text-sm">
          <div className="min-w-0 break-all"><code>{model.id}</code> → <code>{model.upstream_model}</code> · {variantLabel(model.provider)} · {model.enabled ? "已启用" : "已禁用"}</div>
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
          <select aria-label="测试模型" className="rounded-md border bg-background px-2 text-sm" required value={testModel} onChange={(event) => setTestModel(event.target.value)}>
            <option value="">选择模型</option>
            {status.model_ids.map((id) => <option key={id}>{id}</option>)}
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
