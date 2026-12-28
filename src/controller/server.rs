// http server — Task 5

use crate::controller::apply::apply;
use crate::controller::workspace::Workspace;
use crate::controller::{events, store};
use crate::model::proto::{DaemonInfo, Intent, Response, WakeRequest};
use crate::model::TaskId;
use axum::response::sse::{Event, Sse};
use axum::routing::get;
use axum::{extract::State, routing::post, Json, Router};
use std::path::{Path, PathBuf};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

/// Backstop reconcile cadence. The `/v1/wake` poke is the primary path and is
/// effectively instant on localhost (the agent always resolves an address, falling
/// back to the default, so it can't be silently skipped). This periodic pass is the
/// safety net: it checks liveness, re-reads state, applies any card moves, and
/// broadcasts if anything the UI can see changed — covering the rare case where a
/// poke can't be delivered (no daemon was up, or it restarted on a different port).
const RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// File under the workspace root holding the daemon's bound address (e.g.
/// `127.0.0.1:7777`). Written on startup so an agent can find the daemon to poke
/// without being told where it is.
pub fn addr_path(root: &Path) -> PathBuf {
    root.join("daemon.addr")
}

/// Record the daemon's bound address so agents can locate it.
pub fn write_daemon_addr(root: &Path, addr: std::net::SocketAddr) -> anyhow::Result<()> {
    store::atomic_write(&addr_path(root), &addr.to_string())
}

/// The address the daemon binds by default (and the TUI connects to by default).
pub const DEFAULT_ADDR: &str = "127.0.0.1:7777";

/// The daemon's last-known address, if one was recorded. None when no daemon has
/// run in this workspace, or the file was removed.
pub fn read_daemon_addr(root: &Path) -> Option<String> {
    std::fs::read_to_string(addr_path(root))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The address an agent should poke: the recorded `daemon.addr`, or the default if
/// that file is missing. Always returns something so the instant poke path is
/// never silently skipped — a missing file must not disable it.
pub fn daemon_addr(root: &Path) -> String {
    read_daemon_addr(root).unwrap_or_else(|| DEFAULT_ADDR.to_string())
}

/// Ring the doorbell from a short-lived process that has no runtime of its own.
/// Swallows every failure: if no daemon is up, the backstop reconcile covers it.
pub fn poke_blocking(root: &Path, id: TaskId) {
    let addr = daemon_addr(root);
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let _ = rt.block_on(poke(&addr, id));
}

/// Best-effort doorbell: tell the daemon at `addr` to reconcile session `id`.
/// Errors are the caller's to ignore — a failed poke degrades to the backstop.
pub async fn poke(addr: &str, id: TaskId) -> anyhow::Result<()> {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/wake"))
        .json(&WakeRequest { task: id })
        .send()
        .await?;
    Ok(())
}

/// What the daemon says about itself in every snapshot; the upgrade watcher
/// updates `problem`.
type SharedInfo = std::sync::Arc<std::sync::Mutex<DaemonInfo>>;

#[derive(Clone)]
struct AppState {
    ws: Workspace,
    changes: broadcast::Sender<()>,
    stop: std::sync::Arc<tokio::sync::Notify>,
    info: SharedInfo,
}

pub fn router(ws: Workspace, changes: broadcast::Sender<()>) -> Router {
    router_with(ws, changes, Default::default(), std::sync::Arc::new(DaemonInfo::current().into()))
}

/// The router, with `/v1/shutdown` wired to `stop` so whoever serves it can exit,
/// and snapshots stamped with `info`.
fn router_with(
    ws: Workspace,
    changes: broadcast::Sender<()>,
    stop: std::sync::Arc<tokio::sync::Notify>,
    info: SharedInfo,
) -> Router {
    Router::new()
        .route("/v1/intent", post(handle_intent))
        .route("/v1/wake", post(handle_wake))
        .route("/v1/events", get(sse_events))
        .route("/v1/shutdown", post(handle_shutdown))
        .with_state(AppState { ws, changes, stop, info })
}

/// Ask the daemon to exit. Used by `kanban stop`: `kanban start` leaves the daemon
/// running in the background, so this is how it is stopped without hunting for a pid.
///
/// The exit is deferred a moment so this response is sent before the server goes.
/// State is all on disk, so stopping mid-reconcile loses nothing.
async fn handle_shutdown(State(state): State<AppState>) -> Json<Response> {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        state.stop.notify_one();
    });
    Json(Response::Ok { task: None })
}

/// Ask the daemon at `addr` to exit and wait until it has stopped listening.
/// Returns false if no daemon was listening there.
pub async fn shutdown(addr: &str) -> anyhow::Result<bool> {
    let sent = reqwest::Client::new().post(format!("http://{addr}/v1/shutdown")).send().await;
    match sent {
        Err(e) if e.is_connect() => return Ok(false),
        other => { other?.error_for_status()?; }
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::net::TcpStream::connect(addr).await.is_ok() {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("daemon at {addr} is still listening after a shutdown request");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Ok(true)
}

/// Doorbell handler: re-read one session's state, move its card to match, and
/// notify subscribers. The body carries only the id; the new state was already
/// written to the session's `state.yaml` by the agent that reported it.
///
/// A wake only fires because the agent recorded a *changed* state, so it always
/// represents a real change — and the card's icon tracks phase, not just column.
/// So we always broadcast, even when the card stays put (e.g. working -> idle both
/// live in `doing`); otherwise the UI's spinner/warning would go stale.
async fn handle_wake(State(state): State<AppState>, Json(wake): Json<WakeRequest>) -> Json<Response> {
    let ws = state.ws.clone();
    let task = wake.task;
    let _ = tokio::task::spawn_blocking(move || ws.write(|r| events::ingest_session(r, task))).await;
    let _ = state.changes.send(()); // ignore "no subscribers"
    Json(Response::Ok { task: Some(task) })
}

async fn handle_intent(State(state): State<AppState>, Json(intent): Json<Intent>) -> Json<Response> {
    let is_mutation = !matches!(intent, Intent::GetBoard | Intent::GetDoc { .. });
    let ws = state.ws.clone();
    // the store does blocking filesystem I/O; keep it off the async reactor
    let result = tokio::task::spawn_blocking(move || {
        // A read-only intent takes the shared guard so snapshot fetches — one per
        // change event, per connected TUI — don't queue behind each other.
        if is_mutation { ws.write(|r| apply(r, intent)) } else { ws.read(|r| apply(r, intent)) }
    })
    .await;
    let mut resp = match result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Response::Error { message: e.to_string() },
        Err(join_err) => Response::Error { message: format!("internal task error: {join_err}") },
    };
    if let Response::Snapshot { daemon, .. } = &mut resp {
        *daemon = Some(Box::new(state.info.lock().unwrap_or_else(|e| e.into_inner()).clone()));
    }
    // Only announce a change when a mutation actually succeeded — a rejected
    // write (Error, or a Conflict from the optimistic-concurrency check) changed
    // nothing, so waking subscribers to re-fetch would be a phantom refresh.
    if is_mutation && matches!(resp, Response::Ok { .. }) {
        let _ = state.changes.send(()); // ignore "no subscribers"
    }
    Json(resp)
}

async fn sse_events(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>> {
    use tokio_stream::StreamExt as _;
    let stream = BroadcastStream::new(state.changes.subscribe())
        .filter_map(|r| r.ok())
        .map(|()| Ok(Event::default().event("changed").data("")));
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

/// Bind and serve until the process is stopped or `/v1/shutdown` is called.
/// Used by `kanban daemon`.
pub async fn serve(root: PathBuf, addr: std::net::SocketAddr) -> anyhow::Result<()> {
    // Fail fast with a clear message rather than binding the port and serving
    // ENOENT on every request (e.g. when launched from the wrong directory).
    crate::controller::store::ensure_workspace(&root)?;

    // Startup recovery. Any session still claiming to be working is either a live
    // agent we're reconnecting to or one the machine killed while we were down —
    // check before serving so the first board the UI renders tells the truth.
    if let Err(e) = crate::controller::recover::reconcile_liveness(&root) {
        tracing::warn!(error = %e, "startup liveness sweep failed");
    }

    // From here on every writer — request handlers and the reconcile pass — shares
    // this one handle, so their read-modify-writes can't interleave.
    let ws = Workspace::new(root.clone());
    let (tx, _rx) = broadcast::channel(64);
    // Periodic reconcile: re-read every session's state, move cards to match, and
    // broadcast whenever the observable state (board layout OR any session's phase)
    // changed since last tick. This is the reliable path — it catches phase-only
    // changes (e.g. working -> idle, both in `doing`) and needs no working poke, so
    // the UI stays live even if a hook's doorbell never arrives.
    {
        let ws = ws.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
            let mut last_fp: Option<u64> = None;
            loop {
                tick.tick().await;
                let ws = ws.clone();
                let fp = tokio::task::spawn_blocking(move || {
                    ws.write(|r| {
                        // Catch an agent that died without reporting. Reading a
                        // heartbeat file is cheap enough to do every tick, so it
                        // rides along with the reconcile rather than lagging
                        // behind on a timer of its own.
                        let _ = crate::controller::recover::reconcile_liveness(r);
                        let _ = crate::controller::events::reconcile_all(r); // apply any column moves
                        crate::controller::events::observable_fingerprint(r)
                    })
                })
                .await;
                if let Ok(Ok(fp)) = fp {
                    if last_fp != Some(fp) {
                        last_fp = Some(fp);
                        let _ = tx.send(());
                    }
                }
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    // Publish where we're listening so agents can poke us.
    write_daemon_addr(&root, bound)?;
    tracing::info!(addr = %bound, version = env!("CARGO_PKG_VERSION"), "controller listening");
    // Re-exec with the port actually bound, so an ephemeral `:0` daemon comes
    // back where its clients already are.
    let restart_args = crate::cli::daemon_args(&root, bound);
    let info: SharedInfo = std::sync::Arc::new(DaemonInfo::current().into());
    let upgraded = watch_for_upgrade(restart_args.clone(), info.clone(), tx.clone());
    let stop = std::sync::Arc::new(tokio::sync::Notify::new());
    // Not graceful shutdown: that waits for open connections, and a TUI's event
    // stream never ends. Dropping the server closes them; nothing lives in memory.
    let upgrade = tokio::select! {
        r = axum::serve(listener, router_with(ws.clone(), tx, stop.clone(), info)) => { r?; None }
        () = stop.notified() => { tracing::info!("shutdown requested; exiting"); None }
        Ok(exe) = upgraded => Some(exe),
    };
    // The server (and with it the listener) is dropped by now, so the new
    // process can bind the same port.
    match upgrade {
        Some(exe) => reexec(ws, exe, restart_args).await,
        None => Ok(()),
    }
}

/// Watch for this daemon's binary being replaced. Resolves with the new binary
/// once it is safe to restart into it; until then, keeps `info.problem` saying
/// why it can't be, and tells clients whenever that changes.
///
/// Restarting rather than just warning: a daemon left on a replaced binary
/// can't launch agents (see [`crate::exe::self_exe`]), and the user may not be
/// on the daemon's machine to restart it by hand.
fn watch_for_upgrade(
    args: Vec<std::ffi::OsString>,
    info: SharedInfo,
    changes: broadcast::Sender<()>,
) -> tokio::sync::oneshot::Receiver<PathBuf> {
    use crate::exe::{preflight, Upgrade, UpgradeWatch};
    let (ready, upgraded) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut watch = UpgradeWatch::default();
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        loop {
            tick.tick().await;
            let probe_args = args.clone();
            // The preflight spawns a process and waits on it; keep it off the reactor.
            let Ok((w, verdict)) = tokio::task::spawn_blocking(move || {
                let verdict = watch.poll(|exe| preflight(exe, &probe_args));
                (watch, verdict)
            })
            .await
            else {
                return;
            };
            watch = w;
            let problem = match &verdict {
                Upgrade::Unusable(why) => Some(why.clone()),
                _ => None,
            };
            let changed = {
                let mut info = info.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut info.problem, problem.clone()) != problem
            };
            if changed {
                match &problem {
                    Some(why) => tracing::warn!(%why, "cannot restart into the new binary; still serving"),
                    None => tracing::info!("binary problem cleared"),
                }
                let _ = changes.send(());
            }
            if let Upgrade::Ready(exe) = verdict {
                let _ = ready.send(exe);
                return;
            }
        }
    });
    upgraded
}

/// Replace this process with `exe`, the upgraded binary. Same pid and process
/// group, inherited log fds; the new daemon's startup sweep re-checks every
/// session, as after any restart. Done under the workspace write lock so it
/// can't cut a reconcile write in half. Only returns if the exec failed.
async fn reexec(ws: Workspace, exe: PathBuf, args: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt as _;
    tracing::info!(exe = %exe.display(), "binary was upgraded; restarting into it");
    let err = tokio::task::spawn_blocking(move || {
        ws.write(|_| std::process::Command::new(&exe).args(&args).exec())
    })
    .await?;
    Err(anyhow::anyhow!("restarting into the upgraded binary failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::proto::{Intent, Response};

    #[tokio::test]
    async fn shutdown_stops_a_serving_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        let server = tokio::spawn(serve(root.clone(), "127.0.0.1:0".parse().unwrap()));
        let addr = loop {
            if let Some(a) = read_daemon_addr(&root) { break a; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        // An open event stream must not hold the daemon up.
        let _sse = reqwest::get(format!("http://{addr}/v1/events")).await.unwrap();
        assert!(shutdown(&addr).await.unwrap(), "a daemon was listening");
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await.expect("serve returns").unwrap().unwrap();
        assert!(!shutdown(&addr).await.unwrap(), "nothing left to stop");
    }

    #[test]
    fn daemon_addr_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        assert!(read_daemon_addr(&root).is_none()); // none before any daemon ran
        write_daemon_addr(&root, "127.0.0.1:7777".parse().unwrap()).unwrap();
        assert_eq!(read_daemon_addr(&root).as_deref(), Some("127.0.0.1:7777"));
    }

    #[test]
    fn daemon_addr_falls_back_to_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        // no daemon.addr file -> the poke must still resolve an address, not skip
        assert_eq!(daemon_addr(&root), DEFAULT_ADDR);
        write_daemon_addr(&root, "127.0.0.1:9999".parse().unwrap()).unwrap();
        assert_eq!(daemon_addr(&root), "127.0.0.1:9999");
    }

    #[tokio::test]
    async fn wake_ingests_session_and_moves_card() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(Workspace::new(root.clone()), tokio::sync::broadcast::channel(64).0);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/v1/intent");
        client.post(&url)
            .json(&Intent::CreateTask { text: "A".into(), column: "todo".parse().unwrap() })
            .send().await.unwrap();
        // the hook would write state then poke; simulate the state write directly
        let id = crate::model::TaskId::new(1);
        crate::controller::store::set_state_for_test(&root, id,
            crate::model::WorkerEventKind::HumanInputRequired(crate::model::Notification::IdlePrompt));

        // poke and confirm the card landed in doing (needs-human is in-progress)
        poke(&addr.to_string(), id).await.unwrap();
        let snap: Response = client.post(&url).json(&Intent::GetBoard).send().await.unwrap().json().await.unwrap();
        match snap {
            Response::Snapshot { board, .. } =>
                assert!(board.cards().get(&"doing".parse().unwrap()).unwrap().contains(&id)),
            o => panic!("{o:?}"),
        }
    }

    #[tokio::test]
    async fn wake_emits_sse_event_on_phase_change_without_column_move() {
        // working -> stopped keeps the card in `doing` (the icon changes, not the
        // column). The UI must still be notified so the spinner flips to a warning.
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, Intent::CreateTask {
            text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let id = crate::model::TaskId::new(1);
        // place it in `doing` as Working first
        crate::controller::store::set_state_for_test(&root, id, crate::model::WorkerEventKind::Working);
        crate::controller::events::ingest_session(&root, id).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_root = root.clone();
        tokio::spawn(async move { axum::serve(listener, router(Workspace::new(server_root), tokio::sync::broadcast::channel(64).0)).await.unwrap(); });
        let mut es = reqwest_eventsource::EventSource::get(format!("http://{addr}/v1/events"));
        loop { if let reqwest_eventsource::Event::Open = es.next().await.unwrap().unwrap() { break; } }

        // stop: phase Working -> Idle, still in `doing` (no column move), then poke
        crate::controller::store::set_state_for_test(&root, id,
            crate::model::WorkerEventKind::HumanInputRequired(crate::model::Notification::IdlePrompt));
        poke(&addr.to_string(), id).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let reqwest_eventsource::Event::Message(m) = es.next().await.unwrap().unwrap() {
                    return m.event;
                }
            }
        }).await.unwrap();
        assert_eq!(got, "changed");
    }

    #[tokio::test]
    async fn wake_emits_sse_event_when_card_moves() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        crate::controller::apply::apply(&root, Intent::CreateTask {
            text: "A".into(), column: "todo".parse().unwrap() }).unwrap();
        let id = crate::model::TaskId::new(1);
        crate::controller::store::set_state_for_test(&root, id,
            crate::model::WorkerEventKind::HumanInputRequired(crate::model::Notification::IdlePrompt));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(Workspace::new(root), tokio::sync::broadcast::channel(64).0)).await.unwrap(); });

        let mut es = reqwest_eventsource::EventSource::get(format!("http://{addr}/v1/events"));
        loop {
            if let reqwest_eventsource::Event::Open = es.next().await.unwrap().unwrap() { break; }
        }
        poke(&addr.to_string(), id).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let reqwest_eventsource::Event::Message(m) = es.next().await.unwrap().unwrap() {
                    return m.event;
                }
            }
        }).await.unwrap();
        assert_eq!(got, "changed");
    }

    #[tokio::test]
    async fn post_intent_creates_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();

        // bind :0 for an ephemeral port, serve in the background
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(Workspace::new(root.clone()), tokio::sync::broadcast::channel(64).0);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/v1/intent");
        let create: Response = client.post(&url)
            .json(&Intent::CreateTask { text: "A\n\ns".into(), column: "todo".parse().unwrap() })
            .send().await.unwrap().json().await.unwrap();
        assert!(matches!(create, Response::Ok { task: Some(_) }));

        let snap: Response = client.post(&url).json(&Intent::GetBoard)
            .send().await.unwrap().json().await.unwrap();
        match snap { Response::Snapshot { tasks, .. } => assert_eq!(tasks.len(), 1), o => panic!("{o:?}") }
    }

    #[tokio::test]
    async fn edit_description_conflict_travels_back_over_http() {
        // The optimistic-concurrency rejection must survive JSON round-tripping so
        // the TUI's run loop can act on it. A stale `base` -> `Response::Conflict`
        // carrying the current on-disk content.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(Workspace::new(root.clone()), tokio::sync::broadcast::channel(64).0);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/v1/intent");
        client.post(&url)
            .json(&Intent::CreateTask { text: "A".into(), column: "todo".parse().unwrap() })
            .send().await.unwrap();

        let resp: Response = client.post(&url)
            .json(&Intent::EditDescription {
                task: crate::model::TaskId::new(1),
                base: Some("stale".into()), // fresh task has no description, so this is stale
                description: "clobber".into(),
            })
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(resp, Response::Conflict { current: None });
    }

    #[tokio::test]
    async fn mutation_emits_sse_event() {
        use futures_util::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kanban");
        crate::controller::store::init_workspace(&root).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(Workspace::new(root), tokio::sync::broadcast::channel(64).0)).await.unwrap(); });

        let mut es = reqwest_eventsource::EventSource::get(format!("http://{addr}/v1/events"));
        // wait until the stream is open
        loop {
            if let reqwest_eventsource::Event::Open = es.next().await.unwrap().unwrap() {
                break;
            }
        }
        let client = reqwest::Client::new();
        client.post(format!("http://{addr}/v1/intent"))
            .json(&crate::model::proto::Intent::CreateTask { text: "A\n\ns".into(), column: "todo".parse().unwrap() })
            .send().await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let reqwest_eventsource::Event::Message(m) = es.next().await.unwrap().unwrap() {
                    return m.event;
                }
            }
        }).await.unwrap();
        assert_eq!(got, "changed");
    }
}
