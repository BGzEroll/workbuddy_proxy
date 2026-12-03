//! 国内版签到状态查询与提交。
use chrono::FixedOffset;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use crate::modules::account::{
    account_display_name, build_auth_headers, variant_of, with_login_at,
};
use crate::modules::config::{
    accounts_file, add_checkin_log, http_request, is_route_missing, now_ms, CHECKIN_API_PREFIX,
};
use crate::modules::refresh::{ensure_fresh_token, refresh_account_token};
use crate::modules::variant::WbVariant;

static CHECKIN_ACCOUNTS_RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[derive(Debug, Eq, PartialEq)]
enum StatusDecision {
    Already,
    Submit,
    Error(String),
}

struct AccountRunGuard {
    key: String,
}

impl AccountRunGuard {
    fn try_acquire(account: &Value) -> Option<Self> {
        let key = account
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(String::from)
            .unwrap_or_else(|| account_display_name(account));
        let mut running = CHECKIN_ACCOUNTS_RUNNING
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap();
        if !running.insert(key.clone()) {
            return None;
        }
        Some(Self { key })
    }
}

impl Drop for AccountRunGuard {
    fn drop(&mut self) {
        if let Some(running) = CHECKIN_ACCOUNTS_RUNNING.get() {
            running.lock().unwrap().remove(&self.key);
        }
    }
}

/// 判断是否因 token 失效被拒（用于触发刷新重试）。
fn is_unauthorized(resp: &Value) -> bool {
    let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code == 401 || code == 403 {
        return true;
    }
    let msg = resp
        .get("message")
        .or_else(|| resp.get("msg"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    ["unauthorized", "401", "登录", "失效", "过期", "token"]
        .iter()
        .any(|k| msg.contains(k))
}

// The status and claim routes are available for domestic accounts only.
async fn checkin_request(suffix: &str, account: &Value) -> Value {
    let url = format!(
        "{}{}{}",
        WbVariant::Cn.api_endpoint(),
        CHECKIN_API_PREFIX,
        suffix
    );
    let headers = build_auth_headers(account);
    let response = http_request(&url, "POST", Some(json!({})), Some(&headers)).await;
    if !is_unauthorized(&response) || !super::refresh::can_refresh(account) {
        return response;
    }
    let current = refresh_account_token(account.clone()).await;
    if current["loginId"] != account["loginId"] || current["needs_relogin"] == true {
        return response;
    }
    let headers = build_auth_headers(&current);
    http_request(&url, "POST", Some(json!({})), Some(&headers)).await
}

/// 成功的状态响应 → 结果对象；非成功返回 None。
fn status_from_response(resp: &Value) -> Option<Value> {
    let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 && code != 200 {
        return None;
    }
    let data = &resp["data"];
    let checked_in = data["today_checked_in"]
        .as_bool()
        .or_else(|| data["todayCheckedIn"].as_bool())?;
    Some(json!({"ok": true, "todayCheckedIn": checked_in}))
}

async fn get_checkin_status(account: &Value) -> Value {
    let response = checkin_request("/checkin-activity-status", account).await;
    let response = if is_route_missing(&response) {
        checkin_request("/checkin-status", account).await
    } else {
        response
    };
    if let Some(status) = status_from_response(&response) {
        return status;
    }
    json!({"ok": false, "error": checkin_error(&response)})
}

fn checkin_error(response: &Value) -> String {
    response["message"]
        .as_str()
        .or_else(|| response["msg"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("签到接口异常（code={}）", response["code"]))
}

async fn perform_checkin(account: &Value) -> Value {
    let response = checkin_request("/daily-checkin", account).await;
    if matches!(response["code"].as_i64(), Some(0 | 200)) {
        return json!({"result": "success"});
    }
    let error = checkin_error(&response);
    if error.contains("已签到") || error.to_ascii_lowercase().contains("repeat") {
        return json!({"result": "already"});
    }
    json!({"result": "error", "error": error})
}

fn decide_from_status(status: &Value) -> StatusDecision {
    if status.get("ok").and_then(Value::as_bool) != Some(true) {
        return StatusDecision::Error(
            status
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("查询签到状态失败")
                .to_string(),
        );
    }
    if status.get("todayCheckedIn").and_then(Value::as_bool) == Some(true) {
        StatusDecision::Already
    } else {
        StatusDecision::Submit
    }
}

pub async fn checkin_account(account: &Value) -> Value {
    if !variant_of(account).supports_checkin() {
        return json!({"result": "skipped"});
    }
    let Some(_guard) = AccountRunGuard::try_acquire(account) else {
        return json!({"result": "skipped"});
    };
    let current = ensure_fresh_token(account.clone()).await;
    if current["loginId"] != account["loginId"] || current["needs_relogin"] == true {
        return json!({"result": "skipped"});
    }
    match decide_from_status(&get_checkin_status(&current).await) {
        StatusDecision::Already => return json!({"result": "already"}),
        StatusDecision::Error(error) => return json!({"result": "error", "error": error}),
        StatusDecision::Submit => {}
    }
    let path = accounts_file();
    let mut same_login = false;
    with_login_at(&path, &current, || same_login = true);
    if !same_login {
        return json!({"result": "skipped"});
    }
    let result = perform_checkin(&current).await;
    with_login_at(&path, &current, || {
        add_checkin_log(json!({
            "ts": now_ms(),
            "accountId": current["id"],
            "email": account_display_name(&current),
            "variant": current["variant"],
            "result": result["result"],
            "error": result["error"],
        }));
    });
    result
}

pub fn date_str(ts_ms: Option<i64>) -> String {
    let tz = FixedOffset::east_opt(8 * 3600).unwrap();
    ts_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&tz)
        .format("%Y-%m-%d")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_account_is_never_submitted_again() {
        assert_eq!(
            decide_from_status(&json!({"ok":true,"todayCheckedIn":true})),
            StatusDecision::Already
        );
    }

    #[tokio::test]
    async fn international_accounts_skip_checkin() {
        let result = checkin_account(&json!({"id":"ai","variant":"ai"})).await;
        assert_eq!(result["result"], "skipped");
    }
}
