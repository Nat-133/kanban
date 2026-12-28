//! The re-exec preflight, run against the real kanban binary.

use kanban::cli::daemon_args;
use kanban::exe::preflight;
use std::path::Path;

const KANBAN: &str = env!("CARGO_BIN_EXE_kanban");

#[test]
fn preflight_accepts_the_daemon_argv() {
    let args = daemon_args(Path::new("/nonexistent/.kanban"), "127.0.0.1:7777".parse().unwrap());
    preflight(Path::new(KANBAN), &args).unwrap();
    assert!(!Path::new("/nonexistent/.kanban").exists(), "a preflight must have no side effects");
}

#[test]
fn preflight_rejects_an_argv_the_binary_does_not_accept() {
    let bad = ["--root", "/nonexistent", "daemon", "--bogus", "1"].map(Into::into);
    let err = preflight(Path::new(KANBAN), &bad).unwrap_err();
    assert!(err.contains("rejected the daemon's arguments"), "{err}");
    assert!(err.contains("--bogus"), "names what was wrong: {err}");
}

#[test]
fn preflight_reports_a_binary_that_cannot_run() {
    let err = preflight(Path::new("/nonexistent/kanban"), &[]).unwrap_err();
    assert!(err.contains("could not be run"), "{err}");
}
