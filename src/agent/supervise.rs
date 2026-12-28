//! Supervising an agent and reporting its own state.
//!
//! The controller cannot read agent-local detail once an agent runs off this
//! machine, so the agent reports upward instead: this module owns the write to
//! `state.yaml`, and the controller only ever consumes it.

use crate::agent::registry::Status;
use crate::controller::store;
use crate::model::{TaskId, WorkerEvent};
use std::path::Path;

/// How often to re-read the registry. Fast enough that a card's icon tracks the
/// pane, cheap enough to be irrelevant: one small file read.
const POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// How often to beat. Well inside the controller's staleness threshold, so a
/// loaded machine missing a beat or two doesn't read as a dead agent.
const BEAT: std::time::Duration = std::time::Duration::from_secs(5);

/// Map the child's exit to a terminal event. `None` = killed by a signal.
pub fn terminal_kind(code: Option<i32>) -> crate::model::WorkerEventKind {
    use crate::model::WorkerEventKind as K;
    match code {
        Some(0) => K::Completed,
        Some(_) => K::Failed,
        None => K::Interrupted,
    }
}

/// Point every temp dir the agent could use into its own `work/scratch`.
///
/// `TMPDIR` covers the tools it runs (cargo, mktemp, compilers); `CLAUDE_CODE_TMPDIR`
/// moves Claude Code's own temp dir, session scratchpad included. Left to
/// default, both land in `/tmp` — a tmpfs on many machines, so a build there is
/// held in RAM and never freed, and it is invisible to the board. Here it is on
/// the workspace's disk, survives a `--resume`, and goes when the card is archived.
pub fn scratch_env(root: &Path, id: TaskId) -> anyhow::Result<[(&'static str, std::path::PathBuf); 2]> {
    let scratch = store::session_dir(root, id).join("work/scratch");
    std::fs::create_dir_all(&scratch)?;
    // Absolute: the agent's cwd is work/, not wherever the supervisor started.
    let scratch = std::fs::canonicalize(&scratch)?;
    Ok([("TMPDIR", scratch.clone()), ("CLAUDE_CODE_TMPDIR", scratch)])
}

/// Where the agent finds its supervisor's socket, and which session it is in.
/// The socket path is always set, even when it failed to open: the CLI then
/// reports that the socket is missing and points at the supervisor log, rather
/// than claiming the agent is not under a supervisor at all.
pub fn channel_env(root: &Path, id: TaskId) -> [(&'static str, std::ffi::OsString); 2] {
    let sock = crate::agent::channel::socket_path(root, id);
    let sock = std::path::absolute(&sock).unwrap_or(sock);
    [
        (crate::agent::channel::SOCK_ENV, sock.into_os_string()),
        (crate::agent::channel::SESSION_ENV, id.to_string().into()),
    ]
}

/// Run `command` as a child, reporting its state until it exits. Returns the
/// code this process should exit with, so the supervisor stays transparent.
///
/// stdio is inherited and the child stays in our process group, so the pane
/// behaves exactly as it did when tmux ran the agent directly: resize, Ctrl-C
/// and job control all reach the child without us forwarding anything.
pub fn run(root: &Path, id: TaskId, command: &[String]) -> anyhow::Result<i32> {
    let (exe, args) =
        command.split_first().ok_or_else(|| anyhow::anyhow!("empty agent command"))?;
    // Beat before spawning: from here on, no heartbeat means no agent.
    store::write_heartbeat(root, id, time::OffsetDateTime::now_utc())?;
    // The agent's channel to its task documents (`kanban description|notes`).
    // Opened before the agent so it is there from the agent's first command; a
    // failure is logged for the CLI to point at, and never stops the agent.
    let channel = std::sync::Arc::new(crate::agent::channel::Channel::new(
        root,
        id,
        crate::agent::channel::http_daemon(root.to_path_buf()),
    ));
    let listening = channel.listen();
    let mut child = std::process::Command::new(exe)
        .args(args)
        .envs(scratch_env(root, id)?)
        .envs(channel_env(root, id))
        .spawn()?;
    let pid = child.id() as i32;
    channel.set_agent_pid(pid);

    let dir = crate::agent::registry::registry_dir();
    if dir.is_none() {
        tracing::warn!("no claude session registry path; live state will not update");
    }
    let mut last_beat = std::time::Instant::now();
    let mut have_session_id = false;

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some(dir) = &dir {
            let record = crate::agent::registry::read(dir, pid);
            if report(root, id, record.as_ref().and_then(|r| r.status))? {
                crate::controller::server::poke_blocking(root, id);
            }
            if !have_session_id {
                if let Some(sid) = record.and_then(|r| r.session_id) {
                    have_session_id = record_session_id(root, id, &sid).is_ok();
                }
            }
        }
        if last_beat.elapsed() >= BEAT {
            let _ = store::write_heartbeat(root, id, time::OffsetDateTime::now_utc());
            last_beat = std::time::Instant::now();
        }
        std::thread::sleep(POLL);
    };

    let code = status.code();
    store::save_state(
        root,
        id,
        &WorkerEvent {
            kind: terminal_kind(code),
            source: "claude-agents".to_string(),
            observed_at: time::OffsetDateTime::now_utc(),
            payload_ref: None,
        },
    )?;
    // Drop the beat so a supervisor that exits cleanly isn't later reported dead
    // by a stale one.
    let _ = std::fs::remove_file(store::heartbeat_path(root, id));
    // Nothing answers on the socket any more: remove it, so a later CLI call
    // reports "no supervisor" rather than "connection refused".
    if let Some(sock) = listening {
        let _ = std::fs::remove_file(sock);
    }
    crate::controller::server::poke_blocking(root, id);

    use std::os::unix::process::ExitStatusExt as _;
    Ok(code.unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Persist the agent's own session id, which every later resume needs. Comes
/// from the registry, so no hook has to report it.
fn record_session_id(root: &Path, id: TaskId, session_id: &str) -> anyhow::Result<()> {
    let Some(mut session) = store::load_session(root, id)? else {
        anyhow::bail!("no session record for {id}");
    };
    if session.status.session_id.as_deref() != Some(session_id) {
        session.status.session_id = Some(session_id.to_string());
        store::save_session(root, &session)?;
    }
    Ok(())
}

/// Write this session's state if the status actually changed. Returns true when
/// it did, so the caller knows whether to ring the controller's doorbell.
///
/// `None` means the registry had no usable opinion, and the last state stands
/// rather than being replaced by a guess.
pub fn report(root: &Path, id: TaskId, status: Option<Status>) -> anyhow::Result<bool> {
    let Some(status) = status else { return Ok(false) };
    let kind = status.event_kind();
    if store::load_state(root, id)?.is_some_and(|prev| prev.kind == kind) {
        return Ok(false);
    }
    store::save_state(
        root,
        id,
        &WorkerEvent {
            kind,
            source: "claude-agents".to_string(),
            observed_at: time::OffsetDateTime::now_utc(),
            payload_ref: None,
        },
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::store;
    use crate::model::{TaskId, WorkerEventKind};

    fn workspace() -> (tempfile::TempDir, std::path::PathBuf, TaskId) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(
            &root,
            crate::model::proto::Intent::CreateTask {
                text: "A".into(),
                column: "todo".parse().unwrap(),
            },
        )
        .unwrap();
        (d, root, TaskId::new(1))
    }

    #[test]
    fn scratch_env_points_both_temp_dirs_into_the_sandbox() {
        let (_d, root, id) = workspace();
        let env = scratch_env(&root, id).unwrap();
        let want = std::fs::canonicalize(root.join("sessions/task-0001/work/scratch")).unwrap();
        assert_eq!(env, [("TMPDIR", want.clone()), ("CLAUDE_CODE_TMPDIR", want)]);
    }

    #[test]
    fn channel_env_names_an_absolute_socket_and_the_session() {
        let (_d, root, id) = workspace();
        let [(k1, sock), (k2, session)] = channel_env(&root, id);
        assert_eq!((k1, k2), ("KANBAN_AGENT_SOCK", "KANBAN_SESSION"));
        let sock = std::path::PathBuf::from(sock);
        assert!(sock.is_absolute() && sock.ends_with("sessions/task-0001/agent.sock"), "{sock:?}");
        assert_eq!(session, "task-0001");
    }

    #[test]
    fn a_new_status_is_written() {
        let (_d, root, id) = workspace();
        assert!(report(&root, id, Some(Status::Busy)).unwrap());
        assert_eq!(
            store::load_state(&root, id).unwrap().unwrap().kind,
            WorkerEventKind::Working
        );
    }

    #[test]
    fn an_unchanged_status_is_not_rewritten() {
        // Polling twice a second must not churn the file or wake every TUI.
        let (_d, root, id) = workspace();
        assert!(report(&root, id, Some(Status::Busy)).unwrap());
        assert!(!report(&root, id, Some(Status::Busy)).unwrap());
    }

    #[test]
    fn no_opinion_leaves_the_last_state_alone() {
        let (_d, root, id) = workspace();
        report(&root, id, Some(Status::Busy)).unwrap();
        assert!(!report(&root, id, None).unwrap());
        assert_eq!(
            store::load_state(&root, id).unwrap().unwrap().kind,
            WorkerEventKind::Working
        );
    }

    #[test]
    fn exit_status_decides_the_terminal_state() {
        use crate::model::WorkerEventKind as K;
        // A clean exit is the human quitting deliberately: the work is finished.
        assert_eq!(terminal_kind(Some(0)), K::Completed);
        // Anything else — a crash, a kill, a torn-down pane — is unfinished work
        // and must never advance a card to done.
        assert_eq!(terminal_kind(Some(1)), K::Failed);
        assert_eq!(terminal_kind(None), K::Interrupted);
    }

    #[test]
    fn the_event_names_the_reporter() {
        let (_d, root, id) = workspace();
        report(&root, id, Some(Status::Idle)).unwrap();
        assert_eq!(store::load_state(&root, id).unwrap().unwrap().source, "claude-agents");
    }
}
