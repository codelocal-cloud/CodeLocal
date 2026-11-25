#![cfg(unix)]
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn invoke(root: &Path, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codelocal"))
        .current_dir(root)
        .env("CODELOCAL_BETA_STATE_DIR", state)
        .args(args)
        .output()
        .unwrap()
}
fn success(o: Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}
#[test]
#[ignore = "requires installed Cargo"]
fn real_cargo_agent_plan_cli() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("project");
    let state = t.path().join("state");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
    let oid = "a".repeat(40);
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/beta\n").unwrap();
    fs::write(root.join(".git/refs/heads/beta"), &oid).unwrap();
    fs::write(root.join("Cargo.toml"),"[package]\nname = \"agent_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"agent_fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn check() { assert_eq!(1, 2); }\n",
    )
    .unwrap();
    fs::write(root.join("marker.txt"), "fixture").unwrap();
    success(invoke(&root, &state, &["grant", "."]));
    let ws = success(invoke(&root, &state, &["workspaces"]));
    let id = ws.split('\t').next().unwrap();
    let plan = json!({"version":1,"recoveryRetries":2,"steps":[
        {"id":"marker","dependsOn":[],"operation":{"kind":"file_hash","path":"marker.txt","sha256":hex::encode(Sha256::digest(b"fixture"))}},
        {"id":"revision","dependsOn":["marker"],"operation":{"kind":"git_revision","commit":oid}},
        {"id":"tests","dependsOn":["revision"],"operation":{"kind":"cargo","profile":"cargo-test"}},
        {"id":"check","dependsOn":["tests"],"operation":{"kind":"cargo","profile":"cargo-check"}}
    ]});
    let raw = plan.to_string();
    let preview: Value =
        serde_json::from_str(&success(invoke(&root, &state, &["agent-plan", id, &raw]))).unwrap();
    assert_eq!(preview["executionStarted"], false);
    assert_eq!(preview["requiresTrustedProject"], true);
    assert_eq!(preview["recoveryRetries"], 2);
    assert_eq!(preview["automaticProcessRetry"], false);
    assert!(
        !invoke(&root, &state, &["agent-run", id, &raw])
            .status
            .success()
    );
    assert!(!state.join("agent-checkpoint-v1.json").exists());
    let failed = invoke(&root, &state, &["agent-run", id, &raw, "--trusted-project"]);
    assert!(!failed.status.success());
    let first: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(first["state"], "failed");
    assert_eq!(first["planHash"], preview["planHash"]);
    assert_eq!(first["passedSteps"], 2);
    assert_eq!(first["receipts"].as_array().unwrap().len(), 3);
    assert_eq!(first["receipts"][2]["code"], "check_failed");
    assert_eq!(first["receipts"][2]["readRetries"], 0);
    assert_eq!(
        first["recoveryAction"],
        "inspect_and_fix_failed_check_before_manual_retry"
    );
    let status: Value =
        serde_json::from_str(&success(invoke(&root, &state, &["agent-status", id]))).unwrap();
    assert_eq!(first, status);
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn check() { assert_eq!(1, 1); }\n",
    )
    .unwrap();
    assert!(
        !invoke(
            &root,
            &state,
            &["agent-retry", id, &raw, "--confirm-stopped"]
        )
        .status
        .success()
    );
    let second: Value = serde_json::from_str(&success(invoke(
        &root,
        &state,
        &[
            "agent-retry",
            id,
            &raw,
            "--confirm-stopped",
            "--trusted-project",
        ],
    )))
    .unwrap();
    assert_eq!(second["agentRunId"], first["agentRunId"]);
    assert_eq!(second["attempt"], 2);
    assert_eq!(second["passedSteps"], 4);
    assert!(second["recoveryAction"].is_null());
    assert_eq!(second["currentTreeVerified"], false);
    assert_eq!(second["taskVerified"], false);
    let receipt = fs::read_to_string(state.join("agent-checkpoint-v1.json")).unwrap();
    assert!(!receipt.contains("marker.txt"));
    assert!(!receipt.contains(&oid));
    assert!(!receipt.contains("stdout"));
    success(invoke(&root, &state, &["ungrant", id]));
    assert!(
        !invoke(&root, &state, &["agent-status", id])
            .status
            .success()
    );
    success(invoke(&root, &state, &["agent-clear-checkpoint"]));
}
