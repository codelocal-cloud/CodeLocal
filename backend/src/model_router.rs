//! Exact account-owned BYOK model selection. Catalog is configuration metadata,
//! not a live discovery or readiness claim. No implicit provider fallback.
use crate::{
    ai_providers::{self, Provider, valid_id, valid_model},
    auth::AuthConfig,
    auth_session::error,
    store::{AuthStore, ProviderProbeSnapshot},
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selection<'a> {
    pub provider_id: &'a str,
    pub model: &'a str,
}
impl<'a> Selection<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        let (provider_id, model) = value.strip_prefix("byo:")?.split_once(':')?;
        if !valid_id(provider_id) || !valid_model(model) {
            return None;
        }
        Some(Self { provider_id, model })
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelOption {
    id: String,
    label: String,
    provider: String,
    provider_id: String,
    custom: bool,
}
fn selectable(p: &Provider) -> bool {
    valid_id(&p.id) && p.has_credential && p.settings.enabled && p.settings.valid()
}
fn catalog(providers: &[Provider]) -> Value {
    let options: Vec<ModelOption> = providers
        .iter()
        .filter(|p| selectable(p))
        .flat_map(|p| {
            p.settings.models.iter().map(|model| ModelOption {
                id: format!("byo:{}:{model}", p.id),
                label: p.settings.model_labels.get(model).unwrap_or(model).clone(),
                provider: p.settings.name.clone(),
                provider_id: p.id.clone(),
                custom: true,
            })
        })
        .collect();
    let models: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
    json!({"models":models,"model_options":options,"default_model":models.first().copied().unwrap_or(""),
        "configuredOnly":true,"chatAvailable":false,"automaticFallback":false,
        "chatMode":"general_text_v1","textStreamingEnabled":std::env::var("CODELOCAL_BETA_CHAT_STREAM").as_deref()==Ok("1")})
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RouteError {
    InvalidSelection,
    NotFound,
    Disabled,
    UnknownModel,
    Storage,
}
impl RouteError {
    pub fn response(self) -> Response {
        let (status, code) = match self {
            Self::InvalidSelection => (StatusCode::BAD_REQUEST, "invalid_model_selection"),
            Self::NotFound | Self::UnknownModel => (StatusCode::NOT_FOUND, "model_not_found"),
            Self::Disabled => (StatusCode::CONFLICT, "provider_disabled"),
            Self::Storage => (
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_storage_unavailable",
            ),
        };
        error(status, code)
    }
}
pub(crate) struct ModelRoute {
    pub snapshot: ProviderProbeSnapshot,
    pub model: String,
}
fn exact_model(p: &Provider, selection: &Selection<'_>) -> Result<String, RouteError> {
    if p.id != selection.provider_id || !p.has_credential {
        return Err(RouteError::NotFound);
    }
    if !p.settings.enabled {
        return Err(RouteError::Disabled);
    }
    if !p.settings.valid() {
        return Err(RouteError::Storage);
    }
    p.settings
        .models
        .iter()
        .find(|m| m.as_str() == selection.model)
        .cloned()
        .ok_or(RouteError::UnknownModel)
}
fn bind(
    snapshot: ProviderProbeSnapshot,
    selection: &Selection<'_>,
) -> Result<ModelRoute, RouteError> {
    let model = exact_model(&snapshot.provider, selection)?;
    Ok(ModelRoute { snapshot, model })
}
pub(crate) async fn resolve(
    store: &AuthStore,
    user: &str,
    raw: &str,
) -> Result<ModelRoute, RouteError> {
    let selection = Selection::parse(raw).ok_or(RouteError::InvalidSelection)?;
    let snapshot = store
        .ai_provider_probe_snapshot(user, selection.provider_id)
        .await
        .map_err(|_| RouteError::Storage)?
        .ok_or(RouteError::NotFound)?;
    bind(snapshot, &selection)
}
pub(crate) async fn default_probe_route(
    store: &AuthStore,
    user: &str,
    id: &str,
) -> Result<ModelRoute, RouteError> {
    if !valid_id(id) {
        return Err(RouteError::InvalidSelection);
    }
    let snapshot = store
        .ai_provider_probe_snapshot(user, id)
        .await
        .map_err(|_| RouteError::Storage)?
        .ok_or(RouteError::NotFound)?;
    let model = snapshot
        .provider
        .settings
        .models
        .first()
        .cloned()
        .ok_or(RouteError::UnknownModel)?;
    bind(
        snapshot,
        &Selection {
            provider_id: id,
            model: &model,
        },
    )
}
pub async fn models(State(config): State<AuthConfig>, headers: HeaderMap) -> Response {
    let (store, user) = match ai_providers::account(&config, &headers, false).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    match store.list_ai_providers(&user).await {
        Ok(providers) => ai_providers::response(StatusCode::OK, catalog(&providers)),
        Err(_) => RouteError::Storage.response(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_providers::Settings;
    use std::collections::BTreeMap;
    fn fixture(id: &str, enabled: bool) -> Provider {
        Provider {
            id: id.into(),
            settings: Settings {
                name: "My provider".into(),
                base_url: "https://api.example.com/v1".into(),
                protocol: "chat_completions".into(),
                models: vec!["vendor/model:free".into(), "vendor/second".into()],
                model_labels: BTreeMap::from([(
                    "vendor/model:free".into(),
                    "Friendly name".into(),
                )]),
                enabled,
            },
            has_credential: true,
            last_test_status: String::new(),
            last_test_message: String::new(),
        }
    }
    #[test]
    fn catalog_uses_exact_scoped_ids_and_no_auto() {
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let first = fixture(&a, true);
        let second = fixture(&b, true);
        let disabled = fixture(&"c".repeat(32), false);
        let mut missing = fixture(&"d".repeat(32), true);
        missing.has_credential = false;
        let c = catalog(&[first, second, disabled, missing]);
        assert_eq!(c["models"].as_array().unwrap().len(), 4);
        assert_eq!(c["default_model"], format!("byo:{a}:vendor/model:free"));
        assert_eq!(c["model_options"][0]["label"], "Friendly name");
        assert_eq!(c["model_options"][2]["providerId"], b);
        assert_eq!(c["chatAvailable"], false);
        assert!(!c.to_string().contains("baseUrl"));
        assert!(!c.to_string().contains("ciphertext"));
        assert_eq!(catalog(&[])["default_model"], "");
    }
    #[test]
    fn parsing_and_exact_model_reject_fallback() {
        let id = "a".repeat(32);
        let raw = format!("byo:{id}:vendor/model:free");
        let s = Selection::parse(&raw).unwrap();
        assert_eq!(s.model, "vendor/model:free");
        assert_eq!(exact_model(&fixture(&id, true), &s).unwrap(), s.model);
        assert_eq!(
            exact_model(&fixture(&id, false), &s),
            Err(RouteError::Disabled)
        );
        assert_eq!(
            exact_model(&fixture(&"b".repeat(32), true), &s),
            Err(RouteError::NotFound)
        );
        let other = format!("byo:{id}:vendor/MODEL:free");
        assert_eq!(
            exact_model(&fixture(&id, true), &Selection::parse(&other).unwrap()),
            Err(RouteError::UnknownModel)
        );
        for bad in [
            "auto",
            "vendor/model",
            "byo:abc:model",
            "byo:",
            "https://example.com",
            "byo:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:",
            "byo:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bad model",
        ] {
            assert!(Selection::parse(bad).is_none());
        }
    }
    #[tokio::test]
    async fn catalog_requires_browser_session() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::router_with_auth(AuthConfig {
            secure_cookies: false,
            store: None,
            binding_secret: None,
            admin_emails: vec![],
            mailer: None,
        });
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}
