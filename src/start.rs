use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL: Duration = Duration::from_millis(50);

fn log_path(root: &Path) -> PathBuf {
    root.join("daemon.log")
}

/// Bring up a daemon on `addr` unless one is already listening, then run the TUI
/// against it. The daemon is left running when the TUI exits, so agents keep
/// reporting and the next `kanban start` attaches straight away; `kanban stop`
/// ends it.
pub fn run(root: &Path, addr: SocketAddr) -> anyhow::Result<()> {
    crate::controller::store::ensure_workspace(root)?;
    let started = if is_listening(addr) { false } else { spawn_daemon(root, addr)?; true };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = rt.block_on(crate::tui::run::run(format!("http://{addr}")));
    if started {
        eprintln!("kanban: daemon left running on {addr} (log: {}); `kanban stop` to stop it",
            log_path(root).display());
    }
    result
}

fn is_listening(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, READY_POLL).is_ok()
}

/// Kills a daemon that never came up, so a failed start leaves nothing behind.
/// Once it is listening the guard is defused and the daemon outlives us.
struct Daemon(Option<Child>);

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_daemon(root: &Path, addr: SocketAddr) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt as _;
    let log_path = log_path(root);
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
    let child = Command::new(std::env::current_exe()?)
        .arg("--root")
        .arg(root)
        .arg("daemon")
        .arg("--addr")
        .arg(addr.to_string())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group, so a Ctrl-C in the TUI's terminal or the
        // terminal closing (both signal the foreground group) don't reach it.
        .process_group(0)
        .spawn()?;
    let mut daemon = Daemon(Some(child));
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let child = daemon.0.as_mut().expect("guard is armed until return");
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("daemon exited ({status}) before listening; see {}", log_path.display());
        }
        if is_listening(addr) {
            daemon.0 = None; // up: let it outlive us
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("daemon not listening on {addr} after {READY_TIMEOUT:?}; see {}", log_path.display());
        }
        std::thread::sleep(READY_POLL);
    }
}
