use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, State},
    http::StatusCode,
};
use futures_util::{future::join_all, stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use wb_switch_core::modules::{account, checkin, config, credits, refresh};

use super::{discovery, scheduler, ApiError, Proxy};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
pub(super) struct CreditState {
    recent: AsyncMutex<Option<(Instant, Value, Value)>>,
    invalidated: AtomicBool,
}

pub(super) type CreditSlot = Arc<CreditState>;

#[derive(Clone, Copy)]
enum CreditRefresh {
    Scheduled,
    Manual,
}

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
    let mut startup = true;
    loop {
        update_checkins(&proxy, startup).await;
        startup = false;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(300)) => {},
            _ = wake.notified() => {},
        }
    }
}

async fn update_checkins(proxy: &Proxy, startup: bool) {
    let today = checkin::date_str(None);
    let accounts = proxy.accounts();
    let due: Vec<_> = {
        let observations = proxy.observations.lock().unwrap();
        accounts
            .iter()
            .filter(|account| {
                account::variant_of(account).supports_checkin()
                    && scheduler::can_authenticate(account)
                    && (startup
                        || !observations
                            .get(account["id"].as_str().unwrap())
                            .filter(|entry| entry.login == account["loginId"])
                            .is_some_and(|entry| {
                                entry
                                    .checkin
                                    .as_ref()
                                    .is_some_and(|(day, signed)| day == &today && *signed)
                                    || entry
                                        .checkin_error
                                        .as_ref()
                                        .is_some_and(|(at, _)| config::now_ms() - at < 300_000)
                            }))
            })
            .collect()
    };
    join_all(due.into_iter().map(|account| {
        let today = &today;
        async move {
            let result = checkin::checkin_account(account).await;
            record_checkin(proxy, account, today, &result);
        }
    }))
    .await;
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
        let runtime = proxy.account_runtime.lock().unwrap().clone();
        let accounts = proxy.accounts().into_iter().filter(|account| {
            refresh::can_refresh(account)
                && (refresh::expires_soon(account, 60 * 60 * 1000)
                    || !maintained_today(account, &today)
                    || account["id"]
                        .as_str()
                        .and_then(|id| runtime.get(id))
                        .is_some_and(|r| r.rejected_credentials(account)))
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
    let interval = REFRESH_INTERVAL;
    let mut next_tick = tokio::time::Instant::now();
    loop {
        let now = tokio::time::Instant::now();
        if now >= next_tick {
            next_tick = now + interval;
        }
        let accounts = maintenance_accounts(&proxy);
        let ids: HashSet<_> = accounts
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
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
                            let _ = query_credit(
                                proxy,
                                &account,
                                CreditRefresh::Scheduled,
                                fetch_credit,
                            )
                            .await;
                        }
                        Maintenance::Catalog => {
                            let _ = discovery::discover(proxy, &account).await;
                        }
                    }
                    (key, account["loginId"].clone())
                });
            }
        }
        let recent_credit_deadlines = proxy
            .credit_pending
            .lock()
            .unwrap()
            .values()
            .filter_map(|slot| {
                let recent = slot.recent.try_lock().ok()?;
                Some(tokio::time::Instant::from_std(recent.as_ref()?.0) + interval)
            })
            .filter(|due| *due > now)
            .min();
        let deadline = catalog_attempts
            .values()
            .map(|(_, last)| *last + interval)
            .chain(recent_credit_deadlines)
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

fn maintenance_accounts(proxy: &Proxy) -> Vec<Value> {
    account::inspect_stored_accounts(&proxy.directory.join("accounts.json"), |accounts| {
        let ids = accounts
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        clean_removed(proxy, &ids);
    })
    .unwrap_or_else(|err| {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!("账号库读取失败: {err}");
        }
        Vec::new()
    })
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

pub(super) async fn refresh_credit(
    State(proxy): State<Proxy>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let account = proxy.find_account(&id).ok_or_else(account_not_found)?;
    let result = query_credit(
        &proxy,
        &account,
        CreditRefresh::Manual,
        fetch_upstream_credit,
    )
    .await?;
    if result["ok"] == true {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "credit_refresh_failed",
            credit_error(&result),
        ))
    }
}

fn account_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "account_not_found", "账号不存在")
}

fn credit_account(proxy: &Proxy, previous: &Value) -> Result<Value, ApiError> {
    let current = proxy
        .find_account(previous["id"].as_str().unwrap())
        .ok_or_else(account_not_found)?;
    if current["loginId"] != previous["loginId"]
        || account::variant_of(&current) != account::variant_of(previous)
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "account_changed",
            "账号已重新授权，请刷新新会话的余额",
        ));
    }
    Ok(current)
}

async fn query_credit<F: std::future::Future<Output = Value> + Send>(
    proxy: &Proxy,
    previous: &Value,
    refresh: CreditRefresh,
    fetch_credit: impl FnOnce(Value) -> F,
) -> Result<Value, ApiError> {
    let requested_at = Instant::now();
    let id = previous["id"].as_str().unwrap();
    let slot = credit_slot(proxy, id);
    let mut recent = slot.recent.lock().await;
    let account = credit_account(proxy, previous)?;
    if !scheduler::can_authenticate(&account) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "account_needs_login",
            "账号需要重新授权",
        ));
    }
    if let Some((at, login, result)) = recent.as_ref() {
        let reuse = match refresh {
            CreditRefresh::Scheduled => {
                !slot.invalidated.load(Ordering::Acquire) && at.elapsed() < REFRESH_INTERVAL
            }
            // A result that completed while waiting for the lock is shared.
            CreditRefresh::Manual => *at > requested_at,
        };
        if reuse && login == &account["loginId"] {
            return Ok(result.clone());
        }
    }
    slot.invalidated.swap(false, Ordering::AcqRel);
    let mut result = fetch_credit(account.clone()).await;
    let checked_at = config::now_ms();
    if result["updatedAt"].is_null() {
        result["updatedAt"] = json!(checked_at);
    }
    if !record_credit(proxy, &account, &result, checked_at) {
        // The same account can be removed or reauthorized during the request.
        credit_account(proxy, &account)?;
    }
    *recent = Some((Instant::now(), account["loginId"].clone(), result.clone()));
    Ok(result)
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

fn credit_error(result: &Value) -> &str {
    result["error"].as_str().unwrap_or("积分查询失败")
}

pub(super) fn record_credit(
    proxy: &Proxy,
    account: &Value,
    result: &Value,
    checked_at: i64,
) -> bool {
    proxy.observe_account(account, |entry| {
        if result["ok"] == true {
            entry.credit = Some(result.clone());
            entry.credit_error = None;
        } else {
            entry.credit_error = Some((checked_at, credit_error(result).to_owned()));
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn maintenance_prunes_only_after_reading_a_valid_saved_account_list() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(dir.path().into()).unwrap());
        let path = dir.path().join("accounts.json");
        let account = json!({"id":"kept", "loginId":"test"});
        super::super::write_state(&path, &[&account]).unwrap();
        assert!(record_credit(
            &proxy,
            &account,
            &json!({"ok":true,"totalRemaining":12}),
            1
        ));
        proxy.flush().await;
        let saved = dir.path().join("account-observations.json");
        let read_saved = || super::super::read_state::<Value>(&saved).unwrap();
        let previous = read_saved();
        assert_eq!(previous["kept"]["credit"]["totalRemaining"], 12);
        std::fs::write(&path, b"[").unwrap();
        assert!(maintenance_accounts(&proxy).is_empty());
        assert!(proxy.api_accounts().is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(maintenance_accounts(&proxy).is_empty());
        proxy.flush().await;
        assert_eq!(read_saved(), previous);
        assert!(proxy.observations.lock().unwrap().contains_key("kept"));
        super::super::write_state(&path, &json!([])).unwrap();
        assert!(maintenance_accounts(&proxy).is_empty());
        proxy.flush().await;
        assert_eq!(read_saved(), json!({}));
    }

    #[tokio::test]
    async fn manual_refresh_bypasses_completed_cache_and_joins_in_flight_query() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(dir.path().to_owned()).unwrap());
        let account = json!({"id":"test","loginId":"session","access_token":"mock"});
        super::super::write_state(&dir.path().join("accounts.json"), &[&account]).unwrap();

        query_credit(&proxy, &account, CreditRefresh::Scheduled, |_| async {
            json!({"ok":true,"totalRemaining":20,"soonestExpireAt":100,"updatedAt":10})
        })
        .await
        .unwrap();
        let (release, wait) = tokio::sync::oneshot::channel();
        let manual = query_credit(&proxy, &account, CreditRefresh::Manual, |_| async {
            wait.await.unwrap();
            json!({"ok":true,"totalRemaining":25,"soonestExpireAt":200,"updatedAt":15})
        });
        tokio::pin!(manual);
        assert!(futures_util::poll!(&mut manual).is_pending());
        let scheduled = query_credit(&proxy, &account, CreditRefresh::Scheduled, |_| async {
            panic!("scheduled refresh should join the manual query")
        });
        let second_manual = query_credit(&proxy, &account, CreditRefresh::Manual, |_| async {
            panic!("a second manual refresh should join the in-flight query")
        });
        tokio::pin!(scheduled, second_manual);
        assert!(futures_util::poll!(&mut scheduled).is_pending());
        assert!(futures_util::poll!(&mut second_manual).is_pending());
        release.send(()).unwrap();
        let (first, second, third) = tokio::join!(manual, scheduled, second_manual);
        let first = first.unwrap();
        assert_eq!(first["totalRemaining"], 25);
        assert_eq!(first, second.unwrap());
        assert_eq!(first, third.unwrap());

        let failed = query_credit(&proxy, &account, CreditRefresh::Manual, |_| async {
            json!({"ok":false,"error":"上游暂不可用"})
        })
        .await
        .unwrap();
        assert_eq!(failed["ok"], false);
        proxy.flush().await;
        let restarted = super::super::Server::new(dir.path().to_owned()).unwrap();
        let observations = restarted.observations.lock().unwrap();
        assert_eq!(&observations["test"].credit, &Some(first));
        assert_eq!(
            observations["test"].credit_error.as_ref().unwrap().1,
            "上游暂不可用"
        );
    }

    #[tokio::test]
    async fn manual_refresh_discards_results_after_login_changes_or_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = Arc::new(super::super::Server::new(dir.path().to_owned()).unwrap());
        let path = dir.path().join("accounts.json");
        let account = json!({"id":"test","loginId":"old","access_token":"mock"});
        for (next, status) in [
            (
                json!([{"id":"test","loginId":"new","access_token":"mock"}]),
                StatusCode::CONFLICT,
            ),
            (json!([]), StatusCode::NOT_FOUND),
        ] {
            super::super::write_state(&path, &[&account]).unwrap();
            let result = query_credit(&proxy, &account, CreditRefresh::Manual, |_| async {
                super::super::write_state(&path, &next).unwrap();
                json!({"ok":true,"totalRemaining":20})
            })
            .await;
            assert_eq!(result.unwrap_err().status, status);
            assert!(proxy.observations.lock().unwrap().is_empty());
        }
    }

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
