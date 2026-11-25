//! Account-owned beta BYOK configuration and explicitly enabled provider probes.
use crate::{
    auth::AuthConfig,
    auth_session::{error, identify},
    store::AuthStore,
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};
use zeroize::{Zeroize, Zeroizing};

pub(crate) const KEY_ENV: &str = "CODELOCAL_BETA_PROVIDER_KEY_HEX";
pub(crate) const MAX_PROVIDERS: i64 = 16;
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Settings {
    pub name: String,
    pub base_url: String,
    pub protocol: String,
    pub models: Vec<String>,
    pub model_labels: BTreeMap<String, String>,
    pub enabled: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Mutation {
    name: Option<String>,
    base_url: Option<String>,
    protocol: Option<String>,
    models: Option<Vec<String>>,
    model_labels: Option<BTreeMap<String, String>>,
    enabled: Option<bool>,
    api_key: Option<String>,
}
impl Drop for Mutation {
    fn drop(&mut self) {
        if let Some(k) = &mut self.api_key {
            k.zeroize();
        }
    }
}
fn valid_label(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.trim() == s && !s.chars().any(char::is_control)
}
pub(crate) fn valid_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 180
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@' | b'+')
        })
}
fn normalized_url(raw: &str) -> Option<String> {
    if raw.len() > 1024 || raw.chars().any(char::is_control) {
        return None;
    }
    let u = url::Url::parse(raw.trim()).ok()?;
    let host = match u.host()? {
        url::Host::Domain(h) => h,
        _ => return None,
    };
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.port_or_known_default() != Some(443)
        || !host.contains('.')
        || host.ends_with('.')
        || [
            ".local",
            ".localhost",
            ".internal",
            ".test",
            ".invalid",
            ".onion",
            ".home.arpa",
        ]
        .iter()
        .any(|s| host.ends_with(s))
        || u.path().contains('%')
        || u.path().contains("//")
        || !u
            .path()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~'))
    {
        return None;
    }
    Some(u.as_str().trim_end_matches('/').to_owned())
}
impl Settings {
    pub(crate) fn valid(&self) -> bool {
        valid_label(&self.name, 80)
            && normalized_url(&self.base_url).as_deref() == Some(&self.base_url)
            && matches!(
                self.protocol.as_str(),
                "chat_completions" | "responses" | "anthropic_messages"
            )
            && (1..=32).contains(&self.models.len())
            && self.models.iter().all(|m| valid_model(m))
            && self.models.iter().collect::<HashSet<_>>().len() == self.models.len()
            && self.model_labels.len() <= 32
            && self
                .model_labels
                .iter()
                .all(|(m, l)| self.models.contains(m) && valid_label(l, 100))
    }
}
impl Mutation {
    pub(crate) fn settings(&self, old: Option<&Settings>) -> Result<Settings, &'static str> {
        let base = old.cloned().unwrap_or(Settings {
            name: String::new(),
            base_url: String::new(),
            protocol: "chat_completions".into(),
            models: vec![],
            model_labels: BTreeMap::new(),
            enabled: true,
        });
        let models = self.models.clone().unwrap_or(base.models);
        let mut labels = self.model_labels.clone().unwrap_or(base.model_labels);
        if self.model_labels.is_none() {
            labels.retain(|m, _| models.contains(m));
        }
        let mut protocol = self.protocol.clone().unwrap_or(base.protocol);
        if protocol == "openai_compatible" {
            protocol = "chat_completions".into();
        }
        let s = Settings {
            name: self.name.clone().unwrap_or(base.name).trim().into(),
            base_url: normalized_url(self.base_url.as_deref().unwrap_or(&base.base_url))
                .ok_or("HTTPS provider URL with public DNS hostname required")?,
            protocol,
            models,
            model_labels: labels,
            enabled: self.enabled.unwrap_or(base.enabled),
        };
        if !s.valid() {
            return Err("Invalid provider name, protocol, models or labels.");
        }
        Ok(s)
    }
    pub(crate) fn credential(&self) -> Result<Option<&str>, &'static str> {
        match self.api_key.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(k) if k.len() <= 4096 && k.bytes().all(|b| (0x21..=0x7e).contains(&b)) => {
                Ok(Some(k))
            }
            _ => Err("Invalid provider API key."),
        }
    }
}
pub(crate) struct ProviderKey {
    key: LessSafeKey,
    id: String,
}
pub(crate) struct Sealed {
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub key_id: String,
}
fn aad(user: &str, id: &str, s: &Settings) -> Vec<u8> {
    serde_json::to_vec(&[
        "codelocal-beta-ai-provider-v1",
        user,
        id,
        &s.base_url,
        &s.protocol,
    ])
    .expect("string array")
}
impl ProviderKey {
    pub fn from_env() -> Option<Self> {
        let raw = Zeroizing::new(std::env::var(KEY_ENV).ok()?);
        Self::from_hex(&raw)
    }
    fn from_hex(raw: &str) -> Option<Self> {
        if raw.len() != 64 {
            return None;
        }
        let mut bytes = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(raw, &mut *bytes).ok()?;
        let id = hex::encode(Sha256::digest(*bytes));
        let key = LessSafeKey::new(UnboundKey::new(&aead::AES_256_GCM, &*bytes).ok()?);
        Some(Self { key, id })
    }
    pub(crate) fn seal(
        &self,
        user: &str,
        id: &str,
        s: &Settings,
        value: &str,
    ) -> Result<Sealed, ()> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(|_| ())?;
        let mut ciphertext = value.as_bytes().to_vec();
        if self
            .key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad(user, id, s)),
                &mut ciphertext,
            )
            .is_err()
        {
            ciphertext.zeroize();
            return Err(());
        }
        Ok(Sealed {
            nonce: nonce.to_vec(),
            ciphertext,
            key_id: self.id.clone(),
        })
    }
}
impl ProviderKey {
    pub(crate) fn open(
        &self,
        user: &str,
        id: &str,
        s: &Settings,
        sealed: &Sealed,
    ) -> Result<Zeroizing<Vec<u8>>, ()> {
        if self.id != sealed.key_id || !(17..=4112).contains(&sealed.ciphertext.len()) || !s.valid()
        {
            return Err(());
        }
        let nonce: [u8; 12] = sealed.nonce.as_slice().try_into().map_err(|_| ())?;
        let mut data = Zeroizing::new(sealed.ciphertext.clone());
        let len = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad(user, id, s)),
                &mut data,
            )
            .map_err(|_| ())?
            .len();
        data.truncate(len);
        if data.is_empty() || data.len() > 4096 || !data.iter().all(|b| (0x21..=0x7e).contains(b)) {
            return Err(());
        }
        Ok(data)
    }
}
pub(crate) fn valid_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Provider {
    pub id: String,
    #[serde(flatten)]
    pub settings: Settings,
    pub has_credential: bool,
    pub last_test_status: String,
    pub last_test_message: String,
}
pub(crate) fn same_origin(headers: &HeaderMap, expected: &str) -> bool {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|v| v != "same-origin")
    {
        return false;
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    match origins.next() {
        Some(v) => origins.next().is_none() && v.to_str().ok() == Some(expected),
        None => headers
            .get("sec-fetch-site")
            .is_some_and(|v| v == "same-origin"),
    }
}
pub(crate) async fn account(
    config: &AuthConfig,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<(Arc<AuthStore>, String), Box<Response>> {
    let (store, user, _) = account_session(config, headers, mutation).await?;
    Ok((store, user))
}
pub(crate) async fn account_session(
    config: &AuthConfig,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<(Arc<AuthStore>, String, String), Box<Response>> {
    let store = config
        .store
        .as_ref()
        .ok_or_else(|| Box::new(error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    let (session_id, session, user) = identify(store, config, headers)
        .await
        .map_err(|s| Box::new(error(s, "identity_unavailable")))?
        .ok_or_else(|| Box::new(error(StatusCode::UNAUTHORIZED, "unauthorized")))?;
    if mutation {
        let origin = crate::public_url::beta_origin().ok_or_else(|| {
            Box::new(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "beta_origin_unavailable",
            ))
        })?;
        if !same_origin(headers, &origin) || session.risk_until > crate::store::now_millis() {
            return Err(Box::new(error(
                StatusCode::FORBIDDEN,
                "provider_mutation_requires_same_origin_and_current_session",
            )));
        }
    }
    let binding = hex::encode(Sha256::digest(
        serde_json::to_vec(&["beta-chat-session-v1", &user.id, &session_id, &session.csrf])
            .expect("strings"),
    ));
    Ok((store.clone(), user.id, binding))
}
pub(crate) fn response(status: StatusCode, value: Value) -> Response {
    let mut r = (status, Json(value)).into_response();
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    r
}
fn store_error() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_storage_unavailable",
    )
}
pub async fn list(State(config): State<AuthConfig>, headers: HeaderMap) -> Response {
    let (store, user) = match account(&config, &headers, false).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    match store.list_ai_providers(&user).await {
        Ok(p) => response(StatusCode::OK, json!({"providers":p})),
        Err(_) => store_error(),
    }
}
async fn save(
    config: AuthConfig,
    headers: HeaderMap,
    id: Option<String>,
    input: Mutation,
) -> Response {
    let (store, user) = match account(&config, &headers, true).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if id.as_deref().is_some_and(|v| !valid_id(v)) {
        return error(StatusCode::NOT_FOUND, "provider_not_found");
    }
    let Some(key) = ProviderKey::from_env() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "secure_provider_storage_not_configured",
        );
    };
    match store
        .save_ai_provider(&user, id.as_deref(), &input, &key)
        .await
    {
        Ok(Ok(Some(p))) => response(
            if id.is_some() {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            },
            json!({"provider":p}),
        ),
        Ok(Ok(None)) => error(StatusCode::NOT_FOUND, "provider_not_found"),
        Ok(Err(msg)) => error(StatusCode::BAD_REQUEST, msg),
        Err(_) => store_error(),
    }
}
pub async fn create(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    input: Result<Json<Mutation>, axum::extract::rejection::JsonRejection>,
) -> Response {
    match input {
        Ok(Json(input)) => save(config, headers, None, input).await,
        Err(_) => error(StatusCode::BAD_REQUEST, "Invalid provider settings."),
    }
}
pub async fn update(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
    input: Result<Json<Mutation>, axum::extract::rejection::JsonRejection>,
) -> Response {
    match input {
        Ok(Json(input)) => save(config, headers, Some(id), input).await,
        Err(_) => error(StatusCode::BAD_REQUEST, "Invalid provider settings."),
    }
}
pub async fn delete(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (store, user) = match account(&config, &headers, true).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if !valid_id(&id) {
        return error(StatusCode::NOT_FOUND, "provider_not_found");
    }
    match store.delete_ai_provider(&user, &id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "provider_not_found"),
        Err(_) => store_error(),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeQuery {
    model: Option<String>,
}
/// Explicit account-owned, bounded network probe. No provider output is returned.
pub async fn test_connection(
    State(config): State<AuthConfig>,
    headers: HeaderMap,
    Path(id): Path<String>,
    query: Result<axum::extract::Query<ProbeQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (store, user) = match account(&config, &headers, true).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if !valid_id(&id) {
        return error(StatusCode::NOT_FOUND, "provider_not_found");
    }
    let Ok(axum::extract::Query(query)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_model_selection");
    };
    let resolved = match query.model {
        Some(raw) => {
            if crate::model_router::Selection::parse(&raw).is_none_or(|s| s.provider_id != id) {
                return error(StatusCode::BAD_REQUEST, "invalid_model_selection");
            }
            crate::model_router::resolve(&store, &user, &raw).await
        }
        None => crate::model_router::default_probe_route(&store, &user, &id).await,
    };
    let route = match resolved {
        Ok(r) => r,
        Err(e) => return e.response(),
    };
    let snapshot = route.snapshot;
    if std::env::var("CODELOCAL_BETA_PROVIDER_PROBES").as_deref() != Ok("1") {
        return response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok":false,"error":"provider_probes_disabled"}),
        );
    }
    let Some(key) = ProviderKey::from_env() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "secure_provider_storage_not_configured",
        );
    };
    for (scope, subject, limit) in [
        ("beta-provider-probe-account", user.as_str(), 10),
        ("beta-provider-probe-global", "all", 60),
    ] {
        match store.rate_limit(scope, subject, limit, 60).await {
            Ok(true) => {}
            Ok(false) => {
                return error(StatusCode::TOO_MANY_REQUESTS, "provider_probe_rate_limited");
            }
            Err(_) => return store_error(),
        }
    }
    // Limit concurrent outbound probes per backend process; never queue.
    static PROBES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let Ok(_permit) = PROBES.try_acquire() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "provider_probe_busy");
    };
    let plaintext = match key.open(&user, &id, &snapshot.provider.settings, &snapshot.sealed) {
        Ok(v) => v,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_credential_unavailable",
            );
        }
    };
    let credential = match std::str::from_utf8(&plaintext) {
        Ok(v) => v,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider_credential_unavailable",
            );
        }
    };
    // A later concurrent update or delete cannot attach this result to a
    // different configuration. Already-started requests cannot be recalled.
    let result =
        crate::provider_transport::probe(&snapshot.provider.settings, &route.model, credential)
            .await;
    drop(plaintext);
    let (status, message) = match result {
        Ok(()) => ("ok", "Provider returned a valid assistant response."),
        Err(e) => ("error", e.code()),
    };
    match store
        .record_ai_provider_probe(&user, &id, snapshot.revision, status, message)
        .await
    {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::CONFLICT, "provider_changed_during_probe"),
        Err(_) => return store_error(),
    }
    if result.is_ok() {
        response(
            StatusCode::OK,
            json!({"ok":true,"testedModel":route.model,"provider":Provider{last_test_status:status.into(),last_test_message:message.into(),..snapshot.provider}}),
        )
    } else {
        response(StatusCode::BAD_GATEWAY, json!({"ok":false,"error":message}))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn unauthenticated_provider_routes_fail_closed() {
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
            ("GET", "/api/v1/dashboard/ai/providers".to_owned()),
            ("POST", "/api/v1/dashboard/ai/providers".to_owned()),
            ("PATCH", format!("/api/v1/dashboard/ai/providers/{id}")),
            ("DELETE", format!("/api/v1/dashboard/ai/providers/{id}")),
            ("POST", format!("/api/v1/dashboard/ai/providers/{id}/test")),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
    #[test]
    fn input_and_origin_validation() {
        for u in [
            "http://api.example.com",
            "https://127.0.0.1",
            "https://api.local",
            "https://user:pass@api.example.com",
            "https://api.example.com/?a=b",
            "https://api.example.com:444",
            "https://api.example.com/%2f",
        ] {
            assert!(normalized_url(u).is_none(), "{u}");
        }
        assert_eq!(
            normalized_url("https://9router.codelocal.cloud/v1/").unwrap(),
            "https://9router.codelocal.cloud/v1"
        );
        let m:Mutation=serde_json::from_value(json!({"name":"Custom","baseUrl":"https://api.example.com/v1","models":["vendor/model:free"],"apiKey":"test-key","protocol":"responses"})).unwrap();
        let s = m.settings(None).unwrap();
        assert!(s.valid());
        assert_eq!(m.credential().unwrap(), Some("test-key"));
        let bad: Mutation =
            serde_json::from_value(json!({"models":["duplicate","duplicate"]})).unwrap();
        assert!(bad.settings(Some(&s)).is_err());
        let mut h = HeaderMap::new();
        assert!(!same_origin(&h, "https://beta.example.com"));
        h.insert(header::ORIGIN, "https://evil.example.com".parse().unwrap());
        assert!(!same_origin(&h, "https://beta.example.com"));
        h.insert(header::ORIGIN, "https://beta.example.com".parse().unwrap());
        assert!(same_origin(&h, "https://beta.example.com"));
        h.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!same_origin(&h, "https://beta.example.com"));
    }
    #[test]
    fn credential_bound_to_owner_endpoint_and_protocol() {
        let m:Mutation=serde_json::from_value(json!({"name":"Custom","baseUrl":"https://api.example.com/v1","models":["model"],"apiKey":"test-key"})).unwrap();
        let s = m.settings(None).unwrap();
        let key = ProviderKey::from_hex(&"12".repeat(32)).unwrap();
        let a = key.seal("user", "provider", &s, "test-key").unwrap();
        let b = key.seal("user", "provider", &s, "test-key").unwrap();
        assert_ne!(a.nonce, b.nonce);
        assert_ne!(a.ciphertext, b.ciphertext);
        let decrypt =
            |user: &str, settings: &Settings| key.open(user, "provider", settings, &a).ok();
        assert_eq!(decrypt("user", &s).unwrap().as_slice(), b"test-key");
        assert!(decrypt("other", &s).is_none());
        assert!(key.open("user", "other", &s, &a).is_err());
        let wrong = ProviderKey::from_hex(&"34".repeat(32)).unwrap();
        assert!(wrong.open("user", "provider", &s, &a).is_err());
        let mut corrupt = key.seal("user", "provider", &s, "test-key").unwrap();
        corrupt.ciphertext[0] ^= 1;
        assert!(key.open("user", "provider", &s, &corrupt).is_err());
        let mut changed = s.clone();
        changed.base_url = "https://other.example.com".into();
        assert!(decrypt("user", &changed).is_none());
        changed = s.clone();
        changed.protocol = "responses".into();
        assert!(decrypt("user", &changed).is_none());
    }
}
