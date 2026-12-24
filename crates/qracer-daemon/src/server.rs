//! The daemon process: one per `QRACER_HOME`, guarded by `run/daemon.lock`.
//!
//! Shutdown order (request, idle timeout or SIGTERM/SIGINT): stop accepting
//! connections → let in-flight requests finish → clean up every session and
//! finalize its evidence bundle → tear down every sandbox → remove the
//! socket. The daemon is idle only with no session and no sandbox.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qracer_core::protocol::{
    CleanupParams, CleanupReply, ErrorCode, Hello, HelloReply, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    PrepareParams, PrepareReply, Request, Response, StatusReply, decode_params,
};
use qracer_core::sandbox::SandboxOwnership;
use qracer_core::{Error, Result};
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::daemon_env::allowed_names;
use crate::frame::{read_frame, write_frame};
use crate::home::Home;
use crate::owned::OwnedLedger;
use crate::registry::AdapterRegistry;
use crate::sandboxes::SandboxTable;
use crate::sessions::SessionTable;
use crate::transport::{Listener, Stream};

pub const IDLE_ENV: &str = "QRACER_DAEMON_IDLE_SECS";
pub const DEFAULT_IDLE: Duration = Duration::from_secs(15 * 60);

/// How long shutdown waits for in-flight requests.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub home: Home,
    /// Exit after this long with no session and no request.
    pub idle_timeout: Duration,
    pub version: String,
}

impl ServeOptions {
    /// Options from the environment (`QRACER_HOME`, `QRACER_DAEMON_IDLE_SECS`).
    pub fn from_env() -> Self {
        let idle_timeout = std::env::var(IDLE_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(DEFAULT_IDLE, Duration::from_secs);
        ServeOptions {
            home: Home::from_env(),
            idle_timeout,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

struct Daemon {
    options: ServeOptions,
    sessions: SessionTable,
    sandboxes: SandboxTable,
    started: Instant,
    in_flight: AtomicUsize,
    /// Open client connections, counted from accept: a client that has
    /// connected but not yet sent `hello` keeps the daemon from going idle.
    connections: AtomicUsize,
    last_activity: std::sync::Mutex<Instant>,
    shutdown: watch::Sender<bool>,
    exit_reason: std::sync::Mutex<Option<String>>,
    /// What this daemon ended at start for a daemon that died (owned.rs).
    recovered: Vec<Value>,
}

/// Counts one open connection until dropped (also when its task is aborted).
struct ConnectionGuard(Arc<Daemon>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

impl Daemon {
    fn touch(&self) {
        *self.last_activity.lock().expect("activity lock") = Instant::now();
    }

    fn request_shutdown(&self, reason: &str) {
        let mut selected = self.exit_reason.lock().expect("exit reason lock");
        if selected.is_none() {
            *selected = Some(reason.to_owned());
            tracing::info!(
                exit_reason = reason,
                event = "daemon_shutdown_requested",
                "shutting down"
            );
            let _ = self.shutdown.send(true);
        }
    }

    async fn handle(&self, request: Request) -> Response {
        let id = request.id;
        match self.dispatch(request).await {
            Ok(data) => Response::success(id, data),
            Err(error) => Response::failure(id, error),
        }
    }

    async fn dispatch(&self, request: Request) -> Result<Value> {
        let method = request.method.as_str();
        let params = request.params;
        match method {
            "hello" => {
                let hello: Hello = decode_params(method, params)?;
                tracing::debug!(client = hello.client_version, "hello");
                Ok(json!(HelloReply {
                    daemon_version: self.options.version.clone(),
                    protocol: PROTOCOL_VERSION,
                    pid: std::process::id(),
                    sessions: self.sessions.len(),
                    sandboxes: self.sandboxes.len(),
                }))
            }
            "status" => reply(Ok(StatusReply {
                running: true,
                pid: std::process::id(),
                version: self.options.version.clone(),
                protocol: PROTOCOL_VERSION,
                home: self.options.home.root().to_path_buf(),
                idle_timeout_secs: self.options.idle_timeout.as_secs(),
                uptime_secs: self.started.elapsed().as_secs(),
                sessions: self.sessions.status().await,
                sandboxes: self.sandboxes.summaries().await,
                recovered: self.recovered.clone(),
            })),
            "shutdown" => {
                self.request_shutdown("rpc_stop");
                Ok(json!({"pid": std::process::id(), "stopping": true}))
            }
            "prepare" => reply(self.prepare(decode_params(method, params)?).await),
            "snapshot" => reply(self.sessions.snapshot(decode_params(method, params)?).await),
            "act" => reply(
                self.sessions
                    .act(decode_params(method, params).map_err(Error::before_dispatch)?)
                    .await,
            ),
            "act_batch" => reply(
                self.sessions
                    .act_batch(
                        qracer_core::protocol::ActBatchParams::decode(params)
                            .map_err(Error::before_dispatch)?,
                    )
                    .await,
            ),
            "wait" => reply(self.sessions.wait(decode_params(method, params)?).await),
            "shot" => reply(self.sessions.shot(decode_params(method, params)?).await),
            "record" => reply(
                self.sessions
                    .record(decode_params::<crate::sessions::RecordParams>(
                        method, params,
                    )?)
                    .await,
            ),
            "protect" => reply(
                self.sessions
                    .protect(decode_params::<crate::sessions::ProtectParams>(
                        method, params,
                    )?)
                    .await,
            ),
            "tab" => reply(self.sessions.tab(decode_params(method, params)?).await),
            "resume" => reply(self.sessions.resume(decode_params(method, params)?).await),
            "cleanup" => reply(self.cleanup(decode_params(method, params)?).await),
            "sandbox_up" => reply(self.sandboxes.up(decode_params(method, params)?).await),
            "sandbox_down" => reply(self.sandboxes.down(decode_params(method, params)?).await),
            "sandbox_list" => reply(self.sandboxes.list(decode_params(method, params)?).await),
            "sandbox_status" => {
                let params: qracer_core::protocol::SandboxStatusParams =
                    decode_params(method, params)?;
                reply(self.sandboxes.status(&params.sandbox).await)
            }
            "sandbox_logs" => reply(self.sandboxes.logs(decode_params(method, params)?).await),
            other => Err(Error::invalid_args(format!("unknown method {other:?}"))),
        }
    }
}

impl Daemon {
    /// `prepare`, on a sandbox when asked: `sandbox_up` starts one owned by
    /// the new session, `sandbox` uses a running one. The sandbox supplies
    /// the target, the `[preflight]` checks and the app wait the request
    /// leaves out. The sandbox is leased from before the checks until the
    /// session is bound to it, so it cannot expire meanwhile. A sandbox
    /// started here is torn down if the session cannot be opened, and a
    /// session whose sandbox was stopped meanwhile is closed again.
    async fn prepare(&self, mut params: PrepareParams) -> Result<PrepareReply> {
        let (id, started, warnings) = match (params.sandbox.take(), params.sandbox_up.take()) {
            (None, None) => return self.sessions.prepare(params).await,
            (Some(_), Some(_)) => {
                return Err(Error::invalid_args(
                    "prepare takes a running sandbox or a profile to start, not both",
                ));
            }
            (Some(id), None) => (id, false, Vec::new()),
            (None, Some(mut up)) => {
                up.ownership = SandboxOwnership::Session;
                let summary = self.sandboxes.up(up).await?;
                (summary.id, true, summary.warnings)
            }
        };
        let result = async {
            let view = self
                .sandboxes
                .prepare_view(&id, &params.adapter.name, started)
                .await?;
            if params.target.is_null() {
                params.target = view.target;
            }
            params.checks = crate::sandboxes::merge_checks(params.checks.take(), view.checks);
            if params.wait_for_app_ms.is_none() {
                params.wait_for_app_ms = view.wait_for_app_secs.map(|secs| secs * 1000);
            }
            let mut reply = match self.sessions.prepare_with(params, Some(view.record)).await {
                Ok(reply) => reply,
                Err(error) => {
                    self.sandboxes.release_lease(&id).await;
                    return Err(error);
                }
            };
            match self.sandboxes.bind(&id, &reply.session).await {
                Some(summary) => {
                    reply.sandbox = Some(summary);
                    Ok(reply)
                }
                None => {
                    let closed = self
                        .sessions
                        .cleanup(CleanupParams {
                            session: Some(reply.session.clone()),
                            all: false,
                        })
                        .await;
                    Err(Error::new(
                        ErrorCode::SandboxNotFound,
                        format!("sandbox {id} stopped while the session was being prepared"),
                    )
                    .with_details(json!({
                        "sandbox": id,
                        "session": reply.session,
                        "session_closed": closed.is_ok(),
                    })))
                }
            }
        }
        .await;
        match result {
            Ok(mut reply) => {
                reply.warnings.extend(warnings);
                Ok(reply)
            }
            Err(error) if started => {
                let down = self.sandboxes.down_one(&id, false).await;
                let mut error = error;
                if let Some(details) = error.details.as_object_mut() {
                    details.insert("sandbox".into(), json!(id));
                    details.insert("sandbox_down".into(), json!(down));
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// `cleanup`, then the sandbox each closed session owned.
    async fn cleanup(&self, params: CleanupParams) -> Result<CleanupReply> {
        let mut reply = self.sessions.cleanup(params).await?;
        for entry in &mut reply.sessions {
            if !entry.already_closed {
                entry.sandbox = self.sandboxes.release_session(&entry.session).await;
            }
        }
        Ok(reply)
    }
}

fn reply<T: serde::Serialize>(result: Result<T>) -> Result<Value> {
    result.map(|data| serde_json::to_value(data).expect("replies serialize"))
}

/// Holds `run/daemon.lock` for the life of the daemon.
pub(crate) struct DaemonLock {
    _file: File,
}

/// Takes the lock and writes this process's PID into the file, which other
/// processes can read while the lock is held (see `lock.rs`).
pub(crate) fn acquire_lock(home: &Home) -> io::Result<Option<DaemonLock>> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.lock_path())?;
    if !crate::lock::try_lock(&file)? {
        return Ok(None);
    }
    file.set_len(0)?;
    writeln!(file, "{}", std::process::id())?;
    file.sync_all()?;
    Ok(Some(DaemonLock { _file: file }))
}

/// Runs the daemon until shutdown. Returns `Ok(false)` without doing anything
/// if another daemon already holds the lock for this home.
pub async fn serve(options: ServeOptions, registry: AdapterRegistry) -> io::Result<bool> {
    let home = options.home.clone();
    home.ensure_dirs()?;
    let Some(lock) = acquire_lock(&home)? else {
        tracing::info!(home = %home.root().display(), "another daemon is running");
        return Ok(false);
    };
    let signal = shutdown_signal();
    let mut lifecycle =
        crate::lifecycle::LifecycleGuard::start(home.clone(), options.version.clone());
    crate::lifecycle::install_panic_hook(home.clone(), options.version.clone());
    // Before anything connects: end what a killed daemon left running.
    let recovered =
        crate::owned::recover(&home.owned_path(), &home.sandboxes_dir(), &registry).await;
    let mut listener = match Listener::bind(&home) {
        Ok(listener) => listener,
        Err(error) => {
            lifecycle.stop("error", 0);
            return Err(error);
        }
    };
    tracing::info!(
        pid = std::process::id(),
        home = %home.root().display(),
        idle_secs = options.idle_timeout.as_secs(),
        "daemon listening"
    );

    let allowed_env = allowed_names(&home);
    for problem in &allowed_env.problems {
        tracing::warn!(
            problem = problem.as_str(),
            event = "daemon_env_incomplete",
            "a user config or profile added nothing to the daemon's allowlist"
        );
    }
    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let owned = Arc::new(OwnedLedger::new(home.owned_path()));
    let daemon = Arc::new(Daemon {
        sessions: SessionTable::new(registry, home.evidence_dir())
            .with_version(options.version.clone())
            .with_previous_daemon(lifecycle.previous_unclean())
            .with_owned(Arc::clone(&owned)),
        sandboxes: SandboxTable::new(home.clone(), allowed_env).with_owned(owned),
        recovered,
        options,
        started: Instant::now(),
        in_flight: AtomicUsize::new(0),
        connections: AtomicUsize::new(0),
        last_activity: std::sync::Mutex::new(Instant::now()),
        shutdown,
        exit_reason: std::sync::Mutex::new(None),
    });

    let idle_task = tokio::spawn(watch_idle(Arc::clone(&daemon)));
    let signal_daemon = Arc::clone(&daemon);
    let signal_task = tokio::spawn(async move {
        let reason = match signal {
            Ok(signal) => signal.await,
            Err(error) => {
                tracing::warn!(%error, "cannot install signal handlers");
                return;
            }
        };
        tracing::info!(
            event = "daemon_signal_received",
            signal = reason,
            "termination signal received"
        );
        signal_daemon.request_shutdown(reason);
    });

    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown_rx.wait_for(|stop| *stop) => break,
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    daemon.connections.fetch_add(1, Ordering::SeqCst);
                    daemon.touch();
                    let guard = ConnectionGuard(Arc::clone(&daemon));
                    connections.spawn(serve_connection(guard, stream));
                }
                Err(error) => tracing::warn!(%error, "accept failed"),
            },
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined
                    && error.is_panic()
                {
                    tracing::error!(
                        event = "daemon_connection_panicked",
                        %error,
                        "connection task panicked; daemon remains running"
                    );
                }
            }
        }
    }

    // 1. Stop accepting new connections; connected clients finish their current request.
    let closed = listener.stop_accepting();
    // 2. Wait for in-flight requests.
    let drained = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("in-flight requests did not finish in time; aborting them");
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
    idle_task.abort();
    signal_task.abort();
    let open_sessions = daemon.sessions.len();
    // 3 + 4. Clean up sessions and finalize their bundles.
    match daemon
        .cleanup(qracer_core::protocol::CleanupParams {
            session: None,
            all: true,
        })
        .await
    {
        Ok(result) => tracing::info!(result = ?result, "sessions cleaned up"),
        Err(error) => tracing::error!(%error, "session cleanup failed"),
    }
    let sandboxes = daemon.sandboxes.down_all().await;
    tracing::info!(sandboxes = ?sandboxes, "sandboxes torn down");
    // 5. Remove the socket, then release the lock.
    closed.remove();
    let reason = daemon.exit_reason.lock().expect("exit reason lock");
    lifecycle.stop(reason.as_deref().unwrap_or("error"), open_sessions);
    drop(lock);
    Ok(true)
}

async fn serve_connection(guard: ConnectionGuard, stream: Stream) {
    let daemon = &guard.0;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut shutdown = daemon.shutdown.subscribe();
    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => break,
            frame = read_frame(&mut reader, MAX_FRAME_BYTES) => frame,
        };
        let line = match frame {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                let _ = write_frame(&mut write_half, &Response::failure(0, error)).await;
                break;
            }
        };
        daemon.in_flight.fetch_add(1, Ordering::SeqCst);
        daemon.touch();
        let response = match serde_json::from_slice::<Request>(&line) {
            Ok(request) => daemon.handle(request).await,
            Err(error) => {
                Response::failure(0, Error::invalid_args(format!("bad request: {error}")))
            }
        };
        daemon.touch();
        daemon.in_flight.fetch_sub(1, Ordering::SeqCst);
        if write_frame(&mut write_half, &response).await.is_err() {
            break;
        }
    }
}

async fn watch_idle(daemon: Arc<Daemon>) {
    let tick = daemon
        .options
        .idle_timeout
        .min(Duration::from_secs(1))
        .max(Duration::from_millis(100));
    loop {
        tokio::time::sleep(tick).await;
        let idle_for = daemon
            .last_activity
            .lock()
            .expect("activity lock")
            .elapsed();
        for entry in daemon.sandboxes.expire().await {
            tracing::info!(sandbox = %entry.id, problems = ?entry.problems, "expired sandbox torn down");
        }
        let busy = daemon.sessions.len() > 0 || !daemon.sandboxes.is_empty();
        if !busy
            && daemon.in_flight.load(Ordering::SeqCst) == 0
            && daemon.connections.load(Ordering::SeqCst) == 0
            && idle_for >= daemon.options.idle_timeout
        {
            daemon.request_shutdown("idle_timeout");
            return;
        }
        if busy {
            daemon.touch();
        }
    }
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl std::future::Future<Output = &'static str> + Send> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => "signal_sigterm",
            _ = int.recv() => "signal_sigint",
            _ = hup.recv() => "signal_sighup",
        }
    })
}

#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl std::future::Future<Output = &'static str> + Send> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    let mut ctrl_close = tokio::signal::windows::ctrl_close()?;
    let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown()?;
    Ok(async move {
        tokio::select! {
            _ = ctrl_c.recv() => "signal_ctrl_c",
            _ = ctrl_break.recv() => "signal_ctrl_break",
            _ = ctrl_close.recv() => "signal_ctrl_close",
            _ = ctrl_shutdown.recv() => "signal_ctrl_shutdown",
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::transport;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_waiting_for_its_first_request_keeps_the_daemon_alive() {
        let temp = tempfile::Builder::new().prefix("qd").tempdir().unwrap();
        let home = Home::new(temp.path());
        let options = ServeOptions {
            home: home.clone(),
            idle_timeout: Duration::from_millis(300),
            version: "test".into(),
        };
        let server = tokio::spawn(serve(options, AdapterRegistry::new()));
        let stream = loop {
            if let Some(stream) = transport::try_connect(&home).await.unwrap() {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Stay connected without a request for several idle timeouts.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let hello = Request {
            id: 1,
            method: "hello".into(),
            params: json!({"client_version": "test", "protocol": PROTOCOL_VERSION}),
        };
        write_frame(&mut write_half, &hello).await.unwrap();
        let line = read_frame(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
            .expect("the daemon answered instead of going idle");
        let response: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        drop((reader, write_half));

        // With the connection gone the daemon goes idle and exits.
        let served = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("daemon exits once idle")
            .unwrap()
            .unwrap();
        assert!(served);
    }
}
