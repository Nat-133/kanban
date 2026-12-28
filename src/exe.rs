//! The path of the running kanban binary, for commands that call back into it
//! (the agent supervisor, hook commands, the spawned daemon), and detection of
//! that binary being replaced under a long-running process.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// What Linux appends to `/proc/self/exe` once the running binary is unlinked.
const DELETED_SUFFIX: &str = " (deleted)";

/// How long a preflight run of a new binary may take before it counts as broken.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(5);

/// The running binary's path, or an error if that path no longer runs anything.
///
/// A long-lived daemon outlives package upgrades: the upgrade unlinks the binary
/// it started from, and `current_exe()` (a readlink of `/proc/self/exe`) then
/// returns `/usr/bin/kanban (deleted)`. Baking that into a launch command makes
/// tmux exec a path that doesn't exist, so the session dies at birth and the
/// failure only shows later as "can't find session". Refuse up front instead.
///
/// The message reports what happened rather than prescribing a fix: it is shown
/// by whichever client asked, which need not be on the daemon's machine.
pub fn self_exe() -> anyhow::Result<PathBuf> {
    let path = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot locate the running kanban binary: {e}"))?;
    check(path)
}

fn check(path: PathBuf) -> anyhow::Result<PathBuf> {
    if path.exists() {
        return Ok(path);
    }
    let shown = path.to_string_lossy();
    match shown.strip_suffix(DELETED_SUFFIX) {
        Some(original) => anyhow::bail!(
            "kanban binary at {original} was replaced and this process has not restarted into it; \
             not launching agents"
        ),
        None => anyhow::bail!("kanban binary at {shown} is gone; not launching agents"),
    }
}

/// The path the running binary was started from, if that file has since been
/// unlinked (replaced by an upgrade, or removed). None while it is current.
fn replaced_original() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    if path.exists() {
        return None;
    }
    path.to_string_lossy().strip_suffix(DELETED_SUFFIX).map(PathBuf::from)
}

/// Identity of the file at a path, to tell when an install has stopped changing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    ino: u64,
    len: u64,
    mtime_ns: i128,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::metadata(path).ok()?;
        Some(Self { ino: m.ino(), len: m.len(), mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128 })
    }
}

/// What the watcher makes of the binary on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upgrade {
    /// The running binary is still the installed one.
    Current,
    /// A replacement appeared and hasn't been seen unchanged across two polls.
    Settling,
    /// A replacement is in place, settled, and accepted our re-exec argv.
    Ready(PathBuf),
    /// The binary was replaced or removed and can't be restarted into; the
    /// message says why. Rechecked once the file on disk changes again.
    Unusable(String),
}

/// Polls for the running binary being replaced, and decides when it is safe to
/// restart into the replacement.
///
/// A replacement must be seen unchanged on two consecutive polls (pacman
/// installs atomically, but a hand-rolled `rm && cp` doesn't), then pass a
/// preflight. A replacement that fails the preflight is not retried until the
/// file changes, so a broken install doesn't spawn a probe every poll.
#[derive(Debug, Default)]
pub struct UpgradeWatch {
    seen: Option<Stamp>,
    rejected: Option<(Stamp, String)>,
}

impl UpgradeWatch {
    /// One poll. `preflight` checks a candidate binary; it runs at most once per
    /// distinct file.
    pub fn poll(&mut self, preflight: impl FnOnce(&Path) -> Result<(), String>) -> Upgrade {
        let Some(original) = replaced_original() else {
            self.seen = None;
            return Upgrade::Current;
        };
        let stamp = Stamp::of(&original);
        self.step(original, stamp, preflight)
    }

    fn step(
        &mut self,
        path: PathBuf,
        stamp: Option<Stamp>,
        preflight: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Upgrade {
        let Some(stamp) = stamp else {
            self.seen = None;
            return Upgrade::Unusable(format!("kanban binary at {} was removed", path.display()));
        };
        if let Some((rejected, why)) = &self.rejected {
            if *rejected == stamp {
                return Upgrade::Unusable(why.clone());
            }
        }
        if self.seen != Some(stamp) {
            self.seen = Some(stamp);
            return Upgrade::Settling;
        }
        match preflight(&path) {
            Ok(()) => Upgrade::Ready(path),
            Err(why) => {
                let why = format!("kanban binary at {} was replaced, but the new one {why}", path.display());
                self.rejected = Some((stamp, why.clone()));
                Upgrade::Unusable(why)
            }
        }
    }
}

/// Check that `exe` accepts `args` by running it with `--help` appended. clap
/// validates every flag and value before it acts on `--help`, so this tests the
/// exact argv a re-exec would pass, against the new binary, without side effects.
pub fn preflight(exe: &Path, args: &[std::ffi::OsString]) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(exe)
        .args(args)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not be run ({e})"))?;
    let deadline = std::time::Instant::now() + PREFLIGHT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    use std::io::Read as _;
                    let _ = e.read_to_string(&mut err);
                }
                return Err(match err.lines().map(str::trim).find(|l| !l.is_empty()) {
                    Some(first) => format!("rejected the daemon's arguments ({status}): {first}"),
                    None => format!("rejected the daemon's arguments ({status})"),
                });
            }
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("did not answer within {PREFLIGHT_TIMEOUT:?}"));
            }
            Err(e) => return Err(format!("could not be waited on ({e})")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_binary_is_returned_as_is() {
        let me = std::env::current_exe().unwrap();
        assert_eq!(check(me.clone()).unwrap(), me);
    }

    #[test]
    fn a_replaced_binary_names_the_original_path_and_prescribes_nothing() {
        let err = check(PathBuf::from("/nonexistent/kanban (deleted)")).unwrap_err().to_string();
        assert!(err.contains("/nonexistent/kanban was replaced"), "{err}");
        assert!(!err.contains("(deleted)"), "{err}");
        assert!(!err.contains("kanban stop"), "reports, doesn't prescribe: {err}");
    }

    #[test]
    fn a_missing_binary_without_the_marker_is_still_an_error() {
        let err = check(PathBuf::from("/nonexistent/kanban")).unwrap_err().to_string();
        assert!(err.contains("/nonexistent/kanban"), "{err}");
    }

    fn stamp(ino: u64) -> Option<Stamp> {
        Some(Stamp { ino, len: 10, mtime_ns: 1 })
    }

    fn path() -> PathBuf {
        PathBuf::from("/usr/bin/kanban")
    }

    #[test]
    fn a_replacement_is_ready_only_once_it_holds_still() {
        let mut w = UpgradeWatch::default();
        assert_eq!(w.step(path(), stamp(1), |_| panic!("too early")), Upgrade::Settling);
        assert_eq!(w.step(path(), stamp(2), |_| panic!("changed")), Upgrade::Settling);
        assert_eq!(w.step(path(), stamp(2), |_| Ok(())), Upgrade::Ready(path()));
    }

    #[test]
    fn a_rejected_replacement_is_not_probed_again_until_it_changes() {
        let mut w = UpgradeWatch::default();
        w.step(path(), stamp(1), |_| panic!());
        let first = w.step(path(), stamp(1), |_| Err("rejected the daemon's arguments".into()));
        assert!(matches!(&first, Upgrade::Unusable(m) if m.contains("rejected")), "{first:?}");
        assert_eq!(w.step(path(), stamp(1), |_| panic!("re-probed")), first);
        // A fresh install is a new file: settle, then probe it.
        assert_eq!(w.step(path(), stamp(2), |_| panic!()), Upgrade::Settling);
        assert_eq!(w.step(path(), stamp(2), |_| Ok(())), Upgrade::Ready(path()));
    }

    #[test]
    fn a_removed_binary_is_unusable() {
        let mut w = UpgradeWatch::default();
        assert!(matches!(w.step(path(), None, |_| panic!()), Upgrade::Unusable(m) if m.contains("removed")));
    }
}
