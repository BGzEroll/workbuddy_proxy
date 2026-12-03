use std::time::Duration;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use wb_switch_core::modules::{account, checkin, config, credits, refresh};

use super::{scheduler, write_state, Proxy};

const CREDIT_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

pub(super) fn spawn(proxy: Proxy) {
    tokio::spawn(async {
        if let Err(error) = config::compact_checkin_logs() {
            eprintln!("[签到] 历史日志整理失败: {error}");
        }
        checkin::run_checkin_cycle(checkin::CheckinCycleMode::StartupVerify).await;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(checkin::next_cycle_delay()) => {},
                _ = crate::api::CHECKIN_CONFIG_CHANGED.notified() => {},
            }
            checkin::run_checkin_cycle(checkin::CheckinCycleMode::PeriodicRecovery).await;
        }
    });

    tokio::spawn(async move {
        loop {
            maintain_accounts(&proxy).await;
            tokio::time::sleep(CREDIT_REFRESH_INTERVAL).await;
        }
    });
}

async fn maintain_accounts(proxy: &Proxy) {
    let accounts = proxy.accounts();
    let today = checkin::date_str(None);
    let keepalive = accounts
        .iter()
        .filter(|account| scheduler::can_authenticate(account))
        .filter(|account| account::get_str(account, "refresh_token").is_some())
        .filter(|account| refresh::expires_soon(account, 0) || !maintained_today(account, &today))
        .cloned()
        .collect();
    refresh::run_keepalive_for(keepalive).await;

    let accounts = proxy.accounts();
    proxy
        .observations
        .lock()
        .unwrap()
        .retain(|id, _| accounts.iter().any(|acc| acc["id"].as_str() == Some(id)));
    proxy.account_runtime.lock().unwrap().retain(|id, runtime| {
        runtime.active > 0 || accounts.iter().any(|acc| acc["id"].as_str() == Some(id))
    });
    let checkin_logs = config::load_checkin_logs();
    for account in accounts
        .iter()
        .filter(|account| scheduler::can_authenticate(account))
    {
        if let Some(id) = account["id"].as_str() {
            if account::variant_of(account).supports_checkin()
                && !checkin::checked_in_on(&checkin_logs, id, &today)
                && !proxy
                    .observations
                    .lock()
                    .unwrap()
                    .get(id)
                    .and_then(|view| view.checkin.as_ref())
                    .is_some_and(|(day, checked_in)| day == &today && *checked_in)
            {
                let result = checkin::get_checkin_status_for_display(account).await;
                if let Some(checked_in) = result["todayCheckedIn"].as_bool() {
                    store_checkin(proxy, id, &today, checked_in);
                }
            }
        }
        query_credit(proxy, account).await;
    }
    save_observations(proxy);
}

fn maintained_today(account: &Value, today: &str) -> bool {
    account["refreshedAt"]
        .as_i64()
        .or_else(|| account["createdAt"].as_i64())
        .is_some_and(|at| checkin::date_str(Some(at)) == today)
}

async fn query_credit(proxy: &Proxy, account: &Value) -> Value {
    let mut result = credits::get_credit_expiry(account).await;
    let checked_at = config::now_ms();
    if result["updatedAt"].is_null() {
        result["updatedAt"] = json!(checked_at);
    }
    if let Some(id) = account["id"].as_str() {
        let mut observations = proxy.observations.lock().unwrap();
        let credit = &mut observations.entry(id.to_owned()).or_default().credit;
        if result["ok"] == true || credit.as_ref().is_none_or(|current| current["ok"] != true) {
            *credit = Some(result.clone());
        }
    }
    result
}

fn store_checkin(proxy: &Proxy, id: &str, date: &str, checked_in: bool) {
    proxy
        .observations
        .lock()
        .unwrap()
        .entry(id.to_owned())
        .or_default()
        .checkin = Some((date.to_owned(), checked_in));
}

fn save_observations(proxy: &Proxy) {
    let observations = proxy.observations.lock().unwrap();
    if let Err(error) = write_state(
        &proxy.directory.join("account-observations.json"),
        &*observations,
    ) {
        eprintln!("积分和签到状态保存失败: {error}");
    }
}

pub(super) async fn refresh_credit(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Response {
    let id = body["accountId"].as_str().unwrap_or("");
    let Some(account) = proxy
        .accounts()
        .into_iter()
        .find(|account| account["id"].as_str() == Some(id))
    else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "账号不存在"}))).into_response();
    };
    let result = query_credit(&proxy, &account).await;
    save_observations(&proxy);
    Json(result).into_response()
}

pub(super) async fn manual_checkin(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Response {
    let id = body["accountId"].as_str().unwrap_or("");
    let Some(account) = proxy
        .accounts()
        .into_iter()
        .find(|account| account["id"].as_str() == Some(id))
    else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "账号不存在"}))).into_response();
    };
    let result = checkin::checkin_account(&account).await;
    if matches!(result["result"].as_str(), Some("success" | "already")) {
        store_checkin(&proxy, id, &checkin::date_str(None), true);
        save_observations(&proxy);
    }
    Json(result).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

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
