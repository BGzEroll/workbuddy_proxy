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
        let mut server = Server::new(directory.path().into(), key.into()).unwrap();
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
        server
            .upstreams
            .extend([("first".into(), primary), ("second".into(), secondary)]);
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
        let response = self.client.post(format!("{}/api/proxy/settings", self.base))
            .json(&json!({
                "models":[{"id":"alias","upstream_model":"mock-native","provider":"cn","enabled":true,"account_ids":accounts}],
                "disabled_accounts":disabled,
            }))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn chat(&self, body: Value) -> HttpResponse {
        let mut req = self
            .client
            .post(format!("{}/v1/chat/completions", self.base))
            .json(&body);
        if !self.proxy.key.is_empty() {
            req = req.bearer_auth(&self.proxy.key);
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
    let state: Metrics =
        read_state(&fixture.proxy.directory.join("gateway-requests.json")).unwrap();
    assert_eq!(state.requests, 2);
    assert_eq!(state.recent[0].cached_tokens, Some(10));
    let saved: Settings = read_state(&fixture.proxy.directory.join("gateway.json")).unwrap();
    assert_eq!(saved.models[0].id, "alias");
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

    let invalid = fixture.client.post(format!("{}/api/proxy/settings", fixture.base))
        .json(&json!({"models":[{"id":"alias","upstream_model":"mock-native","provider":"cn","enabled":true,"account_ids":["overseas"]}]}))
        .send().await.unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        fixture
            .chat(json!({"model":"unknown","messages":[]}))
            .await
            .status(),
        StatusCode::NOT_FOUND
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
fn legacy_single_account_is_loaded_as_an_ordered_list() {
    let model: Model = serde_json::from_value(json!({"id":"demo","upstream_model":"demo","provider":"cn","account_id":"one","enabled":true})).unwrap();
    assert_eq!(model.account_ids, ["one"]);
    assert_eq!(
        serde_json::to_value(model).unwrap()["account_ids"],
        json!(["one"])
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
