//! CodeLocal Rust API foundation.
//! No privileged workspace, auth, or MCP operations are exposed until
//! their authorization and protocol contracts are implemented and tested.

mod admin;
mod agent_monitor;
mod ai_providers;
mod auth;
mod auth_session;
mod chat_approvals;
mod chat_continuation;
mod chat_native;
mod chat_stream;
mod chat_threads;
mod chat_tools;
mod cloud_mcp;
mod devices;
// Verify request signatures before adding privileged native-runtime routes.
mod device_logout;
pub mod device_signing;
mod invite;
mod knowledge;
mod knowledge_dashboard;
#[cfg(test)]
mod knowledge_e2e;
mod mailer;
mod model_router;
mod oauth;
mod overview;
mod pair;
mod password;
mod password_reset;
mod provider_stream;
mod provider_transport;
mod public_url;
mod runtime;
#[cfg(test)]
mod runtime_e2e;
mod runtime_secrets;
mod runtime_settings;
mod signup;
mod store;
mod usage;
mod workspaces;

use axum::{Json, Router, routing::get};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceStatus {
    pub service: &'static str,
    pub state: &'static str,
    pub version: &'static str,
}

pub fn service_status() -> ServiceStatus {
    ServiceStatus {
        service: "codelocal-api",
        state: "bootstrap",
        version: env!("CARGO_PKG_VERSION"),
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn status() -> Json<ServiceStatus> {
    Json(service_status())
}

pub fn router() -> Router {
    router_with_auth(auth::AuthConfig::from_env())
}

/// Stateful auth is enabled only with explicit isolated beta PostgreSQL/Redis settings.
pub async fn live_router() -> Result<Router, Box<dyn std::error::Error>> {
    let mut config = auth::AuthConfig::from_env();
    config.store = store::AuthStore::from_beta_env().await?;
    Ok(router_with_auth(config))
}

pub(crate) fn router_with_auth(config: auth::AuthConfig) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(cloud_mcp::metadata),
        )
        .route("/mcp", get(cloud_mcp::get).post(cloud_mcp::post))
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::metadata),
        )
        .route("/register", axum::routing::post(oauth::register))
        .route("/api/v1/oauth/authorize-context", get(oauth::context))
        .route("/authorize", axum::routing::post(oauth::authorize))
        .route("/token", axum::routing::post(oauth::token))
        .route("/revoke", axum::routing::post(oauth::revoke))
        .route("/api/v1/system/status", get(status))
        .route("/api/v1/auth/csrf", get(auth::csrf))
        .route("/api/v1/account", get(auth_session::account))
        .route("/login", axum::routing::post(auth_session::login))
        .route("/signup", axum::routing::post(signup::start))
        .route("/signup/verify", axum::routing::post(signup::verify))
        .route("/api/v1/auth/signup-verification", get(signup::context))
        .route(
            "/forgot-password",
            axum::routing::post(password_reset::forgot),
        )
        .route(
            "/reset-password",
            axum::routing::post(password_reset::reset),
        )
        .route(
            "/account/password",
            axum::routing::post(password_reset::change),
        )
        .route("/api/v1/auth/password-reset", get(password_reset::context))
        .route("/pair/start", axum::routing::post(pair::start))
        .route("/pair/approve", axum::routing::post(pair::approve))
        .route("/pair/claim", axum::routing::post(pair::claim))
        .route("/api/v1/pair/approve", get(pair::approve_context))
        .route(
            "/api/client/auth/check",
            axum::routing::post(pair::auth_check),
        )
        .route("/api/client/runtime/ws", get(runtime::connect))
        .route("/api/v1/devices", get(devices::list))
        .route("/api/v1/usage", get(usage::report))
        .route("/api/v1/invite", get(invite::resource))
        .route("/api/v1/admin", get(admin::resource))
        .route(
            "/api/v1/runtime/settings/secret",
            axum::routing::post(runtime_settings::set_secret),
        )
        .route(
            "/api/v1/runtime/settings",
            get(runtime_settings::get_settings),
        )
        .route(
            "/api/v1/runtime/settings/config",
            axum::routing::post(runtime_settings::set_config),
        )
        .route(
            "/api/v1/runtime/settings/execution",
            axum::routing::post(runtime_settings::set_execution),
        )
        .route(
            "/api/v1/dashboard/ai/providers",
            get(ai_providers::list).post(ai_providers::create),
        )
        .route(
            "/api/v1/dashboard/ai/providers/{id}",
            axum::routing::patch(ai_providers::update).delete(ai_providers::delete),
        )
        .route(
            "/api/v1/dashboard/ai/providers/{id}/test",
            axum::routing::post(ai_providers::test_connection),
        )
        .route(
            "/api/v1/dashboard/chat/threads",
            get(chat_threads::list).post(chat_threads::create),
        )
        .route(
            "/api/v1/dashboard/chat/threads/{id}",
            axum::routing::patch(chat_threads::rename).delete(chat_threads::delete),
        )
        .route(
            "/api/v1/dashboard/chat/history",
            get(chat_threads::history).delete(chat_threads::clear),
        )
        .route(
            "/api/v1/dashboard/chat/request",
            get(chat_threads::request_status),
        )
        .route(
            "/api/v1/dashboard/chat/approvals/{id}",
            get(chat_approvals::status).post(chat_approvals::decide),
        )
        .route(
            "/api/v1/dashboard/chat/approvals/{id}/result",
            get(chat_approvals::recover_result),
        )
        .route(
            "/api/v1/dashboard/chat/approvals/{id}/execute",
            axum::routing::post(chat_approvals::execute),
        )
        .route(
            "/api/v1/dashboard/chat/approvals/{id}/continuation",
            get(chat_continuation::preview).post(chat_continuation::send),
        )
        .route("/api/v1/dashboard/models", get(model_router::models))
        .route(
            "/api/v1/dashboard/chat",
            axum::routing::post(chat_stream::chat),
        )
        .route("/api/v1/dashboard/overview", get(overview::overview))
        .route("/api/v1/workspaces", get(workspaces::catalog))
        .route(
            "/api/v1/dashboard/agent/status",
            get(agent_monitor::catalog),
        )
        .route(
            "/api/client/agent/status/sync",
            axum::routing::post(agent_monitor::sync),
        )
        .route("/api/v1/knowledge/graph", get(knowledge_dashboard::graph))
        .route("/api/v1/knowledge/health", get(knowledge_dashboard::health))
        .route("/api/v1/code/graph", get(knowledge_dashboard::code_graph))
        .route(
            "/api/client/knowledge/sync",
            axum::routing::post(knowledge::sync),
        )
        .route(
            "/api/client/workspaces/sync",
            axum::routing::post(workspaces::sync),
        )
        .route(
            "/api/client/auth/logout",
            axum::routing::post(device_logout::logout),
        )
        .route(
            "/api/v1/devices/{device_id}/revoke",
            axum::routing::post(devices::revoke),
        )
        .route("/logout", axum::routing::post(auth_session::logout))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .with_state(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[test]
    fn system_status_does_not_claim_feature_readiness() {
        let value = serde_json::to_value(service_status()).unwrap();
        assert_eq!(value["state"], "bootstrap");
        assert_eq!(value["service"], "codelocal-api");
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"ok");
    }

    #[tokio::test]
    async fn public_status_endpoint_has_no_privileged_data() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["state"], "bootstrap");
        assert_eq!(json.as_object().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn mcp_without_beta_store_is_unavailable() {
        let response = router()
            .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
