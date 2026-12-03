use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{rejection::JsonRejection, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event as Sse, KeepAlive, Sse as SseResponse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use wb_switch_core::modules::{account, config, refresh, variant::WbVariant};

use super::protocol::{self, Completion, Event};
use super::{write_state, AccountRuntime, ApiError, Gateway, Model, RequestLog};

const MOCK_ACCOUNT: &str = "mock";

pub async fn chat(
    State(gateway): State<Gateway>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(mut body) = body.map_err(|error| {
        ApiError::new(
            error.status(),
            "invalid_request_error",
            "Expected a JSON chat request within the body size limit",
        )
    })?;
    let id = body["model"].as_str().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "A model ID is required",
        )
    })?;
    if !body["messages"].is_array()
        || body
            .get("stream")
            .is_some_and(|stream| !stream.is_boolean())
        || body
            .get("stream_options")
            .is_some_and(|options| !options.is_object() && !options.is_null())
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Expected messages array and valid stream options",
        ));
    }
    let streaming = body["stream"].as_bool().unwrap_or(false);
    let (model, enabled) = {
        let settings = gateway.settings.lock().unwrap();
        let model = settings
            .models
            .iter()
            .find(|model| model.id == id && model.enabled)
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "model_not_found",
                    "The requested model is not configured or enabled",
                )
            })?;
        (
            model.clone(),
            !settings.disabled_accounts.contains(&model.account_id),
        )
    };
    let mut request = Request::new(gateway.clone(), model.clone());
    let request_id = request.log.id.parse().unwrap();
    let mut response = match forward(&gateway, model, &mut body, enabled, streaming, &mut request)
        .await
    {
        Ok(Upstream::Json(value)) => {
            request.success();
            Json(value).into_response()
        }
        Ok(Upstream::Stream { first, mut events }) => {
            let stream = async_stream::stream! {
                let mut finished = false;
                let mut pending = Some(first);
                loop {
                    let item = match pending.take() {
                        Some(chunk) => Ok(Some(Event::Chunk(chunk))),
                        None => next_event(&mut events).await,
                    };
                    let event = match item {
                        Ok(Some(Event::Chunk(chunk))) => {
                            request.observe(&chunk);
                            finished |= protocol::has_finish(&chunk);
                            Sse::default().data(chunk.to_string())
                        }
                        Ok(Some(Event::Done) | None) if finished => {
                            request.success();
                            yield Ok::<_, std::convert::Infallible>(Sse::default().data("[DONE]"));
                            break;
                        }
                        error => {
                            let error = error.err().unwrap_or_else(protocol::invalid_stream);
                            request.fail(&error);
                            yield Ok(Sse::default().data(error.json().to_string()));
                            break;
                        }
                    };
                    yield Ok(event);
                }
            };
            let mut response = SseResponse::new(stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response();
            response
                .headers_mut()
                .insert("x-accel-buffering", "no".parse().unwrap());
            response
        }
        Err(error) => {
            request.fail(&error);
            error.into_response()
        }
    };
    response.headers_mut().insert("x-request-id", request_id);
    Ok(response)
}

type Events = std::pin::Pin<
    Box<
        dyn futures_util::Stream<
                Item = Result<eventsource_stream::Event, EventStreamError<reqwest::Error>>,
            > + Send,
    >,
>;

enum Upstream {
    Json(Value),
    Stream { first: Value, events: Events },
}

async fn next_event(events: &mut Events) -> Result<Option<Event>, ApiError> {
    let Some(event) = events.next().await else {
        return Ok(None);
    };
    let event = event.map_err(|error| match error {
        EventStreamError::Transport(error) => ApiError::transport(error),
        _ => protocol::invalid_stream(),
    })?;
    protocol::decode(&event.data).map(Some)
}

async fn forward(
    gateway: &Gateway,
    model: Model,
    body: &mut Value,
    enabled: bool,
    streaming: bool,
    request: &mut Request,
) -> Result<Upstream, ApiError> {
    let variant = model.provider.variant();
    if variant.is_some() == gateway.mock.is_some() || !enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_unavailable",
            "The configured provider or account is disabled",
        ));
    }
    request.acquire()?;
    let (url, headers) = match variant {
        Some(variant) => {
            let current = account::find_account(&model.account_id)
                .filter(|acc| {
                    acc["id"].as_str() == Some(&model.account_id)
                        && account::variant_of(acc) == variant
                })
                .ok_or_else(account_error)?;
            if account::get_str(&current, "access_token").is_none()
                || current["needs_relogin"] == true
            {
                return Err(account_error());
            }
            let current =
                if refresh::expires_soon(&current, 60_000) || current["expiresAt"].is_null() {
                    refresh::ensure_fresh_token(current, &json!({"lazy_refresh_hours": 1})).await
                } else {
                    current
                };
            if current["needs_relogin"] == true {
                return Err(account_error());
            }
            if refresh::expires_soon(&current, 0) {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    "WorkBuddy token refresh failed",
                ));
            }
            let base = match variant {
                WbVariant::Cn => "https://copilot.tencent.com",
                WbVariant::Ai => variant.api_endpoint(),
            };
            let mut headers = account::build_auth_headers(&current);
            headers.insert("Accept".into(), "text/event-stream".into());
            (format!("{base}/v2/chat/completions"), headers)
        }
        None => (
            gateway
                .mock
                .as_ref()
                .unwrap()
                .join("/v2/chat/completions")
                .unwrap()
                .to_string(),
            Default::default(),
        ),
    };

    body["model"] = json!(model.upstream_model);
    body["stream"] = json!(true);
    if !streaming && body["stream_options"]["include_usage"].is_null() {
        body["stream_options"]["include_usage"] = json!(true);
    }

    let mut upstream = gateway.client.post(url);
    for (key, value) in headers {
        upstream = upstream.header(key, value);
    }
    let response = upstream
        .json(body)
        .send()
        .await
        .map_err(ApiError::transport)?;
    if !response.status().is_success() {
        let status = response.status();
        let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
        let mut response = response;
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            if body.len() + chunk.len() > 64 * 1024 {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let mut error = ApiError::upstream(Some(status), &body);
        error.retry_after = retry_after;
        return Err(error);
    }
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .is_some_and(|content_type| content_type.starts_with("text/event-stream"));
    if !is_sse {
        let body: Value = response.json().await.map_err(|error| {
            if error.is_decode() {
                protocol::invalid_stream()
            } else {
                ApiError::transport(error)
            }
        })?;
        protocol::check_chunk(&body)?;
        if streaming || body["object"] != "chat.completion" {
            return Err(protocol::invalid_stream());
        }
        request.observe(&body);
        return Ok(Upstream::Json(body));
    }
    let mut events: Events = Box::pin(response.bytes_stream().eventsource());
    let Some(Event::Chunk(first)) = next_event(&mut events).await? else {
        return Err(protocol::invalid_stream());
    };
    if streaming {
        return Ok(Upstream::Stream { first, events });
    }

    let mut completion = Completion::default();
    request.observe(&first);
    completion.push(first)?;
    while let Some(Event::Chunk(chunk)) = next_event(&mut events).await? {
        request.observe(&chunk);
        completion.push(chunk)?;
    }
    Ok(Upstream::Json(completion.finish()?))
}

fn account_error() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "account_needs_login",
        "The selected WorkBuddy account needs to log in",
    )
}

struct Request {
    gateway: Gateway,
    account_id: String,
    started: Instant,
    log: RequestLog,
    permits: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
}

impl Request {
    fn new(gateway: Gateway, model: Model) -> Self {
        let account_id = if model.provider.variant().is_none() {
            MOCK_ACCOUNT.into()
        } else {
            model.account_id
        };
        Self {
            gateway,
            account_id,
            started: Instant::now(),
            permits: None,
            log: RequestLog {
                at: config::now_ms(),
                id: Uuid::new_v4().simple().to_string(),
                model: model.id,
                upstream_model: model.upstream_model,
                provider: model.provider,
                status: 499,
                input_tokens: None,
                output_tokens: None,
                cached_tokens: None,
                first_token_ms: None,
                elapsed_ms: 0,
                error: Some("client_disconnected".into()),
            },
        }
    }

    fn acquire(&mut self) -> Result<(), ApiError> {
        let concurrent = || {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "concurrency_limit",
                "Gateway concurrency limit reached",
            )
        };
        let global = self
            .gateway
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| concurrent())?;
        let mut runtime = self.gateway.account_runtime.lock().unwrap();
        let entry = runtime
            .entry(self.account_id.clone())
            .or_insert_with(|| AccountRuntime {
                slots: Arc::new(Semaphore::new(self.gateway.account_concurrency)),
                status: "ready",
                retry_until: None,
            });
        if let Some(remaining) = entry
            .retry_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
        {
            let mut error = ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_exceeded",
                "WorkBuddy rate limit exceeded",
            );
            error.retry_after = (remaining.as_secs() + 1).to_string().parse().ok();
            return Err(error);
        }
        let account = entry
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| concurrent())?;
        self.permits = Some((global, account));
        Ok(())
    }

    fn observe(&mut self, chunk: &Value) {
        let usage = &chunk["usage"];
        self.log.input_tokens = usage["prompt_tokens"].as_u64().or(self.log.input_tokens);
        self.log.output_tokens = usage["completion_tokens"]
            .as_u64()
            .or(self.log.output_tokens);
        self.log.cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or(usage["cached_tokens"].as_u64())
            .or(usage["cache_read_input_tokens"].as_u64())
            .or(self.log.cached_tokens);
        if self.log.first_token_ms.is_none() && protocol::has_token(chunk) {
            self.log.first_token_ms = Some(self.started.elapsed().as_millis() as u64);
        }
    }

    fn success(&mut self) {
        self.log.status = 200;
        self.log.error = None;
        self.account_status("ready", None);
    }

    fn fail(&mut self, error: &ApiError) {
        self.log.status = error.status.as_u16();
        self.log.error = Some(match error.upstream_code {
            Some(code) => format!("{} ({code})", error.kind),
            None => error.kind.into(),
        });
        let status = match error.kind {
            "upstream_authentication_error" | "account_needs_login" => "needs_login",
            "insufficient_quota" => "insufficient_quota",
            "rate_limit_exceeded" => "rate_limited",
            "upstream_error"
            | "upstream_access_denied"
            | "upstream_timeout"
            | "upstream_connection_error"
            | "invalid_upstream_response" => "upstream_error",
            _ => return,
        };
        let retry = error.retry_after.as_ref().and_then(retry_deadline);
        self.account_status(status, retry);
    }

    fn account_status(&self, status: &'static str, retry: Option<Instant>) {
        if self.permits.is_some() {
            let mut runtime = self.gateway.account_runtime.lock().unwrap();
            let entry = runtime.get_mut(&self.account_id).unwrap();
            if retry.is_some()
                || entry
                    .retry_until
                    .is_none_or(|until| until <= Instant::now())
            {
                entry.status = status;
                entry.retry_until = retry;
            }
        }
    }
}

fn retry_deadline(header: &axum::http::HeaderValue) -> Option<Instant> {
    let value = header.to_str().ok()?;
    let duration = value
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()?
                .duration_since(SystemTime::now())
                .ok()
        })?;
    Instant::now().checked_add(duration)
}

impl Drop for Request {
    fn drop(&mut self) {
        self.log.elapsed_ms = self.started.elapsed().as_millis() as u64;
        let mut metrics = self.gateway.metrics.lock().unwrap();
        metrics.requests += 1;
        if self.log.status == 200 {
            metrics.successes += 1;
        }
        if metrics.recent.len() >= 100 {
            metrics.recent.pop();
        }
        metrics.recent.insert(0, self.log.clone());
        if write_state(
            &self.gateway.directory.join("gateway-requests.json"),
            &*metrics,
        )
        .is_err()
        {
            eprintln!("Failed to persist gateway request statistics");
        }
    }
}
