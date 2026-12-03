use std::{collections::HashMap, time::Duration};

use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

use super::{scheduler, ApiError, Proxy};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Catalog {
    pub(super) fetched_at: i64,
    pub(super) models: Vec<Value>,
}

pub(super) fn snapshot(proxy: &Proxy, account: &Value) -> Option<Catalog> {
    let id = account["id"].as_str()?;
    proxy
        .observations
        .lock()
        .unwrap()
        .get(id)
        .filter(|observation| observation.login == account["loginId"])?
        .catalog
        .clone()
}

pub(super) async fn catalogs(State(proxy): State<Proxy>) -> Json<HashMap<String, Catalog>> {
    Json(
        proxy
            .accounts()
            .iter()
            .filter_map(|account| {
                Some((
                    account["id"].as_str()?.to_owned(),
                    snapshot(&proxy, account)?,
                ))
            })
            .collect(),
    )
}

pub(super) async fn models(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let id = body["accountId"].as_str().unwrap_or_default();
    let account = proxy
        .find_account(id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "account_not_found", "账号不存在"))?;
    let provider = account::variant_of(&account);
    let existing = snapshot(&proxy, &account);
    if body["refresh"] != true {
        if let Some(catalog) = existing {
            return Ok(Json(json!({
                "provider": provider, "models": catalog.models, "fetched_at": catalog.fetched_at,
            })));
        }
    }
    if body["cached_only"] == true {
        return Ok(Json(
            json!({"provider": provider, "models": [], "fetched_at": null}),
        ));
    }
    let (catalog, refresh_error) = match discover(&proxy, &account, body["refresh"] == true).await {
        Ok(catalog) => (catalog, None),
        Err(error) => {
            let Some(catalog) = proxy
                .find_account(id)
                .filter(|current| current["loginId"] == account["loginId"])
                .and_then(|current| snapshot(&proxy, &current))
            else {
                return Err(error);
            };
            (catalog, Some(error.message))
        }
    };
    Ok(Json(json!({
        "provider": provider, "models": catalog.models, "fetched_at": catalog.fetched_at,
        "refresh_error": refresh_error,
    })))
}

pub(super) async fn discover(
    proxy: &Proxy,
    previous: &Value,
    refresh_catalog: bool,
) -> Result<Catalog, ApiError> {
    let id = previous["id"].as_str().unwrap();
    let requested_at = config::now_ms();
    let slot = proxy
        .catalog_refresh
        .lock()
        .unwrap()
        .entry(id.to_owned())
        .or_default()
        .clone();
    let _request = slot.lock().await;
    let account = proxy
        .find_account(id)
        .filter(|current| current["loginId"] == previous["loginId"])
        .ok_or_else(account_changed)?;
    if let Some(catalog) = snapshot(proxy, &account) {
        if !refresh_catalog || catalog.fetched_at >= requested_at {
            return Ok(catalog);
        }
    }
    if !scheduler::can_authenticate(&account) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "account_unavailable",
            "账号需要重新登录",
        ));
    }
    let current =
        refresh::ensure_fresh_token(account.clone(), &config::load_checkin_config()).await;
    if current["loginId"] != account["loginId"] {
        return Err(account_changed());
    }
    if !scheduler::can_authenticate(&current) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "account_unavailable",
            "账号需要重新登录",
        ));
    }
    let provider = account::variant_of(&current);
    let base = scheduler::base(proxy, id, provider);
    let paths: &[&str] = match provider {
        WbVariant::Cn => &["/console/enterprises/personal/models"],
        WbVariant::Ai => &[
            "/v2/enterprises/personal/models",
            "/console/enterprises/personal/models",
        ],
    };
    let mut paths = paths.iter().peekable();
    while let Some(path) = paths.next() {
        let mut request = proxy
            .client()
            .get(format!("{base}{path}"))
            .timeout(Duration::from_secs(30));
        for (name, value) in account::build_auth_headers(&current) {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(ApiError::transport)?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && paths.peek().is_some() {
            continue;
        }
        let body: Value = response.json().await.unwrap_or_default();
        if !status.is_success()
            || body.get("code").is_some_and(|code| {
                !matches!(code.as_i64(), Some(0 | 200))
                    && !matches!(code.as_str(), Some("0" | "200"))
            })
        {
            return Err(ApiError::upstream(Some(status), &body));
        }
        let models = parse(&body).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "invalid_model_catalog",
                "WorkBuddy 返回了无法识别的模型目录",
            )
        })?;
        let catalog = Catalog {
            fetched_at: config::now_ms(),
            models,
        };
        if !proxy.observe_account(&account, |entry| {
            entry.catalog = Some(catalog.clone());
            true
        }) {
            return Err(account_changed());
        }
        return Ok(catalog);
    }
    unreachable!("each WorkBuddy variant has a model catalog path")
}

fn account_changed() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "account_changed",
        "账号已变化，请重新发现",
    )
}

fn parse(body: &Value) -> Option<Vec<Value>> {
    let data = body.get("data").unwrap_or(body);
    let models = data
        .get("models")
        .or_else(|| data.get("data"))
        .unwrap_or(data)
        .as_array()?;
    Some(
        models
            .iter()
            .filter_map(|model| {
                let id = model["id"].as_str().filter(|id| !id.is_empty())?;
                let display = |names: &[&str]| {
                    names
                        .iter()
                        .find_map(|name| model[*name].as_str().filter(|s| !s.is_empty()))
                };
                Some(json!({
                    "id": id,
                    "name": display(&["name", "displayName"]),
                    "description": display(&["descriptionZh", "description", "descriptionEn"]),
                    "context_length": model["maxInputTokens"].as_u64(),
                    "max_output_tokens": model["maxOutputTokens"].as_u64(),
                    "tools": model["supportsToolCall"].as_bool(),
                    "reasoning": model["supportsReasoning"].as_bool(),
                    "multimodal": model["supportsImages"].as_bool(),
                }))
            })
            .collect(),
    )
}
