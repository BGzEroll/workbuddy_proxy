use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use futures_util::future::join;
use reqwest::Response as HttpResponse;

use super::*;

struct Fixture {
    gateway: Gateway,
    client: Client,
    base: String,
    server: tokio::task::JoinHandle<()>,
    upstream: Option<tokio::task::JoinHandle<()>>,
    _directory: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        if let Some(upstream) = &self.upstream {
            upstream.abort();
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
    async fn start(upstream: Option<Router>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (mock, upstream) = match upstream {
            Some(app) => {
                let (url, task) = listen(app).await;
                (url, Some(task))
            }
            None => {
                let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                (format!("http://{}", socket.local_addr().unwrap()), None)
            }
        };
        let gateway = Server::new(ServerOptions {
            key: "gateway-secret".into(),
            password: "admin-secret".into(),
            secure_cookie: false,
            mock: Some(Url::parse(&mock).unwrap()),
            directory: directory.path().into(),
            max_concurrency: 2,
            account_concurrency: 1,
            timeout: Duration::from_secs(3),
        })
        .unwrap();
        let (base, server) = listen(routes(gateway.clone())).await;
        Self {
            gateway,
            base,
            server,
            upstream,
            _directory: directory,
            client: Client::builder().no_proxy().build().unwrap(),
        }
    }

    async fn login(&self) -> String {
        let response = self
            .client
            .post(format!("{}/api/gateway/login", self.base))
            .json(&json!({"password": "admin-secret"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        cookie.split(';').next().unwrap().into()
    }

    async fn configure(&self, cookie: &str) {
        let response = self.client.post(format!("{}/api/gateway/settings", self.base))
            .header(header::COOKIE, cookie)
            .json(&json!({"models": [{"id":"alias","upstream_model":"mock-native","provider":"mock","enabled":true,"source":"test"}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn chat(&self, body: Value) -> HttpResponse {
        self.client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth("gateway-secret")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn wait_for_log(&self, code: u16) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if self
                    .gateway
                    .metrics
                    .lock()
                    .unwrap()
                    .recent
                    .iter()
                    .any(|entry| entry.status == code)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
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
    let fixture = Fixture::start(Some(upstream)).await;
    let cookie = fixture.login().await;
    fixture.configure(&cookie).await;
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
    fixture.wait_for_log(200).await;
    let state: Metrics =
        read_state(&fixture.gateway.directory.join("gateway-requests.json")).unwrap();
    assert_eq!(state.requests, 2);
    assert_eq!(state.recent[0].cached_tokens, Some(10));
    let saved: Settings = read_state(&fixture.gateway.directory.join("gateway.json")).unwrap();
    assert_eq!(saved.models[0].id, "alias");
}

#[tokio::test]
async fn auth_separates_admin_and_gateway_keys() {
    let fixture = Fixture::start(None).await;
    let unauthorized = fixture
        .client
        .get(format!("{}/v1/models", fixture.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    for path in ["accounts", "gateway/status", "gateway/settings"] {
        let response = fixture
            .client
            .get(format!("{}/api/{path}", fixture.base))
            .bearer_auth("gateway-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let cookie = fixture.login().await;
    for path in ["export-accounts", "oauth/start", "refresh-token"] {
        let response = fixture
            .client
            .post(format!("{}/api/{path}", fixture.base))
            .bearer_auth("gateway-secret")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let models = fixture
        .client
        .get(format!("{}/v1/models", fixture.base))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(models.status(), StatusCode::UNAUTHORIZED);
    let desktop = fixture
        .client
        .post(format!("{}/api/export-accounts-to-path", fixture.base))
        .header(header::COOKIE, &cookie)
        .json(&json!({"path":"/tmp/wb-should-not-exist"}))
        .send()
        .await
        .unwrap();
    assert_eq!(desktop.status(), StatusCode::NOT_FOUND);
    let missing = fixture.chat(chat_body(false)).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    fixture.configure(&cookie).await;
    let models: Value = fixture
        .client
        .get(format!("{}/v1/models", fixture.base))
        .bearer_auth("gateway-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "alias");
    let failed = fixture.chat(chat_body(false)).await;
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        failed.json::<Value>().await.unwrap()["error"]["type"],
        "upstream_connection_error"
    );
    let response = fixture
        .client
        .post(format!("{}/api/gateway/logout", fixture.base))
        .header(header::COOKIE, &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = fixture
        .client
        .get(format!("{}/api/accounts", fixture.base))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upstream_429_preserves_retry_after_and_does_not_retry() {
    let hit = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream = Router::new().route("/v2/chat/completions", post({
        let hit = hit.clone();
        move || async move {
            hit.fetch_add(1, Ordering::Relaxed);
            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "10")],
                Json(json!({"error":{"type":"rate_limit_exceeded","message":"sensitive-account-value"}})))
        }
    }));
    let fixture = Fixture::start(Some(upstream)).await;
    fixture.configure(&fixture.login().await).await;
    let first = fixture.chat(chat_body(false)).await;
    assert_eq!(first.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(first.headers()[header::RETRY_AFTER], "10");
    assert!(!first.text().await.unwrap().contains("sensitive"));
    let second = fixture.chat(chat_body(false)).await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hit.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn client_disconnect_cancels_stream_and_releases_concurrency_slot() {
    struct Active(Arc<AtomicBool>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    let active = Arc::new(AtomicBool::new(false));
    let upstream = Router::new().route(
        "/v2/chat/completions",
        post({
            let active = active.clone();
            move || async move {
                active.store(true, Ordering::Relaxed);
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
    let fixture = Fixture::start(Some(upstream)).await;
    fixture.configure(&fixture.login().await).await;
    let first = fixture.chat(chat_body(true)).await;
    assert_eq!(first.status(), StatusCode::OK);
    let (a, b) = join(
        fixture.chat(chat_body(true)),
        fixture.chat(chat_body(false)),
    )
    .await;
    assert_eq!(a.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(b.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(active.load(Ordering::Relaxed));
    drop(first);
    fixture.wait_for_log(499).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while active.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let next = fixture.chat(chat_body(true)).await;
    assert_eq!(next.status(), StatusCode::OK);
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
    let fixture = Fixture::start(Some(upstream)).await;
    fixture.configure(&fixture.login().await).await;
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
