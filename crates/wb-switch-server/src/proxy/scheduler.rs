use axum::http::{HeaderMap, StatusCode};
use reqwest::Response;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wb_switch_core::modules::{account, refresh, variant::WbVariant};

use super::inference::Request;
use super::{ApiError, Proxy};

pub(super) fn can_authenticate(account: &Value) -> bool {
    if account["needs_relogin"] == true {
        return false;
    }
    let access_valid =
        account::get_str(account, "access_token").is_some() && !refresh::expires_soon(account, 0);
    access_valid || refresh::can_refresh(account)
}

pub(super) fn can_infer(account: &Value) -> bool {
    account["paused"] != true && can_authenticate(account)
}

// WorkBuddy routes HY4 prefix caching by the conversation header on its chat endpoint.
fn hy4_conversation_id(account_id: &str, headers: &HeaderMap, body: &Value) -> Option<Uuid> {
    let model = body["model"].as_str()?;
    if !matches!(model, "hy4flash" | "hy4flash-free" | "hy4std") {
        return None;
    }
    let session = ["x-conversation-id", "x-session-id"]
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok())
        .chain(body["prompt_cache_key"].as_str())
        .find(|id| !id.trim().is_empty());
    let scope = if let Some(session) = session {
        serde_json::to_vec(&(account_id, model, session)).unwrap()
    } else {
        // Plain Chat Completions has no session ID. Appending turns preserves the opening.
        let messages = body["messages"].as_array()?;
        let first_user = messages
            .iter()
            .position(|message| message["role"] == "user")?;
        serde_json::to_vec(&(account_id, model, &messages[..=first_user])).unwrap()
    };
    let digest = Sha256::digest(scope);
    let bytes = digest[..16].try_into().unwrap();
    Some(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

pub(super) async fn send(
    proxy: &Proxy,
    body: &Value,
    client_headers: &HeaderMap,
    request: &mut Request,
) -> Result<Response, ApiError> {
    let accounts = proxy.accounts();
    let mut preflight_error = None;
    for candidate in accounts.iter().filter(|account| can_infer(account)) {
        let id = candidate["id"].as_str().unwrap();
        let variant = account::variant_of(candidate);
        let Some(account) = proxy
            .find_account(id)
            .filter(|account| account::variant_of(account) == variant && can_infer(account))
        else {
            continue;
        };
        let login = account["loginId"].clone();
        refresh::ensure_fresh_token(account).await;
        let Some(current) = proxy
            .find_account(id)
            .filter(|account| account["loginId"] == login && account["paused"] != true)
        else {
            continue;
        };
        if current["needs_relogin"] == true {
            request.select(&current);
            preflight_error = Some(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "upstream_authentication_error",
                "WorkBuddy account needs to log in",
            ));
            continue;
        }
        if account::get_str(&current, "access_token").is_none()
            || refresh::expires_soon(&current, 0)
        {
            request.select(&current);
            request.account_status(Some("upstream_error"));
            preflight_error = Some(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "WorkBuddy token refresh failed",
            ));
            continue;
        }
        request.select(&current);
        let url = format!("{}/v2/chat/completions", base(proxy, id, variant));
        let mut headers = account::build_auth_headers(&current);
        headers.insert("Accept".into(), "text/event-stream".into());
        let mut upstream = proxy.client.post(url);
        for (key, value) in headers {
            upstream = upstream.header(key, value);
        }
        if let Some(id) = hy4_conversation_id(id, client_headers, body) {
            upstream = upstream.header("x-conversation-id", id.to_string());
        }
        if let Some(session_id) = client_headers.get("x-session-id") {
            upstream = upstream.header("x-session-id", session_id);
        }
        match upstream.json(body).send().await {
            Ok(response) => return Ok(response),
            // 只有连接建立失败才换号。已收到响应或已发送的请求均走原错误路径。
            Err(error) if error.is_connect() => {
                request.account_status(Some("upstream_error"));
                preflight_error = Some(ApiError::transport(error));
            }
            Err(error) => return Err(ApiError::transport(error)),
        }
    }
    Err(preflight_error.unwrap_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_unavailable",
            "No authorized WorkBuddy account is available for this model",
        )
    }))
}

pub(super) fn base<'a>(_proxy: &'a Proxy, _id: &str, variant: WbVariant) -> &'a str {
    #[cfg(test)]
    {
        let _ = variant;
        _proxy
            .upstreams
            .get(_id)
            .map_or("http://127.0.0.1:0", String::as_str)
    }
    #[cfg(not(test))]
    match variant {
        WbVariant::Cn => "https://copilot.tencent.com",
        WbVariant::Ai => variant.api_endpoint(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hy4_reuses_the_opening_or_explicit_session_within_each_account_and_model() {
        let mut headers = HeaderMap::new();
        let mut body = json!({"model":"hy4flash","messages":[
            {"role":"system","content":"rules"},{"role":"user","content":"first task"}
        ]});
        let opening = hy4_conversation_id("a", &headers, &body).unwrap();
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"answer"}),
            json!({"role":"user","content":"follow-up"}),
        ]);
        assert_eq!(hy4_conversation_id("a", &headers, &body), Some(opening));
        body["messages"][1]["content"] = json!("new task");
        assert_ne!(hy4_conversation_id("a", &headers, &body), Some(opening));

        headers.insert("x-conversation-id", "session-a".parse().unwrap());
        let explicit = hy4_conversation_id("a", &headers, &body).unwrap();
        body["prompt_cache_key"] = json!("another");
        headers.insert("x-session-id", "another".parse().unwrap());
        body["messages"] = json!([]);
        assert_eq!(hy4_conversation_id("a", &headers, &body), Some(explicit));
        headers.clear();
        body["prompt_cache_key"] = json!("session-a");
        assert_eq!(hy4_conversation_id("a", &headers, &body), Some(explicit));
        assert_ne!(hy4_conversation_id("b", &headers, &body), Some(explicit));
        body["model"] = json!("hy4std");
        assert_ne!(hy4_conversation_id("a", &headers, &body).unwrap(), explicit);
        body["model"] = json!("deepseek-v4.1-flash");
        assert!(hy4_conversation_id("a", &headers, &body).is_none());
    }
}
