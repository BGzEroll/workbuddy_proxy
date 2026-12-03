use axum::http::StatusCode;
use reqwest::Response;
use serde_json::Value;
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

pub(super) async fn send(
    proxy: &Proxy,
    body: &Value,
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
