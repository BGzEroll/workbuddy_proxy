mod automation;
mod discovery;
mod inference;
mod protocol;
mod scheduler;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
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
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use wb_switch_core::modules::{account, checkin, config, refresh, variant::WbVariant};

const DEFAULT_API_KEY: &str = "sk-WorkBuddyProxyLocalDefault1234567890WorkBuddyPro";

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    model_aliases: BTreeMap<String, String>,
    account_order: Vec<String>,
    disabled_accounts: HashSet<String>,
    credit_refresh_minutes: u64,
    log_limit: usize,
    api_key: Option<String>,
    read_timeout_seconds: Option<u64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model_aliases: BTreeMap::new(),
            account_order: Vec::new(),
            disabled_accounts: HashSet::new(),
            credit_refresh_minutes: 30,
            log_limit: 200,
            api_key: Some(DEFAULT_API_KEY.to_owned()),
            read_timeout_seconds: None,
        }
    }
}

impl Settings {
    fn api_key(&self) -> &str {
        self.api_key.as_deref().unwrap_or_default()
    }

    fn account_priority(&self, id: &str) -> usize {
        self.account_order
            .iter()
            .position(|item| item == id)
            .unwrap_or(usize::MAX)
    }

    fn read_timeout(&self) -> u64 {
        self.read_timeout_seconds.unwrap_or(900)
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
    upstream_model: String,
    provider: Option<WbVariant>,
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

#[derive(Clone, Default)]
struct AccountRuntime {
    active: usize,
    last_error: Option<&'static str>,
    error_at: Option<i64>,
    login: Value,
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
    credit: Option<Value>,
    checkin: Option<(String, bool)>,
}

type Proxy = Arc<Server>;

struct Server {
    client: Mutex<Client>,
    directory: PathBuf,
    settings: Mutex<Settings>,
    settings_write: tokio::sync::Mutex<()>,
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
        let settings = Self::migrate_settings(&directory)?;
        let mut metrics: Metrics = read_state(&directory.join("gateway-requests.json"))?;
        let trim_log = metrics.recent.len() > settings.log_limit;
        metrics.recent.truncate(settings.log_limit);
        let observations = read_state(&directory.join("account-observations.json"))?;
        let client = Self::client_with_timeout(settings.read_timeout())?;
        Ok(Self {
            client: Mutex::new(client),
            directory,
            settings: Mutex::new(settings),
            settings_write: tokio::sync::Mutex::default(),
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

    fn client(&self) -> Client {
        self.client.lock().unwrap().clone()
    }

    fn migrate_settings(directory: &Path) -> io::Result<Settings> {
        let path = directory.join("gateway.json");
        let existed = path.try_exists()?;
        let raw: Value = read_state(&path)?;
        let mut settings: Settings = if existed {
            serde_json::from_value(raw.clone())?
        } else {
            Settings::default()
        };
        let mut changed = raw.get("models").is_some() || raw.get("discover_models").is_some();
        if let Some(models) = raw["models"].as_array() {
            let mut seen: HashSet<_> = settings.account_order.iter().cloned().collect();
            for model in models {
                if let (Some(alias), Some(upstream)) =
                    (model["id"].as_str(), model["upstream_model"].as_str())
                {
                    if alias != upstream && !alias.is_empty() && !upstream.is_empty() {
                        settings
                            .model_aliases
                            .entry(alias.to_owned())
                            .or_insert_with(|| upstream.to_owned());
                    }
                }
                let ids = model.get("account_ids").or_else(|| model.get("account_id"));
                let ids: Vec<_> = match ids {
                    Some(Value::Array(ids)) => ids.iter().filter_map(Value::as_str).collect(),
                    Some(Value::String(id)) => vec![id.as_str()],
                    _ => Vec::new(),
                };
                for id in ids {
                    if !id.is_empty() && seen.insert(id.to_owned()) {
                        settings.account_order.push(id.to_owned());
                    }
                }
            }
        }
        // Preserve the effective key when upgrading. Fresh installs use the fixed default.
        if raw["api_key"].is_null() {
            if let Ok(key) = env::var("WB_GATEWAY_KEY") {
                settings.api_key = Some(key);
                changed = true;
            } else if existed {
                settings.api_key = Some(String::new());
                changed = true;
            }
        }
        if settings.read_timeout_seconds.is_none() {
            if let Some(seconds) = env::var("WB_READ_TIMEOUT")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|seconds| *seconds > 0)
            {
                settings.read_timeout_seconds = Some(seconds);
                changed = true;
            }
        }
        if changed {
            write_state(&path, &settings)?;
        }
        Ok(settings)
    }

    fn accounts(&self) -> Vec<Value> {
        account::load_accounts_at(&account::accounts_file_in(&self.directory))
    }

    fn find_account(&self, id: &str) -> Option<Value> {
        account::find_account_at(&account::accounts_file_in(&self.directory), id)
    }

    fn observe_account(
        &self,
        snapshot: &Value,
        apply: impl FnOnce(&mut AccountObservation) -> bool,
    ) -> bool {
        let mut current = false;
        account::with_login_at(
            &account::accounts_file_in(&self.directory),
            snapshot,
            || {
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
            },
        );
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
                write_state(&directory.join("gateway-requests.json"), &state)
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

fn model_ids(
    accounts: &[Value],
    settings: &Settings,
    observations: &HashMap<String, AccountObservation>,
) -> Vec<String> {
    let mut ids = BTreeSet::new();
    ids.extend(settings.model_aliases.keys().cloned());
    for account in accounts
        .iter()
        .filter(|account| scheduler::can_authenticate(account))
    {
        let Some(id) = account["id"].as_str() else {
            continue;
        };
        let Some(entry) = observations
            .get(id)
            .filter(|entry| entry.login == account["loginId"])
        else {
            continue;
        };
        if let Some(catalog) = &entry.catalog {
            ids.extend(
                catalog
                    .models
                    .iter()
                    .filter_map(|model| model["id"].as_str().map(str::to_owned)),
            );
        }
        ids.extend(
            entry
                .tests
                .iter()
                .filter(|(_, (state, _))| state == "verified")
                .map(|(model, _)| model.clone()),
        );
    }
    ids.into_iter().collect()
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
        let status = match kind {
            Some("insufficient_quota" | "insufficient_balance") => StatusCode::PAYMENT_REQUIRED,
            Some("rate_limit_error" | "rate_limit_exceeded") => StatusCode::TOO_MANY_REQUESTS,
            _ => status
                .filter(|status| status.is_client_error() || status.is_server_error())
                .or_else(|| model_denied.then_some(StatusCode::FORBIDDEN))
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
        let message = if code == Some(11128) {
            "WorkBuddy channel verification failed (11128). This request is restricted to an approved channel."
        } else {
            body["error"]["message"]
                .as_str()
                .or_else(|| body["message"].as_str())
                .filter(|message| !message.is_empty())
                .unwrap_or(message)
        };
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
        .route("/server-mode", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/proxy/status", get(status))
        .route("/api/proxy/settings", get(get_settings).post(save_settings))
        .route("/api/proxy/test", post(inference::test_model))
        .route(
            "/api/proxy/discovery",
            get(discovery::catalogs).post(discovery::models),
        )
        .route("/api/credits", post(automation::refresh_credit))
        .route("/api/checkin", post(automation::manual_checkin))
        .route("/api/checkin/all", post(automation::manual_checkin_all))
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
    let configured = proxy.settings.lock().unwrap().api_key().to_owned();
    if !configured.is_empty() {
        let key = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key);
        if key != Some(configured.as_str()) {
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
    let ids = model_ids(&accounts, &settings, &proxy.observations.lock().unwrap());
    let data: Vec<_> = ids
        .iter()
        .map(|id| json!({"id": id, "object": "model", "owned_by": "workbuddy"}))
        .collect();
    Json(json!({"object": "list", "data": data}))
}

async fn status(State(proxy): State<Proxy>) -> Json<Value> {
    let mut accounts = proxy.accounts();
    let checkin_config = config::load_checkin_config();
    let checkin_logs = config::load_checkin_logs();
    let today = checkin::date_str(None);
    let settings = proxy.settings.lock().unwrap().clone();
    accounts.sort_by_key(|account| {
        settings.account_priority(account["id"].as_str().unwrap_or_default())
    });
    let runtime = proxy.account_runtime.lock().unwrap().clone();
    let metrics = proxy.metrics.lock().unwrap().clone();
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
                    if entry.login == acc["loginId"] {
                        entry.last_error.unwrap_or("ready")
                    } else {
                        "ready"
                    }
                }
            } else {
                "ready"
            };
            let observation = observations
                .get(id)
                .filter(|entry| entry.login == acc["loginId"]);
            let current_runtime = runtime
                .get(id)
                .filter(|entry| entry.login == acc["loginId"]);
            let checked_in =
                if acc["loginId"].is_null() && checkin::checked_in_on(&checkin_logs, id, &today) {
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
                    "credit_error": observation.and_then(|value| value.credit_error.as_ref()),
                    "checkin_error": observation.and_then(|value| value.checkin_error.as_ref()),
                    "model_tests": observation.map(|value| &value.tests),
                    "catalog_fetched_at": observation.and_then(|value| value.catalog.as_ref()).map(|catalog| catalog.fetched_at),
                    "last_error": current_runtime.and_then(|entry| entry.last_error),
                    "last_error_at": current_runtime.and_then(|entry| entry.error_at),
                }),
            ))
        })
        .collect();
    let metadata: Vec<_> = accounts.iter().map(account::account_meta).collect();
    Json(json!({
        "uptime_seconds": proxy.started.elapsed().as_secs(),
        "key_required": !settings.api_key().is_empty(),
        "active_requests": proxy.active.load(Ordering::Relaxed),
        "model_ids": model_ids(&accounts, &settings, &observations),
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

fn validate_settings(next: &Settings) -> Result<(), &'static str> {
    if next.credit_refresh_minutes == 0
        || next.credit_refresh_minutes > 1440
        || next.log_limit == 0
        || next.read_timeout() == 0
    {
        return Err("积分间隔需为 1–1440 分钟，日志数量和读取空闲秒数至少为 1");
    }
    if next
        .model_aliases
        .iter()
        .any(|(alias, upstream)| alias.trim().is_empty() || upstream.trim().is_empty())
    {
        return Err("对外别名和上游模型 ID 均不能为空");
    }
    Ok(())
}

async fn save_settings(
    State(proxy): State<Proxy>,
    Json(patch): Json<serde_json::Map<String, Value>>,
) -> Response {
    let save = tokio::spawn(async move {
        let _writer = proxy.settings_write.lock().await;
        let current = proxy.settings.lock().unwrap().clone();
        let Value::Object(mut merged) = json!(current) else {
            unreachable!()
        };
        merged.extend(patch);
        let invalid = |message: String| (StatusCode::BAD_REQUEST, message);
        let failed = || {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "保存代理配置失败".to_owned(),
            )
        };
        let mut next: Settings = serde_json::from_value(Value::Object(merged))
            .map_err(|error| invalid(error.to_string()))?;
        let mut seen = HashSet::new();
        next.account_order
            .retain(|id| !id.is_empty() && seen.insert(id.clone()));
        next.api_key.get_or_insert_with(String::new);
        next.read_timeout_seconds.get_or_insert(900);
        validate_settings(&next).map_err(|message| invalid(message.to_owned()))?;
        let client = (current.read_timeout() != next.read_timeout())
            .then(|| Server::client_with_timeout(next.read_timeout()))
            .transpose()
            .map_err(|error| {
                eprintln!("创建代理客户端失败: {error}");
                failed()
            })?;
        let path = proxy.directory.join("gateway.json");
        let saved = next.clone();
        tokio::task::spawn_blocking(move || write_state(&path, &saved))
            .await
            .expect("settings writer panicked")
            .map_err(|error| {
                eprintln!("保存代理配置失败: {error}");
                failed()
            })?;
        let mut current = proxy.settings.lock().unwrap();
        let reschedule = current.credit_refresh_minutes != next.credit_refresh_minutes;
        let mut metrics = proxy.metrics.lock().unwrap();
        if metrics.recent.len() > next.log_limit {
            metrics.recent.truncate(next.log_limit);
            proxy.metrics_dirty.store(true, Ordering::Release);
        }
        if let Some(client) = client {
            *proxy.client.lock().unwrap() = client;
        }
        *current = next.clone();
        if reschedule {
            proxy.credit_schedule_changed.notify_one();
        }
        Ok::<_, (StatusCode, String)>(next)
    });
    match save.await.expect("settings task panicked") {
        Ok(saved) => Json(saved).into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}
