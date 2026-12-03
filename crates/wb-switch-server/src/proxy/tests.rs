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
    async fn start(first: Option<Router>, second: Option<Router>, key: &str) -> Self {
        Self::with_read_timeout(first, second, key, Duration::from_secs(900)).await
    }

    async fn with_read_timeout(
        first: Option<Router>,
        second: Option<Router>,
        key: &str,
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
        server.settings.get_mut().unwrap().api_key = Some(key.into());
        *server.client.get_mut().unwrap() = Client::builder()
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

    async fn configure(&self, accounts: &[&str], disabled: &[&str]) {
        let disabled: Vec<_> = ["first", "second", "overseas"]
            .into_iter()
            .filter(|id| !accounts.contains(id) || disabled.contains(id))
            .collect();
        self.settings(json!({
            "model_aliases":{"alias":"mock-native"},
            "account_order":accounts,
            "disabled_accounts":disabled,
        }))
        .await;
    }

    async fn settings(&self, patch: Value) {
        let response = self
            .client
            .post(format!("{}/api/proxy/settings", self.base))
            .json(&patch)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn models(&self) -> Value {
        let key = self.proxy.settings.lock().unwrap().api_key().to_owned();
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
        let mut req = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .json(&body);
        let key = self.proxy.settings.lock().unwrap().api_key().to_owned();
        if !key.is_empty() {
            req = req.bearer_auth(key);
        }
        req.send().await.unwrap()
    }
}

fn chat_body(stream: bool) -> Value {
    json!({
        "model": "alias", "stream": stream, "messages": [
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first"], &[]).await;
    for (input, expected) in [
        ("native JSON", Value::Null),
        ("aggregated SSE", Value::Null),
        ("refused", json!("无法回答")),
    ] {
        let response = fixture
            .chat(json!({
                "model":"alias","messages":[{"role":"user","content":input}]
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
            "model":"alias","stream":true,"messages":[{"role":"user","content":"aggregated SSE"}]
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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
    let state: Metrics =
        read_state(&fixture.proxy.directory.join("gateway-requests.json")).unwrap();
    assert_eq!(state.requests, 2);
    assert_eq!(state.recent[0].cached_tokens, Some(10));
    let saved: Settings = read_state(&fixture.proxy.directory.join("gateway.json")).unwrap();
    assert_eq!(saved.model_aliases["alias"], "mock-native");
}

#[tokio::test]
async fn optional_key_only_applies_to_model_api() {
    for key in ["", "private-lan-key"] {
        let fixture = Fixture::start(None, None, key).await;
        fixture.configure(&["first"], &[]).await;

        let status = fixture
            .client
            .get(format!("{}/api/proxy/status", fixture.base))
            .send()
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
        let status: Value = status.json().await.unwrap();
        assert_eq!(status["key_required"], !key.is_empty());
        assert!(status["accounts"][0].get("access_token").is_none());

        let models = fixture.client.get(format!("{}/v1/models", fixture.base));
        let anonymous = models.try_clone().unwrap().send().await.unwrap();
        assert_eq!(
            anonymous.status(),
            if key.is_empty() {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        );
        let valid = models.bearer_auth(key).send().await.unwrap();
        assert_eq!(
            valid.json::<Value>().await.unwrap()["data"][0]["id"],
            "alias"
        );

        let failed = fixture.chat(chat_body(false)).await;
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            failed.json::<Value>().await.unwrap()["error"]["type"],
            "upstream_connection_error"
        );
    }
}

#[tokio::test]
async fn upstream_limits_and_denials_do_not_switch_accounts() {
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first", "second"], &[]).await;
    for code in [429, 401, 402, 403, 503] {
        let response = fixture
            .chat(json!({"model":"alias","messages":[{"role":"user","content":code.to_string()}]}))
            .await;
        assert_eq!(response.status().as_u16(), code);
        assert_eq!(response.headers()[header::RETRY_AFTER], "10");
    }
    assert_eq!(*tokens.lock().unwrap(), vec!["Bearer first-test-token"; 5]);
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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
    let fixture = Fixture::start(None, Some(upstream), "").await;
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first"], &[]).await;
    let response = fixture
        .chat(json!({"model":"alias","messages":[{"role":"user","content":"x".repeat(text_len)}]}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[test]
fn legacy_models_keep_aliases_and_the_first_occurrence_of_each_account() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gateway.json");
    write_state(&path, &json!({
        "models":[
            {"id":"real-id","upstream_model":"real-id","account_ids":["second","first"]},
            {"id":"old-alias","upstream_model":"real-id","account_id":"second"},
            {"id":"alt-alias","upstream_model":"other-id","account_ids":["overseas","second"],"enabled":false}
        ],
        "disabled_accounts":["overseas"],
        "api_key":"legacy-key",
        "discover_models":false,
    })).unwrap();
    let server = Server::new(directory.path().into()).unwrap();
    let settings = server.settings.lock().unwrap();
    assert_eq!(settings.account_order, ["second", "first", "overseas"]);
    assert_eq!(settings.model_aliases["old-alias"], "real-id");
    assert_eq!(settings.model_aliases["alt-alias"], "other-id");
    assert!(!settings.model_aliases.contains_key("real-id"));
    assert!(settings.disabled_accounts.contains("overseas"));
    assert_eq!(settings.api_key(), "legacy-key");
    let saved: Value = read_state(&path).unwrap();
    assert!(saved.get("models").is_none());
    assert!(saved.get("discover_models").is_none());
    let reloaded = Server::new(directory.path().into()).unwrap();
    assert_eq!(
        reloaded.settings.lock().unwrap().account_order,
        settings.account_order
    );
}

#[test]
fn fresh_install_has_a_fixed_openai_style_key() {
    let directory = tempfile::tempdir().unwrap();
    let server = Server::new(directory.path().into()).unwrap();
    let settings = server.settings.lock().unwrap();
    let key = settings.api_key().strip_prefix("sk-").unwrap();
    assert_eq!(key.len(), 48);
    assert!(key.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    assert_eq!(settings.api_key(), DEFAULT_API_KEY);
    assert!(settings.model_aliases.is_empty());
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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
async fn shared_model_prefers_verified_access_and_uses_global_order_for_ties() {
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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
        json!([{"id":"shared","object":"model","owned_by":"workbuddy"}])
    );
    let request = json!({"model":"shared","messages":[{"role":"user","content":"hi"}]});
    fixture
        .settings(json!({"account_order":["overseas","first","second"]}))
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
    fixture
        .settings(json!({"disabled_accounts":["overseas"]}))
        .await;
    assert_eq!(fixture.chat(request).await.status(), 200);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            "Bearer first-test-token",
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first"], &[]).await;
    let text = fixture
        .chat(json!({"model":"alias","messages":[{"role":"user","content":"hi"}]}))
        .await;
    let text: Value = text.json().await.unwrap();
    assert_eq!(text["choices"][0]["message"]["content"], "春天");
    assert!(text.get("usage").is_none());
    let quota = fixture
        .chat(json!({"model":"alias","stream":true,"messages":[{"role":"user","content":"quota"}]}))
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first"], &[]).await;
    for case in ["complete", "early", "eof", "error"] {
        for streaming in [false, true] {
            let response = fixture.chat(json!({"model":"alias", "n":2, "stream":streaming, "messages":[{"role":"user","content":case}]})).await;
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
    let fixture = Fixture::start(Some(upstream), None, "").await;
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

    let mut generic = chat_body(false);
    generic["account_id"] = json!("second");
    generic["messages"][0]["content"] = json!("generic forbidden");
    let response = fixture
        .client
        .post(format!("{}/api/proxy/test", fixture.base))
        .json(&generic)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(fixture.proxy.observations.lock().unwrap()["second"]
        .tests
        .is_empty());
    for (id, status, expected) in [
        ("first", StatusCode::OK, "verified"),
        ("second", StatusCode::FORBIDDEN, "denied"),
    ] {
        let mut body = chat_body(false);
        body["account_id"] = json!(id);
        let result = fixture
            .client
            .post(format!("{}/api/proxy/test", fixture.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), status);
        assert_eq!(
            fixture.proxy.observations.lock().unwrap()[id].tests["mock-native"].0,
            expected
        );
    }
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
    assert!(status["account_status"]["first"]["model_tests"].is_null());
}

#[tokio::test]
async fn upstream_channel_rejection_preserves_code_and_request_id() {
    let upstream = Router::new().route("/v2/chat/completions", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["messages"][0]["role"], "developer");
        assert_eq!(body["reasoning_effort"], "max");
        (StatusCode::BAD_REQUEST, Json(json!({"code":11128,"message":"Illegal API invocation from an unapproved channel","requestId":"example-upstream-id"})))
    }));
    let fixture = Fixture::start(Some(upstream), None, "").await;
    fixture.configure(&["first", "second"], &[]).await;
    let response = fixture.chat(json!({"model":"alias","messages":[{"role":"developer","content":"example"}],"reasoning_effort":"max"})).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["upstream_code"], 11128);
    assert_eq!(body["error"]["upstream_request_id"], "example-upstream-id");
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("channel verification"));
    assert_eq!(
        fixture.proxy.metrics.lock().unwrap().recent[0]
            .account_id
            .as_deref(),
        Some("first")
    );
}

#[tokio::test]
async fn persistence_batches_and_ignores_observations_from_old_logins() {
    let fixture = Fixture::start(None, None, "").await;
    fixture.configure(&["first"], &[]).await;
    let account = fixture.proxy.find_account("first").unwrap();
    let path = fixture.proxy.directory.join("gateway-requests.json");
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
        Fixture::with_read_timeout(Some(upstream), None, "", Duration::from_millis(250)).await;
    fixture.configure(&["first"], &[]).await;
    for case in ["steady", "stalled"] {
        let response = fixture
            .chat(json!({
                "model":"alias","stream":true,"messages":[{"role":"user","content":case}]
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
async fn partial_settings_updates_hot_reload_key_and_survive_restart() {
    let fixture = Fixture::start(None, None, "original").await;
    let update = |patch| {
        fixture
            .client
            .post(format!("{}/api/proxy/settings", fixture.base))
            .json(&patch)
            .send()
    };
    let (key, tuning) = tokio::join!(
        update(json!({"api_key":"updated"})),
        update(json!({"read_timeout_seconds":11,"credit_refresh_minutes":25})),
    );
    assert_eq!(key.unwrap().status(), StatusCode::OK);
    assert_eq!(tuning.unwrap().status(), StatusCode::OK);
    let models = format!("{}/v1/models", fixture.base);
    for (value, expected) in [("original", 401), ("updated", 200)] {
        assert_eq!(
            fixture
                .client
                .get(&models)
                .bearer_auth(value)
                .send()
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let restarted = Server::new(fixture.proxy.directory.clone()).unwrap();
    let state = restarted.settings.lock().unwrap().clone();
    assert_eq!(state.api_key(), "updated");
    assert_eq!(state.read_timeout(), 11);
    assert_eq!(state.credit_refresh_minutes, 25);
    assert_eq!(
        update(json!({"api_key":""})).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        fixture.client.get(&models).send().await.unwrap().status(),
        StatusCode::OK
    );
}
