//! The agent's channel to its own task documents.
//!
//! An agent never writes `tasks/<id>/` itself. `kanban description|notes get|set`
//! asks the session's supervisor over a unix socket (`sessions/<id>/agent.sock`).
//! The supervisor checks that the caller runs inside *its* agent's process tree,
//! adds the task id the caller never has to name, and forwards the request to the
//! daemon, which stays the only writer of task documents.
//!
//! ```text
//! claude ─Bash─▶ kanban description set ─unix socket─▶ kanban agent ─HTTP─▶ daemon
//! ```
//!
//! Wire format: one JSON [`Request`] line in, one JSON [`Reply`] line out, one
//! request per connection. Every failure carries an [`ErrorKind`] that maps to a
//! `sysexits.h`-style exit code, and a message that says what failed, why, and
//! what to do next.

use crate::controller::store;
use crate::model::proto::{DocKind, Intent, Response};
use crate::model::TaskId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where the supervisor tells its agent to find the socket.
pub const SOCK_ENV: &str = "KANBAN_AGENT_SOCK";
/// The task the agent's session belongs to; informational, never trusted.
pub const SESSION_ENV: &str = "KANBAN_SESSION";

/// How long the supervisor waits on the daemon.
pub const DAEMON_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the CLI waits on the supervisor: longer than [`DAEMON_TIMEOUT`], so a
/// slow daemon is reported as such rather than as a silent supervisor.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest request line accepted. Documents are prose; this only stops a runaway pipe.
pub const MAX_REQUEST: u64 = 8 * 1024 * 1024;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn socket_path(root: &Path, id: TaskId) -> PathBuf {
    store::session_dir(root, id).join("agent.sock")
}

/// The supervisor's own log: socket problems, rejected callers, each request.
/// Kept in a file because the supervisor shares its terminal with the agent.
pub fn log_path(root: &Path, id: TaskId) -> PathBuf {
    store::session_dir(root, id).join("agent.log")
}

// ---------------------------------------------------------------------------
// Wire types

/// What the CLI asks the supervisor for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Request {
    Get { doc: DocKind },
    Set { doc: DocKind, content: String },
}

impl Request {
    fn doc(&self) -> DocKind {
        match self {
            Request::Get { doc } | Request::Set { doc, .. } => *doc,
        }
    }
}

/// Why a request failed. Decides the CLI's exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    /// The daemon refused it (e.g. unknown task).
    Daemon,
    /// The document changed since the agent last read or wrote it.
    Conflict,
    /// The command was called wrongly.
    Usage,
    /// No supervisor to talk to: not in a session, or the session is gone.
    NoSupervisor,
    /// The daemon could not be reached. Usually temporary (a restart).
    DaemonUnreachable,
    /// A hop did not answer in time; for a `set`, the outcome is unknown.
    Timeout,
    /// The two sides could not understand each other (malformed reply, version skew).
    Protocol,
    /// The caller is not part of this session's agent.
    Rejected,
    /// A kind this build does not know: sent by a newer supervisor.
    #[serde(other)]
    Unknown,
}

impl ErrorKind {
    /// `sysexits.h` where one fits; 2 (conflict) is our own.
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorKind::Daemon => 1,
            ErrorKind::Conflict => 2,
            ErrorKind::Usage => 64,                                // EX_USAGE
            ErrorKind::NoSupervisor => 69,                         // EX_UNAVAILABLE
            ErrorKind::DaemonUnreachable | ErrorKind::Timeout => 75, // EX_TEMPFAIL
            ErrorKind::Protocol | ErrorKind::Unknown => 76,        // EX_PROTOCOL
            ErrorKind::Rejected => 77,                             // EX_NOPERM
        }
    }
}

/// A failed request, as it travels and as the CLI reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: String,
    /// For a conflict: the document as it is now (`None` if it does not exist).
    pub current: Option<String>,
}

impl Failure {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), current: None }
    }
}

/// The supervisor's answer.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    pub ok: bool,
    /// The task the supervisor acted for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    /// A successful `get`: the document (`None` if it does not exist yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ErrorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

impl Reply {
    fn success(task: TaskId, content: Option<String>) -> Self {
        Reply { ok: true, task: Some(task), content, ..Default::default() }
    }

    fn failure(task: Option<TaskId>, f: Failure) -> Self {
        Reply { ok: false, task, kind: Some(f.kind), message: Some(f.message), current: f.current, content: None }
    }

    /// Back to a `Result`, as the CLI sees it.
    pub fn into_result(self) -> Result<Reply, Failure> {
        if self.ok {
            return Ok(self);
        }
        let kind = self.kind.unwrap_or(ErrorKind::Unknown);
        let message = self.message.unwrap_or_else(|| "the supervisor reported a failure without saying why".into());
        let message = if kind == ErrorKind::Unknown {
            format!("{message} (the supervisor reported an error kind this kanban v{VERSION} does not know; \
                     it is probably newer, so ask the user to re-handoff the task)")
        } else {
            message
        };
        Err(Failure { kind, message, current: self.current })
    }
}

// ---------------------------------------------------------------------------
// Caller identity

/// The chain of parent pids above `pid`, starting with `pid` itself and ending at
/// pid 1 or wherever the parent can no longer be read.
pub fn ancestry(pid: i32, ppid_of: impl Fn(i32) -> Option<i32>) -> Vec<i32> {
    let mut chain = vec![pid];
    let mut cur = pid;
    // Bounded: a corrupt /proc read must not loop forever.
    for _ in 0..256 {
        match ppid_of(cur) {
            Some(p) if p > 0 && p != cur => {
                chain.push(p);
                if p == 1 {
                    break;
                }
                cur = p;
            }
            _ => break,
        }
    }
    chain
}

/// Accept `pid` only if it is `ancestor` or runs somewhere below it. On rejection
/// returns the chain that was walked, for the message and the log.
pub fn descends_from(pid: i32, ancestor: i32, ppid_of: impl Fn(i32) -> Option<i32>) -> Result<(), Vec<i32>> {
    let chain = ancestry(pid, ppid_of);
    if chain.contains(&ancestor) { Ok(()) } else { Err(chain) }
}

/// A process's parent, from `/proc/<pid>/stat`. The command name in field 2 may
/// contain spaces and parentheses, so parse from the last `)`.
pub fn proc_ppid(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The pid and uid of the process on the other end, as the kernel reports them.
fn peer_cred(stream: &UnixStream) -> std::io::Result<(i32, u32)> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and sized for SO_PEERCRED.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((cred.pid, cred.uid))
}

fn chain_text(chain: &[i32]) -> String {
    chain.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" → ")
}

/// An error and everything that caused it, on one line.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(cause) = src {
        let c = cause.to_string();
        if !s.contains(&c) {
            s.push_str(": ");
            s.push_str(&c);
        }
        src = cause.source();
    }
    s
}

// ---------------------------------------------------------------------------
// Supervisor side

/// How the supervisor reaches the daemon. A trait object so tests can stand in.
pub type DaemonFn = dyn Fn(&Intent) -> Result<Response, Failure> + Send + Sync;

/// The supervisor's half of the channel.
pub struct Channel {
    root: PathBuf,
    id: TaskId,
    /// The agent process; callers must descend from it. 0 until it is spawned.
    agent_pid: AtomicI32,
    /// Each document as the agent last saw it — at session start, or its last
    /// get/set — sent as `base` so an edit made meanwhile is caught, not clobbered.
    base: Mutex<HashMap<DocKind, Option<String>>>,
    daemon: Box<DaemonFn>,
}

impl Channel {
    pub fn new(root: &Path, id: TaskId, daemon: Box<DaemonFn>) -> Self {
        // Seed the bases from disk: the agent's handoff was rendered from these
        // files moments ago, so this is what it believes the documents say.
        let mut base = HashMap::new();
        if let Ok(task) = store::load_task(root, id) {
            for (doc, r) in [(DocKind::Description, &task.spec.description_ref), (DocKind::Notes, &task.spec.notes_ref)] {
                if let Ok(content) = store::load_doc(root, id, r) {
                    base.insert(doc, content);
                }
            }
        }
        Channel { root: root.to_path_buf(), id, agent_pid: AtomicI32::new(0), base: Mutex::new(base), daemon }
    }

    pub fn set_agent_pid(&self, pid: i32) {
        self.agent_pid.store(pid, Ordering::SeqCst);
    }

    fn log(&self, msg: &str) {
        log_line(&self.root, self.id, msg);
    }

    /// Bind the socket and serve it on a background thread. Never fatal: on
    /// failure the reason goes to the supervisor log (which the CLI points at)
    /// and the agent runs without the channel.
    pub fn listen(self: &Arc<Self>) -> Option<PathBuf> {
        let path = socket_path(&self.root, self.id);
        let _ = std::fs::remove_file(&path); // a stale socket from a dead supervisor
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                self.log(&format!("could not open the agent socket at {}: {e}; \
                                   `kanban description|notes` will not work in this session", path.display()));
                return None;
            }
        };
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            self.log(&format!("could not restrict {} to its owner: {e}", path.display()));
        }
        let me = Arc::clone(self);
        std::thread::spawn(move || me.serve(listener));
        Some(path)
    }

    fn serve(&self, listener: UnixListener) {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    if let Err(e) = self.handle(stream) {
                        self.log(&format!("connection failed: {e}"));
                    }
                }
                Err(e) => {
                    self.log(&format!("accept failed: {e}"));
                    // Don't spin on a persistent error (e.g. out of descriptors).
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    /// Serve one connection: identify the caller, read its request, reply.
    fn handle(&self, stream: UnixStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
        stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
        let reply = match self.check_caller(&stream) {
            Err(f) => Reply::failure(Some(self.id), f),
            Ok(()) => match read_request(&stream) {
                Err(f) => Reply::failure(Some(self.id), f),
                Ok(req) => self.dispatch(req),
            },
        };
        let mut line = serde_json::to_string(&reply).map_err(std::io::Error::other)?;
        line.push('\n');
        (&stream).write_all(line.as_bytes())?;
        (&stream).flush()
    }

    fn check_caller(&self, stream: &UnixStream) -> Result<(), Failure> {
        let (pid, uid) = peer_cred(stream).map_err(|e| {
            Failure::new(ErrorKind::Rejected, format!("the supervisor of {} could not identify the caller: {e}", self.id))
        })?;
        let me = unsafe { libc::getuid() };
        if uid != me {
            self.log(&format!("rejected pid {pid}: runs as uid {uid}, not {me}"));
            return Err(Failure::new(ErrorKind::Rejected, format!(
                "caller pid {pid} runs as uid {uid}, but {}'s agent runs as uid {me}", self.id)));
        }
        if pid <= 0 {
            // The kernel reports 0 for a peer outside our pid namespace.
            self.log("rejected a caller whose pid the kernel would not report");
            return Err(Failure::new(ErrorKind::Rejected, format!(
                "the kernel did not report the caller's pid (is it in another pid namespace?), \
                 so the supervisor of {} cannot check it belongs to this session", self.id)));
        }
        let agent = self.agent_pid.load(Ordering::SeqCst);
        if agent <= 0 {
            return Err(Failure::new(ErrorKind::Rejected, format!(
                "the supervisor of {} has not started its agent yet, so no caller can belong to it", self.id)));
        }
        descends_from(pid, agent, proc_ppid).map_err(|chain| {
            self.log(&format!("rejected pid {pid}: ancestry {} does not include agent pid {agent}", chain_text(&chain)));
            Failure::new(ErrorKind::Rejected, format!(
                "caller pid {pid} is not running inside {}'s agent (its ancestry is {}, which does not \
                 include the agent, pid {agent}). Only that session's agent may read or change its \
                 documents. Do not retry; if this is unexpected, tell the user.",
                self.id, chain_text(&chain)))
        })
    }

    /// Carry out a request against the daemon. Every outcome is logged.
    pub fn dispatch(&self, req: Request) -> Reply {
        let doc = req.doc();
        let (op, result) = match req {
            Request::Get { doc } => ("get", self.get(doc).map(|c| {
                (c.as_ref().map_or("absent".to_string(), |c| format!("{} bytes", c.len())), c)
            })),
            Request::Set { doc, content } => {
                let n = content.len();
                // A set's reply carries no document; the CLI already has it.
                ("set", self.set(doc, content).map(|()| (format!("{n} bytes"), None)))
            }
        };
        match result {
            Ok((detail, content)) => {
                self.log(&format!("{op} {}: ok ({detail})", doc.name()));
                Reply::success(self.id, content)
            }
            Err(f) => {
                self.log(&format!("{op} {}: {:?}: {}", doc.name(), f.kind, f.message));
                Reply::failure(Some(self.id), f)
            }
        }
    }

    fn call(&self, intent: &Intent) -> Result<Response, Failure> {
        (self.daemon)(intent)
    }

    fn fetch(&self, doc: DocKind) -> Result<Option<String>, Failure> {
        match self.call(&Intent::GetDoc { task: self.id, doc })? {
            Response::Doc { content } => Ok(content),
            Response::Error { message } => Err(daemon_refused(self.id, &message)),
            other => Err(unexpected(&other)),
        }
    }

    fn get(&self, doc: DocKind) -> Result<Option<String>, Failure> {
        let content = self.fetch(doc)?;
        self.base.lock().unwrap_or_else(|e| e.into_inner()).insert(doc, content.clone());
        Ok(content)
    }

    fn set(&self, doc: DocKind, content: String) -> Result<(), Failure> {
        let known = self.base.lock().unwrap_or_else(|e| e.into_inner()).get(&doc).cloned();
        // No idea what the agent saw (the task couldn't be read at start): take
        // the document as it is now, so this write goes through unchecked.
        let base = match known {
            Some(b) => b,
            None => self.fetch(doc)?,
        };
        match self.call(&doc.edit_intent(self.id, base, content.clone()))? {
            Response::Ok { .. } => {
                self.base.lock().unwrap_or_else(|e| e.into_inner()).insert(doc, Some(content));
                Ok(())
            }
            Response::Conflict { current } => {
                // The retry is checked against what the agent is shown now.
                self.base.lock().unwrap_or_else(|e| e.into_inner()).insert(doc, current.clone());
                let name = doc.name();
                Err(Failure {
                    kind: ErrorKind::Conflict,
                    message: format!(
                        "conflict: the {name} of {} changed since you last read or wrote it (for example, \
                         the user edited it on the board), so your change was NOT applied. {} Merge your \
                         changes into it and run `kanban {name} set` again; the retry is checked against \
                         that content.",
                        self.id,
                        if current.is_some() { "Its current content is on stdout." } else { "It no longer exists." },
                    ),
                    current,
                })
            }
            Response::Error { message } => Err(daemon_refused(self.id, &message)),
            other => Err(unexpected(&other)),
        }
    }
}

fn daemon_refused(id: TaskId, message: &str) -> Failure {
    Failure::new(ErrorKind::Daemon, format!("{id}: the daemon refused the request: {message}"))
}

fn unexpected(resp: &Response) -> Failure {
    let what = match resp {
        Response::Snapshot { .. } => "snapshot",
        Response::Ok { .. } => "ok",
        Response::Error { .. } => "error",
        Response::Conflict { .. } => "conflict",
        Response::Doc { .. } => "doc",
    };
    Failure::new(ErrorKind::Protocol, format!(
        "the daemon answered with an unexpected `{what}` reply; it may be a different kanban version \
         from this supervisor (v{VERSION}). Ask the user to restart the daemon or re-handoff the task."))
}

/// Read one request line, bounded by [`MAX_REQUEST`].
fn read_request(stream: &UnixStream) -> Result<Request, Failure> {
    let mut line = String::new();
    let mut reader = BufReader::new(stream.take(MAX_REQUEST + 1));
    match reader.read_line(&mut line) {
        Ok(0) => return Err(Failure::new(ErrorKind::Protocol, "the caller closed the connection without sending a request")),
        Ok(_) => {}
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            return Err(Failure::new(ErrorKind::Timeout, format!(
                "the supervisor got no complete request within {}s", CLIENT_TIMEOUT.as_secs())));
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return Err(Failure::new(ErrorKind::Usage, "the request is not valid UTF-8"));
        }
        Err(e) => return Err(Failure::new(ErrorKind::Protocol, format!("could not read the request: {e}"))),
    }
    if line.len() as u64 > MAX_REQUEST {
        return Err(Failure::new(ErrorKind::Usage, format!(
            "the request is larger than {} MiB; task documents must be smaller", MAX_REQUEST / (1024 * 1024))));
    }
    serde_json::from_str(line.trim_end_matches('\n')).map_err(|e| Failure::new(ErrorKind::Protocol, format!(
        "the supervisor (kanban v{VERSION}) could not understand the request: {e}. The `kanban` that \
         sent it may be a different version from the one supervising this session; ask the user to \
         re-handoff the task.")))
}

/// Append one line to the supervisor log. Best effort: logging must never break
/// a request.
pub fn log_line(root: &Path, id: TaskId, msg: &str) {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path(root, id)) {
        let _ = writeln!(f, "{now} {msg}");
    }
}

/// The production daemon link: the workspace's recorded daemon over HTTP.
pub fn http_daemon(root: PathBuf) -> Box<DaemonFn> {
    Box::new(move |intent: &Intent| {
        let addr = crate::controller::server::daemon_addr(&root);
        send_to_daemon(&addr, intent)
    })
}

/// Send one intent to the daemon at `addr`, classifying every way it can fail.
pub fn send_to_daemon(addr: &str, intent: &Intent) -> Result<Response, Failure> {
    let mutating = !matches!(intent, Intent::GetDoc { .. } | Intent::GetBoard);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Failure::new(ErrorKind::DaemonUnreachable, format!("the supervisor could not start its HTTP client: {e}")))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(DAEMON_TIMEOUT)
            .connect_timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| Failure::new(ErrorKind::DaemonUnreachable, format!("the supervisor could not build its HTTP client: {e}")))?;
        let classify = |e: reqwest::Error| -> Failure {
            if e.is_timeout() && !e.is_connect() {
                Failure::new(ErrorKind::Timeout, format!(
                    "the daemon at {addr} did not answer within {}s ({}). {}",
                    DAEMON_TIMEOUT.as_secs(), error_chain(&e),
                    if mutating {
                        "The change may or may not have been applied: run `kanban <description|notes> get` to check before retrying."
                    } else {
                        "Retry in a few seconds."
                    }))
            } else {
                Failure::new(ErrorKind::DaemonUnreachable, format!(
                    "could not reach the kanban daemon at {addr} ({}). Nothing was changed. It may be \
                     restarting: retry in a few seconds. If it keeps failing, ask the user to start it \
                     with `kanban start`.", error_chain(&e)))
            }
        };
        let resp = client.post(format!("http://{addr}/v1/intent")).json(intent).send().await.map_err(classify)?;
        let status = resp.status();
        let body = resp.text().await.map_err(classify)?;
        if !status.is_success() {
            let body = body.trim();
            let body: String = body.chars().take(300).collect();
            return Err(Failure::new(ErrorKind::Protocol, format!(
                "the daemon at {addr} answered HTTP {status}: {body}. It is probably older than this \
                 supervisor (kanban v{VERSION}) and does not know this request; ask the user to restart \
                 it (`kanban stop`, then `kanban start`).")));
        }
        serde_json::from_str::<Response>(&body).map_err(|e| Failure::new(ErrorKind::Protocol, format!(
            "the daemon at {addr} sent a reply this supervisor (kanban v{VERSION}) cannot read: {e}. \
             The two may be different versions; ask the user to restart the daemon.")))
    })
}

// ---------------------------------------------------------------------------
// CLI side

/// What the CLI was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliOp {
    Get,
    Set { allow_empty: bool },
}

/// Send one request to the supervisor at `sock` and wait for its reply.
pub fn request(sock: &Path, req: &Request) -> Result<Reply, Failure> {
    let log = sock.with_file_name("agent.log");
    let stream = UnixStream::connect(sock).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Failure::new(ErrorKind::NoSupervisor, format!(
            "no supervisor socket at {}: this session's supervisor is not running, or could not open \
             its socket (its log is {}). Sessions started by an older kanban have no socket. Ask the \
             user to resume or re-handoff the task.", sock.display(), log.display())),
        std::io::ErrorKind::ConnectionRefused => Failure::new(ErrorKind::NoSupervisor, format!(
            "nothing is listening on {}: this session's supervisor has exited (the session ended or \
             crashed). Ask the user to resume the session.", sock.display())),
        std::io::ErrorKind::PermissionDenied => Failure::new(ErrorKind::Rejected, format!(
            "permission denied opening {}: the socket belongs to another user.", sock.display())),
        _ => Failure::new(ErrorKind::NoSupervisor, format!(
            "could not connect to the supervisor at {}: {e}. Ask the user to resume the session.", sock.display())),
    })?;
    let io_fail = |what: &str, e: std::io::Error| -> Failure {
        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
            let check = match req {
                Request::Set { doc, .. } => format!(
                    " The change may or may not have been applied: run `kanban {} get` to check before retrying.", doc.name()),
                Request::Get { .. } => " Retry in a few seconds.".to_string(),
            };
            Failure::new(ErrorKind::Timeout, format!(
                "the supervisor did not answer within {}s while {what}.{check}", CLIENT_TIMEOUT.as_secs()))
        } else {
            Failure::new(ErrorKind::Protocol, format!(
                "lost the connection to the supervisor while {what}: {e}. Its log is {}.", log.display()))
        }
    };
    stream.set_read_timeout(Some(CLIENT_TIMEOUT)).map_err(|e| io_fail("setting up", e))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT)).map_err(|e| io_fail("setting up", e))?;
    let mut line = serde_json::to_string(req).map_err(|e| Failure::new(ErrorKind::Usage, e.to_string()))?;
    line.push('\n');
    (&stream).write_all(line.as_bytes()).map_err(|e| io_fail("sending the request", e))?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply).map_err(|e| io_fail("waiting for the reply", e))?;
    if reply.is_empty() {
        return Err(Failure::new(ErrorKind::Protocol, format!(
            "the supervisor closed the connection without replying. Its log is {}.", log.display())));
    }
    let reply: Reply = serde_json::from_str(reply.trim_end()).map_err(|e| Failure::new(ErrorKind::Protocol, format!(
        "could not read the supervisor's reply ({e}). This kanban (v{VERSION}) and the session's \
         supervisor may be different versions; ask the user to re-handoff the task.")))?;
    reply.into_result()
}

const SET_EXAMPLE: &str = "  kanban {doc} set <<'EOF'\n  ...the whole new {doc}...\n  EOF";

/// The whole `kanban description|notes get|set` command. Returns the exit code.
///
/// `sock` is `$KANBAN_AGENT_SOCK`; `stdin_is_tty` guards a `set` that would
/// otherwise sit waiting for typed input.
pub fn run_cli(
    doc: DocKind,
    op: CliOp,
    sock: Option<&str>,
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let name = doc.name();
    let verb = match op { CliOp::Get => "get", CliOp::Set { .. } => "set" };
    match cli_request(doc, op, sock, stdin, stdin_is_tty) {
        Ok((reply, sent)) => {
            match op {
                // No document yet: nothing to print.
                CliOp::Get => {
                    let _ = out.write_all(reply.content.unwrap_or_default().as_bytes());
                }
                CliOp::Set { .. } => {
                    let task = reply.task.map_or_else(|| "the task".to_string(), |t| t.to_string());
                    let _ = writeln!(out, "updated the {name} of {task} ({sent} bytes)");
                }
            }
            0
        }
        Err(f) => {
            if let Some(current) = &f.current {
                let _ = out.write_all(current.as_bytes());
            }
            let _ = writeln!(err, "kanban {name} {verb}: {}", f.message);
            f.kind.exit_code()
        }
    }
}

/// Returns the reply and, for a `set`, how many bytes were sent.
fn cli_request(doc: DocKind, op: CliOp, sock: Option<&str>, stdin: &mut dyn Read, stdin_is_tty: bool) -> Result<(Reply, usize), Failure> {
    let name = doc.name();
    let sock = sock.filter(|s| !s.is_empty()).ok_or_else(|| Failure::new(ErrorKind::NoSupervisor, format!(
        "{SOCK_ENV} is not set, so this is not running inside a kanban task session. `kanban {name} \
         get|set` only works from an agent the kanban board started.")))?;
    let req = match op {
        CliOp::Get => Request::Get { doc },
        CliOp::Set { allow_empty } => {
            let example = SET_EXAMPLE.replace("{doc}", name);
            if stdin_is_tty {
                return Err(Failure::new(ErrorKind::Usage, format!(
                    "`set` reads the new {name} from stdin, but stdin is a terminal. Pipe it in, e.g.\n{example}")));
            }
            let mut bytes = Vec::new();
            stdin.read_to_end(&mut bytes).map_err(|e| Failure::new(ErrorKind::Usage, format!("could not read stdin: {e}")))?;
            let content = String::from_utf8(bytes).map_err(|e| Failure::new(ErrorKind::Usage, format!(
                "stdin is not valid UTF-8 (invalid byte at offset {}); the {name} must be text",
                e.utf8_error().valid_up_to())))?;
            if content.trim().is_empty() && !allow_empty {
                return Err(Failure::new(ErrorKind::Usage, format!(
                    "refusing to replace the {name} with empty content (stdin was empty). Pipe the new \
                     content in, e.g.\n{example}\nPass --allow-empty if you really mean to clear it.")));
            }
            let len = content.len();
            return Ok((request(Path::new(sock), &Request::Set { doc, content })?, len));
        }
    };
    Ok((request(Path::new(sock), &req)?, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_documented_table() {
        use ErrorKind::*;
        let table = [
            (Daemon, 1), (Conflict, 2), (Usage, 64), (NoSupervisor, 69),
            (DaemonUnreachable, 75), (Timeout, 75), (Protocol, 76), (Unknown, 76), (Rejected, 77),
        ];
        for (k, code) in table {
            assert_eq!(k.exit_code(), code, "{k:?}");
        }
    }

    #[test]
    fn wire_types_round_trip_and_read_as_documented() {
        let r = Request::Set { doc: DocKind::Notes, content: "x".into() };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(j, r#"{"op":"set","doc":"notes","content":"x"}"#);
        assert_eq!(serde_json::from_str::<Request>(&j).unwrap(), r);
        assert_eq!(serde_json::from_str::<Request>(r#"{"op":"get","doc":"description"}"#).unwrap(),
            Request::Get { doc: DocKind::Description });

        let f = Reply::failure(Some(TaskId::new(5)), Failure { kind: ErrorKind::Conflict, message: "m".into(), current: Some("c".into()) });
        let back: Reply = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        assert_eq!(back, f);
    }

    #[test]
    fn an_error_kind_from_a_newer_supervisor_still_parses() {
        let reply: Reply = serde_json::from_str(r#"{"ok":false,"kind":"somethingNew","message":"m"}"#).unwrap();
        let f = reply.into_result().unwrap_err();
        assert_eq!(f.kind, ErrorKind::Unknown);
        assert_eq!(f.kind.exit_code(), 76);
        assert!(f.message.contains("re-handoff"), "{}", f.message);
    }

    #[test]
    fn ancestry_walks_up_to_init() {
        let parents = HashMap::from([(40, 30), (30, 20), (20, 1)]);
        let ppid = |p: i32| parents.get(&p).copied();
        assert_eq!(ancestry(40, ppid), vec![40, 30, 20, 1]);
        assert!(descends_from(40, 20, ppid).is_ok());
        assert!(descends_from(20, 20, ppid).is_ok(), "the agent itself may call");
        assert_eq!(descends_from(40, 99, ppid), Err(vec![40, 30, 20, 1]));
    }

    #[test]
    fn ancestry_stops_at_an_unreadable_or_looping_parent() {
        // 7 has no readable parent (exited, or another namespace): rejected, not hung.
        assert_eq!(ancestry(7, |_| None), vec![7]);
        assert_eq!(ancestry(7, Some), vec![7], "a self-parent must not loop");
        let cyc = HashMap::from([(2, 3), (3, 2)]);
        assert!(ancestry(2, |p| cyc.get(&p).copied()).len() <= 257);
    }

    #[test]
    fn proc_ppid_reads_the_real_parent() {
        let me = std::process::id() as i32;
        let parent = std::os::unix::process::parent_id() as i32;
        assert_eq!(proc_ppid(me), Some(parent));
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert_eq!(proc_ppid(child.id() as i32), Some(me));
        assert!(descends_from(child.id() as i32, me, proc_ppid).is_ok());
        assert!(descends_from(me, child.id() as i32, proc_ppid).is_err());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    // --- end to end: CLI → socket → supervisor → fake daemon ------------------

    /// A fake daemon holding the documents in memory, with the real conflict rule.
    struct FakeDaemon {
        docs: Mutex<HashMap<DocKind, Option<String>>>,
        fail: Mutex<Option<Failure>>,
        calls: Mutex<Vec<Intent>>,
    }

    impl FakeDaemon {
        fn new() -> Arc<Self> {
            Arc::new(FakeDaemon { docs: Mutex::default(), fail: Mutex::default(), calls: Mutex::default() })
        }
        fn put(&self, doc: DocKind, content: Option<&str>) {
            self.docs.lock().unwrap().insert(doc, content.map(String::from));
        }
        fn doc(&self, doc: DocKind) -> Option<String> {
            self.docs.lock().unwrap().get(&doc).cloned().flatten()
        }
        fn link(self: &Arc<Self>) -> Box<DaemonFn> {
            let me = Arc::clone(self);
            Box::new(move |intent: &Intent| {
                me.calls.lock().unwrap().push(intent.clone());
                if let Some(f) = me.fail.lock().unwrap().clone() {
                    return Err(f);
                }
                let mut docs = me.docs.lock().unwrap();
                let (doc, base, content) = match intent.clone() {
                    Intent::GetDoc { doc, .. } => return Ok(Response::Doc { content: docs.get(&doc).cloned().flatten() }),
                    Intent::EditDescription { base, description, .. } => (DocKind::Description, base, description),
                    Intent::EditNotes { base, notes, .. } => (DocKind::Notes, base, notes),
                    _ => return Ok(Response::Error { message: "unsupported".into() }),
                };
                let current = docs.get(&doc).cloned().flatten();
                if current != base {
                    return Ok(Response::Conflict { current });
                }
                docs.insert(doc, Some(content));
                Ok(Response::Ok { task: None })
            })
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        root: PathBuf,
        sock: String,
        daemon: Arc<FakeDaemon>,
        channel: Arc<Channel>,
    }

    /// A workspace with task-0001, its supervisor channel listening, and this test
    /// process standing in as the agent (so this process's own calls are accepted).
    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, Intent::CreateTask { text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let id = TaskId::new(1);
        std::fs::create_dir_all(store::session_dir(&root, id)).unwrap();
        let daemon = FakeDaemon::new();
        let channel = Arc::new(Channel::new(&root, id, daemon.link()));
        channel.set_agent_pid(std::process::id() as i32);
        let sock = channel.listen().expect("socket binds").display().to_string();
        Rig { _dir: dir, root, sock, daemon, channel }
    }

    fn cli(r: &Rig, doc: DocKind, op: CliOp, stdin: &str) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(doc, op, Some(&r.sock), &mut stdin.as_bytes(), false, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    const SET: CliOp = CliOp::Set { allow_empty: false };

    #[test]
    fn set_then_get_round_trips_through_the_supervisor() {
        let r = rig();
        let (code, out, err) = cli(&r, DocKind::Description, SET, "# Scope\n");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        assert!(out.contains("updated the description of task-0001 (8 bytes)"), "{out}");
        assert_eq!(r.daemon.doc(DocKind::Description).as_deref(), Some("# Scope\n"));
        // the supervisor named the task; the CLI never did
        assert!(r.daemon.calls.lock().unwrap().iter().any(|i| matches!(i,
            Intent::EditDescription { task, .. } if *task == TaskId::new(1))));

        let (code, out, _) = cli(&r, DocKind::Description, CliOp::Get, "");
        assert_eq!((code, out.as_str()), (0, "# Scope\n"));
        // a second set needs no read in between: the base followed the first set
        assert_eq!(cli(&r, DocKind::Description, SET, "# Scope v2\n").0, 0);
    }

    #[test]
    fn notes_go_to_notes() {
        let r = rig();
        assert_eq!(cli(&r, DocKind::Notes, SET, "found it\n").0, 0);
        assert_eq!(r.daemon.doc(DocKind::Notes).as_deref(), Some("found it\n"));
        assert_eq!(r.daemon.doc(DocKind::Description), None);
    }

    #[test]
    fn getting_a_missing_document_prints_nothing_and_succeeds() {
        let r = rig();
        assert_eq!(cli(&r, DocKind::Notes, CliOp::Get, ""), (0, String::new(), String::new()));
    }

    #[test]
    fn an_edit_made_meanwhile_is_a_conflict_and_the_retry_goes_through() {
        let r = rig();
        assert_eq!(cli(&r, DocKind::Description, SET, "mine\n").0, 0);
        r.daemon.put(DocKind::Description, Some("edited on the board\n"));
        let (code, out, err) = cli(&r, DocKind::Description, SET, "mine v2\n");
        assert_eq!(code, 2);
        assert_eq!(out, "edited on the board\n", "the current content goes to stdout");
        assert!(err.contains("conflict") && err.contains("NOT applied") && err.contains("set` again"), "{err}");
        assert_eq!(r.daemon.doc(DocKind::Description).as_deref(), Some("edited on the board\n"), "not clobbered");
        // the agent merged; the retry is checked against what it was shown
        assert_eq!(cli(&r, DocKind::Description, SET, "merged\n").0, 0);
        assert_eq!(r.daemon.doc(DocKind::Description).as_deref(), Some("merged\n"));
    }

    #[test]
    fn the_base_at_start_is_the_file_on_disk() {
        // An edit between session start and the agent's first set is caught too.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, Intent::CreateTask { text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let id = TaskId::new(1);
        std::fs::write(store::task_dir(&root, id).join("description.md"), "at handoff\n").unwrap();
        let daemon = FakeDaemon::new();
        daemon.put(DocKind::Description, Some("edited since\n"));
        let ch = Channel::new(&root, id, daemon.link());
        let reply = ch.dispatch(Request::Set { doc: DocKind::Description, content: "agent\n".into() });
        assert_eq!(reply.kind, Some(ErrorKind::Conflict));
    }

    #[test]
    fn empty_input_is_refused_unless_asked_for() {
        let r = rig();
        r.daemon.put(DocKind::Description, Some("keep me\n"));
        let (code, _, err) = cli(&r, DocKind::Description, SET, "  \n");
        assert_eq!(code, 64);
        assert!(err.contains("--allow-empty") && err.contains("<<'EOF'"), "{err}");
        assert!(r.daemon.calls.lock().unwrap().is_empty(), "nothing was sent");
        r.daemon.put(DocKind::Description, None);
        assert_eq!(cli(&r, DocKind::Description, CliOp::Set { allow_empty: true }, "").0, 0);
    }

    #[test]
    fn usage_errors_explain_themselves() {
        let r = rig();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(DocKind::Notes, SET, Some(&r.sock), &mut &b""[..], true, &mut out, &mut err);
        assert_eq!(code, 64);
        assert!(String::from_utf8(err).unwrap().contains("stdin is a terminal"));

        let (code, _, err) = cli(&r, DocKind::Notes, SET, "");
        assert_eq!(code, 64, "{err}");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(DocKind::Notes, SET, Some(&r.sock), &mut &b"ok \xff"[..], false, &mut out, &mut err);
        assert_eq!(code, 64);
        assert!(String::from_utf8(err).unwrap().contains("not valid UTF-8 (invalid byte at offset 3)"));
    }

    #[test]
    fn outside_a_session_says_so() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(DocKind::Description, CliOp::Get, None, &mut &b""[..], false, &mut out, &mut err);
        assert_eq!(code, 69);
        assert!(String::from_utf8(err).unwrap().contains("KANBAN_AGENT_SOCK is not set"));
    }

    #[test]
    fn a_missing_socket_points_at_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("agent.sock");
        let f = request(&sock, &Request::Get { doc: DocKind::Notes }).unwrap_err();
        assert_eq!(f.kind, ErrorKind::NoSupervisor);
        assert!(f.message.contains("agent.log") && f.message.contains("re-handoff"), "{}", f.message);
    }

    #[test]
    fn a_dead_supervisor_is_reported_as_exited() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("agent.sock");
        drop(UnixListener::bind(&sock).unwrap()); // socket file left behind, nobody listening
        let f = request(&sock, &Request::Get { doc: DocKind::Notes }).unwrap_err();
        assert_eq!((f.kind, f.kind.exit_code()), (ErrorKind::NoSupervisor, 69));
        assert!(f.message.contains("has exited"), "{}", f.message);
    }

    #[test]
    fn a_caller_outside_the_agent_is_rejected_and_logged() {
        let r = rig();
        let mut other = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        r.channel.set_agent_pid(other.id() as i32); // this test process is not below `sleep`
        let (code, _, err) = cli(&r, DocKind::Description, SET, "sneaky\n");
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(code, 77);
        assert!(err.contains("not running inside task-0001's agent") && err.contains("Do not retry"), "{err}");
        assert!(r.daemon.calls.lock().unwrap().is_empty(), "a rejected caller never reaches the daemon");
        let log = std::fs::read_to_string(log_path(&r.root, TaskId::new(1))).unwrap();
        assert!(log.contains("rejected pid"), "{log}");
    }

    #[test]
    fn daemon_failures_pass_through_with_their_kind() {
        let r = rig();
        *r.daemon.fail.lock().unwrap() = Some(Failure::new(ErrorKind::DaemonUnreachable, "could not reach the kanban daemon at x"));
        let (code, _, err) = cli(&r, DocKind::Description, SET, "x\n");
        assert_eq!(code, 75);
        assert!(err.starts_with("kanban description set: could not reach"), "{err}");
    }

    #[test]
    fn a_daemon_refusal_names_the_task() {
        let r = rig();
        let ch = Channel::new(&r.root, TaskId::new(1), Box::new(|_: &Intent| Ok(Response::Error { message: "task not found: task-0001".into() })));
        let reply = ch.dispatch(Request::Get { doc: DocKind::Notes });
        assert_eq!(reply.kind, Some(ErrorKind::Daemon));
        assert!(reply.message.unwrap().starts_with("task-0001: the daemon refused"));
    }

    #[test]
    fn garbage_on_the_socket_is_a_protocol_error() {
        let r = rig();
        let s = UnixStream::connect(&r.sock).unwrap();
        (&s).write_all(b"{\"op\":\"frobnicate\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        let f = serde_json::from_str::<Reply>(&line).unwrap().into_result().unwrap_err();
        assert_eq!(f.kind, ErrorKind::Protocol);
        assert!(f.message.contains("different version"), "{}", f.message);
    }

    #[test]
    fn an_unreachable_daemon_is_temporary_and_changes_nothing() {
        // Bind and drop to find a port nothing listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let f = send_to_daemon(&addr, &Intent::GetDoc { task: TaskId::new(1), doc: DocKind::Notes }).unwrap_err();
        assert_eq!((f.kind, f.kind.exit_code()), (ErrorKind::DaemonUnreachable, 75));
        assert!(f.message.contains(&addr) && f.message.contains("Nothing was changed") && f.message.contains("kanban start"), "{}", f.message);
    }

    #[tokio::test]
    async fn a_real_daemon_serves_documents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, Intent::CreateTask { text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let ws = crate::controller::workspace::Workspace::new(root.clone());
        tokio::spawn(async move {
            axum::serve(listener, crate::controller::server::router(ws, tokio::sync::broadcast::channel(8).0)).await.unwrap();
        });
        let id = TaskId::new(1);
        let a = addr.clone();
        let resp = tokio::task::spawn_blocking(move || {
            send_to_daemon(&a, &Intent::EditNotes { task: id, base: None, notes: "n1\n".into() }).unwrap();
            let stale = send_to_daemon(&a, &Intent::EditNotes { task: id, base: None, notes: "n2\n".into() }).unwrap();
            let got = send_to_daemon(&a, &Intent::GetDoc { task: id, doc: DocKind::Notes }).unwrap();
            (stale, got)
        }).await.unwrap();
        assert_eq!(resp.0, Response::Conflict { current: Some("n1\n".into()) });
        assert_eq!(resp.1, Response::Doc { content: Some("n1\n".into()) });
        assert_eq!(std::fs::read_to_string(store::task_dir(&root, id).join("notes.md")).unwrap(), "n1\n");
    }
}
