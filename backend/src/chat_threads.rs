//! Account-scoped general text conversations. No workspace access.
use crate::{
    ai_providers::{self, Settings, valid_id},
    auth::AuthConfig,
    auth_session::error,
    model_router,
    store::{AuthStore, StoreError},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(crate) const MAX_THREADS: i64 = 100;
pub(crate) const MAX_TURNS: i64 = 200;
pub(crate) const LEASE_MS: i64 = 120_000;
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Thread {
    pub id: String,
    pub title: String,
    pub model: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub workspace_key: String,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ThreadError {
    Missing,
    Busy,
    Limit,
    RouteChanged,
    Duplicate,
    Storage,
}
impl From<StoreError> for ThreadError {
    fn from(_: StoreError) -> Self {
        Self::Storage
    }
}
impl ThreadError {
    pub fn response(self) -> Response {
        let (status, code) = match self {
            Self::Missing => (StatusCode::NOT_FOUND, "thread_not_found"),
            Self::Busy => (StatusCode::CONFLICT, "thread_busy"),
            Self::Limit => (StatusCode::CONFLICT, "thread_limit_reached"),
            Self::RouteChanged => (StatusCode::CONFLICT, "thread_model_or_endpoint_changed"),
            Self::Duplicate => (StatusCode::CONFLICT, "chat_request_already_attempted"),
            Self::Storage => (StatusCode::SERVICE_UNAVAILABLE, "chat_storage_unavailable"),
        };
        error(status, code)
    }
}
#[derive(Serialize)]
pub(crate) struct Message {
    pub role: &'static str,
    pub content: String,
}
pub(crate) struct ReservedTurn {
    pub history: Vec<Message>,
}
pub(crate) fn binding(s: &Settings) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&["beta-chat-endpoint-v1", &s.base_url, &s.protocol]).expect("strings"),
    ))
}
fn valid_title(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && s.len() <= 240 && !s.chars().any(char::is_control)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Create {
    model: String,
    #[serde(default)]
    workspace_key: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    title: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryQuery {
    thread_id: String,
    before: Option<i64>,
    limit: Option<u8>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestQuery {
    thread_id: String,
    request_id: String,
}
pub(crate) fn valid_request_id(id: &str) -> bool {
    (16..=96).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoryPage {
    pub messages: Vec<Message>,
    pub next_before: Option<i64>,
    pub limit: i64,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestOutcome {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}
pub(crate) fn request_state(saved: bool, active: bool, attempted: bool) -> &'static str {
    if saved {
        "completed"
    } else if active {
        "active"
    } else if attempted {
        "not_saved"
    } else {
        "unknown"
    }
}
pub async fn request_status(
    State(c): State<AuthConfig>,
    h: HeaderMap,
    query: Result<Query<RequestQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (s, u) = match account(&c, &h, false).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let Ok(Query(q)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_chat_request");
    };
    if !valid_id(&q.thread_id) || !valid_request_id(&q.request_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_chat_request");
    }
    let rid = crate::chat_stream::request_id(&u, &q.request_id);
    match s.chat_request_outcome(&u, &q.thread_id, &rid).await {
        Ok(o) => ai_providers::response(StatusCode::OK, json!(o)),
        Err(e) => e.response(),
    }
}
async fn account(
    config: &AuthConfig,
    headers: &HeaderMap,
    write: bool,
) -> Result<(Arc<AuthStore>, String), Box<Response>> {
    ai_providers::account(config, headers, write).await
}
pub async fn list(State(c): State<AuthConfig>, h: HeaderMap) -> Response {
    let (s, u) = match account(&c, &h, false).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    match s.chat_threads(&u).await {
        Ok(t) => ai_providers::response(StatusCode::OK, json!({"threads":t})),
        Err(e) => e.response(),
    }
}
pub async fn create(
    State(c): State<AuthConfig>,
    h: HeaderMap,
    body: Result<Json<Create>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (s, u) = match account(&c, &h, true).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_request");
    };
    if !body.workspace_key.is_empty() {
        return error(StatusCode::BAD_REQUEST, "general_text_thread_only");
    }
    let route = match model_router::resolve(&s, &u, &body.model).await {
        Ok(r) => r,
        Err(e) => return e.response(),
    };
    match s
        .create_chat_thread(&u, &body.model, &binding(&route.snapshot.provider.settings))
        .await
    {
        Ok(t) => ai_providers::response(StatusCode::CREATED, json!({"thread":t})),
        Err(e) => e.response(),
    }
}
pub async fn rename(
    State(c): State<AuthConfig>,
    h: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Rename>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (s, u) = match account(&c, &h, true).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    if !valid_id(&id) {
        return ThreadError::Missing.response();
    }
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_request");
    };
    let title = body.title.trim();
    if !valid_title(title) {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_title");
    }
    match s.rename_chat_thread(&u, &id, title).await {
        Ok(t) => ai_providers::response(StatusCode::OK, json!({"thread":t})),
        Err(e) => e.response(),
    }
}
pub async fn delete(State(c): State<AuthConfig>, h: HeaderMap, Path(id): Path<String>) -> Response {
    let (s, u) = match account(&c, &h, true).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    if !valid_id(&id) {
        return ThreadError::Missing.response();
    }
    match s.remove_chat_thread(&u, &id, true).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.response(),
    }
}
pub async fn history(
    State(c): State<AuthConfig>,
    h: HeaderMap,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (s, u) = match account(&c, &h, false).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let Ok(Query(q)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_request");
    };
    if !valid_id(&q.thread_id) {
        return ThreadError::Missing.response();
    }
    let limit = i64::from(q.limit.unwrap_or(25));
    if !(1..=25).contains(&limit) || q.before.is_some_and(|n| n <= 0) {
        return error(StatusCode::BAD_REQUEST, "invalid_history_cursor");
    }
    match s.chat_history_page(&u, &q.thread_id, q.before, limit).await {
        Ok(m) => ai_providers::response(StatusCode::OK, json!(m)),
        Err(e) => e.response(),
    }
}
pub async fn clear(
    State(c): State<AuthConfig>,
    h: HeaderMap,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (s, u) = match account(&c, &h, true).await {
        Ok(x) => x,
        Err(r) => return *r,
    };
    let Ok(Query(q)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_request");
    };
    if !valid_id(&q.thread_id) {
        return ThreadError::Missing.response();
    }
    if q.before.is_some() || q.limit.is_some() {
        return error(StatusCode::BAD_REQUEST, "invalid_thread_request");
    }
    match s.remove_chat_thread(&u, &q.thread_id, false).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.response(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_state_never_claims_unsaved_completion() {
        assert_eq!(request_state(true, false, true), "completed");
        assert_eq!(request_state(false, true, true), "active");
        assert_eq!(request_state(false, false, true), "not_saved");
        assert_eq!(request_state(false, false, false), "unknown");
        assert!(valid_request_id("fixture-request-12345"));
        for bad in ["short", "unsafe/request/id", "request id with spaces"] {
            assert!(!valid_request_id(bad));
        }
    }
    #[test]
    fn titles_are_bounded() {
        assert!(valid_title("Hội thoại mới"));
        assert!(!valid_title(""));
        assert!(!valid_title("a\nb"));
        assert!(!valid_title(&"x".repeat(241)));
    }
    #[tokio::test]
    async fn thread_routes_deny_unauthenticated() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::router_with_auth(AuthConfig {
            secure_cookies: false,
            store: None,
            binding_secret: None,
            admin_emails: vec![],
            mailer: None,
        });
        let id = "a".repeat(32);
        for (method, path) in [
            ("GET", "/api/v1/dashboard/chat/threads".into()),
            (
                "GET",
                format!("/api/v1/dashboard/chat/request?threadId={id}&requestId=abcdefghijklmnop"),
            ),
            ("POST", "/api/v1/dashboard/chat/threads".into()),
            ("PATCH", format!("/api/v1/dashboard/chat/threads/{id}")),
            ("DELETE", format!("/api/v1/dashboard/chat/threads/{id}")),
            (
                "GET",
                format!("/api/v1/dashboard/chat/history?threadId={id}"),
            ),
            (
                "DELETE",
                format!("/api/v1/dashboard/chat/history?threadId={id}"),
            ),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }
    }
}
