//! Token 刷新与保活。
//!
//! 对照 server.py `refresh_account_token` / `ensure_fresh_token` /
//! `run_keepalive_cycle`。

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc, Mutex, OnceLock, Weak};

use crate::modules::account::{self, build_auth_headers, upsert_account};
use crate::modules::config::{
    accounts_file, http_request, load_checkin_config, norm_ts, now_ms, RunFlagGuard,
};

type RefreshLocks = HashMap<String, Weak<tokio::sync::Mutex<()>>>;
static LOCKS: OnceLock<Mutex<RefreshLocks>> = OnceLock::new();

pub fn refreshing(id: &str) -> bool {
    LOCKS.get().is_some_and(|locks| {
        locks
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|lock| lock.strong_count() > 0)
    })
}

static KEEPALIVE_RUNNING: AtomicBool = AtomicBool::new(false);

/// 刷新接口 URL：域名与路径前缀都按账号自身档位选（缺档位字段 → 国内版，零回归）。
fn refresh_url(account: &Value) -> String {
    let variant = crate::modules::account::variant_of(account);
    format!(
        "{}{}/auth/token/refresh",
        variant.api_endpoint(),
        variant.api_prefix()
    )
}

/// 构造刷新请求头：鉴权头 + 刷新会话头。
///
/// `X-Auth-Refresh-Source: plugin` 必须保留：两个档位的官方客户端刷新时都发送该头，
/// 缺失时网关会把这次刷新判定成另一个 client 来源，国际版实测返回
/// `invalid_grant: Invalid refresh token`（code 12153）。抽成纯函数是为了让单测
/// 能把这个头固定住，避免将来被顺手删掉。
fn refresh_headers(account: &Value, refresh_token: &str) -> HashMap<String, String> {
    let mut headers = build_auth_headers(account);
    headers.insert("X-Refresh-Token".to_string(), refresh_token.to_string());
    headers.insert("X-Auth-Refresh-Source".to_string(), "plugin".to_string());
    headers
}

/// 刷新单账号 token（POST /v2/plugin/auth/token/refresh），成功则落盘并返回新账号。
///
/// 刷新失败（refresh token 失效等）时给账号标记 needs_relogin，避免无限重试。
pub async fn refresh_account_token(previous: Value) -> Value {
    // 完成已经发出的刷新并落盘，即使发起方中途断开连接。
    tokio::spawn(refresh_serialized(accounts_file(), previous, |url, headers| async move {
        http_request(&url, "POST", Some(json!({})), Some(&headers)).await
    }))
    .await
    .expect("token refresh task failed")
}

async fn refresh_serialized<F>(
    path: PathBuf,
    previous: Value,
    send: impl FnOnce(String, HashMap<String, String>) -> F,
) -> Value
where
    F: std::future::Future<Output = Value>,
{
    let Some(id) = previous["id"].as_str() else {
        return previous;
    };
    let lock = {
        let mut locks = LOCKS.get_or_init(Mutex::default).lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let entry = locks.entry(id.to_string()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            *entry = Arc::downgrade(&lock);
            lock
        })
    };
    let _guard = lock.lock().await;
    let Some(current) = account::load_accounts_at(&path)
        .into_iter()
        .find(|entry| entry["id"].as_str() == Some(id))
    else {
        let mut removed = previous;
        removed["needs_relogin"] = json!(true);
        removed["needs_relogin_reason"] = json!("账号已删除");
        return removed;
    };
    if current["id"] != previous["id"]
        || !account::same_credentials(&previous, &current)
        || (current["needs_relogin"] == true && previous["needs_relogin"] != true)
    {
        return current;
    }
    let updated = refresh_tokens(current.clone(), send).await;
    match account::save_refresh(&path, &current, &updated) {
        Ok(Some(saved)) => {
            if cfg!(windows) && current["access_token"] != saved["access_token"] {
                let _ = crate::modules::codebuddy_cli::sync_windows_env_for_account(
                    &saved,
                    current["access_token"].as_str(),
                );
            }
            saved
        }
        _ => {
            let mut unavailable = current;
            unavailable["needs_relogin"] = json!(true);
            unavailable["needs_relogin_reason"] = json!("刷新结果无法保存，或账号已删除");
            unavailable
        }
    }
}

fn access_expiry(account: &Value) -> Option<i64> {
    norm_ts(account.get("expiresAt")).or_else(|| {
        let token = account["access_token"].as_str()?;
        let mut parts = token.split('.');
        parts.next()?;
        let claims = URL_SAFE_NO_PAD.decode(parts.next()?).ok()?;
        parts.next()?;
        let claims: Value = serde_json::from_slice(&claims).ok()?;
        claims["exp"].as_i64()?.checked_mul(1000)
    })
}

pub fn expires_soon(account: &Value, within_ms: i64) -> bool {
    access_expiry(account).is_some_and(|expiry| expiry <= now_ms() + within_ms)
}

async fn refresh_tokens<F>(
    mut account: Value,
    send: impl FnOnce(String, HashMap<String, String>) -> F,
) -> Value
where
    F: std::future::Future<Output = Value>,
{
    let rt = account
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_default();
    if rt.is_empty() {
        account["needs_relogin"] = json!(true);
        account["needs_relogin_reason"] = json!("缺少 refresh token，无法刷新，需重新登录");
        return account;
    }

    let headers = refresh_headers(&account, &rt);
    // 刷新必须走账号自身档位的域名：把国际版 token 打到国内网关等于登录失效。
    let url = refresh_url(&account);
    let resp = send(url, headers).await;
    let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if matches!(code, -1 | 429 | 500..=599) {
        return account;
    }
    if code != 0 && code != 200 {
        account["needs_relogin"] = json!(true);
        account["needs_relogin_reason"] = json!(format!("WorkBuddy 拒绝刷新凭据（code={code}）"));
        return account;
    }

    let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
    let new_at = data
        .get("accessToken")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("access_token").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    let Some(new_at) = new_at else {
        account["needs_relogin"] = json!(true);
        account["needs_relogin_reason"] = json!("刷新响应缺少 accessToken");
        return account;
    };

    account["access_token"] = json!(new_at);
    if let Some(new_rt) = data
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("refresh_token").and_then(|v| v.as_str()))
    {
        account["refresh_token"] = json!(new_rt);
    }
    // 官方接口只返回相对 expiresIn（秒），需换算为绝对时间戳
    let new_exp = norm_ts(data.get("expiresAt").or_else(|| data.get("expires_at")));
    let new_exp = match new_exp {
        Some(v) => Some(v),
        None => data
            .get("expiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now_ms() + e * 1000),
    };
    account["expiresAt"] = json!(new_exp);
    account["expiresAt"] = json!(access_expiry(&account));
    let fallback_rt_exp = norm_ts(
        account
            .get("auth_raw")
            .and_then(|a| a.get("refreshExpiresAt")),
    );
    let mut new_rt_exp = norm_ts(
        data.get("refreshExpiresAt")
            .or_else(|| data.get("refresh_expires_at")),
    );
    if new_rt_exp.is_none() {
        new_rt_exp = fallback_rt_exp;
    }
    let new_rt_exp = match new_rt_exp {
        Some(v) => Some(v),
        None => data
            .get("refreshExpiresIn")
            .and_then(|v| v.as_i64())
            .map(|e| now_ms() + e * 1000),
    };
    if let Some(v) = new_rt_exp {
        account["refreshExpiresAt"] = json!(v);
    }
    account["refreshedAt"] = json!(now_ms());
    let map = account.as_object_mut().unwrap();
    map.remove("needs_relogin");
    map.remove("needs_relogin_reason");
    account
}

/// 惰性刷新：expiresAt 缺失或剩余 < lazy_refresh_hours 则刷新。返回最新账号。
pub async fn ensure_fresh_token(mut account: Value, cfg: &Value) -> Value {
    let lazy_h = cfg
        .get("lazy_refresh_hours")
        .and_then(|v| v.as_i64())
        .unwrap_or(24);
    let exp = access_expiry(&account);
    let stale = match exp {
        Some(e) => now_ms() >= e || e - now_ms() < lazy_h * 3600 * 1000,
        None => true,
    };
    let has_rt = !account
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty();
    if stale && has_rt {
        account = refresh_account_token(account).await;
    }
    account
}

/// 保活检查：每天由后台循环调用一次，默认（keepalive_days <= 0）无条件刷新
/// 全部带 refresh token 的账号；keepalive_days > 0 时仅刷新剩余不足该天数的账号。
///
/// 高频保活是为了避免官方服务端清理闲置的 refresh 会话——曾出现闲置数天后
/// 刷新返回 12153 invalid_grant（Session doesn't have required client）导致
/// 账号被迫重新登录。
pub async fn run_keepalive_cycle() -> Value {
    run_keepalive_for(account::load_accounts()).await
}

pub async fn run_keepalive_for(accounts: Vec<Value>) -> Value {
    let Some(_guard) = RunFlagGuard::try_acquire(&KEEPALIVE_RUNNING) else {
        return json!({"skipped": "already_running"});
    };
    let cfg = load_checkin_config();
    let keep_days = cfg
        .get("keepalive_days")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let total = accounts.len();
    let mut results: Vec<Value> = Vec::new();
    for mut acc in accounts {
        let exp = acc.get("expiresAt").and_then(|v| v.as_i64());
        let stale = keep_days <= 0
            || match exp {
                Some(e) => now_ms() >= e || e - now_ms() < keep_days * 24 * 3600 * 1000,
                None => true,
            };
        if !stale {
            continue;
        }
        if acc
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            acc["needs_relogin"] = json!(true);
            acc["needs_relogin_reason"] = json!("缺少 refresh token，无法保活，需重新登录");
            let _ = upsert_account(&acc);
            results.push(json!({
                "email": crate::modules::account::account_display_name(&acc),
                "status": "missing_rt",
            }));
            continue;
        }
        let fresh = refresh_account_token(acc).await;
        let failed = fresh.get("needs_relogin").and_then(|v| v.as_bool()) == Some(true);
        results.push(json!({
            "email": crate::modules::account::account_display_name(&fresh),
            "status": if failed { "failed" } else { "ok" },
            "error": if failed {
                fresh.get("needs_relogin_reason").and_then(|v| v.as_str()).map(|s| s.to_string())
            } else {
                None
            },
        }));
    }
    json!({"checked": total, "refreshed": results})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_account_refreshes_only_once_and_keeps_edits() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("accounts.json");
        let account = json!({
            "id": "refresh-fixture", "access_token": "old", "refresh_token": "old-rt",
            "expiresAt": now_ms() - 60_000, "note": "initial"
        });
        crate::modules::config::atomic_write(&path, &json!([account]).to_string()).unwrap();
        assert!(expires_soon(&account, 0));
        let sent = AtomicUsize::new(0);
        let path_ref = &path;
        let account_ref = &account;
        let sent_ref = &sent;
        let refresh = |_, headers: HashMap<String, String>| async move {
            assert_eq!(headers["X-Refresh-Token"], "old-rt");
            sent_ref.fetch_add(1, Ordering::Relaxed);
            assert!(refreshing("refresh-fixture"));
            let mut latest = account_ref.clone();
            latest["note"] = json!("edited while refreshing");
            crate::modules::config::atomic_write(path_ref, &json!([latest]).to_string()).unwrap();
            tokio::task::yield_now().await;
            json!({"code": 0, "data": {"accessToken": "new", "refreshToken": "new-rt", "expiresIn": 3600}})
        };
        let (first, second) = tokio::join!(
            refresh_serialized(path.clone(), account.clone(), refresh),
            refresh_serialized(path.clone(), account.clone(), refresh),
        );
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert_eq!(first, second);
        assert_eq!(first["access_token"], "new");
        assert_eq!(first["note"], "edited while refreshing");
        assert!(!expires_soon(&first, 0));
        assert!(!refreshing("refresh-fixture"));
    }

    #[test]
    fn refresh_url_follows_account_variant() {
        // 旧账号（无档位字段）→ 国内版，与改造前逐字一致。
        assert_eq!(
            refresh_url(&json!({"uid": "u-1"})),
            format!(
                "{}/v2/plugin/auth/token/refresh",
                crate::modules::variant::WbVariant::Cn.api_endpoint()
            )
        );
        assert_eq!(
            refresh_url(&json!({"uid": "u-1", "access_token": "t"})),
            "https://www.codebuddy.cn/v2/plugin/auth/token/refresh"
        );
        // 国际版账号 → 国际版域名。
        assert_eq!(
            refresh_url(&json!({"uid": "u-2", "variant": "ai"})),
            format!(
                "{}/v2/plugin/auth/token/refresh",
                crate::modules::variant::WbVariant::Ai.api_endpoint()
            )
        );
        assert_ne!(
            refresh_url(&json!({"variant": "ai"})),
            refresh_url(&json!({"variant": "cn"}))
        );
    }

    /// AC11：刷新请求头必须带 `X-Auth-Refresh-Source: plugin`，两个档位都覆盖。
    ///
    /// 断言为 `Some("plugin")`：头被删掉时为 `None`，用例立即失败，不会被写成恒真。
    #[test]
    fn refresh_headers_always_declare_plugin_refresh_source() {
        let cases = [
            // 国内版：旧账号（无档位字段）与显式档位各一例。
            json!({"uid": "u-cn", "access_token": "at", "refresh_token": "rt"}),
            json!({"uid": "u-cn", "access_token": "at", "variant": "cn"}),
            // 国际版：D1 的失败现场。
            json!({"uid": "u-ai", "access_token": "at", "variant": "ai"}),
        ];
        for account in cases {
            let headers = refresh_headers(&account, "rt-value");
            assert_eq!(
                headers.get("X-Auth-Refresh-Source").map(String::as_str),
                Some("plugin"),
                "刷新请求头缺少 X-Auth-Refresh-Source: plugin（{account}）"
            );
            // 刷新会话头不能被这次改动挤掉。
            assert_eq!(
                headers.get("X-Refresh-Token").map(String::as_str),
                Some("rt-value")
            );
            // 刷新不带 platform 查询参数/头：官方刷新同样不带（research §2 已推翻旧假设）。
            assert!(!headers.contains_key("platform"));
        }
    }
}
