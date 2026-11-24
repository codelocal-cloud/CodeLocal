//! Authenticated dashboard projections of explicit numeric-only snapshots.
use crate::{
    auth::AuthConfig,
    auth_session::{error, identify},
    store::{KnowledgeRow, SessionState, now_millis},
};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const NODE_LIMIT: usize = 200;
fn id(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hex::encode(hash.finalize())
}
fn no_store(value: Value) -> Response {
    let mut response = Json(value).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}
async fn catalog(
    config: &AuthConfig,
    headers: &HeaderMap,
) -> Result<(SessionState, Vec<KnowledgeRow>), Box<Response>> {
    let Some(store) = &config.store else {
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, "unauthorized")));
    };
    let (_, session, user) = match identify(store, config, headers).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err(Box::new(error(StatusCode::UNAUTHORIZED, "unauthorized"))),
        Err(_) => {
            return Err(Box::new(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "identity_unavailable",
            )));
        }
    };
    let rows = store.knowledge_catalog(&user.id).await.map_err(|_| {
        Box::new(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "knowledge_unavailable",
        ))
    })?;
    Ok((session, rows))
}
fn graph_payload(rows: &[KnowledgeRow]) -> Value {
    let root = "brain";
    let mut nodes = vec![
        json!({"id":root,"kind":"user","name":"Project Brain","scope":"account",
        "summary":"Explicit device-reported aggregate snapshots only; source and replay evidence remain local.","confidence":1.0,"importance":1.0}),
    ];
    let mut edges = Vec::new();
    let mut included = 0;
    let mut total_files = 0i64;
    let mut total_observations = 0i64;
    let mut total_checks = 0i64;
    let mut total_learned = 0i64;
    let mut partial = 0;
    for row in rows {
        let s = &row.snapshot;
        let languages = s.languages();
        let files = languages.iter().map(|(_, n)| i64::from(*n)).sum::<i64>();
        total_files += files;
        total_observations += i64::from(s.observations);
        total_checks += i64::from(s.semantic_checks);
        total_learned += i64::from(s.learned_checks);
        if s.scan_truncated {
            partial += 1;
        }
        let needed = 2 + languages.iter().filter(|(_, n)| *n > 0).count();
        if nodes.len() + needed > NODE_LIMIT {
            continue;
        }
        included += 1;
        let workspace = id(&["workspace", &row.device_id, &row.workspace_id]);
        let snapshot = id(&["snapshot", &workspace]);
        nodes.push(json!({"id":workspace,"kind":"workspace","name":row.workspace_name,"scope":"workspace",
            "summary":"Registered checkout with an explicitly published aggregate snapshot.","confidence":1.0,"importance":0.8,"lastSeenAt":row.updated_at}));
        nodes.push(json!({"id":snapshot,"kind":"knowledge_source","name":"Device-reported snapshot","scope":"workspace",
            "summary":format!("{files} source files; {} revalidated observations; {} historical declaration checks; {} learned checks. Bounded scan{}.",
                s.observations,s.semantic_checks,s.learned_checks,if s.scan_truncated{" (truncated)"}else{""}),
            "confidence":0.5,"importance":0.7,"lastSeenAt":row.updated_at}));
        for (from, to, relation) in [
            (root, workspace.as_str(), "owns_workspace"),
            (workspace.as_str(), snapshot.as_str(), "published_snapshot"),
        ] {
            edges.push(json!({"id":id(&[from,to,relation]),"from":from,"to":to,"relation":relation,"confidence":1.0,"importance":0.7}));
        }
        for (language, count) in languages {
            if count == 0 {
                continue;
            }
            let lang = id(&["language", &snapshot, language]);
            nodes.push(json!({"id":lang,"kind":"knowledge_source","name":language,"scope":"workspace",
                "summary":format!("{count} indexed source files (device-reported)."),"confidence":0.5,"importance":0.5,"lastSeenAt":row.updated_at}));
            edges.push(
                json!({"id":id(&[&snapshot,&lang,"reports_language"]),"from":snapshot,"to":lang,
                "relation":"reports_language","confidence":0.5,"importance":0.5}),
            );
        }
    }
    json!({"meta":{"nodeLimit":NODE_LIMIT,"atNodeLimit":included<rows.len()||nodes.len()==NODE_LIMIT,
        "coverage":"aggregate_metadata_only"},
        "stats":{"workspaceSnapshots":rows.len(),"visibleSnapshots":included,"sourceFiles":total_files,
            "observations":total_observations,"semanticChecks":total_checks,"learnedChecks":total_learned,"truncatedSnapshots":partial},
        "nodes":nodes,"edges":edges})
}
pub async fn graph(State(config): State<AuthConfig>, headers: HeaderMap) -> Response {
    match catalog(&config, &headers).await {
        Ok((_, rows)) => no_store(graph_payload(&rows)),
        Err(r) => *r,
    }
}
fn health_payload(csrf: &str, rows: &[KnowledgeRow], now: i64) -> Value {
    // Unsupported pipelines/indexes are not reported as healthy or current.
    let index = json!({"available":false,"status":"not_implemented","projectCount":0,"currentProjects":0,
        "emptyProjects":0,"staleProjects":0,"missingProjects":0,"maxLagMs":0});
    let max_lag = rows
        .iter()
        .map(|r| now.saturating_sub(r.updated_at).max(0))
        .max()
        .unwrap_or(0);
    json!({"csrf":csrf,
        "pipeline":{"available":false,"status":"not_implemented","pendingCount":0,"processingCount":0,"retryingCount":0,
            "deadCount":0,"processedLastHour":0,"oldestActiveAgeMs":0},
        "graphIndex":index,"semanticIndex":index,
        "canary":{"available":false,"attemptsTotal":0,"appliedCount":0,"appliedClaimsTotal":0,
            "deterministicFallbackCount":0,"readinessBlockedCount":0,"errorCount":0,"timeoutCount":0,"slowCount":0},
        "collective":{"available":false,"contributionEnabled":false,"suggestionsEnabled":false,"contributionAvailable":false,
            "suggestionsAvailable":false,"minimumContributors":0,"recommendations":[]},
        "privacy":{"rawCodeShared":false,"conversationShared":false,"projectIdentityShared":false,"localReplayTrustShared":false},
        "metadataSnapshots":{"available":true,"count":rows.len(),"maxLagMs":max_lag,"coverage":"aggregate_metadata_only"}})
}
pub async fn health(State(config): State<AuthConfig>, headers: HeaderMap) -> Response {
    match catalog(&config, &headers).await {
        Ok((session, rows)) => no_store(health_payload(&session.csrf, &rows, now_millis())),
        Err(r) => *r,
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphQuery {
    device_id: Option<String>,
    workspace_id: Option<String>,
    repository_path: Option<String>,
    symbol: Option<String>,
    view: Option<String>,
    depth: Option<u32>,
}
/// Preserve the existing UI's explicit unsupported state without pretending that
/// a private local code graph is available over the current metadata transport.
pub async fn code_graph(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Query(query): Query<GraphQuery>,
) -> Response {
    let Some(store) = &config.store else {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let (_, _, user) = match identify(store, &config, &headers).await {
        Ok(Some(v)) => v,
        Ok(None) => return error(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "identity_unavailable"),
    };
    let view = query.view.as_deref().unwrap_or("architecture");
    let depth = query.depth.unwrap_or(1);
    let symbol = query.symbol.as_deref().unwrap_or("");
    if !matches!(view, "architecture" | "files")
        || !(1..=3).contains(&depth)
        || symbol.len() > 640
        || symbol.chars().any(char::is_control)
        || query
            .repository_path
            .as_ref()
            .is_some_and(|p| p.len() > 1024 || p.chars().any(char::is_control))
        || query.device_id.is_some() != query.workspace_id.is_some()
    {
        return error(StatusCode::BAD_REQUEST, "invalid_code_graph_query");
    }
    let rows = match store.list_workspace_catalog(&user.id).await {
        Ok(v) => v,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "workspace_catalog_unavailable",
            );
        }
    };
    if rows.len() >= 1000 {
        return error(StatusCode::SERVICE_UNAVAILABLE, "workspace_catalog_limit");
    }
    let selected = if let (Some(d), Some(w)) = (&query.device_id, &query.workspace_id) {
        match rows.iter().find(|row| {
            &row.device_id == d && &row.workspace_id == w && !row.managed && !row.system_app
        }) {
            Some(row) => Some(row),
            None => return error(StatusCode::NOT_FOUND, "workspace_not_found"),
        }
    } else {
        rows.iter().find(|row| !row.managed && !row.system_app)
    };
    let mut result = json!({"state":"no_workspace","status":"no_workspace","view":view,"query":symbol,
        "depth":depth,"maxNodes":NODE_LIMIT,"truncated":false,"repositories":[],"nodes":[],"edges":[]});
    if let Some(row) = selected {
        let online = match store.runtime_presence(&row.credential_id).await {
            Ok(p) => p.is_some_and(|p| p.workspace_ids.contains(&row.workspace_id)),
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "presence_unavailable"),
        };
        result["state"] = json!("unsupported");
        result["status"] = json!("semantic_transport_not_available");
        result["context"] = json!({"deviceId":row.device_id,"deviceName":row.device_name,"workspaceId":row.workspace_id,
            "workspaceName":row.workspace_name,"status":if online{"active"}else{"offline"},"runtimeOnline":online});
    }
    no_store(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::KnowledgeSnapshot;
    use std::collections::BTreeSet;
    fn row(index: usize) -> KnowledgeRow {
        KnowledgeRow {
            device_id: format!("device-{index}"),
            workspace_id: "repo".into(),
            workspace_name: format!("Repo {index}"),
            updated_at: 100,
            snapshot: KnowledgeSnapshot {
                rust_files: 2,
                go_files: 0,
                python_files: 0,
                typescript_files: 1,
                javascript_files: 0,
                observations: 2,
                semantic_checks: 1,
                learned_checks: 1,
                scan_truncated: true,
            },
        }
    }
    #[test]
    fn graph_is_bounded_and_referentially_valid() {
        let rows: Vec<_> = (0..100).map(row).collect();
        let payload = graph_payload(&rows);
        let nodes = payload["nodes"].as_array().unwrap();
        let edges = payload["edges"].as_array().unwrap();
        let ids: BTreeSet<_> = nodes.iter().map(|n| n["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), nodes.len());
        assert!(nodes.len() <= NODE_LIMIT);
        assert_eq!(payload["meta"]["atNodeLimit"], true);
        let edge_ids: BTreeSet<_> = edges.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(edge_ids.len(), edges.len());
        assert!(edges.iter().all(|e| e["from"] != e["to"]
            && ids.contains(e["from"].as_str().unwrap())
            && ids.contains(e["to"].as_str().unwrap())));
        assert_eq!(payload["stats"]["sourceFiles"], 300);
        assert_eq!(payload["stats"]["semanticChecks"], 100);
        assert!(!payload.to_string().contains("credentialId"));
    }
    #[test]
    fn health_never_fabricates_completed_indexes() {
        let v = health_payload("csrf-fixture", &[row(1)], 200);
        assert_eq!(v["metadataSnapshots"]["count"], 1);
        assert_eq!(v["metadataSnapshots"]["maxLagMs"], 100);
        assert_eq!(v["graphIndex"]["available"], false);
        assert_eq!(v["semanticIndex"]["available"], false);
        assert_eq!(v["collective"]["available"], false);
    }
    #[tokio::test]
    async fn anonymous_dashboard_routes_are_denied() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        for path in [
            "/api/v1/knowledge/graph",
            "/api/v1/knowledge/health",
            "/api/v1/code/graph",
        ] {
            let r = crate::router()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        }
    }
}
