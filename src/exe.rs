//! The path of the running kanban binary, for commands that call back into it
//! (the agent supervisor, hook commands, the spawned daemon).

use std::path::PathBuf;

/// What Linux appends to `/proc/self/exe` once the running binary is unlinked.
const DELETED_SUFFIX: &str = " (deleted)";

/// The running binary's path, or an error if that path no longer runs anything.
///
/// A long-lived daemon outlives package upgrades: the upgrade unlinks the binary
/// it started from, and `current_exe()` (a readlink of `/proc/self/exe`) then
/// returns `/usr/bin/kanban (deleted)`. Baking that into a launch command makes
/// tmux exec a path that doesn't exist, so the session dies at birth and the
/// failure only shows later as "can't find session". Refuse up front instead,
/// with a message saying how to recover.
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
            "kanban daemon is running a binary that has since been replaced ({original} was \
             upgraded or removed); restart it with `kanban stop` then `kanban start`"
        ),
        None => anyhow::bail!("the running kanban binary is gone ({shown}); reinstall kanban and restart it"),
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
    fn a_replaced_binary_names_the_original_path_and_the_fix() {
        let err = check(PathBuf::from("/nonexistent/kanban (deleted)")).unwrap_err().to_string();
        assert!(err.contains("/nonexistent/kanban was upgraded or removed"), "{err}");
        assert!(!err.contains("(deleted)"), "{err}");
        assert!(err.contains("kanban stop"), "{err}");
    }

    #[test]
    fn a_missing_binary_without_the_marker_is_still_an_error() {
        let err = check(PathBuf::from("/nonexistent/kanban")).unwrap_err().to_string();
        assert!(err.contains("/nonexistent/kanban"), "{err}");
    }
}
