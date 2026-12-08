use std::cmp::Reverse;

use axum::http::{HeaderMap, StatusCode};
use reqwest::Response;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wb_switch_core::modules::{account, refresh, variant::WbVariant};

use super::inference::Request;
use super::{AccountObservation, ApiError, Proxy};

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

#[derive(Serialize)]
#[serde(untagged)]
enum Conversation<'a> {
    Id(&'a str),
    Opening(&'a [Value]),
}

fn conversation<'a>(headers: &'a HeaderMap, body: &'a Value) -> Option<Conversation<'a>> {
    let session = ["x-conversation-id", "x-session-id"]
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok())
        .chain(body["prompt_cache_key"].as_str())
        .find(|id| !id.trim().is_empty());
    if let Some(id) = session {
        return Some(Conversation::Id(id));
    }
    let messages = body["messages"].as_array()?;
    let first_user = messages
        .iter()
        .position(|message| message["role"] == "user")?;
    Some(Conversation::Opening(&messages[..=first_user]))
}

// Keep the HY4 wire ID stable across upgrades.
fn hy4_conversation_id(account_id: &str, headers: &HeaderMap, body: &Value) -> Option<Uuid> {
    let model = body["model"].as_str()?;
    if !matches!(model, "hy4flash" | "hy4flash-free" | "hy4std") {
        return None;
    }
    let scope = serde_json::to_vec(&(account_id, model, conversation(headers, body)?)).unwrap();
    let digest = Sha256::digest(scope);
    let bytes = digest[..16].try_into().unwrap();
    Some(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum ModelSource {
    Known,
    Unknown,
    Denied,
}

fn model_source(observation: Option<&AccountObservation>, model: &str) -> ModelSource {
    let Some(entry) = observation else {
        return ModelSource::Unknown;
    };
    match entry.tests.get(model).map(|(outcome, _)| outcome.as_str()) {
        Some("verified") => ModelSource::Known,
        Some("denied") => ModelSource::Denied,
        _ if entry
            .catalog
            .as_ref()
            .is_some_and(|catalog| catalog.models.iter().any(|m| m["id"] == model)) =>
        {
            ModelSource::Known
        }
        _ => ModelSource::Unknown,
    }
}

pub(super) fn candidates(
    proxy: &Proxy,
    headers: &HeaderMap,
    body: &Value,
) -> Result<Vec<Value>, ApiError> {
    let mut accounts = proxy.api_accounts()?;
    accounts.retain(can_infer);
    if accounts.len() < 2 {
        return Ok(accounts);
    }
    let model = body["model"].as_str().unwrap();
    let preferred_region = account::variant_of(&accounts[0]);
    let session = conversation(headers, body)
        .map(|key| Sha256::digest(serde_json::to_vec(&(model, key)).unwrap()));
    let observations = proxy.observations.lock().unwrap();
    let runtime = proxy.account_runtime.lock().unwrap();
    accounts.sort_by_cached_key(|account| {
        let id = account["id"].as_str().unwrap();
        let observation = observations
            .get(id)
            .filter(|o| o.login == account["loginId"]);
        let last = runtime.get(id).filter(|r| r.login == account["loginId"]);
        let invalid_token = last.is_some_and(|r| r.rejected_credentials(account));
        let credit = observation.and_then(|o| o.credit.as_ref());
        let empty_credit = credit
            .and_then(|c| c["totalRemaining"].as_f64())
            .is_some_and(|n| n <= 0.0);
        let quota_rejected = last.is_some_and(|r| {
            r.last_error == Some("insufficient_quota")
                && r.error_at >= credit.and_then(|c| c["updatedAt"].as_i64())
        });
        let source = model_source(observation, model);
        // Rendezvous hashing keeps other conversations on their accounts when the pool changes.
        let affinity = session
            .as_ref()
            .filter(|_| source == ModelSource::Known)
            .map(|seed| {
                Sha256::new()
                    .chain_update(seed)
                    .chain_update(id.as_bytes())
                    .finalize()
            });
        (
            invalid_token,
            quota_rejected,
            source,
            empty_credit,
            source == ModelSource::Known && account::variant_of(account) != preferred_region,
            Reverse(affinity),
        )
    });
    Ok(accounts)
}

pub(super) async fn send(
    proxy: &Proxy,
    body: &Value,
    client_headers: &HeaderMap,
    request: &mut Request,
) -> Result<Response, ApiError> {
    let accounts = candidates(proxy, client_headers, body)?;
    let mut preflight_error = None;
    for account in accounts {
        let id = account["id"].as_str().unwrap().to_owned();
        let variant = account::variant_of(&account);
        let login = account["loginId"].clone();
        refresh::ensure_fresh_token(account).await;
        let Some(current) = proxy.api_accounts()?.into_iter().find(|account| {
            account["id"] == id
                && account["loginId"] == login
                && account::variant_of(account) == variant
                && account["paused"] != true
        }) else {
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
        let url = format!("{}/v2/chat/completions", base(proxy, &id, variant));
        let mut headers = account::build_auth_headers(&current);
        headers.insert("Accept".into(), "text/event-stream".into());
        let mut upstream = proxy.client.post(url);
        for (key, value) in headers {
            upstream = upstream.header(key, value);
        }
        if let Some(id) = hy4_conversation_id(&id, client_headers, body) {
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
        assert_eq!(explicit.to_string(), "ee8655bd-0a3a-8c95-9892-2c108910336e");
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
