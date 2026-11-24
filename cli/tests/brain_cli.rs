#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(root: &Path, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codelocal"))
        .current_dir(root)
        .env("CODELOCAL_BETA_STATE_DIR", state)
        .env_remove("CODELOCAL_BETA_INDEX_CACHE")
        .args(args)
        .output()
        .expect("run built beta CLI")
}
fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn payload(output: Output) -> Value {
    serde_json::from_str(&success(output)).unwrap()
}

#[test]
#[ignore = "requires locally installed rust-analyzer"]
fn real_rust_analyzer_brain_cli_journey() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("fixture");
    let state = tmp.path().join("isolated-state");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("lib.rs"),
        "pub fn answer() -> i32 { 42 } // PRIVATE_BODY\n",
    )
    .unwrap();
    success(run(&root, &state, &["grant", "."]));
    let workspaces = success(run(&root, &state, &["workspaces"]));
    let id = workspaces.split('\t').next().unwrap();
    let initial = payload(run(&root, &state, &["brain-refresh", id]));
    assert_eq!(initial["sourceCount"], 1);
    let graph = payload(run(&root, &state, &["brain-graph", id]));
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "answer")
    );
    let context = payload(run(&root, &state, &["brain-context", id, "answer"]));
    assert_eq!(context["results"][0]["path"], "lib.rs");
    let m = payload(run(
        &root,
        &state,
        &["brain-remember", id, "lib.rs", "answer", "1"],
    ));
    let mid = m["id"].as_str().unwrap();
    assert!(
        !run(&root, &state, &["brain-learn", id, mid])
            .status
            .success()
    );
    let verified = payload(run(&root, &state, &["brain-verify", id, mid]));
    assert_eq!(verified["semanticVerification"]["taskVerified"], false);
    assert_eq!(
        payload(run(&root, &state, &["brain-learn", id, mid]))["learned"],
        true
    );
    assert_eq!(
        payload(run(&root, &state, &["brain-replay", id, mid]))["learned"],
        true
    );
    assert_eq!(
        payload(run(&root, &state, &["brain-skills", id]))["learnedCheckCount"],
        1
    );
    let summary = payload(run(&root, &state, &["brain-summary", id]));
    assert_eq!(
        summary,
        json!({"rustFiles":1,"goFiles":0,"pythonFiles":0,"typescriptFiles":0,"javascriptFiles":0,
        "observations":1,"semanticChecks":1,"learnedChecks":1,"scanTruncated":false})
    );
    assert!(!summary.to_string().contains("PRIVATE_BODY"));
    fs::write(root.join("lib.rs"), "pub fn changed() {}\n").unwrap();
    assert!(
        !run(&root, &state, &["brain-replay", id, mid])
            .status
            .success()
    );
    assert_eq!(
        payload(run(&root, &state, &["brain-summary", id]))["learnedChecks"],
        0
    );
    assert_eq!(
        payload(run(&root, &state, &["brain-forget", id, mid]))["removed"],
        true
    );
    success(run(&root, &state, &["ungrant", id]));
    assert!(!run(&root, &state, &["brain-summary", id]).status.success());
}
