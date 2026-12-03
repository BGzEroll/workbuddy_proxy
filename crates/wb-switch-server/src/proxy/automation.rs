use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::future::join_all;
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use wb_switch_core::modules::{account, checkin, config, credits, refresh};

use super::{discovery, scheduler, AccountObservation, Proxy};

pub(super) type CreditSlot = Arc<AsyncMutex<Option<(Instant, Value, Value)>>>;

pub(super) fn spawn(proxy: Proxy) -> [JoinHandle<()>; 3] {
    let sign_in = Arc::new(Notify::new());
    let checkins = tokio::spawn(run_checkins(proxy.clone(), sign_in.clone()));
    let keepalive = tokio::spawn(run_keepalive(proxy.clone()));
    let accounts = tokio::spawn(run_account_updates(
        proxy,
        sign_in,
        &account::LOGIN_CHANGED,
        fetch_upstream_credit,
    ));
    [checkins, keepalive, accounts]
}

async fn run_checkins(proxy: Proxy, wake: Arc<Notify>) {
    if let Err(error) = config::compact_checkin_logs() {
        eprintln!("[签到] 历史日志整理失败: {error}");
    }
    // Startup runs immediately. Later cycles use the existing time window scheduler.
    loop {
        update_checkins(&proxy).await;
        tokio::select! {
            _ = tokio::time::sleep(checkin::next_cycle_delay()) => {},
            _ = crate::api::CHECKIN_CONFIG_CHANGED.notified() => {},
            _ = wake.notified() => {},
        }
    }
}

async fn update_checkins(proxy: &Proxy) {
    let today = checkin::date_str(None);
    let logs = config::load_checkin_logs();
    let attempted = Mutex::new(HashSet::new());
    let known = |account: &Value| {
        let Some(id) = account["id"].as_str() else {
            return false;
        };
        checkin::checked_in_on(&logs, id, &today)
            || proxy
                .observations
                .lock()
                .unwrap()
                .get(id)
                .is_some_and(|view| {
                    view.login == account["loginId"]
                        && view
                            .checkin
                            .as_ref()
                            .is_some_and(|(day, signed)| day == &today && *signed)
                })
    };
    checkin::run_checkin_cycle_for(
        |account| {
            scheduler::can_authenticate(account)
                && !known(account)
                && !account["id"].as_str().is_some_and(|id| {
                    proxy
                        .observations
                        .lock()
                        .unwrap()
                        .get(id)
                        .is_some_and(|entry| {
                            entry.login == account["loginId"]
                                && entry
                                    .checkin_error
                                    .as_ref()
                                    .is_some_and(|(at, _)| config::now_ms() - at < 300_000)
                        })
                })
        },
        |account, result| {
            if let Some(id) = account["id"].as_str() {
                attempted.lock().unwrap().insert(id.to_owned());
                record_checkin(proxy, account, &today, result);
            }
        },
    )
    .await;

    // Display status even when signing is disabled or outside the window.
    let attempted = attempted.into_inner().unwrap();
    for account in proxy.accounts() {
        if !account::variant_of(&account).supports_checkin()
            || !scheduler::can_authenticate(&account)
            || known(&account)
            || account["id"]
                .as_str()
                .is_none_or(|id| attempted.contains(id))
        {
            continue;
        }
        let observed = |entry: &AccountObservation| {
            entry.login == account["loginId"]
                && (entry.checkin.as_ref().is_some_and(|(day, _)| {
                    day == &today
                        && entry
                            .checkin_at
                            .is_some_and(|at| config::now_ms() - at < 1_800_000)
                }) || entry
                    .checkin_error
                    .as_ref()
                    .is_some_and(|(at, _)| config::now_ms() - at < 300_000))
        };
        if proxy
            .observations
            .lock()
            .unwrap()
            .get(account["id"].as_str().unwrap())
            .is_some_and(observed)
        {
            continue;
        }
        let account = refresh::ensure_fresh_token(account, &config::load_checkin_config()).await;
        let result = checkin::get_checkin_status(&account).await;
        record_checkin(proxy, &account, &today, &result);
    }
}

fn record_checkin(proxy: &Proxy, account: &Value, today: &str, result: &Value) {
    proxy.observe_account(account, |entry| match result["result"].as_str() {
        Some("already" | "success") => {
            entry.checkin = Some((today.to_owned(), true));
            entry.checkin_error = None;
        }
        _ => {
            if let Some(checked_in) = result["todayCheckedIn"].as_bool() {
                entry.checkin = Some((today.to_owned(), checked_in));
                entry.checkin_error = None;
            } else if let Some(error) = result["error"].as_str() {
                entry.checkin_error = Some((config::now_ms(), error.to_owned()));
            }
        }
    });
}

async fn run_keepalive(proxy: Proxy) {
    loop {
        let today = checkin::date_str(None);
        let cfg = config::load_checkin_config();
        let days = cfg["keepalive_days"].as_i64().unwrap_or(0);
        let accounts = proxy.accounts().into_iter().filter(|account| {
            scheduler::can_authenticate(account)
                && account::get_str(account, "refresh_token").is_some()
                && (refresh::expires_soon(account, 60 * 60 * 1000)
                    || (!maintained_today(account, &today)
                        && (days <= 0
                            || refresh::expires_soon(account, days.saturating_mul(86_400_000)))))
        });
        join_all(accounts.map(refresh::refresh_account_token)).await;
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

fn maintained_today(account: &Value, today: &str) -> bool {
    account["refreshedAt"]
        .as_i64()
        .or_else(|| account["createdAt"].as_i64())
        .is_some_and(|at| checkin::date_str(Some(at)) == today)
}

async fn run_account_updates<F: std::future::Future<Output = Value> + Send>(
    proxy: Proxy,
    checkins: Arc<Notify>,
    login_changed: &Notify,
    fetch_credit: impl Fn(Value) -> F,
) {
    let mut cataloged = HashSet::<(String, String)>::new();
    loop {
        let (minutes, discover_models) = {
            let settings = proxy.settings.lock().unwrap();
            (
                settings.credit_refresh_minutes.max(1),
                settings.discover_models,
            )
        };
        let interval = Duration::from_secs(minutes.saturating_mul(60));
        let accounts = proxy.accounts();
        let ids: HashSet<_> = accounts
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        clean_removed(&proxy, &ids);
        if discover_models {
            cataloged.retain(|(id, login)| {
                accounts.iter().any(|entry| {
                    entry["id"].as_str() == Some(id)
                        && entry["loginId"].as_str().unwrap_or_default() == login
                })
            });
        } else {
            cataloged.clear();
        }
        let work = accounts
            .iter()
            .filter(|entry| entry["id"].is_string() && scheduler::can_authenticate(entry));
        join_all(
            work.clone()
                .map(|account| query_credit(&proxy, account, interval, &fetch_credit)),
        )
        .await;
        if discover_models {
            let refresh = work
                .filter_map(|account| {
                    let key = (
                        account["id"].as_str()?.to_owned(),
                        account["loginId"].as_str().unwrap_or_default().to_owned(),
                    );
                    (!cataloged.contains(&key)).then_some((account, key))
                })
                .collect::<Vec<_>>();
            for (key, ok) in join_all(refresh.into_iter().map(|(account, key)| async {
                (key, discovery::discover(&proxy, account).await.is_ok())
            }))
            .await
            {
                if ok {
                    cataloged.insert(key);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {},
            _ = login_changed.notified() => checkins.notify_one(),
            _ = proxy.credit_schedule_changed.notified() => {},
        }
    }
}

fn clean_removed(proxy: &Proxy, ids: &HashSet<&str>) {
    proxy
        .account_runtime
        .lock()
        .unwrap()
        .retain(|id, entry| entry.active > 0 || ids.contains(id.as_str()));
    proxy
        .credit_pending
        .lock()
        .unwrap()
        .retain(|id, _| ids.contains(id.as_str()));
    proxy
        .catalogs
        .lock()
        .unwrap()
        .retain(|id, _| ids.contains(id.as_str()));
    let mut observations = proxy.observations.lock().unwrap();
    let before = observations.len();
    observations.retain(|id, _| ids.contains(id.as_str()));
    if observations.len() < before {
        proxy
            .observations_dirty
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

async fn fetch_upstream_credit(account: Value) -> Value {
    credits::get_credit_expiry(&account).await
}

async fn query_credit<F: std::future::Future<Output = Value> + Send>(
    proxy: &Proxy,
    previous: &Value,
    freshness: Duration,
    fetch_credit: impl Fn(Value) -> F,
) -> Value {
    let id = previous["id"].as_str().unwrap();
    let slot = proxy
        .credit_pending
        .lock()
        .unwrap()
        .entry(id.to_owned())
        .or_default()
        .clone();
    let mut recent = slot.lock().await;
    let Some(account) = proxy.find_account(id) else {
        return json!({"ok":false,"error":"账号不存在"});
    };
    if let Some((at, login, result)) = recent.as_ref() {
        if login == &account["loginId"] && at.elapsed() < freshness {
            return result.clone();
        }
    }
    let mut result = fetch_credit(account.clone()).await;
    let checked_at = config::now_ms();
    if result["updatedAt"].is_null() {
        result["updatedAt"] = json!(checked_at);
    }
    record_credit(proxy, &account, &result, checked_at);
    *recent = Some((Instant::now(), account["loginId"].clone(), result.clone()));
    result
}

pub(super) fn record_credit(proxy: &Proxy, account: &Value, result: &Value, checked_at: i64) {
    proxy.observe_account(account, |entry| {
        if result["ok"] == true {
            entry.credit = Some(result.clone());
            entry.credit_error = None;
        } else {
            entry.credit_error = Some((
                checked_at,
                result["error"]
                    .as_str()
                    .unwrap_or("积分查询失败")
                    .to_owned(),
            ));
            if entry.credit.is_none() {
                entry.credit = Some(result.clone());
            }
        }
    });
}

pub(super) async fn refresh_credit(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Response {
    let id = body["accountId"].as_str().unwrap_or("");
    let Some(account) = proxy.find_account(id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "账号不存在"}))).into_response();
    };
    Json(
        query_credit(
            &proxy,
            &account,
            Duration::from_secs(5),
            fetch_upstream_credit,
        )
        .await,
    )
    .into_response()
}

pub(super) async fn manual_checkin(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Response {
    let id = body["accountId"].as_str().unwrap_or("");
    let Some(account) = proxy.find_account(id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "账号不存在"}))).into_response();
    };
    let result = checkin::checkin_account(&account).await;
    record_checkin(&proxy, &account, &checkin::date_str(None), &result);
    if result["result"] == "success" {
        let slot = proxy.credit_pending.lock().unwrap().get(id).cloned();
        if let Some(slot) = slot {
            *slot.lock().await = None;
        }
        proxy.credit_schedule_changed.notify_one();
    }
    Json(result).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn login_wakes_maintenance_and_duplicate_events_share_the_credit_result() {
        let directory = tempfile::tempdir().unwrap();
        let proxy =
            Arc::new(super::super::Server::new(directory.path().into(), String::new()).unwrap());
        let wake = Arc::new(Notify::new());
        let checkins = Arc::new(Notify::new());
        let (calls, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn({
            let proxy = proxy.clone();
            let wake = wake.clone();
            let checkins = checkins.clone();
            async move {
                run_account_updates(proxy, checkins, &wake, |account: Value| {
                    calls.send(account["loginId"].clone()).unwrap();
                    std::future::ready(json!({"ok":true,"balance":20}))
                })
                .await;
            }
        });
        let accounts = directory.path().join("accounts.json");
        let save = |login| {
            super::super::write_state(
                &accounts,
                &json!([
                    {"id":"new-account", "loginId":login, "variant":"cn", "access_token":"mock"}
                ]),
            )
            .unwrap();
        };
        save("first-login");
        for _ in 0..3 {
            wake.notify_one();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("first-login"))
        );
        checkins.notified().await;

        // A repeat while the credit result is fresh does no second request.
        wake.notify_one();
        assert!(tokio::time::timeout(Duration::from_millis(50), seen.recv())
            .await
            .is_err());

        save("re-authorized");
        wake.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("re-authorized"))
        );
        task.abort();
    }

    #[test]
    fn successful_refresh_or_recent_login_avoids_extra_keepalive_after_restart() {
        let now = config::now_ms();
        let today = checkin::date_str(Some(now));
        let old = now - 2 * 86_400_000;
        assert!(maintained_today(&json!({"createdAt": now}), &today));
        assert!(maintained_today(
            &json!({"createdAt": old, "refreshedAt": now}),
            &today
        ));
        assert!(!maintained_today(&json!({"createdAt": old}), &today));
    }
}
