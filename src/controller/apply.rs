// intent application — Task 4

use crate::controller::activity;
use crate::controller::handoff;
use crate::controller::store;
use crate::controller::tmux::{self, Multiplexer, Teardown};
use crate::model::terminal::{SessionName, WindowTarget};
use crate::model::proto::{DocKind, Intent, Response};
use crate::model::*;
use std::path::Path;

/// Apply an intent against the workspace at `root`.
///
/// Domain-level problems (unknown column, missing task, validation failures)
/// are returned as `Ok(Response::Error { .. })` so the daemon always replies.
/// Genuine I/O failures propagate as `Err` via `?`.
pub fn apply(root: &Path, intent: Intent) -> anyhow::Result<Response> {
    apply_with(root, intent, &tmux::Tmux::default())
}

/// [`apply`] against a given multiplexer, so tests never touch a real tmux.
pub fn apply_with(root: &Path, intent: Intent, mux: &dyn Multiplexer) -> anyhow::Result<Response> {
    match intent {
        Intent::InitWorkspace => {
            store::init_workspace(root)?;
            Ok(Response::Ok { task: None })
        }
        Intent::GetBoard => {
            let board = store::load_board_checked(root)?;
            let tasks: Vec<_> = store::load_all_tasks(root)?
                .into_iter()
                .filter(|t| !t.status.archived)
                .collect();
            // Load each live task's long-form description alongside it, so the
            // TUI can render full detail without a filesystem round-trip.
            let mut descriptions = std::collections::BTreeMap::new();
            for t in &tasks {
                if let Ok(id) = t.metadata.name.parse::<TaskId>() {
                    if let Some(text) = store::load_description(root, id, &t.spec.description_ref)? {
                        descriptions.insert(id, text);
                    }
                }
            }
            let mut sessions = Vec::new();
            for s in store::load_all_sessions(root)? {
                let phase = crate::controller::events::session_phase(root, s.spec.task_ref)?;
                sessions.push(crate::model::proto::SessionView { task: s.spec.task_ref, phase });
            }
            Ok(Response::Snapshot { board, tasks, sessions, descriptions, daemon: None })
        }
        Intent::CreateTask { text, column } => create_task(root, text, column),
        Intent::EditTask { task, text } => edit_task(root, task, text),
        Intent::EditDescription { task, base, description } => edit_description(root, task, base, description),
        Intent::MoveCard { task, to_column, position } => move_card(root, task, to_column, position),
        Intent::ReorderCard { task, position } => reorder_card(root, task, position),
        Intent::ArchiveTask { task } => archive(root, task, mux),
        Intent::Rehandoff { task } => converge(root, task, None, mux, true),
        Intent::OpenTerminal { task } => open_terminal(root, task, mux),
        Intent::CompleteTask { task } => complete_task(root, task, mux),
        Intent::SetProfile { task, profile } => set_profile(root, task, profile),
        Intent::GetDoc { task, doc } => get_doc(root, task, doc),
        Intent::EditNotes { task, base, notes } => edit_doc(root, task, DocKind::Notes, base, notes),
        Intent::Handoff { task, worker } => converge(root, task, Some(&worker), mux, false),
    }
}

/// Split a combined task-text box into `(title, summary)` using the git
/// commit-message convention: the first line is the title, everything after the
/// first blank line is the summary. Lenient: the title is trimmed, and the
/// summary is whatever follows the first newline, trimmed (so the blank
/// separator line is consumed while internal body blank lines survive).
fn parse_title_summary(text: &str) -> (String, String) {
    match text.split_once('\n') {
        Some((title, rest)) => (title.trim().to_string(), rest.trim().to_string()),
        None => (text.trim().to_string(), String::new()),
    }
}

/// Remove `id` from every column's card list, keeping the board duplicate-free.
fn remove_card(raw: &mut RawBoard, id: TaskId) {
    for v in raw.spec.cards.values_mut() {
        v.retain(|t| *t != id);
    }
}

fn create_task(root: &Path, text: String, column: ColumnId) -> anyhow::Result<Response> {
    let mut raw: RawBoard = store::load_board_checked(root)?.into();
    if !raw.spec.columns.iter().any(|c| c.id == column) {
        return Ok(Response::Error { message: format!("unknown column: {column}") });
    }
    let (title, summary) = parse_title_summary(&text);
    let id = store::next_task_id(root)?;
    let task = Task {
        api_version: ApiVersion::V1Alpha1,
        kind: TaskKind::Task,
        metadata: Metadata { name: id.to_string(), creation_timestamp: None, labels: Default::default() },
        spec: TaskSpec {
            title,
            summary,
            color: None,
            description_ref: "description.md".into(),
            notes_ref: "notes.md".into(),
            acceptance_criteria: vec![],
            repo: None,
            jira: Default::default(),
            context: Default::default(),
            profile: None,
        },
        status: Default::default(),
    };
    store::save_task(root, &task)?;
    // NB: no description file is seeded here — the long-form description is
    // authored during the scoping handoff (see handoff::prepare_session).
    raw.spec.cards.entry(column).or_default().push(id);
    let board = match Board::try_from(raw) {
        Ok(b) => b,
        Err(e) => return Ok(Response::Error { message: e.to_string() }),
    };
    store::save_board(root, &board)?;
    Ok(Response::Ok { task: Some(id) })
}

fn edit_task(root: &Path, task_id: TaskId, text: String) -> anyhow::Result<Response> {
    if !store::task_dir(root, task_id).exists() {
        return Ok(Response::Error { message: format!("task not found: {task_id}") });
    }
    let (title, summary) = parse_title_summary(&text);
    let mut task = store::load_task(root, task_id)?;
    task.spec.title = title;
    task.spec.summary = summary;
    store::save_task(root, &task)?;
    Ok(Response::Ok { task: Some(task_id) })
}

/// Replace a task's long-form description, guarded by an optimistic-concurrency
/// check. `base` is what the caller last saw; if the on-disk content diverged
/// (a worker or external editor wrote it meanwhile), reject with the current
/// content rather than clobbering it. Content flows through the intent so the
/// client never needs the workspace path.
fn edit_description(root: &Path, task_id: TaskId, base: Option<String>, description: String) -> anyhow::Result<Response> {
    edit_doc(root, task_id, DocKind::Description, base, description)
}

/// Where a task keeps document `doc`, relative to its task dir.
fn doc_ref(task: &Task, doc: DocKind) -> &str {
    match doc {
        DocKind::Description => &task.spec.description_ref,
        DocKind::Notes => &task.spec.notes_ref,
    }
}

/// Replace any task document under the same conflict check as the description.
fn edit_doc(root: &Path, task_id: TaskId, doc: DocKind, base: Option<String>, content: String) -> anyhow::Result<Response> {
    if !store::task_dir(root, task_id).exists() {
        return Ok(Response::Error { message: format!("task not found: {task_id}") });
    }
    let task = store::load_task(root, task_id)?;
    let current = store::load_doc(root, task_id, doc_ref(&task, doc))?;
    if current != base {
        return Ok(Response::Conflict { current });
    }
    store::atomic_write(&store::task_dir(root, task_id).join(doc_ref(&task, doc)), &content)?;
    Ok(Response::Ok { task: Some(task_id) })
}

fn get_doc(root: &Path, task_id: TaskId, doc: DocKind) -> anyhow::Result<Response> {
    if !store::task_dir(root, task_id).exists() {
        return Ok(Response::Error { message: format!("task not found: {task_id}") });
    }
    let task = store::load_task(root, task_id)?;
    Ok(Response::Doc { content: store::load_doc(root, task_id, doc_ref(&task, doc))? })
}

fn move_card(root: &Path, task_id: TaskId, to_column: ColumnId, position: Option<usize>) -> anyhow::Result<Response> {
    let mut raw: RawBoard = store::load_board_checked(root)?.into();
    if !raw.spec.columns.iter().any(|c| c.id == to_column) {
        return Ok(Response::Error { message: format!("unknown column: {to_column}") });
    }
    remove_card(&mut raw, task_id);
    let list = raw.spec.cards.entry(to_column).or_default();
    match position {
        Some(pos) => {
            let idx = pos.min(list.len());
            list.insert(idx, task_id);
        }
        None => list.push(task_id),
    }
    let board = match Board::try_from(raw) {
        Ok(b) => b,
        Err(e) => return Ok(Response::Error { message: e.to_string() }),
    };
    store::save_board(root, &board)?;
    Ok(Response::Ok { task: Some(task_id) })
}

fn reorder_card(root: &Path, task_id: TaskId, position: usize) -> anyhow::Result<Response> {
    let mut raw: RawBoard = store::load_board_checked(root)?.into();
    let Some(column) = raw
        .spec
        .cards
        .iter()
        .find(|(_, tasks)| tasks.contains(&task_id))
        .map(|(c, _)| c.clone())
    else {
        return Ok(Response::Error { message: format!("card not on board: {task_id}") });
    };
    remove_card(&mut raw, task_id);
    let list = raw.spec.cards.entry(column).or_default();
    let idx = position.min(list.len());
    list.insert(idx, task_id);
    let board = match Board::try_from(raw) {
        Ok(b) => b,
        Err(e) => return Ok(Response::Error { message: e.to_string() }),
    };
    store::save_board(root, &board)?;
    Ok(Response::Ok { task: Some(task_id) })
}

/// What a relaunched worker is doing the moment it comes back. A resumed
/// transcript gets no prompt with it, so the agent sits at its prompt waiting for
/// the human; a from-scratch launch is seeded with the handoff and starts working.
fn relaunch_kind(resumed: bool) -> WorkerEventKind {
    if resumed {
        WorkerEventKind::HumanInputRequired(Notification::IdlePrompt)
    } else {
        WorkerEventKind::Started
    }
}

/// Point a launch command at an existing Claude transcript.
///
/// A worker whose configured args already carry a `--resume` gets its value
/// overwritten rather than a second flag appended, so the agent is never handed
/// two transcripts to choose between. `get_mut` rather than indexing: a trailing
/// `--resume` with no value must not panic the daemon.
fn continue_transcript(command: &mut Vec<String>, session_id: String) {
    // The seed prompt exists to get a fresh session reading its handoff. A resumed
    // conversation already holds it, so re-sending would replay the whole opening
    // turn instead of just picking up where the agent left off.
    command.retain(|a| !a.starts_with(handoff::INITIAL_PROMPT_PREFIX));
    match command.iter().position(|a| a == "--resume") {
        Some(at) => match command.get_mut(at + 1) {
            Some(slot) => *slot = session_id,
            None => command.push(session_id),
        },
        // Right after the worker binary: the trailing positional prompt must stay
        // non-leading, and the variadic `--add-dir` must stay last. The worker is
        // not at index 0 — it runs under the supervisor, past its `--`.
        None => {
            let at = handoff::worker_cmd_start(command) + 1;
            command.insert(at, session_id);
            command.insert(at, "--resume".to_string());
        }
    }
}

/// Whether `--resume` of the recorded session can work. A recorded transcript
/// path that no longer exists means Claude would exit with "No conversation
/// found"; with no path recorded (sessions from older builds) there is nothing to
/// check, so the id is trusted.
fn has_resumable_transcript(status: &crate::model::WorkerSessionStatus) -> bool {
    status.session_id.is_some()
        && status.transcript_path.as_deref().is_none_or(|tp| Path::new(tp).is_file())
}

/// Drive a task towards "has a running agent", whatever state it starts in:
/// hand off when it has no session, rebuild and relaunch when its agent is
/// gone, and leave a live agent strictly alone.
///
/// `restart` relaunches even a live agent, which is what the operator's
/// re-handoff asks for: it is the only way a change to what a session is
/// *given* — new hooks, a widened allowlist, edited context — reaches an agent
/// that is mid-conversation, since Claude reads `--settings` once at launch.
/// The agent's window is replaced in place; the rest of the task's terminal is
/// left alone. Nothing else may disturb a running agent.
///
/// Whether the agent is alive comes from its heartbeat, never from the
/// terminal: the operator's shells keep the task's session up after the agent
/// has exited, so "the session exists" proves nothing.
///
/// Convergent rather than create-only because this is what the operator's key
/// press means. A second handoff of the same task used to re-prepare it from
/// scratch, overwriting `session.yaml` with an empty status and losing the
/// session id a relaunch needs — silently, whenever the terminal happened to be
/// dead. Routing every request through here leaves `handoff::handoff` reachable
/// only for a task that has nothing to lose. It stays operator-triggered rather
/// than automatic: reviving every dead agent on daemon start would resurrect work
/// the human may have abandoned on purpose.
///
/// Handing work to an agent is the operator starting it, so the card moves to
/// `doing` — even out of `done`, which no agent event can do on its own.
///
/// `worker` names the worker to use for a task that has no session yet; a task
/// that has one keeps its own.
fn converge(
    root: &Path,
    task_id: TaskId,
    worker: Option<&str>,
    mux: &dyn Multiplexer,
    restart: bool,
) -> anyhow::Result<Response> {
    let Some(old) = store::load_session(root, task_id)? else {
        let Some(worker_name) = worker else {
            return Ok(Response::Error { message: format!("no worker session for {task_id}") });
        };
        return match handoff::handoff(root, task_id, worker_name, mux) {
            Ok(()) => {
                crate::controller::events::move_card_to(root, task_id, crate::controller::events::DOING)?;
                Ok(Response::Ok { task: Some(task_id) })
            }
            Err(e) => Ok(Response::Error { message: e.to_string() }),
        };
    };
    if !restart && crate::controller::recover::agent_running(root, task_id)? {
        return Ok(Response::Ok { task: Some(task_id) });
    }
    let resp = relaunch(root, task_id, &old, mux)?;
    if matches!(resp, Response::Ok { .. }) {
        crate::controller::events::move_card_to(root, task_id, crate::controller::events::DOING)?;
    }
    Ok(resp)
}

/// Make sure the task's terminal exists for the operator to attach to: a shell
/// in the task's `work/` if there is nothing yet, with the agent's window brought
/// forward if it has one. Never starts or resumes the agent.
fn open_terminal(root: &Path, task_id: TaskId, mux: &dyn Multiplexer) -> anyhow::Result<Response> {
    match store::load_task(root, task_id) {
        Ok(t) if !t.status.archived => {}
        _ => return Ok(Response::Error { message: format!("unknown task: {task_id}") }),
    }
    let work = store::session_dir(root, task_id).join("work");
    std::fs::create_dir_all(&work)?;
    let agent = WindowTarget::agent(task_id);
    if let Err(e) = mux.ensure_session(&agent.session, &std::fs::canonicalize(&work)?) {
        return Ok(Response::Error { message: e.to_string() });
    }
    mux.focus(&agent);
    Ok(Response::Ok { task: Some(task_id) })
}

/// The operator's "this task is done": the card goes to `done` and the task's
/// terminal is torn down, agent and all. Exiting the agent never does this; the
/// task is finished when the human says so.
fn complete_task(root: &Path, task_id: TaskId, mux: &dyn Multiplexer) -> anyhow::Result<Response> {
    match store::load_task(root, task_id) {
        Ok(t) if !t.status.archived => {}
        _ => return Ok(Response::Error { message: format!("unknown task: {task_id}") }),
    }
    // The card first: once it is in `done`, nothing the dying agent reports can
    // move it (see `events::ingest_session`).
    crate::controller::events::move_card_to(root, task_id, crate::controller::events::DONE)?;
    mux.kill_session(&SessionName::for_task(task_id), Teardown::Done);
    // The kill hangs the agent up without letting its supervisor report the exit,
    // so record it here: a deliberate stop, not an interruption, and no beat left
    // to go stale and have the sweep call it one.
    if crate::controller::recover::agent_running(root, task_id)? {
        store::save_state(root, task_id, &WorkerEvent {
            kind: WorkerEventKind::Completed,
            source: "done".to_string(),
            observed_at: time::OffsetDateTime::now_utc(),
            payload_ref: None,
        })?;
        let _ = std::fs::remove_file(store::heartbeat_path(root, task_id));
    }
    Ok(Response::Ok { task: Some(task_id) })
}

/// Rebuild a stopped agent's session from current config and launch it,
/// continuing its own transcript.
///
/// Rebuilt rather than replayed: a stored command is a snapshot of whichever
/// build wrote it, so one written before the supervisor existed relaunches the
/// worker unsupervised — no state reports, no heartbeat, and the liveness sweep
/// then marks a live agent dead. Deriving the command instead means a relaunched
/// agent also comes back on current permissions and hooks.
fn relaunch(
    root: &Path,
    task_id: TaskId,
    old: &WorkerSession,
    mux: &dyn Multiplexer,
) -> anyhow::Result<Response> {
    let cfg = store::load_config(root)?;
    let worker_name = old.spec.worker.clone();
    let Some(worker) = cfg.workers.get(&worker_name) else {
        return Ok(Response::Error { message: format!("unknown worker: {worker_name}") });
    };
    let mut task = store::load_task(root, task_id)?;
    let context = cfg.context_for(task.spec.profile.as_deref());
    let mut session =
        handoff::prepare_session(root, &task, &worker_name, worker, &cfg.agents.base_dirs, &context)?;
    // Carry the recorded transcript across: the freshly prepared session starts
    // with an empty status, and losing the session id would silently downgrade
    // the relaunch into a from-scratch handoff.
    session.status = old.status.clone();
    if session.status.session_id.is_some() && !has_resumable_transcript(&session.status) {
        tracing::warn!(task = %task_id, session_id = ?session.status.session_id,
            transcript_path = ?session.status.transcript_path,
            "recorded session has no transcript; starting the agent fresh instead of resuming");
        session.status.session_id = None;
        session.status.transcript_path = None;
    }
    let resumed = session.status.session_id.clone();
    if let Some(sid) = resumed.clone() {
        continue_transcript(&mut session.spec.command, sid);
    }
    handoff::launch(mux, &session)?;
    // Beat on the agent's behalf, as handoff does: the supervisor beats as its
    // first act, but the launch is asynchronous and a session with no beat at all
    // reads as dead.
    store::write_heartbeat(root, task_id, time::OffsetDateTime::now_utc())?;
    store::save_session(root, &session)?;
    task.status.worker_session_ref = Some(session.metadata.name.clone());
    store::save_task(root, &task)?;
    // Assert the relaunched state immediately rather than waiting for the agent's
    // first report, so the board reflects the relaunch at once.
    let event = WorkerEvent {
        kind: relaunch_kind(resumed.is_some()),
        source: "relaunch".to_string(),
        observed_at: time::OffsetDateTime::now_utc(),
        payload_ref: None,
    };
    store::save_state(root, task_id, &event)?;
    crate::controller::events::ingest_session(root, task_id)?;
    Ok(Response::Ok { task: Some(task_id) })
}

fn archive(root: &Path, task_id: TaskId, mux: &dyn Multiplexer) -> anyhow::Result<Response> {
    let mut task = match store::load_task(root, task_id) {
        Ok(t) => t,
        Err(_) => return Ok(Response::Error { message: format!("unknown task: {task_id}") }),
    };
    // Convergent rather than idempotent-by-early-exit: an already-flagged task is
    // driven to the archived end state again rather than skipped. Returning here
    // on the flag alone would strand any task whose flag was set but whose card
    // survived — a crash between the two writes, or state from the pre-flag
    // archive layout — with every later attempt silently answering Ok.
    //
    // Tear down the task's terminal — agent and any shells opened in it — and
    // drop its runtime state so the reconcile loop stops seeing it. Its name is
    // derived from the id, so a task whose terminal was opened without ever being
    // handed off is torn down too.
    mux.kill_session(&SessionName::for_task(task_id), Teardown::Archived);
    // Before the session dir moves: a worktree archived in place keeps its
    // registration in the parent repo and points at a path that no longer exists.
    crate::controller::git::prune_worktrees(&store::session_dir(root, task_id).join("work"));
    store::archive_session_dir(root, task_id)?;
    // Flag the task archived (kept on disk, hidden from the board)…
    task.status.archived = true;
    store::save_task(root, &task)?;
    // …and take its card off the board.
    let mut raw: RawBoard = store::load_board_checked(root)?.into();
    remove_card(&mut raw, task_id);
    let board = match Board::try_from(raw) {
        Ok(b) => b,
        Err(e) => return Ok(Response::Error { message: e.to_string() }),
    };
    store::save_board(root, &board)?;
    Ok(Response::Ok { task: Some(task_id) })
}

/// Set a task's active profile and record the change as an activity fact.
///
/// The profile update is the durable state change; the `ProfileChanged` fact is
/// observability, so its append is best-effort (warned and swallowed on failure),
/// consistent with the human-involvement facts emitted in `events::record_hook`.
fn set_profile(root: &Path, task_id: TaskId, profile: String) -> anyhow::Result<Response> {
    if !store::task_dir(root, task_id).exists() {
        return Ok(Response::Error { message: format!("task not found: {task_id}") });
    }
    let mut task = store::load_task(root, task_id)?;
    // Capture the previous profile BEFORE mutating so the fact records the transition.
    let from = task.spec.profile.clone();
    task.spec.profile = Some(profile.clone());
    store::save_task(root, &task)?;
    let ev = activity::ActivityEvent {
        observed_at: time::OffsetDateTime::now_utc(),
        task: task_id,
        // The new profile is the active one at emit time.
        profile: profile.clone(),
        kind: activity::ActivityKind::ProfileChanged { from, to: profile },
    };
    if let Err(e) = activity::append(root, &ev) {
        tracing::warn!(error = %e, "failed to append profileChanged activity event");
    }
    Ok(Response::Ok { task: Some(task_id) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::tmux::fake::FakeMux;
    use crate::model::TaskId;

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::controller::store::init_workspace(&dir.path().join(".kanban")).unwrap();
        dir
    }
    fn root(d: &tempfile::TempDir) -> std::path::PathBuf { d.path().join(".kanban") }
    fn col(s: &str) -> crate::model::ColumnId { s.parse().unwrap() }

    #[test]
    fn parse_title_summary_splits_on_first_blank_line() {
        // Commit-message convention: subject, blank line, body.
        assert_eq!(
            parse_title_summary("Fix the bug\n\nIt was caused by X.\nAlso Y."),
            ("Fix the bug".to_string(), "It was caused by X.\nAlso Y.".to_string()),
        );
    }

    #[test]
    fn parse_title_summary_single_line_has_empty_summary() {
        assert_eq!(parse_title_summary("Just a title"), ("Just a title".to_string(), String::new()));
    }

    #[test]
    fn parse_title_summary_trims_title_and_surrounding_blank_lines() {
        // Leading/trailing whitespace on the title goes; the blank line between
        // subject and body is consumed; internal body blank lines are preserved.
        assert_eq!(
            parse_title_summary("  Title  \n\n\npara one\n\npara two\n"),
            ("Title".to_string(), "para one\n\npara two".to_string()),
        );
    }

    #[test]
    fn create_task_allocates_id_and_places_on_board() {
        let d = setup(); let r = root(&d);
        let resp = apply(&r, Intent::CreateTask { text: "First\n\ns".into(), column: col("todo") }).unwrap();
        assert_eq!(resp, Response::Ok { task: Some(TaskId::new(1)) });
        let board = crate::controller::store::load_board(&r).unwrap();
        assert_eq!(board.cards().get(&col("todo")).unwrap(), &vec![TaskId::new(1)]);
        assert!(crate::controller::store::load_task(&r, TaskId::new(1)).is_ok());
    }

    #[test]
    fn create_task_in_unknown_column_errors() {
        let d = setup(); let r = root(&d);
        let resp = apply(&r, Intent::CreateTask { text: "x".into(), column: col("ghost") }).unwrap();
        assert!(matches!(resp, Response::Error { .. }));
    }

    #[test]
    fn create_task_does_not_seed_description() {
        // The long-form description is authored during the scoping handoff, not
        // at creation time — so a fresh task has no description file yet.
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "Write docs\n\ns".into(), column: col("todo") }).unwrap();
        let desc = crate::controller::store::load_description(&r, TaskId::new(1), "description.md").unwrap();
        assert_eq!(desc, None, "no description file until handoff");
        match apply(&r, Intent::GetBoard).unwrap() {
            Response::Snapshot { descriptions, .. } => {
                assert!(!descriptions.contains_key(&TaskId::new(1)), "snapshot carries no description");
            }
            o => panic!("expected snapshot, got {o:?}"),
        }
    }

    #[test]
    fn get_board_returns_snapshot_with_tasks() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        match apply(&r, Intent::GetBoard).unwrap() {
            Response::Snapshot { tasks, .. } => assert_eq!(tasks.len(), 1),
            o => panic!("expected snapshot, got {o:?}"),
        }
    }


    #[test]
    fn get_board_includes_sessions_with_phase() {
        let dir = setup(); let r = root(&dir);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        crate::controller::handoff::handoff(&r, TaskId::new(1), "claude", &FakeMux::default()).unwrap();
        store::set_state_for_test(&r, TaskId::new(1),
            WorkerEventKind::HumanInputRequired(crate::model::Notification::PermissionPrompt));
        crate::controller::events::ingest_session(&r, TaskId::new(1)).unwrap();
        match apply(&r, Intent::GetBoard).unwrap() {
            Response::Snapshot { sessions, .. } => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].task, TaskId::new(1));
                assert!(sessions[0].phase.needs_human_input());
            }
            o => panic!("expected snapshot, got {o:?}"),
        }
    }

    #[test]
    fn create_task_splits_combined_text_into_title_and_summary() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "Buy milk\n\nsemi-skimmed, 2 pints".into(), column: col("todo") }).unwrap();
        let t = crate::controller::store::load_task(&r, TaskId::new(1)).unwrap();
        assert_eq!(t.spec.title, "Buy milk");
        assert_eq!(t.spec.summary, "semi-skimmed, 2 pints");
    }

    #[test]
    fn edit_task_replaces_both_fields_from_combined_text() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\nold summary".into(), column: col("todo") }).unwrap();
        apply(&r, Intent::EditTask { task: TaskId::new(1), text: "B\n\nnew summary".into() }).unwrap();
        let t = crate::controller::store::load_task(&r, TaskId::new(1)).unwrap();
        assert_eq!(t.spec.title, "B");
        assert_eq!(t.spec.summary, "new summary");
    }

    #[test]
    fn edit_description_writes_when_base_matches() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        // a fresh task has no description file, so the matching base is None
        let resp = apply(&r, Intent::EditDescription {
            task: TaskId::new(1),
            base: None,
            description: "# A\nnew body\n".into(),
        }).unwrap();
        assert_eq!(resp, Response::Ok { task: Some(TaskId::new(1)) });
        let desc = store::load_description(&r, TaskId::new(1), "description.md").unwrap();
        assert_eq!(desc.as_deref(), Some("# A\nnew body\n"));
    }

    #[test]
    fn edit_description_conflict_when_base_is_stale() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        // on-disk description is absent (None); a non-None base is therefore
        // stale -> reject with the current (None) content, write nothing
        let resp = apply(&r, Intent::EditDescription {
            task: TaskId::new(1),
            base: Some("something else".into()),
            description: "clobber".into(),
        }).unwrap();
        assert_eq!(resp, Response::Conflict { current: None });
        let desc = store::load_description(&r, TaskId::new(1), "description.md").unwrap();
        assert_eq!(desc, None, "conflicting write must not create the file");
    }

    #[test]
    fn edit_description_missing_task_errors() {
        let d = setup(); let r = root(&d);
        let resp = apply(&r, Intent::EditDescription {
            task: TaskId::new(99),
            base: None,
            description: "x".into(),
        }).unwrap();
        assert!(matches!(resp, Response::Error { .. }));
    }

    #[test]
    fn edit_missing_task_errors() {
        let d = setup(); let r = root(&d);
        let resp = apply(&r, Intent::EditTask { task: TaskId::new(99), text: "B".into() }).unwrap();
        assert!(matches!(resp, Response::Error { .. }));
    }

    #[test]
    fn move_card_moves_between_columns() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        apply(&r, Intent::MoveCard { task: TaskId::new(1), to_column: col("doing"), position: None }).unwrap();
        let board = crate::controller::store::load_board(&r).unwrap();
        assert!(board.cards().get(&col("todo")).unwrap().is_empty());
        assert_eq!(board.cards().get(&col("doing")).unwrap(), &vec![TaskId::new(1)]);
    }

    #[test]
    fn move_card_to_unknown_column_errors() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        let resp = apply(&r, Intent::MoveCard { task: TaskId::new(1), to_column: col("ghost"), position: None }).unwrap();
        assert!(matches!(resp, Response::Error { .. }));
    }

    #[test]
    fn reorder_card_within_column() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        apply(&r, Intent::CreateTask { text: "B\n\ns".into(), column: col("todo") }).unwrap();
        // inbox = [task-0001, task-0002]; move task-0002 to position 0
        apply(&r, Intent::ReorderCard { task: TaskId::new(2), position: 0 }).unwrap();
        let board = crate::controller::store::load_board(&r).unwrap();
        assert_eq!(board.cards().get(&col("todo")).unwrap(), &vec![TaskId::new(2), TaskId::new(1)]);
    }


    #[test]
    fn archive_flags_task_kills_session_and_archives_session_dir() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        // hand off (fake multiplexer) so a session.yaml + sessions/ dir exist
        handoff::handoff(&r, id, "claude", &FakeMux::default()).unwrap();
        assert!(store::session_dir(&r, id).join("session.yaml").exists());

        let fake = FakeMux::default();
        archive(&r, id, &fake).unwrap();

        // task kept on disk but flagged archived, card gone, session torn down
        assert!(store::load_task(&r, id).unwrap().status.archived);
        let board = store::load_board(&r).unwrap();
        assert!(board.cards().values().all(|v| v.is_empty()));
        assert!(!store::session_dir(&r, id).exists(), "session dir should be archived out of sessions/");
        assert!(store::archive_dir(&r).join(id.to_string()).join("session.yaml").exists(),
            "archived session record should be preserved under archive/sessions/");
        assert_eq!(fake.kills(), [("kanban-task-0001".to_string(), Teardown::Archived)]);
    }

    /// Nobody else can clean up after the agent: by the time a card is archived
    /// its session is gone. Left behind, the worktree keeps its registration in
    /// the parent repo and its directory gets moved under archive/ by the next
    /// step, which breaks both.
    #[test]
    fn archive_removes_the_agents_worktree() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        handoff::handoff(&r, id, "claude", &FakeMux::default()).unwrap();

        let repo = d.path().join("repo");
        let git = |cwd: &std::path::Path, args: &[&str]| {
            let o = std::process::Command::new("git").current_dir(cwd).args(args).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("f"), "one").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let tree = store::session_dir(&r, id).join("work/repo");
        git(&repo, &["worktree", "add", "-q", "-b", "task-0001-a", &tree.display().to_string()]);
        assert!(tree.exists());

        archive(&r, id, &FakeMux::default()).unwrap();

        assert!(!tree.exists(), "worktree should be removed before the session dir is archived");
        let o = std::process::Command::new("git")
            .current_dir(&repo).args(["worktree", "list"]).output().unwrap();
        let list = String::from_utf8_lossy(&o.stdout);
        assert!(!list.contains("task-0001-a"), "worktree should be deregistered: {list}");
    }

    #[test]
    fn archived_task_is_hidden_from_snapshot() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A\n\ns".into(), column: col("todo") }).unwrap();
        apply(&r, Intent::ArchiveTask { task: TaskId::new(1) }).unwrap();
        // still on disk…
        assert!(store::load_task(&r, TaskId::new(1)).unwrap().status.archived);
        // …but absent from the board and the snapshot's task list
        match apply(&r, Intent::GetBoard).unwrap() {
            Response::Snapshot { board, tasks, .. } => {
                assert!(board.cards().values().all(|v| v.is_empty()));
                assert!(tasks.is_empty());
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    #[test]
    fn set_profile_updates_task_and_logs_profile_changed() {
        use crate::controller::activity;
        use crate::model::proto::Intent;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        apply(&root, Intent::CreateTask { text: "A".into(),
            column: "todo".parse().unwrap() }).unwrap();
        let id = TaskId::new(1);

        apply(&root, Intent::SetProfile { task: id, profile: "cluster-ops".into() }).unwrap();

        assert_eq!(store::load_task(&root, id).unwrap().spec.profile.as_deref(), Some("cluster-ops"));
        let acts = activity::load(&root).unwrap();
        // Assert the full None -> Some transition: `from` must be the OLD value
        // (None on a fresh task), which pins the "capture from before mutating" contract.
        assert!(acts.iter().any(|a| matches!(&a.kind,
            activity::ActivityKind::ProfileChanged { from, to }
                if from.is_none() && to == "cluster-ops")));
    }


    /// Hand off task 1, record the agent's session id, then have it interrupted.
    fn interrupted_task(r: &Path) -> TaskId {
        apply(r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        handoff::handoff(r, id, "claude", &FakeMux::default()).unwrap();
        crate::controller::events::record_hook(r, id, "session-start", "{\"session_id\":\"abc-123\"}").unwrap();
        store::set_state_for_test(r, id, WorkerEventKind::Interrupted);
        crate::controller::events::ingest_session(r, id).unwrap();
        id
    }

    /// Overwrite a session's stored command with the shape a pre-supervisor
    /// build wrote: bare `claude`, no `kanban agent … --` wrapper.
    fn store_pre_supervisor_command(r: &Path, id: TaskId) {
        let mut session = store::load_session(r, id).unwrap().unwrap();
        session.spec.command = vec![
            "claude".to_string(),
            "--resume".to_string(),
            "abc-123".to_string(),
            "--settings".to_string(),
            store::session_dir(r, id).join("hooks/settings.json").display().to_string(),
        ];
        store::save_session(r, &session).unwrap();
    }

    #[test]
    fn relaunch_rebuilds_a_pre_supervisor_command_instead_of_replaying_it() {
        // Replaying it launched the worker unsupervised: nothing reported state,
        // nothing beat, and the liveness sweep then marked a live agent dead.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        store_pre_supervisor_command(&r, id);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert_eq!(cmds[0][1], "agent", "must run under the supervisor: {:?}", cmds[0]);
        assert!(cmds[0].contains(&"--session".to_string()));
        assert_eq!(cmds[0][handoff::worker_cmd_start(&cmds[0])], "claude");
    }

    #[test]
    fn relaunch_does_not_wrap_a_stored_supervisor_command_twice() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert_eq!(cmds[0].iter().filter(|a| *a == "--session").count(), 1, "{:?}", cmds[0]);
        assert_eq!(cmds[0].iter().filter(|a| *a == "--").count(), 1, "{:?}", cmds[0]);
    }

    #[test]
    fn relaunch_regenerates_the_hook_settings() {
        // The point of rebuilding: a stopped agent comes back on current config,
        // not the config it was first launched under.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let settings = store::session_dir(&r, id).join("hooks/settings.json");
        std::fs::write(&settings, "{}").unwrap();

        converge(&r, id, None, &FakeMux::default(), false).unwrap();

        let text = std::fs::read_to_string(&settings).unwrap();
        assert!(text.contains("SessionEnd"), "settings must be rewritten: {text}");
    }

    #[test]
    fn converge_leaves_a_live_agent_alone_but_restart_replaces_it() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);

        let open = FakeMux::default();
        converge(&r, id, None, &open, false).unwrap();
        assert!(open.runs().is_empty(), "a live agent is already open");
        assert!(open.kills().is_empty(), "and must not be disturbed");

        let replace = FakeMux::default().with_session("kanban-task-0001", tmux::Layout::Split, &["shell", "claude"]);
        converge(&r, id, None, &replace, true).unwrap();
        assert_eq!(replace.runs().len(), 1, "the operator asked for a restart");
        assert!(replace.kills().is_empty(), "the agent's window is replaced, the terminal kept");
    }

    #[test]
    fn relaunch_brings_the_agent_back_with_its_own_session_id() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Interrupted);
        let mux = FakeMux::default();

        let resp = converge(&r, id, None, &mux, false).unwrap();

        assert_eq!(resp, Response::Ok { task: Some(id) });
        let cmds = mux.runs();
        assert_eq!(cmds.len(), 1);
        let cmd = &cmds[0];
        let at = cmd.iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmd[at + 1], "abc-123");
        // The agent is back, sitting at its prompt with nothing asked of it yet —
        // idle, not working, so the card shows the warning rather than a spinner.
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Idle);
        let board = store::load_board(&r).unwrap();
        assert!(board.cards().get(&col("doing")).unwrap().contains(&id));
    }

    /// The seeded first turn, recognised the way `continue_transcript` does.
    fn has_handoff_prompt(cmd: &[String]) -> bool {
        cmd.iter().any(|a| a.starts_with(handoff::INITIAL_PROMPT_PREFIX))
    }

    #[test]
    fn relaunch_injects_into_the_worker_command_not_the_supervisor() {
        // The command now starts with `kanban agent … --`, so an insert at index 1
        // would hand `--resume` to the supervisor and leave claude none the wiser.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        let cmd = &cmds[0];
        let at = cmd.iter().position(|a| a == "--resume").expect("--resume present");
        assert!(at > handoff::worker_cmd_start(cmd),
            "--resume must land inside the worker's args: {cmd:?}");
    }

    #[test]
    fn relaunch_keeps_the_worker_on_opus() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        let at = cmds[0].iter().position(|a| a == "--model").expect("--model present");
        assert_eq!(cmds[0][at + 1], "opus");
    }

    #[test]
    fn relaunch_does_not_re_send_the_handoff_prompt() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert!(!has_handoff_prompt(&cmds[0]), "resumed transcript already holds it: {:?}", cmds[0]);
    }

    #[test]
    fn relaunch_without_a_captured_session_id_keeps_the_handoff_prompt() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        handoff::handoff(&r, id, "claude", &FakeMux::default()).unwrap();
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert!(has_handoff_prompt(&cmds[0]), "nothing to resume, so it must start from the handoff");
        // It was handed the prompt, so it really is working.
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Working);
    }

    #[test]
    fn handoff_seeds_the_prompt_without_resuming() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let mux = FakeMux::default();

        handoff::handoff(&r, TaskId::new(1), "claude", &mux).unwrap();

        let cmds = mux.runs();
        assert!(has_handoff_prompt(&cmds[0]));
        assert!(!cmds[0].contains(&"--resume".to_string()));
    }

    #[test]
    fn relaunch_does_not_stack_resume_flags_when_run_twice() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();
        converge(&r, id, None, &mux, false).unwrap();
        // ...and it dies again before the second.
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);
        converge(&r, id, None, &mux, false).unwrap();
        let cmds = mux.runs();
        assert_eq!(cmds[1].iter().filter(|a| *a == "--resume").count(), 1);
    }

    #[test]
    fn relaunch_uses_the_latest_session_id_not_a_stale_one() {
        // The relaunched agent reports its own session id via SessionStart. A
        // second resume must continue THAT transcript, not the one recorded
        // before the first resume.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();
        converge(&r, id, None, &mux, false).unwrap();
        crate::controller::events::record_hook(&r, id, "session-start", "{\"session_id\":\"def-456\"}").unwrap();
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        let cmd = &cmds[1];
        let at = cmd.iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmd[at + 1], "def-456");
        assert!(!cmd.contains(&"abc-123".to_string()), "stale session id must not survive");
    }

    #[test]
    fn a_live_terminal_does_not_hide_a_dead_agent() {
        // The operator's shells keep the task's session up after the agent has
        // gone. Liveness comes from the heartbeat, so the agent is still revived,
        // into its window, with the shells left where they are.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default().with_session("kanban-task-0001", tmux::Layout::Split, &["shell", "logs"]);

        assert_eq!(converge(&r, id, None, &mux, false).unwrap(), Response::Ok { task: Some(id) });

        assert_eq!(mux.runs().len(), 1);
        assert!(mux.kills().is_empty());
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "logs", "claude"]);
    }

    #[test]
    fn handing_off_again_twice_quickly_starts_one_agent() {
        // Between the launch and the agent's first report the phase is still
        // pending, but the launch beat says it is on its way.
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let mux = FakeMux::default();
        converge(&r, id, Some("claude"), &mux, false).unwrap();
        converge(&r, id, Some("claude"), &mux, false).unwrap();
        assert_eq!(mux.runs().len(), 1);
    }

    #[test]
    fn re_handoff_replaces_a_pre_split_session_instead_of_joining_it() {
        // An agent started by an older kanban is the whole session. Running the
        // new one into a `claude` window beside it would put two agents on the task.
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default().with_session("kanban-task-0001", tmux::Layout::Legacy, &["kanban"]);

        converge(&r, id, None, &mux, true).unwrap();

        assert_eq!(mux.kills(), [("kanban-task-0001".to_string(), Teardown::ReplaceLegacy)]);
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "claude"]);
        let cmds = mux.runs();
        let at = cmds[0].iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmds[0][at + 1], "abc-123", "same conversation");
    }

    #[test]
    fn handing_off_a_done_task_brings_its_card_back_to_doing() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        crate::controller::events::move_card_to(&r, id, "done").unwrap();
        converge(&r, id, None, &FakeMux::default(), true).unwrap();
        assert!(store::load_board(&r).unwrap().cards().get(&col("doing")).unwrap().contains(&id));
    }

    #[test]
    fn opening_a_terminal_for_a_task_never_handed_off_starts_a_shell_only() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let mux = FakeMux::default();

        assert_eq!(apply_with(&r, Intent::OpenTerminal { task: id }, &mux).unwrap(), Response::Ok { task: Some(id) });

        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell"]);
        assert!(mux.runs().is_empty(), "opening never starts an agent");
        assert!(store::session_dir(&r, id).join("work").is_dir());
        assert!(store::load_session(&r, id).unwrap().is_none(), "and creates no worker session");
        // The card stays put.
        assert!(store::load_board(&r).unwrap().cards().get(&col("todo")).unwrap().contains(&id));
    }

    #[test]
    fn opening_an_interrupted_tasks_terminal_does_not_resume_it() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();
        apply_with(&r, Intent::OpenTerminal { task: id }, &mux).unwrap();
        assert!(mux.runs().is_empty());
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Interrupted);
        assert!(mux.calls().contains(&tmux::fake::Call::Focus("=kanban-task-0001:=claude".into())));
    }

    #[test]
    fn opening_the_terminal_of_an_unknown_task_errors() {
        let d = setup(); let r = root(&d);
        let mux = FakeMux::default();
        assert!(matches!(apply_with(&r, Intent::OpenTerminal { task: TaskId::new(9) }, &mux).unwrap(), Response::Error { .. }));
        assert!(mux.calls().is_empty());
    }

    #[test]
    fn done_moves_the_card_and_tears_the_terminal_down() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        store::set_state_for_test(&r, id, WorkerEventKind::Working);
        crate::controller::events::ingest_session(&r, id).unwrap();
        let mux = FakeMux::default().with_session("kanban-task-0001", tmux::Layout::Split, &["shell", "claude"]);

        assert_eq!(apply_with(&r, Intent::CompleteTask { task: id }, &mux).unwrap(), Response::Ok { task: Some(id) });

        assert_eq!(mux.kills(), [("kanban-task-0001".to_string(), Teardown::Done)]);
        assert!(store::load_board(&r).unwrap().cards().get(&col("done")).unwrap().contains(&id));
        // The killed agent is recorded as exited, not left to read as
        // interrupted when its beat goes stale.
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Exited);
        assert!(!crate::controller::recover::agent_running(&r, id).unwrap());
        assert!(!crate::controller::recover::reconcile_liveness(&r).unwrap());
        // Whatever the agent reports on its way out, the card stays done.
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);
        crate::controller::events::reconcile_all(&r).unwrap();
        assert!(store::load_board(&r).unwrap().cards().get(&col("done")).unwrap().contains(&id));
    }

    #[test]
    fn done_keeps_an_interrupted_agents_phase() {
        // Nothing was running to stop, so there is nothing to record.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        apply_with(&r, Intent::CompleteTask { task: id }, &FakeMux::default()).unwrap();
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Interrupted);
    }

    #[test]
    fn moving_a_card_to_done_by_hand_leaves_its_terminal_alone() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default();
        apply_with(&r, Intent::MoveCard { task: id, to_column: col("done"), position: None }, &mux).unwrap();
        assert!(mux.calls().is_empty());
        assert!(crate::controller::recover::agent_running(&r, id).unwrap());
    }

    #[test]
    fn archive_tears_down_a_terminal_opened_without_a_handoff() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let mux = FakeMux::default();
        apply_with(&r, Intent::OpenTerminal { task: id }, &mux).unwrap();
        archive(&r, id, &mux).unwrap();
        assert_eq!(mux.kills(), [("kanban-task-0001".to_string(), Teardown::Archived)]);
    }

    #[test]
    fn converge_hands_off_a_task_that_has_none() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let mux = FakeMux::default();

        assert_eq!(converge(&r, id, Some("claude"), &mux, false).unwrap(), Response::Ok { task: Some(id) });

        assert_eq!(mux.runs().len(), 1);
        assert!(store::load_session(&r, id).unwrap().is_some());
    }

    #[test]
    fn converge_revives_an_interrupted_task_instead_of_re_preparing_it() {
        // The bug this replaced: a second handoff overwrote session.yaml with an
        // empty status, so the transcript was lost and the agent started over.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, Some("claude"), &mux, false).unwrap();

        let cmds = mux.runs();
        let at = cmds[0].iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmds[0][at + 1], "abc-123", "same conversation");
        assert!(!has_handoff_prompt(&cmds[0]));
        assert_eq!(
            store::load_session(&r, id).unwrap().unwrap().status.session_id.as_deref(),
            Some("abc-123"),
        );
    }

    #[test]
    fn converge_leaves_a_running_agent_alone() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default();

        assert_eq!(converge(&r, id, Some("claude"), &mux, false).unwrap(), Response::Ok { task: Some(id) });

        assert!(mux.runs().is_empty(), "no second agent on one task");
        assert!(mux.kills().is_empty(), "and the live one is not torn down");
    }


    /// Hand off task 1 and let it report a session id: a live, mid-conversation agent.
    fn live_task(r: &Path) -> TaskId {
        apply(r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        handoff::handoff(r, id, "claude", &FakeMux::default()).unwrap();
        crate::controller::events::record_hook(r, id, "session-start", "{\"session_id\":\"abc-123\"}").unwrap();
        id
    }

    #[test]
    fn restart_replaces_the_live_agent_with_the_same_transcript() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default().with_session("kanban-task-0001", tmux::Layout::Split, &["shell", "claude"]);

        let resp = converge(&r, id, None, &mux, true).unwrap();

        assert_eq!(resp, Response::Ok { task: Some(id) });
        assert!(mux.kills().is_empty(), "the terminal survives a re-handoff");
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "claude"]);
        let cmds = mux.runs();
        let at = cmds[0].iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmds[0][at + 1], "abc-123", "same conversation");
        assert_eq!(crate::controller::events::session_phase(&r, id).unwrap(), AgentPhase::Idle);
    }

    #[test]
    fn restart_does_not_re_send_the_handoff_prompt() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, true).unwrap();

        let cmds = mux.runs();
        assert!(!has_handoff_prompt(&cmds[0]), "{:?}", cmds[0]);
    }

    #[test]
    fn restart_regenerates_the_hook_settings() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let settings = store::session_dir(&r, id).join("hooks/settings.json");
        std::fs::write(&settings, "{}").unwrap(); // a session launched by an older build

        converge(&r, id, None, &FakeMux::default(), true).unwrap();

        let text = std::fs::read_to_string(&settings).unwrap();
        assert!(text.contains("SessionEnd"), "settings must be rewritten: {text}");
    }

    #[test]
    fn restart_keeps_the_recorded_session_id_on_disk() {
        // The prepared session starts with an empty status; dropping the id here
        // would turn every later resume into a from-scratch handoff.
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        converge(&r, id, None, &FakeMux::default(), true).unwrap();
        let session = store::load_session(&r, id).unwrap().unwrap();
        assert_eq!(session.status.session_id.as_deref(), Some("abc-123"));
    }

    #[test]
    fn restart_does_not_stack_resume_flags_when_run_twice() {
        let d = setup(); let r = root(&d);
        let id = live_task(&r);
        let mux = FakeMux::default();
        converge(&r, id, None, &mux, true).unwrap();
        converge(&r, id, None, &mux, true).unwrap();
        let cmds = mux.runs();
        assert_eq!(cmds[1].iter().filter(|a| *a == "--resume").count(), 1);
    }

    #[test]
    fn restart_without_a_session_errors() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        match converge(&r, TaskId::new(1), None, &FakeMux::default(), true).unwrap() {
            Response::Error { message } => assert!(message.contains("no worker session"), "{message}"),
            o => panic!("expected an error, got {o:?}"),
        }
    }

    #[test]
    fn converge_without_a_session_or_a_worker_errors() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        match converge(&r, TaskId::new(1), None, &FakeMux::default(), false).unwrap() {
            Response::Error { message } => assert!(message.contains("no worker session"), "{message}"),
            o => panic!("expected an error, got {o:?}"),
        }
    }

    #[test]
    fn relaunch_without_a_captured_session_id_starts_the_agent_fresh() {
        // No session_id was ever captured (the agent died before SessionStart), so
        // there is no transcript to resume — relaunch rather than refuse.
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        handoff::handoff(&r, id, "claude", &FakeMux::default()).unwrap();
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert!(!cmds[0].contains(&"--resume".to_string()));
    }

    #[test]
    fn relaunch_whose_transcript_is_gone_starts_fresh_instead_of_resuming() {
        // `--resume` of a session with no transcript makes Claude exit at once
        // ("No conversation found"), so the agent would never come back.
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let mut session = store::load_session(&r, id).unwrap().unwrap();
        session.status.transcript_path = Some(d.path().join("missing.jsonl").display().to_string());
        store::save_session(&r, &session).unwrap();
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        assert!(!cmds[0].contains(&"--resume".to_string()), "cmd={:?}", cmds[0]);
        assert!(has_handoff_prompt(&cmds[0]), "a fresh start must still be handed its handoff");
        assert_eq!(store::load_session(&r, id).unwrap().unwrap().status.session_id, None);
    }

    #[test]
    fn relaunch_resumes_a_session_whose_transcript_exists() {
        let d = setup(); let r = root(&d);
        let id = interrupted_task(&r);
        let tp = d.path().join("abc-123.jsonl");
        std::fs::write(&tp, "{}\n").unwrap();
        crate::controller::events::record_hook(&r, id, "session-end",
            &format!("{{\"session_id\":\"abc-123\",\"transcript_path\":\"{}\"}}", tp.display())).unwrap();
        store::set_state_for_test(&r, id, WorkerEventKind::Interrupted);
        let mux = FakeMux::default();

        converge(&r, id, None, &mux, false).unwrap();

        let cmds = mux.runs();
        let at = cmds[0].iter().position(|a| a == "--resume").expect("resume flag");
        assert_eq!(cmds[0][at + 1], "abc-123");
    }

    #[test]
    fn archive_is_idempotent() {
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let fake = FakeMux::default();
        archive(&r, id, &fake).unwrap();
        // second call must not error and must leave the same end state
        archive(&r, id, &fake).unwrap();
        assert!(store::load_task(&r, id).unwrap().status.archived);
    }

    #[test]
    fn archive_removes_the_card_of_an_already_flagged_task() {
        // The flag and the card removal are separate writes, so a crash — or a
        // concurrent board write that lost the removal — can leave a task flagged
        // yet still on the board. Archiving again must finish the job, not
        // shortcut on the flag and leave the card there forever.
        let d = setup(); let r = root(&d);
        apply(&r, Intent::CreateTask { text: "A".into(), column: col("todo") }).unwrap();
        let id = TaskId::new(1);
        let mut task = store::load_task(&r, id).unwrap();
        task.status.archived = true;
        store::save_task(&r, &task).unwrap();

        assert_eq!(archive(&r, id, &FakeMux::default()).unwrap(), Response::Ok { task: Some(id) });

        let board = store::load_board(&r).unwrap();
        assert!(board.cards().values().all(|v| v.is_empty()), "card must be gone: {board:?}");
    }
}
