//! Retry only a positively classified transient read error. No process
//! execution, timeout, failed assertion, or unknown failure is auto-retried.
use super::{LocalReader, current_grant};
use crate::localfs::{
    LocalReadError, MAX_HASH_BYTES, bounded_bytes, open_beneath, validated_segments,
};
use sha2::{Digest, Sha256};
use std::{io::ErrorKind, os::unix::fs::MetadataExt, time::Duration};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadOutcome {
    Hash(String),
    Transient,
    Unavailable,
    GrantChanged,
}
fn io_outcome(kind: ErrorKind) -> ReadOutcome {
    match kind {
        ErrorKind::Interrupted | ErrorKind::WouldBlock => ReadOutcome::Transient,
        _ => ReadOutcome::Unavailable,
    }
}
fn read_error(error: LocalReadError) -> ReadOutcome {
    match error {
        LocalReadError::Io(e) => io_outcome(e.kind()),
        _ => ReadOutcome::Unavailable,
    }
}
pub(super) fn file_hash(r: &LocalReader, path: &str) -> ReadOutcome {
    let parts = match validated_segments(path) {
        Ok(p) => p,
        Err(_) => return ReadOutcome::Unavailable,
    };
    let f = match open_beneath(&r.root, &parts) {
        Ok(f) => f,
        Err(e) => return read_error(e),
    };
    let m = match f.metadata() {
        Ok(m) => m,
        Err(e) => return io_outcome(e.kind()),
    };
    if !m.is_file() || m.nlink() != 1 {
        return ReadOutcome::Unavailable;
    }
    match bounded_bytes(f, m.len(), MAX_HASH_BYTES) {
        Ok(bytes) => ReadOutcome::Hash(hex::encode(Sha256::digest(bytes))),
        Err(e) => read_error(e),
    }
}
fn retry_read(
    limit: u8,
    mut authorized: impl FnMut() -> bool,
    mut read: impl FnMut() -> ReadOutcome,
    mut delay: impl FnMut(u8),
) -> (ReadOutcome, u8) {
    let mut retries = 0;
    loop {
        if !authorized() {
            return (ReadOutcome::GrantChanged, retries);
        }
        let outcome = read();
        if !authorized() {
            return (ReadOutcome::GrantChanged, retries);
        }
        if outcome != ReadOutcome::Transient || retries >= limit.min(2) {
            return (outcome, retries);
        }
        delay(retries + 1);
        if !authorized() {
            return (ReadOutcome::GrantChanged, retries);
        }
        retries += 1;
    }
}
pub(super) fn read_with_recovery(r: &LocalReader, path: &str, limit: u8) -> (ReadOutcome, u8) {
    retry_read(
        limit,
        || current_grant(r),
        || file_hash(r, path),
        |n| std::thread::sleep(Duration::from_millis(50 * u64::from(n))),
    )
}
pub(super) fn cargo_failure(termination: &str) -> &'static str {
    match termination {
        "timeout" => "check_timeout",
        "interrupted" => "check_interrupted",
        "grant_revoked" => "grant_changed",
        "wait_error" => "check_wait_error",
        "capture_incomplete" => "check_capture_incomplete",
        "exited" => "check_failed",
        _ => "unavailable",
    }
}
pub(super) fn recommendation(code: &str) -> &'static str {
    match code {
        "mismatch" | "manifest_changed" => "inspect_source_or_revision_before_retry",
        "grant_changed" => "stop_and_reauthorize_if_intended",
        "check_timeout" | "check_interrupted" | "check_wait_error" | "check_capture_incomplete" => {
            "confirm_previous_processes_stopped_before_manual_retry"
        }
        "check_failed" => "inspect_and_fix_failed_check_before_manual_retry",
        "transient_read_exhausted" => "inspect_local_filesystem_before_manual_retry",
        _ => "inspect_unavailable_resource_before_manual_retry",
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    #[test]
    fn only_transient_read_retries_and_budget_is_bounded() {
        let calls = Cell::new(0);
        let (value, n) = retry_read(
            2,
            || true,
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    ReadOutcome::Transient
                } else {
                    ReadOutcome::Hash("ok".into())
                }
            },
            |_| {},
        );
        assert_eq!(value, ReadOutcome::Hash("ok".into()));
        assert_eq!(n, 1);
        assert_eq!(calls.get(), 2);
        calls.set(0);
        let (value, n) = retry_read(
            255,
            || true,
            || {
                calls.set(calls.get() + 1);
                ReadOutcome::Transient
            },
            |_| {},
        );
        assert_eq!(value, ReadOutcome::Transient);
        assert_eq!(n, 2);
        assert_eq!(calls.get(), 3);
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::Other,
        ] {
            let (value, n) = retry_read(
                2,
                || true,
                || io_outcome(kind),
                |_| panic!("non-transient must not retry"),
            );
            assert_eq!(value, ReadOutcome::Unavailable);
            assert_eq!(n, 0);
        }
        assert_eq!(io_outcome(ErrorKind::Interrupted), ReadOutcome::Transient);
        assert_eq!(io_outcome(ErrorKind::WouldBlock), ReadOutcome::Transient);
    }
    #[test]
    fn revocation_during_delay_stops_before_second_read() {
        let allowed = Cell::new(true);
        let calls = Cell::new(0);
        let (value, n) = retry_read(
            2,
            || allowed.get(),
            || {
                calls.set(calls.get() + 1);
                ReadOutcome::Transient
            },
            |_| allowed.set(false),
        );
        assert_eq!(value, ReadOutcome::GrantChanged);
        assert_eq!(n, 0);
        assert_eq!(calls.get(), 1);
    }
    #[test]
    fn cargo_failures_are_distinct_and_require_manual_recovery() {
        for (termination, expected) in [
            ("timeout", "check_timeout"),
            ("interrupted", "check_interrupted"),
            ("wait_error", "check_wait_error"),
            ("capture_incomplete", "check_capture_incomplete"),
            ("grant_revoked", "grant_changed"),
            ("exited", "check_failed"),
        ] {
            assert_eq!(cargo_failure(termination), expected);
            assert!(!recommendation(expected).is_empty());
        }
    }
}
