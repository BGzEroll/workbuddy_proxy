use axum::http::StatusCode;
use reqwest::Response;
use serde_json::Value;
use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

use super::inference::Request;
use super::{AccountObservation, ApiError, Proxy, Settings};
use std::collections::HashMap;

pub(super) fn can_authenticate(account: &Value) -> bool {
    if account["needs_relogin"] == true || account::is_envelope(account, "access_token") {
        return false;
    }
    let access_valid =
        account::get_str(account, "access_token").is_some() && !refresh::expires_soon(account, 0);
    let can_refresh = account::get_str(account, "refresh_token").is_some()
        && config::norm_ts(account.get("refreshExpiresAt")).is_none_or(|at| at > config::now_ms());
    access_valid || can_refresh
}

fn candidates<'a>(
    model: &str,
    preferred: Option<&str>,
    settings: &Settings,
    accounts: &'a [Value],
    observations: &HashMap<String, AccountObservation>,
) -> Vec<&'a Value> {
    let mut available: Vec<_> = accounts
        .iter()
        .filter(|account| {
            account["id"].as_str().is_some_and(|id| {
                preferred.is_none_or(|preferred| preferred == id)
                    && !settings.disabled_accounts.contains(id)
                    && can_authenticate(account)
            })
        })
        .collect();
    available.sort_by_key(|account| {
        let id = account["id"].as_str().unwrap();
        let observation = observations
            .get(id)
            .filter(|entry| entry.login == account["loginId"]);
        let rank = match observation
            .and_then(|entry| entry.tests.get(model))
            .map(|(state, _)| state.as_str())
        {
            Some("verified") => 0,
            Some("denied") => 3,
            _ if observation
                .and_then(|entry| entry.catalog.as_ref())
                .is_some_and(|catalog| {
                    catalog
                        .models
                        .iter()
                        .any(|entry| entry["id"].as_str() == Some(model))
                }) =>
            {
                1
            }
            _ => 2,
        };
        (rank, settings.account_priority(id))
    });
    available
}

pub(super) async fn send(
    proxy: &Proxy,
    body: &Value,
    preferred: Option<&str>,
    request: &mut Request,
) -> Result<Response, ApiError> {
    let accounts = proxy.accounts();
    let candidates = {
        let settings = proxy.settings.lock().unwrap();
        let observations = proxy.observations.lock().unwrap();
        candidates(
            body["model"].as_str().unwrap(),
            preferred,
            &settings,
            &accounts,
            &observations,
        )
    };
    let mut preflight_error = None;
    for candidate in candidates {
        let id = candidate["id"].as_str().unwrap();
        let variant = account::variant_of(candidate);
        let Some(account) = proxy
            .find_account(id)
            .filter(|account| account::variant_of(account) == variant && can_authenticate(account))
        else {
            continue;
        };
        if account::get_str(&account, "access_token").is_none() {
            refresh::refresh_account_token(account).await;
        } else {
            refresh::ensure_fresh_token(account, &config::load_checkin_config()).await;
        }
        let Some(current) = proxy.find_account(id).filter(|account| {
            account::variant_of(account) == variant
                && !proxy
                    .settings
                    .lock()
                    .unwrap()
                    .disabled_accounts
                    .contains(id)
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
        let url = format!("{}/v2/chat/completions", base(proxy, id, variant));
        let mut headers = account::build_auth_headers(&current);
        headers.insert("Accept".into(), "text/event-stream".into());
        let mut upstream = proxy.client().post(url);
        for (key, value) in headers {
            upstream = upstream.header(key, value);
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
