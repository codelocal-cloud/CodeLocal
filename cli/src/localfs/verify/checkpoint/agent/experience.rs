//! Explicit Project Brain import of bounded historical agent evidence.
//! Never promotes task/security/regression claims or replays edits.
use super::super::super::{CHECK_TIMEOUT, Profile, command_for, run_process};
use super::super::{CAP, dir, existing_at, hex_id, lock, manifest, reader_dir, scope, write_at};
use super::recovery::{ReadOutcome, cargo_failure, read_with_recovery};
use super::{
    LocalReader, Operation, Phase, Plan, State, current_grant, read as read_agent,
    regression_assessment,
};
use crate::{
    localfs::{bounded_bytes, validated_segments},
    workspace::Registry,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    path::Path,
};

const FILE: &str = "brain-agent-experience-v1.json";
const LIMIT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    SelectedChecksPassed,
    BaselineFailed,
    PostCheckFailed,
}
impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Self::SelectedChecksPassed => "selected_checks_passed_before_and_after",
            Self::BaselineFailed => "baseline_check_failed",
            Self::PostCheckFailed => "post_check_failed_after_passing_baseline",
        }
    }
    fn expected_success(&self) -> bool {
        *self == Self::SelectedChecksPassed
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Experience {
    id: String,
    scope: String,
    run_id: String,
    plan_hash: String,
    path: String,
    content_hash: String,
    manifest_hash_at_import: String,
    outcome: Outcome,
}
impl Experience {
    fn id(&self) -> String {
        let mut h = Sha256::new();
        for s in [
            "brain-agent-experience-v1",
            &self.scope,
            &self.run_id,
            &self.plan_hash,
            &self.path,
            &self.content_hash,
            &self.manifest_hash_at_import,
            self.outcome.name(),
        ] {
            h.update(s.as_bytes());
            h.update([0]);
        }
        hex::encode(h.finalize())
    }
    fn valid(&self) -> bool {
        hex_id(&self.scope, 64)
            && hex_id(&self.run_id, 32)
            && hex_id(&self.plan_hash, 64)
            && hex_id(&self.content_hash, 64)
            && hex_id(&self.manifest_hash_at_import, 64)
            && self.path.len() <= 1024
            && self.path.ends_with(".rs")
            && validated_segments(&self.path).is_ok_and(|p| p.join("/") == self.path)
            && self.id == self.id()
    }
    fn fresh(&self, r: &LocalReader) -> bool {
        current_grant(r)
            && matches!(read_with_recovery(r,&self.path,0).0,ReadOutcome::Hash(h) if h==self.content_hash)
            && manifest(r).is_ok_and(|h| h == self.manifest_hash_at_import)
            && current_grant(r)
    }
    fn report(&self) -> Value {
        json!({"experienceId":self.id,"agentRunId":self.run_id,"planHash":self.plan_hash,
            "outcome":self.outcome.name(),"profile":"cargo-test","historical":true,
            "trust":"local_historical_selected_check","taskVerified":false,"securityVerified":false,
            "fullRegressionVerified":false,"mutationReplayAllowed":false,"checkReplayRequiresConsent":true})
    }
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    records: Vec<Experience>,
}
impl History {
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        let mut runs = HashSet::new();
        self.records.len() <= LIMIT
            && self
                .records
                .iter()
                .all(|r| r.valid() && ids.insert(&r.id) && runs.insert((&r.scope, &r.run_id)))
    }
}
fn read(d: &Path) -> Result<History, String> {
    let Some(f) = existing_at(d, FILE)? else {
        return Ok(History::default());
    };
    let n = f
        .metadata()
        .map_err(|_| "experience metadata unavailable")?
        .len();
    let bytes = bounded_bytes(f, n, CAP).map_err(|_| "experience state exceeds limit")?;
    let state: History = serde_json::from_slice(&bytes).map_err(|_| "experience state corrupt")?;
    if !state.valid() {
        return Err("experience state invalid".into());
    }
    Ok(state)
}
fn write(d: &Path, state: &History) -> Result<(), String> {
    if !state.valid() {
        return Err("experience state invalid or full".into());
    }
    write_at(
        d,
        FILE,
        &serde_json::to_vec(state).map_err(|_| "experience encoding failed")?,
    )
}
fn from_checkpoint(r: &LocalReader, s: &State, plan: &Plan) -> Result<Experience, String> {
    if s.scope != scope(r)
        || s.plan_hash != plan.digest()?
        || s.steps != plan.labels()
        || s.phase == Phase::Running
    {
        return Err("completed checkpoint and exact original plan required".into());
    }
    let outcome = match regression_assessment(s)["outcome"].as_str() {
        Some("selected_checks_passed_before_and_after") => Outcome::SelectedChecksPassed,
        Some("baseline_check_failed") => Outcome::BaselineFailed,
        Some("post_check_failed_after_passing_baseline") => Outcome::PostCheckFailed,
        _ => return Err("checkpoint has no conclusive selected baseline comparison".into()),
    };
    let (path, before, after) = plan
        .steps
        .iter()
        .find_map(|s| match &s.operation {
            Operation::ExactEdit {
                path,
                before_sha256,
                after_sha256,
                ..
            } => Some((path, before_sha256, after_sha256)),
            _ => None,
        })
        .ok_or("exact edit evidence required")?;
    let hash = if outcome == Outcome::BaselineFailed {
        before
    } else {
        after
    };
    let mut entry = Experience {
        id: String::new(),
        scope: s.scope.clone(),
        run_id: s.id.clone(),
        plan_hash: s.plan_hash.clone(),
        path: path.clone(),
        content_hash: hash.clone(),
        manifest_hash_at_import: manifest(r)?,
        outcome,
    };
    entry.id = entry.id();
    if !entry.fresh(r) {
        return Err("current target or manifest unavailable or changed".into());
    }
    Ok(entry)
}
impl LocalReader {
    pub fn brain_import_experience(&self, raw: &str) -> Result<Value, String> {
        let plan = Plan::parse(raw)?;
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let checkpoint = read_agent(&d)?.ok_or("no agent checkpoint")?;
        let entry = from_checkpoint(self, &checkpoint, &plan)?;
        let mut history = read(&d)?;
        if let Some(old) = history
            .records
            .iter()
            .find(|r| r.scope == entry.scope && r.run_id == entry.run_id)
        {
            if old.id != entry.id {
                return Err("run already imported with different evidence".into());
            }
            return Ok(json!({"imported":false,"experience":old.report()}));
        }
        if history.records.len() >= LIMIT {
            return Err("experience history full; explicitly forget an entry".into());
        }
        if !entry.fresh(self) {
            return Err("workspace evidence changed before import".into());
        }
        let report = entry.report();
        history.records.push(entry);
        write(&d, &history)?;
        Ok(json!({"imported":true,"experience":report}))
    }
    pub fn brain_experiences(&self, limit: usize) -> Result<Value, String> {
        if !(1..=LIMIT).contains(&limit) {
            return Err("experience limit must be 1-32".into());
        }
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let history = read(&d)?;
        let own = scope(self);
        let mut items = Vec::new();
        let mut stale = 0;
        let mut count = 0;
        for e in history.records.iter().rev().filter(|e| e.scope == own) {
            if e.fresh(self) {
                count += 1;
                if items.len() < limit {
                    items.push(e.report());
                }
            } else {
                stale += 1;
            }
        }
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        Ok(
            json!({"workspaceId":self.workspace_id,"items":items,"revalidatedCount":count,"staleCount":stale,
            "complete":false,"coverage":"local_historical_agent_experience","currentTreeVerified":false}),
        )
    }
    pub fn brain_recheck_experience(
        &self,
        id: &str,
        trusted: bool,
        confirmed_stopped: bool,
    ) -> Result<Value, String> {
        if !trusted || !confirmed_stopped || !hex_id(id, 64) {
            return Err("exact experience ID, trusted-project consent and previous-processes-stopped confirmation required".into());
        }
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        // Do not start another process while a prior durable run is unresolved.
        if read_agent(&d)?.is_some_and(|s| s.phase == Phase::Running) {
            return Err("interrupted agent checkpoint requires manual inspection and clear".into());
        }
        if super::super::read(&d)?.is_some_and(|s| s.phase == super::super::Phase::Running) {
            return Err(
                "interrupted verification checkpoint requires manual inspection and clear".into(),
            );
        }
        let history = read(&d)?;
        let entry = history
            .records
            .iter()
            .find(|e| e.scope == scope(self) && e.id == id)
            .ok_or("experience not found in current grant")?;
        if !entry.fresh(self) {
            return Err("experience evidence stale; no execution".into());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "verification runtime unavailable")?;
        let result = runtime.block_on(run_process(
            command_for(self, Profile::Test),
            "cargo-test",
            CHECK_TIMEOUT,
            || current_grant(self),
        ))?;
        if !entry.fresh(self) {
            return Err("experience evidence changed during check".into());
        }
        let matches = if entry.outcome.expected_success() {
            result.success
        } else {
            !result.success
                && result.termination == "exited"
                && result.exit_code.is_some_and(|c| c != 0)
        };
        Ok(
            json!({"experienceId":entry.id,"historicalOutcome":entry.outcome.name(),"checkPassed":result.success,
            "matchesHistoricalExitOutcome":matches,"exitCode":result.exit_code,
            "code":if result.success{"passed"}else{cargo_failure(result.termination)},
            "profile":"cargo-test","taskVerified":false,"securityVerified":false,"fullRegressionVerified":false,
            "mutationReplayed":false,"persistent":false,"sandboxed":false}),
        )
    }
    pub fn brain_forget_experience(&self, id: &str) -> Result<bool, String> {
        if !hex_id(id, 64) {
            return Err("invalid experience ID".into());
        }
        let d = reader_dir(self)?;
        let _guard = lock(&d)?;
        let mut history = read(&d)?;
        let n = history.records.len();
        let own = scope(self);
        history.records.retain(|e| e.scope != own || e.id != id);
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        if n == history.records.len() {
            return Ok(false);
        }
        write(&d, &history)?;
        Ok(true)
    }
}
pub fn clear_experiences(registry: &Registry) -> Result<bool, String> {
    let d = dir(registry.state_dir())?;
    let _guard = lock(&d)?;
    if existing_at(&d, FILE)?.is_none() {
        return Ok(false);
    }
    fs::remove_file(d.join(FILE)).map_err(|_| "experience removal failed")?;
    File::open(&d)
        .and_then(|f| f.sync_all())
        .map_err(|_| "experience directory sync failed")?;
    Ok(true)
}
