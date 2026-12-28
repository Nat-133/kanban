//! The command line, and the invocations kanban writes down for a later binary
//! to run.
//!
//! Several kanban processes are started by a *different* build from the one
//! that wrote their command line: the daemon re-execs into an upgraded binary
//! with [`daemon_args`], and every session bakes [`agent_args`] and
//! [`hook_args`] into `session.yaml` and its hook settings, which outlive
//! upgrades. Those argv shapes are therefore a cross-version contract. Change
//! them only in ways an older writer stays compatible with (add optional flags;
//! never rename or remove one), and keep the pinning tests below passing.

use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use crate::model::TaskId;

#[derive(Parser)]
#[command(name = "kanban", version)]
pub struct Cli {
    /// Workspace root (the .kanban directory). Defaults to ~/.kanban.
    #[arg(long, global = true)]
    pub root: Option<PathBuf>,
    /// With no command, does `start`.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create the workspace layout and a default board.
    Init,
    /// Run the controller daemon.
    Daemon {
        #[arg(long, default_value = "127.0.0.1:7777")]
        addr: SocketAddr,
    },
    /// Run the terminal UI, starting the daemon in the background if it isn't
    /// running. The daemon keeps running after the UI exits. The default command.
    Start {
        #[arg(long, default_value = "127.0.0.1:7777")]
        addr: SocketAddr,
    },
    /// Stop the background daemon.
    Stop,
    /// Launch the terminal UI (connects to a running daemon).
    Tui {
        #[arg(long, default_value = "http://127.0.0.1:7777")]
        daemon: String,
    },
    /// Show the human-involvement activity log and summary counts.
    Activity,
    /// Internal: supervise an agent process and report its state.
    Agent {
        /// The task id whose session this agent belongs to.
        #[arg(long)]
        session: String,
        /// The agent command, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Internal: called by Claude Code hooks to record a worker event.
    Hook {
        /// The event name (e.g. notification, stop, session-start).
        event: String,
        /// The task id whose session this hook belongs to.
        #[arg(long)]
        session: String,
    },
}

/// Arguments (after the program) that run the daemon for `root` on `addr`.
/// Used by `kanban start` to spawn it and by the daemon to re-exec itself.
pub fn daemon_args(root: &Path, addr: SocketAddr) -> Vec<OsString> {
    vec!["--root".into(), root.into(), "daemon".into(), "--addr".into(), addr.to_string().into()]
}

/// Arguments (after the program) that supervise session `id`'s agent. The agent
/// command itself follows the trailing `--`.
pub fn agent_args(root: &str, id: TaskId) -> Vec<String> {
    ["agent", "--root", root, "--session", &id.to_string(), "--"].map(String::from).to_vec()
}

/// Arguments (after the program) that record hook `event` for session `id`.
pub fn hook_args(event: &str, root: &str, id: TaskId) -> Vec<String> {
    ["hook", event, "--root", root, "--session", &id.to_string()].map(String::from).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<I: Into<OsString>>(args: impl IntoIterator<Item = I>) -> Cli {
        let argv = std::iter::once(OsString::from("kanban")).chain(args.into_iter().map(Into::into));
        Cli::try_parse_from(argv).expect("the contract argv must parse")
    }

    #[test]
    fn daemon_args_parse_back_to_the_daemon_command() {
        let addr: SocketAddr = "127.0.0.1:7777".parse().unwrap();
        let cli = parse(daemon_args(Path::new("/w/.kanban"), addr));
        assert_eq!(cli.root.as_deref(), Some(Path::new("/w/.kanban")));
        assert!(matches!(cli.command, Some(Command::Daemon { addr: a }) if a == addr));
    }

    #[test]
    fn agent_args_parse_back_to_the_supervisor() {
        let mut args = agent_args("/w/.kanban", TaskId::new(7));
        args.extend(["claude".to_string(), "--model".to_string(), "opus".to_string()]);
        let cli = parse(args);
        assert_eq!(cli.root.as_deref(), Some(Path::new("/w/.kanban")));
        match cli.command {
            Some(Command::Agent { session, command }) => {
                assert_eq!(session, "task-0007");
                assert_eq!(command, ["claude", "--model", "opus"]);
            }
            _ => panic!("not an agent command"),
        }
    }

    #[test]
    fn hook_args_parse_back_to_the_hook() {
        let cli = parse(hook_args("session-end", "/w/.kanban", TaskId::new(7)));
        assert_eq!(cli.root.as_deref(), Some(Path::new("/w/.kanban")));
        assert!(matches!(cli.command,
            Some(Command::Hook { event, session }) if event == "session-end" && session == "task-0007"));
    }

    /// The exact invocations already written into live sessions and spawned by
    /// released builds. A new build must keep accepting them.
    #[test]
    fn invocations_written_by_released_builds_still_parse() {
        parse(["--root", "/w/.kanban", "daemon", "--addr", "127.0.0.1:7777"]);
        parse(["agent", "--root", "/w/.kanban", "--session", "task-0001", "--", "claude"]);
        parse(["hook", "stop", "--root", "/w/.kanban", "--session", "task-0001"]);
    }
}
