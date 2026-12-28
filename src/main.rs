use clap::Parser as _;
use kanban::cli::{Cli, Command};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    // Usage errors exit 64 (EX_USAGE), not clap's default 2: for the document
    // commands, 2 means "conflict", and an agent must be able to tell them apart.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let code = if e.use_stderr() { 64 } else { 0 };
            let _ = e.print();
            std::process::exit(code);
        }
    };
    // The document commands need no workspace: the supervisor knows the task.
    if let Some(Command::Description { op } | Command::Notes { op }) = &cli.command {
        use kanban::model::proto::DocKind;
        use std::io::IsTerminal as _;
        let doc = match cli.command {
            Some(Command::Description { .. }) => DocKind::Description,
            _ => DocKind::Notes,
        };
        let sock = std::env::var(kanban::agent::channel::SOCK_ENV).ok();
        let stdin = std::io::stdin();
        let tty = stdin.is_terminal();
        let code = kanban::agent::channel::run_cli(
            doc,
            (*op).into(),
            sock.as_deref(),
            &mut stdin.lock(),
            tty,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
        std::process::exit(code);
    }
    // The daemon logs to daemon.log, so let its lifecycle (listening, restarting
    // into an upgrade, refusing a broken one) and warnings through by default.
    // Everything else stays at errors only: the TUI shares this stdout.
    let is_daemon = matches!(cli.command, Some(Command::Daemon { .. }));
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(if is_daemon { "info" } else { "error" })
    });
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(!is_daemon).init();
    let root = match cli.root {
        Some(root) => root,
        None => default_root()?,
    };
    let command = cli.command.unwrap_or(Command::Start {
        addr: kanban::controller::server::DEFAULT_ADDR.parse()?,
    });
    match command {
        Command::Init => {
            kanban::controller::store::init_workspace(&root)?;
            println!("initialized workspace at {}", root.display());
            Ok(())
        }
        Command::Daemon { addr } => {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(kanban::controller::server::serve(root, addr))
        }
        Command::Start { addr } => kanban::start::run(&root, addr),
        Command::Stop => {
            let addr = kanban::controller::server::daemon_addr(&root);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            if rt.block_on(kanban::controller::server::shutdown(&addr))? {
                println!("stopped daemon on {addr}");
            } else {
                println!("no daemon running on {addr}");
            }
            Ok(())
        }
        Command::Tui { daemon } => {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(kanban::tui::run::run(daemon))
        }
        Command::Activity => {
            use kanban::controller::activity::ActivityKind;
            let evs = kanban::controller::activity::load(&root)?;
            for e in &evs {
                let kind = match &e.kind {
                    ActivityKind::Interruption { reason } => format!("interruption ({reason:?})"),
                    ActivityKind::Steer => "steer".to_string(),
                    ActivityKind::ProfileChanged { from, to } => {
                        format!("profile-changed {} -> {to}", from.as_deref().unwrap_or("(none)"))
                    }
                };
                println!("{}  {}  {}  {kind}", e.observed_at, e.task, e.profile);
            }
            let summary = kanban::controller::activity::summary(&evs);
            println!("\ninterruptions per task:");
            if summary.interruptions_per_task.is_empty() {
                println!("  (none)");
            }
            for (task, count) in &summary.interruptions_per_task {
                println!("  {task}: {count}");
            }
            Ok(())
        }
        Command::Agent { session, command } => {
            let id: kanban::model::TaskId = session.parse()
                .map_err(|_| anyhow::anyhow!("invalid --session task id: {session}"))?;
            let code = kanban::agent::supervise::run(&root, id, &command)?;
            std::process::exit(code);
        }
        Command::Description { .. } | Command::Notes { .. } => unreachable!("handled before the workspace is resolved"),
        Command::Hook { event, session } => {
            use std::io::Read;
            let id: kanban::model::TaskId = session.parse()
                .map_err(|_| anyhow::anyhow!("invalid --session task id: {session}"))?;
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf).ok();
            // No doorbell: the agent owns state and pokes when it changes. A hook
            // only records the activity log and the session metadata, neither of
            // which the board renders.
            kanban::controller::events::record_hook(&root, id, &event, &buf)
        }
    }
}

/// One board per user, wherever the command is run from: `~/.kanban`.
fn default_root() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("HOME is not set; pass --root to choose a workspace"))?;
    Ok(PathBuf::from(home).join(".kanban"))
}
