use axum::http::StatusCode;
use reqwest::Response;
use serde_json::Value;
use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

use super::inference::Request;
use super::{ApiError, Model, Proxy, Settings};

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

pub(super) fn candidates<'a, 'accounts: 'a>(
    model: &'a Model,
    settings: &'a Settings,
    accounts: &'accounts [Value],
) -> impl Iterator<Item = &'accounts Value> + 'a {
    model.account_ids.iter().filter_map(move |id| {
        if settings.disabled_accounts.contains(id) {
            return None;
        }
        accounts.iter().find(|account| {
            account["id"].as_str() == Some(id)
                && account::variant_of(account) == model.provider
                && can_authenticate(account)
        })
    })
}

pub(super) async fn send(
    proxy: &Proxy,
    model: &Model,
    body: &Value,
    request: &mut Request,
) -> Result<Response, ApiError> {
    let accounts = proxy.accounts();
    let candidates: Vec<_> = {
        let settings = proxy.settings.lock().unwrap();
        candidates(model, &settings, &accounts).collect()
    };
    let mut connection_error = None;
    for account in candidates {
        let id = account["id"].as_str().unwrap();
        request.select(id);
        let current = if account::get_str(account, "access_token").is_none() {
            refresh::refresh_account_token(account.clone()).await
        } else {
            refresh::ensure_fresh_token(account.clone(), &config::load_checkin_config()).await
        };
        if current["needs_relogin"] == true {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "upstream_authentication_error",
                "WorkBuddy account needs to log in",
            ));
        }
        if account::get_str(&current, "access_token").is_none()
            || refresh::expires_soon(&current, 0)
        {
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "WorkBuddy token refresh failed",
            ));
        }
        let url = endpoint(proxy, id, account::variant_of(&current));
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
                connection_error = Some(ApiError::transport(error));
            }
            Err(error) => return Err(ApiError::transport(error)),
        }
    }
    Err(connection_error.unwrap_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_unavailable",
            "No authorized WorkBuddy account is available for this model",
        )
    }))
}

fn endpoint(_proxy: &Proxy, _id: &str, variant: WbVariant) -> String {
    #[cfg(test)]
    if let Some(url) = _proxy.upstreams.get(_id) {
        return format!("{url}/v2/chat/completions");
    }
    let base = match variant {
        WbVariant::Cn => "https://copilot.tencent.com",
        WbVariant::Ai => variant.api_endpoint(),
    };
    format!("{base}/v2/chat/completions")
}
