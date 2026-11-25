//! Bounded explicit local verification plans. No model-generated shell,
//! arbitrary commands, remote execution, or automatic process restart.
use super::super::{CHECK_TIMEOUT, LocalReader, Profile, command_for, current_grant, run_process};
use super::{
    CAP, dir, existing_at, hex_id, lock, lock_with_retries, manifest, reader_dir, scope, write_at,
};
mod experience;
mod recovery;
use crate::{
    localfs::{bounded_bytes, validated_segments},
    workspace::Registry,
};
pub use experience::clear_experiences;
use recovery::{ReadOutcome, cargo_failure, read_with_recovery, recommendation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    path::Path,
    time::Instant,
};

const FILE: &str = "agent-checkpoint-v1.json";
const MAX_PLAN: usize = 16 * 1024;
const MAX_STEPS: usize = 8;
const MAX_ATTEMPTS: u32 = 10;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Plan {
    version: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    recovery_retries: u8,
    steps: Vec<Step>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Step {
    id: String,
    depends_on: Vec<String>,
    operation: Operation,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Operation {
    FileHash {
        path: String,
        sha256: String,
    },
    GitRevision {
        commit: String,
    },
    Cargo {
        profile: String,
    },
    CargoBaseline {
        path: String,
        sha256: String,
    },
    ExactEdit {
        path: String,
        before_sha256: String,
        after_sha256: String,
        old_text: String,
        new_text: String,
    },
}
impl Operation {
    fn kind(&self) -> &'static str {
        match self {
            Self::FileHash { .. } => "file_hash",
            Self::GitRevision { .. } => "git_revision",
            Self::Cargo { .. } => "cargo",
            Self::CargoBaseline { .. } => "cargo_baseline",
            Self::ExactEdit { .. } => "exact_edit",
        }
    }
}
fn is_zero(n: &u8) -> bool {
    *n == 0
}
fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
impl Plan {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_PLAN {
            return Err("agent plan exceeds 16 KiB".into());
        }
        let p: Self = serde_json::from_str(raw).map_err(|_| "invalid agent plan schema")?;
        if p.version != 1 || p.steps.is_empty() || p.steps.len() > MAX_STEPS {
            return Err("agent requires 1-8 steps in a version 1 plan".into());
        }
        if p.recovery_retries > 2 {
            return Err("recoveryRetries must be 0-2".into());
        }
        let mut ids = HashSet::new();
        let mut profiles = HashSet::new();
        let mut edit = None;
        let mut baseline = None;
        for (index, step) in p.steps.iter().enumerate() {
            if !valid_id(&step.id)
                || ids.contains(&step.id)
                || step.depends_on.len() > MAX_STEPS
                || step.depends_on.iter().any(|d| !ids.contains(d))
                || step.depends_on.iter().collect::<HashSet<_>>().len() != step.depends_on.len()
            {
                return Err(
                    "step IDs must be unique and dependencies must be distinct earlier steps"
                        .into(),
                );
            }
            match &step.operation {
                Operation::FileHash { path, sha256 } => {
                    if path.len() > 1024
                        || !validated_segments(path).is_ok_and(|p| p.join("/") == *path)
                        || !hex_id(sha256, 64)
                    {
                        return Err("invalid file hash assertion".into());
                    }
                }
                Operation::GitRevision { commit } => {
                    if !(hex_id(commit, 40) || hex_id(commit, 64))
                        || commit.bytes().all(|b| b == b'0')
                    {
                        return Err("invalid Git revision assertion".into());
                    }
                }
                Operation::Cargo { profile } => {
                    if Profile::parse(profile).is_none() || !profiles.insert(profile) {
                        return Err("unknown or repeated Cargo profile".into());
                    }
                }
                Operation::CargoBaseline { path, sha256 } => {
                    if index != 0
                        || baseline.is_some()
                        || path.len() > 1024
                        || !path.ends_with(".rs")
                        || !validated_segments(path).is_ok_and(|p| p.join("/") == *path)
                        || !hex_id(sha256, 64)
                    {
                        return Err(
                            "baseline must be first and bind an exact Rust source hash".into()
                        );
                    }
                    baseline = Some((path, sha256));
                }
                Operation::ExactEdit {
                    path,
                    before_sha256,
                    after_sha256,
                    old_text,
                    new_text,
                } => {
                    if edit.is_some()
                        || path.len() > 1024
                        || !path.ends_with(".rs")
                        || !validated_segments(path).is_ok_and(|parts| parts.join("/") == *path)
                        || !hex_id(before_sha256, 64)
                        || !hex_id(after_sha256, 64)
                        || before_sha256 == after_sha256
                        || old_text.is_empty()
                        || old_text == new_text
                        || old_text.len() > 4096
                        || new_text.len() > 4096
                        || old_text.contains('\0')
                        || new_text.contains('\0')
                    {
                        return Err("one bounded exact Rust source edit with distinct pre/post hashes required".into());
                    }
                    if baseline.is_some_and(|(p, h)| p != path || h != before_sha256) {
                        return Err("baseline must bind the edit precondition".into());
                    }
                    edit = Some((index, path, after_sha256));
                }
            }
            ids.insert(step.id.clone());
        }
        if let Some((i, path, after)) = edit
            && (!p.steps[i + 1..]
                .iter()
                .any(|s| matches!(&s.operation,Operation::Cargo{profile} if profile=="cargo-test"))
                || !matches!(&p.steps.last().expect("nonempty").operation,Operation::FileHash{path:p,sha256} if p==path&&sha256==after))
        {
            return Err(
                "edit plans require subsequent cargo-test and final hash assertion of edited file"
                    .into(),
            );
        }
        if baseline.is_some() && edit.is_none() {
            return Err("baseline requires an exact edit plan".into());
        }
        Ok(p)
    }
    fn has_edit(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s.operation, Operation::ExactEdit { .. }))
    }
    fn digest(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self).map_err(|_| "agent plan encoding failed")?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }
    fn has_cargo(&self) -> bool {
        self.steps.iter().any(|s| {
            matches!(
                s.operation,
                Operation::Cargo { .. } | Operation::CargoBaseline { .. }
            )
        })
    }
    fn labels(&self) -> Vec<Label> {
        self.steps
            .iter()
            .map(|s| Label {
                id: s.id.clone(),
                kind: s.operation.kind().into(),
            })
            .collect()
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Label {
    id: String,
    kind: String,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    step_id: String,
    kind: String,
    passed: bool,
    code: String,
    duration_ms: u64,
    exit_code: Option<i32>,
    #[serde(default)]
    read_retries: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cargo_profile: Option<String>,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Running,
    Passed,
    Failed,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct State {
    version: u32,
    id: String,
    scope: String,
    plan_hash: String,
    attempt: u32,
    #[serde(default)]
    recovery_retries: u8,
    steps: Vec<Label>,
    phase: Phase,
    active: Option<usize>,
    receipts: Vec<Receipt>,
}
impl State {
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        if self.version != 1
            || !hex_id(&self.id, 32)
            || !hex_id(&self.scope, 64)
            || !hex_id(&self.plan_hash, 64)
            || !(1..=MAX_ATTEMPTS).contains(&self.attempt)
            || self.recovery_retries > 2
            || self.steps.is_empty()
            || self.steps.len() > MAX_STEPS
            || self.receipts.len() > self.steps.len()
            || !self.steps.iter().all(|s| {
                valid_id(&s.id)
                    && matches!(
                        s.kind.as_str(),
                        "file_hash" | "git_revision" | "cargo" | "exact_edit" | "cargo_baseline"
                    )
                    && ids.insert(&s.id)
            })
        {
            return false;
        }
        if !self.receipts.iter().enumerate().all(|(i, r)| {
            let label = &self.steps[i];
            r.step_id == label.id
                && r.kind == label.kind
                && r.read_retries <= self.recovery_retries
                && (r.kind == "file_hash" || r.read_retries == 0)
                && match r.cargo_profile.as_deref() {
                    Some(p) => {
                        matches!(r.kind.as_str(), "cargo" | "cargo_baseline")
                            && Profile::parse(p).is_some()
                            && (r.kind != "cargo_baseline" || p == "cargo-test")
                    }
                    None => r.kind != "cargo_baseline",
                }
                && (r.passed || i + 1 == self.receipts.len())
                && if r.passed {
                    r.code == "passed"
                        && if matches!(r.kind.as_str(), "cargo" | "cargo_baseline") {
                            r.exit_code == Some(0)
                        } else {
                            r.exit_code.is_none()
                        }
                } else {
                    matches!(
                        r.code.as_str(),
                        "mismatch"
                            | "unavailable"
                            | "check_failed"
                            | "grant_changed"
                            | "manifest_changed"
                            | "transient_read_exhausted"
                            | "check_timeout"
                            | "check_interrupted"
                            | "check_wait_error"
                            | "check_capture_incomplete"
                            | "edit_rejected_or_unknown"
                            | "edit_postcondition_failed"
                            | "baseline_source_changed"
                    )
                }
        }) {
            return false;
        }
        let edit_count = self.steps.iter().filter(|s| s.kind == "exact_edit").count();
        let baselines = self
            .steps
            .iter()
            .filter(|s| s.kind == "cargo_baseline")
            .count();
        if baselines > 1
            || (baselines == 1 && (edit_count != 1 || self.steps[0].kind != "cargo_baseline"))
            || edit_count > 1
            || (edit_count == 1 && self.attempt != 1)
        {
            return false;
        }
        let all = self.receipts.iter().all(|r| r.passed);
        match self.phase {
            Phase::Running => {
                all && self.active == Some(self.receipts.len())
                    && self.receipts.len() < self.steps.len()
            }
            Phase::Passed => {
                all && self.active.is_none() && self.receipts.len() == self.steps.len()
            }
            Phase::Failed => !all && self.active.is_none(),
        }
    }
    fn report(&self, r: &LocalReader) -> Value {
        let edit_index = self.steps.iter().position(|s| s.kind == "exact_edit");
        let edit_verified =
            edit_index.is_some_and(|i| self.receipts.get(i).is_some_and(|r| r.passed));
        let edit_may_have_run = edit_index.is_some_and(|i| {
            self.receipts.len() > i || self.active.is_some_and(|active| active >= i)
        });
        let regression = regression_assessment(self);
        json!({"regressionAssessment":regression,"workspaceId":r.workspace_id,"agentRunId":self.id,"planHash":self.plan_hash,"attempt":self.attempt,
            "state":match self.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed"},
            "steps":self.steps,"activeStep":self.active,"receipts":self.receipts,
            "requiredSteps":self.steps.len(),"passedSteps":self.receipts.iter().filter(|r|r.passed).count(),
            "allStepsPassed":self.phase==Phase::Passed,"recoveryRetries":self.recovery_retries,
            "editPlan":edit_index.is_some(),"editVerifiedAtStep":edit_verified,"editAndChecksPassed":edit_verified&&self.phase==Phase::Passed,
            "editMayHaveRun":edit_may_have_run,"mutationReplayAllowed":false,
            "recoveryAction":match self.phase {Phase::Passed=>None,_ if edit_index.is_some()=>Some("inspect_actual_file_and_create_new_explicit_plan_no_replay"),Phase::Running=>Some("confirm_previous_processes_stopped_before_manual_retry"),Phase::Failed=>self.receipts.last().map(|r|recommendation(&r.code))},
            "historical":true,"taskVerified":false,"currentTreeVerified":false,
            "securityVerified":false,"sandboxed":false,"persistent":true,"scope":"bounded_local_verification_plan"})
    }
}
// Historical comparison of the same fixed Cargo profile, not a proof of
// test identity, causality, or absence of regressions in the repository.
fn regression_assessment(s: &State) -> Value {
    let requested = s.steps.first().is_some_and(|l| l.kind == "cargo_baseline");
    let baseline = s.receipts.first().filter(|r| r.kind == "cargo_baseline");
    let edit_index = s.steps.iter().position(|l| l.kind == "exact_edit");
    let post = edit_index
        .and_then(|i| s.receipts.get(i + 1..))
        .and_then(|rs| {
            rs.iter()
                .find(|r| r.kind == "cargo" && r.cargo_profile.as_deref() == Some("cargo-test"))
        });
    let outcome = if !requested {
        "not_requested"
    } else if baseline.is_none() {
        "baseline_incomplete"
    } else if baseline
        .is_some_and(|r| r.code == "check_failed" && r.exit_code.is_some_and(|c| c != 0))
    {
        "baseline_check_failed"
    } else if !baseline.is_some_and(|r| r.passed) {
        "baseline_inconclusive"
    } else if post.is_some_and(|r| r.code == "check_failed" && r.exit_code.is_some_and(|c| c != 0))
    {
        "post_check_failed_after_passing_baseline"
    } else if s.phase == Phase::Passed && post.is_some_and(|r| r.passed) {
        "selected_checks_passed_before_and_after"
    } else {
        "comparison_incomplete"
    };
    json!({"outcome":outcome,"profile":"cargo-test","baselinePassed":baseline.map(|r|r.passed),
        "postCheckPassed":post.map(|r|r.passed),"fullRegressionVerified":false,
        "scope":"historical_selected_cargo_exit_status"})
}

fn read(d: &Path) -> Result<Option<State>, String> {
    let Some(file) = existing_at(d, FILE)? else {
        return Ok(None);
    };
    let n = file
        .metadata()
        .map_err(|_| "agent checkpoint metadata unavailable")?
        .len();
    let bytes = bounded_bytes(file, n, CAP).map_err(|_| "agent checkpoint exceeds limit")?;
    let state: State = serde_json::from_slice(&bytes).map_err(|_| "agent checkpoint corrupt")?;
    if !state.valid() {
        return Err("agent checkpoint invalid".into());
    }
    Ok(Some(state))
}
// Caller holds the shared checkpoint lock. No plan, path or receipt text.
pub(super) fn aggregate(d: &Path, r: &LocalReader) -> Result<Value, String> {
    let Some(s) = read(d)? else {
        return Ok(json!({"state":"no_current_checkpoint"}));
    };
    if s.scope != scope(r) {
        return Ok(json!({"state":"no_current_checkpoint"}));
    }
    let passed = s.receipts.iter().filter(|r| r.passed).count();
    Ok(
        json!({"state":match s.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed"},
        "requiredSteps":s.steps.len(),"completedSteps":s.receipts.len(),"passedSteps":passed,
        "attempt":s.attempt,"activeStep":s.active,"allStepsPassed":s.phase==Phase::Passed,
        "editMayHaveRun":s.steps.iter().position(|l|l.kind=="exact_edit").is_some_and(|i|s.receipts.len()>i||s.active.is_some_and(|a|a>=i))}),
    )
}
// Caller holds the shared checkpoint lock. Project only bounded historical
// outcomes; never include caller-defined labels, hashes or run IDs.
pub(super) fn verification_report(d: &Path, r: &LocalReader) -> Result<Value, String> {
    let Some(s) = read(d)? else {
        return Ok(json!({"state":"no_current_checkpoint"}));
    };
    if s.scope != scope(r) {
        return Ok(json!({"state":"no_current_checkpoint"}));
    }
    let steps: Vec<_> = s
        .steps
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let receipt = s.receipts.get(i);
            let state = match receipt {
                Some(r) if r.passed => "passed",
                Some(_) => "failed",
                None if s.active == Some(i) => "interrupted_or_unknown",
                None => "not_recorded",
            };
            json!({"position":i+1,"kind":l.kind,"state":state,
            "code":receipt.map(|r|r.code.as_str()),"exitCode":receipt.and_then(|r|r.exit_code),
            "durationMs":receipt.map(|r|r.duration_ms),"readRetries":receipt.map(|r|r.read_retries),
            "cargoProfile":receipt.and_then(|r|r.cargo_profile.as_deref())})
        })
        .collect();
    let edit_index = s.steps.iter().position(|l| l.kind == "exact_edit");
    Ok(
        json!({"state":match s.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed"},
        "attempt":s.attempt,"requiredSteps":s.steps.len(),"recordedSteps":s.receipts.len(),
        "passedSteps":s.receipts.iter().filter(|r|r.passed).count(),
        "steps":steps,"regressionAssessment":regression_assessment(&s),
        "editMayHaveRun":edit_index.is_some_and(|i|s.receipts.len()>i||s.active.is_some_and(|a|a>=i)),
        "mutationReplayAllowed":false}),
    )
}
fn write(d: &Path, s: &State) -> Result<(), String> {
    if !s.valid() {
        return Err("invalid agent checkpoint transition".into());
    }
    write_at(
        d,
        FILE,
        &serde_json::to_vec(s).map_err(|_| "agent checkpoint encoding failed")?,
    )
}
fn execute(
    r: &LocalReader,
    step: &Step,
    runtime: &tokio::runtime::Runtime,
    retries: u8,
) -> Receipt {
    let start = Instant::now();
    let mut code = "unavailable";
    let mut exit_code = None;
    let mut read_retries = 0;
    let cargo_profile = match &step.operation {
        Operation::Cargo { profile } => Some(profile.clone()),
        Operation::CargoBaseline { .. } => Some("cargo-test".into()),
        _ => None,
    };
    if !current_grant(r) {
        code = "grant_changed";
    } else {
        match &step.operation {
            Operation::FileHash { path, sha256 } => {
                let (outcome, used) = read_with_recovery(r, path, retries);
                read_retries = used;
                code = match outcome {
                    ReadOutcome::Hash(actual) if actual == *sha256 => "passed",
                    ReadOutcome::Hash(_) => "mismatch",
                    ReadOutcome::Transient => "transient_read_exhausted",
                    ReadOutcome::Unavailable => "unavailable",
                    ReadOutcome::GrantChanged => "grant_changed",
                };
            }
            Operation::ExactEdit {
                path,
                before_sha256,
                after_sha256,
                old_text,
                new_text,
            } => {
                code = match r.edit_exact_checked(
                    path,
                    before_sha256,
                    after_sha256,
                    old_text,
                    new_text,
                ) {
                    Ok(_) => match read_with_recovery(r, path, 0).0 {
                        ReadOutcome::Hash(actual) if actual == *after_sha256 => "passed",
                        ReadOutcome::GrantChanged => "grant_changed",
                        _ => "edit_postcondition_failed",
                    },
                    Err(_) => "edit_rejected_or_unknown",
                };
            }
            Operation::CargoBaseline { path, sha256 } => {
                if !matches!(read_with_recovery(r,path,0).0,ReadOutcome::Hash(h) if h==*sha256) {
                    code = "baseline_source_changed";
                } else if let Ok(before) = manifest(r)
                    && let Ok(result) = runtime.block_on(run_process(
                        command_for(r, Profile::Test),
                        "cargo-test",
                        CHECK_TIMEOUT,
                        || current_grant(r),
                    ))
                {
                    exit_code = result.exit_code;
                    code = if !matches!(read_with_recovery(r,path,0).0,ReadOutcome::Hash(h) if h==*sha256)
                    {
                        "baseline_source_changed"
                    } else if !manifest(r).is_ok_and(|after| after == before) {
                        "manifest_changed"
                    } else if !result.success {
                        cargo_failure(result.termination)
                    } else {
                        "passed"
                    };
                }
            }
            Operation::GitRevision { commit } => {
                if let Ok(revision) = r.git_revision().and_then(|v| {
                    serde_json::to_value(v).map_err(|_| "revision unavailable".into())
                }) {
                    code = if revision["commit"].as_str() == Some(commit.as_str()) {
                        "passed"
                    } else {
                        "mismatch"
                    };
                }
            }
            Operation::Cargo { profile } => {
                if let (Some(p), Ok(before)) = (Profile::parse(profile), manifest(r))
                    && let Ok(result) = runtime.block_on(run_process(
                        command_for(r, p),
                        p.name(),
                        CHECK_TIMEOUT,
                        || current_grant(r),
                    ))
                {
                    exit_code = result.exit_code;
                    code = if !result.success {
                        cargo_failure(result.termination)
                    } else if manifest(r).is_ok_and(|after| after == before) {
                        "passed"
                    } else {
                        "manifest_changed"
                    };
                }
            }
        }
    }
    if !current_grant(r) {
        code = "grant_changed";
    }
    Receipt {
        step_id: step.id.clone(),
        kind: step.operation.kind().into(),
        passed: code == "passed",
        code: code.into(),
        duration_ms: start.elapsed().as_millis() as u64,
        exit_code,
        read_retries,
        cargo_profile,
    }
}
fn run(r: &LocalReader, d: &Path, mut state: State, plan: &Plan) -> Result<Value, String> {
    if !current_grant(r) {
        return Err("workspace grant changed before execution".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "agent runtime unavailable")?;
    write(d, &state)?;
    for (i, step) in plan.steps.iter().enumerate() {
        let receipt = execute(r, step, &runtime, plan.recovery_retries);
        let passed = receipt.passed;
        state.receipts.push(receipt);
        if !passed || i + 1 == plan.steps.len() {
            state.active = None;
            state.phase = if passed { Phase::Passed } else { Phase::Failed };
            write(d, &state)?;
            break;
        }
        state.active = Some(i + 1);
        write(d, &state)?;
    }
    if !current_grant(r) {
        return Err("workspace grant changed; checkpoint retained privately".into());
    }
    Ok(state.report(r))
}
impl LocalReader {
    /// Validate the entire plan before any execution; never read paths or spawn tools.
    pub fn agent_plan(&self, raw: &str) -> Result<Value, String> {
        let p = Plan::parse(raw)?;
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        Ok(
            json!({"workspaceId":self.workspace_id,"planHash":p.digest()?,"plan":p,"requiresTrustedProject":p.has_cargo(),
            "executionStarted":false,"sandboxed":false,"maxSteps":MAX_STEPS,"recoveryRetries":p.recovery_retries,"automaticProcessRetry":false,"requiresExplicitApply":p.has_edit(),"hasRegressionBaseline":p.steps.iter().any(|s|matches!(s.operation,Operation::CargoBaseline{..}))}),
        )
    }
    pub fn agent_run(&self, raw: &str, trusted: bool) -> Result<Value, String> {
        let plan = Plan::parse(raw)?;
        if plan.has_edit() {
            return Err("edit plans require agent-apply with exact preview digest".into());
        }
        self.start_agent_plan(plan, trusted)
    }
    pub fn agent_apply(
        &self,
        raw: &str,
        expected_digest: &str,
        trusted: bool,
    ) -> Result<Value, String> {
        let plan = Plan::parse(raw)?;
        if !plan.has_edit() || !trusted || plan.digest()? != expected_digest {
            return Err(
                "explicit edit plan, exact preview digest and trusted-project consent required"
                    .into(),
            );
        }
        self.start_agent_plan(plan, trusted)
    }
    fn start_agent_plan(&self, plan: Plan, trusted: bool) -> Result<Value, String> {
        if plan.has_cargo() && !trusted {
            return Err("Cargo steps require explicit trusted-project consent".into());
        }
        let d = reader_dir(self)?;
        let _guard = lock_with_retries(&d, plan.recovery_retries)?;
        if read(&d)?.is_some() {
            return Err("agent checkpoint exists; inspect, retry or clear explicitly".into());
        }
        if plan.has_cargo() {
            manifest(self)?;
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| "agent run ID unavailable")?;
        let state = State {
            version: 1,
            id: hex::encode(random),
            scope: scope(self),
            plan_hash: plan.digest()?,
            attempt: 1,
            recovery_retries: plan.recovery_retries,
            steps: plan.labels(),
            phase: Phase::Running,
            active: Some(0),
            receipts: vec![],
        };
        run(self, &d, state, &plan)
    }
    pub fn agent_status(&self) -> Result<Value, String> {
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let s = read(&d)?.ok_or("no agent checkpoint")?;
        if s.scope != scope(self) || !current_grant(self) {
            return Err("agent checkpoint not available in current grant".into());
        }
        Ok(s.report(self))
    }
    pub fn agent_retry(
        &self,
        raw: &str,
        trusted: bool,
        confirmed_stopped: bool,
    ) -> Result<Value, String> {
        let plan = Plan::parse(raw)?;
        if plan.has_edit() {
            return Err("mutation plans cannot be replayed; inspect file and create a new explicitly approved plan".into());
        }
        if !confirmed_stopped || plan.has_cargo() && !trusted {
            return Err("explicit retry confirmation and trusted-project consent required".into());
        }
        let d = reader_dir(self)?;
        let _guard = lock_with_retries(&d, plan.recovery_retries)?;
        let mut s = read(&d)?.ok_or("no agent checkpoint")?;
        if s.scope != scope(self)
            || !current_grant(self)
            || s.plan_hash != plan.digest()?
            || s.steps != plan.labels()
            || s.recovery_retries != plan.recovery_retries
        {
            return Err("exact original plan and current workspace grant required".into());
        }
        if s.attempt >= MAX_ATTEMPTS {
            return Err("agent retry limit reached".into());
        }
        if plan.has_cargo() {
            manifest(self)?;
        }
        s.attempt += 1;
        s.phase = Phase::Running;
        s.active = Some(0);
        s.receipts.clear();
        run(self, &d, s, &plan)
    }
}
pub fn clear_agent_checkpoint(registry: &Registry) -> Result<bool, String> {
    let d = dir(registry.state_dir())?;
    let _guard = lock(&d)?;
    if existing_at(&d, FILE)?.is_none() {
        return Ok(false);
    }
    fs::remove_file(d.join(FILE)).map_err(|_| "agent checkpoint removal failed")?;
    File::open(&d)
        .and_then(|f| f.sync_all())
        .map_err(|_| "agent checkpoint directory sync failed")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Registry, LocalReader) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("sample.txt"), "expected").unwrap();
        let registry = Registry::new(t.path().join("state"));
        let g = registry.grant(&root).unwrap();
        let r = LocalReader::from_registry(&registry, &g.workspace_id).unwrap();
        (t, registry, r)
    }
    fn plan() -> Value {
        json!({"version":1,"steps":[{"id":"first","dependsOn":[],"operation":{"kind":"file_hash","path":"sample.txt","sha256":hex::encode(Sha256::digest(b"expected"))}},
            {"id":"second","dependsOn":["first"],"operation":{"kind":"file_hash","path":"sample.txt","sha256":hex::encode(Sha256::digest(b"expected"))}}]})
    }
    #[test]
    fn recovery_policy_is_opt_in_and_bound_to_original_plan() {
        let (_t, reg, r) = fixture();
        let base = plan();
        let p = Plan::parse(&base.to_string()).unwrap();
        let mut explicit = base.clone();
        explicit["recoveryRetries"] = json!(0);
        assert_eq!(
            p.digest().unwrap(),
            Plan::parse(&explicit.to_string())
                .unwrap()
                .digest()
                .unwrap()
        );
        explicit["recoveryRetries"] = json!(3);
        assert!(r.agent_plan(&explicit.to_string()).is_err());
        explicit["recoveryRetries"] = json!(2);
        let raw = explicit.to_string();
        assert_ne!(
            p.digest().unwrap(),
            Plan::parse(&raw).unwrap().digest().unwrap()
        );
        let d = reader_dir(&r).unwrap();
        let guard = lock(&d).unwrap();
        assert!(r.agent_run(&raw, false).is_err());
        assert!(!d.join(FILE).exists());
        drop(guard);
        fs::write(r.root.join("sample.txt"), "wrong").unwrap();
        let report = r.agent_run(&raw, false).unwrap();
        assert_eq!(report["recoveryRetries"], 2);
        assert_eq!(report["receipts"][0]["readRetries"], 0);
        assert_eq!(
            report["recoveryAction"],
            "inspect_source_or_revision_before_retry"
        );
        assert!(r.agent_retry(&base.to_string(), false, true).is_err());
        assert!(clear_agent_checkpoint(&reg).unwrap());
    }

    #[test]
    fn invalid_plan_is_rejected_before_any_checkpoint() {
        let (_t, reg, r) = fixture();
        for invalid in [
            json!({"version":1,"steps":[{"id":"a","dependsOn":["a"],"operation":{"kind":"cargo","profile":"cargo-test"}}]}),
            json!({"version":1,"steps":[{"id":"a","dependsOn":[],"operation":{"kind":"shell","command":"echo nope"}}]}),
            json!({"version":1,"steps":[{"id":"a","dependsOn":[],"operation":{"kind":"file_hash","path":"../private","sha256":"a".repeat(64)}}]}),
            json!({"version":1,"steps":[{"id":"a","dependsOn":[],"operation":{"kind":"file_hash","path":".env","sha256":"a".repeat(64)}}]}),
            json!({"version":1,"steps":[{"id":"a","dependsOn":[],"operation":{"kind":"cargo","profile":"cargo-test"}}]}),
        ] {
            assert!(r.agent_run(&invalid.to_string(), false).is_err());
        }
        assert!(!reg.state_dir().join(FILE).exists());
    }
    #[test]
    fn ordered_plan_fails_closed_and_retries_exact_plan() {
        let (_t, reg, r) = fixture();
        let raw = plan().to_string();
        assert_eq!(r.agent_plan(&raw).unwrap()["executionStarted"], false);
        fs::write(r.root.join("sample.txt"), "wrong").unwrap();
        let failed = r.agent_run(&raw, false).unwrap();
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["receipts"].as_array().unwrap().len(), 1);
        assert_eq!(failed["receipts"][0]["code"], "mismatch");
        assert!(r.agent_retry(&raw, false, false).is_err());
        let mut changed = plan();
        changed["steps"][1]["id"] = json!("changed");
        assert!(r.agent_retry(&changed.to_string(), false, true).is_err());
        fs::write(r.root.join("sample.txt"), "expected").unwrap();
        let passed = r.agent_retry(&raw, false, true).unwrap();
        assert_eq!(passed["attempt"], 2);
        assert_eq!(passed["agentRunId"], failed["agentRunId"]);
        assert_eq!(passed["passedSteps"], 2);
        assert_eq!(passed["taskVerified"], false);
        assert_eq!(r.agent_status().unwrap(), passed);
        let overview = r.agent_overview().unwrap();
        assert_eq!(overview["agent"]["state"], "passed");
        assert_eq!(overview["agent"]["passedSteps"], 2);
        assert_eq!(overview["agent"]["attempt"], 2);
        assert_eq!(overview["currentTreeVerified"], false);
        assert_eq!(overview["executionStarted"], false);
        assert!(
            !overview
                .to_string()
                .contains(passed["planHash"].as_str().unwrap())
        );
        assert!(
            !overview
                .to_string()
                .contains(passed["agentRunId"].as_str().unwrap())
        );
        let stored = fs::read_to_string(reg.state_dir().join(FILE)).unwrap();
        assert!(!stored.contains("sample.txt"));
        assert!(!stored.contains("expected"));
        assert!(reg.revoke(r.workspace_id()).unwrap());
        assert!(r.agent_status().is_err());
        assert!(clear_agent_checkpoint(&reg).unwrap());
    }
    #[test]
    fn linked_file_assertion_and_interrupted_checkpoint() {
        use std::os::unix::fs::symlink;
        let (t, reg, r) = fixture();
        let outside = t.path().join("outside");
        fs::write(&outside, "expected").unwrap();
        fs::remove_file(r.root.join("sample.txt")).unwrap();
        symlink(&outside, r.root.join("sample.txt")).unwrap();
        assert_eq!(
            r.agent_run(&plan().to_string(), false).unwrap()["receipts"][0]["code"],
            "unavailable"
        );
        let d = reader_dir(&r).unwrap();
        let mut s = read(&d).unwrap().unwrap();
        s.phase = Phase::Running;
        s.active = Some(0);
        s.receipts.clear();
        write(&d, &s).unwrap();
        let status = r.agent_status().unwrap();
        assert_eq!(status["state"], "interrupted_or_unknown");
        assert_eq!(status["allStepsPassed"], false);
        let guard = lock(&d).unwrap();
        assert!(r.agent_status().is_err());
        assert!(clear_agent_checkpoint(&reg).is_err());
        drop(guard);
        assert!(clear_agent_checkpoint(&reg).unwrap());
    }
}
