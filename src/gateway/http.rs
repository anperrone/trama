//! Local HTTP API: `POST /v1/messages` with `{"text": "...", "session": "optional-name"}`
//! answers `{"session": "...", "reply": "..."}`. Bound to loopback unless configured otherwise,
//! with an optional bearer token.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::Lanes;
use crate::config::{HttpConfig, secret};
use crate::permissions::DenyApprover;
use crate::session::sanitize_id;
use crate::workspace::Channel;

#[derive(Clone)]
struct AppState {
    lanes: Arc<Lanes>,
    token: Option<Arc<str>>,
}

#[derive(Deserialize)]
struct MessageRequest {
    text: String,
    #[serde(default)]
    session: Option<String>,
}

pub fn token(config: &HttpConfig) -> Result<Option<String>> {
    config
        .token_env
        .as_deref()
        .map(|var| secret(var, "HTTP API token"))
        .transpose()
}

pub async fn bind(config: &HttpConfig) -> Result<TcpListener> {
    TcpListener::bind(&config.bind)
        .await
        .with_context(|| format!("cannot listen on {}", config.bind))
}

/// Compares without stopping at the first difference, so timing does not leak the token.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn authorized(headers: &HeaderMap, token: Option<&str>) -> bool {
    let Some(expected) = token else { return true };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|given| same(given.as_bytes(), expected.as_bytes()))
}

fn error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error": message.into()})))
}

async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MessageRequest>,
) -> (StatusCode, Json<Value>) {
    if !authorized(&headers, state.token.as_deref()) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong token");
    }
    if request.text.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "`text` is empty");
    }
    let name = request.session.as_deref().unwrap_or("default");
    let session = sanitize_id(&format!("http-{}", name.strip_prefix("http-").unwrap_or(name)));
    // Nobody can confirm over HTTP: what no allow rule covers is denied.
    match state
        .lanes
        .send(&session, Channel::Http, Arc::new(DenyApprover), request.text)
        .await
    {
        Ok(reply) => (
            StatusCode::OK,
            Json(json!({"session": session, "reply": reply.trim_end()})),
        ),
        Err(failure) => {
            super::log(&format!("http: {failure:#}"));
            error(StatusCode::INTERNAL_SERVER_ERROR, "could not process message")
        }
    }
}

pub fn router(lanes: Arc<Lanes>, token: Option<String>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/messages", post(messages))
        .with_state(AppState {
            lanes,
            token: token.map(Arc::from),
        })
}

pub async fn serve(listener: TcpListener, lanes: Arc<Lanes>, token: Option<String>) {
    if token.as_deref().is_none_or(str::is_empty) && !listener.local_addr().is_ok_and(|addr| addr.ip().is_loopback()) {
        super::log("http: refusing to serve a non-loopback listener without a token");
        return;
    }
    if let Err(failure) = axum::serve(listener, router(lanes, token)).await {
        super::log(&format!("http: {failure}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn without_a_configured_token_every_request_passes() {
        assert!(authorized(&headers(None), None));
    }

    #[test]
    fn with_a_token_only_the_exact_bearer_passes() {
        assert!(authorized(&headers(Some("Bearer secret")), Some("secret")));
        assert!(!authorized(&headers(None), Some("secret")));
        assert!(!authorized(&headers(Some("Bearer secre")), Some("secret")));
        assert!(!authorized(&headers(Some("Bearer secrets")), Some("secret")));
        assert!(!authorized(&headers(Some("secret")), Some("secret")));
        assert!(!authorized(&headers(Some("Bearer ")), Some("secret")));
    }
}
