mod automation;
mod discovery;
mod inference;
mod protocol;
mod scheduler;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use wb_switch_core::modules::{account, checkin, config, refresh, variant::WbVariant};

const LOG_LIMIT: usize = 200;

fn load_key(directory: &Path) -> io::Result<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

    let path = directory.join("api-key");
    match std::fs::read_to_string(&path) {
        Ok(key) if !key.is_empty() => Ok(key),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "API Key 文件为空",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut bytes = [0; 32];
            getrandom::getrandom(&mut bytes)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let key = format!("sk-{}", URL_SAFE_NO_PAD.encode(bytes));
            config::atomic_write(&path, &key)?;
            Ok(key)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Metrics {
    requests: u64,
    recent: Vec<RequestLog>,
}

#[derive(Clone, Deserialize, Serialize)]
struct RequestLog {
    at: i64,
    id: String,
    model: String,
    provider: Option<WbVariant>,
    #[serde(default)]
    account_id: Option<String>,
    status: u16,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    cache_miss_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    credit: Option<f64>,
    first_token_ms: Option<u64>,
    elapsed_ms: u64,
    error: Option<String>,
}

#[derive(Clone, Default)]
struct AccountRuntime {
    active: usize,
    last_error: Option<&'static str>,
    error_at: Option<i64>,
    credential_refreshed_at: Option<i64>,
    login: Value,
}

impl AccountRuntime {
    fn rejected_credentials(&self, account: &Value) -> bool {
        self.last_error == Some("authentication_error")
            && self.login == account["loginId"]
            && self.credential_refreshed_at == account["refreshedAt"].as_i64()
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct AccountObservation {
    login: Value,
    credit_error: Option<(i64, String)>,
    checkin_error: Option<(i64, String)>,
    checkin_at: Option<i64>,
    tests: HashMap<String, (String, i64)>,
    catalog: Option<discovery::Catalog>,
    catalog_error: Option<(i64, String)>,
    credit: Option<Value>,
    checkin: Option<(String, bool)>,
}

type Proxy = Arc<Server>;

struct Server {
    client: Client,
    directory: PathBuf,
    api_key: String,
    credit_schedule_changed: tokio::sync::Notify,
    credit_pending: Mutex<HashMap<String, automation::CreditSlot>>,
    catalog_refresh: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    metrics_dirty: AtomicBool,
    observations_dirty: AtomicBool,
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
    fn new(directory: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&directory)?;
        let api_key = load_key(&directory)?;
        let mut metrics: Metrics = read_state(&directory.join("requests.json"))?;
        let trim_log = metrics.recent.len() > LOG_LIMIT;
        metrics.recent.truncate(LOG_LIMIT);
        let observations = read_state(&directory.join("account-observations.json"))?;
        let client = Self::client_with_timeout(900)?;
        Ok(Self {
            client,
            directory,
            api_key,
            credit_schedule_changed: tokio::sync::Notify::default(),
            credit_pending: Mutex::default(),
            catalog_refresh: Mutex::default(),
            metrics_dirty: AtomicBool::new(trim_log),
            observations_dirty: AtomicBool::new(false),
            metrics: Mutex::new(metrics),
            account_runtime: Mutex::default(),
            observations: Mutex::new(observations),
            active: AtomicUsize::new(0),
            started: Instant::now(),
            #[cfg(test)]
            upstreams: HashMap::new(),
        })
    }

    fn client_with_timeout(seconds: u64) -> Result<Client, reqwest::Error> {
        Client::builder()
            .read_timeout(Duration::from_secs(seconds))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .user_agent(concat!("WorkBuddyProxy/", env!("CARGO_PKG_VERSION")))
            .build()
    }

    fn accounts(&self) -> Vec<Value> {
        account::load_accounts_at(&self.directory.join("accounts.json"))
    }

    fn api_accounts(&self) -> Result<Vec<Value>, ApiError> {
        account::read_accounts(&self.directory.join("accounts.json")).map_err(|err| {
            eprintln!("账号库读取失败: {err}");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "账号库读取失败",
            )
        })
    }

    fn find_account(&self, id: &str) -> Option<Value> {
        account::find_account_at(&self.directory.join("accounts.json"), id)
    }

    fn observe_account(
        &self,
        snapshot: &Value,
        apply: impl FnOnce(&mut AccountObservation) -> bool,
    ) -> bool {
        let mut current = false;
        account::with_login_at(&self.directory.join("accounts.json"), snapshot, || {
            current = true;
            let id = snapshot["id"].as_str().unwrap();
            let mut observations = self.observations.lock().unwrap();
            let entry = observations.entry(id.to_owned()).or_default();
            if entry.login != snapshot["loginId"] {
                *entry = AccountObservation {
                    login: snapshot["loginId"].clone(),
                    ..Default::default()
                };
            }
            if apply(entry) {
                self.observations_dirty.store(true, Ordering::Release);
            }
        });
        current
    }

    async fn flush(&self) {
        let metrics = self
            .metrics_dirty
            .swap(false, Ordering::AcqRel)
            .then(|| self.metrics.lock().unwrap().clone());
        let observations = self
            .observations_dirty
            .swap(false, Ordering::AcqRel)
            .then(|| self.observations.lock().unwrap().clone());
        if metrics.is_none() && observations.is_none() {
            return;
        }
        let directory = self.directory.clone();
        let (metrics_failed, observations_failed) = tokio::task::spawn_blocking(move || {
            let metrics_failed = metrics.is_some_and(|state| {
                write_state(&directory.join("requests.json"), &state)
                    .inspect_err(|error| eprintln!("请求日志保存失败: {error}"))
                    .is_err()
            });
            let observations_failed = observations.is_some_and(|state| {
                write_state(&directory.join("account-observations.json"), &state)
                    .inspect_err(|error| eprintln!("账号状态保存失败: {error}"))
                    .is_err()
            });
            (metrics_failed, observations_failed)
        })
        .await
        .expect("state writer panicked");
        if metrics_failed {
            self.metrics_dirty.store(true, Ordering::Release);
        }
        if observations_failed {
            self.observations_dirty.store(true, Ordering::Release);
        }
    }
}

fn listed_models(
    accounts: &[Value],
    observations: &HashMap<String, AccountObservation>,
) -> BTreeMap<String, i64> {
    let mut models = BTreeMap::new();
    for account in accounts
        .iter()
        .filter(|account| scheduler::can_infer(account))
    {
        let Some(entry) = account["id"]
            .as_str()
            .and_then(|id| observations.get(id))
            .filter(|entry| entry.login == account["loginId"])
        else {
            continue;
        };
        if let Some(catalog) = &entry.catalog {
            for model in &catalog.models {
                let id = model["id"].as_str().unwrap();
                if entry
                    .tests
                    .get(id)
                    .is_some_and(|(outcome, _)| outcome == "denied")
                {
                    continue;
                }
                let created = model["created"].as_i64().unwrap_or(0);
                let known = models.entry(id.to_owned()).or_insert(0);
                if *known == 0 {
                    *known = created;
                }
            }
        }
        for (id, (state, _)) in &entry.tests {
            if state == "verified" {
                models.entry(id.clone()).or_insert(0);
            }
        }
    }
    models
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
    upstream_request_id: Option<String>,
    upstream_code: Option<Box<Value>>,
    retry_after: Option<Box<HeaderValue>>,
}

impl ApiError {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
            upstream_request_id: None,
            upstream_code: None,
            retry_after: None,
        }
    }

    fn upstream(status: Option<StatusCode>, body: &Value) -> Self {
        let provider_codes = [
            &body["error"]["code"],
            &body["code"],
            &body["error"]["type"],
        ];
        let raw_code = provider_codes
            .iter()
            .copied()
            .find(|value| value.is_string() || value.is_number());
        let code =
            raw_code.and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()));
        let mut provider_types = provider_codes.iter().filter_map(|value| value.as_str());
        let model_denied = provider_types.clone().any(|kind| {
            matches!(
                kind,
                "model_access_denied" | "model_not_authorized" | "model_not_allowed"
            )
        });
        let kind = provider_types.find(|kind| {
            matches!(
                *kind,
                "insufficient_quota"
                    | "insufficient_balance"
                    | "rate_limit_error"
                    | "rate_limit_exceeded"
            )
        });
        let status = status
            .filter(|status| status.is_client_error() || status.is_server_error())
            .or_else(|| match kind {
                Some("insufficient_quota" | "insufficient_balance") => {
                    Some(StatusCode::PAYMENT_REQUIRED)
                }
                Some("rate_limit_error" | "rate_limit_exceeded") => {
                    Some(StatusCode::TOO_MANY_REQUESTS)
                }
                _ if model_denied => Some(StatusCode::FORBIDDEN),
                _ => code
                    .and_then(|value| u16::try_from(value).ok())
                    .filter(|value| (400..=599).contains(value))
                    .and_then(|value| StatusCode::from_u16(value).ok()),
            })
            .unwrap_or(StatusCode::BAD_GATEWAY);
        let (kind, message) = match status {
            StatusCode::UNAUTHORIZED => (
                "upstream_authentication_error",
                "WorkBuddy rejected the account credentials",
            ),
            StatusCode::FORBIDDEN if model_denied => (
                "upstream_model_access_denied",
                "WorkBuddy denied access to this model",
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
        let message = body["error"]["message"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .filter(|message| !message.is_empty())
            .unwrap_or(if code == Some(11128) {
                "WorkBuddy channel verification failed (11128)"
            } else {
                message
            });
        let mut error = Self::new(status, kind, message);
        error.upstream_request_id = body["requestId"]
            .as_str()
            .or_else(|| body["request_id"].as_str())
            .map(str::to_owned);
        error.upstream_code = raw_code.map(|code| Box::new(code.clone()));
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
        if let Some(code) = self.upstream_code.as_deref() {
            body["error"]["upstream_code"] = json!(code);
        }
        if let Some(id) = &self.upstream_request_id {
            body["error"]["upstream_request_id"] = json!(id);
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
                .insert(header::RETRY_AFTER, *retry_after);
        }
        response
    }
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let directory = config::store_dir();
    let proxy = Arc::new(Server::new(directory)?);
    let jobs = automation::spawn(proxy.clone());
    let (stop_writer, mut stop) = tokio::sync::oneshot::channel();
    let storage = proxy.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => storage.flush().await,
                _ = &mut stop => {
                    storage.flush().await;
                    break;
                }
            }
        }
    });
    let result = axum::serve(listener, routes(proxy))
        .with_graceful_shutdown(async move {
            shutdown.await;
            for job in &jobs {
                job.abort();
            }
            for job in jobs {
                let _ = job.await;
            }
        })
        .await;
    let _ = stop_writer.send(());
    writer.await?;
    result?;
    Ok(())
}

fn routes(proxy: Proxy) -> Router {
    let api = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(inference::chat))
        .route_layer(middleware::from_fn_with_state(proxy.clone(), require_key))
        .with_state(proxy.clone());

    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/api/proxy/status", get(status))
        .route("/api/proxy/discovery", post(discovery::models))
        .route(
            "/api/checkin/history",
            get(|| async { Json(config::load_checkin_logs()) }),
        )
        .route("/api/accounts/:id", post(edit_account))
        .route(
            "/api/accounts/:id/credits",
            post(automation::refresh_credit),
        )
        .merge(crate::api::oauth_routes())
        .with_state(proxy)
        .merge(api)
        .layer(DefaultBodyLimit::disable())
        .fallback(crate::api::server_static_handler)
}

async fn require_key(
    State(proxy): State<Proxy>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let key = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, key)| key);
    if key != Some(proxy.api_key.as_str()) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Invalid API key",
        ));
    }
    Ok(next.run(request).await)
}

async fn models(State(proxy): State<Proxy>) -> Result<Json<Value>, ApiError> {
    let accounts = proxy.api_accounts()?;
    let models = listed_models(&accounts, &proxy.observations.lock().unwrap());
    let data: Vec<_> = models
        .iter()
        .map(|(id, created)| json!({"id": id, "created": created, "object": "model", "owned_by": "workbuddy"}))
        .collect();
    Ok(Json(json!({"object": "list", "data": data})))
}

#[derive(Deserialize)]
struct StatusQuery {
    recent: Option<bool>,
}

async fn status(
    State(proxy): State<Proxy>,
    Query(query): Query<StatusQuery>,
) -> Result<Json<Value>, ApiError> {
    let accounts = proxy.api_accounts()?;
    let today = checkin::date_str(None);
    let runtime = proxy.account_runtime.lock().unwrap().clone();
    let recent = query
        .recent
        .unwrap_or(true)
        .then(|| proxy.metrics.lock().unwrap().recent.clone());
    let observations = proxy.observations.lock().unwrap();
    let available = accounts
        .iter()
        .filter(|account| scheduler::can_infer(account))
        .count();
    let metadata: Vec<_> = accounts
        .iter()
        .filter_map(|acc| {
            let id = acc["id"].as_str()?;
            let active = runtime.get(id).map_or(0, |entry| entry.active);
            let can_authenticate = scheduler::can_authenticate(acc);
            let state = if refresh::refreshing(id) {
                "refreshing"
            } else if can_authenticate {
                "ready"
            } else {
                "needs_login"
            };
            let observation = observations
                .get(id)
                .filter(|entry| entry.login == acc["loginId"]);
            let current_runtime = runtime
                .get(id)
                .filter(|entry| entry.login == acc["loginId"]);
            let checked_in = observation
                .and_then(|value| value.checkin.as_ref())
                .filter(|(day, _)| *day == today)
                .map(|(_, checked_in)| *checked_in);
            let mut meta = account::account_meta(acc);
            meta["maintenance"] = json!({
                "state":state,
                "active":active,
                "credit":observation.and_then(|entry| entry.credit.as_ref()),
                "credit_error":observation.and_then(|entry| entry.credit_error.as_ref()),
                "checkin_error":observation.and_then(|entry| entry.checkin_error.as_ref()),
                "checkin_at":observation.and_then(|entry| entry.checkin_at),
                "today_checked_in":checked_in,
                "catalog":observation.and_then(|entry| entry.catalog.as_ref()),
                "catalog_error":observation.and_then(|entry| entry.catalog_error.as_ref()),
                "model_tests":observation.map(|entry| &entry.tests),
                "last_error":current_runtime.and_then(|entry| entry.last_error),
                "last_error_at":current_runtime.and_then(|entry| entry.error_at),
            });
            Some(meta)
        })
        .collect();
    let mut value = json!({
        "uptime_seconds": proxy.started.elapsed().as_secs(),
        "api_key": proxy.api_key,
        "active_requests": proxy.active.load(Ordering::Relaxed),
        "available_accounts": available,
        "accounts": metadata,
    });
    if let Some(recent) = recent {
        value["recent"] = json!(recent);
    }
    Ok(Json(value))
}

async fn edit_account(
    State(proxy): State<Proxy>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(edit): Json<account::AccountEdit>,
) -> Result<StatusCode, ApiError> {
    account::edit_at(&proxy.directory.join("accounts.json"), &id, edit).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ApiError::new(StatusCode::NOT_FOUND, "account_not_found", "账号不存在")
        } else {
            eprintln!("账号保存失败: {error}");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "账号保存失败",
            )
        }
    })?;
    Ok(StatusCode::NO_CONTENT)
}
