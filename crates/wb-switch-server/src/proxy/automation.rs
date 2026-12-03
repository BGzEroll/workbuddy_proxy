use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::{future::join_all, stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use wb_switch_core::modules::{account, checkin, config, credits, refresh, variant::WbVariant};

use super::{discovery, scheduler, AccountObservation, Proxy};

#[derive(Default)]
pub(super) struct CreditState {
    recent: AsyncMutex<Option<(Instant, Value, Value)>>,
    invalidated: AtomicBool,
}

pub(super) type CreditSlot = Arc<CreditState>;

pub(super) fn spawn(proxy: Proxy) -> [JoinHandle<()>; 4] {
    let sign_in = Arc::new(Notify::new());
    let checkins = tokio::spawn(run_checkins(proxy.clone(), sign_in.clone()));
    let keepalive = tokio::spawn(run_keepalive(proxy.clone()));
    let accounts = tokio::spawn(run_account_updates(proxy.clone(), fetch_upstream_credit));
    let login_events = tokio::spawn(async move {
        loop {
            account::LOGIN_CHANGED.notified().await;
            sign_in.notify_one();
            proxy.credit_schedule_changed.notify_one();
        }
    });
    [checkins, keepalive, accounts, login_events]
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
        (account["loginId"].is_null() && checkin::checked_in_on(&logs, id, &today))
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
    let succeeded = result["result"] == "success";
    let still_current = proxy.observe_account(account, |entry| {
        let checked_at = config::now_ms();
        let status = match result["result"].as_str() {
            Some("already" | "success") => Some(true),
            _ if result["ok"] == true => result["todayCheckedIn"].as_bool(),
            _ => None,
        };
        if let Some(checked_in) = status {
            let already_signed = entry
                .checkin
                .as_ref()
                .is_some_and(|(day, signed)| day == today && *signed);
            entry.checkin = Some((today.to_owned(), already_signed || checked_in));
            entry.checkin_at = Some(checked_at);
            entry.checkin_error = None;
            if succeeded {
                credit_slot(proxy, account["id"].as_str().unwrap())
                    .invalidated
                    .store(true, Ordering::Release);
            }
            true
        } else if let Some(error) = result["error"].as_str() {
            entry.checkin_error = Some((checked_at, error.to_owned()));
            true
        } else {
            false
        }
    });
    if succeeded && still_current {
        proxy.credit_schedule_changed.notify_one();
    }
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Maintenance {
    Credit,
    Catalog,
}

async fn run_account_updates<F: std::future::Future<Output = Value> + Send>(
    proxy: Proxy,
    fetch_credit: impl Fn(Value) -> F,
) {
    let mut running = HashSet::new();
    let mut pending = FuturesUnordered::new();
    let mut catalog_attempts = HashMap::<String, (Value, tokio::time::Instant)>::new();
    let mut interval = Duration::ZERO;
    let mut next_tick = tokio::time::Instant::now();
    loop {
        let configured =
            Duration::from_secs(proxy.settings.lock().unwrap().credit_refresh_minutes * 60);
        let now = tokio::time::Instant::now();
        if configured != interval || now >= next_tick {
            interval = configured;
            next_tick = now + interval;
        }
        let accounts = proxy.accounts();
        let ids: HashSet<_> = accounts
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        clean_removed(&proxy, &ids);
        catalog_attempts.retain(|id, _| ids.contains(id.as_str()));
        let logins: HashMap<_, _> = accounts
            .iter()
            .filter_map(|entry| Some((entry["id"].as_str()?, &entry["loginId"])))
            .collect();
        for account in accounts
            .iter()
            .filter(|entry| scheduler::can_authenticate(entry))
        {
            let Some(id) = account["id"].as_str() else {
                continue;
            };
            for job in [Maintenance::Credit, Maintenance::Catalog] {
                if job == Maintenance::Catalog
                    && catalog_attempts.get(id).is_some_and(|(login, last)| {
                        login == &account["loginId"] && last.elapsed() < interval
                    })
                {
                    continue;
                }
                let key = (id.to_owned(), job);
                if !running.insert(key.clone()) {
                    continue;
                }
                if job == Maintenance::Catalog {
                    catalog_attempts.insert(id.to_owned(), (account["loginId"].clone(), now));
                }
                let account = account.clone();
                let proxy = &proxy;
                let fetch_credit = &fetch_credit;
                pending.push(async move {
                    match job {
                        Maintenance::Credit => {
                            query_credit(proxy, &account, interval, fetch_credit).await;
                        }
                        Maintenance::Catalog => {
                            let _ = discovery::discover(proxy, &account, true).await;
                        }
                    }
                    (key, account["loginId"].clone())
                });
            }
        }
        let deadline = catalog_attempts
            .values()
            .map(|(_, last)| *last + interval)
            .filter(|due| *due > now)
            .fold(next_tick, std::cmp::min);
        let next_refresh = tokio::time::sleep_until(deadline);
        tokio::pin!(next_refresh);
        loop {
            tokio::select! {
                _ = &mut next_refresh => break,
                _ = proxy.credit_schedule_changed.notified() => break,
                Some((key, login)) = pending.next() => {
                    running.remove(&key);
                    let reauthorized = logins.get(key.0.as_str()).is_some_and(|current| **current != login);
                    let invalidated = key.1 == Maintenance::Credit && proxy.credit_pending.lock().unwrap()
                        .get(&key.0).is_some_and(|slot| slot.invalidated.load(Ordering::Acquire));
                    if reauthorized || invalidated {
                        break;
                    }
                },
            }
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
        .catalog_refresh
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
    let slot = credit_slot(proxy, id);
    let mut recent = slot.recent.lock().await;
    let Some(account) = proxy.find_account(id) else {
        return json!({"ok":false,"error":"账号不存在"});
    };
    let invalidated = slot.invalidated.swap(false, Ordering::AcqRel);
    if let Some((at, login, result)) = recent.as_ref().filter(|_| !invalidated) {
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

fn credit_slot(proxy: &Proxy, id: &str) -> CreditSlot {
    proxy
        .credit_pending
        .lock()
        .unwrap()
        .entry(id.to_owned())
        .or_default()
        .clone()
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
        true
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
    Json(result).into_response()
}

pub(super) async fn manual_checkin_all(
    State(proxy): State<Proxy>,
    body: Option<Json<Value>>,
) -> Json<Value> {
    let body = body.map_or(Value::Null, |Json(value)| value);
    let variant = body["variant"]
        .as_str()
        .map(|name| WbVariant::parse(Some(name)));
    let respect_window = body["respectWindow"] == true;
    Json(
        checkin::run_checkin_all_with(variant, respect_window, |account, result| {
            record_checkin(&proxy, account, &checkin::date_str(None), result);
        })
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn login_wakes_maintenance_and_duplicate_events_share_the_credit_result() {
        let directory = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(directory.path().into()).unwrap());
        let (calls, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn({
            let proxy = proxy.clone();
            async move {
                run_account_updates(proxy, |account: Value| {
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
            proxy.credit_schedule_changed.notify_one();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("first-login"))
        );

        // A repeat while the credit result is fresh does no second request.
        proxy.credit_schedule_changed.notify_one();
        assert!(tokio::time::timeout(Duration::from_millis(50), seen.recv())
            .await
            .is_err());

        save("re-authorized");
        proxy.credit_schedule_changed.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("re-authorized"))
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_new_account_can_refresh_while_another_accounts_request_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(dir.path().to_owned()).unwrap());
        let path = dir.path().join("accounts.json");
        let stalled = json!({"id":"stalled","access_token":"mock"});
        super::super::write_state(&path, &json!([stalled])).unwrap();
        let (calls, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_account_updates(proxy.clone(), move |account: Value| {
            let calls = calls.clone();
            async move {
                calls.send(account["id"].clone()).unwrap();
                if account["id"] == "stalled" {
                    std::future::pending::<()>().await;
                }
                json!({"ok":true})
            }
        }));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("stalled"))
        );
        super::super::write_state(&path, &json!([stalled, {"id":"new","access_token":"mock"}]))
            .unwrap();
        proxy.credit_schedule_changed.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("new"))
        );
        task.abort();
    }

    #[tokio::test]
    async fn checkin_results_update_timestamps_and_an_award_refreshes_only_that_account() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(dir.path().to_owned()).unwrap());
        let accounts = json!([
            {"id":"signed", "loginId":"session", "access_token":"mock"},
            {"id":"other", "loginId":"other-session", "access_token":"mock"},
        ]);
        super::super::write_state(&dir.path().join("accounts.json"), &accounts).unwrap();
        let account = &accounts[0];
        let today = checkin::date_str(None);
        record_checkin(
            &proxy,
            account,
            &today,
            &json!({"ok":true,"todayCheckedIn":false}),
        );
        let checked_at = proxy.observations.lock().unwrap()["signed"]
            .checkin_at
            .unwrap();
        record_checkin(
            &proxy,
            account,
            &today,
            &json!({"ok":false,"todayCheckedIn":true,"error":"offline"}),
        );
        {
            let states = proxy.observations.lock().unwrap();
            assert_eq!(states["signed"].checkin, Some((today.clone(), false)));
            assert_eq!(states["signed"].checkin_at, Some(checked_at));
            assert_eq!(
                states["signed"].checkin_error.as_ref().unwrap().1,
                "offline"
            );
        }
        let (calls, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_account_updates(proxy.clone(), move |account: Value| {
            calls.send(account["id"].clone()).unwrap();
            std::future::ready(json!({"ok":true,"balance":20}))
        }));
        assert!(tokio::time::timeout(Duration::from_secs(2), async {
            seen.recv().await.unwrap();
            seen.recv().await.unwrap();
        })
        .await
        .is_ok());
        record_checkin(&proxy, account, &today, &json!({"result":"success"}));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen.recv())
                .await
                .unwrap(),
            Some(json!("signed"))
        );
        assert!(tokio::time::timeout(Duration::from_millis(40), seen.recv())
            .await
            .is_err());
        record_checkin(
            &proxy,
            account,
            &today,
            &json!({"ok":true,"todayCheckedIn":false}),
        );
        record_checkin(&proxy, account, &today, &json!({"result":"already"}));
        assert!(tokio::time::timeout(Duration::from_millis(40), seen.recv())
            .await
            .is_err());
        task.abort();
        let _ = task.await;
        proxy.flush().await;
        let restarted = super::super::Server::new(dir.path().to_owned()).unwrap();
        let states = restarted.observations.lock().unwrap();
        assert_eq!(states["signed"].checkin, Some((today, true)));
        assert!(states["signed"].checkin_at.unwrap() >= checked_at);
        assert!(states["signed"].checkin_error.is_none());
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
