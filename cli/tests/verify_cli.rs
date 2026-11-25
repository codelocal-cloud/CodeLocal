#![cfg(unix)]
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(root: &Path, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codelocal"))
        .current_dir(root)
        .env("CODELOCAL_BETA_STATE_DIR", state)
        .args(args)
        .output()
        .expect("run actual beta CLI")
}
fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
#[test]
#[ignore = "requires installed Cargo and Rustfmt toolchain"]
fn real_cargo_verification_cli_pass_fail_and_consent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("fixture");
    let state = tmp.path().join("isolated-state");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"),"[package]\nname = \"verification_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"verification_fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"),"pub fn answer() -> i32 {\n    42\n}\n\n#[test]\nfn fixture_test() {\n    assert_eq!(answer(), 42);\n}\n").unwrap();
    success(run(&root, &state, &["grant", "."]));
    let workspaces = success(run(&root, &state, &["workspaces"]));
    let id = workspaces.split('\t').next().unwrap();
    assert!(
        !run(&root, &state, &["verify-run", id, "cargo-test"])
            .status
            .success()
    );
    assert!(
        !run(
            &root,
            &state,
            &["verify-run", id, "--trusted-project", "unknown"]
        )
        .status
        .success()
    );
    let value: Value = serde_json::from_str(&success(run(
        &root,
        &state,
        &[
            "verify-run",
            id,
            "--trusted-project",
            "cargo-fmt",
            "cargo-test",
        ],
    )))
    .unwrap();
    assert_eq!(value["requiredChecks"], 2);
    assert_eq!(value["passedChecks"], 2);
    assert_eq!(value["allChecksPassed"], true);
    assert_eq!(value["taskVerified"], false);
    assert_eq!(value["sandboxed"], false);
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn fixture_test() {\n    assert_eq!(1, 2);\n}\n",
    )
    .unwrap();
    let output = run(
        &root,
        &state,
        &[
            "verify-run",
            id,
            "--trusted-project",
            "cargo-test",
            "cargo-check",
        ],
    );
    assert!(!output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["requiredChecks"], 2);
    assert_eq!(value["passedChecks"], 0);
    assert_eq!(value["checks"].as_array().unwrap().len(), 1);
    assert_eq!(value["allChecksPassed"], false);
    assert_ne!(value["checks"][0]["exitCode"], 0);

    // Start an actual durable attempt with a failing test. A separate
    // CLI process reads the recorded receipt, then retries all profiles.
    let failed = run(
        &root,
        &state,
        &[
            "verify-start",
            id,
            "--trusted-project",
            "cargo-test",
            "cargo-check",
        ],
    );
    assert!(!failed.status.success());
    let first: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(first["state"], "failed");
    assert_eq!(first["attempt"], 1);
    assert_eq!(first["completed"].as_array().unwrap().len(), 1);
    let checkpoint = first["checkpointId"].as_str().unwrap();
    let status: Value =
        serde_json::from_str(&success(run(&root, &state, &["verify-status", id]))).unwrap();
    assert_eq!(status, first);
    let persisted = fs::read_to_string(state.join("verification-checkpoint-v1.json")).unwrap();
    assert!(!persisted.contains("stdout"));
    assert!(!persisted.contains("stderr"));
    assert!(!persisted.contains("fixture_test"));
    assert!(
        !run(&root, &state, &["verify-retry", id, "--trusted-project"])
            .status
            .success()
    );
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn fixture_test() {\n    assert_eq!(1, 1);\n}\n",
    )
    .unwrap();
    let second: Value = serde_json::from_str(&success(run(
        &root,
        &state,
        &["verify-retry", id, "--trusted-project", "--confirm-stopped"],
    )))
    .unwrap();
    assert_eq!(second["checkpointId"], checkpoint);
    assert_eq!(second["attempt"], 2);
    assert_eq!(second["state"], "passed");
    assert_eq!(second["passedChecks"], 2);
    assert_eq!(second["currentTreeVerified"], false);
    assert_eq!(second["securityVerified"], false);
    let final_status: Value =
        serde_json::from_str(&success(run(&root, &state, &["verify-status", id]))).unwrap();
    assert_eq!(final_status, second);
    success(run(&root, &state, &["ungrant", id]));
    assert!(!run(&root, &state, &["verify-status", id]).status.success());
    let cleared: Value =
        serde_json::from_str(&success(run(&root, &state, &["verify-clear-checkpoint"]))).unwrap();
    assert_eq!(cleared["removed"], true);
    assert!(
        !run(
            &root,
            &state,
            &["verify-run", id, "--trusted-project", "cargo-fmt"]
        )
        .status
        .success()
    );
}
