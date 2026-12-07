//! Explicit, opt-in BYOK text chat with optional owned durable threads.
use crate::{
    ai_providers::{self, ProviderKey, Settings},
    auth::AuthConfig,
    auth_session::error,
    chat_threads, model_router,
    provider_stream::{Decoder, Item},
    provider_transport::{self, ProbeError},
    store::{AuthStore, ChatUsageEvent, now_millis},
};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, SemaphorePermit};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_INPUT: usize = 32 * 1024;
const MAX_TOKENS: u32 = 2048;
pub(crate) static ACTIVE: Semaphore = Semaphore::const_new(4);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: String,
    content: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatInput {
    request_id: String,
    model: String,
    message: String,
    #[serde(default)]
    history: Vec<Message>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    context_mode: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatQuery {
    stream: Option<u8>,
}
impl ChatInput {
    fn tool_preview(&self) -> bool {
        matches!(
            self.mode.as_deref(),
            Some("tool_preview" | "tool_preview_native")
        )
    }
    fn native_preview(&self) -> bool {
        self.mode.as_deref() == Some("tool_preview_native")
    }
    fn valid(&self) -> bool {
        chat_threads::valid_request_id(&self.request_id)
            && model_router::Selection::parse(&self.model).is_some()
            && self.thread_id.as_deref().is_none_or(ai_providers::valid_id)
            && (self.mode.as_deref().unwrap_or("ask") == "ask"
                || (self.tool_preview()
                    && self.thread_id.is_none()
                    && self.history.is_empty()
                    && self.context_mode.as_deref().unwrap_or("off") == "off"))
            && matches!(
                self.context_mode.as_deref().unwrap_or("off"),
                "off" | "smart"
            )
            && !self.message.trim().is_empty()
            && self.message.len() <= 8192
            && self.history.len() <= 50
            && (self.thread_id.is_some() || self.history.len() <= 20)
            && (self.thread_id.is_some() || self.history.len().is_multiple_of(2))
            && (self.thread_id.is_some()
                || (self.history.iter().enumerate().all(|(i, m)| {
                    m.role == (if i % 2 == 0 { "user" } else { "assistant" })
                        && !m.content.trim().is_empty()
                        && m.content.len() <= 8192
                }) && self.history.iter().map(|m| m.content.len()).sum::<usize>()
                    + self.message.len()
                    <= MAX_INPUT))
    }
}
fn bounded_history(history: Vec<chat_threads::Message>, message_len: usize) -> Vec<Message> {
    let mut remaining = MAX_INPUT.saturating_sub(message_len);
    let mut pairs = Vec::new();
    for pair in history.as_chunks::<2>().0.iter().rev() {
        let bytes = pair[0].content.len() + pair[1].content.len();
        if pair[0].role != "user" || pair[1].role != "assistant" || bytes > remaining {
            break;
        }
        remaining -= bytes;
        pairs.push(pair);
    }
    pairs
        .into_iter()
        .rev()
        .flat_map(|pair| {
            pair.iter().map(|m| Message {
                role: m.role.into(),
                content: m.content.clone(),
            })
        })
        .collect()
}
pub(crate) fn request_id(user: &str, id: &str) -> String {
    let canonical = serde_json::to_vec(&["beta-stateless-chat-v1", user, id]).expect("strings");
    hex::encode(Sha256::digest(canonical))
}
fn request_body(
    s: &Settings,
    model: &str,
    key: &str,
    input: &ChatInput,
) -> Result<(HeaderMap, Value), ProbeError> {
    let (mut headers, _) = provider_transport::request_parts(s, model, key)?;
    headers.insert(
        header::ACCEPT,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    let mut messages: Vec<Value> = input
        .history
        .iter()
        .map(|m| json!({"role":m.role,"content":m.content}))
        .collect();
    messages.push(json!({"role":"user","content":input.message}));
    let mut body = match s.protocol.as_str() {
        "chat_completions" => {
            json!({"model":model,"messages":messages,"max_tokens":MAX_TOKENS,"stream":true,"stream_options":{"include_usage":true}})
        }
        "responses" => {
            json!({"model":model,"input":messages,"max_output_tokens":MAX_TOKENS,"stream":true,"store":false})
        }
        "anthropic_messages" => {
            json!({"model":model,"messages":messages,"max_tokens":MAX_TOKENS,"stream":true})
        }
        _ => return Err(ProbeError::NetworkPolicy),
    };
    if input.tool_preview() {
        body["tools"] = crate::chat_tools::schema(&s.protocol)?;
        match s.protocol.as_str() {
            "chat_completions" | "responses" => {
                body["tool_choice"] = json!("auto");
                body["parallel_tool_calls"] = json!(false);
            }
            "anthropic_messages" => {
                body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
            }
            _ => return Err(ProbeError::Response),
        }
    }
    Ok((headers, body))
}
fn event(name: &str, value: Value) -> Event {
    Event::default().event(name).data(value.to_string())
}
fn sse_error(code: &str) -> Event {
    event("error", json!({"error":code}))
}
struct StreamState {
    response: reqwest::Response,
    decoder: Decoder,
    store: Arc<AuthStore>,
    user: String,
    model: String,
    protocol: String,
    event_id: String,
    thread_id: Option<String>,
    user_text: String,
    assistant_text: String,
    tool_preview: bool,
    native_preview: bool,
    approval_context: Option<crate::chat_approvals::PreviewContext>,
    _permit: SemaphorePermit<'static>,
}
pub(crate) async fn read_item(
    response: &mut reqwest::Response,
    decoder: &mut Decoder,
    idle: Duration,
) -> Result<Item, &'static str> {
    loop {
        match decoder.next() {
            Ok(Some(item)) => return Ok(item),
            Ok(None) => {}
            Err(e) => return Err(e.code()),
        }
        match tokio::time::timeout(idle, response.chunk()).await {
            Ok(Ok(Some(chunk))) => decoder.push(&chunk).map_err(|e| e.code())?,
            Ok(Ok(None)) => return Err("chat_stream_incomplete"),
            Ok(Err(e)) => return Err(provider_transport::transport_error(e).code()),
            Err(_) => return Err("provider_timeout"),
        }
    }
}
async fn next_event(mut state: StreamState) -> (Event, Option<StreamState>) {
    match read_item(&mut state.response, &mut state.decoder, IDLE_TIMEOUT).await {
        Ok(Item::Delta(text)) => {
            state.assistant_text.push_str(&text);
            (event("delta", json!({"delta":text})), Some(state))
        }
        Ok(Item::Done) => {
            let proposal = match state.decoder.proposal() {
                Ok(p) => p,
                Err(e) => return (sse_error(e.code()), None),
            };
            if proposal.is_some() && (!state.tool_preview || state.thread_id.is_some()) {
                return (sse_error("unexpected_tool_proposal"), None);
            }
            if let Some(id) = &state.thread_id
                && let Err(e) = state
                    .store
                    .finish_chat_turn(
                        &state.user,
                        id,
                        &state.event_id,
                        &state.user_text,
                        &state.assistant_text,
                        state.decoder.truncated(),
                    )
                    .await
            {
                let _ = state
                    .store
                    .release_chat_turn(&state.user, id, &state.event_id)
                    .await;
                return (
                    sse_error(match e {
                        chat_threads::ThreadError::Busy => "thread_lease_expired",
                        _ => "chat_persistence_failed",
                    }),
                    None,
                );
            }
            let usage = state.decoder.usage();
            let recorded = if let Some(u) = usage {
                let e = ChatUsageEvent {
                    event_id: &state.event_id,
                    user_id: &state.user,
                    thread_id: state.thread_id.as_deref().unwrap_or(""),
                    model: &state.model,
                    protocol: &state.protocol,
                    input_tokens: u.input,
                    output_tokens: u.output,
                    total_tokens: u.total,
                    created_at: now_millis(),
                };
                matches!(
                    tokio::time::timeout(Duration::from_secs(3), state.store.record_chat_usage(&e))
                        .await,
                    Ok(Ok(true))
                )
            } else {
                false
            };
            let native_context = if state.native_preview && proposal.is_some() {
                match state.decoder.native_context(&state.user_text) {
                    Some(c) => Some(c),
                    None => return (sse_error("native_tool_context_unsupported"), None),
                }
            } else {
                None
            };
            let approval = match (&state.approval_context, &proposal) {
                (Some(ctx), Some(p)) => match tokio::time::timeout(
                    Duration::from_secs(5),
                    crate::chat_approvals::issue(
                        ctx,
                        &state.user,
                        &state.event_id,
                        p,
                        native_context,
                    ),
                )
                .await
                {
                    Ok(Ok(value)) => value,
                    Ok(Err(_)) | Err(_) => return (sse_error("tool_approval_unavailable"), None),
                },
                _ => None,
            };
            (
                event(
                    "done",
                    json!({"usageRecorded":recorded,"persistent":state.thread_id.is_some(),"threadId":state.thread_id,"tool_calls":[],"truncated":state.decoder.truncated(),"toolPreview":state.tool_preview,"toolProposal":proposal,"approval":approval,"executionStarted":false,"approvalGranted":false}),
                ),
                None,
            )
        }
        Err(code) => {
            if let Some(id) = &state.thread_id {
                let _ = state
                    .store
                    .release_chat_turn(&state.user, id, &state.event_id)
                    .await;
            }
            (sse_error(code), None)
        }
    }
}
pub async fn chat(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    query: Result<Query<ChatQuery>, axum::extract::rejection::QueryRejection>,
    body: Result<Json<ChatInput>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (store, user, session) = match ai_providers::account_session(&config, &headers, true).await
    {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let (Ok(Query(query)), Ok(Json(mut input))) = (query, body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_chat_request");
    };
    if query.stream != Some(1)
        || !input.valid()
        || headers
            .get("x-codelocal-request-id")
            .is_some_and(|h| h.to_str().ok() != Some(input.request_id.as_str()))
    {
        return error(StatusCode::BAD_REQUEST, "general_text_ask_stream_only");
    }
    if std::env::var("CODELOCAL_BETA_CHAT_STREAM").as_deref() != Ok("1") {
        return error(StatusCode::SERVICE_UNAVAILABLE, "beta_chat_stream_disabled");
    }
    let tool_preview = input.tool_preview();
    let native_preview = input.native_preview();
    if native_preview && !crate::chat_native::enabled() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "beta_native_tool_context_disabled",
        );
    }
    if tool_preview && std::env::var("CODELOCAL_BETA_TOOL_PREVIEW").as_deref() != Ok("1") {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "beta_tool_preview_disabled",
        );
    }
    let route = match model_router::resolve(&store, &user, &input.model).await {
        Ok(r) => r,
        Err(e) => return e.response(),
    };
    let Some(key) = ProviderKey::from_env() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "secure_provider_storage_not_configured",
        );
    };
    let s = &route.snapshot.provider.settings;
    let plain = match key.open(
        &user,
        &route.snapshot.provider.id,
        s,
        &route.snapshot.sealed,
    ) {
        Ok(p) => p,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_credential_unavailable",
            );
        }
    };
    let Ok(secret) = std::str::from_utf8(&plain) else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_credential_unavailable",
        );
    };

    for (scope, subject, limit) in [
        ("beta-chat-account", user.as_str(), 10),
        ("beta-chat-global", "all", 60),
    ] {
        match store.rate_limit(scope, subject, limit, 60).await {
            Ok(true) => {}
            Ok(false) => return error(StatusCode::TOO_MANY_REQUESTS, "chat_rate_limited"),
            Err(_) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "chat_rate_limiter_unavailable",
                );
            }
        }
    }
    let Ok(permit) = ACTIVE.try_acquire() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "chat_stream_busy");
    };
    let event_id = request_id(&user, &input.request_id);
    // Fail closed for repeated request IDs; no automatic rebilling on retry.
    // A failed/cancelled attempt consumes its ID for this Redis TTL.
    match store
        .rate_limit("beta-chat-request", &event_id, 1, 86400)
        .await
    {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::CONFLICT, "chat_request_already_attempted"),
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "chat_dedup_unavailable"),
    }
    let url = match provider_transport::endpoint(s) {
        Ok(u) => u,
        Err(e) => return error(StatusCode::BAD_GATEWAY, e.code()),
    };
    let client = match provider_transport::pinned_client(&url, REQUEST_TIMEOUT).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::BAD_GATEWAY, e.code()),
    };
    // Reserve only after network policy validation; ignore all client history
    // for durable threads. Select a contiguous suffix of complete server turns.
    if let Some(id) = &input.thread_id {
        let reserved = match store
            .reserve_chat_turn(
                &user,
                id,
                &input.model,
                &chat_threads::binding(s),
                &event_id,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return e.response(),
        };
        input.history = bounded_history(reserved.history, input.message.len());
    }
    let (request_headers, request_body) = match request_body(s, &route.model, secret, &input) {
        Ok(p) => p,
        Err(e) => {
            if let Some(id) = &input.thread_id {
                let _ = store.release_chat_turn(&user, id, &event_id).await;
            }
            return error(StatusCode::BAD_REQUEST, e.code());
        }
    };
    drop(plain);
    let response = match tokio::time::timeout(
        IDLE_TIMEOUT,
        client
            .post(url)
            .headers(request_headers)
            .json(&request_body)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            if let Some(id) = &input.thread_id {
                let _ = store.release_chat_turn(&user, id, &event_id).await;
            }
            return error(
                StatusCode::BAD_GATEWAY,
                provider_transport::transport_error(e).code(),
            );
        }
        Err(_) => {
            if let Some(id) = &input.thread_id {
                let _ = store.release_chat_turn(&user, id, &event_id).await;
            }
            return error(StatusCode::GATEWAY_TIMEOUT, "provider_timeout");
        }
    };
    if !response.status().is_success() {
        if let Some(id) = &input.thread_id {
            let _ = store.release_chat_turn(&user, id, &event_id).await;
        }
        return error(StatusCode::BAD_GATEWAY, "provider_upstream_rejected");
    }
    if !response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"))
        })
    {
        if let Some(id) = &input.thread_id {
            let _ = store.release_chat_turn(&user, id, &event_id).await;
        }
        return error(StatusCode::BAD_GATEWAY, "provider_invalid_stream");
    }
    let approval_context = tool_preview.then(|| crate::chat_approvals::PreviewContext {
        config,
        headers,
        session,
        selection: input.model.clone(),
        endpoint: chat_threads::binding(s),
    });
    let state = StreamState {
        response,
        decoder: if tool_preview {
            Decoder::with_tools(&s.protocol)
        } else {
            Decoder::new(&s.protocol)
        },
        store,
        user,
        model: route.model,
        protocol: s.protocol.clone(),
        event_id,
        thread_id: input.thread_id,
        user_text: input.message,
        assistant_text: String::new(),
        tool_preview,
        native_preview,
        approval_context,
        _permit: permit,
    };
    // Pull-based stream owns response and permit: dropping downstream drops
    // both. No spawned producer or detached background generation.
    let stream = stream::unfold(Some(state), |state| async move {
        let (event, next) = next_event(state?).await;
        Some((Ok::<_, Infallible>(event), next))
    });
    let mut res = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        )
        .into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    res.headers_mut().insert(
        "x-accel-buffering",
        axum::http::HeaderValue::from_static("no"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    fn input() -> ChatInput {
        serde_json::from_value(json!({"requestId":"a".repeat(32),"model":format!("byo:{}:vendor/model","b".repeat(32)),"message":"Hello","history":[{"role":"user","content":"Hi"},{"role":"assistant","content":"Hello"}]})).unwrap()
    }
    #[test]
    fn validates_only_bounded_stateless_text() {
        let mut i = input();
        assert!(i.valid());
        i.thread_id = Some("thread".into());
        assert!(!i.valid());
        i = input();
        i.mode = Some("agent".into());
        assert!(!i.valid());
        i = input();
        i.context_mode = Some("smart".into());
        assert!(i.valid());
        i.context_mode = Some("aggressive".into());
        assert!(!i.valid());
        i = input();
        i.history[0].role = "system".into();
        assert!(!i.valid());
        i = input();
        i.message = "x".repeat(8193);
        assert!(!i.valid());
        assert_ne!(
            request_id("user", "same-id"),
            request_id("guest", "same-id")
        );
    }
    #[test]
    fn server_history_keeps_contiguous_complete_recent_pairs() {
        let pair = |s: &str| {
            [
                chat_threads::Message {
                    role: "user",
                    content: s.into(),
                },
                chat_threads::Message {
                    role: "assistant",
                    content: s.into(),
                },
            ]
        };
        let mut history = Vec::from(pair(&"x".repeat(MAX_INPUT)));
        history.extend(pair("recent"));
        let result = bounded_history(history, 8192);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].content, "recent");
        let mut i = input();
        i.thread_id = Some("a".repeat(32));
        i.history[0].content = "forged client history".into();
        assert!(i.valid());
    }
    #[test]
    fn tool_preview_is_explicit_stateless_and_only_offers_fixed_tools() {
        let mut i = input();
        i.mode = Some("tool_preview".into());
        assert!(!i.valid());
        i.history.clear();
        assert!(i.valid());
        i.thread_id = Some("a".repeat(32));
        assert!(!i.valid());
        i.thread_id = None;
        i.context_mode = Some("smart".into());
        assert!(!i.valid());
        i.context_mode = None;
        for protocol in ["chat_completions", "responses", "anthropic_messages"] {
            let s = Settings {
                name: "Example".into(),
                base_url: "https://api.example.com/v1".into(),
                protocol: protocol.into(),
                models: vec!["vendor/model".into()],
                model_labels: BTreeMap::new(),
                enabled: true,
            };
            let (_, b) = request_body(&s, "vendor/model", "fixture-secret", &i).unwrap();
            assert_eq!(b["tools"].as_array().unwrap().len(), 2);
            assert!(!b.to_string().contains("fixture-secret"));
            assert!(b.get("tool_choice").is_some());
        }
    }
    #[test]
    fn request_contains_only_selected_model_and_text() {
        let i = input();
        for protocol in ["chat_completions", "responses", "anthropic_messages"] {
            let s = Settings {
                name: "Example".into(),
                base_url: "https://api.example.com/v1".into(),
                protocol: protocol.into(),
                models: vec!["vendor/model".into()],
                model_labels: BTreeMap::new(),
                enabled: true,
            };
            let (h, b) = request_body(&s, "vendor/model", "fixture-secret", &i).unwrap();
            assert_eq!(b["model"], "vendor/model");
            assert_eq!(b["stream"], true);
            assert!(!b.to_string().contains("fixture-secret"));
            assert!(b.get("tools").is_none());
            assert_eq!(h[header::ACCEPT], "text/event-stream");
            let msgs = if protocol == "responses" {
                &b["input"]
            } else {
                &b["messages"]
            };
            assert_eq!(msgs.as_array().unwrap().len(), 3);
        }
    }
    #[tokio::test]
    async fn real_http_stream_delivers_first_delta_before_completion() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, wait) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            let first =
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"}}]}\n\n";
            socket
                .write_all(format!("{:x}\r\n", first.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(first).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            wait.await.unwrap();
            let final_frame=b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}\n\ndata: [DONE]\n\n";
            socket
                .write_all(format!("{:x}\r\n", final_frame.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(final_frame).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let mut response = client.get(format!("http://{addr}/")).send().await.unwrap();
        let mut d = Decoder::new("chat_completions");
        assert_eq!(
            read_item(&mut response, &mut d, Duration::from_secs(1))
                .await
                .unwrap(),
            Item::Delta("Hello".into())
        );
        release.send(()).unwrap();
        assert_eq!(
            read_item(&mut response, &mut d, Duration::from_secs(1))
                .await
                .unwrap(),
            Item::Done
        );
        assert_eq!(d.usage().unwrap().total, 3);
        assert!(!d.truncated());
        server.await.unwrap();
    }
    #[tokio::test]
    async fn actual_http_eof_without_done_is_not_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        let mut r = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap();
        let mut d = Decoder::new("responses");
        assert_eq!(
            read_item(&mut r, &mut d, Duration::from_secs(1))
                .await
                .unwrap(),
            Item::Delta("partial".into())
        );
        assert_eq!(
            read_item(&mut r, &mut d, Duration::from_secs(1)).await,
            Err("chat_stream_incomplete")
        );
        server.await.unwrap();
    }
    #[tokio::test]
    async fn unauthenticated_chat_is_denied() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::router_with_auth(AuthConfig {
            secure_cookies: false,
            store: None,
            binding_secret: None,
            admin_emails: vec![],
            mailer: None,
        });
        let r = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/dashboard/chat?stream=1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
}
