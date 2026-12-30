//! The terminal multiplexer a task's session lives in.
//!
//! The controller never asks the multiplexer whether the *agent* is alive: that
//! comes from the supervisor's heartbeat (see `recover`). tmux is only where
//! things run and what the operator attaches to. A session outlives its agent
//! (the operator's shells keep it up), so "the session exists" says nothing
//! about the agent.

use crate::model::terminal::{Argv, SessionName, WindowTarget};
use std::path::Path;
use std::process::{Command, Stdio};

/// The tmux user option that marks a session as having kanban's split layout,
/// agent in its own window. Set when kanban creates the session.
const LAYOUT_OPTION: &str = "@kanban-layout";
const LAYOUT_SPLIT: &str = "split";

/// What is at a task's session name right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Absent,
    /// A session from before the split: the whole session is the agent, with no
    /// `claude` window. Running the agent into it would leave the old agent
    /// running beside the new one.
    Legacy,
    /// The task's own session: the agent (if any) runs in its `claude` window.
    Split,
}

/// Why a task's whole session may be killed. Nothing else can: relaunching the
/// agent replaces its window in place and leaves the operator's windows alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Teardown {
    /// The operator marked the task done.
    Done,
    /// The task was archived.
    Archived,
    /// A pre-split session is being replaced so the agent can be relaunched into
    /// the split layout. Its only window was the agent.
    ReplaceLegacy,
}

pub trait Multiplexer {
    fn layout(&self, session: &SessionName) -> Layout;
    /// Create the session (with a shell in `cwd`) if it doesn't exist. A session
    /// that appears concurrently counts as success.
    fn ensure_session(&self, session: &SessionName, cwd: &Path) -> anyhow::Result<()>;
    /// Run `cmd` in `window`: a new window if there is none, otherwise the
    /// window's process is replaced in place.
    fn run_in(&self, window: &WindowTarget, cwd: &Path, cmd: &Argv) -> anyhow::Result<()>;
    /// Make `window` the session's current one, so attaching lands on it.
    /// Best-effort: a missing window is not an error.
    fn focus(&self, window: &WindowTarget);
    /// Best-effort teardown. Killing a session that is already gone is fine.
    fn kill_session(&self, session: &SessionName, why: Teardown);
}

/// The real multiplexer: the tmux server on the default socket, or an isolated
/// one for tests.
#[derive(Debug, Clone, Default)]
pub struct Tmux {
    /// Extra global arguments placed before the subcommand (`-L <socket>`).
    global: Vec<String>,
}

impl Tmux {
    /// A tmux server on its own socket that ignores the user's config, so tests
    /// never touch the operator's sessions.
    pub fn isolated(socket: &str) -> Self {
        Self { global: vec!["-L".into(), socket.into(), "-f".into(), "/dev/null".into()] }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new("tmux");
        c.args(&self.global);
        c
    }

    /// Run a tmux command, discarding its output; true on success. A tmux that
    /// can't run at all (not installed, no server) is a failure like any other.
    fn quiet(&self, args: &[&str]) -> bool {
        self.cmd()
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn has_session(&self, session: &SessionName) -> bool {
        self.quiet(&["has-session", "-t", &session.target()])
    }

    fn has_window(&self, window: &WindowTarget) -> bool {
        let filter = format!("#{{==:#{{window_name}},{}}}", window.window.name());
        self.cmd()
            .args(["list-windows", "-t", &window.session.window_target(), "-F", "x", "-f", &filter])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
    }

    /// Run a command whose failure should be reported, with tmux's own message.
    fn run(&self, cmd: &mut Command, what: &str) -> anyhow::Result<()> {
        let out = cmd.stdout(Stdio::null()).output()?;
        if !out.status.success() {
            anyhow::bail!("tmux {what} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

impl Multiplexer for Tmux {
    fn layout(&self, session: &SessionName) -> Layout {
        if !self.has_session(session) {
            return Layout::Absent;
        }
        let out = self
            .cmd()
            .args(["show-options", "-qv", "-t", &session.window_target(), LAYOUT_OPTION])
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) if String::from_utf8_lossy(&o.stdout).trim() == LAYOUT_SPLIT => Layout::Split,
            _ => Layout::Legacy,
        }
    }

    fn ensure_session(&self, session: &SessionName, cwd: &Path) -> anyhow::Result<()> {
        if self.has_session(session) {
            return Ok(());
        }
        let created = self.run(
            self.cmd()
                .args(["new-session", "-d", "-s", session.as_str(), "-c"])
                .arg(cwd)
                .args([";", "set-option", "-t", &session.window_target(), LAYOUT_OPTION, LAYOUT_SPLIT]),
            "new-session",
        );
        // Lost a race with another creator: the session is there, which is all
        // that was asked.
        match created {
            Err(_) if self.has_session(session) => Ok(()),
            r => r,
        }
    }

    fn run_in(&self, window: &WindowTarget, cwd: &Path, cmd: &Argv) -> anyhow::Result<()> {
        if self.has_window(window) {
            self.run(
                self.cmd().args(["respawn-window", "-k", "-t", &window.target(), "-c"]).arg(cwd).args(cmd.iter()),
                "respawn-window",
            )
        } else {
            self.run(
                self.cmd()
                    .args(["new-window", "-d", "-t", &window.session.window_target(), "-n", window.window.name(), "-c"])
                    .arg(cwd)
                    .args(cmd.iter()),
                "new-window",
            )
        }
    }

    fn focus(&self, window: &WindowTarget) {
        let _ = self.quiet(&["select-window", "-t", &window.target()]);
    }

    fn kill_session(&self, session: &SessionName, _why: Teardown) {
        let _ = self.quiet(&["kill-session", "-t", &session.target()]);
    }
}

/// Put the agent described by `command` into the task's session, creating the
/// session if needed. A pre-split session is the old agent itself, so it is
/// killed first rather than left running beside the new one.
pub fn start_agent(mux: &dyn Multiplexer, window: &WindowTarget, cwd: &Path, command: Vec<String>) -> anyhow::Result<()> {
    let argv = Argv::try_from(command)?;
    if mux.layout(&window.session) == Layout::Legacy {
        mux.kill_session(&window.session, Teardown::ReplaceLegacy);
    }
    mux.ensure_session(&window.session, cwd)?;
    mux.run_in(window, cwd, &argv)
}

/// A multiplexer that records what it was asked and keeps a model of the
/// sessions, for the controller's tests.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Call {
        Ensure(String),
        Run { window: String, cmd: Vec<String> },
        Focus(String),
        Kill(String, Teardown),
    }

    #[derive(Default)]
    pub struct FakeMux {
        /// Session name → (layout, window names).
        pub sessions: Mutex<BTreeMap<String, (Layout, Vec<String>)>>,
        pub calls: Mutex<Vec<Call>>,
    }

    impl FakeMux {
        /// Seed a session, e.g. a pre-split one left by an older kanban.
        pub fn with_session(self, name: &str, layout: Layout, windows: &[&str]) -> Self {
            self.sessions.lock().unwrap().insert(name.into(), (layout, windows.iter().map(|w| w.to_string()).collect()));
            self
        }

        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        pub fn windows(&self, session: &str) -> Option<Vec<String>> {
            self.sessions.lock().unwrap().get(session).map(|(_, w)| w.clone())
        }

        pub fn runs(&self) -> Vec<Vec<String>> {
            self.calls().into_iter().filter_map(|c| match c { Call::Run { cmd, .. } => Some(cmd), _ => None }).collect()
        }

        pub fn kills(&self) -> Vec<(String, Teardown)> {
            self.calls().into_iter().filter_map(|c| match c { Call::Kill(s, w) => Some((s, w)), _ => None }).collect()
        }
    }

    impl Multiplexer for FakeMux {
        fn layout(&self, session: &SessionName) -> Layout {
            self.sessions.lock().unwrap().get(session.as_str()).map(|(l, _)| *l).unwrap_or(Layout::Absent)
        }

        fn ensure_session(&self, session: &SessionName, _cwd: &Path) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(Call::Ensure(session.to_string()));
            self.sessions.lock().unwrap().entry(session.to_string()).or_insert((Layout::Split, vec!["shell".into()]));
            Ok(())
        }

        fn run_in(&self, window: &WindowTarget, _cwd: &Path, cmd: &Argv) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(Call::Run {
                window: window.target(),
                cmd: cmd.iter().map(String::from).collect(),
            });
            let mut sessions = self.sessions.lock().unwrap();
            let Some((_, windows)) = sessions.get_mut(window.session.as_str()) else {
                anyhow::bail!("no session {}", window.session);
            };
            if !windows.iter().any(|w| w == window.window.name()) {
                windows.push(window.window.name().into());
            }
            Ok(())
        }

        fn focus(&self, window: &WindowTarget) {
            self.calls.lock().unwrap().push(Call::Focus(window.target()));
        }

        fn kill_session(&self, session: &SessionName, why: Teardown) {
            self.calls.lock().unwrap().push(Call::Kill(session.to_string(), why));
            self.sessions.lock().unwrap().remove(session.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Call, FakeMux};
    use super::*;
    use crate::model::TaskId;

    fn cmd() -> Vec<String> {
        vec!["kanban".into(), "agent".into()]
    }

    #[test]
    fn starting_an_agent_creates_the_session_then_its_window() {
        let mux = FakeMux::default();
        let w = WindowTarget::agent(TaskId::new(1));
        start_agent(&mux, &w, Path::new("/w"), cmd()).unwrap();
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "claude"]);
        assert!(mux.kills().is_empty());
    }

    #[test]
    fn restarting_an_agent_keeps_the_operators_windows() {
        let mux = FakeMux::default().with_session("kanban-task-0001", Layout::Split, &["shell", "claude", "logs"]);
        start_agent(&mux, &WindowTarget::agent(TaskId::new(1)), Path::new("/w"), cmd()).unwrap();
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "claude", "logs"]);
        assert!(mux.kills().is_empty());
    }

    #[test]
    fn a_pre_split_session_is_replaced_not_joined() {
        let mux = FakeMux::default().with_session("kanban-task-0001", Layout::Legacy, &["kanban"]);
        start_agent(&mux, &WindowTarget::agent(TaskId::new(1)), Path::new("/w"), cmd()).unwrap();
        assert_eq!(mux.kills(), [("kanban-task-0001".to_string(), Teardown::ReplaceLegacy)]);
        assert_eq!(mux.windows("kanban-task-0001").unwrap(), ["shell", "claude"]);
    }

    #[test]
    fn an_empty_command_never_reaches_the_multiplexer() {
        let mux = FakeMux::default();
        assert!(start_agent(&mux, &WindowTarget::agent(TaskId::new(1)), Path::new("/w"), vec![]).is_err());
        assert!(mux.calls().iter().all(|c| !matches!(c, Call::Run { .. })));
    }

    /// Against a real tmux server on a private socket. Skipped when tmux isn't
    /// installed.
    #[test]
    fn real_tmux_round_trip() {
        if Command::new("tmux").arg("-V").output().is_err() {
            return;
        }
        let socket = format!("kanban-test-{}", std::process::id());
        let mux = Tmux::isolated(&socket);
        let dir = tempfile::tempdir().unwrap();
        let w = WindowTarget::agent(TaskId::new(1));
        let s = &w.session;
        let sleep = |n: &str| Argv::try_from(vec!["sleep".to_string(), n.to_string()]).unwrap();

        assert_eq!(mux.layout(s), Layout::Absent);
        mux.ensure_session(s, dir.path()).unwrap();
        mux.ensure_session(s, dir.path()).unwrap(); // idempotent
        assert_eq!(mux.layout(s), Layout::Split);
        assert!(!mux.has_window(&w));
        mux.run_in(&w, dir.path(), &sleep("100")).unwrap();
        assert!(mux.has_window(&w));
        mux.run_in(&w, dir.path(), &sleep("200")).unwrap(); // respawned in place
        let windows = mux.cmd().args(["list-windows", "-t", &s.window_target(), "-F", "#{window_name}:#{pane_start_command}"]).output().unwrap();
        let windows = String::from_utf8_lossy(&windows.stdout);
        assert_eq!(windows.lines().filter(|l| l.starts_with("claude:")).count(), 1, "{windows}");
        assert!(windows.contains("sleep 200"), "{windows}");
        mux.kill_session(s, Teardown::Done);
        assert_eq!(mux.layout(s), Layout::Absent);

        // A session kanban didn't mark is the pre-split layout.
        assert!(mux.quiet(&["new-session", "-d", "-s", s.as_str(), "sleep", "100"]));
        assert_eq!(mux.layout(s), Layout::Legacy);
        let socket_path = mux.cmd().args(["display-message", "-p", "#{socket_path}"]).output().unwrap();
        let _ = mux.quiet(&["kill-server"]);
        // The server leaves its socket file behind.
        let _ = std::fs::remove_file(String::from_utf8_lossy(&socket_path.stdout).trim());
    }
}
