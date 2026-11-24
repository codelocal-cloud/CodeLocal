//! Real PostgreSQL/Redis route-level integration; called by the isolated beta suite.
use crate::{
    device_signing,
    store::{AuthStore, DeviceRecord, now_millis},
};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const PATH: &str = "/api/client/knowledge/sync";

fn nonce() -> String {
    let mut bytes = [0u8; 18];
    getrandom::fill(&mut bytes).unwrap();
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) async fn verify_signed_knowledge(
    app: &Router,
    store: &AuthStore,
    device: &DeviceRecord,
    secret: &str,
    key: &SigningKey,
    cookies: &str,
    guest_id: &str,
) {
    let signed = |value: &Value, nonce: &str| {
        let bytes = serde_json::to_vec(value).unwrap();
        let timestamp = now_millis() / 1000;
        let signature = URL_SAFE_NO_PAD.encode(
            key.sign(&device_signing::canonical(
                "POST", PATH, &bytes, timestamp, nonce,
            ))
            .to_bytes(),
        );
        Request::builder()
            .method("POST")
            .uri(PATH)
            .header("content-type", "application/json")
            .header("x-codelocal-credential-id", &device.credential_id)
            .header("authorization", format!("Device {secret}"))
            .header("x-codelocal-signature-timestamp", timestamp.to_string())
            .header("x-codelocal-signature-nonce", nonce)
            .header("x-codelocal-signature", signature)
            .body(Body::from(bytes))
            .unwrap()
    };
    let get = |path: &str| {
        Request::builder()
            .uri(path)
            .header(header::COOKIE, cookies)
            .header(header::USER_AGENT, "CodeLocal Integration Test/1.0")
            .body(Body::empty())
            .unwrap()
    };
    let payload = json!({"workspaceId":"my-beta-workspace","action":"publish","snapshot":{
        "rustFiles":2,"goFiles":0,"pythonFiles":0,"typescriptFiles":1,"javascriptFiles":0,
        "observations":2,"semanticChecks":1,"learnedChecks":1,"scanTruncated":false}});
    let unsigned = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(PATH)
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let mut denied = payload.clone();
    denied["workspaceId"] = json!("guest-only-repo");
    assert_eq!(
        app.clone()
            .oneshot(signed(&denied, &nonce()))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut invalid = payload.clone();
    invalid["snapshot"]["path"] = json!("private.rs");
    assert_eq!(
        app.clone()
            .oneshot(signed(&invalid, &nonce()))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let original = signed(&payload, &nonce());
    let (parts, _) = original.into_parts();
    let tampered = Request::from_parts(parts, Body::from(denied.to_string()));
    assert_eq!(
        app.clone().oneshot(tampered).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let used = nonce();
    let response = app.clone().oneshot(signed(&payload, &used)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let ack: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ack["acknowledged"], true);
    assert_eq!(
        app.clone()
            .oneshot(signed(&payload, &used))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert!(store.knowledge_catalog(guest_id).await.unwrap().is_empty());
    let rows = store.knowledge_catalog(&device.user_id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].snapshot.rust_files, 2);
    let response = app
        .clone()
        .oneshot(get("/api/v1/knowledge/graph"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let graph: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(graph["stats"]["workspaceSnapshots"], 1);
    assert_eq!(graph["stats"]["sourceFiles"], 3);
    assert_eq!(graph["stats"]["learnedChecks"], 1);
    assert!(!graph.to_string().contains(&device.credential_id));
    assert!(!graph.to_string().contains(secret));
    let response = app
        .clone()
        .oneshot(get("/api/v1/knowledge/health"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let health: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(health["metadataSnapshots"]["count"], 1);
    assert_eq!(health["semanticIndex"]["available"], false);
    assert_eq!(health["collective"]["available"], false);
    let path = format!(
        "/api/v1/code/graph?deviceId={}&workspaceId=my-beta-workspace&view=architecture&depth=1",
        device.device_id
    );
    let response = app.clone().oneshot(get(&path)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let code: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(code["state"], "unsupported");
    assert_eq!(code["nodes"], json!([]));
    let withdraw = json!({"workspaceId":"my-beta-workspace","action":"withdraw","snapshot":null});
    for _ in 0..2 {
        assert_eq!(
            app.clone()
                .oneshot(signed(&withdraw, &nonce()))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert!(
        store
            .knowledge_catalog(&device.user_id)
            .await
            .unwrap()
            .is_empty()
    );
    // Leave one valid snapshot for the enclosing workspace-removal cascade assertion.
    assert_eq!(
        app.clone()
            .oneshot(signed(&payload, &nonce()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}
