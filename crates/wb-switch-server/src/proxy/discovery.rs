use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{extract::State, http::StatusCode, Json};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

use super::{scheduler, ApiError, Proxy};

#[derive(Default)]
pub(super) struct Catalog {
    fetched: Option<Instant>,
    login: Value,
    models: Vec<Value>,
}

pub(super) type CatalogSlot = Arc<Mutex<Catalog>>;

pub(super) async fn models(
    State(proxy): State<Proxy>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let id = body["accountId"].as_str().unwrap_or_default();
    let account = proxy
        .find_account(id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "account_not_found", "账号不存在"))?;
    let models = discover(&proxy, &account).await?;
    Ok(Json(
        json!({"provider": account::variant_of(&account), "models": models}),
    ))
}

pub(super) async fn discover(proxy: &Proxy, previous: &Value) -> Result<Vec<Value>, ApiError> {
    let id = previous["id"].as_str().unwrap();
    let slot = proxy
        .catalogs
        .lock()
        .unwrap()
        .entry(id.to_owned())
        .or_default()
        .clone();
    let mut catalog = slot.lock().await;
    let account = proxy
        .find_account(id)
        .filter(scheduler::can_authenticate)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "account_unavailable",
                "账号需要重新登录",
            )
        })?;
    if catalog.login == account["loginId"]
        && catalog
            .fetched
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
    {
        return Ok(catalog.models.clone());
    }
    let login = account["loginId"].clone();
    let current = refresh::ensure_fresh_token(account, &config::load_checkin_config()).await;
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
            .client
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
        if !proxy
            .find_account(id)
            .is_some_and(|account| account["loginId"] == login)
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "account_changed",
                "账号已变化，请重新发现",
            ));
        }
        *catalog = Catalog {
            fetched: Some(Instant::now()),
            login,
            models: models.clone(),
        };
        return Ok(models);
    }
    unreachable!("each WorkBuddy variant has a model catalog path")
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
