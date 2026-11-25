//! Beta-only PostgreSQL user store and Redis session store. No implicit migrations.
//!
//! Go compatibility: codelocal_users columns, 30-day JSON SessionState, securityVersion.
//! Operational isolation: environment variables are BETA_ONLY and session keys are namespaced.
//! During initial migration only loopback development stores are accepted (NoTls).
use deadpool_postgres::{Manager, Pool};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fmt,
    str::FromStr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_postgres::NoTls;

pub const SESSION_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
const SESSION_PREFIX: &str = "codelocal:beta:session:";
const LOGIN_PREFIX: &str = "codelocal:beta:login-account:";

#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl Error for StoreError {}

fn unavailable(reason: &str) -> StoreError {
    StoreError(reason.to_owned())
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: String,
    pub email: String,
    pub password_hash: String,
    pub password_salt: String,
    pub password_changed_at: i64,
    pub security_version: i64,
    pub referral_code: String,
    pub referred_by_code: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecuritySignal {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub user_id: String,
    pub csrf: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub security_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<SecuritySignal>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub risk_until: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl SessionState {
    pub fn invalid_for_user(&self, user: &User) -> bool {
        if self.security_version > 0 && user.security_version > 0 {
            self.security_version != user.security_version
        } else {
            user.password_changed_at > 0 && self.created_at < user.password_changed_at
        }
    }
}

pub struct AuthStore {
    pool: Pool,
    redis: redis::Client,
}

impl AuthStore {
    /// Explicit opt-in with beta-only vars. Refuse partial configuration or external
    /// PostgreSQL without TLS: an unfinished beta must never talk to live Cloud.
    pub async fn from_beta_env() -> Result<Option<Arc<Self>>, StoreError> {
        let db_url = env::var("CODELOCAL_BETA_DATABASE_URL").unwrap_or_default();
        let redis_url = env::var("CODELOCAL_BETA_REDIS_URL").unwrap_or_default();
        if db_url.is_empty() && redis_url.is_empty() {
            return Ok(None);
        }
        if db_url.is_empty() || redis_url.is_empty() {
            return Err(unavailable(
                "beta auth requires both CODELOCAL_BETA_DATABASE_URL and CODELOCAL_BETA_REDIS_URL",
            ));
        }
        let pg_config = tokio_postgres::Config::from_str(&db_url)
            .map_err(|_| unavailable("invalid CODELOCAL_BETA_DATABASE_URL"))?;
        let db_name = pg_config
            .get_dbname()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !db_name.contains("beta") {
            return Err(unavailable(
                "refusing database not named for beta; create an isolated *_beta database",
            ));
        }
        let hosts = pg_config.get_hosts();
        if hosts.is_empty() || !hosts.iter().all(|host| matches!(
            host,
            tokio_postgres::config::Host::Tcp(name) if matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
        )) {
            return Err(unavailable("remote PostgreSQL requires verified TLS support; beta auth only permits local DB for now"));
        }
        if !is_loopback_redis(&redis_url) {
            return Err(unavailable("beta auth only permits loopback Redis for now"));
        }
        if env::var("CODELOCAL_BETA_SECURITY_BINDING_SECRET")
            .ok()
            .is_none_or(|value| value.trim().len() < 32)
        {
            return Err(unavailable(
                "CODELOCAL_BETA_SECURITY_BINDING_SECRET must be configured with >=32 characters",
            ));
        }
        let manager = Manager::new(pg_config, NoTls);
        let pool = Pool::builder(manager)
            .max_size(8)
            .build()
            .map_err(|_| unavailable("unable to construct beta PostgreSQL pool"))?;
        let client = redis::Client::open(redis_url)
            .map_err(|_| unavailable("invalid beta Redis configuration"))?;
        let store = Self {
            pool,
            redis: client,
        };
        store.verify_connections().await?;
        Ok(Some(Arc::new(store)))
    }

    async fn verify_connections(&self) -> Result<(), StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("beta PostgreSQL unavailable"))?;
        // We intentionally do not run Go schema migrations automatically.
        let columns: i64 = client.query_one(
            "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='codelocal_users' AND column_name IN ('id','email','password_hash','password_salt','password_changed_at','security_version','referral_code','referred_by_code','created_at')",
            &[],
        ).await.map_err(|_| unavailable("beta account schema check failed"))?.get(0);
        if columns != 9 {
            return Err(unavailable(
                "beta codelocal_users schema is missing columns; run reviewed SQL bootstrap first",
            ));
        }
        let audit_ready: bool = client
            .query_one(
                "SELECT to_regclass('codelocal_audit_logs') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|_| unavailable("beta audit schema check failed"))?
            .get(0);
        if !audit_ready {
            return Err(unavailable(
                "beta codelocal_audit_logs table is missing; apply reviewed SQL bootstrap",
            ));
        }
        let pair_schema_ready: bool = client.query_one(
            "SELECT to_regclass('codelocal_devices') IS NOT NULL AND to_regclass('codelocal_pairings') IS NOT NULL", &[],
        ).await.map_err(|_| unavailable("beta pairing schema check failed"))?.get(0);
        if !pair_schema_ready {
            return Err(unavailable(
                "beta device tables missing; apply reviewed 002_beta_devices.sql",
            ));
        }
        let workspace_ready: bool = client
            .query_one(
                "SELECT to_regclass('codelocal_workspaces') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|_| unavailable("beta workspace schema check failed"))?
            .get(0);
        if !workspace_ready {
            return Err(unavailable(
                "beta workspace tables missing; apply 003_beta_workspaces.sql",
            ));
        }
        let usage_ready: bool = client
            .query_one(
                "SELECT to_regclass('codelocal_mcp_usage') IS NOT NULL
              AND to_regclass('codelocal_dashboard_chat_usage') IS NOT NULL
              AND to_regclass('codelocal_beta_mcp_usage_events') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|_| unavailable("beta usage schema check failed"))?
            .get(0);
        if !usage_ready {
            return Err(unavailable(
                "beta usage tables missing; apply reviewed 004_beta_usage.sql",
            ));
        }
        let secret_ready: bool = client
            .query_one(
                "SELECT to_regclass('codelocal_beta_runtime_secrets') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|_| unavailable("beta secret schema check failed"))?
            .get(0);
        if !secret_ready {
            return Err(unavailable(
                "beta secret table missing; apply reviewed 006_beta_runtime_secrets.sql",
            ));
        }
        let oauth_ready: bool = client.query_one("SELECT to_regclass('codelocal_beta_oauth_clients') IS NOT NULL AND to_regclass('codelocal_beta_oauth_codes') IS NOT NULL AND to_regclass('codelocal_beta_oauth_access') IS NOT NULL", &[]).await.map_err(|_| unavailable("beta OAuth schema check failed"))?.get(0);
        if !oauth_ready {
            return Err(unavailable(
                "beta OAuth tables missing; apply reviewed 007_beta_oauth.sql",
            ));
        }
        let settings_ready: bool = client
            .query_one(
                "SELECT to_regclass('codelocal_beta_runtime_preferences') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|_| unavailable("beta settings schema check failed"))?
            .get(0);
        if !settings_ready {
            return Err(unavailable(
                "beta settings table missing; apply reviewed 005_beta_runtime_settings.sql",
            ));
        }
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        let _: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|_| unavailable("beta Redis PING failed"))?;
        Ok(())
    }

    pub async fn by_email(&self, email: &str) -> Result<Option<User>, StoreError> {
        self.find_user("email", email).await
    }

    pub async fn by_id(&self, user_id: &str) -> Result<Option<User>, StoreError> {
        self.find_user("id", user_id).await
    }

    async fn find_user(&self, by: &str, value: &str) -> Result<Option<User>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("beta PostgreSQL unavailable"))?;
        let query = match by {
            "email" => {
                "SELECT id,email,password_hash,password_salt,password_changed_at,security_version,referral_code,referred_by_code,created_at FROM codelocal_users WHERE email=$1"
            }
            "id" => {
                "SELECT id,email,password_hash,password_salt,password_changed_at,security_version,referral_code,referred_by_code,created_at FROM codelocal_users WHERE id=$1"
            }
            _ => return Err(unavailable("unsupported user lookup")),
        };
        let row = client
            .query_opt(query, &[&value])
            .await
            .map_err(|_| unavailable("beta user query failed"))?;
        Ok(row.map(|row| User {
            id: row.get(0),
            email: row.get(1),
            password_hash: row.get(2),
            password_salt: row.get(3),
            password_changed_at: row.get(4),
            security_version: row.get(5),
            referral_code: row.get(6),
            referred_by_code: row.get(7),
            created_at: row.get(8),
        }))
    }

    pub async fn throttle_login(&self, normalized_email: &str) -> Result<bool, StoreError> {
        // Mirrors Go's 12/10m account ceiling; atomic Lua avoids concurrent bypass.
        const LUA: &str = "local n=redis.call('INCR',KEYS[1]); if n==1 then redis.call('EXPIRE',KEYS[1],600) end; return n";
        let digest = Sha256::digest(normalized_email.as_bytes());
        let key = format!("{LOGIN_PREFIX}{}", hex::encode(digest));
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        let count: i64 = redis::cmd("EVAL")
            .arg(LUA)
            .arg(1)
            .arg(&key)
            .query_async(&mut conn)
            .await
            .map_err(|_| unavailable("beta login rate limiter unavailable"))?;
        Ok(count <= 12)
    }

    pub async fn read_session(&self, session_id: &str) -> Result<Option<SessionState>, StoreError> {
        if !valid_session_id(session_id) {
            return Ok(None);
        }
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        let raw: Option<String> = conn
            .get(format!("{SESSION_PREFIX}{session_id}"))
            .await
            .map_err(|_| unavailable("beta session lookup failed"))?;
        Ok(raw
            .and_then(|raw| serde_json::from_str::<SessionState>(&raw).ok())
            .filter(|session| !session.user_id.is_empty() && !session.csrf.is_empty()))
    }

    pub async fn create_session(&self, value: &SessionState) -> Result<String, StoreError> {
        let payload =
            serde_json::to_string(value).map_err(|_| unavailable("unable to encode session"))?;
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        for _ in 0..3 {
            let mut bytes = [0_u8; 40];
            getrandom::fill(&mut bytes).map_err(|_| unavailable("secure random unavailable"))?;
            let id = hex::encode(bytes);
            let key = format!("{SESSION_PREFIX}{id}");
            let result: Option<String> = redis::cmd("SET")
                .arg(&key)
                .arg(&payload)
                .arg("EX")
                .arg(SESSION_TTL_SECONDS)
                .arg("NX")
                .query_async(&mut conn)
                .await
                .map_err(|_| unavailable("beta session storage failed"))?;
            if result.as_deref() == Some("OK") {
                return Ok(id);
            }
        }
        Err(unavailable("unable to allocate unique beta session"))
    }

    pub async fn update_session(&self, id: &str, state: &SessionState) -> Result<(), StoreError> {
        if !valid_session_id(id) {
            return Err(unavailable("invalid beta session identifier"));
        }
        let payload =
            serde_json::to_string(state).map_err(|_| unavailable("unable to encode session"))?;
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        // Replace without extending TTL, and do not recreate expired sessions.
        let script = "if redis.call('EXISTS',KEYS[1])==0 then return 0 end; redis.call('SET',KEYS[1],ARGV[1],'KEEPTTL'); return 1";
        let updated: i64 = redis::cmd("EVAL")
            .arg(script)
            .arg(1)
            .arg(format!("{SESSION_PREFIX}{id}"))
            .arg(payload)
            .query_async(&mut conn)
            .await
            .map_err(|_| unavailable("beta session update failed"))?;
        if updated != 1 {
            return Err(unavailable("beta session expired"));
        }
        Ok(())
    }

    pub async fn delete_session(&self, id: &str) -> Result<(), StoreError> {
        if !valid_session_id(id) {
            return Ok(());
        }
        let mut conn = self
            .redis
            .get_multiplexed_async_connection()
            .await
            .map_err(|_| unavailable("beta Redis unavailable"))?;
        let _: i64 = conn
            .del(format!("{SESSION_PREFIX}{id}"))
            .await
            .map_err(|_| unavailable("beta session revocation failed"))?;
        Ok(())
    }

    pub async fn audit(
        &self,
        user_id: Option<&str>,
        event: &str,
        detail: serde_json::Value,
    ) -> Result<(), StoreError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| unavailable("beta PostgreSQL unavailable"))?;
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| unavailable("secure random unavailable"))?;
        let id = hex::encode(bytes);
        let detail_str = detail.to_string();
        // Avoid depending on tokio-postgres serde_json sql features.
        client.execute(
            "INSERT INTO codelocal_audit_logs(id,user_id,event,detail,created_at) VALUES($1,$2,$3,($4::text)::jsonb,$5)",
            &[&id, &user_id, &event, &detail_str, &now_millis()],
        ).await.map_err(|_| unavailable("beta login audit unavailable"))?;
        Ok(())
    }
}

fn is_loopback_redis(value: &str) -> bool {
    let Ok(parsed) = url::Url::parse(value) else {
        return false;
    };
    parsed.scheme() == "redis"
        && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

pub fn valid_session_id(id: &str) -> bool {
    id.len() == 80 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

// Auth flow operations share the same store, credentials, and isolation checks.
include!("store_auth_flows.rs");
include!("store_devices.rs");
include!("store_workspaces.rs");
include!("store_presence.rs");
include!("store_usage.rs");
include!("store_invite.rs");
include!("store_admin.rs");
include!("store_runtime_settings.rs");
include!("store_runtime_secrets.rs");
include!("store_oauth.rs");
include!("store_knowledge.rs");
include!("store_agent_monitor.rs");
include!("store_ai_providers.rs");
include!("store_chat_threads.rs");
include!("store_tool_approvals.rs");

#[cfg(test)]
mod tests {
    use super::*;

    async fn integration_overview(app: &axum::Router, cookies: &str) -> serde_json::Value {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/dashboard/overview")
                    .header(header::COOKIE, cookies)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn integration_invite(app: &axum::Router, cookies: &str) -> serde_json::Value {
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/invite")
                    .header(header::COOKIE, cookies)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn sample_user() -> User {
        User {
            id: "user1".into(),
            email: "someone@example.com".into(),
            password_hash: "hash".into(),
            password_salt: "salt".into(),
            password_changed_at: 200,
            security_version: 3,
            referral_code: "ABC123".into(),
            referred_by_code: None,
            created_at: 100,
        }
    }

    #[test]
    fn session_json_matches_go_field_names() {
        let state = SessionState {
            user_id: "user1".into(),
            csrf: "csrf123".into(),
            created_at: 250,
            security_version: 3,
            security: Some(SecuritySignal {
                device_hash: "abc".into(),
                agent_hash: "def".into(),
                network_hash: String::new(),
            }),
            risk_until: 0,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["userId"], "user1");
        assert_eq!(json["createdAt"], 250);
        assert_eq!(json["securityVersion"], 3);
        assert_eq!(json["security"]["deviceHash"], "abc");
        assert!(json.get("riskUntil").is_none());
        let recovered: SessionState = serde_json::from_value(json).unwrap();
        assert_eq!(recovered.security.unwrap().agent_hash, "def");
    }

    #[test]
    fn go_security_version_revocation_contract() {
        let user = sample_user();
        let mut s = SessionState {
            user_id: user.id.clone(),
            csrf: "csrf".into(),
            created_at: 250,
            security_version: 3,
            security: None,
            risk_until: 0,
        };
        assert!(!s.invalid_for_user(&user));
        s.security_version = 2;
        assert!(s.invalid_for_user(&user));
        s.security_version = 0;
        s.created_at = 199;
        assert!(s.invalid_for_user(&user));
        s.created_at = 200;
        assert!(!s.invalid_for_user(&user));
    }

    #[test]
    fn refuses_malformed_session_ids() {
        assert!(!valid_session_id("bad"));
        assert!(!valid_session_id(&"g".repeat(80)));
        assert!(valid_session_id(&"a".repeat(80)));
    }

    /// Integration test against disposable local *_beta PostgreSQL and Redis stores.
    /// Explicitly ignored by default because it creates and deletes real test rows.
    #[tokio::test]
    #[ignore = "requires CODELOCAL_BETA_DATABASE_URL, CODELOCAL_BETA_REDIS_URL and beta security secret"]
    async fn isolated_beta_login_account_logout_real_stores() {
        use crate::{auth::AuthConfig, router_with_auth};
        use axum::{
            body::Body,
            http::{Request, StatusCode, header},
        };
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let store = AuthStore::from_beta_env()
            .await
            .unwrap()
            .expect("isolated beta store required");
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).unwrap();
        let suffix = hex::encode(random);
        let user_id = format!("rust-beta-test-{suffix}");
        let email = format!("rust-beta-{suffix}@example.test");
        let referral = format!("R{}", suffix[..5].to_uppercase());
        let pwd = "test-password-not-production";
        let salt = "fixed-integration-salt";
        let hash = crate::password::hash_password(pwd, salt).unwrap();
        let client = store.pool.get().await.unwrap();
        client.execute(
            "INSERT INTO codelocal_users(id,email,password_hash,password_salt,created_at,referral_code) VALUES($1,$2,$3,$4,$5,$6)",
            &[&user_id, &email, &hash, &salt, &now_millis(), &referral],
        ).await.unwrap();
        drop(client);
        let persisted = store.by_email(&email).await.unwrap().unwrap();
        assert_eq!(persisted.id, user_id);
        assert!(crate::password::verify_password(
            pwd,
            &persisted.password_salt,
            &persisted.password_hash
        ));
        // Keep the real-store audit write in the E2E preflight so a broken
        // PostgreSQL JSONB parameter fails at the exact operation.
        store
            .audit(
                Some(&user_id),
                "auth.integration_preflight",
                serde_json::json!({"test":"beta_isolated"}),
            )
            .await
            .unwrap();

        let mut config = AuthConfig::from_env();
        config.store = Some(store.clone());
        config.admin_emails.clear();
        let mut admin_config = config.clone();
        admin_config.admin_emails.push(email.clone());
        let admin_app = router_with_auth(admin_config);
        let app = router_with_auth(config);
        let csrf_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/csrf")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_response.status(), StatusCode::OK);
        let csrf_cookie = csrf_response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let body = csrf_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let token = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["csrf"]
            .as_str()
            .unwrap()
            .to_owned();

        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("email", &email)
            .append_pair("password", pwd)
            .append_pair("csrf", &token)
            .append_pair("next", "/dashboard")
            .finish();
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, csrf_cookie)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::SEE_OTHER);
        let cookies: Vec<_> = login
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned())
            .collect();
        assert_eq!(cookies.len(), 2);
        let combined = cookies.join("; ");

        let account_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/account")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(account_response.status(), StatusCode::OK);
        let account_body = account_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let account: serde_json::Value = serde_json::from_slice(&account_body).unwrap();
        assert_eq!(account["email"], email);
        assert_eq!(account["csrf"], token);
        assert_eq!(account["userId"], user_id);

        // OAuth public client registration, actual consent, PKCE and one-use exchange.
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let origin = crate::public_url::beta_origin().unwrap();
        let resource = format!("{origin}/mcp");
        let callback = "http://127.0.0.1:5050/callback";
        let registered=app.clone().oneshot(Request::builder().method("POST").uri("/register")
            .header(header::CONTENT_TYPE,"application/json")
            .body(Body::from(serde_json::json!({"client_name":"CI OAuth fixture","redirect_uris":[callback]}).to_string())).unwrap())
            .await.unwrap();
        assert_eq!(registered.status(), StatusCode::CREATED);
        let client_json: serde_json::Value =
            serde_json::from_slice(&registered.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let oauth_client = client_json["client_id"].as_str().unwrap();
        let consent = |csrf: &str, redirect: &str| {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            fields
                .append_pair("client_id", oauth_client)
                .append_pair("redirect_uri", redirect)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("response_type", "code")
                .append_pair("resource", &resource)
                .append_pair("scope", "mcp:tools")
                .append_pair("state", "ci-state")
                .append_pair("csrf", csrf);
            Request::builder()
                .method("POST")
                .uri("/authorize")
                .header(header::COOKIE, &combined)
                .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(fields.finish()))
                .unwrap()
        };
        let mut query = form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("client_id", oauth_client)
            .append_pair("redirect_uri", callback)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("response_type", "code")
            .append_pair("resource", &resource)
            .append_pair("scope", "mcp:tools")
            .append_pair("state", "ci-state");
        let context_path = format!("/api/v1/oauth/authorize-context?{}", query.finish());
        let consent_context = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&context_path)
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(consent_context.status(), StatusCode::OK);
        let context_json: serde_json::Value = serde_json::from_slice(
            &consent_context
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(context_json["clientId"], oauth_client);
        assert_eq!(context_json["email"], email);
        assert_eq!(context_json["csrf"], token);
        assert_eq!(
            app.clone()
                .oneshot(consent("wrong", callback))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(consent(
                    &token,
                    "https://unregistered.example.test/callback"
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let approved = app
            .clone()
            .oneshot(consent(&token, callback))
            .await
            .unwrap();
        assert_eq!(approved.status(), StatusCode::FOUND);
        let callback_url =
            url::Url::parse(approved.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let pairs = callback_url
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(pairs["state"], "ci-state");
        let oauth_code = &pairs["code"];
        let exchange = |proof: &str, redirect: &str, audience: &str| {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            fields
                .append_pair("grant_type", "authorization_code")
                .append_pair("client_id", oauth_client)
                .append_pair("code", oauth_code)
                .append_pair("code_verifier", proof)
                .append_pair("redirect_uri", redirect)
                .append_pair("resource", audience);
            Request::builder()
                .method("POST")
                .uri("/token")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(fields.finish()))
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(exchange(&"a".repeat(43), callback, &resource))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(exchange(
                    verifier,
                    "http://127.0.0.1:5051/callback",
                    &resource
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(exchange(
                    verifier,
                    callback,
                    "https://wrong.example.test/mcp"
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let exchanged = app
            .clone()
            .oneshot(exchange(verifier, callback, &resource))
            .await
            .unwrap();
        assert_eq!(exchanged.status(), StatusCode::OK);
        assert_eq!(exchanged.headers()[header::CACHE_CONTROL], "no-store");
        let token_json: serde_json::Value =
            serde_json::from_slice(&exchanged.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(token_json["scope"], "mcp:tools");
        assert!(token_json.get("refresh_token").is_none());
        let access = token_json["access_token"].as_str().unwrap();
        assert_eq!(
            app.clone()
                .oneshot(exchange(verifier, callback, &resource))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let db = store.pool.get().await.unwrap();
        let hashed = oauth_hash(access);
        let row=db.query_one("SELECT token_hash,user_id,resource FROM codelocal_beta_oauth_access WHERE token_hash=$1",&[&hashed]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), hashed);
        assert_ne!(row.get::<_, String>(0), access);
        assert_eq!(row.get::<_, String>(1), user_id);
        assert_eq!(row.get::<_, String>(2), resource);
        drop(db);
        let mcp_call = |token: &str, request: serde_json::Value| {
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(request.to_string()))
                .unwrap()
        };
        let init = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"CI","version":"1"}}});
        let authenticated = app
            .clone()
            .oneshot(mcp_call(access, init.clone()))
            .await
            .unwrap();
        assert_eq!(authenticated.status(), StatusCode::OK);
        let init_data: serde_json::Value = serde_json::from_slice(
            &authenticated
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(init_data["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            app.clone()
                .oneshot(mcp_call(&"a".repeat(43), init.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let listing = app
            .clone()
            .oneshot(mcp_call(
                access,
                serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            ))
            .await
            .unwrap();
        let tools_json: serde_json::Value =
            serde_json::from_slice(&listing.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(tools_json["result"]["tools"].as_array().unwrap().len(), 1);
        let workspace_request = serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"workspace","arguments":{"action":"list"}}});
        let empty = app
            .clone()
            .oneshot(mcp_call(access, workspace_request.clone()))
            .await
            .unwrap();
        let empty_json: serde_json::Value =
            serde_json::from_slice(&empty.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let catalog: serde_json::Value =
            serde_json::from_str(empty_json["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(catalog["items"].as_array().unwrap().is_empty());
        assert_eq!(catalog["remoteExecutionAvailable"], false);
        let first_usage = store.usage_report(&user_id).await.unwrap().all_time;
        assert_eq!(first_usage.calls, 1);
        assert_eq!(
            first_usage.input_tokens_estimated,
            workspace_request["params"]["arguments"]
                .to_string()
                .chars()
                .count()
                .div_ceil(4) as i64
        );
        assert_eq!(
            first_usage.output_tokens_estimated,
            empty_json["result"].to_string().chars().count().div_ceil(4) as i64
        );
        let denied=app.clone().oneshot(mcp_call(access,serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"terminal","arguments":{"action":"run"}}}))).await.unwrap();
        let denied_json: serde_json::Value =
            serde_json::from_slice(&denied.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(denied_json["error"]["code"], -32602);
        let db = store.pool.get().await.unwrap();
        db.execute(
            "UPDATE codelocal_beta_oauth_access SET expires_at=$2 WHERE token_hash=$1",
            &[&hashed, &(now_millis() - 1)],
        )
        .await
        .unwrap();
        assert_eq!(
            app.clone()
                .oneshot(mcp_call(access, init.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        db.execute(
            "UPDATE codelocal_beta_oauth_access SET expires_at=$2 WHERE token_hash=$1",
            &[&hashed, &(now_millis() + 60000)],
        )
        .await
        .unwrap();
        db.execute("UPDATE codelocal_beta_oauth_access SET security_version=security_version+1 WHERE token_hash=$1",&[&hashed]).await.unwrap();
        assert_eq!(
            app.clone()
                .oneshot(mcp_call(access, init.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        db.execute("UPDATE codelocal_beta_oauth_access SET security_version=security_version-1 WHERE token_hash=$1",&[&hashed]).await.unwrap();
        drop(db);
        let revoke_body = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", oauth_client)
            .append_pair("token", access)
            .finish();
        let revoked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/revoke")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(revoke_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(
            app.clone()
                .oneshot(mcp_call(access, init))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let db = store.pool.get().await.unwrap();
        assert!(
            db.query_opt(
                "SELECT token_hash FROM codelocal_beta_oauth_access WHERE token_hash=$1",
                &[&hashed]
            )
            .await
            .unwrap()
            .is_none()
        );
        db.execute(
            "DELETE FROM codelocal_beta_oauth_clients WHERE client_id=$1",
            &[&oauth_client],
        )
        .await
        .unwrap();
        drop(db);
        let no_devices = integration_overview(&app, &combined).await;
        assert_eq!(no_devices["user"]["email"], email);
        assert_eq!(no_devices["user"]["isAdmin"], false);
        assert_eq!(no_devices["devices"]["paired"], 0);
        assert_eq!(no_devices["devices"]["online"], 0);
        assert_eq!(no_devices["workspaces"]["total"], 0);
        assert_eq!(no_devices["usage"]["available"], true);
        assert_eq!(no_devices["usage"]["allTime"]["calls"], 1);
        assert!(no_devices.get("skills").is_none()); // unported service is not fabricated

        let no_invites = integration_invite(&app, &combined).await;
        assert_eq!(no_invites["referralCode"], referral);
        assert_eq!(no_invites["directCount"], 0);
        assert_eq!(no_invites["activeCount"], 0);
        let guest_id = format!("rust-beta-invite-{suffix}");
        let guest_email = format!("alice-{suffix}@example.test");
        let guest_code = format!("I{}", suffix[..5].to_uppercase());
        let client = store.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO codelocal_users(id,email,password_hash,password_salt,
                created_at,referral_code,referred_by_code)
             VALUES($1,$2,$3,$4,$5,$6,$7)",
                &[
                    &guest_id,
                    &guest_email,
                    &hash,
                    &salt,
                    &now_millis(),
                    &guest_code,
                    &referral,
                ],
            )
            .await
            .unwrap();
        drop(client);
        // Real-store provider CRUD and encrypted key isolation.
        let provider_path = "/api/v1/dashboard/ai/providers";
        let provider_request =
            |method: &str, path: &str, request_origin: &str, payload: serde_json::Value| {
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .header(header::ORIGIN, request_origin)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap()
            };
        let payload = serde_json::json!({"name":"Fixture Provider","baseUrl":"https://api.example.com/v1","protocol":"chat_completions","models":["vendor/model","vendor/second:free"],"modelLabels":{"vendor/model":"Fixture model"},"apiKey":"only-beta-test-provider-key","enabled":true});
        let denied = app
            .clone()
            .oneshot(provider_request(
                "POST",
                provider_path,
                "https://foreign.example.com",
                payload.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let created = app
            .clone()
            .oneshot(provider_request("POST", provider_path, &origin, payload))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let body = created.into_body().collect().await.unwrap().to_bytes();
        let p: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(p["provider"]["hasCredential"], true);
        assert!(!p.to_string().contains("only-beta-test-provider-key"));
        let pid = p["provider"]["id"].as_str().unwrap();
        let path = format!("{provider_path}/{pid}");
        let selection = format!("byo:{pid}:vendor/second:free");
        let catalog_request = || {
            provider_request(
                "GET",
                "/api/v1/dashboard/models",
                &origin,
                serde_json::Value::Null,
            )
        };
        let model_catalog = app.clone().oneshot(catalog_request()).await.unwrap();
        assert_eq!(model_catalog.status(), StatusCode::OK);
        let catalog: serde_json::Value = serde_json::from_slice(
            &model_catalog
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(
            catalog["models"],
            serde_json::json!([format!("byo:{pid}:vendor/model"), selection])
        );
        assert_eq!(catalog["model_options"][0]["label"], "Fixture model");
        assert_eq!(catalog["chatAvailable"], false);
        let route = crate::model_router::resolve(&store, &user_id, &selection)
            .await
            .unwrap();
        assert_eq!(route.model, "vendor/second:free");
        assert_eq!(route.snapshot.provider.id, pid);
        // Real-store approval lifecycle. Synthetic fixture tickets only; no outbound model calls.
        let mut approval_config = AuthConfig::from_env();
        approval_config.store = Some(store.clone());
        let auth_request = provider_request("GET", provider_path, &origin, serde_json::Value::Null);
        let (_, approval_user, approval_session) =
            crate::ai_providers::account_session(&approval_config, auth_request.headers(), true)
                .await
                .ok()
                .unwrap();
        assert_eq!(approval_user, user_id);
        let fixture_ticket = |request: &str, expires: i64| {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).unwrap();
            let mut t = crate::chat_approvals::Ticket {
                id: hex::encode(bytes),
                session: approval_session.clone(),
                request: request.into(),
                proposal: r#"{"callId":"fixture_call","name":"workspace_list","arguments":{}}"#
                    .into(),
                digest: String::new(),
                model: selection.clone(),
                endpoint: crate::chat_threads::binding(&route.snapshot.provider.settings),
                target: "a".repeat(64),
                state: "pending".into(),
                created: expires - 120_000,
                expires,
                execution_intent: false,
                native_context: None,
            };
            t.digest = t.digest_for(&user_id);
            t
        };
        let ticket = fixture_ticket(&"e".repeat(64), now_millis() + 120_000);
        store.insert_tool_ticket(&user_id, &ticket).await.unwrap();
        assert!(matches!(
            store.insert_tool_ticket(&user_id, &ticket).await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        assert!(matches!(
            store
                .tool_ticket(&guest_id, &approval_session, &ticket.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        assert!(matches!(
            store
                .tool_ticket(&user_id, &"0".repeat(64), &ticket.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        let approval_path = format!("/api/v1/dashboard/chat/approvals/{}", ticket.id);
        let res = app
            .clone()
            .oneshot(provider_request(
                "GET",
                &approval_path,
                &origin,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let report: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(report["state"], "pending");
        assert_eq!(report["resultStored"], false);
        assert_eq!(report["shareState"], "not_claimed");
        assert_eq!(report["executionAvailable"], false);
        assert!(!report.to_string().contains(&approval_session));
        let body = serde_json::json!({"decision":"deny","proposalDigest":ticket.digest});
        let res = app
            .clone()
            .oneshot(provider_request(
                "POST",
                &approval_path,
                "https://foreign.example.com",
                body.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = app
            .clone()
            .oneshot(provider_request(
                "POST",
                &approval_path,
                &origin,
                serde_json::json!({"decision":"deny","proposalDigest":"b".repeat(64)}),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let res = app
            .clone()
            .oneshot(provider_request(
                "POST",
                &approval_path,
                &origin,
                body.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            store
                .tool_ticket(&user_id, &approval_session, &ticket.id)
                .await
                .unwrap()
                .state,
            "denied"
        );
        let res = app
            .clone()
            .oneshot(provider_request("POST", &approval_path, &origin, body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let t2 = fixture_ticket(&"f".repeat(64), now_millis() + 120_000);
        store.insert_tool_ticket(&user_id, &t2).await.unwrap();
        // Test CAS independently of the opt-in approval handler and scope recheck.
        let (a, b) = tokio::join!(
            store.decide_tool_ticket(&user_id, &approval_session, &t2, "approved"),
            store.decide_tool_ticket(&user_id, &approval_session, &t2, "approved")
        );
        let approved = match (a, b) {
            (Ok(t), Err(crate::chat_approvals::Failure::Conflict))
            | (Err(crate::chat_approvals::Failure::Conflict), Ok(t)) => t,
            _ => panic!("expected exactly one decision"),
        };
        assert_eq!(approved.state, "approved");
        assert!(matches!(
            store
                .execute_metadata_ticket(
                    &user_id,
                    &approval_session,
                    &approved.id,
                    &approved.digest
                )
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let mut executable = fixture_ticket(&"1".repeat(64), now_millis() + 120_000);
        executable.execution_intent = true;
        executable.native_context = crate::chat_native::Context::capture(
            "chat_completions",
            "Fixture original prompt",
            crate::chat_native::Call {
                call_id: "fixture_call".into(),
                item_id: None,
                name: "workspace_list".into(),
                arguments: "{}".into(),
            },
        );
        assert!(executable.native_context.is_some());
        executable.target = crate::chat_approvals::list_target(&user_id);
        executable.digest = executable.digest_for(&user_id);
        store
            .insert_tool_ticket(&user_id, &executable)
            .await
            .unwrap();
        assert!(matches!(
            store
                .execute_metadata_ticket(
                    &user_id,
                    &approval_session,
                    &executable.id,
                    &executable.digest
                )
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let executable = store
            .decide_tool_ticket(&user_id, &approval_session, &executable, "approved")
            .await
            .unwrap();
        assert!(matches!(
            store
                .execute_metadata_ticket(
                    &guest_id,
                    &approval_session,
                    &executable.id,
                    &executable.digest
                )
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        assert!(matches!(
            store
                .execute_metadata_ticket(
                    &user_id,
                    &"0".repeat(64),
                    &executable.id,
                    &executable.digest
                )
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        assert!(matches!(
            store
                .execute_metadata_ticket(
                    &user_id,
                    &approval_session,
                    &executable.id,
                    &"2".repeat(64)
                )
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let (one, two) = tokio::join!(
            store.execute_metadata_ticket(
                &user_id,
                &approval_session,
                &executable.id,
                &executable.digest
            ),
            store.execute_metadata_ticket(
                &user_id,
                &approval_session,
                &executable.id,
                &executable.digest
            )
        );
        let (consumed, result) = match (one, two) {
            (Ok(v), Err(crate::chat_approvals::Failure::Conflict))
            | (Err(crate::chat_approvals::Failure::Conflict), Ok(v)) => v,
            _ => panic!("expected exactly one committed metadata execution"),
        };
        assert_eq!(consumed.state, "consumed");
        assert_eq!(result["coverage"], "registered_metadata_only");
        assert_eq!(result["remoteExecutionAvailable"], false);
        let db = store.pool.get().await.unwrap();
        let stored: String = db
            .query_one(
                "SELECT result FROM codelocal_beta_tool_approvals WHERE user_id=$1 AND id=$2",
                &[&user_id, &consumed.id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
            result
        );
        drop(db);
        let receipt = store
            .tool_receipt(&user_id, &approval_session, &consumed.id)
            .await
            .unwrap();
        assert_eq!(receipt.result.as_deref(), Some(stored.as_str()));
        assert!(receipt.claimed_at.is_none());
        assert!(matches!(
            store
                .tool_receipt(&guest_id, &approval_session, &consumed.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        assert!(matches!(
            store
                .tool_receipt(&user_id, &"0".repeat(64), &consumed.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        let result_url = format!("/api/v1/dashboard/chat/approvals/{}/result", consumed.id);
        let recovered = app
            .clone()
            .oneshot(provider_request(
                "GET",
                &result_url,
                &origin,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        let recovered: serde_json::Value =
            serde_json::from_slice(&recovered.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(recovered["result"], result);
        assert_eq!(recovered["providerReceiptVerified"], false);
        let foreign = app
            .clone()
            .oneshot(provider_request(
                "GET",
                &result_url,
                "https://foreign.example.com",
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
        let (share_ticket, share_result) = store
            .continuation_snapshot(&user_id, &approval_session, &consumed.id)
            .await
            .unwrap();
        assert_eq!(share_result, stored);
        assert_eq!(share_ticket.native_context, executable.native_context);
        assert!(matches!(
            store
                .continuation_snapshot(&guest_id, &approval_session, &consumed.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        assert!(matches!(
            store
                .continuation_snapshot(&user_id, &"0".repeat(64), &consumed.id)
                .await,
            Err(crate::chat_approvals::Failure::Missing)
        ));
        let revision = route.snapshot.revision;
        let consent = "3".repeat(64);
        assert!(matches!(
            store
                .claim_continuation(
                    &user_id,
                    &share_ticket,
                    &share_result,
                    revision + 1,
                    &consent
                )
                .await,
            Err(crate::chat_approvals::Failure::Scope)
        ));
        assert!(matches!(
            store
                .claim_continuation(&user_id, &share_ticket, "{}", revision, &consent)
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let (first, second) = tokio::join!(
            store.claim_continuation(&user_id, &share_ticket, &share_result, revision, &consent),
            store.claim_continuation(&user_id, &share_ticket, &share_result, revision, &consent)
        );
        assert!(matches!(
            (first, second),
            (Ok(()), Err(crate::chat_approvals::Failure::Conflict))
                | (Err(crate::chat_approvals::Failure::Conflict), Ok(()))
        ));
        let receipt = store
            .tool_receipt(&user_id, &approval_session, &consumed.id)
            .await
            .unwrap();
        assert!(receipt.claimed_at.is_some());
        assert_eq!(receipt.result.as_deref(), Some(stored.as_str()));
        assert!(matches!(
            store
                .continuation_snapshot(&user_id, &approval_session, &consumed.id)
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        assert!(matches!(
            store
                .decide_tool_ticket(&user_id, &approval_session, &executable, "revoked")
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let revoked = store
            .decide_tool_ticket(&user_id, &approval_session, &approved, "revoked")
            .await
            .unwrap();
        assert_eq!(revoked.state, "revoked");
        assert!(matches!(
            store
                .decide_tool_ticket(&user_id, &approval_session, &approved, "revoked")
                .await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        let expired = fixture_ticket(&"0".repeat(64), now_millis() - 1);
        assert!(matches!(
            store.insert_tool_ticket(&user_id, &expired).await,
            Err(crate::chat_approvals::Failure::Conflict)
        ));
        // Real-store thread lifecycle and atomic completed-turn persistence.
        let thread_path = "/api/v1/dashboard/chat/threads";
        let created = app
            .clone()
            .oneshot(provider_request(
                "POST",
                thread_path,
                &origin,
                serde_json::json!({"model":selection,"workspaceKey":""}),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let t: serde_json::Value =
            serde_json::from_slice(&created.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let tid = t["thread"]["id"].as_str().unwrap();
        let thread_url = format!("{thread_path}/{tid}");
        let history_url = format!("/api/v1/dashboard/chat/history?threadId={tid}");
        assert_eq!(t["thread"]["model"], selection);
        assert!(store.chat_threads(&guest_id).await.unwrap().is_empty());
        assert!(matches!(
            store.chat_history(&guest_id, tid).await,
            Err(crate::chat_threads::ThreadError::Missing)
        ));
        assert!(matches!(
            store.rename_chat_thread(&guest_id, tid, "Forbidden").await,
            Err(crate::chat_threads::ThreadError::Missing)
        ));
        let renamed = app
            .clone()
            .oneshot(provider_request(
                "PATCH",
                &thread_url,
                &origin,
                serde_json::json!({"title":"Fixture conversation"}),
            ))
            .await
            .unwrap();
        assert_eq!(renamed.status(), StatusCode::OK);
        let bind = crate::chat_threads::binding(&route.snapshot.provider.settings);
        let rid = "c".repeat(64);
        assert!(matches!(
            store
                .reserve_chat_turn(&guest_id, tid, &selection, &bind, &rid)
                .await,
            Err(crate::chat_threads::ThreadError::Missing)
        ));
        assert!(matches!(
            store
                .reserve_chat_turn(&user_id, tid, &selection, &"f".repeat(64), &rid)
                .await,
            Err(crate::chat_threads::ThreadError::RouteChanged)
        ));
        let reserved = store
            .reserve_chat_turn(&user_id, tid, &selection, &bind, &rid)
            .await
            .unwrap();
        assert!(reserved.history.is_empty());
        assert!(matches!(
            store
                .reserve_chat_turn(&user_id, tid, &selection, &bind, &"d".repeat(64))
                .await,
            Err(crate::chat_threads::ThreadError::Busy)
        ));
        assert!(matches!(
            store.remove_chat_thread(&user_id, tid, false).await,
            Err(crate::chat_threads::ThreadError::Busy)
        ));
        assert!(
            store
                .finish_chat_turn(&user_id, tid, &"d".repeat(64), "wrong", "wrong", false)
                .await
                .is_err()
        );
        store
            .finish_chat_turn(&user_id, tid, &rid, "hello", "reply", false)
            .await
            .unwrap();
        let history = app
            .clone()
            .oneshot(provider_request(
                "GET",
                &history_url,
                &origin,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(history.status(), StatusCode::OK);
        let h: serde_json::Value =
            serde_json::from_slice(&history.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            h["messages"],
            serde_json::json!([{"role":"user","content":"hello"},{"role":"assistant","content":"reply"}])
        );
        assert!(matches!(
            store
                .reserve_chat_turn(&user_id, tid, &selection, &bind, &rid)
                .await,
            Err(crate::chat_threads::ThreadError::Duplicate)
        ));
        let rid2 = "d".repeat(64);
        let next = store
            .reserve_chat_turn(&user_id, tid, &selection, &bind, &rid2)
            .await
            .unwrap();
        assert_eq!(next.history.len(), 2);
        assert_eq!(
            store
                .chat_request_outcome(&user_id, tid, &rid)
                .await
                .unwrap()
                .state,
            "completed"
        );
        assert_eq!(
            store
                .chat_request_outcome(&user_id, tid, &rid2)
                .await
                .unwrap()
                .state,
            "active"
        );
        assert_eq!(
            store
                .chat_request_outcome(&user_id, tid, &"f".repeat(64))
                .await
                .unwrap()
                .state,
            "unknown"
        );
        assert!(matches!(
            store.chat_request_outcome(&guest_id, tid, &rid).await,
            Err(crate::chat_threads::ThreadError::Missing)
        ));
        store.release_chat_turn(&user_id, tid, &rid2).await.unwrap();
        assert_eq!(
            store
                .chat_request_outcome(&user_id, tid, &rid2)
                .await
                .unwrap()
                .state,
            "not_saved"
        );
        let raw_request = "fixture-request-12345";
        let rid3 = crate::chat_stream::request_id(&user_id, raw_request);
        store
            .reserve_chat_turn(&user_id, tid, &selection, &bind, &rid3)
            .await
            .unwrap();
        store
            .finish_chat_turn(&user_id, tid, &rid3, "second", "answer", true)
            .await
            .unwrap();
        let outcome_url =
            format!("/api/v1/dashboard/chat/request?threadId={tid}&requestId={raw_request}");
        let response = app
            .clone()
            .oneshot(provider_request(
                "GET",
                &outcome_url,
                &origin,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let outcome: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            outcome,
            serde_json::json!({"state":"completed","reply":"answer","truncated":true})
        );
        let page = store
            .chat_history_page(&user_id, tid, None, 1)
            .await
            .unwrap();
        assert_eq!(page.messages[0].content, "second");
        let older = store
            .chat_history_page(&user_id, tid, page.next_before, 1)
            .await
            .unwrap();
        assert_eq!(older.messages[0].content, "hello");
        assert!(older.next_before.is_none());
        assert!(
            store
                .finish_chat_turn(&user_id, tid, &rid2, "late", "late", false)
                .await
                .is_err()
        );
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "DELETE",
                    &history_url,
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(store.chat_history(&user_id, tid).await.unwrap().is_empty());
        assert!(matches!(
            store
                .reserve_chat_turn(&user_id, tid, &selection, &bind, &rid)
                .await,
            Err(crate::chat_threads::ThreadError::Duplicate)
        ));
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "DELETE",
                    &thread_url,
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(matches!(
            store.chat_history(&user_id, tid).await,
            Err(crate::chat_threads::ThreadError::Missing)
        ));
        assert!(store.chat_threads(&user_id).await.unwrap().is_empty());
        assert!(matches!(
            crate::model_router::resolve(&store, &guest_id, &selection).await,
            Err(crate::model_router::RouteError::NotFound)
        ));
        assert!(matches!(
            crate::model_router::resolve(&store, &user_id, &format!("byo:{pid}:missing")).await,
            Err(crate::model_router::RouteError::UnknownModel)
        ));
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "POST",
                    &format!("{path}/test?model=byo:{}:vendor/model", "b".repeat(32)),
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "POST",
                    &format!("{path}/test?model=byo:{pid}:missing"),
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let client = store.pool.get().await.unwrap();
        let row=client.query_one("SELECT nonce,ciphertext FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2",&[&user_id,&pid]).await.unwrap();
        let nonce: Vec<u8> = row.get(0);
        let ciphertext: Vec<u8> = row.get(1);
        assert_eq!(nonce.len(), 12);
        assert_ne!(ciphertext, b"only-beta-test-provider-key");
        drop(client);
        assert!(store.list_ai_providers(&guest_id).await.unwrap().is_empty());
        assert!(!store.delete_ai_provider(&guest_id, pid).await.unwrap());
        let key = crate::ai_providers::ProviderKey::from_env().unwrap();
        let change: crate::ai_providers::Mutation =
            serde_json::from_value(serde_json::json!({"enabled":false})).unwrap();
        assert!(
            store
                .save_ai_provider(&guest_id, Some(pid), &change, &key)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        let denied = app
            .clone()
            .oneshot(provider_request(
                "PATCH",
                &path,
                &origin,
                serde_json::json!({"baseUrl":"https://other.example.com/v1"}),
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        let snapshot = store
            .ai_provider_probe_snapshot(&user_id, pid)
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .ai_provider_probe_snapshot(&guest_id, pid)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            key.open(&user_id, pid, &snapshot.provider.settings, &snapshot.sealed)
                .unwrap()
                .as_slice(),
            b"only-beta-test-provider-key"
        );
        let updated = app
            .clone()
            .oneshot(provider_request(
                "PATCH",
                &path,
                &origin,
                serde_json::json!({"enabled":false}),
            ))
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        assert!(
            !store
                .record_ai_provider_probe(&user_id, pid, snapshot.revision, "ok", "fixture")
                .await
                .unwrap()
        );
        assert!(
            !store
                .record_ai_provider_probe(&guest_id, pid, snapshot.revision, "ok", "fixture")
                .await
                .unwrap()
        );
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "POST",
                    &format!("{path}/test"),
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let list = app
            .clone()
            .oneshot(provider_request(
                "GET",
                provider_path,
                &origin,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let value: serde_json::Value =
            serde_json::from_slice(&list.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(value["providers"][0]["enabled"], false);
        let disabled_catalog = app.clone().oneshot(catalog_request()).await.unwrap();
        let disabled_catalog: serde_json::Value = serde_json::from_slice(
            &disabled_catalog
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(disabled_catalog["models"], serde_json::json!([]));
        assert!(matches!(
            crate::model_router::resolve(&store, &user_id, &selection).await,
            Err(crate::model_router::RouteError::Disabled)
        ));
        assert!(!value.to_string().contains("ciphertext"));
        assert!(!value.to_string().contains("only-beta-test-provider-key"));
        let client = store.pool.get().await.unwrap();
        let row=client.query_one("SELECT nonce,ciphertext FROM codelocal_beta_ai_providers WHERE user_id=$1 AND id=$2",&[&user_id,&pid]).await.unwrap();
        assert_eq!(row.get::<_, Vec<u8>>(0), nonce);
        assert_eq!(row.get::<_, Vec<u8>>(1), ciphertext);
        drop(client);
        assert_eq!(
            app.clone()
                .oneshot(provider_request(
                    "DELETE",
                    &path,
                    &origin,
                    serde_json::Value::Null
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(store.list_ai_providers(&user_id).await.unwrap().is_empty());
        let invite = integration_invite(&app, &combined).await;
        assert_eq!(invite["directCount"], 1);
        assert_eq!(invite["activeCount"], 0);
        assert_eq!(invite["members"][0]["emailMasked"], "al***@example.test");
        assert_eq!(invite["members"][0]["status"], "offline");
        assert!(!invite.to_string().contains(&guest_email));
        assert!(!invite.to_string().contains(&guest_id));
        assert!(
            store
                .invited_by_referral(&guest_code)
                .await
                .unwrap()
                .is_empty()
        );
        let guest_pair = store
            .create_pairing(&format!("guest-device-{suffix}"), "Guest Mac", "654321")
            .await
            .unwrap();
        assert!(
            store
                .approve_pairing(&guest_pair.pairing_id, "654321", &guest_id)
                .await
                .unwrap()
                .is_some()
        );
        let guest_credential_id = format!("cld_guest_{suffix}");
        let guest_proof = hex::encode(Sha256::digest(b"beta-guest-test-only"));
        assert!(
            store
                .claim_pairing(
                    &guest_pair.pairing_id,
                    "654321",
                    &guest_credential_id,
                    &guest_proof,
                    None
                )
                .await
                .unwrap()
                .is_some()
        );
        let guest_lease = store
            .begin_runtime_presence(&guest_credential_id, &[])
            .await
            .unwrap();
        let online_invite = integration_invite(&app, &combined).await;
        assert_eq!(online_invite["directCount"], 1);
        assert_eq!(online_invite["activeCount"], 1);
        assert_eq!(online_invite["members"][0]["status"], "runtime_online");

        let admin_request = || {
            Request::builder()
                .uri("/api/v1/admin")
                .header(header::COOKIE, &combined)
                .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                .header("x-admin", "true")
                .body(Body::empty())
                .unwrap()
        };
        let forbidden = app.clone().oneshot(admin_request()).await.unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let admin_response = admin_app.clone().oneshot(admin_request()).await.unwrap();
        assert_eq!(admin_response.status(), StatusCode::OK);
        assert_eq!(admin_response.headers()[header::CACHE_CONTROL], "no-store");
        let admin_bytes = admin_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let admin_data: serde_json::Value = serde_json::from_slice(&admin_bytes).unwrap();
        let admin_rows = admin_data["users"].as_array().unwrap();
        let owner = admin_rows.iter().find(|row| row["id"] == user_id).unwrap();
        let guest = admin_rows.iter().find(|row| row["id"] == guest_id).unwrap();
        assert_eq!(owner["inviteCount"], 1);
        assert_eq!(guest["runtimeActive"], true);
        assert_eq!(guest["mcpActive"], false);
        assert_eq!(guest["email"], guest_email);
        assert!(!admin_data.to_string().contains("passwordHash"));
        assert!(!admin_data.to_string().contains("credentialId"));
        assert!(!admin_data.to_string().contains("secretHash"));
        store
            .clear_runtime_presence(&guest_credential_id, &guest_lease)
            .await
            .unwrap();
        let offline_again = integration_invite(&app, &combined).await;
        assert_eq!(offline_again["activeCount"], 0);
        // Re-pairing must not inherit old grants, preferences or credentials.
        let guest_device = store
            .authenticate_device(&guest_credential_id, &guest_proof)
            .await
            .unwrap()
            .unwrap();
        let guest_ws = WorkspaceMetadata {
            workspace_id: "guest-only-repo".into(),
            workspace_name: "Guest only".into(),
            managed: false,
            system_app: false,
        };
        store
            .sync_workspaces(&guest_device, std::slice::from_ref(&guest_ws))
            .await
            .unwrap();
        assert!(
            store
                .change_runtime_preference(
                    &guest_id,
                    &guest_device.device_id,
                    &guest_ws.workspace_id,
                    PreferenceChange::WorktreeLimit(Some(4))
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_pairing(
                    &guest_pair.pairing_id,
                    "654321",
                    &guest_credential_id,
                    &guest_proof,
                    None
                )
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store.list_workspace_catalog(&guest_id).await.unwrap().len(),
            1
        );
        let guest_knowledge = KnowledgeSnapshot {
            rust_files: 0,
            go_files: 0,
            python_files: 3,
            typescript_files: 0,
            javascript_files: 0,
            observations: 1,
            semantic_checks: 0,
            learned_checks: 0,
            scan_truncated: false,
        };
        assert!(
            store
                .publish_knowledge(
                    &guest_device,
                    &guest_ws.workspace_id,
                    Some(&guest_knowledge)
                )
                .await
                .unwrap()
        );
        assert_eq!(store.knowledge_catalog(&guest_id).await.unwrap().len(), 1);
        let agent_snapshot:crate::agent_monitor::Snapshot=serde_json::from_value(serde_json::json!({"version":1,"agent":{"state":"passed","required":1,"completed":1,"passed":1,"attempt":1},"verification":{"state":"no_current_checkpoint","required":0,"completed":0,"passed":0,"attempt":0}})).unwrap();
        assert!(
            store
                .publish_agent_snapshot(
                    &guest_device,
                    &guest_ws.workspace_id,
                    Some(&agent_snapshot)
                )
                .await
                .unwrap()
        );
        let reports = store.agent_snapshot_catalog(&guest_id).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["snapshot"]["agent"]["passed"], 1);
        assert!(
            store
                .agent_snapshot_catalog(&user_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .publish_agent_snapshot(&guest_device, &guest_ws.workspace_id, None)
                .await
                .unwrap()
        );
        assert!(
            store
                .agent_snapshot_catalog(&guest_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .publish_agent_snapshot(
                    &guest_device,
                    &guest_ws.workspace_id,
                    Some(&agent_snapshot)
                )
                .await
                .unwrap()
        );
        assert!(store.knowledge_catalog(&user_id).await.unwrap().is_empty());
        let graph = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/knowledge/graph")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(graph.status(), StatusCode::OK);
        let graph: serde_json::Value =
            serde_json::from_slice(&graph.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(graph["stats"]["workspaceSnapshots"], 0);
        assert!(!graph.to_string().contains("Guest only"));
        // The owner's new OAuth grant must not see the guest's real registered workspace.
        let isolation_client = store
            .register_oauth_client("CI catalog isolation", &[callback.to_owned()])
            .await
            .unwrap();
        let isolation_grant = OAuthGrant {
            client_id: &isolation_client.client_id,
            redirect_uri: callback,
            challenge: &challenge,
            resource: &resource,
        };
        let isolation_code = store
            .issue_oauth_code(&persisted, &isolation_grant)
            .await
            .unwrap()
            .unwrap();
        let isolation_access = store
            .exchange_oauth_code(&isolation_code, &isolation_grant)
            .await
            .unwrap()
            .unwrap();
        let isolated = app
            .clone()
            .oneshot(mcp_call(&isolation_access, workspace_request.clone()))
            .await
            .unwrap();
        assert_eq!(isolated.status(), StatusCode::OK);
        let isolated_json: serde_json::Value =
            serde_json::from_slice(&isolated.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let isolated_catalog: serde_json::Value = serde_json::from_str(
            isolated_json["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(isolated_catalog["items"].as_array().unwrap().is_empty());
        assert_eq!(
            store.usage_report(&guest_id).await.unwrap().all_time.calls,
            0
        );
        let replacement_pair = store
            .create_pairing(&guest_device.device_id, "Replacement Mac", "765432")
            .await
            .unwrap();
        assert!(
            store
                .approve_pairing(&replacement_pair.pairing_id, "765432", &guest_id)
                .await
                .unwrap()
                .is_some()
        );
        let replacement_id = format!("cld_replacement_{suffix}");
        let replacement_proof = hex::encode(Sha256::digest(b"beta-replacement-test-only"));
        let replacement = store
            .claim_pairing(
                &replacement_pair.pairing_id,
                "765432",
                &replacement_id,
                &replacement_proof,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .authenticate_device(&guest_credential_id, &guest_proof)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .list_workspace_catalog(&guest_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .registered_runtime_workspaces(&guest_id, &replacement.device_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.knowledge_catalog(&guest_id).await.unwrap().is_empty());
        assert!(
            store
                .agent_snapshot_catalog(&guest_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .publish_agent_snapshot(
                    &guest_device,
                    &guest_ws.workspace_id,
                    Some(&agent_snapshot)
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .publish_knowledge(
                    &guest_device,
                    &guest_ws.workspace_id,
                    Some(&guest_knowledge)
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .sync_workspaces(&guest_device, std::slice::from_ref(&guest_ws))
                .await
                .is_err()
        );
        store
            .sync_workspaces(&replacement, std::slice::from_ref(&guest_ws))
            .await
            .unwrap();
        let fresh = store
            .runtime_preference(&guest_id, &replacement.device_id, &guest_ws.workspace_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.max_worktrees, None);
        assert!(
            store
                .revoke_device(&guest_id, &replacement_id)
                .await
                .unwrap()
        );
        assert!(
            store
                .registered_runtime_workspaces(&guest_id, &replacement.device_id)
                .await
                .unwrap()
                .is_empty()
        );

        // Real account-scoped usage: measured gateway calls, idempotent recorded
        // MCP invocation, and provider-reported web chat tokens. No fake data.
        let initial_usage = store.usage_report(&user_id).await.unwrap();
        assert_eq!(initial_usage.all_time.calls, 2);
        assert_eq!(initial_usage.web_chat.windows.all_time.turns, 0);
        let mcp_event_id = format!("mcp-beta-event-{suffix}");
        let measured_mcp = McpUsageEvent {
            event_id: &mcp_event_id,
            user_id: &user_id,
            device_id: "test-device",
            workspace_id: "my-beta-workspace",
            tool: "read",
            calls: 1,
            input_bytes: 400,
            output_bytes: 240,
            input_tokens_est: 100,
            output_tokens_est: 60,
            created_at: now_millis(),
        };
        assert!(store.record_mcp_usage(&measured_mcp).await.unwrap());
        assert!(!store.record_mcp_usage(&measured_mcp).await.unwrap());
        let chat_event_id = format!("chat-beta-event-{suffix}");
        let reported_chat = ChatUsageEvent {
            event_id: &chat_event_id,
            user_id: &user_id,
            thread_id: "test-thread",
            model: "test-model",
            protocol: "openai",
            input_tokens: 42,
            output_tokens: 8,
            total_tokens: 50,
            created_at: now_millis(),
        };
        assert!(store.record_chat_usage(&reported_chat).await.unwrap());
        assert!(!store.record_chat_usage(&reported_chat).await.unwrap());
        let usage_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/usage")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(usage_resp.status(), StatusCode::OK);
        let usage_bytes = usage_resp.into_body().collect().await.unwrap().to_bytes();
        let usage: serde_json::Value = serde_json::from_slice(&usage_bytes).unwrap();
        assert_eq!(
            usage["scope"],
            "MCP payload only; not full AI model/provider billing tokens"
        );
        assert_eq!(usage["last24h"]["calls"], 3);
        assert_eq!(
            usage["mcp"]["allTime"]["inputTokensEstimated"],
            initial_usage.all_time.input_tokens_estimated + 100
        );
        assert_eq!(
            usage["mcp"]["allTime"]["totalTokensEstimated"],
            initial_usage.all_time.total_tokens_estimated + 160
        );
        assert_eq!(usage["webChat"]["last1h"]["turns"], 1);
        assert_eq!(usage["webChat"]["allTime"]["totalTokens"], 50);
        assert_eq!(usage["webChat"]["source"], "provider_reported");
        assert_eq!(usage["mcp"]["source"], "payload_estimated");
        assert_eq!(
            store
                .usage_report("other-isolated-account")
                .await
                .unwrap()
                .all_time
                .calls,
            0
        );

        // Real-store beta device + signed-workspace persistence gates.
        let pair = store
            .create_pairing(&format!("test-device-{suffix}"), "Test Mac", "123456")
            .await
            .unwrap();
        assert!(
            store
                .approve_pairing(&pair.pairing_id, "000000", &user_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .approve_pairing(&pair.pairing_id, "123456", &user_id)
                .await
                .unwrap()
                .is_some()
        );
        let credential_id = format!("cld_{suffix}");
        let socket_fixture_secret = "a".repeat(80);
        let secret_hash = hex::encode(Sha256::digest(socket_fixture_secret.as_bytes()));
        let signing = ed25519_dalek::SigningKey::from_bytes(&[31u8; 32]);
        let public_key = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(signing.verifying_key().as_bytes());
        let device = store
            .claim_pairing(
                &pair.pairing_id,
                "123456",
                &credential_id,
                &secret_hash,
                Some(&public_key),
            )
            .await
            .unwrap()
            .expect("approved pair claim");
        assert!(
            store
                .claim_pairing(
                    &pair.pairing_id,
                    "123456",
                    &credential_id,
                    &secret_hash,
                    Some(&public_key)
                )
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .authenticate_device(&credential_id, &secret_hash)
                .await
                .unwrap()
                .is_some()
        );
        let ws = WorkspaceMetadata {
            workspace_id: "my-beta-workspace".into(),
            workspace_name: "Beta Repo".into(),
            managed: false,
            system_app: false,
        };
        assert_eq!(store.sync_workspaces(&device, &[ws]).await.unwrap(), 0);
        crate::knowledge_e2e::verify_signed_knowledge(
            &app,
            &store,
            &device,
            &socket_fixture_secret,
            &signing,
            &combined,
            &guest_id,
        )
        .await;
        let settings_path = format!(
            "/api/v1/runtime/settings?scope=workspace&deviceId={}&workspaceId=my-beta-workspace",
            device.device_id
        );
        let settings_get = || {
            Request::builder()
                .uri(&settings_path)
                .header(header::COOKIE, &combined)
                .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                .body(Body::empty())
                .unwrap()
        };
        let settings_post = |endpoint: &str, csrf: &str, fields: &[(&str, &str)]| {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("scope", "workspace")
                .append_pair("deviceId", &device.device_id)
                .append_pair("workspaceId", "my-beta-workspace")
                .append_pair("csrf", csrf);
            for (key, value) in fields {
                form.append_pair(key, value);
            }
            Request::builder()
                .method("POST")
                .uri(endpoint)
                .header(header::COOKIE, &combined)
                .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.finish()))
                .unwrap()
        };
        let before_settings = app.clone().oneshot(settings_get()).await.unwrap();
        assert_eq!(before_settings.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &before_settings
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(body["effective"]["executionMode"], "safe");
        assert_eq!(body["effective"]["executionModeConfigured"], false);
        let denied = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/execution",
                "bad-csrf",
                &[("mode", "live")],
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let invalid = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/config",
                &token,
                &[
                    ("key", "CODELOCAL_MAX_WORKTREES"),
                    ("value", "21"),
                    ("action", "set"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let saved = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/execution",
                &token,
                &[("mode", "live")],
            ))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let result: serde_json::Value =
            serde_json::from_slice(&saved.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(result["runtimeApplied"], false);
        let saved_limit = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/config",
                &token,
                &[
                    ("key", "CODELOCAL_MAX_WORKTREES"),
                    ("value", "5"),
                    ("action", "set"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(saved_limit.status(), StatusCode::OK);
        let persisted = store
            .runtime_preference(&user_id, &device.device_id, "my-beta-workspace")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.mode.as_deref(), Some("live"));
        assert_eq!(persisted.max_worktrees, Some(5));
        let get_saved = app.clone().oneshot(settings_get()).await.unwrap();
        assert_eq!(get_saved.status(), StatusCode::OK);
        let saved_body: serde_json::Value =
            serde_json::from_slice(&get_saved.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            saved_body["effective"]["values"]["CODELOCAL_MAX_WORKTREES"],
            "5"
        );
        assert_eq!(saved_body["layer"]["executionMode"], "live");

        // Disposable test values, never real credentials.
        let sample_value = "integration-fixture-not-a-credential";
        let key =
            crate::runtime_secrets::SecretKey::from_env().expect("ephemeral CI encryption key");
        let global = key
            .seal(&user_id, "", "", "GLOBAL_FIXTURE", sample_value)
            .unwrap();
        assert!(
            store
                .change_runtime_secret(&user_id, "", "", "GLOBAL_FIXTURE", Some(global))
                .await
                .unwrap()
        );
        let scoped = key
            .seal(
                &user_id,
                &device.device_id,
                "",
                "DEVICE_FIXTURE",
                sample_value,
            )
            .unwrap();
        assert!(
            store
                .change_runtime_secret(
                    &user_id,
                    &device.device_id,
                    "",
                    "DEVICE_FIXTURE",
                    Some(scoped)
                )
                .await
                .unwrap()
        );
        let denied_secret = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/secret",
                "wrong-csrf",
                &[
                    ("name", "WORKSPACE_FIXTURE"),
                    ("value", sample_value),
                    ("action", "set"),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(denied_secret.status(), StatusCode::FORBIDDEN);
        let write_secret = || {
            settings_post(
                "/api/v1/runtime/settings/secret",
                &token,
                &[
                    ("name", "WORKSPACE_FIXTURE"),
                    ("value", sample_value),
                    ("action", "set"),
                ],
            )
        };
        let saved_secret = app.clone().oneshot(write_secret()).await.unwrap();
        assert_eq!(saved_secret.status(), StatusCode::OK);
        let saved_response = saved_secret.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&saved_response).contains(sample_value));
        let client = store.pool.get().await.unwrap();
        let encrypted_row=client.query_one(
            "SELECT nonce,ciphertext FROM codelocal_beta_runtime_secrets WHERE user_id=$1 AND device_id=$2 AND workspace_id=$3 AND name='WORKSPACE_FIXTURE'",
            &[&user_id,&device.device_id,&"my-beta-workspace"]
        ).await.unwrap();
        let first_nonce: Vec<u8> = encrypted_row.get(0);
        let first_cipher: Vec<u8> = encrypted_row.get(1);
        assert_eq!(first_nonce.len(), 12);
        assert_eq!(first_cipher.len(), sample_value.len() + 16);
        assert!(!String::from_utf8_lossy(&first_cipher).contains(sample_value));
        drop(client);
        assert_eq!(
            app.clone().oneshot(write_secret()).await.unwrap().status(),
            StatusCode::OK
        );
        let client = store.pool.get().await.unwrap();
        let replacement=client.query_one(
            "SELECT nonce,ciphertext FROM codelocal_beta_runtime_secrets WHERE user_id=$1 AND name='WORKSPACE_FIXTURE'",
            &[&user_id]
        ).await.unwrap();
        assert_ne!(first_nonce, replacement.get::<_, Vec<u8>>(0));
        assert_ne!(first_cipher, replacement.get::<_, Vec<u8>>(1));
        drop(client);
        let secret_settings = app.clone().oneshot(settings_get()).await.unwrap();
        assert_eq!(secret_settings.status(), StatusCode::OK);
        assert_eq!(secret_settings.headers()[header::CACHE_CONTROL], "no-store");
        let raw = secret_settings
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(!String::from_utf8_lossy(&raw).contains(sample_value));
        let secret_dto: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            secret_dto["layer"]["secrets"]["WORKSPACE_FIXTURE"]["configured"],
            true
        );
        assert!(
            secret_dto["layer"]["secrets"]
                .get("GLOBAL_FIXTURE")
                .is_none()
        );
        assert_eq!(
            secret_dto["effective"]["secrets"]["GLOBAL_FIXTURE"]["configured"],
            true
        );
        assert_eq!(
            secret_dto["effective"]["secrets"]["DEVICE_FIXTURE"]["configured"],
            true
        );
        assert_eq!(
            secret_dto["effective"]["secrets"]["WORKSPACE_FIXTURE"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .runtime_secret_refs(&guest_id, "", "")
                .await
                .unwrap()
                .effective
                .is_empty()
        );
        assert!(
            !store
                .change_runtime_secret(
                    &guest_id,
                    &device.device_id,
                    "my-beta-workspace",
                    "WORKSPACE_FIXTURE",
                    None
                )
                .await
                .unwrap()
        );
        let removed_secret = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/secret",
                &token,
                &[("name", "WORKSPACE_FIXTURE"), ("action", "delete")],
            ))
            .await
            .unwrap();
        assert_eq!(removed_secret.status(), StatusCode::OK);
        assert!(
            !store
                .runtime_secret_refs(&user_id, &device.device_id, "my-beta-workspace")
                .await
                .unwrap()
                .layer
                .contains_key("WORKSPACE_FIXTURE")
        );
        assert_eq!(
            app.clone().oneshot(write_secret()).await.unwrap().status(),
            StatusCode::OK
        );
        let client = store.pool.get().await.unwrap();
        let audit_leak:bool=client.query_one(
            "SELECT EXISTS(SELECT 1 FROM codelocal_audit_logs WHERE user_id=$1 AND event='runtime.secret_updated' AND position($2 in detail::text)>0)",
            &[&user_id,&sample_value]
        ).await.unwrap().get(0);
        assert!(!audit_leak);
        drop(client);
        assert!(
            store
                .runtime_preference(&guest_id, &device.device_id, "my-beta-workspace")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .change_runtime_preference(
                    &guest_id,
                    &device.device_id,
                    "my-beta-workspace",
                    PreferenceChange::WorktreeLimit(Some(8))
                )
                .await
                .unwrap()
        );
        let reset_limit = app
            .clone()
            .oneshot(settings_post(
                "/api/v1/runtime/settings/config",
                &token,
                &[("key", "CODELOCAL_MAX_WORKTREES"), ("action", "delete")],
            ))
            .await
            .unwrap();
        assert_eq!(reset_limit.status(), StatusCode::OK);
        let reset = store
            .runtime_preference(&user_id, &device.device_id, "my-beta-workspace")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reset.max_worktrees, None);
        assert_eq!(reset.mode.as_deref(), Some("live"));
        assert_eq!(
            store.list_workspace_catalog(&user_id).await.unwrap().len(),
            1
        );
        assert_eq!(
            store
                .registered_runtime_workspaces(&user_id, &device.device_id)
                .await
                .unwrap(),
            vec!["my-beta-workspace".to_owned()]
        );
        let visible = vec!["my-beta-workspace".to_owned()];
        crate::runtime_e2e::verify_socket(
            app.clone(),
            &store,
            &device,
            &socket_fixture_secret,
            &signing,
            &visible,
        )
        .await;
        let old_lease = store
            .begin_runtime_presence(&credential_id, &visible)
            .await
            .unwrap();
        assert_eq!(
            store
                .runtime_presence(&credential_id)
                .await
                .unwrap()
                .unwrap()
                .workspace_ids,
            visible
        );
        let current_lease = store
            .begin_runtime_presence(&credential_id, &visible)
            .await
            .unwrap();
        assert!(
            !store
                .refresh_runtime_presence(&credential_id, &old_lease, &[])
                .await
                .unwrap()
        );
        store
            .clear_runtime_presence(&credential_id, &old_lease)
            .await
            .unwrap();
        assert_eq!(
            store
                .runtime_presence(&credential_id)
                .await
                .unwrap()
                .unwrap()
                .lease,
            current_lease.lease
        );
        assert!(
            store
                .refresh_runtime_presence(&credential_id, &current_lease, &visible)
                .await
                .unwrap()
        );
        let live_catalog_response = app
            .clone()
            .oneshot(mcp_call(&isolation_access, workspace_request.clone()))
            .await
            .unwrap();
        assert_eq!(live_catalog_response.status(), StatusCode::OK);
        let live_rpc: serde_json::Value = serde_json::from_slice(
            &live_catalog_response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        let live_catalog: serde_json::Value =
            serde_json::from_str(live_rpc["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(live_catalog["items"].as_array().unwrap().len(), 1);
        assert_eq!(live_catalog["items"][0]["workspaceId"], "my-beta-workspace");
        assert_eq!(live_catalog["items"][0]["runtimeOnline"], true);
        assert!(!live_catalog.to_string().contains("credentialId"));
        assert!(!live_catalog.to_string().contains("guest-only-repo"));
        let key = format!("{}::my-beta-workspace", device.device_id);
        assert_eq!(live_catalog["items"][0]["workspaceKey"], key);
        let info_request = |workspace_key: &str| {
            serde_json::json!({"jsonrpc":"2.0","id":31,"method":"tools/call",
            "params":{"name":"workspace","arguments":{"action":"info","workspaceKey":workspace_key}}})
        };
        let response = app
            .clone()
            .oneshot(mcp_call(&isolation_access, info_request(&key)))
            .await
            .unwrap();
        let info: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(info["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["workspace"]["workspaceKey"], key);
        assert_eq!(data["workspace"]["runtimeOnline"], true);
        assert_eq!(data["remoteExecutionAvailable"], false);
        let foreign_key = format!("{}::guest-only-repo", guest_device.device_id);
        let response = app
            .clone()
            .oneshot(mcp_call(&isolation_access, info_request(&foreign_key)))
            .await
            .unwrap();
        let rejected: serde_json::Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(rejected["error"]["code"], -32602);
        let live_overview = integration_overview(&app, &combined).await;
        assert_eq!(live_overview["devices"]["paired"], 1);
        assert_eq!(live_overview["devices"]["online"], 1);
        assert_eq!(live_overview["workspaces"]["total"], 1);
        assert_eq!(live_overview["workspaces"]["active"], 1);
        assert_eq!(
            live_overview["workspaces"]["recent"][0]["workspaceName"],
            "Beta Repo"
        );
        assert_eq!(live_overview["workspaces"]["recent"][0]["status"], "active");
        assert_eq!(
            live_overview["workspaces"]["recent"][0]["runtimeOnline"],
            true
        );
        assert_eq!(live_overview["usage"]["last24h"]["calls"], 5);
        assert!(!live_overview.to_string().contains("secret_hash"));
        assert!(!live_overview.to_string().contains("credentialId"));
        assert!(!live_overview.to_string().contains("publicKey"));
        store
            .clear_runtime_presence(&credential_id, &current_lease)
            .await
            .unwrap();
        assert!(
            store
                .runtime_presence(&credential_id)
                .await
                .unwrap()
                .is_none()
        );
        let offline_overview = integration_overview(&app, &combined).await;
        assert_eq!(offline_overview["devices"]["online"], 0);
        assert_eq!(offline_overview["workspaces"]["total"], 1);
        assert_eq!(offline_overview["workspaces"]["active"], 0);
        assert_eq!(offline_overview["workspaces"]["offline"], 1);
        assert_eq!(
            offline_overview["workspaces"]["recent"][0]["runtimeOnline"],
            false
        );
        assert_eq!(store.sync_workspaces(&device, &[]).await.unwrap(), 1);
        assert!(store.knowledge_catalog(&user_id).await.unwrap().is_empty());
        assert!(
            store
                .runtime_preference(&user_id, &device.device_id, "my-beta-workspace")
                .await
                .unwrap()
                .is_none()
        );
        let after_remove = store
            .runtime_secret_refs(&user_id, &device.device_id, "my-beta-workspace")
            .await
            .unwrap();
        assert!(!after_remove.effective.contains_key("WORKSPACE_FIXTURE"));
        assert!(after_remove.effective.contains_key("DEVICE_FIXTURE"));
        let removed_settings = app.clone().oneshot(settings_get()).await.unwrap();
        assert_eq!(removed_settings.status(), StatusCode::NOT_FOUND);
        assert!(
            store
                .list_workspace_catalog(&user_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .consume_device_nonce(&credential_id, "fresh-nonce-value")
                .await
                .unwrap()
        );
        assert!(
            !store
                .consume_device_nonce(&credential_id, "fresh-nonce-value")
                .await
                .unwrap()
        );
        assert!(store.revoke_device(&user_id, &credential_id).await.unwrap());
        let client = store.pool.get().await.unwrap();
        let remaining:i64=client.query_one(
            "SELECT COUNT(*) FROM codelocal_beta_runtime_secrets WHERE user_id=$1 AND device_id=$2",
            &[&user_id,&device.device_id]
        ).await.unwrap().get(0);
        assert_eq!(remaining, 0);
        drop(client);
        assert!(
            store
                .runtime_secret_refs(&user_id, "", "")
                .await
                .unwrap()
                .effective
                .contains_key("GLOBAL_FIXTURE")
        );
        assert!(
            store
                .authenticate_device(&credential_id, &secret_hash)
                .await
                .unwrap()
                .is_none()
        );
        let revoked_overview = integration_overview(&app, &combined).await;
        assert_eq!(revoked_overview["devices"]["paired"], 0);
        assert_eq!(revoked_overview["devices"]["online"], 0);
        assert_eq!(revoked_overview["workspaces"]["total"], 0);
        assert_eq!(revoked_overview["usage"]["allTime"]["calls"], 5);
        let admin_after = admin_app.clone().oneshot(admin_request()).await.unwrap();
        assert_eq!(admin_after.status(), StatusCode::OK);
        let admin_after_bytes = admin_after.into_body().collect().await.unwrap().to_bytes();
        let admin_after_data: serde_json::Value =
            serde_json::from_slice(&admin_after_bytes).unwrap();
        let owner_row = admin_after_data["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == user_id)
            .unwrap();
        assert!(owner_row["lastMcpUsedAt"].as_i64().unwrap() >= measured_mcp.created_at);
        assert_eq!(owner_row["runtimeActive"], false);
        let risky_admin = admin_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/admin")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "Changed Integration Browser/2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(risky_admin.status(), StatusCode::FORBIDDEN);
        let risky_bytes = risky_admin.into_body().collect().await.unwrap().to_bytes();
        let risky_body: serde_json::Value = serde_json::from_slice(&risky_bytes).unwrap();
        assert_eq!(risky_body["error"], "reauthentication_required");
        assert!(risky_body.get("users").is_none());
        let client = store.pool.get().await.unwrap();
        let audit_count:i64 = client.query_one(
            "SELECT COUNT(*) FROM codelocal_audit_logs WHERE user_id=$1 AND event='admin.users_viewed'",
            &[&user_id]
        ).await.unwrap().get(0);
        assert_eq!(audit_count, 2);
        drop(client);

        let logout_form = form_urlencoded::Serializer::new(String::new())
            .append_pair("csrf", &token)
            .append_pair("next", "/dashboard")
            .finish();
        let logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::from(logout_form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout.status(), StatusCode::SEE_OTHER);
        assert_eq!(logout.headers()[header::LOCATION], "/login");
        assert!(
            logout.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );

        let after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/account")
                    .header(header::COOKIE, &combined)
                    .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);

        let client = store.pool.get().await.unwrap();
        client
            .execute(
                "DELETE FROM codelocal_beta_oauth_clients WHERE client_id=$1",
                &[&isolation_client.client_id],
            )
            .await
            .unwrap();
        client
            .execute(
                "DELETE FROM codelocal_audit_logs WHERE user_id=$1",
                &[&user_id],
            )
            .await
            .unwrap();
        client
            .execute("DELETE FROM codelocal_users WHERE id=$1", &[&guest_id])
            .await
            .unwrap();
        client
            .execute("DELETE FROM codelocal_users WHERE id=$1", &[&user_id])
            .await
            .unwrap();
    }

    #[test]
    fn beta_redis_must_not_accept_lookalike_remote_hostname() {
        assert!(is_loopback_redis("redis://localhost:6379/15"));
        assert!(is_loopback_redis("redis://127.0.0.1:6379/15"));
        assert!(!is_loopback_redis("redis://localhost.evil.example:6379/15"));
        assert!(!is_loopback_redis("rediss://remote.example:6379/15"));
    }

    #[test]
    fn beta_db_requires_isolated_name_and_local_host() {
        let good: tokio_postgres::Config = "postgres://localhost/codelocal_beta".parse().unwrap();
        assert!(good.get_dbname().unwrap().contains("beta"));
        let remote: tokio_postgres::Config =
            "postgres://db.remote.tld/codelocal_beta".parse().unwrap();
        assert!(
            !remote.get_hosts().iter().all(
                |h| matches!(h, tokio_postgres::config::Host::Tcp(name) if name == "localhost")
            )
        );
    }
}
