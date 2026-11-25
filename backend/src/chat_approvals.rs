//! Short-lived exact tool decisions and opt-in one-use metadata execution.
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
    pub(crate) fn response(self) -> Response {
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
    pub execution_intent: bool,
    pub native_context: Option<String>,
}
fn hash(parts: &[&str]) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(parts).expect("strings")))
}
impl Ticket {
    pub fn digest_for(&self, user: &str) -> String {
        let base = hash(&[
            if self.execution_intent {
                "beta-tool-execution-v1"
            } else {
                "beta-tool-approval-v1"
            },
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
        ]);
        match &self.native_context {
            Some(raw) => hash(&["beta-native-context-v1", &base, raw]),
            None => base,
        }
    }
    fn report(&self) -> Value {
        json!({"approvalId":self.id,"proposalDigest":self.digest,"proposal":serde_json::from_str::<Value>(&self.proposal).unwrap_or(Value::Null),
            "model":self.model,"state":if self.expires<=now_millis(){"expired"}else{&self.state},
            "expiresAt":self.expires,"executionStarted":self.state=="consumed","executionAvailable":self.execution_intent&&self.state=="approved"&&self.expires>now_millis()&&execution_enabled(),"decisionOnly":!self.execution_intent,"executionIntent":self.execution_intent,"nativeContextRetained":self.native_context.is_some(),"loopStep":crate::chat_native::loop_step(self.native_context.as_deref()).ok().flatten().map(|s|s.0),"loopMaxSteps":crate::chat_native::MAX_STEPS})
    }
    pub(crate) fn action(&self) -> Result<Action, Failure> {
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
        Action::List(_) => Ok(list_target(user)),
        Action::Info(info) => {
            let rows = store
                .list_workspace_catalog(user)
                .await
                .map_err(|_| Failure::Storage)?;
            registered_target(user, &info.workspace_key, &rows)
        }
    }
}
pub(crate) fn list_target(user: &str) -> String {
    hash(&["account-metadata-list-v1", user])
}
pub(crate) fn registered_target(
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
pub(crate) fn execution_enabled() -> bool {
    enabled() && std::env::var("CODELOCAL_BETA_TOOL_EXECUTION").as_deref() == Ok("1")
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
    native_context: Option<String>,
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
    if native_context.is_some() && !crate::chat_native::enabled() {
        return Err(Failure::Scope);
    }
    let target = target(&store, user, &proposal.action).await?;
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| Failure::Storage)?;
    let created = now_millis();
    if crate::chat_native::loop_step(native_context.as_deref())?.is_some() {
        return Err(Failure::Scope);
    }
    let expires = created + TTL;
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
        expires,
        execution_intent: execution_enabled(),
        native_context,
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
pub(crate) fn digest_valid(s: &str) -> bool {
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
pub(crate) struct Receipt {
    pub ticket: Ticket,
    pub result: Option<String>,
    pub claimed_at: Option<i64>,
}
impl Receipt {
    fn report(&self, now: i64) -> Value {
        let mut v = self.ticket.report();
        v["resultStored"] = json!(self.result.is_some());
        v["resultRetrievalEligible"] = json!(self.result.is_some() && self.ticket.expires > now);
        v["shareState"] = json!(if self.claimed_at.is_some() {
            "claimed_outcome_unknown"
        } else {
            "not_claimed"
        });
        v["shareClaimedAt"] = json!(self.claimed_at);
        v["providerReceiptVerified"] = json!(false);
        v["providerReplyStored"] = json!(false);
        v["automaticRetryAllowed"] = json!(false);
        v
    }
    fn recover(
        &self,
        user: &str,
        rows: &[crate::store::WorkspaceRow],
        now: i64,
    ) -> Result<Value, Failure> {
        if self.ticket.expires <= now
            || self.ticket.state != "consumed"
            || !self.ticket.execution_intent
        {
            return Err(Failure::Conflict);
        }
        let raw = self.result.as_deref().ok_or(Failure::Storage)?;
        if crate::chat_native::loop_step(self.ticket.native_context.as_deref())?.is_some() {
            return Err(Failure::Scope);
        }
        if metadata_result(user, &self.ticket, rows)? != raw {
            return Err(Failure::Scope);
        }
        let result: Value = serde_json::from_str(raw).map_err(|_| Failure::Storage)?;
        Ok(
            json!({"approval":self.report(now),"result":result,"historicalResult":true,"currentMetadataMatched":true,"providerReceiptVerified":false,"localRuntimeInvoked":false,"automaticRetryAllowed":false}),
        )
    }
}
pub async fn recover_result(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (store, user, session) = match ai_providers::account_session(&config, &headers, true).await
    {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if !ai_providers::valid_id(&id) {
        return Failure::Missing.response();
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let receipt = store.tool_receipt(&user, &session, &id).await?;
        if receipt.ticket.state != "consumed" || receipt.ticket.expires <= now_millis() {
            return Err(Failure::Conflict);
        }
        let rows = store
            .list_workspace_catalog(&user)
            .await
            .map_err(|_| Failure::Storage)?;
        receipt.recover(&user, &rows, now_millis())
    })
    .await;
    match result {
        Ok(Ok(v)) => ai_providers::response(StatusCode::OK, v),
        Ok(Err(e)) => e.response(),
        Err(_) => Failure::Storage.response(),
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
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.tool_receipt(&user, &session, &id),
    )
    .await
    {
        Ok(Ok(r)) => ai_providers::response(StatusCode::OK, r.report(now_millis())),
        Ok(Err(e)) => e.response(),
        Err(_) => Failure::Storage.response(),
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
    // A decision is not a dispatch. The separate execute route revalidates scope and consumes atomically.
    match store.decide_tool_ticket(&user, &session, &t, next).await {
        Ok(t) => ai_providers::response(StatusCode::OK, t.report()),
        Err(e) => e.response(),
    }
}
const MAX_RESULT_ROWS: usize = 32;
const MAX_RESULT_BYTES: usize = 32768;
pub(crate) fn metadata_result(
    user: &str,
    t: &Ticket,
    rows: &[crate::store::WorkspaceRow],
) -> Result<String, Failure> {
    project_metadata(user, &t.action()?, &t.target, rows)
}
pub(crate) fn project_metadata(
    user: &str,
    action: &Action,
    target: &str,
    rows: &[crate::store::WorkspaceRow],
) -> Result<String, Failure> {
    if rows.len() >= 1000 {
        return Err(Failure::Scope);
    }
    let mut entries: Vec<_> = rows
        .iter()
        .filter(|r| !r.managed && !r.system_app)
        .collect();
    entries.sort_by(|a, b| (&a.device_id, &a.workspace_id).cmp(&(&b.device_id, &b.workspace_id)));
    if entries
        .windows(2)
        .any(|w| w[0].device_id == w[1].device_id && w[0].workspace_id == w[1].workspace_id)
    {
        return Err(Failure::Scope);
    }
    let row_json = |r: &crate::store::WorkspaceRow| json!({"workspaceKey":format!("{}::{}",r.device_id,r.workspace_id),"workspaceName":r.workspace_name,"deviceName":r.device_name});
    let value = match action {
        Action::List(_) => {
            if target != list_target(user) {
                return Err(Failure::Scope);
            }
            let truncated = entries.len() > MAX_RESULT_ROWS;
            let items: Vec<_> = entries
                .into_iter()
                .take(MAX_RESULT_ROWS)
                .map(row_json)
                .collect();
            json!({"coverage":"registered_metadata_only","remoteExecutionAvailable":false,"items":items,"truncated":truncated})
        }
        Action::Info(info) => {
            if registered_target(user, &info.workspace_key, rows)? != target {
                return Err(Failure::Scope);
            }
            let row = entries
                .into_iter()
                .find(|r| format!("{}::{}", r.device_id, r.workspace_id) == info.workspace_key)
                .ok_or(Failure::Scope)?;
            json!({"coverage":"registered_metadata_only","remoteExecutionAvailable":false,"workspace":row_json(row),"truncated":false})
        }
    };
    let result = serde_json::to_string(&value).map_err(|_| Failure::Storage)?;
    if result.len() > MAX_RESULT_BYTES {
        return Err(Failure::Limit);
    }
    Ok(result)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Execute {
    proposal_digest: String,
}
pub async fn execute(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Execute>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (store, user, session) = match ai_providers::account_session(&config, &headers, true).await
    {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_tool_execution");
    };
    if !ai_providers::valid_id(&id) || !digest_valid(&body.proposal_digest) {
        return error(StatusCode::BAD_REQUEST, "invalid_tool_execution");
    }
    if !execution_enabled() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "beta_tool_execution_disabled",
        );
    }
    match store.rate_limit("beta-tool-execution", &user, 30, 60).await {
        Ok(true) => {}
        Ok(false) => return Failure::Limit.response(),
        Err(_) => return Failure::Storage.response(),
    }
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.execute_metadata_ticket(&user, &session, &id, &body.proposal_digest),
    )
    .await
    {
        Ok(Ok((t, result))) => ai_providers::response(
            StatusCode::OK,
            json!({"approval":t.report(),"result":result,"providerForwarded":false,"localRuntimeInvoked":false}),
        ),
        Ok(Err(e)) => e.response(),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "tool_execution_outcome_unknown",
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_does_not_claim_delivery_and_recovery_requires_fresh_scope() {
        let t = Ticket {
            id: "id".into(),
            session: "session".into(),
            request: "request".into(),
            proposal: r#"{"callId":"call_1","name":"workspace_list","arguments":{}}"#.into(),
            digest: String::new(),
            model: "model".into(),
            endpoint: "endpoint".into(),
            target: list_target("owner"),
            state: "consumed".into(),
            created: 1,
            expires: 100,
            execution_intent: true,
            native_context: None,
        };
        let result = metadata_result("owner", &t, &[]).unwrap();
        let mut receipt = Receipt {
            ticket: t,
            result: Some(result),
            claimed_at: None,
        };
        assert_eq!(receipt.report(50)["shareState"], "not_claimed");
        assert_eq!(receipt.report(50)["resultRetrievalEligible"], true);
        assert!(receipt.report(50).get("result").is_none());
        receipt.claimed_at = Some(60);
        let report = receipt.report(70);
        assert_eq!(report["shareState"], "claimed_outcome_unknown");
        assert_eq!(report["providerReceiptVerified"], false);
        assert_eq!(report["providerReplyStored"], false);
        assert_eq!(report["automaticRetryAllowed"], false);
        assert!(receipt.recover("owner", &[], 70).is_ok());
        assert_eq!(receipt.recover("owner", &[], 100), Err(Failure::Conflict));
        assert_eq!(receipt.recover("other", &[], 70), Err(Failure::Scope));
        let changed = crate::store::WorkspaceRow {
            credential_id: "cred".into(),
            device_id: "dev".into(),
            device_name: "Device".into(),
            workspace_id: "ws".into(),
            workspace_name: "Changed".into(),
            managed: false,
            system_app: false,
            last_seen_at: 0,
        };
        assert_eq!(
            receipt.recover("owner", &[changed], 70),
            Err(Failure::Scope)
        );
        receipt.ticket.state = "pending".into();
        assert_eq!(receipt.recover("owner", &[], 70), Err(Failure::Conflict));
    }
    #[test]
    fn metadata_projection_is_bounded_and_never_exposes_credentials() {
        let mut t = Ticket {
            id: "id".into(),
            session: "session".into(),
            request: "request".into(),
            proposal: r#"{"callId":"call_1","name":"workspace_list","arguments":{}}"#.into(),
            digest: String::new(),
            model: "model".into(),
            endpoint: "endpoint".into(),
            target: list_target("user"),
            state: "approved".into(),
            created: 1,
            expires: 2,
            execution_intent: true,
            native_context: None,
        };
        let mut rows: Vec<_> = (0..35)
            .map(|n| crate::store::WorkspaceRow {
                credential_id: "private-credential".into(),
                device_id: "device".into(),
                device_name: "Device".into(),
                workspace_id: format!("ws-{n:02}"),
                workspace_name: "Project".into(),
                managed: false,
                system_app: false,
                last_seen_at: 0,
            })
            .collect();
        rows[0].managed = true;
        let raw = metadata_result("user", &t, &rows).unwrap();
        assert!(!raw.contains("private-credential"));
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 32);
        assert_eq!(v["items"][0]["workspaceKey"], "device::ws-01");
        assert_eq!(v["truncated"], true);
        assert_eq!(v["remoteExecutionAvailable"], false);
        assert_eq!(metadata_result("other", &t, &rows), Err(Failure::Scope));
        t.proposal=r#"{"callId":"call_1","name":"workspace_info","arguments":{"workspaceKey":"device::ws-01"}}"#.into();
        t.target = registered_target("user", "device::ws-01", &rows).unwrap();
        let v: Value = serde_json::from_str(&metadata_result("user", &t, &rows).unwrap()).unwrap();
        assert_eq!(v["workspace"]["workspaceKey"], "device::ws-01");
        rows[1].credential_id = "replacement".into();
        assert_eq!(metadata_result("user", &t, &rows), Err(Failure::Scope));
        rows[1].credential_id = "private-credential".into();
        rows[1].workspace_name = "x".repeat(32768);
        assert_eq!(metadata_result("user", &t, &rows), Err(Failure::Limit));
    }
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
        for state in ["approved", "denied", "revoked", "expired", "consumed"] {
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
            execution_intent: false,
            native_context: None,
        };
        let d = t.digest_for("user");
        assert!(digest_valid(&d));
        assert_ne!(d, t.digest_for("other"));
        assert!(t.action().is_ok());
        t.execution_intent = true;
        assert_ne!(d, t.digest_for("user"));
        t.execution_intent = false;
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
        for (method, suffix) in [
            ("GET", ""),
            ("POST", ""),
            ("POST", "/execute"),
            ("GET", "/result"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(format!(
                            "/api/v1/dashboard/chat/approvals/{}{suffix}",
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
