//! Names for a task's terminal: the tmux session that belongs to the task, and
//! the windows kanban runs inside it.
//!
//! A task owns one tmux session for its whole life on the board. The agent is
//! one window in it (`claude`); anything else the operator opens there (shells)
//! lives alongside and survives the agent exiting or being relaunched. Where the
//! agent runs is a pure function of the task id, so it is never stored and can
//! never go stale.
//!
//! These types exist so a bad target cannot be built. tmux resolves an empty
//! target (`-t ''`) to the current or most recent session, and a bare name
//! matches by prefix, so a raw string is one typo or `unwrap_or_default()` away
//! from acting on somebody else's session.

use super::TaskId;
use std::fmt;

/// A task's tmux session name. Only [`SessionName::for_task`] builds one, so it
/// is never empty and never holds tmux's target separators (`:` and `.`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionName(String);

impl SessionName {
    pub fn for_task(id: TaskId) -> Self {
        Self(format!("kanban-{id}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The exact-match target for commands that take a session (`has-session`,
    /// `kill-session`, `attach`): `=name`, which tmux never prefix-matches.
    pub fn target(&self) -> String {
        format!("={}", self.0)
    }

    /// The exact-match target for commands that take a window or pane but should
    /// act on the session (`show-options`, `new-window`): `=name:`. A bare
    /// `=name` is not resolved by those commands.
    pub fn window_target(&self) -> String {
        format!("={}:", self.0)
    }
}

impl fmt::Display for SessionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The windows kanban manages inside a task's session. A window kanban did not
/// create cannot be named, so it cannot be targeted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Window {
    /// Where the supervised agent runs.
    Agent,
}

impl Window {
    pub fn name(self) -> &'static str {
        match self {
            Window::Agent => "claude",
        }
    }
}

/// One window in one task's session. It always names a window, so acting on a
/// window can never fall through to the whole session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowTarget {
    pub session: SessionName,
    pub window: Window,
}

impl WindowTarget {
    pub fn agent(id: TaskId) -> Self {
        Self { session: SessionName::for_task(id), window: Window::Agent }
    }

    /// `=session:=window`: exact on both halves.
    pub fn target(&self) -> String {
        format!("{}={}", self.session.window_target(), self.window.name())
    }
}

/// A command line that is never empty. Handed an empty command, `new-window`
/// would quietly start the default shell, and kanban would record it as the
/// agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argv {
    program: String,
    args: Vec<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("empty launch command")]
pub struct EmptyArgv;

impl Argv {
    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Program then arguments, as one sequence.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.program.as_str()).chain(self.args.iter().map(String::as_str))
    }
}

impl TryFrom<Vec<String>> for Argv {
    type Error = EmptyArgv;
    fn try_from(mut v: Vec<String>) -> Result<Self, EmptyArgv> {
        if v.is_empty() {
            return Err(EmptyArgv);
        }
        let program = v.remove(0);
        Ok(Self { program, args: v })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_name_is_derived_from_the_task_id() {
        let s = SessionName::for_task(TaskId::new(15));
        assert_eq!(s.as_str(), "kanban-task-0015");
        assert_eq!(s.target(), "=kanban-task-0015");
        assert_eq!(s.window_target(), "=kanban-task-0015:");
    }

    #[test]
    fn the_agent_window_target_is_exact_on_both_halves() {
        assert_eq!(WindowTarget::agent(TaskId::new(1)).target(), "=kanban-task-0001:=claude");
    }

    #[test]
    fn an_empty_command_is_not_an_argv() {
        assert_eq!(Argv::try_from(Vec::new()), Err(EmptyArgv));
        let a = Argv::try_from(vec!["kanban".to_string(), "agent".to_string()]).unwrap();
        assert_eq!(a.program(), "kanban");
        assert_eq!(a.iter().collect::<Vec<_>>(), ["kanban", "agent"]);
    }
}
