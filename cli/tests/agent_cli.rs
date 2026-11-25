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
fn local_agent_overview_reports_only_historical_counts() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("project");
    let state = t.path().join("state");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("fixture.txt"), "fixture").unwrap();
    success(invoke(&root, &state, &["grant", "."]));
    let ws = success(invoke(&root, &state, &["workspaces"]));
    let id = ws.split('\t').next().unwrap();
    let overview = || {
        serde_json::from_str::<Value>(&success(invoke(&root, &state, &["agent-overview", id])))
            .unwrap()
    };
    assert_eq!(overview()["agent"]["state"], "no_current_checkpoint");
    let raw=json!({"version":1,"steps":[{"id":"private_label","dependsOn":[],"operation":{"kind":"file_hash","path":"fixture.txt","sha256":hex::encode(Sha256::digest(b"fixture"))}}]}).to_string();
    success(invoke(&root, &state, &["agent-run", id, &raw]));
    let result = overview();
    assert_eq!(result["agent"]["passedSteps"], 1);
    assert_eq!(result["agent"]["state"], "passed");
    assert_eq!(result["taskVerified"], false);
    assert_eq!(result["verification"]["state"], "no_current_checkpoint");
    assert!(!result.to_string().contains("private_label"));
    assert!(!result.to_string().contains("fixture.txt"));
    fs::write(root.join("fixture.txt"), "changed").unwrap();
    assert_eq!(overview()["currentTreeVerified"], false);
}
#[test]
fn local_agent_report_redacts_labels_and_distinguishes_unrecorded_steps() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("project");
    let state = t.path().join("state");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("private.txt"), "fixture").unwrap();
    success(invoke(&root, &state, &["grant", "."]));
    let ws = success(invoke(&root, &state, &["workspaces"]));
    let id = ws.split('\t').next().unwrap();
    let report = || {
        serde_json::from_str::<Value>(&success(invoke(&root, &state, &["agent-report", id])))
            .unwrap()
    };
    assert_eq!(report()["agent"]["state"], "no_current_checkpoint");
    let hash = hex::encode(Sha256::digest(b"expected"));
    let raw=json!({"version":1,"steps":[
        {"id":"private_first","dependsOn":[],"operation":{"kind":"file_hash","path":"private.txt","sha256":hash}},
        {"id":"private_second","dependsOn":["private_first"],"operation":{"kind":"file_hash","path":"private.txt","sha256":hash}}]}).to_string();
    assert!(
        !invoke(&root, &state, &["agent-run", id, &raw])
            .status
            .success()
    );
    let v = report();
    assert_eq!(v["agent"]["state"], "failed");
    assert_eq!(v["agent"]["steps"][0]["code"], "mismatch");
    assert_eq!(v["agent"]["steps"][1]["state"], "not_recorded");
    assert_eq!(v["agent"]["steps"][1]["durationMs"], Value::Null);
    assert_eq!(v["verification"]["state"], "no_current_checkpoint");
    assert_eq!(v["sameRunVerified"], false);
    assert_eq!(v["signedEvidence"], false);
    assert!(!v.to_string().contains("private"));
    assert!(!v.to_string().contains(&hash));
    fs::write(root.join("private.txt"), "expected").unwrap();
    assert_eq!(report()["agent"]["state"], "failed");
    assert_eq!(report()["currentTreeVerified"], false);
}
#[test]
#[ignore = "requires installed Cargo"]
fn real_cargo_agent_regression_baseline_cli() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("project");
    let state = t.path().join("state");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"),"[package]\nname = \"regression_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"regression_fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = root.join("src/lib.rs");
    let good = "pub fn answer() -> i32 { 42 }\n#[test]\nfn check() { assert_eq!(answer(), 42); }\n";
    let bad = good.replace("{ 42 }", "{ 41 }");
    let improved = good.replace("{ 42 }", "{ 40 + 2 }");
    let hash = |s: &str| hex::encode(Sha256::digest(s.as_bytes()));
    fs::write(&source, &bad).unwrap();
    success(invoke(&root, &state, &["grant", "."]));
    let ws = success(invoke(&root, &state, &["workspaces"]));
    let id = ws.split('\t').next().unwrap();
    let plan = |before: &str, after: &str, old: &str, new: &str| {
        json!({"version":1,"steps":[
            {"id":"baseline","dependsOn":[],"operation":{"kind":"cargo_baseline","path":"src/lib.rs","sha256":hash(before)}},
            {"id":"edit","dependsOn":["baseline"],"operation":{"kind":"exact_edit","path":"src/lib.rs","beforeSha256":hash(before),"afterSha256":hash(after),"oldText":old,"newText":new}},
            {"id":"test","dependsOn":["edit"],"operation":{"kind":"cargo","profile":"cargo-test"}},
            {"id":"confirm","dependsOn":["test"],"operation":{"kind":"file_hash","path":"src/lib.rs","sha256":hash(after)}}
        ]})
    };
    let apply = |plan: Value| {
        let raw = plan.to_string();
        let preview: Value =
            serde_json::from_str(&success(invoke(&root, &state, &["agent-plan", id, &raw])))
                .unwrap();
        assert_eq!(preview["hasRegressionBaseline"], true);
        let result = invoke(
            &root,
            &state,
            &[
                "agent-apply",
                id,
                &raw,
                preview["planHash"].as_str().unwrap(),
                "--trusted-project",
            ],
        );
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(result.status.success(), value["allStepsPassed"] == true);
        value
    };
    let mut invalid = plan(&bad, good, "{ 41 }", "{ 42 }");
    invalid["steps"][0]["operation"]["sha256"] = json!("a".repeat(64));
    assert!(
        !invoke(&root, &state, &["agent-plan", id, &invalid.to_string()])
            .status
            .success()
    );
    let baseline_plan = plan(&bad, good, "{ 41 }", "{ 42 }");
    let baseline_failed = apply(baseline_plan.clone());
    assert_eq!(
        baseline_failed["regressionAssessment"]["outcome"],
        "baseline_check_failed"
    );
    assert_eq!(baseline_failed["editMayHaveRun"], false);
    assert_eq!(baseline_failed["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&source).unwrap(), bad);
    let import = |p: &Value| -> Value {
        serde_json::from_str(&success(invoke(
            &root,
            &state,
            &["brain-import-experience", id, &p.to_string()],
        )))
        .unwrap()
    };
    assert!(
        !invoke(
            &root,
            &state,
            &[
                "brain-import-experience",
                id,
                &plan(good, &bad, "{ 42 }", "{ 41 }").to_string()
            ]
        )
        .status
        .success()
    );
    let first = import(&baseline_plan);
    assert_eq!(first["imported"], true);
    assert_eq!(first["experience"]["outcome"], "baseline_check_failed");
    assert_eq!(import(&baseline_plan)["imported"], false);
    let baseline_id = first["experience"]["experienceId"].as_str().unwrap();
    let recheck = |eid: &str| -> Value {
        serde_json::from_str(&success(invoke(
            &root,
            &state,
            &[
                "brain-recheck-experience",
                id,
                eid,
                "--trusted-project",
                "--confirm-stopped",
            ],
        )))
        .unwrap()
    };
    let failure = recheck(baseline_id);
    assert_eq!(failure["checkPassed"], false);
    assert_eq!(failure["matchesHistoricalExitOutcome"], true);
    assert_eq!(failure["mutationReplayed"], false);
    success(invoke(&root, &state, &["agent-clear-checkpoint"]));
    fs::write(&source, good).unwrap();
    let regression_plan = plan(good, &bad, "{ 42 }", "{ 41 }");
    let regression = apply(regression_plan.clone());
    assert_eq!(
        regression["regressionAssessment"]["outcome"],
        "post_check_failed_after_passing_baseline"
    );
    assert_eq!(regression["regressionAssessment"]["baselinePassed"], true);
    assert_eq!(regression["regressionAssessment"]["postCheckPassed"], false);
    assert_eq!(regression["editAndChecksPassed"], false);
    assert_eq!(fs::read_to_string(&source).unwrap(), bad);
    let second = import(&regression_plan);
    assert_eq!(
        second["experience"]["outcome"],
        "post_check_failed_after_passing_baseline"
    );
    success(invoke(&root, &state, &["agent-clear-checkpoint"]));
    fs::write(&source, good).unwrap();
    let good_plan = plan(good, &improved, "{ 42 }", "{ 40 + 2 }");
    let passed = apply(good_plan.clone());
    assert_eq!(
        passed["regressionAssessment"]["outcome"],
        "selected_checks_passed_before_and_after"
    );
    assert_eq!(
        passed["regressionAssessment"]["fullRegressionVerified"],
        false
    );
    assert_eq!(passed["taskVerified"], false);
    assert_eq!(fs::read_to_string(&source).unwrap(), improved);
    assert_eq!(passed["passedSteps"], 4);
    let status: Value =
        serde_json::from_str(&success(invoke(&root, &state, &["agent-status", id]))).unwrap();
    assert_eq!(passed, status);
    let third = import(&good_plan);
    let eid = third["experience"]["experienceId"].as_str().unwrap();
    let list = || -> Value {
        serde_json::from_str(&success(invoke(&root, &state, &["brain-experiences", id]))).unwrap()
    };
    assert_eq!(list()["revalidatedCount"], 1);
    assert_eq!(list()["staleCount"], 2);
    assert_eq!(list()["items"][0]["experienceId"], eid);
    assert!(
        !invoke(
            &root,
            &state,
            &["brain-recheck-experience", id, eid, "--trusted-project"]
        )
        .status
        .success()
    );
    let matched = recheck(eid);
    assert_eq!(matched["checkPassed"], true);
    assert_eq!(matched["matchesHistoricalExitOutcome"], true);
    assert_eq!(matched["taskVerified"], false);
    assert_eq!(fs::read_to_string(&source).unwrap(), improved);
    fs::write(&source, good).unwrap();
    assert_eq!(list()["revalidatedCount"], 0);
    assert!(
        !invoke(
            &root,
            &state,
            &[
                "brain-recheck-experience",
                id,
                eid,
                "--trusted-project",
                "--confirm-stopped"
            ]
        )
        .status
        .success()
    );
    let history = fs::read_to_string(state.join("brain-agent-experience-v1.json")).unwrap();
    assert!(!history.contains("assert_eq!"));
    assert!(!history.contains("oldText"));
    assert!(!history.contains("stdout"));
    success(invoke(&root, &state, &["brain-forget-experience", id, eid]));
    assert_eq!(list()["staleCount"], 2);
    success(invoke(&root, &state, &["ungrant", id]));
    assert!(
        !invoke(&root, &state, &["brain-experiences", id])
            .status
            .success()
    );
    success(invoke(&root, &state, &["brain-experience-clear-all"]));
}

#[test]
#[ignore = "requires installed Cargo"]
fn real_cargo_agent_exact_edit_cli() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("project");
    let state = t.path().join("state");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"),"[package]\nname = \"edit_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"edit_fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = root.join("src/lib.rs");
    let before = "#[test]\nfn check() { assert_eq!(1, 2); }\n";
    let after = "#[test]\nfn check() { assert_eq!(1, 1); }\n";
    fs::write(&source, before).unwrap();
    success(invoke(&root, &state, &["grant", "."]));
    let ws = success(invoke(&root, &state, &["workspaces"]));
    let id = ws.split('\t').next().unwrap();
    let hash = |s: &str| hex::encode(Sha256::digest(s.as_bytes()));
    let plan = |before: &str, after: &str, old: &str, new: &str| {
        json!({"version":1,"steps":[
            {"id":"edit","dependsOn":[],"operation":{"kind":"exact_edit","path":"src/lib.rs","beforeSha256":hash(before),"afterSha256":hash(after),"oldText":old,"newText":new}},
            {"id":"test","dependsOn":["edit"],"operation":{"kind":"cargo","profile":"cargo-test"}},
            {"id":"confirm","dependsOn":["test"],"operation":{"kind":"file_hash","path":"src/lib.rs","sha256":hash(after)}}
        ]})
    };
    let raw = plan(before, after, "assert_eq!(1, 2)", "assert_eq!(1, 1)").to_string();
    let preview: Value =
        serde_json::from_str(&success(invoke(&root, &state, &["agent-plan", id, &raw]))).unwrap();
    let digest = preview["planHash"].as_str().unwrap();
    assert_eq!(preview["requiresExplicitApply"], true);
    assert!(
        !invoke(&root, &state, &["agent-run", id, &raw, "--trusted-project"])
            .status
            .success()
    );
    assert!(
        !invoke(
            &root,
            &state,
            &[
                "agent-apply",
                id,
                &raw,
                &"a".repeat(64),
                "--trusted-project"
            ]
        )
        .status
        .success()
    );
    assert!(
        !invoke(&root, &state, &["agent-apply", id, &raw, digest])
            .status
            .success()
    );
    assert!(!state.join("agent-checkpoint-v1.json").exists());
    assert_eq!(fs::read_to_string(&source).unwrap(), before);
    let mut invalid: Value = serde_json::from_str(&raw).unwrap();
    invalid["steps"].as_array_mut().unwrap().pop();
    assert!(
        !invoke(&root, &state, &["agent-plan", id, &invalid.to_string()])
            .status
            .success()
    );
    fs::write(&source, "externally changed").unwrap();
    let rejected = invoke(
        &root,
        &state,
        &["agent-apply", id, &raw, digest, "--trusted-project"],
    );
    assert!(!rejected.status.success());
    let rejected: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(rejected["receipts"][0]["code"], "edit_rejected_or_unknown");
    assert_eq!(fs::read_to_string(&source).unwrap(), "externally changed");
    assert!(
        !invoke(
            &root,
            &state,
            &[
                "agent-retry",
                id,
                &raw,
                "--confirm-stopped",
                "--trusted-project"
            ]
        )
        .status
        .success()
    );
    success(invoke(&root, &state, &["agent-clear-checkpoint"]));
    fs::write(&source, before).unwrap();
    let passed: Value = serde_json::from_str(&success(invoke(
        &root,
        &state,
        &["agent-apply", id, &raw, digest, "--trusted-project"],
    )))
    .unwrap();
    assert_eq!(passed["editAndChecksPassed"], true);
    assert_eq!(passed["taskVerified"], false);
    assert_eq!(passed["passedSteps"], 3);
    assert_eq!(fs::read_to_string(&source).unwrap(), after);
    let stored = fs::read_to_string(state.join("agent-checkpoint-v1.json")).unwrap();
    assert!(!stored.contains("assert_eq!"));
    assert!(!stored.contains("src/lib.rs"));
    assert!(
        !invoke(
            &root,
            &state,
            &[
                "agent-retry",
                id,
                &raw,
                "--confirm-stopped",
                "--trusted-project"
            ]
        )
        .status
        .success()
    );
    success(invoke(&root, &state, &["agent-clear-checkpoint"]));
    let bad = plan(after, before, "assert_eq!(1, 1)", "assert_eq!(1, 2)").to_string();
    let p: Value =
        serde_json::from_str(&success(invoke(&root, &state, &["agent-plan", id, &bad]))).unwrap();
    let failed = invoke(
        &root,
        &state,
        &[
            "agent-apply",
            id,
            &bad,
            p["planHash"].as_str().unwrap(),
            "--trusted-project",
        ],
    );
    assert!(!failed.status.success());
    let f: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(f["editVerifiedAtStep"], true);
    assert_eq!(f["editAndChecksPassed"], false);
    assert_eq!(f["receipts"].as_array().unwrap().len(), 2);
    assert_eq!(f["receipts"][1]["code"], "check_failed");
    assert_eq!(fs::read_to_string(&source).unwrap(), before);
    assert_eq!(f["mutationReplayAllowed"], false);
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
