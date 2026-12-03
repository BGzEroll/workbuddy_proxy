mod automation;
mod inference;
mod protocol;
mod scheduler;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use wb_switch_core::modules::{account, checkin, config, refresh, variant::WbVariant};

#[derive(Clone, Deserialize, Serialize)]
struct Model {
    id: String,
    upstream_model: String,
    provider: WbVariant,
    #[serde(default, alias = "account_id", deserialize_with = "account_ids")]
    account_ids: Vec<String>,
    #[serde(default)]
    enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    multimodal: Option<bool>,
}

fn account_ids<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Accounts {
        Ordered(Vec<String>),
        Legacy(String),
    }
    Ok(match Accounts::deserialize(deserializer)? {
        Accounts::Ordered(ids) => ids,
        Accounts::Legacy(id) if id.is_empty() => Vec::new(),
        Accounts::Legacy(id) => vec![id],
    })
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    models: Vec<Model>,
    disabled_accounts: HashSet<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Metrics {
    requests: u64,
    recent: Vec<RequestLog>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RequestLog {
    at: i64,
    id: String,
    model: String,
    upstream_model: String,
    provider: WbVariant,
    #[serde(default)]
    account_id: Option<String>,
    status: u16,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    first_token_ms: Option<u64>,
    elapsed_ms: u64,
    error: Option<String>,
}

#[derive(Default)]
struct AccountRuntime {
    active: usize,
    last_error: Option<&'static str>,
}

#[derive(Default, Deserialize, Serialize)]
struct AccountObservation {
    credit: Option<Value>,
    checkin: Option<(String, bool)>,
}

type Proxy = Arc<Server>;

struct Server {
    key: String,
    client: Client,
    directory: PathBuf,
    settings: Mutex<Settings>,
    metrics: Mutex<Metrics>,
    account_runtime: Mutex<HashMap<String, AccountRuntime>>,
    observations: Mutex<HashMap<String, AccountObservation>>,
    active: AtomicUsize,
    started: Instant,
    #[cfg(test)]
    upstreams: HashMap<String, String>,
}

fn read_state<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match std::fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

fn write_state(path: &Path, value: &impl Serialize) -> io::Result<()> {
    config::atomic_write(path, &serde_json::to_string_pretty(value)?)
}

impl Server {
    fn new(directory: PathBuf, key: String) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&directory)?;
        let settings = read_state(&directory.join("gateway.json"))?;
        let metrics = read_state(&directory.join("gateway-requests.json"))?;
        let observations = read_state(&directory.join("account-observations.json"))?;
        let client = Client::builder()
            .read_timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .user_agent(concat!("WorkBuddyProxy/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            key,
            client,
            directory,
            settings: Mutex::new(settings),
            metrics: Mutex::new(metrics),
            account_runtime: Mutex::default(),
            observations: Mutex::new(observations),
            active: AtomicUsize::new(0),
            started: Instant::now(),
            #[cfg(test)]
            upstreams: HashMap::new(),
        })
    }

    fn accounts(&self) -> Vec<Value> {
        account::load_accounts_at(&account::accounts_file_in(&self.directory))
    }

    fn model_ids(&self, accounts: &[Value], settings: &Settings) -> Vec<String> {
        settings
            .models
            .iter()
            .filter(|model| {
                model.enabled
                    && scheduler::candidates(model, settings, accounts)
                        .next()
                        .is_some()
            })
            .map(|model| model.id.clone())
            .collect()
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: &'static str,
    upstream_code: Option<i64>,
    retry_after: Option<HeaderValue>,
}

impl ApiError {
    fn new(status: StatusCode, kind: &'static str, message: &'static str) -> Self {
        Self {
            status,
            kind,
            message,
            upstream_code: None,
            retry_after: None,
        }
    }

    fn upstream(status: Option<StatusCode>, body: &Value) -> Self {
        let code = [&body["error"]["code"], &body["code"]]
            .into_iter()
            .find_map(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()));
        let kind = body["error"]["type"]
            .as_str()
            .or_else(|| body["error"]["code"].as_str());
        let status = match kind {
            Some("insufficient_quota" | "insufficient_balance") => StatusCode::PAYMENT_REQUIRED,
            Some("rate_limit_error" | "rate_limit_exceeded") => StatusCode::TOO_MANY_REQUESTS,
            _ => status
                .filter(|status| status.is_client_error() || status.is_server_error())
                .or_else(|| {
                    code.and_then(|value| u16::try_from(value).ok())
                        .filter(|value| (400..=599).contains(value))
                        .and_then(|value| StatusCode::from_u16(value).ok())
                })
                .unwrap_or(StatusCode::BAD_GATEWAY),
        };
        let (kind, message) = match status {
            StatusCode::UNAUTHORIZED => (
                "upstream_authentication_error",
                "WorkBuddy rejected the account credentials",
            ),
            StatusCode::FORBIDDEN => ("upstream_access_denied", "WorkBuddy denied access"),
            StatusCode::PAYMENT_REQUIRED => (
                "insufficient_quota",
                "WorkBuddy account has insufficient quota",
            ),
            StatusCode::TOO_MANY_REQUESTS => {
                ("rate_limit_exceeded", "WorkBuddy rate limit exceeded")
            }
            StatusCode::NOT_FOUND => (
                "upstream_model_unavailable",
                "Upstream model or endpoint is unavailable",
            ),
            status if status.is_client_error() => {
                ("upstream_invalid_request", "WorkBuddy rejected the request")
            }
            _ => ("upstream_error", "WorkBuddy failed to complete the request"),
        };
        let mut error = Self::new(status, kind, message);
        error.upstream_code = code;
        error
    }

    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_timeout",
                "Upstream request timed out",
            )
        } else {
            Self::new(
                StatusCode::BAD_GATEWAY,
                "upstream_connection_error",
                "Upstream connection failed",
            )
        }
    }

    fn json(&self) -> Value {
        let mut body =
            json!({"error": {"message": self.message, "type": self.kind, "code": self.kind}});
        if let Some(code) = self.upstream_code {
            body["error"]["upstream_code"] = json!(code);
        }
        body
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.json())).into_response();
        if let Some(retry_after) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after);
        }
        response
    }
}

pub fn router() -> Result<Router, Box<dyn std::error::Error>> {
    let proxy = Arc::new(Server::new(
        config::store_dir(),
        env::var("WB_GATEWAY_KEY").unwrap_or_default(),
    )?);
    automation::spawn(proxy.clone());
    Ok(routes(proxy))
}

fn routes(proxy: Proxy) -> Router {
    let api = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(inference::chat))
        .route_layer(middleware::from_fn_with_state(proxy.clone(), require_key))
        .with_state(proxy.clone());

    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/server-mode", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/proxy/status", get(status))
        .route("/api/proxy/settings", get(get_settings).post(save_settings))
        .route("/api/proxy/test", post(inference::chat))
        .route("/api/credits", post(automation::refresh_credit))
        .route("/api/checkin", post(automation::manual_checkin))
        .with_state(proxy)
        .merge(crate::api::server_account_routes())
        .merge(api)
        .layer(DefaultBodyLimit::disable())
        .fallback(crate::api::server_static_handler)
}

async fn require_key(
    State(proxy): State<Proxy>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if !proxy.key.is_empty() {
        let key = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key);
        if key != Some(&proxy.key) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                "Invalid API key",
            ));
        }
    }
    Ok(next.run(request).await)
}

async fn models(State(proxy): State<Proxy>) -> Json<Value> {
    let accounts = proxy.accounts();
    let settings = proxy.settings.lock().unwrap();
    let ids = proxy.model_ids(&accounts, &settings);
    let data: Vec<_> = ids
        .iter()
        .map(|id| json!({"id": id, "object": "model", "owned_by": "workbuddy"}))
        .collect();
    Json(json!({"object": "list", "data": data}))
}

async fn status(State(proxy): State<Proxy>) -> Json<Value> {
    let accounts = proxy.accounts();
    let checkin_config = config::load_checkin_config();
    let checkin_logs = config::load_checkin_logs();
    let today = checkin::date_str(None);
    let settings = proxy.settings.lock().unwrap();
    let runtime = proxy.account_runtime.lock().unwrap();
    let metrics = proxy.metrics.lock().unwrap();
    let observations = proxy.observations.lock().unwrap();
    let account_status: HashMap<_, _> = accounts
        .iter()
        .filter_map(|acc| {
            let id = acc["id"].as_str()?;
            let state = if settings.disabled_accounts.contains(id) {
                "disabled"
            } else if refresh::refreshing(id) {
                "refreshing"
            } else if !scheduler::can_authenticate(acc) {
                "needs_login"
            } else if let Some(entry) = runtime.get(id) {
                if entry.active > 0 {
                    "running"
                } else {
                    entry.last_error.unwrap_or("ready")
                }
            } else {
                "ready"
            };
            let observation = observations.get(id);
            let checked_in = if checkin::checked_in_on(&checkin_logs, id, &today) {
                Some(true)
            } else {
                observation
                    .and_then(|value| value.checkin.as_ref())
                    .filter(|(day, _)| *day == today)
                    .map(|(_, checked_in)| *checked_in)
            };
            Some((
                id,
                json!({
                    "state": state,
                    "active": runtime.get(id).map_or(0, |entry| entry.active),
                    "credit": observation.and_then(|value| value.credit.as_ref()),
                    "today_checked_in": checked_in,
                }),
            ))
        })
        .collect();
    let metadata: Vec<_> = accounts.iter().map(account::account_meta).collect();
    Json(json!({
        "uptime_seconds": proxy.started.elapsed().as_secs(),
        "key_required": !proxy.key.is_empty(),
        "active_requests": proxy.active.load(Ordering::Relaxed),
        "model_ids": proxy.model_ids(&accounts, &settings),
        "accounts": metadata,
        "account_status": account_status,
        "checkin_excluded": checkin_config["excluded_account_ids"],
        "requests": metrics.requests,
        "recent": metrics.recent,
    }))
}

async fn get_settings(State(proxy): State<Proxy>) -> Json<Settings> {
    Json(proxy.settings.lock().unwrap().clone())
}

async fn save_settings(State(proxy): State<Proxy>, Json(next): Json<Settings>) -> Response {
    let accounts = proxy.accounts();
    let mut ids = HashSet::new();
    for model in &next.models {
        let variant = model.provider;
        let mut account_ids = HashSet::new();
        if model.id.trim().is_empty()
            || model.upstream_model.trim().is_empty()
            || !ids.insert(&model.id)
            || (model.enabled && model.account_ids.is_empty())
            || model.account_ids.iter().any(|id| {
                id.trim().is_empty()
                    || !account_ids.insert(id)
                    || accounts.iter().any(|acc| {
                        acc["id"].as_str() == Some(id) && account::variant_of(acc) != variant
                    })
            })
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "填写唯一的模型 ID 和上游模型 ID。启用模型时至少选一个同档位授权账号。"
                })),
            )
                .into_response();
        }
    }
    let mut current = proxy.settings.lock().unwrap();
    if write_state(&proxy.directory.join("gateway.json"), &next).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "保存代理配置失败"})),
        )
            .into_response();
    }
    *current = next;
    Json(json!({"ok": true})).into_response()
}
