use axum::{
    body::Body,
    extract::Request,
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use wb_switch_core::modules::{oauth, variant::WbVariant};

#[derive(RustEmbed)]
#[folder = "../../dist/"]
struct Web;

pub fn oauth_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/oauth/start", post(oauth_start))
        .route("/api/oauth/status/:login_id", get(oauth_status))
}

#[derive(Deserialize)]
struct Login {
    variant: WbVariant,
}

async fn oauth_start(Json(login): Json<Login>) -> Response {
    match oauth::oauth_start(login.variant).await {
        Ok(flow) => Json(flow).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": error }))).into_response(),
    }
}

async fn oauth_status(axum::extract::Path(login_id): axum::extract::Path<String>) -> Json<Value> {
    Json(oauth::oauth_poll(&login_id).await)
}

pub async fn server_static_handler(request: Request) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = request.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let Some(file) = Web::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let content_type = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    };
    (
        [(header::CONTENT_TYPE, content_type)],
        Body::from(file.data.into_owned()),
    )
        .into_response()
}
