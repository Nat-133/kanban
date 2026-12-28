use crate::controller::store;
use crate::model::{
    ApiVersion, Metadata, Task, TaskId, WorkerConfig, WorkerSession, WorkerSessionKind,
    WorkerSessionSpec,
};
use std::path::{Path, PathBuf};

/// Launches a prepared worker session in a terminal/multiplexer.
pub trait Launcher {
    /// `session_name` is the resolved terminal session name (e.g. the tmux session).
    fn launch(&self, session: &WorkerSession, session_name: &str) -> anyhow::Result<()>;
    /// Best-effort teardown of a running session. Tearing down a session that is
    /// already gone is not an error.
    fn kill(&self, session_name: &str);
    /// Whether the named terminal session is currently running. The controller
    /// never owns the worker process, so this probe is the only way to tell a
    /// live agent from one the machine killed underneath us.
    fn is_alive(&self, session_name: &str) -> bool;
}

/// Real launcher: starts a detached tmux session running the worker command.
pub struct TmuxLauncher;

impl Launcher for TmuxLauncher {
    fn launch(&self, session: &WorkerSession, session_name: &str) -> anyhow::Result<()> {
        let mut cmd = std::process::Command::new("tmux");
        cmd.arg("new-session").arg("-d").arg("-s").arg(session_name);
        if let Some(workdir) = &session.spec.workdir {
            cmd.arg("-c").arg(workdir);
        }
        cmd.args(&session.spec.command);
        let status = cmd.status()?;
        if !status.success() {
            anyhow::bail!("tmux new-session failed with status {status}");
        }
        Ok(())
    }

    fn kill(&self, session_name: &str) {
        let _ = std::process::Command::new("tmux")
            .arg("kill-session")
            .arg("-t")
            .arg(session_name)
            .status();
    }

    fn is_alive(&self, session_name: &str) -> bool {
        // `has-session` exits non-zero for an unknown session. A tmux that fails
        // to run at all (not installed, no server) also lands here as "not
        // alive", which is the truthful answer: nothing is running.
        std::process::Command::new("tmux")
            .arg("has-session")
            .arg("-t")
            .arg(format!("={session_name}")) // exact match, not a prefix
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Claude Code's global config, where it records which folders are trusted.
#[cfg(not(test))]
fn claude_config_path() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir).join(".claude.json")),
        _ => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude.json")),
    }
}

/// Mark `dir` as trusted in Claude's config (`projects[dir].hasTrustDialogAccepted`),
/// which also covers every folder below it. Trust only lets Claude load a folder's
/// own project config; what a session may touch is still its permissions.
/// No-op when already trusted; never rewrites a file it can't parse.
pub fn trust_dir(config: &Path, dir: &Path) -> anyhow::Result<()> {
    use serde_json::{json, Value};
    let mut root: Value = serde_json::from_str(&std::fs::read_to_string(config)?)?;
    let projects = root.as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", config.display()))?
        .entry("projects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("projects in {} is not an object", config.display()))?;
    let entry = projects.entry(dir.display().to_string()).or_insert_with(|| json!({}));
    let entry = entry.as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("project entry in {} is not an object", config.display()))?;
    if entry.get("hasTrustDialogAccepted") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    entry.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));

    // Write beside the original and rename over it, keeping its permissions: the
    // file holds account details and is normally private to the user.
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = std::fs::metadata(config)?.permissions().mode();
    let tmp = config.with_file_name(".claude.json.kanban-tmp");
    let _ = std::fs::remove_file(&tmp); // `mode` only applies to a new file
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(&root)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, config)?;
    Ok(())
}

/// Prepare the per-task worker session workspace and build the `WorkerSession` value.
///
/// Pure filesystem prep: creates the session directory and hook subdirectories,
/// symlinks each allowlisted context file into `work/` (never the task's own
/// description or notes, which the agent reaches through `kanban description|notes`),
/// writes `handoff.md` with the current description in it, and assembles the launch
/// command. Does NOT launch anything and does NOT persist
/// `session.yaml`.
pub fn prepare_session(
    root: &Path,
    task: &Task,
    worker_name: &str,
    worker: &WorkerConfig,
    base_dirs: &[String],
    context: &crate::model::PermissionContext,
) -> anyhow::Result<WorkerSession> {
    let id: TaskId = task.metadata.name.parse().map_err(|_| {
        anyhow::anyhow!("task metadata.name is not a valid task id: {}", task.metadata.name)
    })?;
    // Resolve the binary that agents and hooks call back into before touching the
    // filesystem: if it has been replaced under a long-running daemon, refuse the
    // handoff outright rather than leave a half-built session behind.
    let exe = crate::exe::self_exe()?.display().to_string();
    let sdir = root.join("sessions").join(id.to_string());
    // The session dir is the control plane (state.yaml, session.yaml, hooks/) and is
    // NOT writable by the agent. The agent gets a nested work/ sandbox: its cwd and
    // the only path on its allowlist, holding the handoff and context it may touch.
    std::fs::create_dir_all(sdir.join("hooks"))?;
    std::fs::create_dir_all(sdir.join("work/scratch"))?;
    // Canonicalize to an absolute path: the worker runs with the work dir (or the
    // repo) as its cwd, so the `--settings` and `--add-dir` paths derived from it
    // must be absolute or they won't resolve. A relative `--root` would otherwise
    // launch a worker that dies instantly on a missing settings file.
    let sdir = std::fs::canonicalize(&sdir)?;
    let work = sdir.join("work");
    // Trust <root>/sessions once (it covers every task's work/), so a fresh worker starts
    // straight into its first prompt instead of Claude's trust dialog. Tests call
    // this too, and must not write to the real Claude config.
    #[cfg(not(test))]
    if Path::new(&worker.command).file_name().is_some_and(|n| n == "claude") {
        if let Err(e) = claude_config_path().map_or(Ok(()), |c| trust_dir(&c, &sdir.parent().unwrap_or(&sdir))) {
            tracing::warn!(error = %e, "could not pre-trust the sessions dir; Claude will ask");
        }
    }

    // The task's own documents are never linked into work/: the agent reads and
    // replaces them through `kanban description|notes`, and a link would only
    // invite a write that Claude's tools refuse. Clear links an older build left.
    let docs = [&task.spec.description_ref, &task.spec.notes_ref];
    for doc in docs {
        if let Some(name) = Path::new(doc).file_name() {
            let link = work.join(name);
            if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
                let _ = std::fs::remove_file(&link);
            }
        }
    }

    // symlink each allowlisted context file (relative to the task dir) into work/
    for entry in &task.spec.context.include {
        if docs.iter().any(|d| Path::new(d.as_str()) == Path::new(entry)) {
            // Included in the handoff, or read with `kanban notes get`, instead.
            continue;
        }
        let src = store::task_dir(root, id).join(entry);
        let src_abs = match std::fs::canonicalize(&src) {
            Ok(p) => p,
            Err(_) => {
                tracing::warn!(entry = %entry, "allowlisted context file not found; skipping symlink");
                continue;
            }
        };
        let name = match Path::new(entry).file_name() {
            Some(n) => n.to_owned(),
            None => continue,
        };
        let link = work.join(&name);
        let _ = std::fs::remove_file(&link); // idempotent: clear any stale link
        std::os::unix::fs::symlink(&src_abs, &link)?;
    }

    // The long-form description is authored during the session (the scoping
    // phase). It is not created here: an absent file means "not scoped yet", and
    // whatever already exists is carried in the handoff itself.
    let description = store::load_doc(root, id, &task.spec.description_ref)?;

    // handoff.md (a read material for the agent, so it lives in work/)
    std::fs::write(work.join("handoff.md"), render_handoff(task, &work, &exe, description.as_deref()))?;

    // command: worker.command + substituted args + one --add-dir per expanded base dir
    let task_id = id.to_string();
    let repo = task.spec.repo.as_deref();
    let mut command = vec![worker.command.clone()];
    for arg in &worker.args {
        command.push(substitute(arg, &task_id, repo));
    }
    // Always allowlist the work/ sandbox by absolute path — and only that, never the
    // control-plane session dir. When a task has a repo the worker's cwd is the repo,
    // so a relative `--add-dir` would resolve there and the worker couldn't read its
    // own handoff.md.
    command.push("--add-dir".to_string());
    command.push(work.display().to_string());
    for entry in base_dirs {
        for path in expand_base_dir(entry) {
            command.push("--add-dir".to_string());
            command.push(path.display().to_string());
        }
    }

    // Per-session Claude Code hooks settings: each event calls back into `kanban hook`.
    let root_abs = std::fs::canonicalize(root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| root.display().to_string());
    let matched = |name: &str, matcher: &str| {
        serde_json::json!([{
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": std::iter::once(exe.clone())
                    .chain(crate::cli::hook_args(name, &root_abs, id))
                    .collect::<Vec<_>>()
                    .join(" "),
            }]
        }])
    };
    let mk = |name: &str| matched(name, "");
    // Permissions are ADDITIVE alongside hooks. mcp/egress are intentionally not
    // wired here.
    // TODO(later thread): wire context.mcp into MCP config
    // The document commands are how the agent records its work, so they are
    // allowed whatever the profile says about Bash in general.
    let mut allow = context.allow.clone();
    for cmd in [exe.as_str(), "kanban"] {
        for doc in ["description", "notes"] {
            allow.push(format!("Bash({cmd} {doc}:*)"));
        }
    }
    let settings = serde_json::json!({
        "permissions": {
            "allow": allow,
            "ask": context.ask,
            "deny": context.deny,
        },
        // The agent reports its own state, so hooks carry only what it cannot
        // see: the transcript path, and the human-involvement facts behind the
        // activity log.
        "hooks": {
            "Notification": mk("notification"),
            "Stop": mk("stop"),
            "UserPromptSubmit": mk("user-prompt-submit"),
            "SessionEnd": mk("session-end"),
        },
    });
    let settings_path = sdir.join("hooks/settings.json");
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
    // inject the flag right after the worker command (index 0)
    command.insert(1, settings_path.display().to_string());
    command.insert(1, "--settings".to_string());

    // Pinned here because the user's own Claude settings don't reliably win for a
    // supervised launch. A `--model` the worker's args already carry is left alone.
    let mut flags_end = 3;
    if !command.iter().any(|a| a == "--model" || a.starts_with("--model=")) {
        command.insert(flags_end, worker.model.clone().unwrap_or_else(|| DEFAULT_MODEL.to_string()));
        command.insert(flags_end, "--model".to_string());
        flags_end += 2;
    }

    // Seed Claude's first turn with the task, otherwise it launches into an idle
    // interactive session and never reads the handoff. Insert it right after the
    // `--settings <path>` and `--model <m>` pairs: a leading positional
    // could be mistaken for the `[command]` subcommand slot, while a trailing one
    // would be swallowed by the variadic `--add-dir <dirs...>` that follows.
    command.insert(flags_end, initial_prompt(&work));

    // Run the worker under the supervisor, not directly: an agent reports its own
    // state, which means something has to be the worker's parent and outlive its
    // status changes. Everything after `--` is the worker command untouched, so
    // `worker_cmd_start` is the only thing that needs to know about the wrapper.
    let mut supervised = vec![exe.clone()];
    supervised.extend(crate::cli::agent_args(&root_abs, id));
    supervised.extend(command);
    let command = supervised;

    // workdir is always the agent's own sandbox, never the task's repo. Starting a
    // worker inside the shared checkout is what let two tasks commit over each
    // other and switch branches under each other; `spec.repo` now only says which
    // repo the task is about, and the handoff tells the agent to take a worktree
    // of it under work/.
    let workdir = work.clone();

    Ok(WorkerSession {
        api_version: ApiVersion::V1Alpha1,
        kind: WorkerSessionKind::WorkerSession,
        metadata: Metadata {
            name: format!("{id}-{worker_name}"),
            creation_timestamp: None,
            labels: Default::default(),
        },
        spec: WorkerSessionSpec {
            task_ref: id,
            worker: worker_name.to_string(),
            workspace: sdir,
            workdir: Some(workdir),
            command,
            session_name: Some(substitute(&worker.terminal.session_name, &id.to_string(), task.spec.repo.as_deref())),
        },
        status: Default::default(),
    })
}

const DEFAULT_MODEL: &str = "opus";

/// Opening words of the seeded first turn. Stable enough to recognise the prompt
/// in an already-built command, so a resume can drop it.
pub const INITIAL_PROMPT_PREFIX: &str = "Read the task handoff at ";

/// Index of the worker binary within a launch command — the first entry past the
/// supervisor's own `--` separator. Anything that rewrites the worker's arguments
/// must position itself relative to this, or it hands them to the supervisor
/// instead.
pub fn worker_cmd_start(command: &[String]) -> usize {
    match command.iter().position(|a| a == "--") {
        Some(sep) => sep + 1,
        // Unsupervised, so the worker leads its own command.
        None => 0,
    }
}

/// The first turn a freshly launched agent is given.
pub fn initial_prompt(work: &Path) -> String {
    format!(
        "{INITIAL_PROMPT_PREFIX}{} and start working on the task it describes, \
         following the instructions in that file.",
        work.join("handoff.md").display()
    )
}

/// Tie handoff together: prepare the session, launch it, persist `session.yaml`,
/// and record the session ref on the task. Unknown worker -> error.
///
/// Creates a session from scratch, so it is only ever right for a task that has
/// none: preparing again would overwrite `session.yaml` with an empty status and
/// drop the session id every later resume needs. Callers go through
/// `apply::ensure_session`, which picks this path only when there is nothing to
/// revive.
pub fn handoff(root: &Path, task_id: TaskId, worker_name: &str, launcher: &dyn Launcher) -> anyhow::Result<()> {
    let cfg = store::load_config(root)?;
    let worker = cfg.workers.get(worker_name)
        .ok_or_else(|| anyhow::anyhow!("unknown worker: {worker_name}"))?;
    let mut task = store::load_task(root, task_id)?;
    let context = cfg.context_for(task.spec.profile.as_deref());
    let session = prepare_session(root, &task, worker_name, worker, &cfg.agents.base_dirs, &context)?;
    let session_name = substitute(&worker.terminal.session_name, &task_id.to_string(), task.spec.repo.as_deref());
    launcher.launch(&session, &session_name)?;
    // Beat on the agent's behalf: the supervisor beats as its first act, but the
    // launch is asynchronous, and a session with no beat at all reads as dead.
    store::write_heartbeat(root, task_id, time::OffsetDateTime::now_utc())?;
    store::save_session(root, &session)?;
    task.status.worker_session_ref = Some(session.metadata.name.clone());
    store::save_task(root, &task)?;
    Ok(())
}

/// The branch a task owns, a pure function of its id and title.
///
/// The id prefix is what makes it safe: agents left to name their own branches
/// converge on the obvious one and then commit over each other, whereas two task
/// ids cannot collide however alike their titles read.
pub fn branch_name(task: &Task) -> String {
    let mut slug = String::new();
    for c in task.spec.title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.extend(c.to_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(40).collect();
    let slug = slug.trim_end_matches('-');
    match slug {
        "" => task.metadata.name.clone(),
        s => format!("{}-{s}", task.metadata.name),
    }
}

fn render_handoff(task: &Task, work: &Path, exe: &str, description: Option<&str>) -> String {
    let mut s = String::new();
    s.push_str(&format!("# Task handoff: {}\n\n", task.metadata.name));
    s.push_str(&format!("## Title\n\n{}\n\n", task.spec.title));
    s.push_str(&format!("## Summary\n\n{}\n\n", task.spec.summary));
    s.push_str("## Description\n\n");
    match description.filter(|d| !d.trim().is_empty()) {
        Some(d) => {
            // Fenced so its headings don't merge into this document's; the fence
            // is longer than any backtick run inside it.
            let fence = "`".repeat(longest_backtick_run(d).max(2) + 1);
            s.push_str(&format!(
                "The current scope, as last written (`{exe} description get` prints it too):\n\n\
{fence}markdown\n{}\n{fence}\n\n",
                d.trim_end()
            ));
        }
        None => s.push_str(
            "This task has not been scoped yet: it has no description. Writing it is the \
first phase of this session.\n\n",
        ),
    }
    s.push_str("## Acceptance criteria\n\n");
    for c in &task.spec.acceptance_criteria {
        s.push_str(&format!("- {c}\n"));
    }
    s.push_str("\n## Allowed context\n\n");
    for c in &task.spec.context.include {
        s.push_str(&format!("- {c}\n"));
    }
    s.push_str(&format!(
        "\n## Instructions\n\n\
Work in two phases:\n\n\
1. **Scope.** Investigate the task and narrow it to a concrete, well-bounded \
piece of work. Write the finalised scope as the task description \
(`{exe} description set`).\n\
2. **Confirm.** When you believe the description is finalised, STOP and ask me \
to confirm before you begin implementing. Do not start implementing until I \
say to go.\n\
3. **Implement.** Once I confirm, carry out the work the description sets out.\n\n\
Work only on this task unless explicitly asked otherwise.\n\
Do not inspect unrelated task directories.\n\
Record useful findings in the task notes (`{exe} notes set`).\n",
    ));
    s.push_str(&render_workspace(work));
    s.push_str(&render_documents(exe));
    if let Some(repo) = &task.spec.repo {
        s.push_str(&render_delivery(task, work, repo, exe));
    }
    s
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// What the sandbox is, and that nothing in it outlives the task.
///
/// Where scratch goes is not said here: the supervisor points `TMPDIR` and
/// Claude Code's temp dir into `work/scratch` (see `agent::supervise::scratch_env`).
fn render_workspace(work: &Path) -> String {
    format!(
        "\n## Your workspace\n\n\
`{work}` is yours. Create, move and delete inside it as you like — it is the \
only writable path you have here; everything above it is the controller's. \
It is deleted when the task is archived: what must last goes in the task \
documents (below) or in commits.\n",
        work = work.display(),
    )
}

/// How the agent reads and replaces its task's description and notes.
fn render_documents(exe: &str) -> String {
    format!(
        "\n## Task documents\n\n\
The task's description and notes are kept by the controller, not in your \
workspace: there are no `description.md` or `notes.md` files to edit. Read and \
replace them with these commands, which know which task you are:\n\n\
```sh\n\
{exe} description get                  # print the current description\n\
{exe} description set <<'EOF'          # replace it with stdin\n\
...the whole new description...\n\
EOF\n\
{exe} notes get\n\
{exe} notes set <<'EOF'\n\
...the whole new notes...\n\
EOF\n\
```\n\n\
`set` replaces the whole document, so send the full text. Quote the heredoc \
delimiter (`'EOF'`) so nothing in the text is expanded. If it fails, the \
message on stderr says what to do; by exit code:\n\n\
- `2` conflict: the document changed since you last read or wrote it (the user \
may have edited it). Its current content is on stdout; merge your changes into \
it and `set` again.\n\
- `64` usage error (e.g. empty input) · `75` daemon unreachable or timed out: \
retry shortly, and after a timeout `get` first to check.\n\
- `69` no supervisor · `76` version mismatch · `77` caller rejected: tell the \
user.\n",
    )
}

/// The repo workflow: your own worktree, your own branch, ending in a draft PR.
fn render_delivery(task: &Task, work: &Path, repo: &str, exe: &str) -> String {
    let branch = branch_name(task);
    let tree = work.join("repo");
    format!(
        "\n## Delivery\n\n\
This task's repo is `{repo}`. Do not work in that checkout — other agents are in \
it. Take your own worktree:\n\n\
```sh\n\
cd {repo}\n\
git fetch origin\n\
base=$(git symbolic-ref --short refs/remotes/origin/HEAD)   # e.g. origin/main\n\
git worktree add -b {branch} {tree} \"$base\"\n\
cd {tree}\n\
```\n\n\
Fetch first, every time, and branch from the remote ref — a local `main` that has \
not been fetched since the last merge is the usual reason a task replays work that \
is already upstream. If `{tree}` already exists you are resuming: fetch, say what \
moved, and rebase only if you decide it is worth it.\n\n\
Commit as you go on `{branch}`. When the work is done, push it and open a draft \
PR:\n\n\
```sh\n\
git push -u origin {branch}\n\
gh pr create --draft\n\
```\n\n\
Then record the PR url in the task notes (`{exe} notes set`). A draft PR is where this task ends — do not \
mark it ready or merge it.\n",
        repo = repo,
        branch = branch,
        tree = tree.display(),
    )
}

/// Replace `{task_id}` and `{repo}` placeholders. Missing repo -> empty string.
pub fn substitute(template: &str, task_id: &str, repo: Option<&str>) -> String {
    template.replace("{task_id}", task_id).replace("{repo}", repo.unwrap_or(""))
}

/// Expand `~/` to $HOME (only a leading `~/`).
pub(crate) fn expand_tilde(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    s.to_string()
}

/// Expand one `agents.baseDirs` entry into concrete existing directories.
/// Supports `~` expansion and a trailing `/*` (immediate subdirectories).
/// Returns only paths that exist and are directories.
pub fn expand_base_dir(entry: &str) -> Vec<PathBuf> {
    let expanded = expand_tilde(entry);
    if let Some(parent) = expanded.strip_suffix("/*") {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(parent) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() { out.push(p); }
            }
        }
        out
    } else {
        let p = PathBuf::from(&expanded);
        if p.is_dir() { vec![p] } else { Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_task_id_and_repo() {
        assert_eq!(substitute(".kanban/sessions/{task_id}", "task-0001", Some("~/vcs/x")), ".kanban/sessions/task-0001");
        assert_eq!(substitute("{repo}", "task-0001", Some("/home/u/vcs/x")), "/home/u/vcs/x");
        assert_eq!(substitute("{repo}", "task-0001", None), "");
    }

    #[test]
    fn expands_base_dir_glob() {
        let dir = tempfile::tempdir().unwrap();
        let vcs = dir.path().join("vcs");
        std::fs::create_dir_all(vcs.join("repo-a")).unwrap();
        std::fs::create_dir_all(vcs.join("repo-b")).unwrap();
        std::fs::write(vcs.join("loose.txt"), "x").unwrap(); // not a dir -> excluded
        let pattern = format!("{}/*", vcs.display());
        let mut got = expand_base_dir(&pattern);
        got.sort();
        assert_eq!(got, vec![vcs.join("repo-a"), vcs.join("repo-b")]);
    }

    #[test]
    fn non_glob_base_dir_returns_itself_if_exists() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_path_buf();
        assert_eq!(expand_base_dir(&p.display().to_string()), vec![p]);
        assert!(expand_base_dir("/no/such/path/xyz").is_empty());
    }

    #[test]
    fn prepare_session_creates_workspace_symlinks_and_command() {
        use crate::controller::store;
        use crate::model::*;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task_dir = store::task_dir(&root, id);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("context.txt"), "hi").unwrap();
        let mut task = sample_task(id, "Do it");
        task.spec.context.include = vec!["context.txt".into()];
        store::save_task(&root, &task).unwrap();

        let cfg = store::load_config(&root).unwrap();
        let worker = cfg.workers.get("claude").unwrap();
        let ctx = crate::model::PermissionContext::builtin_default();
        let session = prepare_session(&root, &task, "claude", worker, &cfg.agents.base_dirs, &ctx).unwrap();

        let sdir = root.join("sessions").join(id.to_string());
        // control-plane files stay at the top; the agent works inside work/
        let work = sdir.join("work");
        assert!(work.is_dir(), "agent work/ sandbox should exist");
        assert!(work.join("handoff.md").exists());
        let link = work.join("context.txt");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "context.txt should be symlinked into work/");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "hi");
        let cmd = &session.spec.command;
        assert_eq!(cmd[worker_cmd_start(cmd)], "claude");
        assert!(cmd.iter().any(|a| a.contains(&format!("sessions/{id}"))));
        assert_eq!(session.spec.task_ref, id);
        assert_eq!(session.metadata.name, format!("{id}-claude"));
        // no repo set -> workdir is the session dir, and it must be absolute so the
        // relative-path-from-root launch bug can't recur
        assert!(session.spec.workdir.as_ref().unwrap().is_absolute());
    }

    #[test]
    fn prepare_session_allowlists_work_dir_not_control_plane() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let mut task = sample_task(id, "Do the thing");
        // A repo means cwd is the repo, so the agent's work/ sandbox (holding
        // handoff.md) must be allowlisted by absolute path.
        task.spec.repo = Some("~/vcs/whatever".into());
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = crate::model::PermissionContext::builtin_default();
        let session = prepare_session(&root, &task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();

        let work = session.spec.workspace.join("work").display().to_string();
        let sdir = session.spec.workspace.display().to_string();
        let cmd = &session.spec.command;
        let idx = cmd.iter().position(|a| a == &work)
            .unwrap_or_else(|| panic!("work dir {work} not allowlisted; cmd={cmd:?}"));
        assert_eq!(cmd[idx - 1], "--add-dir", "work dir must follow --add-dir; cmd={cmd:?}");
        // the control-plane session dir must NOT be allowlisted on its own
        assert!(!cmd.iter().any(|a| a == &sdir), "control-plane dir must not be allowlisted; cmd={cmd:?}");
    }

    #[test]
    fn prepare_session_seeds_an_initial_prompt_pointing_at_handoff() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "Do the thing");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = crate::model::PermissionContext::builtin_default();
        let session = prepare_session(&root, &task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();

        // Without an initial prompt the worker launches into an idle interactive
        // session: some command arg must point it at its handoff brief.
        let cmd = &session.spec.command;
        let handoff = session.spec.workspace.join("work").join("handoff.md").display().to_string();
        let idx = cmd.iter().position(|a| a.contains(&handoff))
            .unwrap_or_else(|| panic!("no initial prompt referencing {handoff}; cmd={cmd:?}"));
        // It must not be the final token: a trailing positional would be eaten by
        // the variadic `--add-dir <dirs...>` that precedes it.
        assert!(idx < cmd.len() - 1, "prompt must not be the last arg; cmd={cmd:?}");
    }

    #[test]
    fn the_launch_command_runs_the_agent_supervisor() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "x");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = crate::model::PermissionContext::builtin_default();
        let session = prepare_session(&root, &task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();

        let cmd = &session.spec.command;
        assert_eq!(cmd[1], "agent", "the supervisor runs claude, not the other way round");
        assert!(cmd.contains(&"--session".to_string()));
        // Everything after the separator is the worker command, untouched.
        assert_eq!(cmd[worker_cmd_start(cmd)], "claude");
    }

    fn launch_command(edit: impl FnOnce(&mut crate::model::WorkerConfig)) -> Vec<String> {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let task = sample_task(TaskId::new(1), "x");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let mut worker = cfg.workers.get("claude").unwrap().clone();
        edit(&mut worker);
        let ctx = crate::model::PermissionContext::builtin_default();
        prepare_session(&root, &task, "claude", &worker, &cfg.agents.base_dirs, &ctx)
            .unwrap().spec.command
    }

    fn model_of(cmd: &[String]) -> Vec<&String> {
        cmd.iter().zip(cmd.iter().skip(1)).filter(|(f, _)| *f == "--model").map(|(_, v)| v).collect()
    }

    #[test]
    fn the_worker_defaults_to_opus_ahead_of_the_prompt_and_add_dirs() {
        let cmd = launch_command(|_| {});
        assert_eq!(model_of(&cmd), ["opus"]);
        let at = |pred: &dyn Fn(&String) -> bool| cmd.iter().position(pred).unwrap();
        let model = at(&|a| a == "--model");
        assert!(model < at(&|a| a.starts_with(INITIAL_PROMPT_PREFIX)));
        assert!(model < at(&|a| a == "--add-dir"));
    }

    #[test]
    fn a_configured_model_replaces_the_default() {
        let cmd = launch_command(|w| w.model = Some("sonnet".into()));
        assert_eq!(model_of(&cmd), ["sonnet"]);
    }

    #[test]
    fn a_model_already_in_args_is_not_duplicated() {
        let cmd = launch_command(|w| w.args.splice(0..0, ["--model".to_string(), "haiku".to_string()]).for_each(drop));
        assert_eq!(model_of(&cmd), ["haiku"]);
    }

    #[test]
    fn worker_cmd_start_falls_back_for_an_unwrapped_command() {
        // No separator means nothing is supervising, so the worker leads.
        assert_eq!(worker_cmd_start(&["claude".to_string(), "--settings".to_string()]), 0);
    }

    #[test]
    fn prepare_session_writes_hook_settings_and_adds_flag() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "x");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = crate::model::PermissionContext::builtin_default();
        let session = prepare_session(&root, &task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();

        let settings = root.join("sessions/task-0001/hooks/settings.json");
        assert!(settings.exists());
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let cmd = v["hooks"]["Notification"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.contains("hook notification"));
        assert!(cmd.contains("--session task-0001"));
        let idx = session.spec.command.iter().position(|a| a == "--settings").expect("--settings present");
        // command stores the canonicalized (absolute) path so it resolves from any cwd
        let settings_canon = std::fs::canonicalize(&settings).unwrap();
        assert_eq!(session.spec.command[idx + 1], settings_canon.display().to_string());
        assert!(settings_canon.is_absolute());
    }

    #[test]
    fn prepare_session_bakes_context_permissions_into_settings() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "x"); // profile None -> default context
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = cfg.context_for(task.spec.profile.as_deref());
        let session = prepare_session(&root, &task, "claude",
            cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();
        let _ = session;

        let settings = root.join("sessions/task-0001/hooks/settings.json");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let allow = v["permissions"]["allow"].as_array().unwrap();
        assert!(!allow.iter().any(|x| x == "Bash"), "no bare Bash allow");
        // Confluence lookup and editing reach the worker pre-approved, so routine
        // page reads/writes don't prompt.
        assert!(allow.iter().any(|x| x == "mcp__atlassian__getConfluencePage"));
        assert!(allow.iter().any(|x| x == "mcp__atlassian__updateConfluencePage"));
        // ...while Jira writes are not blanket-allowed, so they still ask.
        assert!(!allow.iter().any(|x| x == "mcp__atlassian__editJiraIssue"));
        let ask = v["permissions"]["ask"].as_array().unwrap();
        assert!(ask.iter().any(|x| x.as_str().unwrap().contains("git push")));
        // hooks must still be present — permissions are ADDITIVE, not a replacement
        assert!(v["hooks"]["Stop"].is_array());
    }

    fn prepare(root: &Path, task: &Task) -> WorkerSession {
        let cfg = crate::controller::store::load_config(root).unwrap();
        let ctx = cfg.context_for(None);
        prepare_session(root, task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap()
    }

    /// An empty file the agent must Read before Write, behind a symlink Write
    /// refuses, is what cost every scoping agent several failed calls. The
    /// documents now go through `kanban description|notes` instead.
    #[test]
    fn prepare_session_neither_creates_nor_links_the_task_documents() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let mut task = sample_task(id, "x");
        // even when a profile lists the notes as context
        task.spec.context.include = vec!["notes.md".into()];
        store::save_task(&root, &task).unwrap();
        std::fs::write(store::task_dir(&root, id).join("notes.md"), "n").unwrap();
        prepare(&root, &task);

        assert!(!store::task_dir(&root, id).join("description.md").exists(), "no empty description is seeded");
        let work = root.join("sessions/task-0001/work");
        for f in ["description.md", "notes.md"] {
            assert!(std::fs::symlink_metadata(work.join(f)).is_err(), "{f} must not be in work/");
        }
    }

    #[test]
    fn prepare_session_clears_document_links_left_by_an_older_build() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "x");
        store::save_task(&root, &task).unwrap();
        let work = root.join("sessions/task-0001/work");
        std::fs::create_dir_all(&work).unwrap();
        let desc = store::task_dir(&root, id).join("description.md");
        std::fs::write(&desc, "kept").unwrap();
        std::os::unix::fs::symlink(&desc, work.join("description.md")).unwrap();
        std::fs::write(work.join("notes.md"), "the agent's own file").unwrap();
        prepare(&root, &task);

        assert!(std::fs::symlink_metadata(work.join("description.md")).is_err(), "stale link removed");
        assert_eq!(std::fs::read_to_string(&desc).unwrap(), "kept", "its target is untouched");
        assert_eq!(std::fs::read_to_string(work.join("notes.md")).unwrap(), "the agent's own file",
            "a real file is never removed");
    }

    #[test]
    fn an_existing_description_is_carried_in_the_handoff() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let id = TaskId::new(1);
        let task = sample_task(id, "x");
        store::save_task(&root, &task).unwrap();
        std::fs::write(store::task_dir(&root, id).join("description.md"), "# Scope\n\nuse ```fences```\n").unwrap();
        prepare(&root, &task);
        let md = std::fs::read_to_string(root.join("sessions/task-0001/work/handoff.md")).unwrap();
        assert!(md.contains("# Scope\n\nuse ```fences```"), "{md}");
        assert!(md.contains("````markdown"), "fenced longer than any run inside: {md}");
        assert!(!md.contains("not been scoped yet"), "{md}");
    }

    #[test]
    fn a_missing_or_blank_description_reads_as_not_scoped() {
        use crate::model::TaskId;
        for d in [None, Some("  \n")] {
            let md = render_handoff(&sample_task(TaskId::new(1), "x"), Path::new("/w/work"), "kanban", d);
            assert!(md.contains("has not been scoped yet"), "{md}");
        }
    }

    #[test]
    fn the_document_commands_are_allowed_whatever_the_profile() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let task = sample_task(TaskId::new(1), "x");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let mut ctx = cfg.context_for(None);
        ctx.allow.retain(|a| a != "Bash");
        prepare_session(&root, &task, "claude", cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();
        let v: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("sessions/task-0001/hooks/settings.json")).unwrap()).unwrap();
        let allow: Vec<&str> = v["permissions"]["allow"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
        for want in ["Bash(kanban description:*)", "Bash(kanban notes:*)"] {
            assert!(allow.contains(&want), "{want} missing: {allow:?}");
        }
        assert!(allow.iter().any(|a| a.ends_with(" description:*)") && a.starts_with("Bash(/")),
            "the session's own binary by absolute path: {allow:?}");
    }

    #[test]
    fn handoff_md_instructs_scope_first_then_asks_before_implementing() {
        let task = sample_task(crate::model::TaskId::new(1), "x");
        let md = render_handoff(&task, Path::new("/w/work"), "kanban", None).to_lowercase();
        assert!(md.contains("kanban description set"), "must say how to write the description");
        assert!(md.contains("scope"), "must instruct the agent to narrow scope");
        assert!(
            md.contains("before") && md.contains("implement"),
            "must tell the agent to stop and ask before implementing",
        );
    }

    #[test]
    fn branch_name_is_derived_from_id_and_title() {
        use crate::model::TaskId;
        let task = sample_task(TaskId::new(95), "Agentic Workflow");
        assert_eq!(branch_name(&task), "task-0095-agentic-workflow");
    }

    /// Two agents improvising their own branch names is how they land on one
    /// branch; the id prefix makes a collision impossible even when the titles
    /// slug identically.
    #[test]
    fn branch_names_of_different_tasks_never_collide() {
        use crate::model::TaskId;
        let a = sample_task(TaskId::new(1), "Fix the thing!");
        let b = sample_task(TaskId::new(2), "fix   the --- thing");
        assert_eq!(branch_name(&a), "task-0001-fix-the-thing");
        assert_ne!(branch_name(&a), branch_name(&b));
    }

    /// A title that is all punctuation must still yield a usable ref.
    #[test]
    fn branch_name_survives_a_title_with_no_word_characters() {
        use crate::model::TaskId;
        assert_eq!(branch_name(&sample_task(TaskId::new(3), "!!! ???")), "task-0003");
    }

    #[test]
    fn handoff_md_names_the_branch_and_the_worktree_recipe() {
        use crate::model::TaskId;
        let mut task = sample_task(TaskId::new(95), "Agentic Workflow");
        task.spec.repo = Some("~/vcs/kanban".into());
        let md = render_handoff(&task, Path::new("/w/sessions/task-0095/work"), "kanban", None);
        assert!(md.contains("task-0095-agentic-workflow"), "must name the branch: {md}");
        assert!(md.contains("/w/sessions/task-0095/work/repo"), "must name the worktree path: {md}");
        assert!(md.contains("git fetch origin"), "must fetch before branching: {md}");
        assert!(md.contains("git worktree add -b"), "must give the worktree recipe: {md}");
        assert!(md.contains("origin/"), "must branch from the remote ref, not local: {md}");
        assert!(md.contains("~/vcs/kanban"), "must say which repo: {md}");
    }

    #[test]
    fn handoff_md_ends_the_workflow_at_a_draft_pr() {
        use crate::model::TaskId;
        let mut task = sample_task(TaskId::new(95), "x");
        task.spec.repo = Some("~/vcs/kanban".into());
        let md = render_handoff(&task, Path::new("/w/work"), "kanban", None);
        assert!(md.contains("gh pr create --draft"), "must end at a draft PR: {md}");
        assert!(md.contains("record the PR url in the task notes (`kanban notes set`)"), "must record the PR url: {md}");
    }

    /// Without a repo there is nothing to branch, and a worktree recipe would be
    /// noise the agent has to decide to ignore.
    #[test]
    fn handoff_md_omits_the_delivery_recipe_when_the_task_has_no_repo() {
        use crate::model::TaskId;
        let task = sample_task(TaskId::new(95), "x"); // repo: None
        let md = render_handoff(&task, Path::new("/w/work"), "kanban", None);
        assert!(!md.contains("git worktree add"), "no repo -> no worktree recipe: {md}");
    }

    #[test]
    fn handoff_md_says_work_is_the_agents_own_and_names_the_durable_files() {
        use crate::model::TaskId;
        let md = render_handoff(&sample_task(TaskId::new(1), "x"), Path::new("/w/work"), "kanban", None);
        assert!(md.contains("/w/work"), "must name the work dir: {md}");
        assert!(md.to_lowercase().contains("yours"), "must say the dir is the agent's own: {md}");
        assert!(md.contains("archived"), "must say the workspace does not last: {md}");
        assert!(!md.contains("symlink"), "the documents are not links any more: {md}");
        for cmd in ["kanban description get", "kanban description set <<'EOF'", "kanban notes set <<'EOF'"] {
            assert!(md.contains(cmd), "must give `{cmd}`: {md}");
        }
        for code in ["`2` conflict", "`64`", "`69`", "`75`", "`76`", "`77`"] {
            assert!(md.contains(code), "must explain exit {code}: {md}");
        }
    }

    #[test]
    fn prepare_session_creates_the_scratch_dir() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let task = sample_task(TaskId::new(1), "x");
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = cfg.context_for(None);
        prepare_session(&root, &task, "claude",
            cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();
        assert!(root.join("sessions/task-0001/work/scratch").is_dir());
    }

    /// The shared checkout was the collision: every task on one repo started life
    /// in it, on whatever branch the last agent left behind.
    #[test]
    fn prepare_session_never_starts_the_worker_in_the_shared_checkout() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        let mut task = sample_task(TaskId::new(1), "x");
        task.spec.repo = Some(dir.path().display().to_string());
        store::save_task(&root, &task).unwrap();
        let cfg = store::load_config(&root).unwrap();
        let ctx = cfg.context_for(None);
        let session = prepare_session(&root, &task, "claude",
            cfg.workers.get("claude").unwrap(), &cfg.agents.base_dirs, &ctx).unwrap();
        let work = std::fs::canonicalize(root.join("sessions/task-0001/work")).unwrap();
        assert_eq!(session.spec.workdir.as_deref(), Some(work.as_path()),
            "cwd must be the sandbox, not the repo");
    }

    #[derive(Default)]
    struct FakeLauncher {
        launched: std::sync::Mutex<Vec<(crate::model::WorkerSession, String)>>,
    }
    impl super::Launcher for FakeLauncher {
        fn launch(&self, session: &crate::model::WorkerSession, session_name: &str) -> anyhow::Result<()> {
            self.launched.lock().unwrap().push((session.clone(), session_name.to_string()));
            Ok(())
        }
        fn kill(&self, _session_name: &str) {}
        fn is_alive(&self, _session_name: &str) -> bool { true }
    }

    #[test]
    fn handoff_writes_session_and_sets_task_ref() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, crate::model::proto::Intent::CreateTask {
            text: "A".into(), column: "todo".parse().unwrap() }).unwrap();

        let fake = FakeLauncher::default();
        handoff(&root, TaskId::new(1), "claude", &fake).unwrap();

        assert!(root.join("sessions/task-0001/session.yaml").exists());
        let task = store::load_task(&root, TaskId::new(1)).unwrap();
        assert_eq!(task.status.worker_session_ref.as_deref(), Some("task-0001-claude"));
        let launched = fake.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].1, "kanban-task-0001"); // resolved tmux session name
    }

    #[test]
    fn handoff_unknown_worker_errors() {
        use crate::controller::store;
        use crate::model::TaskId;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, crate::model::proto::Intent::CreateTask {
            text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let fake = FakeLauncher::default();
        assert!(handoff(&root, TaskId::new(1), "nope", &fake).is_err());
    }

    #[test]
    fn fake_launcher_records_launch() {
        use crate::model::*;
        let session = WorkerSession {
            api_version: ApiVersion::V1Alpha1, kind: WorkerSessionKind::WorkerSession,
            metadata: Metadata { name: "task-0001-claude".into(), creation_timestamp: None, labels: Default::default() },
            spec: WorkerSessionSpec {
                task_ref: TaskId::new(1), worker: "claude".into(),
                workspace: "/tmp/x".into(), workdir: None,
                command: vec!["sleep".into(), "1".into()],
                session_name: None,
            },
            status: Default::default(),
        };
        let fake = FakeLauncher::default();
        fake.launch(&session, "kanban-task-0001").unwrap();
        let launched = fake.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].1, "kanban-task-0001");
    }


    fn sample_task(id: crate::model::TaskId, title: &str) -> crate::model::Task {
        use crate::model::*;
        Task { api_version: ApiVersion::V1Alpha1, kind: TaskKind::Task,
            metadata: Metadata { name: id.to_string(), creation_timestamp: None, labels: Default::default() },
            spec: TaskSpec { title: title.into(), summary: String::new(), color: None,
                description_ref: "description.md".into(), notes_ref: "notes.md".into(),
                acceptance_criteria: vec![], repo: None, jira: Default::default(), context: Default::default(), profile: None },
            status: Default::default() }
    }

    #[test]
    fn trust_dir_adds_one_record_and_keeps_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        std::fs::write(&config, r#"{"userID":"u","projects":{"/other":{"hasTrustDialogAccepted":false,"x":1}}}"#).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sessions = Path::new("/k/sessions");

        trust_dir(&config, sessions).unwrap();

        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.find("userID") < text.find("projects"), "key order kept: {text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["userID"], "u");
        assert_eq!(v["projects"]["/other"], serde_json::json!({"hasTrustDialogAccepted": false, "x": 1}));
        assert_eq!(v["projects"][sessions.to_str().unwrap()], serde_json::json!({"hasTrustDialogAccepted": true}));
        // exactly one new record, holding only the flag
        assert_eq!(v["projects"].as_object().unwrap().len(), 2);
        assert_eq!(std::fs::metadata(&config).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!dir.path().join(".claude.json.kanban-tmp").exists());
    }

    #[test]
    fn trust_dir_leaves_an_already_trusted_dir_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        let raw = r#"{"projects":{"/w":{"hasTrustDialogAccepted":true}}}"#;
        std::fs::write(&config, raw).unwrap();
        trust_dir(&config, Path::new("/w")).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), raw);
    }

    #[test]
    fn trust_dir_errors_without_clobbering_a_bad_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        assert!(trust_dir(&config, Path::new("/w")).is_err(), "missing file");
        std::fs::write(&config, "not json").unwrap();
        assert!(trust_dir(&config, Path::new("/w")).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "not json");
    }
}
