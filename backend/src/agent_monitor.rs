//! Explicit historical status publication; no plan, source or execution.
use crate::{
    ai_providers, auth::AuthConfig, auth_session::error, workspaces::authorize_signed_device,
};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    NoCurrentCheckpoint,
    InterruptedOrUnknown,
    Passed,
    Failed,
    RunnerError,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Counts {
    pub state: Phase,
    pub required: u32,
    pub completed: u32,
    pub passed: u32,
    pub attempt: u32,
}
impl Counts {
    fn valid(&self, max: u32, max_attempt: u32, verification: bool) -> bool {
        if self.state == Phase::NoCurrentCheckpoint {
            return self.required == 0
                && self.completed == 0
                && self.passed == 0
                && self.attempt == 0;
        }
        if !(1..=max).contains(&self.required)
            || !(1..=max_attempt).contains(&self.attempt)
            || self.passed > self.completed
            || self.completed > self.required
        {
            return false;
        }
        match self.state {
            Phase::NoCurrentCheckpoint => false,
            Phase::Passed => self.passed == self.required,
            Phase::InterruptedOrUnknown => {
                self.completed == self.passed && self.completed < self.required
            }
            Phase::Failed => {
                if verification {
                    self.completed > 0
                        && (self.completed == self.passed + 1 || self.passed == self.required)
                } else {
                    self.completed == self.passed + 1
                }
            }
            Phase::RunnerError => {
                verification && self.passed == self.completed && self.completed < self.required
            }
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub version: u32,
    pub agent: Counts,
    pub verification: Counts,
}
impl Snapshot {
    pub fn valid(&self) -> bool {
        self.version == 1 && self.agent.valid(8, 10, false) && self.verification.valid(4, 100, true)
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncInput {
    workspace_id: String,
    action: String,
    snapshot: Option<Snapshot>,
}
fn valid(i: &SyncInput) -> bool {
    crate::runtime::valid_workspace_id(&i.workspace_id)
        && match (i.action.as_str(), &i.snapshot) {
            ("publish", Some(s)) => s.valid(),
            ("withdraw", None) => true,
            _ => false,
        }
}
pub async fn sync(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let Some(store) = &config.store else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "agent_status_unavailable");
    };
    if body.len() > 4096 {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "agent_status_payload_limit");
    }
    let device = match authorize_signed_device(store, &headers, &uri, &body).await {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let Ok(input) = serde_json::from_slice::<SyncInput>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_agent_status");
    };
    if !valid(&input) {
        return error(StatusCode::BAD_REQUEST, "invalid_agent_status");
    }
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.publish_agent_snapshot(&device, &input.workspace_id, input.snapshot.as_ref()),
    )
    .await
    {
        Ok(Ok(true)) => ai_providers::response(
            StatusCode::OK,
            json!({"workspaceId":input.workspace_id,"action":input.action,"acknowledged":true,"historical":true}),
        ),
        Ok(Ok(false)) => error(StatusCode::FORBIDDEN, "agent_status_scope_denied"),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "agent_status_sync_failed"),
    }
}
pub async fn catalog(State(config): State<AuthConfig>, headers: HeaderMap) -> Response {
    let (store, user, _) = match ai_providers::account_session(&config, &headers, false).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        store.agent_snapshot_catalog(&user),
    )
    .await
    {
        Ok(Ok(items)) => ai_providers::response(
            StatusCode::OK,
            json!({"items":items,"coverage":"explicit_historical_device_reports","liveProcessStatus":false,"taskVerified":false,"currentTreeVerified":false,"remoteExecutionAvailable":false}),
        ),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "agent_status_unavailable"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_contract_rejects_extra_and_inconsistent_fields() {
        let v = json!({"version":1,"agent":{"state":"passed","required":2,"completed":2,"passed":2,"attempt":1},"verification":{"state":"no_current_checkpoint","required":0,"completed":0,"passed":0,"attempt":0}});
        assert!(
            serde_json::from_value::<Snapshot>(v.clone())
                .unwrap()
                .valid()
        );
        let mut bad = v.clone();
        bad["agent"]["passed"] = json!(1);
        assert!(!serde_json::from_value::<Snapshot>(bad).unwrap().valid());
        let mut bad = v.clone();
        bad["agent"]["path"] = json!("private");
        assert!(serde_json::from_value::<Snapshot>(bad).is_err());
        let mut bad = v.clone();
        bad["verification"]["attempt"] = json!(1);
        assert!(!serde_json::from_value::<Snapshot>(bad).unwrap().valid());
        let mut bad = v;
        bad["agent"]["required"] = json!(9);
        assert!(!serde_json::from_value::<Snapshot>(bad).unwrap().valid());
    }
    #[tokio::test]
    async fn routes_fail_closed_without_auth() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::router_with_auth(AuthConfig {
            secure_cookies: false,
            store: None,
            binding_secret: None,
            admin_emails: vec![],
            mailer: None,
        });
        for (method, path, status) in [
            (
                "GET",
                "/api/v1/dashboard/agent/status",
                StatusCode::UNAUTHORIZED,
            ),
            (
                "POST",
                "/api/client/agent/status/sync",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), status);
        }
    }
}
