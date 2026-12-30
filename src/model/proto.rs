// proto wire types — Task 1

use crate::model::{Board, ColumnId, AgentPhase, Task, TaskId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Requests a client sends to the controller. Internally tagged on `type`
/// (camelCase) so the JSON reads `{"type":"createTask", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Intent {
    InitWorkspace,
    GetBoard,
    /// Create a task from one combined text box (git commit-message style: first
    /// line is the title, the body after the first blank line is the summary).
    /// The controller splits it; storage keeps title and summary as two fields.
    CreateTask { text: String, column: ColumnId },
    /// Replace a task's title and summary from the same combined text box.
    EditTask { task: TaskId, text: String },
    /// Replace a task's long-form `description.md`. `base` is the content the
    /// editor was seeded from (`None` if the task had no description file); the
    /// controller rejects the write with `Response::Conflict` when the on-disk
    /// content no longer equals `base` (i.e. it changed under us).
    EditDescription { task: TaskId, base: Option<String>, description: String },
    MoveCard { task: TaskId, to_column: ColumnId, position: Option<usize> },
    ReorderCard { task: TaskId, position: usize },
    ArchiveTask { task: TaskId },
    Handoff { task: TaskId, worker: String },
    /// Tear the worker's terminal down and hand the task off again from scratch —
    /// fresh hook settings, handoff and launch command — while continuing the
    /// agent's own transcript. How a change to what a session is given (new hooks,
    /// a widened allowlist) reaches an agent that is mid-conversation.
    Rehandoff { task: TaskId },
    /// Make sure the task's terminal (its tmux session) exists, so the TUI can
    /// attach to it. Creates a shell session in the task's `work/` if there is
    /// none, and brings the agent's window forward if there is one. Never
    /// launches or resumes the agent.
    OpenTerminal { task: TaskId },
    /// The operator says the task is done: move its card to `done` and tear its
    /// terminal down, stopping the agent if it is still running. Exiting the
    /// agent never does this on its own.
    CompleteTask { task: TaskId },
    SetProfile { task: TaskId, profile: String },
    /// Read one of a task's documents. Answered with `Response::Doc`. Read-only.
    GetDoc { task: TaskId, doc: DocKind },
    /// Replace a task's `notes.md`, with the same `base` conflict check as
    /// `EditDescription`.
    EditNotes { task: TaskId, base: Option<String>, notes: String },
}

/// The task documents an agent may read and replace through its supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DocKind {
    Description,
    Notes,
}

impl DocKind {
    /// The word used for this document in commands and messages.
    pub fn name(self) -> &'static str {
        match self {
            DocKind::Description => "description",
            DocKind::Notes => "notes",
        }
    }

    /// The intent that replaces this document, guarded by `base`.
    pub fn edit_intent(self, task: TaskId, base: Option<String>, content: String) -> Intent {
        match self {
            DocKind::Description => Intent::EditDescription { task, base, description: content },
            DocKind::Notes => Intent::EditNotes { task, base, notes: content },
        }
    }
}

/// Replies the controller sends back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Response {
    /// Full board snapshot: the board, every live (non-archived) task, its
    /// worker sessions, and each task's long-form description keyed by id.
    /// Descriptions are prose from the per-task `description.md`; a task with
    /// no description file simply has no entry.
    Snapshot {
        board: Board,
        tasks: Vec<Task>,
        sessions: Vec<SessionView>,
        #[serde(default)]
        descriptions: BTreeMap<TaskId, String>,
        /// Who served this snapshot. Absent from daemons that predate it, which
        /// is itself worth telling the user about.
        #[serde(default)]
        daemon: Option<Box<DaemonInfo>>,
    },
    /// A mutation succeeded; carries the affected task id when relevant.
    Ok { task: Option<TaskId> },
    Error { message: String },
    /// An optimistic-concurrency write was rejected because the target changed
    /// under the caller. `current` is the content now on disk (`None` if the
    /// file is absent), so the client can reconcile without a round-trip.
    Conflict { current: Option<String> },
    /// A document's content, answering `GetDoc`. `None` when the file does not
    /// exist yet.
    Doc { content: Option<String> },
}

/// The daemon describing itself, so a client can report a mismatch or a
/// daemon stuck on a replaced binary. Facts only: the client may be on another
/// machine, so it reports these rather than acting on them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    /// The daemon's `CARGO_PKG_VERSION`.
    pub version: String,
    /// Set when the daemon's binary was replaced and it could not restart into
    /// the replacement; says what happened.
    #[serde(default)]
    pub problem: Option<String>,
}

impl DaemonInfo {
    /// This build, with no problem to report.
    pub fn current() -> Self {
        Self { version: env!("CARGO_PKG_VERSION").to_string(), problem: None }
    }
}

/// Body of a `/v1/wake` request: the hook telling the controller that a session's
/// state file changed and its card should be reconciled. Carries only the id —
/// the new state lives in the session's `state.yaml`, which the controller re-reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeRequest {
    pub task: TaskId,
}

/// A worker session as surfaced in a board snapshot: the task and its agent's
/// derived phase. The terminal's name is `SessionName::for_task(task)`, so it
/// isn't sent, and whether it needs a human follows from the phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub task: TaskId,
    pub phase: AgentPhase,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_task_intent_round_trips_json() {
        let intent = Intent::CreateTask { text: "Build X\n\ndo X".into(), column: "todo".parse().unwrap() };
        let j = serde_json::to_string(&intent).unwrap();
        let back: Intent = serde_json::from_str(&j).unwrap();
        assert_eq!(intent, back);
        assert!(j.contains("\"type\":\"createTask\""));
    }

    #[test]
    fn move_card_intent_round_trips() {
        let intent = Intent::MoveCard { task: TaskId::new(1), to_column: "doing".parse().unwrap(), position: Some(0) };
        let back: Intent = serde_json::from_str(&serde_json::to_string(&intent).unwrap()).unwrap();
        assert_eq!(intent, back);
    }

    #[test]
    fn handoff_intent_round_trips() {
        let i = Intent::Handoff { task: TaskId::new(1), worker: "claude".into() };
        let back: Intent = serde_json::from_str(&serde_json::to_string(&i).unwrap()).unwrap();
        assert_eq!(i, back);
    }

    #[test]
    fn terminal_intents_round_trip() {
        for (i, tag) in [
            (Intent::OpenTerminal { task: TaskId::new(1) }, "openTerminal"),
            (Intent::CompleteTask { task: TaskId::new(1) }, "completeTask"),
        ] {
            let j = serde_json::to_string(&i).unwrap();
            let back: Intent = serde_json::from_str(&j).unwrap();
            assert_eq!(i, back);
            assert!(j.contains(&format!("\"type\":\"{tag}\"")), "{j}");
        }
    }

    #[test]
    fn set_profile_intent_round_trips() {
        let i = Intent::SetProfile { task: TaskId::new(1), profile: "cluster-ops".into() };
        let back: Intent = serde_json::from_str(&serde_json::to_string(&i).unwrap()).unwrap();
        assert_eq!(i, back);
    }

    #[test]
    fn session_view_round_trips() {
        let sv = SessionView { task: TaskId::new(1), phase: crate::model::AgentPhase::WaitingHuman };
        let back: SessionView = serde_json::from_str(&serde_json::to_string(&sv).unwrap()).unwrap();
        assert_eq!(sv, back);
    }

    #[test]
    fn wake_request_round_trips() {
        let w = WakeRequest { task: TaskId::new(7) };
        let j = serde_json::to_string(&w).unwrap();
        let back: WakeRequest = serde_json::from_str(&j).unwrap();
        assert_eq!(w, back);
        assert!(j.contains("task-0007"));
    }

    #[test]
    fn response_error_round_trips() {
        let r = Response::Error { message: "nope".into() };
        let back: Response = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn a_snapshot_from_a_daemon_that_predates_daemon_info_still_parses() {
        let old = r#"{"type":"snapshot","board":{"apiVersion":"kanban.local/v1alpha1","kind":"Board",
            "metadata":{"name":"default"},"spec":{"columns":[],"cards":{}}},"tasks":[],"sessions":[]}"#;
        match serde_json::from_str::<Response>(old).unwrap() {
            Response::Snapshot { daemon, .. } => assert_eq!(daemon, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn daemon_info_round_trips_in_a_snapshot_reply() {
        let info = DaemonInfo { version: "9.9.9".into(), problem: Some("binary replaced".into()) };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json, serde_json::json!({"version": "9.9.9", "problem": "binary replaced"}));
        assert_eq!(serde_json::from_value::<DaemonInfo>(json).unwrap(), info);
    }

    #[test]
    fn edit_description_intent_round_trips() {
        let i = Intent::EditDescription {
            task: TaskId::new(3),
            base: Some("# old\n".into()),
            description: "# new\nbody".into(),
        };
        let j = serde_json::to_string(&i).unwrap();
        let back: Intent = serde_json::from_str(&j).unwrap();
        assert_eq!(i, back);
        assert!(j.contains("\"type\":\"editDescription\""));
    }

    #[test]
    fn doc_intents_round_trip() {
        for i in [
            Intent::GetDoc { task: TaskId::new(3), doc: DocKind::Notes },
            Intent::EditNotes { task: TaskId::new(3), base: None, notes: "n".into() },
        ] {
            let back: Intent = serde_json::from_str(&serde_json::to_string(&i).unwrap()).unwrap();
            assert_eq!(i, back);
        }
        let j = serde_json::to_string(&Intent::GetDoc { task: TaskId::new(3), doc: DocKind::Description }).unwrap();
        assert!(j.contains("\"type\":\"getDoc\"") && j.contains("\"doc\":\"description\""), "{j}");
    }

    #[test]
    fn edit_intent_picks_the_document() {
        let id = TaskId::new(1);
        assert!(matches!(DocKind::Description.edit_intent(id, None, "x".into()), Intent::EditDescription { .. }));
        assert!(matches!(DocKind::Notes.edit_intent(id, None, "x".into()), Intent::EditNotes { .. }));
    }

    #[test]
    fn conflict_response_round_trips() {
        let r = Response::Conflict { current: Some("# on disk\n".into()) };
        let back: Response = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
    }
}
