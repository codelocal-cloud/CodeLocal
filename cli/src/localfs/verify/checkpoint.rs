//! Single private local verification checkpoint. Historical receipts only.
//! No automatic resumption or reuse of stale successful checks.
use super::{
    CHECK_TIMEOUT, CheckResult, LocalReader, Profile, command_for, current_grant, parse_profiles,
    run_process,
};
use crate::{
    localfs::{LocalReadError, bounded_bytes, open_beneath},
    workspace::Registry,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

mod agent;
pub use agent::{clear_agent_checkpoint, clear_experiences};

const FILE: &str = "verification-checkpoint-v1.json";
const LOCK: &str = "verification-checkpoint-v1.lock";
const CAP: u64 = 32 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Running,
    Passed,
    Failed,
    RunnerError,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Receipt {
    profile: String,
    success: bool,
    exit_code: Option<i32>,
    termination: String,
    duration_ms: u64,
    output_truncated: bool,
    capture_complete: bool,
}
impl From<&CheckResult> for Receipt {
    fn from(r: &CheckResult) -> Self {
        Self {
            profile: r.profile.clone(),
            success: r.success,
            exit_code: r.exit_code,
            termination: r.termination.into(),
            duration_ms: r.duration_ms,
            output_truncated: r.stdout.truncated || r.stderr.truncated,
            capture_complete: r.stdout.complete && r.stderr.complete,
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Checkpoint {
    version: u32,
    id: String,
    scope: String,
    attempt: u32,
    profiles: Vec<String>,
    manifest_hash: String,
    phase: Phase,
    active: Option<usize>,
    completed: Vec<Receipt>,
    manifest_unchanged: Option<bool>,
}
fn hex_id(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl Checkpoint {
    fn valid(&self) -> bool {
        if self.version != 1
            || !hex_id(&self.id, 32)
            || !hex_id(&self.scope, 64)
            || !hex_id(&self.manifest_hash, 64)
            || !(1..=100).contains(&self.attempt)
            || parse_profiles(&self.profiles).is_err()
            || self.completed.len() > self.profiles.len()
        {
            return false;
        }
        let checks_valid = self.completed.iter().enumerate().all(|(i, c)| {
            c.profile == self.profiles[i]
                && matches!(
                    c.termination.as_str(),
                    "exited"
                        | "timeout"
                        | "interrupted"
                        | "grant_revoked"
                        | "wait_error"
                        | "capture_incomplete"
                )
                && (!c.success
                    || c.exit_code == Some(0) && c.termination == "exited" && c.capture_complete)
                && (c.success || i + 1 == self.completed.len())
        });
        if !checks_valid {
            return false;
        }
        let all_success = self.completed.iter().all(|c| c.success);
        match self.phase {
            Phase::Running => {
                self.active == Some(self.completed.len())
                    && self.completed.len() < self.profiles.len()
                    && all_success
                    && self.manifest_unchanged.is_none()
            }
            Phase::Passed => {
                self.active.is_none()
                    && self.completed.len() == self.profiles.len()
                    && all_success
                    && self.manifest_unchanged == Some(true)
            }
            Phase::Failed => {
                self.active.is_none()
                    && self.manifest_unchanged.is_some()
                    && (!all_success || self.manifest_unchanged == Some(false))
            }
            Phase::RunnerError => {
                self.active.is_none()
                    && self.manifest_unchanged.is_none()
                    && all_success
                    && self.completed.len() < self.profiles.len()
            }
        }
    }
    fn payload(&self, reader: &LocalReader) -> Value {
        json!({"checkpointId":self.id,"workspaceId":reader.workspace_id,"attempt":self.attempt,
            "state":match self.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed",Phase::RunnerError=>"runner_error"},
            "profiles":self.profiles,"activeStep":self.active,"completed":self.completed,
            "requiredChecks":self.profiles.len(),"passedChecks":self.completed.iter().filter(|c|c.success).count(),
            "allChecksPassed":self.phase==Phase::Passed,"manifestUnchangedAtRunEnd":self.manifest_unchanged,
            "historical":true,"currentTreeVerified":false,"taskVerified":false,"securityVerified":false,
            "sandboxed":false,"persistent":true,"retryPolicy":"explicit_restart_all_after_confirming_previous_processes_stopped"})
    }
}
fn scope(reader: &LocalReader) -> String {
    let mut h = Sha256::new();
    h.update(b"verification-checkpoint-v1\0");
    h.update(reader.workspace_id.as_bytes());
    h.update([0]);
    h.update(reader.root.as_os_str().as_encoded_bytes());
    h.update([0]);
    h.update(reader.grant_at.to_be_bytes());
    hex::encode(h.finalize())
}
fn dir(state: &Path) -> Result<PathBuf, String> {
    let m = fs::symlink_metadata(state).map_err(|_| "private beta state directory required")?;
    if !m.is_dir() || m.mode() & 0o077 != 0 || m.uid() != rustix::process::geteuid().as_raw() {
        return Err("private owned beta state directory required".into());
    }
    fs::canonicalize(state).map_err(|_| "state directory unavailable".into())
}
fn checked(file: &File) -> Result<(), String> {
    let m = file
        .metadata()
        .map_err(|_| "checkpoint metadata unavailable")?;
    if !m.is_file()
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
        || m.uid() != rustix::process::geteuid().as_raw()
    {
        return Err("checkpoint must be a private owned regular file".into());
    }
    Ok(())
}
fn lock(dir: &Path) -> Result<File, String> {
    lock_with_retries(dir, 0)
}
fn lock_with_retries(dir: &Path, retries: u8) -> Result<File, String> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let d = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "checkpoint directory unavailable")?;
    let fd = openat(
        &d,
        LOCK,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| "checkpoint lock unavailable")?;
    let file = File::from(fd);
    checked(&file)?;
    for attempt in 0..=retries.min(2) {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == ErrorKind::WouldBlock && attempt < retries.min(2) => {
                std::thread::sleep(std::time::Duration::from_millis(
                    50 * (u64::from(attempt) + 1),
                ));
            }
            Err(_) => return Err("verification checkpoint busy or lock unavailable".into()),
        }
    }
    Err("verification checkpoint busy".into())
}
fn existing(dir: &Path) -> Result<Option<File>, String> {
    existing_at(dir, FILE)
}
fn existing_at(dir: &Path, name: &str) -> Result<Option<File>, String> {
    match open_beneath(dir, &[name.into()]) {
        Ok(file) => {
            checked(&file)?;
            Ok(Some(file))
        }
        Err(LocalReadError::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err("checkpoint path unavailable or unsafe".into()),
    }
}
fn read(dir: &Path) -> Result<Option<Checkpoint>, String> {
    let Some(file) = existing(dir)? else {
        return Ok(None);
    };
    let n = file
        .metadata()
        .map_err(|_| "checkpoint metadata unavailable")?
        .len();
    let bytes = bounded_bytes(file, n, CAP).map_err(|_| "checkpoint exceeds size limit")?;
    let state: Checkpoint = serde_json::from_slice(&bytes).map_err(|_| "checkpoint corrupt")?;
    if !state.valid() {
        return Err("checkpoint invalid".into());
    }
    Ok(Some(state))
}
fn write(dir: &Path, state: &Checkpoint) -> Result<(), String> {
    let bytes = serde_json::to_vec(state).map_err(|_| "checkpoint encoding failed")?;
    if !state.valid() || bytes.len() as u64 > CAP {
        return Err("checkpoint invalid or oversized".into());
    }
    write_at(dir, FILE, &bytes)
}
fn write_at(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > CAP {
        return Err("checkpoint exceeds size limit".into());
    }
    existing_at(dir, name)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|_| "checkpoint temporary file unavailable")?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| "checkpoint permissions failed")?;
    temp.write_all(bytes)
        .map_err(|_| "checkpoint write failed")?;
    temp.as_file()
        .sync_all()
        .map_err(|_| "checkpoint sync failed")?;
    temp.persist(dir.join(name))
        .map_err(|_| "checkpoint commit failed")?;
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| "checkpoint directory sync failed")?;
    Ok(())
}
fn reader_dir(reader: &LocalReader) -> Result<PathBuf, String> {
    let d = dir(&reader.index_state_dir)?;
    if d.starts_with(&reader.root) || !current_grant(reader) {
        return Err(
            "checkpoint requires private state outside granted workspace and current grant".into(),
        );
    }
    Ok(d)
}
fn manifest(reader: &LocalReader) -> Result<String, String> {
    let m = reader
        .info("Cargo.toml")
        .map_err(|_| "root Cargo.toml unavailable")?;
    if !m.is_file {
        return Err("root Cargo.toml must be a regular file".into());
    }
    m.hash.ok_or("root Cargo.toml must be bounded".into())
}
fn run(
    reader: &LocalReader,
    dir: &Path,
    mut state: Checkpoint,
    profiles: &[Profile],
) -> Result<Value, String> {
    if !current_grant(reader) {
        return Err("workspace grant changed".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "verification runtime unavailable")?;
    // Write before execution. A crash or write failure leaves an unknown
    // checkpoint, never a successful receipt for the unrecorded step.
    write(dir, &state)?;
    for (i, profile) in profiles.iter().enumerate() {
        let result = runtime.block_on(run_process(
            command_for(reader, *profile),
            profile.name(),
            CHECK_TIMEOUT,
            || current_grant(reader),
        ));
        let result = match result {
            Ok(r) => r,
            Err(_) => {
                state.phase = Phase::RunnerError;
                state.active = None;
                write(dir, &state)?;
                return Err("verification runner failed; inspect checkpoint status".into());
            }
        };
        state.completed.push(Receipt::from(&result));
        if !result.success || i + 1 == profiles.len() {
            let unchanged =
                manifest(reader).is_ok_and(|h| h == state.manifest_hash) && current_grant(reader);
            state.manifest_unchanged = Some(unchanged);
            state.active = None;
            state.phase = if result.success && unchanged {
                Phase::Passed
            } else {
                Phase::Failed
            };
            write(dir, &state)?;
            break;
        }
        state.active = Some(i + 1);
        write(dir, &state)?;
    }
    if !current_grant(reader) {
        return Err("workspace grant changed; checkpoint retained privately".into());
    }
    Ok(state.payload(reader))
}
impl LocalReader {
    pub fn verification_start(&self, names: &[String], trusted: bool) -> Result<Value, String> {
        if !trusted {
            return Err("explicit trusted-project consent required".into());
        }
        let profiles = parse_profiles(names)?;
        let dir = reader_dir(self)?;
        let _lock = lock(&dir)?;
        if read(&dir)?.is_some() {
            return Err("checkpoint already exists; inspect, retry or explicitly clear it".into());
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| "secure checkpoint ID unavailable")?;
        let state = Checkpoint {
            version: 1,
            id: hex::encode(random),
            scope: scope(self),
            attempt: 1,
            profiles: names.to_vec(),
            manifest_hash: manifest(self)?,
            phase: Phase::Running,
            active: Some(0),
            completed: vec![],
            manifest_unchanged: None,
        };
        run(self, &dir, state, &profiles)
    }
    /// Read both historical slots under the same existing lock. This is
    /// neither a running-process probe nor a verification of the current tree.
    pub fn agent_overview(&self) -> Result<Value, String> {
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let verification = match read(&d)? {
            Some(s) if s.scope == scope(self) => json!({
                "state":match s.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed",Phase::RunnerError=>"runner_error"},
                "requiredChecks":s.profiles.len(),"completedChecks":s.completed.len(),
                "passedChecks":s.completed.iter().filter(|c|c.success).count(),
                "attempt":s.attempt,"activeStep":s.active,"allChecksPassed":s.phase==Phase::Passed
            }),
            _ => json!({"state":"no_current_checkpoint"}),
        };
        let agent = agent::aggregate(&d, self)?;
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        Ok(
            json!({"version":1,"agent":agent,"verification":verification,"historical":true,
            "executionStarted":false,"automaticRetryAllowed":false,"taskVerified":false,
            "currentTreeVerified":false,"securityVerified":false,"remoteExecutionAvailable":false}),
        )
    }
    /// Export bounded, redacted historical receipts from both independent
    /// slots. No source reads, command invocation, or implied combined verdict.
    pub fn agent_verification_report(&self) -> Result<Value, String> {
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let verification = match read(&d)? {
            Some(s) if s.scope == scope(self) => {
                let checks: Vec<_> = s
                    .profiles
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let receipt = s.completed.get(i);
                        let state = match receipt {
                            Some(r) if r.success => "passed",
                            Some(_) => "failed",
                            None if s.active == Some(i) => "interrupted_or_unknown",
                            None if s.phase == Phase::RunnerError && i == s.completed.len() => {
                                "runner_error"
                            }
                            None => "not_recorded",
                        };
                        json!({"position":i+1,"profile":p,"state":state,
                        "exitCode":receipt.and_then(|r|r.exit_code),
                        "termination":receipt.map(|r|r.termination.as_str()),
                        "durationMs":receipt.map(|r|r.duration_ms),
                        "captureComplete":receipt.map(|r|r.capture_complete),
                        "outputTruncated":receipt.map(|r|r.output_truncated)})
                    })
                    .collect();
                json!({"state":match s.phase{Phase::Running=>"interrupted_or_unknown",Phase::Passed=>"passed",Phase::Failed=>"failed",Phase::RunnerError=>"runner_error"},
                    "attempt":s.attempt,"requiredChecks":s.profiles.len(),"recordedChecks":s.completed.len(),
                    "passedChecks":s.completed.iter().filter(|c|c.success).count(),
                    "manifestUnchangedAtRunEnd":s.manifest_unchanged,"checks":checks})
            }
            _ => json!({"state":"no_current_checkpoint"}),
        };
        let agent = agent::verification_report(&d, self)?;
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        Ok(
            json!({"version":1,"coverage":"local_historical_independent_checkpoints","agent":agent,"verification":verification,
            "historical":true,"sameRunVerified":false,"executionStarted":false,"automaticRetryAllowed":false,
            "taskVerified":false,"currentTreeVerified":false,"securityVerified":false,"fullRegressionVerified":false,
            "remoteExecutionAvailable":false,"signedEvidence":false}),
        )
    }
    pub fn verification_status(&self) -> Result<Value, String> {
        let dir = reader_dir(self)?;
        let _lock = lock(&dir)?;
        let state = read(&dir)?.ok_or("no verification checkpoint")?;
        if state.scope != scope(self) || !current_grant(self) {
            return Err("checkpoint not available in current grant".into());
        }
        Ok(state.payload(self))
    }
    pub fn verification_retry(
        &self,
        trusted: bool,
        confirmed_stopped: bool,
    ) -> Result<Value, String> {
        if !trusted || !confirmed_stopped {
            return Err(
                "explicit trusted-project and previous-processes-stopped confirmation required"
                    .into(),
            );
        }
        let dir = reader_dir(self)?;
        let _lock = lock(&dir)?;
        let mut state = read(&dir)?.ok_or("no verification checkpoint")?;
        if state.scope != scope(self) || !current_grant(self) {
            return Err("checkpoint not available in current grant".into());
        }
        let profiles = parse_profiles(&state.profiles)?;
        if state.attempt >= 100 {
            return Err("checkpoint retry limit reached; explicitly clear it".into());
        }
        state.attempt += 1;
        state.manifest_hash = manifest(self)?;
        state.phase = Phase::Running;
        state.active = Some(0);
        state.completed.clear();
        state.manifest_unchanged = None;
        run(self, &dir, state, &profiles)
    }
}
/// Explicit global purge of the single fixed file, including revoked grants.
/// Does not stop any process or delete the lock file.
pub fn clear_checkpoint(registry: &Registry) -> Result<bool, String> {
    let dir = dir(registry.state_dir())?;
    let _lock = lock(&dir)?;
    if existing(&dir)?.is_none() {
        return Ok(false);
    }
    fs::remove_file(dir.join(FILE)).map_err(|_| "checkpoint removal failed")?;
    File::open(&dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| "checkpoint directory sync failed")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Registry, LocalReader) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let reg = Registry::new(t.path().join("state"));
        let g = reg.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&reg, &g.workspace_id).unwrap();
        (t, reg, reader)
    }
    fn interrupted(reader: &LocalReader) -> Checkpoint {
        Checkpoint {
            version: 1,
            id: "a".repeat(32),
            scope: scope(reader),
            attempt: 1,
            profiles: vec!["cargo-fmt".into(), "cargo-test".into()],
            manifest_hash: manifest(reader).unwrap(),
            phase: Phase::Running,
            active: Some(1),
            completed: vec![Receipt {
                profile: "cargo-fmt".into(),
                success: true,
                exit_code: Some(0),
                termination: "exited".into(),
                duration_ms: 1,
                output_truncated: false,
                capture_complete: true,
            }],
            manifest_unchanged: None,
        }
    }
    #[test]
    fn crash_checkpoint_never_claims_completion_and_scope_isolated() {
        let (t, reg, r) = fixture();
        let d = reader_dir(&r).unwrap();
        let state = interrupted(&r);
        write(&d, &state).unwrap();
        let report = r.verification_status().unwrap();
        assert_eq!(report["state"], "interrupted_or_unknown");
        assert_eq!(report["allChecksPassed"], false);
        assert_eq!(report["passedChecks"], 1);
        let summary = r.agent_overview().unwrap();
        assert_eq!(summary["verification"]["state"], "interrupted_or_unknown");
        assert_eq!(summary["verification"]["passedChecks"], 1);
        assert_eq!(summary["agent"]["state"], "no_current_checkpoint");
        assert_eq!(summary["taskVerified"], false);
        assert!(!summary.to_string().contains(&state.manifest_hash));
        assert!(!summary.to_string().contains("cargo-fmt"));
        let detailed = r.agent_verification_report().unwrap();
        assert_eq!(detailed["verification"]["checks"][0]["state"], "passed");
        assert_eq!(
            detailed["verification"]["checks"][1]["state"],
            "interrupted_or_unknown"
        );
        assert_eq!(
            detailed["verification"]["checks"][1]["exitCode"],
            Value::Null
        );
        assert_eq!(detailed["sameRunVerified"], false);
        assert_eq!(detailed["agent"]["state"], "no_current_checkpoint");
        assert!(!detailed.to_string().contains(&state.manifest_hash));
        assert!(!detailed.to_string().contains(&state.id));
        assert!(r.verification_retry(true, false).is_err());
        assert!(r.verification_start(&["cargo-fmt".into()], true).is_err());
        let other = t.path().join("other");
        fs::create_dir(&other).unwrap();
        let g = reg.grant(&other).unwrap();
        let other = LocalReader::from_registry(&reg, &g.workspace_id).unwrap();
        assert!(other.verification_status().is_err());
        assert_eq!(
            other.agent_overview().unwrap()["verification"]["state"],
            "no_current_checkpoint"
        );
        assert_eq!(
            other.agent_verification_report().unwrap()["verification"]["state"],
            "no_current_checkpoint"
        );
        let guard = lock(&d).unwrap();
        assert!(r.verification_status().is_err());
        assert!(r.agent_overview().is_err());
        assert!(r.agent_verification_report().is_err());
        assert!(clear_checkpoint(&reg).is_err());
        drop(guard);
        assert!(reg.revoke(r.workspace_id()).unwrap());
        assert!(r.verification_status().is_err());
        assert!(r.agent_overview().is_err());
        assert!(r.agent_verification_report().is_err());
        assert!(clear_checkpoint(&reg).unwrap());
    }
    #[test]
    fn mcp_checkpoint_read_is_approved_one_use_and_never_executes() {
        use crate::{approvals::ApprovalStore, mcp::dispatch_with_approvals};
        let (_t, reg, r) = fixture();
        let d = reader_dir(&r).unwrap();
        write(&d, &interrupted(&r)).unwrap();
        let approvals = ApprovalStore::new(reg.state_dir());
        let session = "c".repeat(32);
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"codelocal_verification_status","arguments":{"workspaceId":r.workspace_id}}});
        let call = |req: &Value| dispatch_with_approvals(req, &reg, &approvals, &session).unwrap();
        let pending = call(&req);
        let data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(data["executionStarted"], false);
        let ticket = data["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        let mut changed = req.clone();
        changed["params"]["arguments"]["action"] = json!("retry");
        assert_eq!(call(&changed)["result"]["isError"], true);
        let result = call(&req);
        let data: Value =
            serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["state"], "interrupted_or_unknown");
        assert_eq!(data["attempt"], 1);
        assert_eq!(call(&req)["result"]["isError"], true);
        assert_eq!(r.verification_status().unwrap(), data);
    }

    #[test]
    fn mcp_agent_overview_is_read_only_and_exactly_approved() {
        use crate::{approvals::ApprovalStore, mcp::dispatch_with_approvals};
        let (_t, reg, r) = fixture();
        let d = reader_dir(&r).unwrap();
        write(&d, &interrupted(&r)).unwrap();
        let approvals = ApprovalStore::new(reg.state_dir());
        let session = "a".repeat(32);
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"codelocal_agent_overview","arguments":{"workspaceId":r.workspace_id}}});
        let call = |q: &Value, s: &str| dispatch_with_approvals(q, &reg, &approvals, s).unwrap();
        let pending = call(&req, &session);
        let data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(data["executionStarted"], false);
        let ticket = data["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        let mut wrong = req.clone();
        wrong["params"]["name"] = json!("codelocal_verification_status");
        assert_eq!(call(&wrong, &session)["result"]["isError"], true);
        let mut extra = req.clone();
        extra["params"]["arguments"]["action"] = json!("execute");
        assert_eq!(call(&extra, &session)["result"]["isError"], true);
        assert_eq!(call(&req, &"b".repeat(32))["result"]["isError"], true);
        let before = fs::read(d.join(FILE)).unwrap();
        let res = call(&req, &session);
        let data: Value =
            serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(res["result"]["isError"], false);
        assert_eq!(data, r.agent_overview().unwrap());
        assert_eq!(data["verification"]["state"], "interrupted_or_unknown");
        assert_eq!(data["executionStarted"], false);
        assert_eq!(fs::read(d.join(FILE)).unwrap(), before);
        assert_eq!(call(&req, &session)["result"]["isError"], true);
        req["params"].as_object_mut().unwrap().remove("approvalId");
        let pending = call(&req, &session);
        let data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = data["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        assert!(reg.revoke(r.workspace_id()).unwrap());
        assert_eq!(call(&req, &session)["result"]["isError"], true);
    }

    #[test]
    fn corrupted_and_linked_checkpoint_fails_closed() {
        use std::os::unix::fs::symlink;
        let (t, reg, r) = fixture();
        let d = reader_dir(&r).unwrap();
        let mut s = interrupted(&r);
        s.phase = Phase::Passed;
        assert!(write(&d, &s).is_err());
        let outside = t.path().join("outside");
        fs::write(&outside, "private").unwrap();
        symlink(&outside, d.join(FILE)).unwrap();
        assert!(r.verification_status().is_err());
        assert!(r.agent_overview().is_err());
        assert!(r.agent_verification_report().is_err());
        assert!(clear_checkpoint(&reg).is_err());
        fs::remove_file(d.join(FILE)).unwrap();
        write(&d, &interrupted(&r)).unwrap();
        fs::write(d.join(FILE), "{bad").unwrap();
        assert!(r.verification_status().is_err());
        assert!(clear_checkpoint(&reg).unwrap());
        assert!(!clear_checkpoint(&reg).unwrap());
    }
}
