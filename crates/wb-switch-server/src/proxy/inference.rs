use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::extract::{rejection::JsonRejection, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event as Sse, KeepAlive, Sse as SseResponse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use serde_json::{json, Value};
use uuid::Uuid;

use wb_switch_core::modules::config;

use super::protocol::{self, Completion, Event};
use super::{scheduler, write_state, ApiError, Model, Proxy, RequestLog};

pub async fn chat(
    State(proxy): State<Proxy>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(mut body) = body.map_err(|error| {
        ApiError::new(
            error.status(),
            "invalid_request_error",
            "Expected a JSON chat request",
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
    let model = proxy
        .settings
        .lock()
        .unwrap()
        .models
        .iter()
        .find(|model| model.id == id && model.enabled)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "model_not_found",
                "The requested model is not configured or enabled",
            )
        })?;
    let mut request = Request::new(proxy.clone(), &model);
    let request_id = request.log.id.parse().unwrap();
    let mut response = match forward(&proxy, &model, &mut body, streaming, &mut request).await {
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
    proxy: &Proxy,
    model: &Model,
    body: &mut Value,
    streaming: bool,
    request: &mut Request,
) -> Result<Upstream, ApiError> {
    body["model"] = json!(model.upstream_model);
    body["stream"] = json!(true);
    if !streaming && body["stream_options"]["include_usage"].is_null() {
        body["stream_options"]["include_usage"] = json!(true);
    }

    let response = scheduler::send(proxy, model, body, request).await?;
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

pub(super) struct Request {
    proxy: Proxy,
    started: Instant,
    log: RequestLog,
}

impl Request {
    fn new(proxy: Proxy, model: &Model) -> Self {
        proxy.active.fetch_add(1, Ordering::Relaxed);
        Self {
            proxy,
            started: Instant::now(),
            log: RequestLog {
                at: config::now_ms(),
                id: Uuid::new_v4().simple().to_string(),
                model: model.id.clone(),
                upstream_model: model.upstream_model.clone(),
                provider: model.provider,
                account_id: None,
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

    pub(super) fn select(&mut self, id: &str) {
        let mut runtime = self.proxy.account_runtime.lock().unwrap();
        if let Some(previous) = self.log.account_id.replace(id.to_owned()) {
            runtime.get_mut(&previous).unwrap().active -= 1;
        }
        runtime.entry(id.to_owned()).or_default().active += 1;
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
        self.account_status(None);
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
        self.account_status(Some(status));
    }

    pub(super) fn account_status(&self, error: Option<&'static str>) {
        if let Some(id) = &self.log.account_id {
            self.proxy
                .account_runtime
                .lock()
                .unwrap()
                .get_mut(id)
                .unwrap()
                .last_error = error;
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.log.elapsed_ms = self.started.elapsed().as_millis() as u64;
        self.proxy.active.fetch_sub(1, Ordering::Relaxed);
        if let Some(id) = &self.log.account_id {
            self.proxy
                .account_runtime
                .lock()
                .unwrap()
                .get_mut(id)
                .unwrap()
                .active -= 1;
        }
        let mut metrics = self.proxy.metrics.lock().unwrap();
        metrics.requests += 1;
        if metrics.recent.len() >= 100 {
            metrics.recent.pop();
        }
        metrics.recent.insert(0, self.log.clone());
        if write_state(
            &self.proxy.directory.join("gateway-requests.json"),
            &*metrics,
        )
        .is_err()
        {
            eprintln!("Failed to persist proxy request log");
        }
    }
}
