//! Explicit signed numeric-only publication. No raw paths, symbols or memory text.
use crate::{
    auth::AuthConfig, auth_session::error, store::KnowledgeSnapshot,
    workspaces::authorize_signed_device,
};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncInput {
    workspace_id: String,
    action: String,
    snapshot: Option<KnowledgeSnapshot>,
}
fn valid(input: &SyncInput) -> bool {
    crate::runtime::valid_workspace_id(&input.workspace_id)
        && match (input.action.as_str(), &input.snapshot) {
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
        return error(StatusCode::SERVICE_UNAVAILABLE, "knowledge_unavailable");
    };
    let device = match authorize_signed_device(store, &headers, &uri, &body).await {
        Ok(d) => d,
        Err(r) => return *r,
    };
    if body.len() > 4096 {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "knowledge_payload_limit");
    }
    let input: SyncInput = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_knowledge_request"),
    };
    if !valid(&input) {
        return error(StatusCode::BAD_REQUEST, "invalid_knowledge_snapshot");
    }
    match store
        .publish_knowledge(&device, &input.workspace_id, input.snapshot.as_ref())
        .await
    {
        Ok(true) => {
            let mut response = Json(
                json!({"workspaceId":input.workspace_id,"action":input.action,"acknowledged":true}),
            )
            .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            response
        }
        Ok(false) => error(StatusCode::FORBIDDEN, "knowledge_scope_denied"),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "knowledge_sync_failed"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> serde_json::Value {
        json!({"workspaceId":"beta-repo","action":"publish","snapshot":{
        "rustFiles":1,"goFiles":0,"pythonFiles":0,"typescriptFiles":2,"javascriptFiles":0,
        "observations":2,"semanticChecks":1,"learnedChecks":1,"scanTruncated":false}})
    }
    #[tokio::test]
    async fn sync_requires_configured_auth_store() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let res = crate::router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/client/knowledge/sync")
                    .header("content-type", "application/json")
                    .body(Body::from(fixture().to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn numeric_only_contract_is_strict() {
        let v = fixture();
        assert!(valid(&serde_json::from_value(v.clone()).unwrap()));
        for field in ["source", "path", "hash", "statement", "userId"] {
            let mut bad = v.clone();
            bad["snapshot"][field] = json!("private");
            assert!(serde_json::from_value::<SyncInput>(bad).is_err());
        }
        let mut bad = v.clone();
        bad["snapshot"]["learnedChecks"] = json!(3);
        assert!(!valid(&serde_json::from_value(bad).unwrap()));
        let mut bad = v.clone();
        bad["snapshot"]["rustFiles"] = json!(512);
        assert!(!valid(&serde_json::from_value(bad).unwrap()));
        let mut bad = v;
        bad["action"] = json!("withdraw");
        assert!(!valid(&serde_json::from_value(bad).unwrap()));
        assert!(valid(
            &serde_json::from_value(
                json!({"workspaceId":"beta-repo","action":"withdraw","snapshot":null})
            )
            .unwrap()
        ));
    }
}
