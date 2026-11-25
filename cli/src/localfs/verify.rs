//! Explicit local trusted-project verification profiles. Not a shell, remote
//! execution API, arbitrary command runner, or OS sandbox.
use super::LocalReader;
use crate::workspace::Registry;
use serde::Serialize;
use std::{
    collections::HashSet,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    task::JoinHandle,
};

mod checkpoint;
pub use checkpoint::{clear_agent_checkpoint, clear_checkpoint, clear_experiences};

const OUTPUT_CAP: usize = 64 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Profile {
    Fmt,
    Check,
    Test,
    Clippy,
}
impl Profile {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "cargo-fmt" => Some(Self::Fmt),
            "cargo-check" => Some(Self::Check),
            "cargo-test" => Some(Self::Test),
            "cargo-clippy" => Some(Self::Clippy),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Fmt => "cargo-fmt",
            Self::Check => "cargo-check",
            Self::Test => "cargo-test",
            Self::Clippy => "cargo-clippy",
        }
    }
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Fmt => &["fmt", "--all", "--", "--check"],
            Self::Check => &[
                "check",
                "--workspace",
                "--all-targets",
                "--locked",
                "--offline",
            ],
            Self::Test => &["test", "--workspace", "--locked", "--offline"],
            Self::Clippy => &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--offline",
                "--",
                "-D",
                "warnings",
            ],
        }
    }
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Capture {
    text: String,
    truncated: bool,
    complete: bool,
}
async fn drain(mut pipe: impl AsyncRead + Unpin) -> Capture {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    let complete = loop {
        match pipe.read(&mut buf).await {
            Ok(0) => break true,
            Ok(n) => {
                let count = n.min(OUTPUT_CAP.saturating_sub(bytes.len()));
                bytes.extend_from_slice(&buf[..count]);
                truncated |= count < n;
            }
            Err(_) => break false,
        }
    };
    Capture {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        truncated,
        complete,
    }
}
async fn finish_capture(mut task: JoinHandle<Capture>) -> Capture {
    match tokio::time::timeout(Duration::from_millis(750), &mut task).await {
        Ok(Ok(value)) => value,
        _ => {
            task.abort();
            Capture {
                text: String::new(),
                truncated: true,
                complete: false,
            }
        }
    }
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckResult {
    profile: String,
    success: bool,
    exit_code: Option<i32>,
    termination: &'static str,
    duration_ms: u64,
    stdout: Capture,
    stderr: Capture,
}
fn current_grant(reader: &LocalReader) -> bool {
    LocalReader::from_registry(
        &Registry::new(&reader.index_state_dir),
        &reader.workspace_id,
    )
    .is_ok_and(|r| r.root == reader.root && r.grant_at == reader.grant_at)
}
async fn terminate(child: &mut Child, pid: Option<u32>) {
    if let Some(group) = pid
        .and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        // The group is created by this runner, never supplied by the caller.
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill().await;
}
async fn run_process(
    mut command: Command,
    profile: &str,
    deadline: Duration,
    authorized: impl Fn() -> bool,
) -> Result<CheckResult, String> {
    if !authorized() {
        return Err("workspace grant changed before check".into());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let start = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|_| "trusted verification toolchain could not start")?;
    let pid = child.id();
    let output = tokio::spawn(drain(child.stdout.take().expect("piped stdout")));
    let errors = tokio::spawn(drain(child.stderr.take().expect("piped stderr")));
    let timer = tokio::time::sleep(deadline);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(timer, interrupt);
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut termination, exit_code, mut success) = loop {
        tokio::select! {
            result=child.wait()=>{
                match result {
                    Ok(status)=>break ("exited",status.code(),status.success()),
                    Err(_)=>{terminate(&mut child,pid).await;break ("wait_error",None,false);}
                }
            }
            _=&mut timer=>{terminate(&mut child,pid).await;break ("timeout",None,false);}
            _=&mut interrupt=>{terminate(&mut child,pid).await;break ("interrupted",None,false);}
            _=tick.tick()=>{
                if !authorized(){terminate(&mut child,pid).await;break ("grant_revoked",None,false);}
            }
        }
    };
    let (stdout, stderr) = tokio::join!(finish_capture(output), finish_capture(errors));
    if !authorized() {
        termination = "grant_revoked";
        success = false;
    }
    if !stdout.complete || !stderr.complete {
        if success {
            termination = "capture_incomplete";
        }
        success = false;
    }
    Ok(CheckResult {
        profile: profile.into(),
        success,
        exit_code,
        termination,
        duration_ms: start.elapsed().as_millis() as u64,
        stdout,
        stderr,
    })
}
fn parse_profiles(names: &[String]) -> Result<Vec<Profile>, String> {
    if names.is_empty() || names.len() > 4 {
        return Err("choose 1-4 distinct verification profiles".into());
    }
    let mut seen = HashSet::new();
    names
        .iter()
        .map(|name| {
            let p = Profile::parse(name).ok_or("unsupported verification profile")?;
            if !seen.insert(p) {
                return Err("duplicate verification profile".into());
            }
            Ok(p)
        })
        .collect()
}
fn command_for(reader: &LocalReader, profile: Profile) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(&reader.root)
        .args(profile.args())
        .env_clear();
    // Use the installed user toolchain, not model-supplied executables or env.
    for key in [
        "PATH",
        "HOME",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "SYSTEMROOT",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TERM_COLOR", "never");
    command
}
impl LocalReader {
    /// Runs explicitly selected fixed profiles sequentially, stopping on first
    /// failure. Cargo tests/build scripts/config execute project code under
    /// the local user account; only invoke for a trusted project.
    pub fn run_verification(
        &self,
        names: &[String],
        trusted: bool,
    ) -> Result<serde_json::Value, String> {
        if !trusted {
            return Err("verification requires explicit --trusted-project consent; Cargo can execute project code".into());
        }
        let profiles = parse_profiles(names)?;
        if !current_grant(self) {
            return Err("workspace grant changed".into());
        }
        let manifest = self
            .info("Cargo.toml")
            .map_err(|_| "root Cargo.toml unavailable")?;
        if !manifest.is_file || manifest.hash.is_none() {
            return Err("root Cargo.toml must be a bounded regular file".into());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "verification runtime unavailable")?;
        let mut results = Vec::new();
        runtime.block_on(async {
            for profile in &profiles {
                let result = run_process(
                    command_for(self, *profile),
                    profile.name(),
                    CHECK_TIMEOUT,
                    || current_grant(self),
                )
                .await?;
                let ok = result.success;
                results.push(result);
                if !ok {
                    break;
                }
            }
            Ok::<(), String>(())
        })?;
        let after = self.info("Cargo.toml").ok().and_then(|m| m.hash);
        let manifest_unchanged = after.is_some() && after == manifest.hash;
        let passed = results.iter().filter(|r| r.success).count();
        let all_passed = results.len() == profiles.len()
            && passed == profiles.len()
            && manifest_unchanged
            && current_grant(self);
        Ok(
            serde_json::json!({"workspaceId":self.workspace_id,"requiredChecks":profiles.len(),"passedChecks":passed,
            "checks":results,"allChecksPassed":all_passed,"manifestUnchanged":manifest_unchanged,
            "taskVerified":false,"securityVerified":false,"scope":"explicit_local_cargo_profiles",
            "sandboxed":false,"hostExecution":true,"persistent":false}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_are_fixed_distinct_and_require_known_names() {
        assert!(parse_profiles(&["cargo-test".into(), "cargo-fmt".into()]).is_ok());
        assert!(parse_profiles(&["cargo-test".into(), "cargo-test".into()]).is_err());
        assert!(parse_profiles(&["sh".into()]).is_err());
        assert!(parse_profiles(&[]).is_err());
    }
    #[tokio::test]
    async fn real_process_exit_and_timeout() {
        let failed = run_process(
            Command::new("false"),
            "fixture",
            Duration::from_secs(2),
            || true,
        )
        .await
        .unwrap();
        assert!(!failed.success);
        assert_eq!(failed.exit_code, Some(1));
        let mut sleep = Command::new("sleep");
        sleep.arg("5");
        let result = run_process(sleep, "fixture", Duration::from_millis(80), || true)
            .await
            .unwrap();
        assert_eq!(result.termination, "timeout");
        assert!(!result.success);
        assert!(result.duration_ms < 2000);
    }
    #[tokio::test]
    async fn noisy_process_output_is_bounded() {
        let result = run_process(
            Command::new("yes"),
            "fixture",
            Duration::from_millis(100),
            || true,
        )
        .await
        .unwrap();
        assert_eq!(result.termination, "timeout");
        assert!(result.stdout.truncated);
        assert!(result.stdout.text.len() <= OUTPUT_CAP);
    }
}
