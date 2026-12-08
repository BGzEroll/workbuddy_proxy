use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::HeaderMap;
use reqwest::Response as HttpResponse;

use super::*;

struct Fixture {
    proxy: Proxy,
    client: Client,
    base: String,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _directory: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn listen(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, task)
}

impl Fixture {
    async fn start(first: Option<Router>, second: Option<Router>) -> Self {
        Self::with_read_timeout(first, second, Duration::from_secs(900)).await
    }

    async fn with_read_timeout(
        first: Option<Router>,
        second: Option<Router>,
        read_timeout: Duration,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        write_state(
            &directory.path().join("accounts.json"),
            &json!([
                {"id":"first","uid":"one","variant":"cn","access_token":"first-test-token"},
                {"id":"second","uid":"two","variant":"cn","access_token":"second-test-token"},
                {"id":"overseas","uid":"three","variant":"ai","access_token":"ai-test-token"},
            ]),
        )
        .unwrap();
        let mut server = Server::new(directory.path().into()).unwrap();
        server.client = Client::builder()
            .no_proxy()
            .read_timeout(read_timeout)
            .retry(reqwest::retry::never())
            .build()
            .unwrap();
        let mut tasks = Vec::new();
        let primary = if let Some(first) = first {
            let (base, task) = listen(first).await;
            tasks.push(task);
            base
        } else {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", socket.local_addr().unwrap())
        };
        let secondary = if let Some(second) = second {
            let (base, task) = listen(second).await;
            tasks.push(task);
            base
        } else {
            primary.clone()
        };
        server.upstreams.extend([
            ("first".into(), primary),
            ("second".into(), secondary.clone()),
            ("overseas".into(), secondary),
        ]);
        let proxy = Arc::new(server);
        let (base, task) = listen(routes(proxy.clone())).await;
        tasks.push(task);
        Self {
            proxy,
            base,
            tasks,
            _directory: directory,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        }
    }

    async fn edit(&self, id: &str, edit: Value) {
        let response = self
            .client
            .post(format!("{}/api/accounts/{id}", self.base))
            .json(&edit)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    async fn configure(&self, order: &[&str], disabled: &[&str]) {
        for id in ["first", "second", "overseas"] {
            self.edit(
                id,
                json!({"pause": !order.contains(&id) || disabled.contains(&id)}),
            )
            .await;
        }
        for id in order.iter().rev() {
            for _ in 0..2 {
                self.edit(id, json!("up")).await;
            }
        }
    }

    async fn models(&self) -> Value {
        let key = &self.proxy.api_key;
        self.client
            .get(format!("{}/v1/models", self.base))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn chat(&self, body: Value) -> HttpResponse {
        let req = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .json(&body);
        req.bearer_auth(&self.proxy.api_key).send().await.unwrap()
    }
}

fn chat_body(stream: bool) -> Value {
    json!({
        "model": "mock-native", "stream": stream, "messages": [
            {"role":"system","content":"preserve this exactly"},
            {"role":"developer","content":"preserve this too"},
            {"role":"user","content":"你好"},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"previous-a","type":"function","function":{"name":"lookup","arguments":"{}"}},
                {"id":"previous-b","type":"function","function":{"name":"lookup","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"previous-b","content":"b"},
            {"role":"tool","tool_call_id":"previous-a","content":"a"},
            {"role":"user","content":"again"}
        ],
        "parallel_tool_calls": true, "tool_choice": "required",
        "tools":[{"type":"function","function":{"name":"lookup","strict":true,"parameters":{"type":"object","properties":{"x":{"type":"integer"}},"required":["x"],"additionalProperties":false}}}],
        "reasoning_effort":"high",
        "response_format":{"type":"json_schema","json_schema":{"name":"example","schema":{"type":"object"}}}
    })
}

fn chunks() -> Vec<Value> {
    vec![
        json!({"id":"actual-upstream-id","object":"chat.completion.chunk","model":"mock-native","created":100,"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"推理"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":1,"id":"call-b","type":"function","function":{"name":"lookup","arguments":"{\"x\":"}},
            {"index":0,"id":"call-a","type":"function","function":{"name":"lookup","arguments":"{\"x\":"}}
        ]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"1}"}},
            {"index":1,"function":{"arguments":"2}"}}
        ]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":9,"total_tokens":29,"prompt_tokens_details":{"cached_tokens":10}}}),
    ]
}

fn response_stream(chunks: Vec<Value>) -> Response {
    let data = chunks
        .into_iter()
        .map(|chunk| format!("data: {chunk}\r\n\r\n"))
        .collect::<String>()
        + "data: [DONE]\r\n\r\n";
    let pieces: Vec<_> = data
        .into_bytes()
        .into_iter()
        .map(|byte| Ok::<_, std::convert::Infallible>(vec![byte]))
        .collect();
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(futures_util::stream::iter(pieces)),
    )
        .into_response()
}

#[tokio::test]
async fn nonstream_completion_normalizes_only_empty_refusals() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|Json(body): Json<Value>| async move {
            if body["messages"][0]["content"] == "native JSON" {
                return Json(json!({
                    "object":"chat.completion",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"你好，世界","refusal":""},"finish_reason":"stop"}],
                })).into_response();
            }
            let refusal = if body["messages"][0]["content"] == "refused" { "无法回答" } else { "" };
            response_stream(vec![json!({
                "choices":[{"index":0,"delta":{"role":"assistant","content":"你好，世界","refusal":refusal},"finish_reason":"stop"}],
            })])
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    for (input, expected) in [
        ("native JSON", Value::Null),
        ("aggregated SSE", Value::Null),
        ("refused", json!("无法回答")),
    ] {
        let response = fixture
            .chat(json!({
                "model":"mock-native","messages":[{"role":"user","content":input}]
            }))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        let message = &body["choices"][0]["message"];
        assert_eq!(message["content"], "你好，世界");
        assert_eq!(message.get("refusal"), Some(&expected));
    }

    let response = fixture
        .chat(json!({
            "model":"mock-native","stream":true,"messages":[{"role":"user","content":"aggregated SSE"}]
        }))
        .await;
    assert!(response.text().await.unwrap().contains(r#""refusal":"""#));
}

#[tokio::test]
async fn chat_preserves_request_and_parallel_tool_calls_reasoning_usage() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let mut expected = chat_body(true);
            expected["model"] = json!("mock-native");
            if body["stream_options"]["include_usage"] == true {
                expected["stream_options"] = json!({"include_usage":true});
            }
            assert_eq!(body, expected);
            response_stream(chunks())
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    let (nonstream, stream) = {
        let nonstream = fixture.chat(chat_body(false)).await;
        assert_eq!(nonstream.status(), StatusCode::OK);
        let completion: Value = nonstream.json().await.unwrap();
        (completion, fixture.chat(chat_body(true)).await)
    };
    let message = &nonstream["choices"][0]["message"];
    assert_eq!(nonstream["id"], "actual-upstream-id");
    assert_eq!(nonstream["model"], "mock-native");
    assert_eq!(message["reasoning_content"], "推理");
    assert_eq!(message["tool_calls"][0]["id"], "call-a");
    assert_eq!(
        message["tool_calls"][0]["function"]["arguments"],
        "{\"x\":1}"
    );
    assert_eq!(message["tool_calls"][1]["id"], "call-b");
    assert_eq!(nonstream["usage"], chunks()[3]["usage"]);
    assert_eq!(stream.status(), StatusCode::OK);
    let raw = stream.text().await.unwrap();
    let events: Vec<_> = raw
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(events.last(), Some(&"[DONE]"));
    for (event, expected) in events.iter().zip(chunks()) {
        assert_eq!(serde_json::from_str::<Value>(event).unwrap(), expected);
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.proxy.active.load(Ordering::Relaxed) != 0
            || fixture.proxy.metrics.lock().unwrap().recent.len() < 2
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.proxy.flush().await;
    let state: Metrics = read_state(&fixture.proxy.directory.join("requests.json")).unwrap();
    assert_eq!(state.requests, 2);
    assert_eq!(state.recent[0].cached_tokens, Some(10));
}

#[tokio::test]
async fn workbuddy_cache_usage_and_session_survive_forwarding() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["x-session-id"], "session-test");
            assert!(uuid::Uuid::try_parse_ascii(headers["x-conversation-id"].as_bytes()).is_ok());
            assert_eq!(body["prompt_cache_key"], "conversation-test");
            let mut events = chunks();
            events.last_mut().unwrap()["usage"] = json!({
                "prompt_tokens": 4578, "completion_tokens": 1, "credit": 0.01,
                "prompt_cache_hit_tokens": 4352, "prompt_cache_miss_tokens": 226,
                "prompt_cache_write_tokens": 0
            });
            response_stream(events)
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    let mut body = chat_body(false);
    body["model"] = json!("hy4flash");
    body["prompt_cache_key"] = json!("conversation-test");
    let response = fixture
        .client
        .post(format!("{}/v1/chat/completions", fixture.base))
        .bearer_auth(&fixture.proxy.api_key)
        .header("x-session-id", "session-test")
        .json(&body)
        .send()
        .await
        .unwrap();
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["usage"]["prompt_cache_hit_tokens"], 4352);
    for (query, include_recent) in [("", true), ("?recent=false", false)] {
        let status: Value = fixture
            .client
            .get(format!("{}/api/proxy/status{query}", fixture.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status.get("recent").is_some(), include_recent);
        if include_recent {
            let row = &status["recent"][0];
            assert_eq!(row["cached_tokens"], 4352);
            assert_eq!(row["cache_miss_tokens"], 226);
            assert_eq!(row["cache_write_tokens"], 0);
            assert_eq!(row["credit"], 0.01);
        }
    }
}

#[tokio::test]
async fn upstream_errors_are_not_replayed_and_later_requests_avoid_rejected_credentials() {
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post({
            let tokens = tokens.clone();
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tokens
                    .lock()
                    .unwrap()
                    .push(headers[header::AUTHORIZATION].to_str().unwrap().to_owned());
                let code = body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .parse::<u16>()
                    .unwrap();
                (
                    StatusCode::from_u16(code).unwrap(),
                    [(header::RETRY_AFTER, "10")],
                    Json(json!({"error":{"message":"WorkBuddy refused the request"}})),
                )
            }
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first", "second"], &[]).await;
    for code in [429, 401, 402, 403, 503] {
        let response = fixture
            .chat(json!({"model":"mock-native","messages":[{"role":"user","content":code.to_string()}]}))
            .await;
        assert_eq!(response.status().as_u16(), code);
        assert_eq!(response.headers()[header::RETRY_AFTER], "10");
    }
    assert_eq!(
        *tokens.lock().unwrap(),
        [
            "Bearer first-test-token",
            "Bearer first-test-token",
            "Bearer second-test-token",
            "Bearer second-test-token",
            "Bearer second-test-token",
        ]
    );
}

#[tokio::test]
async fn selects_an_authorized_account_in_configured_order() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer second-test-token");
            response_stream(chunks())
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first", "second"], &["first"]).await;
    assert_eq!(
        fixture.chat(chat_body(false)).await.status(),
        StatusCode::OK
    );

    assert_eq!(
        fixture
            .chat(json!({"model":"unknown","messages":[]}))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn fails_over_only_after_connection_establishment_fails() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer second-test-token");
            response_stream(chunks())
        }),
    );
    let fixture = Fixture::start(None, Some(upstream)).await;
    fixture.configure(&["first", "second"], &[]).await;
    assert_eq!(
        fixture.chat(chat_body(false)).await.status(),
        StatusCode::OK
    );
    let logs = &fixture.proxy.metrics.lock().unwrap().recent;
    assert_eq!(logs[0].account_id.as_deref(), Some("second"));
}

#[tokio::test]
async fn simultaneous_streams_are_allowed_and_disconnect_cancels_upstream() {
    struct Active(Arc<AtomicUsize>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let active = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post({
            let active = active.clone();
            move || async move {
                active.fetch_add(1, Ordering::Relaxed);
                let guard = Active(active);
                let stream = async_stream::stream! {
                    let _guard = guard;
                    yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n", chunks()[0]));
                    std::future::pending::<()>().await;
                };
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(stream),
                )
            }
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    let mut streams = Vec::new();
    for _ in 0..5 {
        let stream = fixture.chat(chat_body(true)).await;
        assert_eq!(stream.status(), StatusCode::OK);
        streams.push(stream);
    }
    assert_eq!(fixture.proxy.active.load(Ordering::Relaxed), 5);
    assert_eq!(active.load(Ordering::Relaxed), 5);
    drop(streams);
    tokio::time::timeout(Duration::from_secs(2), async {
        while active.load(Ordering::Relaxed) != 0
            || fixture.proxy.active.load(Ordering::Relaxed) != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.proxy.metrics.lock().unwrap().recent.len(), 5);
}

#[tokio::test]
async fn long_context_is_not_rejected_or_truncated_locally() {
    let text_len = 17 * 1024 * 1024;
    let upstream = Router::new()
        .route(
            "/v2/chat/completions",
            post(move |Json(body): Json<Value>| async move {
                assert_eq!(
                    body["messages"][0]["content"].as_str().unwrap().len(),
                    text_len
                );
                response_stream(chunks())
            }),
        )
        .layer(DefaultBodyLimit::disable());
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    let response = fixture
        .chat(json!({"model":"mock-native","messages":[{"role":"user","content":"x".repeat(text_len)}]}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn upstream_decides_unlisted_model_ids_with_an_empty_directory() {
    let upstream = Router::new().route("/v2/chat/completions", post(|Json(body): Json<Value>| async move {
        match body["model"].as_str().unwrap() {
            "fresh-upstream" => response_stream(chunks()),
            "unknown-model" => (StatusCode::NOT_FOUND, Json(json!({"code":"model_not_found","message":"upstream did not find that model"}))).into_response(),
            id => panic!("unexpected model {id}"),
        }
    }));
    let fixture = Fixture::start(Some(upstream), None).await;
    assert_eq!(fixture.models().await["data"], json!([]));
    let request = |id| json!({"model":id,"messages":[{"role":"user","content":"hello"}]});
    assert_eq!(fixture.chat(request("fresh-upstream")).await.status(), 200);
    assert_eq!(fixture.models().await["data"][0]["id"], "fresh-upstream");
    let response = fixture.chat(request("unknown-model")).await;
    assert_eq!(response.status(), 404);
    let error = response.json::<Value>().await.unwrap();
    assert_eq!(error["error"]["upstream_code"], "model_not_found");
    assert_eq!(
        error["error"]["message"],
        "upstream did not find that model"
    );
    assert_eq!(fixture.models().await["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn shared_model_prefers_configured_region_and_skips_paused_accounts() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post({
            let calls = calls.clone();
            move |headers: HeaderMap| {
                let calls = calls.clone();
                async move {
                    calls
                        .lock()
                        .unwrap()
                        .push(headers[header::AUTHORIZATION].to_str().unwrap().to_owned());
                    response_stream(chunks())
                }
            }
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    for id in ["overseas", "first"] {
        let account = fixture.proxy.find_account(id).unwrap();
        fixture.proxy.observe_account(&account, |entry| {
            entry.catalog = Some(discovery::Catalog {
                fetched_at: 123,
                models: vec![json!({"id":"shared"})],
            });
            if id == "first" {
                entry
                    .tests
                    .insert("shared".into(), ("verified".into(), 123));
            }
            true
        });
    }
    assert_eq!(
        fixture.models().await["data"],
        json!([{"id":"shared","created":0,"object":"model","owned_by":"workbuddy"}])
    );
    let request = json!({"model":"shared","messages":[{"role":"user","content":"hi"}]});
    fixture
        .configure(&["overseas", "first", "second"], &[])
        .await;
    assert_eq!(fixture.chat(request.clone()).await.status(), 200);
    let overseas = fixture.proxy.find_account("overseas").unwrap();
    fixture.proxy.observe_account(&overseas, |entry| {
        entry
            .tests
            .insert("shared".into(), ("verified".into(), 123));
        true
    });
    assert_eq!(fixture.chat(request.clone()).await.status(), 200);
    assert_eq!(
        fixture.proxy.metrics.lock().unwrap().recent[0].provider,
        Some(WbVariant::Ai)
    );
    fixture.edit("overseas", json!({"pause":true})).await;
    assert_eq!(fixture.chat(request).await.status(), 200);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "Bearer ai-test-token",
            "Bearer ai-test-token",
            "Bearer first-test-token"
        ]
    );
}

#[tokio::test]
async fn text_and_initial_application_errors() {
    let upstream = Router::new().route("/v2/chat/completions", post(|Json(body): Json<Value>| async move {
        if body["messages"][0]["content"] == "quota" {
            return response_stream(vec![json!({"error":{"type":"insufficient_quota","code":"insufficient_quota"}})]);
        }
        response_stream(vec![
            json!({"id":"text-id","model":"mock-native","choices":[{"index":0,"delta":{"role":"assistant","content":"春"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"天"},"finish_reason":"stop"}]}),
        ])
    }));
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    let text = fixture
        .chat(json!({"model":"mock-native","messages":[{"role":"user","content":"hi"}]}))
        .await;
    let text: Value = text.json().await.unwrap();
    assert_eq!(text["choices"][0]["message"]["content"], "春天");
    assert!(text.get("usage").is_none());
    let quota = fixture
        .chat(json!({"model":"mock-native","stream":true,"messages":[{"role":"user","content":"quota"}]}))
        .await;
    assert_eq!(quota.status(), StatusCode::PAYMENT_REQUIRED);
}

#[tokio::test]
async fn stream_waits_for_all_choices_trailing_usage_and_done() {
    let upstream = Router::new().route("/v2/chat/completions", post(|Json(body): Json<Value>| async move {
        let first = json!({"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":"stop"}]});
        let second = json!({"choices":[{"index":1,"delta":{"content":"second"},"finish_reason":"stop"}]});
        let usage = json!({"choices":[],"usage":{"total_tokens":17}});
        let tail = match body["messages"][0]["content"].as_str().unwrap() {
            "early" => "data: [DONE]\n\n".to_owned(),
            "eof" => format!("data: {second}\n\ndata: {usage}\n\n"),
            "error" => format!("data: {second}\n\nevent: error\ndata: {{\"message\":\"busy\",\"code\":429}}\n\n"),
            _ => format!("data: {second}\n\ndata: {usage}\n\ndata: [DONE]\n\n"),
        };
        let events = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(format!("data: {first}\n\n"));
            tokio::time::sleep(Duration::from_millis(30)).await;
            yield Ok(tail);
        };
        ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(events)).into_response()
    }));
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first"], &[]).await;
    for case in ["complete", "early", "eof", "error"] {
        for streaming in [false, true] {
            let response = fixture.chat(json!({"model":"mock-native", "n":2, "stream":streaming, "messages":[{"role":"user","content":case}]})).await;
            let code = response.status();
            let output = response.text().await.unwrap();
            if streaming {
                assert_eq!(code, StatusCode::OK);
                assert_eq!(
                    output.contains("data: [DONE]"),
                    case == "complete",
                    "{output}"
                );
                if matches!(case, "complete" | "eof") {
                    assert!(output.contains("\"total_tokens\":17"), "{output}");
                }
                if case != "complete" {
                    assert!(output.contains("\"error\""), "{output}");
                }
            } else {
                assert_eq!(
                    code,
                    match case {
                        "complete" => StatusCode::OK,
                        "error" => StatusCode::TOO_MANY_REQUESTS,
                        _ => StatusCode::BAD_GATEWAY,
                    }
                );
                if case == "complete" {
                    let json: Value = serde_json::from_str(&output).unwrap();
                    assert_eq!(json["usage"]["total_tokens"], 17);
                    assert_eq!(json["choices"][1]["message"]["content"], "second");
                }
            }
        }
    }
}

#[tokio::test]
async fn model_catalog_snapshots_are_recoverable_and_inference_verifies_access() {
    let count = Arc::new(AtomicUsize::new(0));
    let catalog = {
        let count = count.clone();
        move |headers: HeaderMap| {
            let count = count.clone();
            async move {
                if count.fetch_add(1, Ordering::Relaxed) >= 2 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"message":"catalog offline"})),
                    )
                        .into_response();
                }
                let id = match headers[header::AUTHORIZATION].to_str().unwrap() {
                    "Bearer first-test-token" => "mock-native",
                    "Bearer second-test-token" => "other-model",
                    value => panic!("{value}"),
                };
                Json(
                    json!({"code":0,"data":{"models":[{"id":id,"name":"Display name","descriptionZh":"模型","supportsToolCall":true,"supportsImages":false,"maxInputTokens":1000}]}}),
                ).into_response()
            }
        }
    };
    let upstream = Router::new()
        .route("/console/enterprises/personal/models", get(catalog))
        .route(
            "/v2/chat/completions",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                if headers[header::AUTHORIZATION] == "Bearer second-test-token" {
                    let code = if body["messages"][0]["content"] == "generic forbidden" {
                        "forbidden"
                    } else {
                        "model_access_denied"
                    };
                    (StatusCode::FORBIDDEN, Json(json!({"error":{"code":code}}))).into_response()
                } else {
                    response_stream(chunks())
                }
            }),
        );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first", "second"], &[]).await;
    let list = |id: &'static str| {
        let req = fixture
            .client
            .post(format!("{}/api/proxy/discovery", fixture.base))
            .json(&json!({"accountId":id}));
        async move { req.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let (first, duplicate, second) = tokio::join!(list("first"), list("first"), list("second"));
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(first, duplicate);
    assert_eq!(first["models"][0]["id"], "mock-native");
    assert_eq!(first["models"][0]["tools"], true);
    assert_eq!(first["models"][0]["multimodal"], false);
    assert_eq!(second["models"][0]["id"], "other-model");

    assert!(fixture
        .proxy
        .observations
        .lock()
        .unwrap()
        .values()
        .all(|entry| entry.tests.is_empty()));
    let first_id = fixture.proxy.find_account("first").unwrap();
    assert_eq!(
        fixture.chat(chat_body(false)).await.status(),
        StatusCode::OK
    );
    let verified_at = fixture.proxy.observations.lock().unwrap()["first"].tests["mock-native"].1;
    fixture.proxy.flush().await;
    assert!(fixture
        .chat(chat_body(true))
        .await
        .text()
        .await
        .unwrap()
        .contains("[DONE]"));
    assert!(!fixture.proxy.observations_dirty.load(Ordering::Acquire));
    assert_eq!(
        fixture.proxy.observations.lock().unwrap()["first"].tests["mock-native"].1,
        verified_at
    );

    let restarted = Arc::new(Server::new(fixture.proxy.directory.clone()).unwrap());
    assert_eq!(
        discovery::snapshot(&restarted, &first_id)
            .unwrap()
            .fetched_at,
        first["fetched_at"].as_i64().unwrap()
    );
    let refresh: Value = fixture
        .client
        .post(format!("{}/api/proxy/discovery", fixture.base))
        .json(&json!({"accountId":"first","refresh":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refresh["models"], first["models"]);
    assert_eq!(refresh["fetched_at"], first["fetched_at"]);
    assert_eq!(refresh["refresh_error"], "catalog offline");

    let listed = fixture.models().await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 2);
    fixture.edit("second", json!({"pause":true})).await;
    assert_eq!(fixture.models().await["data"].as_array().unwrap().len(), 1);
    fixture.configure(&["first", "second"], &["first"]).await;
    let mut generic = chat_body(false);
    generic["messages"][0]["content"] = json!("generic forbidden");
    assert_eq!(fixture.chat(generic).await.status(), StatusCode::FORBIDDEN);
    assert!(fixture.proxy.observations.lock().unwrap()["second"]
        .tests
        .is_empty());
    assert_eq!(
        fixture.chat(chat_body(false)).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture.proxy.observations.lock().unwrap()["second"].tests["mock-native"].0,
        "denied"
    );
    fixture.configure(&["first", "second"], &[]).await;
    let accounts_path = fixture.proxy.directory.join("accounts.json");
    let mut accounts = fixture.proxy.accounts();
    accounts[0]["loginId"] = json!("new-login");
    write_state(&accounts_path, &accounts).unwrap();
    assert!(discovery::snapshot(&fixture.proxy, &accounts[0]).is_none());
    let status: Value = fixture
        .client
        .get(format!("{}/api/proxy/status", fixture.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["accounts"][0]["maintenance"]["model_tests"].is_null());
    assert_eq!(
        fixture.models().await["data"].as_array().unwrap()[0]["id"],
        "other-model"
    );
    fixture.edit("second", json!("delete")).await;
    assert_eq!(fixture.models().await["data"], json!([]));
}

#[tokio::test]
async fn upstream_channel_rejection_preserves_code_and_request_id() {
    let upstream = Router::new().route("/v2/chat/completions", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["messages"][0]["role"], "developer");
        assert_eq!(body["reasoning_effort"], "max");
        (StatusCode::BAD_REQUEST, Json(json!({"code":11128,"message":"Illegal API invocation from an unapproved channel","requestId":"example-upstream-id"})))
    }));
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first", "second"], &[]).await;
    let response = fixture.chat(json!({"model":"mock-native","messages":[{"role":"developer","content":"example"}],"reasoning_effort":"max"})).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["upstream_code"], 11128);
    assert_eq!(body["error"]["upstream_request_id"], "example-upstream-id");
    assert_eq!(
        body["error"]["message"],
        "Illegal API invocation from an unapproved channel"
    );
    assert_eq!(
        fixture.proxy.metrics.lock().unwrap().recent[0]
            .account_id
            .as_deref(),
        Some("first")
    );
}

#[tokio::test]
async fn persistence_batches_and_ignores_observations_from_old_logins() {
    let fixture = Fixture::start(None, None).await;
    fixture.configure(&["first"], &[]).await;
    let account = fixture.proxy.find_account("first").unwrap();
    let path = fixture.proxy.directory.join("requests.json");
    let credits = json!({"ok":true,"updatedAt":100,"balance":42});
    automation::record_credit(&fixture.proxy, &account, &credits, 100);
    automation::record_credit(
        &fixture.proxy,
        &account,
        &json!({"ok":false,"error":"offline"}),
        101,
    );
    {
        let observations = fixture.proxy.observations.lock().unwrap();
        assert_eq!(observations["first"].credit.as_ref(), Some(&credits));
        assert_eq!(
            observations["first"].credit_error,
            Some((101, "offline".into()))
        );
    }

    assert_eq!(
        fixture.chat(chat_body(true)).await.status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(!path.exists(), "request completion writes to memory only");
    fixture.proxy.flush().await;
    let saved: Metrics = read_state(&path).unwrap();
    assert_eq!(saved.requests, 1);
    assert_eq!(saved.recent[0].status, 502);
    std::fs::remove_file(&path).unwrap();
    fixture.proxy.flush().await;
    assert!(!path.exists(), "clean state should not be rewritten");

    let accounts = fixture.proxy.directory.join("accounts.json");
    write_state(
        &accounts,
        &json!([{"id":"first","loginId":"reauthorized","access_token":"new"}]),
    )
    .unwrap();
    let fresh = fixture.proxy.find_account("first").unwrap();
    automation::record_credit(
        &fixture.proxy,
        &fresh,
        &json!({"ok":true,"balance":77}),
        102,
    );
    automation::record_credit(&fixture.proxy, &account, &credits, 103);
    std::fs::remove_file(accounts).unwrap();
    automation::record_credit(&fixture.proxy, &fresh, &credits, 104);
    assert_eq!(
        fixture.proxy.observations.lock().unwrap()["first"]
            .credit
            .as_ref()
            .unwrap()["balance"],
        77
    );
    assert!(fixture.proxy.accounts().is_empty());
}

#[tokio::test]
async fn progressing_stream_can_outlast_read_timeout_and_idle_stream_fails() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let stalled = body["messages"][0]["content"] == "stalled";
            let events = async_stream::stream! {
                for item in 0..4 {
                    if item == 1 && stalled {
                        tokio::time::sleep(Duration::from_millis(450)).await;
                    } else if item != 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    yield Ok::<_, std::convert::Infallible>(format!("data: {}\n\n",
                        json!({"choices":[{"index":0,"delta":{"content":"x"}}]})));
                }
                let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                yield Ok(format!("data: {finish}\n\ndata: [DONE]\n\n"));
            };
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(events),
            )
                .into_response()
        }),
    );
    let fixture =
        Fixture::with_read_timeout(Some(upstream), None, Duration::from_millis(250)).await;
    fixture.configure(&["first"], &[]).await;
    for case in ["steady", "stalled"] {
        let response = fixture
            .chat(json!({
                "model":"mock-native","stream":true,"messages":[{"role":"user","content":case}]
            }))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.text().await.unwrap();
        assert_eq!(body.contains("[DONE]"), case == "steady", "{body}");
        assert_eq!(
            body.contains("upstream_timeout"),
            case == "stalled",
            "{body}"
        );
    }
}

#[tokio::test]
async fn independently_generated_keys_persist_and_only_gate_standard_api() {
    let fixture = Fixture::start(None, None).await;
    let key = &fixture.proxy.api_key;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    assert_eq!(
        URL_SAFE_NO_PAD
            .decode(key.strip_prefix("sk-").unwrap())
            .unwrap()
            .len(),
        32
    );
    assert_eq!(
        std::fs::read_to_string(fixture.proxy.directory.join("api-key")).unwrap(),
        *key
    );
    assert_eq!(
        Server::new(fixture.proxy.directory.clone())
            .unwrap()
            .api_key,
        *key
    );
    let other = tempfile::tempdir().unwrap();
    assert_ne!(Server::new(other.path().into()).unwrap().api_key, *key);

    let status: Value = fixture
        .client
        .get(format!("{}/api/proxy/status", fixture.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["api_key"], *key);
    assert!(status["accounts"][0].get("access_token").is_none());
    let url = format!("{}/v1/models", fixture.base);
    for authorization in [None, Some("Bearer incorrect"), Some("Basic unused")] {
        let mut request = fixture.client.get(&url);
        if let Some(header) = authorization {
            request = request.header(header::AUTHORIZATION, header);
        }
        assert_eq!(request.send().await.unwrap().status(), 401);
    }
    assert_eq!(
        fixture
            .client
            .get(&url)
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(fixture.models().await["data"], json!([]));
    assert_eq!(
        fixture
            .client
            .post(format!("{}/api/proxy/settings", fixture.base))
            .json(&json!({"api_key":""}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn model_api_routes_to_its_source_and_ignores_stale_login_evidence() {
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post(|headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer ai-test-token");
            response_stream(chunks())
        }),
    );
    let fixture = Fixture::start(Some(upstream), None).await;
    fixture.configure(&["first", "overseas"], &[]).await;
    let overseas = fixture.proxy.find_account("overseas").unwrap();
    let model = "deepseek-v4.1-flash-sg";
    fixture.proxy.observe_account(&overseas, |o| {
        o.catalog = Some(discovery::Catalog {
            fetched_at: 1,
            models: vec![json!({"id":model})],
        });
        true
    });
    let body = json!({"model":model, "messages":[{"role":"user","content":"hello"}]});
    assert!(fixture.models().await["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["id"] == model));
    assert_eq!(fixture.chat(body).await.status(), StatusCode::OK);
    fixture.proxy.observe_account(&overseas, |o| {
        o.tests.insert(model.into(), ("denied".into(), 2));
        true
    });
    assert!(fixture.models().await["data"]
        .as_array()
        .unwrap()
        .is_empty());
    let mut accounts = fixture.proxy.accounts();
    accounts.iter_mut().find(|v| v["id"] == "overseas").unwrap()["loginId"] = json!("new-login");
    write_state(&fixture.proxy.directory.join("accounts.json"), &accounts).unwrap();
    assert!(fixture.models().await["data"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn domestic_sessions_spread_stick_and_follow_balance_and_pause_changes() {
    let upstream = Router::new().route("/v2/chat/completions", post(|headers: HeaderMap| async move {
        let id=match headers[header::AUTHORIZATION].to_str().unwrap() {
            "Bearer first-test-token" => "first",
            "Bearer second-test-token" => "second",
            _=> panic!("unexpected account"),
        };
        Json(json!({"object":"chat.completion","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":id}}]}))
    }));
    let f = Fixture::start(Some(upstream), None).await;
    f.configure(&["first", "second"], &[]).await;
    for id in ["first", "second"] {
        let a = f.proxy.find_account(id).unwrap();
        f.proxy.observe_account(&a, |o| {
            o.catalog = Some(discovery::Catalog {
                fetched_at: 0,
                models: vec![json!({"id":"hy4flash"})],
            });
            true
        });
    }
    let chat = |body: Value| async {
        let v: Value = f.chat(body).await.json().await.unwrap();
        v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let mut samples = HashMap::new();
    for i in 0..16 {
        let body =
            json!({"model":"hy4flash","messages":[{"role":"user","content":format!("task {i}")}]});
        let id = chat(body.clone()).await;
        samples.insert(id, body);
    }
    assert_eq!(samples.len(), 2);
    let body = samples["first"].clone();
    let mut followup = body.clone();
    followup["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":"continue"}),
    ]);
    assert_eq!(chat(followup.clone()).await, "first");
    let first = f.proxy.find_account("first").unwrap();
    automation::record_credit(
        &f.proxy,
        &first,
        &json!({"ok":true,"totalRemaining":0,"updatedAt":1}),
        1,
    );
    assert_eq!(chat(followup.clone()).await, "second");
    automation::record_credit(
        &f.proxy,
        &first,
        &json!({"ok":true,"totalRemaining":12,"updatedAt":2}),
        2,
    );
    assert_eq!(chat(followup.clone()).await, "first");
    f.edit("first", json!({"pause":true})).await;
    assert_eq!(chat(followup.clone()).await, "second");
    f.edit("first", json!({"pause":false})).await;
    f.proxy.flush().await;
    let restarted = Arc::new(Server::new(f.proxy.directory.clone()).unwrap());
    assert_eq!(
        scheduler::candidates(&restarted, &HeaderMap::new(), &followup).unwrap()[0]["id"],
        "first"
    );
}

#[tokio::test]
async fn independent_requests_recover_after_quota_or_credential_changes() {
    let f = Fixture::start(None, None).await;
    f.configure(&["first", "second"], &[]).await;
    let body = json!({"model":"unknown","messages":[]});
    let selected =
        || scheduler::candidates(&f.proxy, &HeaderMap::new(), &body).unwrap()[0]["id"].clone();
    let first = f.proxy.find_account("first").unwrap();
    let now = config::now_ms();
    f.proxy.account_runtime.lock().unwrap().insert(
        "first".to_string(),
        AccountRuntime {
            login: first["loginId"].clone(),
            last_error: Some("insufficient_quota"),
            error_at: Some(now),
            ..Default::default()
        },
    );
    assert_eq!(selected(), "second");
    automation::record_credit(
        &f.proxy,
        &first,
        &json!({"ok":true,"totalRemaining":10,"updatedAt":now+1}),
        now + 1,
    );
    assert_eq!(selected(), "first");
    f.proxy
        .account_runtime
        .lock()
        .unwrap()
        .get_mut("first")
        .unwrap()
        .last_error = Some("authentication_error");
    assert_eq!(selected(), "second");
    let mut accounts = f.proxy.accounts();
    accounts[0]["refreshedAt"] = json!(now);
    write_state(&f.proxy.directory.join("accounts.json"), &accounts).unwrap();
    assert_eq!(selected(), "first");
}
