mod auth;
mod inference;
mod protocol;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::{Client, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Provider {
    Cn,
    Ai,
    Mock,
}

impl Provider {
    fn variant(self) -> Option<WbVariant> {
        match self {
            Self::Cn => Some(WbVariant::Cn),
            Self::Ai => Some(WbVariant::Ai),
            Self::Mock => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Model {
    id: String,
    upstream_model: String,
    provider: Provider,
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    enabled: bool,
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

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    models: Vec<Model>,
    disabled_accounts: HashSet<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Metrics {
    requests: u64,
    successes: u64,
    recent: Vec<RequestLog>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RequestLog {
    at: i64,
    id: String,
    model: String,
    upstream_model: String,
    provider: Provider,
    status: u16,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    first_token_ms: Option<u64>,
    elapsed_ms: u64,
    error: Option<String>,
}

struct AccountRuntime {
    slots: Arc<Semaphore>,
    status: &'static str,
    retry_until: Option<Instant>,
}

type Gateway = Arc<Server>;

struct Server {
    key: String,
    password: String,
    secure_cookie: bool,
    sessions: Mutex<HashMap<String, Instant>>,
    client: Client,
    mock: Option<Url>,
    directory: PathBuf,
    settings: Mutex<Settings>,
    metrics: Mutex<Metrics>,
    account_runtime: Mutex<HashMap<String, AccountRuntime>>,
    slots: Arc<Semaphore>,
    max_concurrency: usize,
    account_concurrency: usize,
    timeout: Duration,
    started: Instant,
}

pub fn env_number<T: std::str::FromStr>(name: &str, default: T) -> T {
    env::var(name)
        .map(|value| value.parse().unwrap_or_else(|_| panic!("Invalid {name}")))
        .unwrap_or(default)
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
    fn from_env() -> Result<Gateway, Box<dyn std::error::Error>> {
        let required = |name: &str| match env::var(name) {
            Ok(value) if !value.trim().is_empty() => Ok(value),
            _ => Err(format!("{name} is required in server mode")),
        };
        let key = required("WB_GATEWAY_KEY")?;
        let password = required("WB_ADMIN_PASSWORD")?;
        if key == password {
            return Err("WB_GATEWAY_KEY and WB_ADMIN_PASSWORD must differ".into());
        }
        let mock = env::var("WB_MOCK_UPSTREAM")
            .ok()
            .filter(|value| !value.is_empty())
            .map(|value| Url::parse(&value))
            .transpose()?;
        Self::new(ServerOptions {
            key,
            password,
            mock,
            directory: config::store_dir(),
            secure_cookie: env::var("WB_SECURE_COOKIE").as_deref() == Ok("true"),
            max_concurrency: env_number("WB_MAX_CONCURRENCY", 4),
            account_concurrency: env_number("WB_ACCOUNT_CONCURRENCY", 1),
            timeout: Duration::from_secs(env_number("WB_REQUEST_TIMEOUT", 300)),
        })
    }

    fn new(options: ServerOptions) -> Result<Gateway, Box<dyn std::error::Error>> {
        let ServerOptions {
            key,
            password,
            mock,
            directory,
            secure_cookie,
            max_concurrency,
            account_concurrency,
            timeout,
        } = options;
        if max_concurrency == 0 || account_concurrency == 0 || timeout.is_zero() {
            return Err("Concurrency and timeout must be positive".into());
        }
        if let Some(url) = &mock {
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("WB_MOCK_UPSTREAM must be an HTTP(S) URL without credentials".into());
            }
        }
        std::fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        }
        let settings = read_state(&directory.join("gateway.json"))?;
        let metrics = read_state(&directory.join("gateway-requests.json"))?;
        let client = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("WorkBuddyGateway/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Arc::new(Self {
            key,
            password,
            secure_cookie,
            sessions: Mutex::default(),
            client,
            mock,
            directory,
            settings: Mutex::new(settings),
            metrics: Mutex::new(metrics),
            account_runtime: Mutex::default(),
            slots: Arc::new(Semaphore::new(max_concurrency)),
            max_concurrency,
            account_concurrency,
            timeout,
            started: Instant::now(),
        }))
    }

    fn account_enabled(settings: &Settings, acc: &Value) -> bool {
        let id = acc["id"].as_str().unwrap_or_default();
        !settings.disabled_accounts.contains(id)
            && acc["needs_relogin"].as_bool() != Some(true)
            && account::get_str(acc, "access_token").is_some()
    }

    fn available(&self, model: &Model, settings: &Settings, accounts: &[Value]) -> bool {
        model.enabled
            && match model.provider.variant() {
                None => self.mock.is_some(),
                Some(variant) => {
                    self.mock.is_none()
                        && accounts.iter().any(|acc| {
                            acc["id"].as_str() == Some(&model.account_id)
                                && account::variant_of(acc) == variant
                                && Self::account_enabled(settings, acc)
                        })
                }
            }
    }
}

struct ServerOptions {
    key: String,
    password: String,
    mock: Option<Url>,
    directory: PathBuf,
    secure_cookie: bool,
    max_concurrency: usize,
    account_concurrency: usize,
    timeout: Duration,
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
    Ok(routes(Server::from_env()?))
}

fn routes(gateway: Gateway) -> Router {
    let api = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(inference::chat))
        .route_layer(middleware::from_fn_with_state(
            gateway.clone(),
            auth::require_key,
        ))
        .with_state(gateway.clone());
    let admin = Router::new()
        .route("/api/gateway/status", get(status))
        .route(
            "/api/gateway/settings",
            get(get_settings).post(save_settings),
        )
        .route("/api/gateway/test", post(inference::chat))
        .route("/api/gateway/logout", post(auth::logout))
        .with_state(gateway.clone())
        .merge(crate::api::server_account_routes())
        .route_layer(middleware::from_fn_with_state(
            gateway.clone(),
            auth::require_admin,
        ))
        .route_layer(middleware::from_fn(no_store));
    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/server-mode", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/gateway/login", post(auth::login))
        .with_state(gateway)
        .merge(admin)
        .merge(api)
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .fallback(crate::api::server_static_handler)
}

async fn no_store(request: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn models(State(gateway): State<Gateway>) -> Json<Value> {
    let accounts = account::load_accounts();
    let settings = gateway.settings.lock().unwrap();
    let items: Vec<_> = settings
        .models
        .iter()
        .filter(|model| gateway.available(model, &settings, &accounts))
        .map(|model| json!({"id": model.id, "object": "model", "owned_by": model.provider}))
        .collect();
    Json(json!({"object": "list", "data": items}))
}

async fn status(State(gateway): State<Gateway>) -> Json<Value> {
    let accounts = account::load_accounts();
    let settings = gateway.settings.lock().unwrap();
    let runtime = gateway.account_runtime.lock().unwrap();
    let metrics = gateway.metrics.lock().unwrap();
    let account_status: HashMap<_, _> = accounts
        .iter()
        .filter_map(|acc| {
            let id = acc["id"].as_str()?;
            let status = if settings.disabled_accounts.contains(id) {
                "disabled"
            } else if refresh::refreshing(id) {
                "refreshing"
            } else if !Server::account_enabled(&settings, acc) {
                "needs_login"
            } else {
                match runtime.get(id) {
                    Some(entry)
                        if entry.status == "rate_limited"
                            && entry
                                .retry_until
                                .is_some_and(|until| until <= Instant::now()) =>
                    {
                        "ready"
                    }
                    Some(entry) => entry.status,
                    None => "ready",
                }
            };
            Some((id, status))
        })
        .collect();
    Json(json!({
        "running": true,
        "uptime_seconds": gateway.started.elapsed().as_secs(),
        "max_concurrency": gateway.max_concurrency,
        "account_concurrency": gateway.account_concurrency,
        "timeout_seconds": gateway.timeout.as_secs(),
        "concurrency": gateway.max_concurrency - gateway.slots.available_permits(),
        "available_accounts": account_status.values().filter(|status| **status == "ready").count(),
        "available_models": settings.models.iter().filter(|model| gateway.available(model, &settings, &accounts)).count(),
        "account_status": account_status,
        "requests": metrics.requests,
        "successes": metrics.successes,
        "recent": metrics.recent,
        "mock_enabled": gateway.mock.is_some(),
    }))
}

async fn get_settings(State(gateway): State<Gateway>) -> Json<Settings> {
    Json(gateway.settings.lock().unwrap().clone())
}

async fn save_settings(State(gateway): State<Gateway>, Json(next): Json<Settings>) -> Response {
    let accounts = account::load_accounts();
    let mut ids = HashSet::new();
    for model in &next.models {
        if model.id.trim().is_empty()
            || model.upstream_model.trim().is_empty()
            || model.source.trim().is_empty()
            || !ids.insert(&model.id)
            || (model.provider == Provider::Mock && gateway.mock.is_none())
            || (model.enabled
                && model.provider.variant().is_some_and(|variant| {
                    model.account_id.trim().is_empty()
                        || accounts.iter().any(|acc| {
                            acc["id"].as_str() == Some(&model.account_id)
                                && account::variant_of(acc) != variant
                        })
                }))
        {
            return (StatusCode::BAD_REQUEST, Json(json!({
                "error": "模型 ID 必须唯一，需填写上游 ID 和来源。已启用模型须绑定同档位账号，Mock 须提前启用。"
            }))).into_response();
        }
    }
    let mut current = gateway.settings.lock().unwrap();
    if write_state(&gateway.directory.join("gateway.json"), &next).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "保存网关配置失败"})),
        )
            .into_response();
    }
    *current = next;
    Json(json!({"ok": true})).into_response()
}
