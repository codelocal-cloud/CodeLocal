//! Short-lived exact tool decisions. No execution or provider continuation.
use crate::{
    ai_providers,
    auth::AuthConfig,
    auth_session::error,
    chat_tools::{Action, Proposal},
    model_router,
    store::{AuthStore, now_millis},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) const TTL: i64 = 120_000;
pub(crate) const QUOTA: i64 = 32;
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Missing,
    Conflict,
    Scope,
    Limit,
    Storage,
}
impl Failure {
    fn response(self) -> Response {
        let (status, code) = match self {
            Self::Missing => (StatusCode::NOT_FOUND, "tool_approval_not_found"),
            Self::Conflict => (StatusCode::CONFLICT, "tool_approval_changed_or_expired"),
            Self::Scope => (StatusCode::FORBIDDEN, "tool_approval_scope_unavailable"),
            Self::Limit => (StatusCode::TOO_MANY_REQUESTS, "tool_approval_limit"),
            Self::Storage => (
                StatusCode::SERVICE_UNAVAILABLE,
                "tool_approval_storage_unavailable",
            ),
        };
        error(status, code)
    }
}
pub(crate) struct Ticket {
    pub id: String,
    pub session: String,
    pub request: String,
    pub proposal: String,
    pub digest: String,
    pub model: String,
    pub endpoint: String,
    pub target: String,
    pub state: String,
    pub created: i64,
    pub expires: i64,
}
fn hash(parts: &[&str]) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(parts).expect("strings")))
}
impl Ticket {
    pub fn digest_for(&self, user: &str) -> String {
        hash(&[
            "beta-tool-approval-v1",
            user,
            &self.id,
            &self.session,
            &self.request,
            &self.proposal,
            &self.model,
            &self.endpoint,
            &self.target,
            &self.created.to_string(),
            &self.expires.to_string(),
        ])
    }
    fn report(&self) -> Value {
        json!({"approvalId":self.id,"proposalDigest":self.digest,"proposal":serde_json::from_str::<Value>(&self.proposal).unwrap_or(Value::Null),
            "model":self.model,"state":if self.expires<=now_millis(){"expired"}else{&self.state},
            "expiresAt":self.expires,"executionStarted":false,"executionAvailable":false,"decisionOnly":true})
    }
    fn action(&self) -> Result<Action, Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Raw {
            call_id: String,
            name: String,
            arguments: Value,
        }
        let raw: Raw = serde_json::from_str(&self.proposal).map_err(|_| Failure::Storage)?;
        if !crate::chat_tools::safe_id(&raw.call_id) {
            return Err(Failure::Storage);
        }
        Action::parse(&raw.name, &raw.arguments.to_string()).map_err(|_| Failure::Storage)
    }
}
async fn target(store: &AuthStore, user: &str, action: &Action) -> Result<String, Failure> {
    match action {
        Action::List(_) => Ok(hash(&["account-metadata-list-v1", user])),
        Action::Info(info) => {
            let rows = store
                .list_workspace_catalog(user)
                .await
                .map_err(|_| Failure::Storage)?;
            registered_target(user, &info.workspace_key, &rows)
        }
    }
}
fn registered_target(
    user: &str,
    key: &str,
    rows: &[crate::store::WorkspaceRow],
) -> Result<String, Failure> {
    if rows.len() >= 1000 {
        return Err(Failure::Scope);
    }
    let mut matches = rows.iter().filter(|r| {
        !r.managed && !r.system_app && format!("{}::{}", r.device_id, r.workspace_id) == key
    });
    let row = matches.next().ok_or(Failure::Scope)?;
    if matches.next().is_some() {
        return Err(Failure::Scope);
    }
    Ok(hash(&[
        "registered-metadata-v1",
        user,
        &row.credential_id,
        &row.device_id,
        &row.workspace_id,
    ]))
}
fn enabled() -> bool {
    std::env::var("CODELOCAL_BETA_CHAT_STREAM").as_deref() == Ok("1")
        && std::env::var("CODELOCAL_BETA_TOOL_PREVIEW").as_deref() == Ok("1")
        && std::env::var("CODELOCAL_BETA_TOOL_APPROVALS").as_deref() == Ok("1")
}
pub(crate) struct PreviewContext {
    pub config: AuthConfig,
    pub headers: HeaderMap,
    pub session: String,
    pub selection: String,
    pub endpoint: String,
}
pub(crate) async fn issue(
    ctx: &PreviewContext,
    user: &str,
    request: &str,
    proposal: &Proposal,
) -> Result<Option<Value>, Failure> {
    if !enabled() {
        return Ok(None);
    }
    // Reauthenticate after upstream completion. Never persist cookies or raw session IDs.
    let (store, current, session) = ai_providers::account_session(&ctx.config, &ctx.headers, true)
        .await
        .map_err(|_| Failure::Scope)?;
    if current != user || session != ctx.session {
        return Err(Failure::Scope);
    }
    let route = model_router::resolve(&store, user, &ctx.selection)
        .await
        .map_err(|_| Failure::Scope)?;
    if crate::chat_threads::binding(&route.snapshot.provider.settings) != ctx.endpoint {
        return Err(Failure::Scope);
    }
    let target = target(&store, user, &proposal.action).await?;
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| Failure::Storage)?;
    let created = now_millis();
    let mut t = Ticket {
        id: hex::encode(bytes),
        session,
        request: request.into(),
        proposal: serde_json::to_string(proposal).map_err(|_| Failure::Storage)?,
        digest: String::new(),
        model: ctx.selection.clone(),
        endpoint: ctx.endpoint.clone(),
        target,
        state: "pending".into(),
        created,
        expires: created + TTL,
    };
    t.digest = t.digest_for(user);
    store.insert_tool_ticket(user, &t).await?;
    Ok(Some(t.report()))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Decision {
    proposal_digest: String,
    decision: String,
}
fn digest_valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn transition(state: &str, decision: &str) -> Option<&'static str> {
    match (state, decision) {
        ("pending", "approve") => Some("approved"),
        ("pending", "deny") => Some("denied"),
        ("approved", "revoke") => Some("revoked"),
        _ => None,
    }
}
pub async fn status(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (store, user, session) = match ai_providers::account_session(&config, &headers, false).await
    {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if !ai_providers::valid_id(&id) {
        return Failure::Missing.response();
    }
    match store.tool_ticket(&user, &session, &id).await {
        Ok(t) if t.digest == t.digest_for(&user) => {
            ai_providers::response(StatusCode::OK, t.report())
        }
        Ok(_) => Failure::Storage.response(),
        Err(e) => e.response(),
    }
}
pub async fn decide(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Decision>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (store, user, session) = match ai_providers::account_session(&config, &headers, true).await
    {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_tool_decision");
    };
    if !ai_providers::valid_id(&id)
        || !digest_valid(&body.proposal_digest)
        || !matches!(body.decision.as_str(), "approve" | "deny" | "revoke")
    {
        return error(StatusCode::BAD_REQUEST, "invalid_tool_decision");
    }
    let t = match store.tool_ticket(&user, &session, &id).await {
        Ok(t) => t,
        Err(e) => return e.response(),
    };
    if t.digest != body.proposal_digest
        || t.digest != t.digest_for(&user)
        || t.expires <= now_millis()
    {
        return Failure::Conflict.response();
    }
    let Some(next) = transition(&t.state, &body.decision) else {
        return Failure::Conflict.response();
    };
    if next == "approved" {
        if !enabled() {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "beta_tool_approvals_disabled",
            );
        }
        let action = match t.action() {
            Ok(a) => a,
            Err(e) => return e.response(),
        };
        let scope = target(&store, &user, &action).await;
        if !matches!(scope,Ok(s) if s==t.target) {
            return Failure::Scope.response();
        }
        let route = model_router::resolve(&store, &user, &t.model).await;
        if !matches!(route,Ok(r) if crate::chat_threads::binding(&r.snapshot.provider.settings)==t.endpoint)
        {
            return Failure::Scope.response();
        }
    }
    // A decision is not a dispatch. Future execution must revalidate scope and atomically consume.
    match store.decide_tool_ticket(&user, &session, &t, next).await {
        Ok(t) => ai_providers::response(StatusCode::OK, t.report()),
        Err(e) => e.response(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn target_scope_rejects_missing_ambiguous_and_managed_and_binds_device_credential() {
        let mut row = crate::store::WorkspaceRow {
            credential_id: "credential-a".into(),
            device_id: "device".into(),
            device_name: "Device".into(),
            workspace_id: "workspace".into(),
            workspace_name: "Project".into(),
            managed: false,
            system_app: false,
            last_seen_at: 0,
        };
        let key = "device::workspace";
        let first = registered_target("user", key, std::slice::from_ref(&row)).unwrap();
        assert_ne!(
            first,
            registered_target("other", key, std::slice::from_ref(&row)).unwrap()
        );
        assert_eq!(
            registered_target("user", "device::unknown", std::slice::from_ref(&row)),
            Err(Failure::Scope)
        );
        assert_eq!(
            registered_target("user", key, &[row.clone(), row.clone()]),
            Err(Failure::Scope)
        );
        row.credential_id = "credential-b".into();
        assert_ne!(
            first,
            registered_target("user", key, std::slice::from_ref(&row)).unwrap()
        );
        row.managed = true;
        assert_eq!(
            registered_target("user", key, std::slice::from_ref(&row)),
            Err(Failure::Scope)
        );
        row.managed = false;
        row.system_app = true;
        assert_eq!(
            registered_target("user", key, std::slice::from_ref(&row)),
            Err(Failure::Scope)
        );
    }
    #[test]
    fn transitions_never_reopen_decided_tickets() {
        assert_eq!(transition("pending", "approve"), Some("approved"));
        assert_eq!(transition("pending", "deny"), Some("denied"));
        assert_eq!(transition("approved", "revoke"), Some("revoked"));
        for state in ["approved", "denied", "revoked", "expired"] {
            assert!(transition(state, "approve").is_none());
        }
    }
    #[test]
    fn digest_binds_exact_session_and_proposal() {
        let mut t = Ticket {
            id: "id".into(),
            session: "session".into(),
            request: "request".into(),
            proposal: r#"{"callId":"call_1","name":"workspace_list","arguments":{}}"#.into(),
            digest: String::new(),
            model: "model".into(),
            endpoint: "endpoint".into(),
            target: "target".into(),
            state: "pending".into(),
            created: 1,
            expires: 2,
        };
        let d = t.digest_for("user");
        assert!(digest_valid(&d));
        assert_ne!(d, t.digest_for("other"));
        assert!(t.action().is_ok());
        t.session = "other".into();
        assert_ne!(d, t.digest_for("user"));
        t.session = "session".into();
        t.proposal.push(' ');
        assert_ne!(d, t.digest_for("user"));
    }
    #[tokio::test]
    async fn approval_routes_require_session() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::router_with_auth(AuthConfig {
            secure_cookies: false,
            store: None,
            binding_secret: None,
            admin_emails: vec![],
            mailer: None,
        });
        for method in ["GET", "POST"] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(format!(
                            "/api/v1/dashboard/chat/approvals/{}",
                            "a".repeat(32)
                        ))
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
