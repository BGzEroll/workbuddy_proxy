use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::{ApiError, Gateway};

const COOKIE: &str = "wb_admin";
const SESSION_TTL: Duration = Duration::from_secs(8 * 3600);

fn matches(secret: &str, provided: &str) -> bool {
    bool::from(secret.as_bytes().ct_eq(provided.as_bytes()))
}

pub async fn require_key(
    State(gateway): State<Gateway>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let key = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, key)| key);
    if !key.is_some_and(|key| matches(&gateway.key, key)) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "Invalid gateway API key",
        ));
    }
    Ok(next.run(request).await)
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(name, token)| (name == COOKIE).then_some(token))
}

pub async fn require_admin(
    State(gateway): State<Gateway>,
    request: Request,
    next: Next,
) -> Response {
    if session_cookie(request.headers()).is_some_and(|token| {
        gateway
            .sessions
            .lock()
            .unwrap()
            .get(token)
            .is_some_and(|expires| *expires > Instant::now())
    }) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "请登录管理后台"})),
        )
            .into_response()
    }
}

#[derive(Deserialize)]
pub struct Login {
    password: String,
}

fn cookie(token: &str, max_age: u64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{COOKIE}={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}")
}

pub async fn login(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    Json(login): Json<Login>,
) -> Response {
    if !matches(&gateway.password, &login.password) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "密码错误"}))).into_response();
    }
    let token = Uuid::new_v4().simple().to_string();
    let mut sessions = gateway.sessions.lock().unwrap();
    let now = Instant::now();
    sessions.retain(|_, expires| *expires > now);
    if let Some(previous) = session_cookie(&headers) {
        sessions.remove(previous);
    }
    sessions.insert(token.clone(), now + SESSION_TTL);
    (
        [(
            header::SET_COOKIE,
            cookie(&token, SESSION_TTL.as_secs(), gateway.secure_cookie),
        )],
        Json(json!({"ok": true})),
    )
        .into_response()
}

pub async fn logout(State(gateway): State<Gateway>, headers: HeaderMap) -> Response {
    if let Some(token) = session_cookie(&headers) {
        gateway.sessions.lock().unwrap().remove(token);
    }
    (
        [(header::SET_COOKIE, cookie("", 0, gateway.secure_cookie))],
        Json(json!({"ok": true})),
    )
        .into_response()
}
